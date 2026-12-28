//! The Controller's signed HTTPS config-pull endpoint and canonical config
//! store (issue #36, ADR-0017).
//!
//! Only the Primary publishes generations. Every generation is signed by the
//! Primary's Ed25519 key, written once into an immutable file named by
//! generation and payload digest, and copied atomically to `current.json`.
//! Both Controllers read the same canonical directory and serve its exact
//! `current.json` bytes, so the same logical generation is byte-identical
//! whichever Controller answers. A same-generation conflict (a fork) is
//! refused rather than served silently.
//!
//! The dedicated HTTPS listener requires a per-Probe bearer token (stored as
//! one file `<metro>.token`), TLS server authentication with a configured
//! certificate/CA, and bounded HTTP/1.1 requests. The served envelope is
//! additionally signed by the Primary, which is what the Agent ultimately
//! trusts.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use pingmesh_export::config_pull::{ConfigEnvelope, ConfigSigner, TrustedKeys, constant_time_eq};
use pingmesh_export::{AgentConfig, ConfigSourceState};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

use crate::config::ConfigPullConfig;
use crate::primary::PrimaryRole;

/// Maximum HTTP request headers accepted by the config endpoint.
const MAX_REQUEST_HEADER_BYTES: usize = 16 * 1024;
/// Per-connection TLS handshake timeout.
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Per-connection request read timeout.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Most concurrent TLS connections handled.
const MAX_CONNECTIONS: usize = 64;

/// The canonical, shared store of signed config generations on disk.
///
/// Layout: `<root>/<metro>/g<20-digit generation>-<payload sha256>.json` for
/// each immutable generation, plus `<root>/<metro>/current.json` containing
/// the exact bytes to serve. Publishing never overwrites an existing file;
/// a conflicting generation is refused.
#[derive(Clone, Debug)]
pub struct CanonicalStore {
    root: PathBuf,
    trusted: TrustedKeys,
}

