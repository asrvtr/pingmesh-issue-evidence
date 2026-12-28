//! Signed HTTPS configuration pull (issue #36, ADR-0017).
//!
//! An opted-in Probe periodically fetches a signed [`ConfigEnvelope`] from
//! either Controller over TLS, verifies it against locally pinned signing
//! keys, checks the monotonic generation, proves the host firewall keeps the
//! required management access, and only then atomically replaces
//! `config.json`. A failed fetch, an invalid envelope, an older generation or
//! a refused firewall leaves the last-known-good config untouched. Pulling a
//! config never records an export, so the export-based fail-closed watchdog
//! remains independent.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use pingmesh_export::config_pull::{
    ConfigEnvelope, ConfigSourceState, GenerationDecision, MAX_CONFIG_ENVELOPE_BYTES, TrustedKeys,
    decide_generation, etag_for, sha256_hex,
};
use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use rustls::{ClientConfig, RootCertStore};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::firewall;
use crate::run::unix_now;
use crate::state::StateDir;

/// Default poll interval: 5 minutes.
pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 300;
/// Default per-poll jitter: 30 seconds.
pub const DEFAULT_JITTER_SECS: u64 = 30;
/// Default HTTP/TLS timeout: 10 seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 10;
/// Default first retry backoff: 5 seconds.
pub const DEFAULT_INITIAL_BACKOFF_SECS: u64 = 5;
/// Default maximum retry backoff: 300 seconds.
pub const DEFAULT_MAX_BACKOFF_SECS: u64 = 300;
/// How far in the future an `issued_at` may be before it is refused.
pub const MAX_FUTURE_SKEW_SECS: i64 = 300;
/// Maximum HTTP response headers accepted from a Controller.
const MAX_RESPONSE_HEADER_BYTES: usize = 16 * 1024;

/// Local Agent-side pull configuration. Kept on the Probe, root-owned, and
/// deliberately separate from the signed `AgentConfig`: the trusted keys,
/// CA, bearer-token file and required management addresses cannot be changed
/// by a Controller config generation.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AgentPullConfig {
    /// This Probe's Metro identity. Fetched envelopes for another Metro are
    /// refused.
    pub metro: String,
    /// Controller base URLs, tried in order (e.g. both Controllers). Each must
    /// be `https://host[:port]`.
    pub urls: Vec<String>,
    /// PEM file containing the CA certificate(s) trusted for the Controller
    /// HTTPS servers. TLS certificate verification and hostname checking stay
    /// on; this is a pin, not a disable switch.
    pub ca_cert: PathBuf,
    /// File containing this Probe's bearer token (trimmed). Re-read on every
    /// poll so rotation/revocation takes effect without restarting the Agent.
    pub token_file: PathBuf,
    /// Trusted Controller signing keys: `key_id -> 32-byte Ed25519 public key
    /// in hex`. Multiple keys support rotation; unknown `key_id`s fail closed.
    pub trusted_keys: BTreeMap<String, String>,
    #[serde(default = "default_poll_interval")]
    pub poll_interval_secs: u64,
    #[serde(default = "default_jitter")]
    pub jitter_secs: u64,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_initial_backoff")]
    pub initial_backoff_secs: u64,
    #[serde(default = "default_max_backoff")]
    pub max_backoff_secs: u64,
    /// Management addresses that every pulled firewall must continue to admit
    /// for SSH. Local proof replacing the SSH-session check when there is no
    /// inbound SSH push.
    #[serde(default)]
    pub required_management_ips: Vec<IpAddr>,
    /// Expected management SSH port; a pulled firewall changing it is refused.
    #[serde(default = "default_management_ssh_port")]
    pub management_ssh_port: u16,
    /// Default to shadow mode (verify and compare, never apply).
    #[serde(default)]
    pub shadow: bool,
}

fn default_poll_interval() -> u64 {
    DEFAULT_POLL_INTERVAL_SECS
}
fn default_jitter() -> u64 {
    DEFAULT_JITTER_SECS
}
fn default_timeout() -> u64 {
    DEFAULT_TIMEOUT_SECS
}
fn default_initial_backoff() -> u64 {
    DEFAULT_INITIAL_BACKOFF_SECS
}
fn default_max_backoff() -> u64 {
    DEFAULT_MAX_BACKOFF_SECS
}
fn default_management_ssh_port() -> u16 {
    22
}