impl CanonicalStore {
    /// Opens (creating if needed) the store directory and loads its trust set.
    pub fn open(root: impl Into<PathBuf>, trusted: TrustedKeys) -> Result<Self, String> {
        let root = root.into();
        std::fs::create_dir_all(&root)
            .map_err(|e| format!("creating config store {}: {e}", root.display()))?;
        Ok(Self { root, trusted })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn metro_dir(&self, metro: &str) -> PathBuf {
        self.root.join(metro)
    }

    fn generation_path(&self, metro: &str, generation: u64, payload_sha256: &str) -> PathBuf {
        self.metro_dir(metro).join(format!(
            "g{generation:020}-{}.json",
            &payload_sha256[..payload_sha256.len().min(16)]
        ))
    }

    fn current_path(&self, metro: &str) -> PathBuf {
        self.metro_dir(metro).join("current.json")
    }

    /// Scans a Metro's generation files, returning `(generation, payload_hash, path)`.
    fn generation_files(&self, metro: &str) -> Result<Vec<(u64, String, PathBuf)>, String> {
        let dir = self.metro_dir(metro);
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("listing {}: {e}", dir.display())),
        };
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| format!("listing {}: {e}", dir.display()))?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(rest) = name.strip_prefix('g').and_then(|n| n.strip_suffix(".json")) else {
                continue;
            };
            let Some((gen_text, hash)) = rest.split_once('-') else {
                continue;
            };
            let Ok(generation) = gen_text.parse::<u64>() else {
                continue;
            };
            out.push((generation, hash.to_string(), entry.path()));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        Ok(out)
    }

    /// The highest generation currently stored for `metro`, or 0.
    pub fn highest_generation(&self, metro: &str) -> Result<u64, String> {
        validate_metro(metro)?;
        let files = self.generation_files(metro)?;
        Ok(files.iter().map(|(g, _, _)| *g).max().unwrap_or(0))
    }

    /// Signs `config` as the next generation for `metro` and stores it.
    /// Primary only. Refuses a same-generation fork or an invalid envelope.
    pub fn publish(
        &self,
        role: &PrimaryRole,
        signer: &ConfigSigner,
        author: &str,
        metro: &str,
        issued_at: i64,
        config: &AgentConfig,
    ) -> Result<ConfigEnvelope, String> {
        let _ = role;
        validate_metro(metro)?;
        if config.metro != metro {
            return Err(format!(
                "AgentConfig.metro is {:?}, but publishing for {metro:?}",
                config.metro
            ));
        }
        let files = self.generation_files(metro)?;
        // Refuse a pre-existing fork: any generation with two different hashes.
        let mut by_gen: BTreeMap<u64, String> = BTreeMap::new();
        for (generation, hash, _) in &files {
            if let Some(previous) = by_gen.get(generation)
                && previous != hash
            {
                return Err(format!(
                    "config store for {metro} has forked generation {generation}: {previous} vs {hash}"
                ));
            }
            by_gen.insert(*generation, hash.clone());
        }
        let next = files.iter().map(|(g, _, _)| *g).max().unwrap_or(0) + 1;
        let envelope = signer
            .sign(metro, next, author, issued_at, config)
            .map_err(|e| e.to_string())?;
        let bytes = envelope.encode().map_err(|e| e.to_string())?;
        // Verify before writing anything: a signing key that does not match
        // `trusted_keys` must not leave an unverified generation file that
        // makes `serve_bytes` refuse the whole store.
        self.trusted
            .verify(&envelope, metro)
            .map_err(|e| format!("new generation failed verification: {e}"))?;
        let dir = self.metro_dir(metro);
        std::fs::create_dir_all(&dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
        let path = self.generation_path(metro, envelope.generation, &envelope.payload_sha256);
        write_new(&path, &bytes)
            .map_err(|e| format!("writing generation {}: {e}", path.display()))?;
        if let Err(e) = write_atomic(&self.current_path(metro), &bytes) {
            // Keep the immutable generation files and current.json consistent:
            // a leftover generation newer than current.json would make
            // serve_bytes (and so ensure_generation) fail closed forever.
            let cleanup = std::fs::remove_file(&path);
            let suffix = match cleanup {
                Ok(()) => String::new(),
                Err(ce) => format!(" (also failed to remove {}: {ce})", path.display()),
            };
            return Err(format!("updating current.json for {metro}: {e}{suffix}"));
        }
        Ok(envelope)
    }

    /// Returns the exact canonical bytes to serve for `metro`, or `None` if
    /// no generation was published. Refuses an unverifiable, inconsistent or
    /// forked store rather than serving a potentially wrong generation.
    pub fn serve_bytes(&self, metro: &str) -> Result<Option<Vec<u8>>, String> {
        validate_metro(metro)?;
        let current_path = self.current_path(metro);
        let bytes = match std::fs::read(&current_path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("reading {}: {e}", current_path.display())),
        };
        let env = ConfigEnvelope::decode(&bytes).map_err(|e| e.to_string())?;
        let verified = self
            .trusted
            .verify(&env, metro)
            .map_err(|e| format!("stored current config for {metro} failed verification: {e}"))?;
        if verified.envelope.metro != metro {
            return Err(format!("stored current config is not for {metro}"));
        }
        // Check every stored generation for same-generation forks, and ensure
        // current.json is not behind a newer stored generation.
        let files = self.generation_files(metro)?;
        let mut by_gen: BTreeMap<u64, String> = BTreeMap::new();
        for (generation, hash, path) in &files {
            if let Some(previous) = by_gen.get(generation)
                && previous != hash
            {
                return Err(format!(
                    "config store for {metro} has forked generation {generation}: {previous} vs {hash}"
                ));
            }
            by_gen.insert(*generation, hash.clone());
            let gen_bytes =
                std::fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
            let gen_env = ConfigEnvelope::decode(&gen_bytes)
                .map_err(|e| format!("reading stored generation {}: {e}", path.display()))?;
            if gen_env.generation != *generation || !gen_env.payload_sha256.starts_with(hash) {
                return Err(format!(
                    "stored generation file {} does not match its name",
                    path.display()
                ));
            }
        }
        let max_gen = by_gen.keys().next_back().copied().unwrap_or(0);
        if env.generation < max_gen {
            return Err(format!(
                "config store for {metro} has current generation {} behind stored generation {max_gen}",
                env.generation
            ));
        }
        let expected_name = self.generation_path(metro, env.generation, &env.payload_sha256);
        match std::fs::read(&expected_name) {
            Ok(gen_bytes) if gen_bytes == bytes => {}
            Ok(_) => {
                return Err(format!(
                    "current.json for {metro} does not match its immutable generation file"
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!(
                    "current.json for {metro} has no matching generation file"
                ));
            }
            Err(e) => return Err(format!("reading {}: {e}", expected_name.display())),
        }
        Ok(Some(bytes))
    }

    /// Current verified envelope (for status/tests).
    pub fn current(&self, metro: &str) -> Result<Option<ConfigSourceState>, String> {
        let Some(bytes) = self.serve_bytes(metro)? else {
            return Ok(None);
        };
        let env = ConfigEnvelope::decode(&bytes).map_err(|e| e.to_string())?;
        Ok(Some(ConfigSourceState::from_envelope(&env)))
    }
}

/// Per-Probe bearer-token authorisation. Each token lives in
/// `<tokens_dir>/<metro>.token`, re-read on every request so revocation or
/// rotation applies immediately.
#[derive(Clone, Debug)]
pub struct TokenStore {
    dir: PathBuf,
}

impl TokenStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Authorises `Authorization: Bearer <token>` for `metro`.
    pub fn authorize(&self, metro: &str, authorization: Option<&str>) -> bool {
        if validate_metro(metro).is_err() {
            return false;
        }
        let Some(header) = authorization else {
            return false;
        };
        let Some(token) = header
            .strip_prefix("Bearer ")
            .or_else(|| header.strip_prefix("bearer "))
        else {
            return false;
        };
        let token = token.trim();
        if token.is_empty() {
            return false;
        }
        let path = self.dir.join(format!("{metro}.token"));
        let expected = match std::fs::read_to_string(path) {
            Ok(s) => s.trim().to_string(),
            Err(_) => return false,
        };
        !expected.is_empty() && constant_time_eq(token.as_bytes(), expected.as_bytes())
    }
}

/// A request handler state shared by the HTTPS listener.
#[derive(Clone)]
struct Handler {
    store: CanonicalStore,
    tokens: TokenStore,
}

impl Handler {
    fn handle(&self, request: &[u8]) -> HttpResponse {
        let head = match std::str::from_utf8(request) {
            Ok(s) => s,
            Err(_) => return HttpResponse::text(400, "Bad Request", "malformed request"),
        };
        let mut lines = head.split("\r\n");
        let request_line = lines.next().unwrap_or("");
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("");
        let version = parts.next().unwrap_or("");
        if !version.starts_with("HTTP/1.") {
            return HttpResponse::text(400, "Bad Request", "unsupported HTTP version");
        }
        if method != "GET" {
            return HttpResponse::text(405, "Method Not Allowed", "GET only");
        }
        let mut headers: BTreeMap<String, String> = BTreeMap::new();
        for line in lines {
            if line.is_empty() {
                break;
            }
            let Some((name, value)) = line.split_once(':') else {
                return HttpResponse::text(400, "Bad Request", "malformed header");
            };
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
        let Some(metro) = target.strip_prefix("/agent/config/") else {
            return HttpResponse::text(404, "Not Found", "not found");
        };
        if metro.contains('/') || metro.contains('?') {
            return HttpResponse::text(404, "Not Found", "not found");
        }
        let auth = headers.get("authorization").map(String::as_str);
        if !self.tokens.authorize(metro, auth) {
            return HttpResponse::text(401, "Unauthorized", "unauthorized");
        }
        let bytes = match self.store.serve_bytes(metro) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return HttpResponse::text(404, "Not Found", "no config"),
            Err(e) => {
                eprintln!("pingmesh controller: config pull: {e}");
                return HttpResponse::text(503, "Service Unavailable", "config store unavailable");
            }
        };
        let env = match ConfigEnvelope::decode(&bytes) {
            Ok(e) => e,
            Err(_) => {
                return HttpResponse::text(503, "Service Unavailable", "config store unavailable");
            }
        };
        let etag = env.etag();
        let not_modified = headers.get("if-none-match").is_some_and(|value| {
            value.split(',').any(|candidate| {
                let candidate = candidate.trim();
                candidate == "*" || candidate == etag
            })
        });
        if not_modified {
            return HttpResponse {
                status: 304,
                reason: "Not Modified",
                body: Vec::new(),
                etag: Some(etag),
                generation: Some(env.generation),
            };
        }
        HttpResponse {
            status: 200,
            reason: "OK",
            body: bytes,
            etag: Some(etag),
            generation: Some(env.generation),
        }
    }
}