impl AgentPullConfig {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("reading pull config {}: {e}", path.display()))?;
        let cfg: Self = serde_json::from_str(&text)
            .map_err(|e| format!("parsing pull config {}: {e}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_metro(&self.metro)?;
        if self.urls.is_empty() {
            return Err("pull config: urls must list at least one https:// Controller".into());
        }
        for url in &self.urls {
            parse_https_url(url)?;
        }
        if self.trusted_keys.is_empty() {
            return Err("pull config: trusted_keys must list at least one signing key".into());
        }
        if self.poll_interval_secs == 0 {
            return Err("pull config: poll_interval_secs must be at least 1".into());
        }
        if self.timeout_secs == 0 {
            return Err("pull config: timeout_secs must be at least 1".into());
        }
        if self.initial_backoff_secs == 0 || self.max_backoff_secs == 0 {
            return Err("pull config: backoff seconds must be at least 1".into());
        }
        if self.management_ssh_port == 0 {
            return Err("pull config: management_ssh_port must not be 0".into());
        }
        Ok(())
    }

    fn trusted_keys(&self) -> Result<TrustedKeys, String> {
        let mut trusted = TrustedKeys::new();
        for (id, key) in &self.trusted_keys {
            trusted
                .insert(id.clone(), key)
                .map_err(|e| format!("pull config: trusted key {id:?}: {e}"))?;
        }
        Ok(trusted)
    }
}

/// Outcome of one successful (or no-op) poll, for CLI output and tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PollOutcome {
    /// Server answered 304 Not Modified or the same generation/payload.
    Unchanged { generation: Option<u64> },
    /// A newer verified generation was atomically applied.
    Applied {
        generation: u64,
        payload_sha256: String,
    },
    /// Shadow mode verified and compared the fetched generation without
    /// touching the active config or firewall.
    Shadow {
        generation: u64,
        payload_sha256: String,
        equivalent: bool,
        active_sha256: Option<String>,
    },
}