struct HttpResponse {
    status: u16,
    reason: &'static str,
    body: Vec<u8>,
    etag: Option<String>,
    generation: Option<u64>,
}

impl HttpResponse {
    fn text(status: u16, reason: &'static str, body: &str) -> Self {
        Self {
            status,
            reason,
            body: body.as_bytes().to_vec(),
            etag: None,
            generation: None,
        }
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n",
            self.status,
            self.reason,
            self.body.len()
        );
        if self.status == 200 {
            out = out.replace("Content-Type: text/plain", "Content-Type: application/json");
        }
        if let Some(etag) = &self.etag {
            out.push_str(&format!("ETag: {etag}\r\n"));
        }
        if let Some(generation) = self.generation {
            out.push_str(&format!("X-Config-Generation: {generation}\r\n"));
        }
        out.push_str("\r\n");
        let mut bytes = out.into_bytes();
        bytes.extend_from_slice(&self.body);
        bytes
    }
}

/// Builds the TLS listener handler from `[config_pull]`.
pub struct ConfigPullServer {
    handler: Handler,
    acceptor: TlsAcceptor,
}

impl ConfigPullServer {
    pub fn from_config(config: &ConfigPullConfig) -> Result<Self, String> {
        let storage_dir = config
            .storage_dir
            .clone()
            .ok_or_else(|| "config_pull.storage_dir is not configured".to_string())?;
        let cert_path = config
            .tls_cert
            .clone()
            .ok_or_else(|| "config_pull.tls_cert is not configured".to_string())?;
        let key_path = config
            .tls_key
            .clone()
            .ok_or_else(|| "config_pull.tls_key is not configured".to_string())?;
        let tokens_dir = config
            .tokens_dir
            .clone()
            .ok_or_else(|| "config_pull.tokens_dir is not configured".to_string())?;
        let mut trusted = TrustedKeys::new();
        for (id, key) in &config.trusted_keys {
            trusted
                .insert(id.clone(), key)
                .map_err(|e| format!("config_pull.trusted_keys: {e}"))?;
        }
        let store = CanonicalStore::open(storage_dir, trusted)?;
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&cert_path)
            .map_err(|e| format!("reading cert {}: {e}", cert_path.display()))?
            .collect::<Result<_, _>>()
            .map_err(|e| format!("parsing cert {}: {e}", cert_path.display()))?;
        if certs.is_empty() {
            return Err(format!(
                "cert {} contains no certificates",
                cert_path.display()
            ));
        }
        let key = PrivateKeyDer::from_pem_file(&key_path)
            .map_err(|e| format!("reading key {}: {e}", key_path.display()))?;
        let tls = ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("configuring TLS: {e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("configuring TLS: {e}"))?;
        Ok(Self {
            handler: Handler {
                store,
                tokens: TokenStore::new(tokens_dir),
            },
            acceptor: TlsAcceptor::from(Arc::new(tls)),
        })
    }

    /// Accepts connections on `listener` until its task is aborted.
    pub async fn serve(self, listener: TcpListener) {
        let semaphore = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        loop {
            let (tcp, _peer) = match listener.accept().await {
                Ok(pair) => pair,
                Err(e) => {
                    eprintln!("pingmesh controller: config pull accept: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let Ok(permit) = semaphore.clone().try_acquire_owned() else {
                drop(tcp);
                continue;
            };
            let acceptor = self.acceptor.clone();
            let handler = self.handler.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let mut stream =
                    match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await {
                        Ok(Ok(s)) => s,
                        Ok(Err(e)) => {
                            eprintln!("pingmesh controller: config pull TLS handshake failed: {e}");
                            return;
                        }
                        Err(_) => {
                            eprintln!("pingmesh controller: config pull TLS handshake timed out");
                            return;
                        }
                    };
                let request =
                    match tokio::time::timeout(REQUEST_TIMEOUT, read_request(&mut stream)).await {
                        Ok(Ok(r)) => r,
                        Ok(Err(e)) => {
                            eprintln!("pingmesh controller: config pull request: {e}");
                            return;
                        }
                        Err(_) => {
                            eprintln!("pingmesh controller: config pull request timed out");
                            return;
                        }
                    };
                let response = handler.handle(&request);
                let bytes = response.encode();
                let _ =
                    tokio::time::timeout(Duration::from_secs(5), stream.write_all(&bytes)).await;
                let _ = stream.shutdown().await;
            });
        }
    }
}

/// Opens the canonical store configured in `[config_pull]`, loading its
/// trusted signing keys.
pub fn store_from_config(config: &ConfigPullConfig) -> Result<CanonicalStore, String> {
    let storage_dir = config
        .storage_dir
        .clone()
        .ok_or_else(|| "config_pull.storage_dir is not configured".to_string())?;
    let trusted = trusted_keys_from_config(config)?;
    CanonicalStore::open(storage_dir, trusted)
}

/// Loads the trust set from `[config_pull].trusted_keys`.
pub fn trusted_keys_from_config(config: &ConfigPullConfig) -> Result<TrustedKeys, String> {
    let mut trusted = TrustedKeys::new();
    for (id, key) in &config.trusted_keys {
        trusted
            .insert(id.clone(), key)
            .map_err(|e| format!("config_pull.trusted_keys: {e}"))?;
    }
    Ok(trusted)
}

/// Loads the Primary's signing key from `[config_pull].signing_key_file`.
pub fn signer_from_config(config: &ConfigPullConfig) -> Result<ConfigSigner, String> {
    let key_file = config
        .signing_key_file
        .clone()
        .ok_or_else(|| "config_pull.signing_key_file is not configured".to_string())?;
    let key_id = config
        .signing_key_id
        .clone()
        .ok_or_else(|| "config_pull.signing_key_id is not configured".to_string())?;
    let seed_text = std::fs::read_to_string(&key_file)
        .map_err(|e| format!("reading signing key {}: {e}", key_file.display()))?;
    let seed_bytes = pingmesh_export::config_pull::hex_decode(seed_text.trim())
        .map_err(|e| format!("signing key {}: {e}", key_file.display()))?;
    let seed: [u8; 32] = seed_bytes.as_slice().try_into().map_err(|_| {
        format!(
            "signing key {} must be exactly 32 bytes in hex (64 characters)",
            key_file.display()
        )
    })?;
    ConfigSigner::from_seed(key_id, &seed).map_err(|e| format!("signing key: {e}"))
}

/// Signs and publishes the next generation from a loaded Controller config.
/// Requires `primary = true` and a configured signing key. Used by
/// `pingmesh controller publish-config` and by integration tests.
pub fn publish_from_config(
    config: &crate::config::ControllerConfig,
    metro: &str,
    agent_config: &AgentConfig,
    issued_at: i64,
) -> Result<ConfigEnvelope, String> {
    let role = PrimaryRole::from_config(config)
        .ok_or_else(|| "only the Primary may publish a config generation".to_string())?;
    let pc = &config.config_pull;
    let author = pc
        .author
        .clone()
        .ok_or_else(|| "config_pull.author is not configured".to_string())?;
    let signer = signer_from_config(pc)?;
    let store = store_from_config(pc)?;
    store.publish(&role, &signer, &author, metro, issued_at, agent_config)
}

/// Publishes `agent_config` as a new generation for `metro` only when the
/// canonical store's current generation has a different payload. Used by
/// fleet reconciliation in `dual`/`pull` distribution modes so repeated
/// rounds are idempotent. Returns the published envelope, if any.
pub fn ensure_generation(
    config: &crate::config::ControllerConfig,
    metro: &str,
    agent_config: &AgentConfig,
    issued_at: i64,
) -> Result<Option<ConfigEnvelope>, String> {
    let pc = &config.config_pull;
    let store = store_from_config(pc)?;
    if let Some(current) = store.current(metro)? {
        if let Some(bytes) = store.serve_bytes(metro)? {
            let env = ConfigEnvelope::decode(&bytes).map_err(|e| e.to_string())?;
            if env.payload == serde_json::to_string(agent_config).map_err(|e| e.to_string())?
                && current.generation > 0
            {
                return Ok(None);
            }
        }
    }
    publish_from_config(config, metro, agent_config, issued_at).map(Some)
}

/// Binds the configured listener and spawns its accept loop, returning the
/// bound address and task handle. Used by `controller run` and tests.
pub async fn spawn_configured(
    config: ConfigPullConfig,
) -> Result<(SocketAddr, JoinHandle<()>), String> {
    let bind = config
        .bind
        .ok_or_else(|| "config_pull.bind is not configured".to_string())?;
    spawn_bound(&config, bind).await
}