impl PollOutcome {
    pub fn summary(&self) -> String {
        match self {
            Self::Unchanged { generation } => match generation {
                Some(g) => format!("config pull unchanged at generation {g}"),
                None => "config pull unchanged".into(),
            },
            Self::Applied {
                generation,
                payload_sha256,
            } => format!("config pull applied generation {generation} ({payload_sha256})"),
            Self::Shadow {
                generation,
                payload_sha256,
                equivalent,
                active_sha256,
            } => format!(
                "config pull shadow generation {generation} ({payload_sha256}); active config {} ({})",
                active_sha256.as_deref().unwrap_or("none"),
                if *equivalent {
                    "equivalent"
                } else {
                    "DIFFERENT"
                }
            ),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct ShadowReport {
    fetched_at: i64,
    generation: u64,
    payload_sha256: String,
    issued_at: i64,
    key_id: String,
    author: String,
    active_sha256: Option<String>,
    equivalent: bool,
}

pub struct PullClient {
    cfg: AgentPullConfig,
    trusted: TrustedKeys,
    tls: Arc<ClientConfig>,
    dir: StateDir,
}

impl PullClient {
    pub fn from_file(path: &Path, dir: StateDir) -> Result<Self, String> {
        let cfg = AgentPullConfig::load(path)?;
        Self::new(cfg, dir)
    }

    pub fn new(cfg: AgentPullConfig, dir: StateDir) -> Result<Self, String> {
        cfg.validate()?;
        let trusted = cfg.trusted_keys()?;
        let mut roots = RootCertStore::empty();
        let certs = CertificateDer::pem_file_iter(&cfg.ca_cert)
            .map_err(|e| format!("reading CA cert {}: {e}", cfg.ca_cert.display()))?;
        let mut count = 0;
        for cert in certs {
            let cert =
                cert.map_err(|e| format!("parsing CA cert {}: {e}", cfg.ca_cert.display()))?;
            roots
                .add(cert)
                .map_err(|e| format!("adding CA cert {}: {e}", cfg.ca_cert.display()))?;
            count += 1;
        }
        if count == 0 {
            return Err(format!(
                "CA cert {} contains no certificates",
                cfg.ca_cert.display()
            ));
        }
        let tls = ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("configuring TLS: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
        Ok(Self {
            cfg,
            trusted,
            tls: Arc::new(tls),
            dir,
        })
    }

    /// One poll across the configured Controllers. Applies a newer generation
    /// unless `shadow` is set (or the config defaults to shadow). Returns
    /// `Err` and leaves the active config untouched on any refusal or outage.
    pub async fn poll_once(&self, shadow: bool) -> Result<PollOutcome, String> {
        let shadow = shadow || self.cfg.shadow;
        let (previous, shadow_previous) = if shadow {
            match self.dir.read_shadow_report() {
                Ok(Some(text)) => match serde_json::from_str::<ShadowReport>(&text) {
                    Ok(report) => {
                        let state = ConfigSourceState {
                            generation: report.generation,
                            payload_sha256: report.payload_sha256.clone(),
                            key_id: report.key_id.clone(),
                            author: report.author.clone(),
                            issued_at: report.issued_at,
                        };
                        (Some(state), Some(report))
                    }
                    Err(_) => (None, None),
                },
                _ => (None, None),
            }
        } else {
            (
                self.dir
                    .read_config_source()
                    .map_err(|e| format!("reading accepted config generation: {e}"))?,
                None,
            )
        };
        let token = std::fs::read_to_string(&self.cfg.token_file)
            .map_err(|e| format!("reading token file {}: {e}", self.cfg.token_file.display()))?
            .trim()
            .to_string();
        if token.is_empty() {
            return Err(format!(
                "token file {} is empty",
                self.cfg.token_file.display()
            ));
        }
        // The ETag is generation- and payload-aware: a newer generation with
        // the same payload is fetched and applied instead of hidden by 304.
        let if_none_match = previous
            .as_ref()
            .map(|p| etag_for(p.generation, &p.payload_sha256));
        let mut errors = Vec::new();
        for url in &self.cfg.urls {
            match self.fetch_from(url, &token, if_none_match.as_deref()).await {
                Ok(Fetched::NotModified) => {
                    if shadow && let Some(report) = &shadow_previous {
                        // A normal same-generation poll gets 304. Shadow mode
                        // still refreshes fetched_at/equivalence on every poll.
                        return self.refresh_shadow_from(report);
                    }
                    return Ok(PollOutcome::Unchanged {
                        generation: previous.as_ref().map(|p| p.generation),
                    });
                }
                Ok(Fetched::Envelope(bytes)) => {
                    let envelope = match ConfigEnvelope::decode(&bytes) {
                        Ok(e) => e,
                        Err(e) => {
                            errors.push(format!("{url}: {e}"));
                            continue;
                        }
                    };
                    let now = unix_now();
                    let verified = match self.trusted.verify_at(
                        &envelope,
                        &self.cfg.metro,
                        Some((now, MAX_FUTURE_SKEW_SECS)),
                    ) {
                        Ok(v) => v,
                        Err(e) => {
                            errors.push(format!("{url}: {e}"));
                            continue;
                        }
                    };
                    let decision = match decide_generation(previous.as_ref(), verified) {
                        Ok(d) => d,
                        Err(e) => {
                            errors.push(format!("{url}: {e}"));
                            continue;
                        }
                    };
                    match decision {
                        GenerationDecision::Unchanged(v) => {
                            if shadow {
                                return self.record_shadow(v);
                            }
                            return Ok(PollOutcome::Unchanged {
                                generation: Some(v.envelope.generation),
                            });
                        }
                        GenerationDecision::Apply(v) => {
                            if shadow {
                                return self.record_shadow(v);
                            }
                            return self.apply_verified(v, now);
                        }
                    }
                }
                Err(e) => errors.push(format!("{url}: {e}")),
            }
        }
        Err(format!(
            "no Controller served an acceptable config generation: {}",
            errors.join("; ")
        ))
    }

    fn record_shadow(
        &self,
        verified: pingmesh_export::config_pull::VerifiedConfig,
    ) -> Result<PollOutcome, String> {
        let active = self
            .dir
            .read_config()
            .map_err(|e| format!("reading active config: {e}"))?;
        let active_sha256 = active.as_ref().and_then(active_config_sha256);
        let equivalent = match &active {
            Some(c) => *c == verified.config,
            None => false,
        };
        let report = ShadowReport {
            fetched_at: unix_now(),
            generation: verified.envelope.generation,
            payload_sha256: verified.envelope.payload_sha256.clone(),
            issued_at: verified.envelope.issued_at,
            key_id: verified.envelope.key_id.clone(),
            author: verified.envelope.author.clone(),
            active_sha256: active_sha256.clone(),
            equivalent,
        };
        self.write_shadow_report(&report)?;
        Ok(PollOutcome::Shadow {
            generation: report.generation,
            payload_sha256: report.payload_sha256,
            equivalent,
            active_sha256,
        })
    }

    /// Refreshes the shadow report on a 304/unmodified poll: the fetched
    /// generation did not change, but `fetched_at` must advance and
    /// equivalence must be recomputed against the active config in case it
    /// changed (for example through an SSH rollback).
    fn refresh_shadow_from(&self, previous: &ShadowReport) -> Result<PollOutcome, String> {
        let active = self
            .dir
            .read_config()
            .map_err(|e| format!("reading active config: {e}"))?;
        let active_sha256 = active.as_ref().and_then(active_config_sha256);
        let equivalent = active_sha256.as_deref() == Some(previous.payload_sha256.as_str());
        let report = ShadowReport {
            fetched_at: unix_now(),
            generation: previous.generation,
            payload_sha256: previous.payload_sha256.clone(),
            issued_at: previous.issued_at,
            key_id: previous.key_id.clone(),
            author: previous.author.clone(),
            active_sha256: active_sha256.clone(),
            equivalent,
        };
        self.write_shadow_report(&report)?;
        Ok(PollOutcome::Shadow {
            generation: report.generation,
            payload_sha256: report.payload_sha256,
            equivalent,
            active_sha256,
        })
    }

    fn write_shadow_report(&self, report: &ShadowReport) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(report)
            .map_err(|e| format!("encoding shadow report: {e}"))?;
        self.dir
            .write_shadow_report(&bytes)
            .map_err(|e| format!("writing shadow report: {e}"))
    }

    fn apply_verified(
        &self,
        verified: pingmesh_export::config_pull::VerifiedConfig,
        now: i64,
    ) -> Result<PollOutcome, String> {
        let config = &verified.config;
        // Pre-apply firewall safety proof. Nothing on disk or in nftables is
        // changed until this passes.
        if let Some(fw) = &config.firewall {
            firewall::check_pull_safety(
                fw,
                &self.cfg.required_management_ips,
                self.cfg.management_ssh_port,
            )?;
        }
        firewall::apply(config)?;
        if let Err(e) = self.dir.record_firewall_apply(now) {
            eprintln!("pingmesh agent: recording the firewall apply: {e}");
        }
        self.dir
            .write_config(config)
            .map_err(|e| format!("writing pulled config: {e}"))?;
        let source = ConfigSourceState::from_envelope(&verified.envelope);
        self.dir
            .write_config_source(&source)
            .map_err(|e| format!("recording accepted config generation: {e}"))?;
        Ok(PollOutcome::Applied {
            generation: verified.envelope.generation,
            payload_sha256: verified.envelope.payload_sha256,
        })
    }

    async fn fetch_from(
        &self,
        base_url: &str,
        token: &str,
        if_none_match: Option<&str>,
    ) -> Result<Fetched, String> {
        let parsed = parse_https_url(base_url)?;
        let exchange = async {
            let addr = (parsed.host.as_str(), parsed.port);
            let tcp = TcpStream::connect(addr)
                .await
                .map_err(|e| format!("connecting to {}:{}: {e}", parsed.host, parsed.port))?;
            let server_name = ServerName::try_from(parsed.host.clone())
                .map_err(|e| format!("invalid TLS server name {:?}: {e}", parsed.host))?;
            let connector = TlsConnector::from(self.tls.clone());
            let mut stream = connector
                .connect(server_name, tcp)
                .await
                .map_err(|e| format!("TLS handshake with {}: {e}", parsed.host))?;
            let mut request = format!(
                "GET {}/agent/config/{} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nAccept: application/json\r\nConnection: close\r\n",
                parsed.base_path,
                self.cfg.metro,
                parsed.authority_header(),
                token
            );
            if let Some(etag) = if_none_match {
                // `etag` is already a quoted HTTP entity-tag (generation + hash).
                request.push_str(&format!("If-None-Match: {etag}\r\n"));
            }
            request.push_str("\r\n");
            stream
                .write_all(request.as_bytes())
                .await
                .map_err(|e| format!("sending config request: {e}"))?;
            stream
                .flush()
                .await
                .map_err(|e| format!("flushing request: {e}"))?;
            read_http_response(&mut stream).await
        };
        let limit = Duration::from_secs(self.cfg.timeout_secs.max(1));
        let response = tokio::time::timeout(limit, exchange)
            .await
            .map_err(|_| format!("config request timed out after {} s", limit.as_secs()))??;
        match response.status {
            200 => Ok(Fetched::Envelope(response.body)),
            304 => Ok(Fetched::NotModified),
            401 | 403 => Err("Controller rejected this Probe's token".into()),
            404 => Err("Controller has no config for this Probe".into()),
            429 | 500..=599 => Err(format!(
                "Controller rejected the pull with HTTP {}",
                response.status
            )),
            other => Err(format!("unexpected HTTP status {other} from Controller")),
        }
    }

    /// Runs the poll loop until killed. Logs each application/refusal and
    /// never exits on an ordinary network or security failure.
    pub async fn run_loop(self, shadow: bool) {
        let shadow = shadow || self.cfg.shadow;
        let mut failures: u32 = 0;
        let mut polls: u64 = 0;
        loop {
            match self.poll_once(shadow).await {
                Ok(outcome) => {
                    failures = 0;
                    eprintln!("pingmesh agent: {}", outcome.summary());
                    let jitter = jitter_secs(&self.cfg.metro, polls, self.cfg.jitter_secs);
                    polls = polls.wrapping_add(1);
                    let delay = Duration::from_secs(self.cfg.poll_interval_secs) + jitter;
                    tokio::time::sleep(delay).await;
                }
                Err(e) => {
                    failures = failures.saturating_add(1);
                    eprintln!(
                        "pingmesh agent: config pull failed (last-known-good config kept): {e}"
                    );
                    let shift = failures.saturating_sub(1).min(16);
                    let backoff = self
                        .cfg
                        .initial_backoff_secs
                        .saturating_mul(1u64 << shift)
                        .min(self.cfg.max_backoff_secs)
                        .max(1);
                    tokio::time::sleep(Duration::from_secs(backoff)).await;
                }
            }
        }
    }
}

enum Fetched {
    Envelope(Vec<u8>),
    NotModified,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedUrl {
    host: String,
    port: u16,
    base_path: String,
}

impl ParsedUrl {
    fn authority_header(&self) -> String {
        if self.port == 443 {
            self.host.clone()
        } else if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

fn parse_https_url(url: &str) -> Result<ParsedUrl, String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| format!("pull URL {url:?} must start with https://"))?;
    if rest.is_empty() {
        return Err(format!("pull URL {url:?} has no host"));
    }
    if rest.contains('@') || rest.contains('?') || rest.contains('#') {
        return Err(format!(
            "pull URL {url:?} must not contain userinfo, query or fragment"
        ));
    }
    let (authority, base) = match rest.split_once('/') {
        Some((a, b)) => (a, format!("/{}", b.trim_end_matches('/'))),
        None => (rest, String::new()),
    };
    if authority.is_empty() {
        return Err(format!("pull URL {url:?} has no host"));
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let (h, after) = stripped
            .split_once(']')
            .ok_or_else(|| format!("pull URL {url:?} has an unterminated IPv6 host"))?;
        let port = match after.strip_prefix(':') {
            Some(p) => p
                .parse::<u16>()
                .map_err(|_| format!("pull URL {url:?} has an invalid port"))?,
            None if after.is_empty() => 443,
            None => return Err(format!("pull URL {url:?} has junk after the IPv6 host")),
        };
        (h.to_string(), port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => {
                let port = p
                    .parse::<u16>()
                    .map_err(|_| format!("pull URL {url:?} has an invalid port"))?;
                if port == 0 {
                    return Err(format!("pull URL {url:?} has port 0"));
                }
                (h.to_string(), port)
            }
            Some(_) => (authority.to_string(), 443),
            None => (authority.to_string(), 443),
        }
    };
    if host.is_empty() {
        return Err(format!("pull URL {url:?} has no host"));
    }
    if port == 0 {
        return Err(format!("pull URL {url:?} has port 0"));
    }
    Ok(ParsedUrl {
        host,
        port,
        base_path: base,
    })
}

fn validate_metro(metro: &str) -> Result<(), String> {
    if metro.is_empty()
        || metro.len() > 64
        || !metro
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "invalid Probe Metro {metro:?}: use letters, digits, '-' or '_' only"
        ));
    }
    Ok(())
}

/// Deterministic jitter in `0..=max` seconds from the Metro and poll index,
/// so a fleet configured at the same interval does not poll in lockstep.
pub fn jitter_secs(metro: &str, poll_index: u64, max: u64) -> Duration {
    if max == 0 {
        return Duration::ZERO;
    }
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in metro.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    for b in poll_index.to_le_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    Duration::from_secs(hash % (max + 1))
}

fn active_config_sha256(config: &pingmesh_export::AgentConfig) -> Option<String> {
    serde_json::to_string(config)
        .ok()
        .map(|s| sha256_hex(s.as_bytes()))
}

#[derive(Debug)]
struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

async fn read_http_response<S: AsyncReadExt + Unpin>(
    stream: &mut S,
) -> Result<HttpResponse, String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let max_total = MAX_CONFIG_ENVELOPE_BYTES + MAX_RESPONSE_HEADER_BYTES + 1024;
    let mut header_end = None;
    loop {
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| format!("reading config response: {e}"))?;
        if n == 0 {
            break;
        }
        if buf.len() + n > max_total {
            return Err(format!(
                "oversize config response: more than {max_total} bytes"
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
        if header_end.is_none()
            && let Some(pos) = find_header_end(&buf)
        {
            header_end = Some(pos);
            let (head, body) = buf.split_at(pos + 4);
            if !head.is_ascii() {
                return Err("malformed HTTP response headers".into());
            }
            if let Some(len) = content_length(&String::from_utf8_lossy(head)) {
                if len > MAX_CONFIG_ENVELOPE_BYTES {
                    return Err(format!(
                        "oversize config response: Content-Length {len} exceeds {MAX_CONFIG_ENVELOPE_BYTES}"
                    ));
                }
                if body.len() >= len {
                    break;
                }
            }
        }
    }
    let Some(pos) = header_end else {
        return Err("malformed HTTP response: no header terminator".into());
    };
    let head = std::str::from_utf8(&buf[..pos])
        .map_err(|_| "malformed HTTP response: headers are not UTF-8".to_string())?;
    let status_line = head
        .lines()
        .next()
        .ok_or_else(|| "malformed HTTP response: empty".to_string())?;
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") {
        return Err(format!("unexpected HTTP response line {status_line:?}"));
    }
    let status = parts
        .next()
        .ok_or_else(|| format!("malformed HTTP status line {status_line:?}"))?
        .parse::<u16>()
        .map_err(|_| format!("malformed HTTP status line {status_line:?}"))?;
    let body = buf[pos + 4..].to_vec();
    if body.len() > MAX_CONFIG_ENVELOPE_BYTES {
        return Err(format!(
            "oversize config response: {} bytes exceeds {MAX_CONFIG_ENVELOPE_BYTES}",
            body.len()
        ));
    }
    Ok(HttpResponse { status, body })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn content_length(head: &str) -> Option<usize> {
    for line in head.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            return value.trim().parse::<usize>().ok();
        }
    }
    None
}