/// Like [`spawn_configured`], for a test-chosen bind address (port 0 allowed).
pub async fn spawn_bound(
    config: &ConfigPullConfig,
    bind: SocketAddr,
) -> Result<(SocketAddr, JoinHandle<()>), String> {
    let server = ConfigPullServer::from_config(config)?;
    let listener = TcpListener::bind(bind)
        .await
        .map_err(|e| format!("binding {bind}: {e}"))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("local address: {e}"))?;
    Ok((addr, tokio::spawn(server.serve(listener))))
}

async fn read_request<S: AsyncReadExt + Unpin>(stream: &mut S) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| format!("reading request: {e}"))?;
        if n == 0 {
            return Err("connection closed before request headers".into());
        }
        if buf.len() + n > MAX_REQUEST_HEADER_BYTES {
            return Err(format!("request exceeds {MAX_REQUEST_HEADER_BYTES} bytes"));
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            return Ok(buf[..pos + 4].to_vec());
        }
    }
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

fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, CanonicalStore, ConfigSigner, TrustedKeys) {
        let dir = tempfile::tempdir().unwrap();
        let signer = ConfigSigner::from_seed("ewr-2026", &[7u8; 32]).unwrap();
        let mut trusted = TrustedKeys::new();
        trusted
            .insert("ewr-2026", &signer.public_key_hex())
            .unwrap();
        let store = CanonicalStore::open(dir.path(), trusted.clone()).unwrap();
        (dir, store, signer, trusted)
    }

    fn cfg(metro: &str) -> AgentConfig {
        AgentConfig {
            metro: metro.into(),
            tcp_port: 7070,
            udp_port: 7071,
            peers: vec![],
            limits: Default::default(),
            firewall: None,
            early_traces: None,
        }
    }

    #[test]
    fn token_store_authorises_only_the_matching_metro_token() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ams.token"), "secret-ams\n").unwrap();
        let tokens = TokenStore::new(dir.path());
        assert!(tokens.authorize("ams", Some("Bearer secret-ams")));
        assert!(!tokens.authorize("ams", Some("Bearer secret-fra")));
        assert!(!tokens.authorize("ams", Some("secret-ams")));
        assert!(!tokens.authorize("fra", Some("Bearer secret-ams")));
        assert!(!tokens.authorize("../ams", Some("Bearer secret-ams")));
    }

    #[test]
    fn handler_serves_only_authorised_config_and_supports_etag_304() {
        let (_dir, store, signer, _trusted) = fixture();
        let role = PrimaryRole::from_config(&crate::config::ControllerConfig::from_toml(
            "primary = true\n[http]\nbind=\"127.0.0.1:0\"\n[clickhouse]\nurl=\"http://127.0.0.1:1\"\ndatabase=\"x\"\n",
        ).unwrap()).unwrap();
        let env = store
            .publish(&role, &signer, "ewr", "ams", 1_786_000_000, &cfg("ams"))
            .unwrap();
        let tokens_dir = tempfile::tempdir().unwrap();
        std::fs::write(tokens_dir.path().join("ams.token"), "tok").unwrap();
        let handler = Handler {
            store,
            tokens: TokenStore::new(tokens_dir.path()),
        };
        let req = |path: &str, auth: Option<&str>, inm: Option<&str>| {
            let mut s = format!("GET {path} HTTP/1.1\r\nHost: x\r\n");
            if let Some(a) = auth {
                s += &format!("Authorization: {a}\r\n");
            }
            if let Some(i) = inm {
                s += &format!("If-None-Match: {i}\r\n");
            }
            s += "\r\n";
            s.into_bytes()
        };
        assert_eq!(
            handler.handle(&req("/agent/config/ams", None, None)).status,
            401
        );
        assert_eq!(
            handler
                .handle(&req("/agent/config/ams", Some("Bearer bad"), None))
                .status,
            401
        );
        assert_eq!(
            handler
                .handle(&req("/agent/config/fra", Some("Bearer tok"), None))
                .status,
            401
        );
        // An authenticated Metro with no published config is 404.
        let fra_dir = tempfile::tempdir().unwrap();
        std::fs::write(fra_dir.path().join("fra.token"), "fra-tok").unwrap();
        let handler_with_fra = Handler {
            store: handler.store.clone(),
            tokens: TokenStore::new(fra_dir.path()),
        };
        assert_eq!(
            handler_with_fra
                .handle(&req("/agent/config/fra", Some("Bearer fra-tok"), None))
                .status,
            404
        );
        let ok = handler.handle(&req("/agent/config/ams", Some("Bearer tok"), None));
        assert_eq!(ok.status, 200);
        let body = ok.encode();
        let sep = body.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let body_bytes = &body[sep + 4..];
        assert_eq!(ConfigEnvelope::decode(body_bytes).unwrap(), env);
        let etag = env.etag();
        let nm = handler.handle(&req("/agent/config/ams", Some("Bearer tok"), Some(&etag)));
        assert_eq!(nm.status, 304);
        assert!(nm.body.is_empty());
        assert_eq!(nm.generation, Some(1));

        // Publishing generation 2 with the identical payload changes the
        // ETag, so a conditional request at generation 1 gets the new body
        // (200) rather than a 304 that would hide the newer generation.
        let env2 = handler
            .store
            .publish(&role, &signer, "ewr", "ams", 1_786_000_100, &cfg("ams"))
            .unwrap();
        assert_eq!(env2.generation, 2);
        assert_eq!(env2.payload_sha256, env.payload_sha256);
        assert_ne!(env2.etag(), etag);
        let newer = handler.handle(&req("/agent/config/ams", Some("Bearer tok"), Some(&etag)));
        assert_eq!(newer.status, 200);
        assert_eq!(ConfigEnvelope::decode(&newer.body).unwrap().generation, 2);
        assert_eq!(newer.generation, Some(2));
        let nm2 = handler.handle(&req(
            "/agent/config/ams",
            Some("Bearer tok"),
            Some(&env2.etag()),
        ));
        assert_eq!(nm2.status, 304);
    }

    #[test]
    fn publishing_is_monotonic_and_never_overwrites() {
        let (_dir, store, signer, _) = fixture();
        let role = PrimaryRole::from_config(&crate::config::ControllerConfig::from_toml(
            "primary = true\n[http]\nbind=\"127.0.0.1:0\"\n[clickhouse]\nurl=\"http://127.0.0.1:1\"\ndatabase=\"x\"\n",
        ).unwrap()).unwrap();
        let g1 = store
            .publish(&role, &signer, "ewr", "ams", 100, &cfg("ams"))
            .unwrap();
        let g2 = store
            .publish(&role, &signer, "ewr", "ams", 101, &cfg("ams"))
            .unwrap();
        assert_eq!((g1.generation, g2.generation), (1, 2));
        assert_eq!(store.highest_generation("ams").unwrap(), 2);
        let served = store.serve_bytes("ams").unwrap().unwrap();
        assert_eq!(ConfigEnvelope::decode(&served).unwrap().generation, 2);
    }

    #[test]
    fn ensure_generation_is_idempotent_for_the_same_config_and_publishes_changes() {
        let dir = tempfile::tempdir().unwrap();
        let signer = ConfigSigner::from_seed("ewr-2026", &[8u8; 32]).unwrap();
        let pub_key = signer.public_key_hex();
        let seed_file = dir.path().join("seed");
        std::fs::write(&seed_file, signer.seed_hex()).unwrap();
        let tls = std::path::Path::new("unused");
        let toml = format!(
            r#"primary = true
[http]
bind = "127.0.0.1:0"
[clickhouse]
url = "http://127.0.0.1:1"
database = "x"
[config_pull]
bind = "127.0.0.1:0"
storage_dir = "{}"
tls_cert = "{}"
tls_key = "{}"
tokens_dir = "{}"
signing_key_file = "{}"
signing_key_id = "ewr-2026"
author = "ewr"
distribution = "dual"
[config_pull.trusted_keys]
"ewr-2026" = "{pub_key}"
"#,
            dir.path().join("store").display(),
            tls.display(),
            tls.display(),
            dir.path().display(),
            seed_file.display(),
        );
        let controller = crate::config::ControllerConfig::from_toml(&toml).unwrap();
        let a = cfg("ams");
        assert_eq!(
            super::ensure_generation(&controller, "ams", &a, 100)
                .unwrap()
                .unwrap()
                .generation,
            1
        );
        assert!(
            super::ensure_generation(&controller, "ams", &a, 101)
                .unwrap()
                .is_none()
        );
        let mut b = cfg("ams");
        b.tcp_port = 7073;
        assert_eq!(
            super::ensure_generation(&controller, "ams", &b, 102)
                .unwrap()
                .unwrap()
                .generation,
            2
        );
        let c = cfg("ams");
        assert_eq!(
            super::ensure_generation(&controller, "ams", &c, 103)
                .unwrap()
                .unwrap()
                .generation,
            3
        );
        assert!(
            super::ensure_generation(&controller, "ams", &c, 104)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn publish_verifies_against_trusted_keys_before_writing_a_generation_file() {
        let dir = tempfile::tempdir().unwrap();
        let signer = ConfigSigner::from_seed("ewr-2026", &[7u8; 32]).unwrap();
        // A typo in trusted_keys: the key id exists, but names another key.
        let other = ConfigSigner::from_seed("ewr-2026", &[8u8; 32]).unwrap();
        let mut trusted = TrustedKeys::new();
        trusted.insert("ewr-2026", &other.public_key_hex()).unwrap();
        let store = CanonicalStore::open(dir.path(), trusted).unwrap();
        let role = PrimaryRole::from_config(
            &crate::config::ControllerConfig::from_toml(
                "primary = true\n[http]\nbind=\"127.0.0.1:0\"\n[clickhouse]\nurl=\"http://127.0.0.1:1\"\ndatabase=\"x\"\n",
            )
            .unwrap(),
        )
        .unwrap();
        let err = store
            .publish(&role, &signer, "ewr", "ams", 100, &cfg("ams"))
            .unwrap_err();
        assert!(err.contains("failed verification"), "{err}");
        // No generation file or current.json was created, so the store is
        // still empty and serve_bytes/highest_generation do not fail closed.
        assert_eq!(store.highest_generation("ams").unwrap(), 0);
        assert!(store.serve_bytes("ams").unwrap().is_none());
        assert!(
            store.generation_files("ams").unwrap().is_empty(),
            "failed publish left a generation file"
        );
    }

    #[test]
    fn a_failed_current_write_cleans_up_the_unreferenced_generation_file() {
        let (dir, store, signer, _) = fixture();
        let role = PrimaryRole::from_config(
            &crate::config::ControllerConfig::from_toml(
                "primary = true\n[http]\nbind=\"127.0.0.1:0\"\n[clickhouse]\nurl=\"http://127.0.0.1:1\"\ndatabase=\"x\"\n",
            )
            .unwrap(),
        )
        .unwrap();
        // Make the atomic rename to current.json fail (a directory in its
        // place), while leaving the Metro directory writable.
        std::fs::create_dir_all(dir.path().join("ams").join("current.json")).unwrap();
        let err = store
            .publish(&role, &signer, "ewr", "ams", 100, &cfg("ams"))
            .unwrap_err();
        assert!(err.contains("updating current.json"), "{err}");
        assert!(
            store.generation_files("ams").unwrap().is_empty(),
            "failed current write left an orphaned generation file"
        );
    }

    #[test]
    fn a_same_generation_fork_in_the_store_is_refused_rather_than_served() {
        let (dir, store, signer, _) = fixture();
        let role = PrimaryRole::from_config(&crate::config::ControllerConfig::from_toml(
            "primary = true\n[http]\nbind=\"127.0.0.1:0\"\n[clickhouse]\nurl=\"http://127.0.0.1:1\"\ndatabase=\"x\"\n",
        ).unwrap()).unwrap();
        let g1 = store
            .publish(&role, &signer, "ewr", "ams", 100, &cfg("ams"))
            .unwrap();
        // Simulate a merged copy from another store with a different payload
        // at the same generation.
        let mut other = cfg("ams");
        other.tcp_port = 7072;
        let fork = signer.sign("ams", 1, "fra", 101, &other).unwrap();
        let path = dir.path().join("ams").join(format!(
            "g00000000000000000001-{}.json",
            &fork.payload_sha256[..16]
        ));
        std::fs::write(path, fork.encode().unwrap()).unwrap();
        let err = store.serve_bytes("ams").unwrap_err();
        assert!(err.contains("forked generation 1"), "{err}");
        assert_eq!(g1.generation, 1);
    }
}