/// Test helper: a config with only the common fields filled in.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_parse_only_https_and_default_port_443() {
        let p = parse_https_url("https://controller.example").unwrap();
        assert_eq!(
            (p.host.as_str(), p.port, p.base_path.as_str()),
            ("controller.example", 443, "")
        );
        assert_eq!(p.authority_header(), "controller.example");
        let p = parse_https_url("https://controller.example:8443/base/").unwrap();
        assert_eq!(
            (p.host.as_str(), p.port, p.base_path.as_str()),
            ("controller.example", 8443, "/base")
        );
        assert_eq!(p.authority_header(), "controller.example:8443");
        let p = parse_https_url("https://[::1]:8443").unwrap();
        assert_eq!((p.host.as_str(), p.port), ("::1", 8443));
        assert_eq!(p.authority_header(), "[::1]:8443");
        assert!(parse_https_url("http://controller.example").is_err());
        assert!(parse_https_url("https://user@controller.example").is_err());
        assert!(parse_https_url("https://controller.example:0").is_err());
    }

    #[test]
    fn jitter_is_deterministic_bounded_and_varies_by_metro_and_poll() {
        let a = jitter_secs("ams", 0, 30);
        assert_eq!(a, jitter_secs("ams", 0, 30));
        assert!(a <= Duration::from_secs(30));
        assert_eq!(jitter_secs("ams", 0, 0), Duration::ZERO);
        let mut seen = std::collections::HashSet::new();
        for i in 0..20 {
            for metro in ["ams", "fra", "nrt", "syd", "lhr"] {
                let secs = jitter_secs(metro, i, 30).as_secs();
                assert!(secs <= 30);
                seen.insert(secs);
            }
        }
        assert!(seen.len() > 5, "jitter should spread the fleet: {seen:?}");
    }

    #[test]
    fn pull_config_validation_rejects_bad_identity_urls_and_empty_trust() {
        let base = AgentPullConfig {
            metro: "ams".into(),
            urls: vec!["https://127.0.0.1:8443".into()],
            ca_cert: PathBuf::from("/tmp/ca.pem"),
            token_file: PathBuf::from("/tmp/token"),
            trusted_keys: BTreeMap::from([("k".into(), "00".repeat(32))]),
            poll_interval_secs: 300,
            jitter_secs: 30,
            timeout_secs: 10,
            initial_backoff_secs: 5,
            max_backoff_secs: 300,
            required_management_ips: vec![],
            management_ssh_port: 22,
            shadow: false,
        };
        assert!(base.validate().is_ok());
        let bad = |f: &dyn Fn(&mut AgentPullConfig)| {
            let mut c = base.clone();
            f(&mut c);
            assert!(c.validate().is_err(), "{c:?}");
        };
        bad(&|c| c.metro = "../fra".into());
        bad(&|c| c.urls.clear());
        bad(&|c| c.urls = vec!["http://127.0.0.1".into()]);
        bad(&|c| c.trusted_keys.clear());
        bad(&|c| c.poll_interval_secs = 0);
        bad(&|c| c.management_ssh_port = 0);
    }

    #[test]
    fn malformed_http_response_is_refused_and_oversize_body_is_rejected() {
        // `read_http_response` is async over AsyncReadExt; exercise the pure
        // header/body parser logic through a small local future.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut good = &b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody"[..];
        let r = rt.block_on(read_http_response(&mut good)).unwrap();
        assert_eq!((r.status, r.body.as_slice()), (200, b"body".as_slice()));
        let mut bad = &b"not http"[..];
        assert!(rt.block_on(read_http_response(&mut bad)).is_err());
        let mut too_big = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            MAX_CONFIG_ENVELOPE_BYTES + 10
        )
        .into_bytes();
        too_big.extend(std::iter::repeat_n(b'x', 32));
        let mut slice = &too_big[..];
        let err = rt.block_on(read_http_response(&mut slice)).unwrap_err();
        assert!(err.contains("oversize"), "{err}");
    }
}
