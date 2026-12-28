//! Controller configuration, read from a TOML file.
//!
//! ```toml
//! primary = true                # optional, default false; see below
//!
//! [http]
//! bind = "10.0.0.5:8080"        # internal address; the UI has no auth
//! allowed_hosts = ["pingmesh.example.net"]  # optional; extra Host names allowed for mutating requests
//!                               # (IP literals and localhost are always allowed)
//! server_timing = false         # optional; add Server-Timing and a JSON request log (issue #38)
//!
//! [clickhouse]
//! url = "http://127.0.0.1:8123"
//! database = "pingmesh"
//! user = "pingmesh"             # optional
//! password = "secret"           # optional
//!
//! [collector]
//! interval_secs = 15            # optional, default 15; the Matrix shows a
//!                               # Window from interval_secs + 10 s after it ends
//! checkpoint_interval_secs = 60 # optional, default 60; how often cursors and
//!                               # last-pull times are batched to ClickHouse
//!
//! [ssh]                         # how Agents are reached; the whole section is optional
//! identity_file = "/etc/pingmesh/id_ed25519"       # default: ssh's own choice
//! port = 22                                        # default: ssh's own choice
//! known_hosts_file = "/etc/pingmesh/known_hosts"   # default: ~/.ssh/known_hosts
//! host_key_checking = "yes"     # "yes" (default), "accept-new" or "no"
//! connect_timeout_secs = 10     # default 10
//! command_timeout_secs = 10     # default 10; a hung Probe cannot stall a round
//! agent_command = "/usr/local/bin/pingmesh"        # default
//! state_dir = "/var/lib/pingmesh-agent"            # default (the shipped unit's), for every Probe
//! agent_unit_path = "/etc/systemd/system/pingmesh-agent.service" # default
//! systemctl_command = "systemctl"                  # default
//! install_timeout_secs = 300    # default; installing copies the binary
//!
//! [[probes]]
//! metro = "ewr"
//! address = "root@203.0.113.10" # what ssh connects to
//! ipv6 = "2001:db8::10"         # the Probe's IPv6 address, if it has one
//!
//! [[probes]]
//! metro = "fra"
//! address = "root@203.0.113.20"
//! state_dir = "/srv/pingmesh"   # optional: this Probe's Agent state dir
//! ```
//!
//! Each pull runs `ssh ... <address> <agent_command> agent export
//! --state-dir <state_dir> --since <cursor>`, non-interactively (BatchMode),
//! so the identity file must not need a passphrase and the host key must
//! already be in `known_hosts_file` (unless `host_key_checking` is relaxed).
//!
//! Optionally, `[thresholds]` changes how Pairs are coloured (ADR-0004).
//! Every key is optional; these are the defaults:
//!
//! ```toml
//! [thresholds]
//! baseline_days = 7              # Baseline: p50 of the trailing N days' merged histograms
//! yellow_latency_pct = 10.0      # yellow if p50 > Baseline + max(10%, 5 ms) ...
//! yellow_latency_floor_ms = 5.0
//! yellow_loss_pct = 0.5          # ... or loss > 0.5%
//! red_latency_pct = 25.0         # red if p50 > Baseline + max(25%, 15 ms) ...
//! red_latency_floor_ms = 15.0
//! red_loss_pct = 1.0             # ... or loss > 1%
//! loss_windows = 15              # TCP and ICMP loss is judged over this many trailing Windows
//! loss_min_pings = 300           # ...and not at all until the span holds this many Pings
//! loss_recent_windows = 5        # ...and only while a Ping was lost in the last N Windows (0 = off)
//! icmp_loss_factor = 3.0         # ICMP loss limits are the limits above times this
//! payload_loss_windows = 10      # Payload loss is judged over this many trailing Windows
//! host_suspect_steal_pct = 10.0  # a Probe is Host-suspect above this CPU steal
//! clock_suspect_offset_ms = 5.0  # a Probe is Clock-suspect above this clock offset
//! clock_error_ms = 2.0           # combined error of the two Probes' clocks (ms)
//! clock_error_fraction = 0.1     # withhold one-way delay when the error is over this fraction of it
//! ```
//!
//! Optionally, `[web]` customises the page:
//!
//! ```toml
//! [web]
//! logo_path = "/etc/pingmesh/vultr-logo.svg" # optional; default: text wordmark
//! ```
//!
//! `[fleet]` says where the Probes come from, the Inventory: by default a
//! CSV file maintained by hand, or the Vultr API (see [`FleetConfig`] and
//! [`crate::inventory`]). The Inventory's Probes come after the
//! `[[probes]]`, in Inventory order, each with its Metro's `continent`.
//!
//! `[[probes]]` is the older, static way to list Probes: they are pulled,
//! but never installed or sent peer lists, and have no Inventory row. A
//! Metro in both is the `[[probes]]` entry. New deployments should use the
//! CSV Inventory and leave `[[probes]]` out. A Controller that only has
//! `[[probes]]` still reads the CSV Inventory every round and reports a
//! missing file on the Probe list; a file holding only the header row is
//! an empty Inventory.
//!
//! Probes appear in every view grouped by `continent` (an optional key of
//! each `[[probes]]` entry, e.g. `continent = "Europe"`): Metros are
//! alphabetical within each continent, continents come in a fixed canonical
//! order (see [`crate::order`]), and Probes without a continent are last.
//! Use the shipped table's capitalisation for the six canonical names; an
//! empty `continent` is refused, omit the key instead. A Probe without
//! `ipv6` is in the IPv4 Mesh only: in the IPv6 Matrix its row and column
//! are `not_applicable`.
//!
//! `primary` (a top-level key, so before the first `[section]`) makes this
//! Controller the Primary (ADR-0003): the only Controller that may change
//! things, starting with recording Transitions. Set it on exactly one
//! Controller; to move the role, take it off one and put it on the other,
//! then restart both. A Controller without it only collects and serves.
//!
//! # Query lifecycle keys (issue #69, ADR-0021)
//!
//! Every new key is optional, validated positive, and listed here with its
//! defaults. Releases run with no new keys (defaults only). Because the
//! config structs use `#[serde(deny_unknown_fields)]`, rolling back to an
//! older Controller binary REQUIRES removing all 12 new keys from the config
//! before starting it:
//!
//! ```toml
//! [triage]
//! day_timeout_ms = 25000          # hard GET deadline for narrowed 24h Triage
//! every_pair_timeout_ms = 60000   # ?read=every-pair diagnostic budget
//!
//! [http]
//! read_timeout_ms = 30000         # GET deadline for other interactive reads
//! slow_request_ms = 5000          # structured slow-request threshold
//! cancel_grace_ms = 250           # grace before a cancelled GET returns 504
//!
//! [clickhouse]
//! connect_timeout_ms = 2000
//! read_timeout_ms = 120000        # background/collector/alert/warm/POST reads
//! write_timeout_ms = 120000
//! ddl_timeout_ms = 300000
//! migration_timeout_ms = 21600000 # partition-copy server deadline (6 h)
//! slow_query_ms = 1000
//! cancel_timeout_ms = 2000        # exact-ID KILL cleanup budget
//! ```

use std::collections::BTreeMap;
use std::net::{Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ControllerConfig {
    /// This Controller is the Primary (ADR-0003): the only one that may
    /// change things. See [`crate::primary`]. Default `false`.
    #[serde(default)]
    pub primary: bool,
    pub http: HttpConfig,
    pub clickhouse: ClickHouseConfig,
    #[serde(default)]
    pub collector: CollectorConfig,
    #[serde(default)]
    pub thresholds: Thresholds,
    #[serde(default)]
    pub web: WebConfig,
    #[serde(default)]
    pub ssh: SshConfig,
    /// Hand-listed Probes. With a `[fleet]`, the Cloud's Probes are added
    /// to these (see [`FleetConfig`]); without one, these are all of them.
    #[serde(default)]
    pub probes: Vec<ProbeConfig>,
    /// The wanted fleet, managed through the Cloud interface.
    #[serde(default)]
    pub fleet: FleetConfig,
    /// Alerts to webhooks (Primary only), see [`AlertsConfig`].
    #[serde(default)]
    pub alerts: AlertsConfig,
    /// Path traces (Primary only), see [`TracesConfig`].
    #[serde(default)]
    pub traces: TracesConfig,
    /// The Triage view's day range, see [`TriageConfig`].
    #[serde(default)]
    pub triage: TriageConfig,
    /// Signed HTTPS configuration pull (issue #36, ADR-0017). Disabled when
    /// the `bind` is absent, so existing Controllers keep SSH push only.
    #[serde(default)]
    pub config_pull: ConfigPullConfig,
}

/// `[triage]`: the Triage view's 24-hour range. Every key is optional.
///
/// ```toml
/// [triage]
/// episode_gap_windows = 5   # a run broken by fewer Healthy Windows than this is one Episode
/// episode_limit = 20        # at most this many Episodes are listed, with a count of the rest
/// unreachable_weight = 10   # an Episode scores the sum of its Windows' weights ...
/// red_weight = 4
/// yellow_weight = 1
/// stale_weight = 2          # ... and a Stale Probe Episode's Windows score this
/// ```
///
/// The weights say roughly how much one minute of each state is worth
/// looking at, so that severity integrated over time decides the order: a
/// Metro Unreachable for ten minutes (100) outranks a Pair yellow for half
/// an hour (30). They are a starting point, and this section exists so they
/// can be tuned without a release.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct TriageConfig {
    /// An Episode is a run of Windows in which a subject was not Healthy.
    /// A run broken by fewer than this many Healthy (or unmeasured)
    /// Windows is one Episode, not two, so a flapping Pair reads as one
    /// issue; those Windows belong to the Episode and score nothing. 1
    /// turns the merging off.
    pub episode_gap_windows: u32,
    /// At most this many Episodes are listed; the rest are counted.
    pub episode_limit: u32,
    /// What one Window of each state adds to an Episode's score.
    pub unreachable_weight: u32,
    pub red_weight: u32,
    pub yellow_weight: u32,
    /// What one Window of a **Stale Probe** Episode adds to its score. A
    /// Stale Window stays quiet inside a Pair Episode (this Controller's
    /// own gap is not evidence of a fault, and the Now range does not count
    /// a Stale Pair as bad); it is the Probe whose row is unknown that
    /// carries the weight.
    pub stale_weight: u32,
    /// Hard deadline, in milliseconds, for the narrowed 24h Triage read
    /// (`GET /triage?range=24h` and `GET /api/episodes`). The request
    /// returns a bounded 504 if it cannot finish within this budget.
    /// Default 25000; tighten to 10000 only after the loaded benchmark has
    /// headroom.
    #[serde(default = "default_triage_day_timeout_ms")]
    pub day_timeout_ms: u64,
    /// Hard deadline, in milliseconds, for an explicit `?read=every-pair`
    /// 24h Triage read. The every-pair oracle may take longer than the
    /// narrowed read, so it has its own budget. Default 60000.
    #[serde(default = "default_triage_every_pair_timeout_ms")]
    pub every_pair_timeout_ms: u64,
}

fn default_triage_day_timeout_ms() -> u64 {
    25_000
}
fn default_triage_every_pair_timeout_ms() -> u64 {
    60_000
}

impl Default for TriageConfig {
    fn default() -> Self {
        Self {
            episode_gap_windows: 5,
            episode_limit: 20,
            unreachable_weight: 10,
            red_weight: 4,
            yellow_weight: 1,
            stale_weight: 2,
            day_timeout_ms: default_triage_day_timeout_ms(),
            every_pair_timeout_ms: default_triage_every_pair_timeout_ms(),
        }
    }
}

impl TriageConfig {
    fn check(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.episode_gap_windows >= 1,
            "triage.episode_gap_windows must be at least 1"
        );
        anyhow::ensure!(
            self.episode_limit >= 1,
            "triage.episode_limit must be at least 1"
        );
        anyhow::ensure!(
            self.day_timeout_ms > 0,
            "triage.day_timeout_ms must be positive"
        );
        anyhow::ensure!(
            self.every_pair_timeout_ms > 0,
            "triage.every_pair_timeout_ms must be positive"
        );
        Ok(())
    }
}

/// How the Primary distributes Agent config when `[config_pull]` is enabled.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ConfigDistribution {
    /// Unchanged: SSH `apply-config` only; the HTTPS endpoint may still be
    /// enabled for shadow/read-only checks.
    #[default]
    Ssh,
    /// Publish each signed generation and keep SSH `apply-config` as rollback.
    Dual,
    /// Publish only; do not call `apply-config` from fleet reconciliation.
    Pull,
}

/// `[config_pull]`: signed HTTPS configuration pull (issue #36, ADR-0017).
/// Every key is optional; when `bind` is absent the feature is off and the
/// Controller only serves its normal UI and SSH collection.
///
/// ```toml
/// [config_pull]
/// bind = "0.0.0.0:8443"                  # dedicated HTTPS listener (opt-in)
/// storage_dir = "/var/lib/pingmesh/config-generations" # canonical shared store
/// tls_cert = "/etc/pingmesh/config-pull.crt"
/// tls_key = "/etc/pingmesh/config-pull.key"
/// tokens_dir = "/etc/pingmesh/agent-tokens" # one <metro>.token file per Probe
///
/// # Trusted signing keys (key_id -> Ed25519 public key hex). Both Controllers
/// # carry the same trust set so they serve and verify the same generations.
/// [config_pull.trusted_keys]
/// "ewr-2026" = "0123...abcd"
///
/// # Primary only: where the Ed25519 seed (32 bytes hex) lives, and who signs.
/// signing_key_file = "/etc/pingmesh/config-signing.seed"
/// signing_key_id = "ewr-2026"
/// author = "ewr"
/// ```
///
/// Both Controllers must point at the same replicated `storage_dir` (or a
/// synced copy) so they serve byte-identical generations and a manual Primary
/// failover cannot silently fork one. Only the Primary may hold the signing
/// key; a non-Primary config that names one is refused at load.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct ConfigPullConfig {
    /// Dedicated HTTPS listener address. Absent means config pull is off.
    pub bind: Option<SocketAddr>,
    /// Canonical directory holding immutable generation files and `current.json`.
    pub storage_dir: Option<PathBuf>,
    /// PEM certificate (full chain) for the HTTPS listener.
    pub tls_cert: Option<PathBuf>,
    /// PEM private key for the HTTPS listener.
    pub tls_key: Option<PathBuf>,
    /// Directory of per-Probe bearer tokens, one file `<metro>.token`.
    pub tokens_dir: Option<PathBuf>,
    /// Trusted signing keys, key_id -> 32-byte Ed25519 public key hex.
    pub trusted_keys: BTreeMap<String, String>,
    /// Primary only: file holding the 32-byte Ed25519 signing seed in hex.
    pub signing_key_file: Option<PathBuf>,
    /// Primary only: key id matching an entry in `trusted_keys`.
    pub signing_key_id: Option<String>,
    /// Primary only: Controller identity recorded in `author`.
    pub author: Option<String>,
    /// How the Primary distributes config while `bind` is enabled:
    /// `"ssh"` (default, unchanged behaviour), `"dual"` (publish signed
    /// generations and keep pushing over SSH for rollback), or `"pull"`
    /// (publish only; SSH push retired for peer-list/config distribution).
    pub distribution: ConfigDistribution,
}

impl Default for ConfigPullConfig {
    fn default() -> Self {
        Self {
            bind: None,
            storage_dir: None,
            tls_cert: None,
            tls_key: None,
            tokens_dir: None,
            trusted_keys: BTreeMap::new(),
            signing_key_file: None,
            signing_key_id: None,
            author: None,
            distribution: ConfigDistribution::Ssh,
        }
    }
}

impl ConfigPullConfig {
    /// Whether the HTTPS configuration-pull listener is configured.
    pub fn is_enabled(&self) -> bool {
        self.bind.is_some()
    }

    fn check(&self, primary: bool) -> anyhow::Result<()> {
        if self.bind.is_none() {
            anyhow::ensure!(
                self.distribution == ConfigDistribution::Ssh,
                "config_pull.distribution requires config_pull.bind to be set"
            );
            anyhow::ensure!(
                self.signing_key_file.is_none()
                    && self.signing_key_id.is_none()
                    && self.author.is_none()
                    && self.storage_dir.is_none()
                    && self.tls_cert.is_none()
                    && self.tls_key.is_none()
                    && self.tokens_dir.is_none()
                    && self.trusted_keys.is_empty(),
                "config_pull: set bind to enable the HTTPS config endpoint before configuring its files"
            );
            return Ok(());
        }
        anyhow::ensure!(
            self.storage_dir.is_some(),
            "config_pull.storage_dir is required when config_pull.bind is set"
        );
        anyhow::ensure!(
            self.tls_cert.is_some() && self.tls_key.is_some(),
            "config_pull.tls_cert and config_pull.tls_key are required when config_pull.bind is set"
        );
        anyhow::ensure!(
            self.tokens_dir.is_some(),
            "config_pull.tokens_dir is required when config_pull.bind is set"
        );
        anyhow::ensure!(
            !self.trusted_keys.is_empty(),
            "config_pull.trusted_keys must list at least one signing key"
        );
        for (id, key) in &self.trusted_keys {
            anyhow::ensure!(
                !id.trim().is_empty(),
                "config_pull.trusted_keys has an empty key id"
            );
            let bytes = pingmesh_export::config_pull::hex_decode(key)
                .map_err(|e| anyhow::anyhow!("config_pull.trusted_keys[{id:?}]: {e}"))?;
            anyhow::ensure!(
                bytes.len() == 32,
                "config_pull.trusted_keys[{id:?}] must be a 32-byte Ed25519 public key"
            );
        }
        let has_signing = self.signing_key_file.is_some();
        anyhow::ensure!(
            has_signing == self.signing_key_id.is_some() && has_signing == self.author.is_some(),
            "config_pull.signing_key_file, signing_key_id and author must be set together"
        );
        if let Some(id) = &self.signing_key_id {
            anyhow::ensure!(
                self.trusted_keys.contains_key(id),
                "config_pull.signing_key_id {id:?} is not in trusted_keys"
            );
        }
        if !primary {
            anyhow::ensure!(
                !has_signing,
                "config_pull: only the Primary (primary = true) may configure a signing key; a Secondary serves the shared canonical store read-only"
            );
        } else if self.distribution != ConfigDistribution::Ssh {
            anyhow::ensure!(
                has_signing,
                "config_pull.distribution = dual/pull on the Primary requires signing_key_file, signing_key_id and author"
            );
        }
        Ok(())
    }
}

/// `[traces]`: historical path traces (ticket 22, Primary only). Every
/// key is optional.
///
/// ```toml
/// [traces]
/// enabled = true            # false: no automatic traces; "Trace now" still works
/// count = 10                # mtr probes per hop, for baseline and manual traces
/// loss_count = 30           # ... and for a trace of loss (never fewer than count)
/// periodic_hours = 6        # a baseline trace of every Pair this often; 0: none
/// min_interval_secs = 600   # automatic traces of one Pair at least this far apart
/// max_per_probe = 2         # manual traces on one Probe at once (automatic ones are serialized per Probe)
/// max_in_fleet = 20         # traces running in the fleet at once
/// resolve_hostnames = true  # reverse-DNS every hop, for the hostname view
/// ```
/// Controller canary switch for Agent early traces: `off`, a list of Metro
/// names, or `all`. Default `off`; it resolves the signed/pushed
/// `AgentConfig.early_traces = true` only for selected Metros. Old Agents
/// ignore the absent field. Roll back by removing `early_enabled` before a
/// Controller rollback, because `[traces]` uses `deny_unknown_fields`.
#[derive(Clone, Debug, PartialEq)]
pub enum EarlyEnabled {
    Off,
    Metros(Vec<String>),
    All,
}

impl EarlyEnabled {
    /// Whether this canary selects `metro`. `off` selects none; `all`
    /// selects every Metro; a list selects only its named Metros.
    pub fn selects(&self, metro: &str) -> bool {
        match self {
            EarlyEnabled::Off => false,
            EarlyEnabled::All => true,
            EarlyEnabled::Metros(list) => list.iter().any(|m| m == metro),
        }
    }

    /// The additive `AgentConfig.early_traces` value for `metro`: `Some(true)`
    /// only when selected, otherwise absent (`None`), so `off` never enables
    /// it and old Agents ignore the absence.
    pub fn agent_early_traces(&self, metro: &str) -> Option<bool> {
        self.selects(metro).then_some(true)
    }
}

impl Default for EarlyEnabled {
    fn default() -> Self {
        Self::Off
    }
}

fn valid_metro_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

impl Serialize for EarlyEnabled {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            EarlyEnabled::Off => s.serialize_str("off"),
            EarlyEnabled::All => s.serialize_str("all"),
            EarlyEnabled::Metros(list) => list.serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for EarlyEnabled {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Word(String),
            List(Vec<String>),
        }
        match Raw::deserialize(d)? {
            Raw::Word(w) if w == "off" => Ok(EarlyEnabled::Off),
            Raw::Word(w) if w == "all" => Ok(EarlyEnabled::All),
            Raw::Word(w) => Err(serde::de::Error::custom(format!(
                "early_enabled must be \"off\", \"all\", or a list of Metro names; got {w:?}"
            ))),
            Raw::List(list) => {
                if list.is_empty() {
                    return Err(serde::de::Error::custom(
                        "early_enabled Metro list must not be empty",
                    ));
                }
                for name in &list {
                    if !valid_metro_name(name) || name == "off" || name == "all" {
                        return Err(serde::de::Error::custom(format!(
                            "invalid Metro name {name:?} in early_enabled"
                        )));
                    }
                }
                Ok(EarlyEnabled::Metros(list))
            }
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct TracesConfig {
    pub enabled: bool,
    pub count: u32,
    /// Probes per hop of a trace that runs because of loss. The Agent sends
    /// at least 100 to the destination either way.
    pub loss_count: u32,
    pub periodic_hours: u32,
    pub min_interval_secs: u64,
    pub max_per_probe: u32,
    pub max_in_fleet: u32,
    /// Look up the reverse DNS name of every hop when a trace is stored, so
    /// the viewer can show hostnames instead of addresses.
    pub resolve_hostnames: bool,
    /// Agent early-trace canary (`off`, list of Metros, or `all`). Default
    /// `off`; resolves `AgentConfig.early_traces = true` only for selected
    /// Metros. Do not write this key until every Controller is upgraded
    /// (`deny_unknown_fields`), and remove it before a Controller rollback.
    pub early_enabled: EarlyEnabled,
}

impl Default for TracesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            count: 10,
            loss_count: 30,
            periodic_hours: 6,
            min_interval_secs: 600,
            max_per_probe: 2,
            max_in_fleet: 20,
            resolve_hostnames: true,
            early_enabled: EarlyEnabled::Off,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HttpConfig {
    pub bind: SocketAddr,
    /// Extra DNS names allowed in the `Host` header for mutating requests
    /// (see ADR-0012). IP literals and `localhost`
    /// are always allowed, so this is only needed when the UI is reached
    /// under a host name. Bare names only: no scheme, port or path.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    /// Add a `Server-Timing` response header and write one structured JSON
    /// request line to stderr (endpoint, status, bytes, cache outcome,
    /// model/ClickHouse/render/serialise times). Off by default.
    #[serde(default)]
    pub server_timing: bool,
    /// Hard deadline, in milliseconds, for an ordinary interactive GET
    /// (not the 24h Triage read, which uses `[triage]`). Default 30000.
    #[serde(default = "default_http_read_timeout_ms")]
    pub read_timeout_ms: u64,
    /// A request slower than this many milliseconds is logged as slow
    /// (`slow_request` structured event). Default 5000.
    #[serde(default = "default_http_slow_request_ms")]
    pub slow_request_ms: u64,
    /// After a GET request deadline triggers cancellation, how long the
    /// handler may take to publish its typed timeout before its future is
    /// dropped. Default 250.
    #[serde(default = "default_http_cancel_grace_ms")]
    pub cancel_grace_ms: u64,
}

fn default_http_read_timeout_ms() -> u64 {
    30_000
}
fn default_http_slow_request_ms() -> u64 {
    5_000
}
fn default_http_cancel_grace_ms() -> u64 {
    250
}

impl HttpConfig {
    fn check(&self) -> anyhow::Result<()> {
        for host in &self.allowed_hosts {
            let h = host.trim();
            anyhow::ensure!(
                !h.is_empty()
                    && !h.contains("://")
                    && !h.contains('/')
                    && !h.contains('@')
                    && !h.contains(':')
                    && !h.chars().any(char::is_whitespace),
                "http.allowed_hosts: {host:?} must be a bare host name (no scheme, port or path)"
            );
        }
        for (name, v) in [
            ("read_timeout_ms", self.read_timeout_ms),
            ("slow_request_ms", self.slow_request_ms),
            ("cancel_grace_ms", self.cancel_grace_ms),
        ] {
            anyhow::ensure!(v > 0, "http.{name} must be positive");
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClickHouseConfig {
    /// HTTP interface of ClickHouse, e.g. `http://127.0.0.1:8123`.
    pub url: String,
    pub database: String,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    /// TCP connect timeout for every ClickHouse request, counted inside the
    /// request's total timeout. Default 2000.
    #[serde(default = "default_ch_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
    /// Per-statement budget for background reads, collector/alert/warm
    /// reads and reads inside POST handlers. Interactive GET reads are
    /// bounded by `[http]`/`[triage]` instead. Default 120000.
    #[serde(default = "default_ch_read_timeout_ms")]
    pub read_timeout_ms: u64,
    /// Budget for ordinary INSERTs (including rollup INSERT...SELECT).
    /// Writes are bounded server-side and never killed on disconnect.
    /// Default 120000.
    #[serde(default = "default_ch_write_timeout_ms")]
    pub write_timeout_ms: u64,
    /// Budget for DDL (`CREATE`, `ALTER`, `DROP`, `EXCHANGE`). Default 300000.
    #[serde(default = "default_ch_ddl_timeout_ms")]
    pub ddl_timeout_ms: u64,
    /// Budget for the partition migration table copy (hours-long, finite).
    /// Default 21600000 (6 h).
    #[serde(default = "default_ch_migration_timeout_ms")]
    pub migration_timeout_ms: u64,
    /// A ClickHouse query slower than this is logged as slow. Default 1000.
    #[serde(default = "default_ch_slow_query_ms")]
    pub slow_query_ms: u64,
    /// Own budget for a KILL cleanup statement. Default 2000.
    #[serde(default = "default_ch_cancel_timeout_ms")]
    pub cancel_timeout_ms: u64,
}

fn default_ch_connect_timeout_ms() -> u64 {
    2_000
}
fn default_ch_read_timeout_ms() -> u64 {
    120_000
}
fn default_ch_write_timeout_ms() -> u64 {
    120_000
}
fn default_ch_ddl_timeout_ms() -> u64 {
    300_000
}
fn default_ch_migration_timeout_ms() -> u64 {
    21_600_000
}
fn default_ch_slow_query_ms() -> u64 {
    1_000
}
fn default_ch_cancel_timeout_ms() -> u64 {
    2_000
}
impl ClickHouseConfig {
    fn check(&self) -> anyhow::Result<()> {
        for (name, v) in [
            ("connect_timeout_ms", self.connect_timeout_ms),
            ("read_timeout_ms", self.read_timeout_ms),
            ("write_timeout_ms", self.write_timeout_ms),
            ("ddl_timeout_ms", self.ddl_timeout_ms),
            ("migration_timeout_ms", self.migration_timeout_ms),
            ("slow_query_ms", self.slow_query_ms),
            ("cancel_timeout_ms", self.cancel_timeout_ms),
        ] {
            anyhow::ensure!(v > 0, "clickhouse.{name} must be positive");
        }
        anyhow::ensure!(
            self.migration_timeout_ms > 0,
            "clickhouse.migration_timeout_ms must be finite and positive"
        );
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct WebConfig {
    /// The official logo (SVG, PNG, JPEG or WebP) shown in the page header
    /// instead of the VULTR text wordmark, served at `/assets/logo`.
    #[serde(default)]
    pub logo_path: Option<std::path::PathBuf>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CollectorConfig {
    /// Seconds between collection rounds. It also sets the arrival grace:
    /// the Matrix shows a Window from `interval_secs + ssh.command_timeout_secs
    /// + 5` s after it ends.
    #[serde(default = "default_interval")]
    pub interval_secs: u64,
    /// Seconds between ClickHouse checkpoints of the in-memory ingest
    /// cursors and last-successful-pull times. Cursors live in Controller
    /// memory during normal operation; a crash loses at most this much
    /// progress and the next pulls refetch those Windows, which the
    /// `ReplacingMergeTree` tables replace in place. `0` checkpoints after
    /// every collection round.
    #[serde(default = "default_checkpoint_interval")]
    pub checkpoint_interval_secs: u64,
}

impl Default for CollectorConfig {
    fn default() -> Self {
        Self {
            interval_secs: default_interval(),
            checkpoint_interval_secs: default_checkpoint_interval(),
        }
    }
}

fn default_interval() -> u64 {
    15
}

fn default_checkpoint_interval() -> u64 {
    60
}

/// When a Pair is Degraded (ADR-0004). See [`crate::state`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Thresholds {
    /// The Baseline is the p50 of the Pair's merged histograms over this many
    /// days before the Window.
    pub baseline_days: u32,
    /// Yellow if p50 > Baseline + max(`yellow_latency_pct`% of the Baseline,
    /// `yellow_latency_floor_ms`), or loss > `yellow_loss_pct`%.
    pub yellow_latency_pct: f64,
    pub yellow_latency_floor_ms: f64,
    pub yellow_loss_pct: f64,
    /// Red: the same with these limits. Checked before yellow.
    pub red_latency_pct: f64,
    pub red_latency_floor_ms: f64,
    pub red_loss_pct: f64,
    /// TCP and ICMP send 60 Pings per Window, so one Window cannot tell
    /// 1% loss (0.6 Pings) from nothing: two stray losses would be 3.3%. Their
    /// loss is judged over the shown Window and the previous `loss_windows` - 1
    /// (default 15, about 900 Pings). Unreachable and latency stay per Window.
    /// See ADR-0008.
    pub loss_windows: u32,
    /// Over a span, TCP and ICMP loss is not judged until the span holds at
    /// least this many Pings (default 300, 5 Windows): a new Pair, or one
    /// after a gap, has too few for a percentage to mean anything (1 lost of
    /// 82 is 1.2%, and a true 0.3% gives that about one time in five). The
    /// counts are always shown; Unreachable and latency are not held back.
    /// Not applied with `loss_windows = 1` or to Payload. See ADR-0008.
    pub loss_min_pings: u32,
    /// A span over the limit is red or yellow only while loss is still
    /// happening: at least one Ping lost in the last this many Windows
    /// (default 5; 0 turns it off). Without it a 10 s blackhole (10 of 900
    /// Pings, 1.1%) would stay red for the whole 15 Windows it takes to
    /// leave the span. Not applied with `loss_windows = 1` or to Payload.
    /// See ADR-0008.
    pub loss_recent_windows: u32,
    /// Routers answer ICMP echo from a slow path and rate-limit it, so ICMP
    /// loss is judged against the loss limits multiplied by this (default
    /// 3: red over 3%, yellow over 1.5%). TCP loss, which is the traffic
    /// that matters, keeps the plain limits. 1 weighs them equally.
    pub icmp_loss_factor: f64,
    /// Payload Pings run about 6 per Window, so one lost Ping would be
    /// 16.7% loss. Their loss is judged over the shown Window and the
    /// previous `payload_loss_windows` - 1 (default 10, about 60 Pings, as
    /// many as TCP sends in one Window). TCP and ICMP always use 1.
    pub payload_loss_windows: u32,
    /// A Probe is Host-suspect in a Window when its CPU steal is over this
    /// many percent (see [`crate::health`]).
    pub host_suspect_steal_pct: f64,
    /// A Probe is Clock-suspect in a Window when its reported clock offset
    /// is over this many milliseconds in either direction, which withholds
    /// the absolute one-way delay of every Pair touching it in that Window
    /// (ADR-0015). Round-trip time and loss are unaffected.
    pub clock_suspect_offset_ms: f64,
    /// The combined error of the two Probes' reported clock offsets, in ms:
    /// the doubt left in a clock-corrected one-way delay. A Pair withholds
    /// the absolute figure when this is over `clock_error_fraction` of the
    /// shorter direction's corrected delay. Set to 0 to publish every
    /// positive delay (subject to the Clock-suspect gate).
    pub clock_error_ms: f64,
    /// The largest share of the measured one-way delay the combined clock
    /// error may be for the absolute figure to be published (ADR-0015). Set
    /// to 0 to withhold every figure when `clock_error_ms` is positive.
    pub clock_error_fraction: f64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            baseline_days: 7,
            yellow_latency_pct: 10.0,
            yellow_latency_floor_ms: 5.0,
            yellow_loss_pct: 0.5,
            red_latency_pct: 25.0,
            red_latency_floor_ms: 15.0,
            red_loss_pct: 1.0,
            loss_windows: 15,
            loss_min_pings: 300,
            loss_recent_windows: 5,
            icmp_loss_factor: 3.0,
            payload_loss_windows: 10,
            host_suspect_steal_pct: 10.0,
            clock_suspect_offset_ms: 5.0,
            clock_error_ms: 2.0,
            clock_error_fraction: 0.1,
        }
    }
}

impl Thresholds {
    /// How many Windows (the shown one and those before it) the loss check
    /// sums over for `protocol`.
    pub fn loss_windows(&self, protocol: pingmesh_export::Protocol) -> u32 {
        match protocol {
            pingmesh_export::Protocol::Payload => self.payload_loss_windows,
            _ => self.loss_windows,
        }
    }

    /// The fewest Pings the loss span must hold before loss is judged for
    /// `protocol` ([`Self::loss_min_pings`]; none for Payload or one Window).
    pub fn loss_min_pings_for(&self, protocol: pingmesh_export::Protocol) -> u64 {
        if protocol == pingmesh_export::Protocol::Payload || self.loss_windows(protocol) <= 1 {
            0
        } else {
            u64::from(self.loss_min_pings)
        }
    }

    /// What the loss limits are multiplied by for `protocol`.
    pub fn loss_factor_for(&self, protocol: pingmesh_export::Protocol) -> f64 {
        match protocol {
            pingmesh_export::Protocol::Icmp => self.icmp_loss_factor,
            _ => 1.0,
        }
    }

    /// The Windows (the last of the span) that must show a lost Ping for
    /// loss to be judged; 0 for no such condition.
    pub fn loss_recent_windows_for(&self, protocol: pingmesh_export::Protocol) -> u32 {
        if protocol == pingmesh_export::Protocol::Payload || self.loss_windows(protocol) <= 1 {
            0
        } else {
            self.loss_recent_windows
        }
    }

    fn check(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.baseline_days >= 1,
            "thresholds.baseline_days must be at least 1"
        );
        anyhow::ensure!(
            self.loss_windows >= 1,
            "thresholds.loss_windows must be at least 1"
        );
        anyhow::ensure!(
            self.payload_loss_windows >= 1,
            "thresholds.payload_loss_windows must be at least 1"
        );
        for (name, v) in [
            ("yellow_latency_pct", self.yellow_latency_pct),
            ("yellow_latency_floor_ms", self.yellow_latency_floor_ms),
            ("yellow_loss_pct", self.yellow_loss_pct),
            ("red_latency_pct", self.red_latency_pct),
            ("red_latency_floor_ms", self.red_latency_floor_ms),
            ("red_loss_pct", self.red_loss_pct),
            ("host_suspect_steal_pct", self.host_suspect_steal_pct),
            ("clock_suspect_offset_ms", self.clock_suspect_offset_ms),
            ("clock_error_ms", self.clock_error_ms),
            ("clock_error_fraction", self.clock_error_fraction),
        ] {
            anyhow::ensure!(
                v.is_finite() && v >= 0.0,
                "thresholds.{name} must be a number >= 0, not {v}"
            );
        }
        anyhow::ensure!(
            self.icmp_loss_factor.is_finite() && self.icmp_loss_factor >= 1.0,
            "thresholds.icmp_loss_factor must be a number >= 1, not {}",
            self.icmp_loss_factor
        );
        Ok(())
    }
}

/// How the SSH transport reaches Agents.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct SshConfig {
    /// Private key to log in with (`ssh -i`); only this key is offered.
    pub identity_file: Option<PathBuf>,
    /// SSH port of every Probe.
    pub port: Option<u16>,
    /// `UserKnownHostsFile` to check host keys against.
    pub known_hosts_file: Option<PathBuf>,
    pub host_key_checking: HostKeyChecking,
    /// Seconds to wait for the connection to open.
    pub connect_timeout_secs: u64,
    /// Seconds one whole pull may take, connection included.
    pub command_timeout_secs: u64,
    /// The Agent binary on the Probe (a path, not a shell command line).
    pub agent_command: String,
    /// The Agent's state dir on the Probes, unless a Probe sets its own.
    pub state_dir: String,
    /// Where the Primary installs the Agent's systemd unit on a Probe.
    pub agent_unit_path: String,
    /// The `systemctl` the Primary runs on a Probe to enable the Agent.
    pub systemctl_command: String,
    /// Seconds an Agent install (copying the binary) may take.
    pub install_timeout_secs: u64,
}

impl Default for SshConfig {
    fn default() -> Self {
        Self {
            identity_file: None,
            port: None,
            known_hosts_file: None,
            host_key_checking: HostKeyChecking::default(),
            connect_timeout_secs: 10,
            command_timeout_secs: 10,
            agent_command: "/usr/local/bin/pingmesh".into(),
            // The state dir of the systemd unit the Agent ships with.
            state_dir: "/var/lib/pingmesh-agent".into(),
            agent_unit_path: "/etc/systemd/system/pingmesh-agent.service".into(),
            systemctl_command: "systemctl".into(),
            install_timeout_secs: 300,
        }
    }
}

/// What to do about a Probe's host key (`StrictHostKeyChecking`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum HostKeyChecking {
    /// Only connect to hosts already in `known_hosts_file`.
    #[default]
    Yes,
    /// Trust and record a host's key the first time, refuse it if it changes.
    AcceptNew,
    /// Do not check. Only for tests and throwaway labs.
    No,
}

/// One Probe, identified by its Metro.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProbeConfig {
    pub metro: String,
    /// How the Agent transport reaches this Probe (for SSH, e.g.
    /// `root@203.0.113.10`). The Controller never interprets it.
    pub address: String,
    /// The Agent's state dir on this Probe, instead of `ssh.state_dir`.
    /// (Several Agents behind one sshd need distinct ones.)
    #[serde(default)]
    pub state_dir: Option<String>,
    /// The Probe's IPv6 address. Without one, the Probe has no Pairs in the
    /// IPv6 Mesh.
    #[serde(default)]
    pub ipv6: Option<Ipv6Addr>,
    /// The continent the Metro is in, e.g. `"Europe"`. Views group Metros
    /// by it and sort them alphabetically within it (see [`crate::order`]);
    /// a Probe without one is listed last. Empty or whitespace-only is
    /// refused; omit the key instead. Surrounding whitespace is ignored.
    #[serde(default)]
    pub continent: Option<String>,
}

impl ControllerConfig {
    pub fn from_toml(text: &str) -> anyhow::Result<Self> {
        let config: Self = toml::from_str(text)?;
        config.thresholds.check()?;
        config.http.check()?;
        config.fleet.check()?;
        config.alerts.check()?;
        config.triage.check()?;
        config.clickhouse.check()?;
        config.config_pull.check(config.primary)?;
        let mut seen = std::collections::HashSet::new();
        for p in &config.probes {
            anyhow::ensure!(seen.insert(&p.metro), "Probe {} is listed twice", p.metro);
            if let Some(continent) = &p.continent {
                anyhow::ensure!(
                    !continent.trim().is_empty(),
                    "Probe {}: continent is empty; omit it instead",
                    p.metro
                );
            }
        }
        Ok(config)
    }

    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
        Self::from_toml(&text).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))
    }
}

/// Alerts (`[alerts]`, ticket 20; see [`crate::alerts`]). Only the Primary
/// sends them. Every key is optional; these are the defaults:
///
/// ```toml
/// [alerts]
/// fire_after_windows = 3         # a Problem must be bad this many Windows in a row
/// resolve_after_windows = 15     # ... and good this many to resolve
/// flap_after_fires = 3           # fired this many times within flap_window_windows: flapping
/// flap_window_windows = 360      # (6 hours)
/// flap_resolve_after_windows = 60  # a flapping Alert resolves only after this many good Windows
/// probe_lost_after_windows = 3   # a Probe must be Stale this many Windows
/// protocols = ["tcp", "stamp"]   # which protocols can alert (both Meshes each): tcp, icmp, payload, stamp
/// incident_loss_windows = 3      # Metro incidents also count a path losing over red_loss_pct in this many
///                                # Windows, its protocols, Meshes and directions together; 0: red paths only
/// min_firing_alerts_per_metro = 1  # deliver webhooks only once a Metro has this many firing Alerts
/// base_url = "https://pingmesh.example.net"  # links in Alerts; default: none
/// heartbeat_url = "https://hc.example.net/ping/abc"  # GET every Window; default: none
///
/// [[alerts.webhooks]]
/// name = "ops-slack"             # how the UI, logs and the CLI refer to it
/// url = "https://hooks.slack.com/services/T000/B000/XXXX"  # a secret: never shown
/// format = "slack"               # "slack" (Slack, Mattermost) or "json" (Grafana, anything)
/// min_severity = "red"           # "red" (default) or "unreachable"
/// kinds = ["network", "probe_lost"]  # default: both
/// repeat_every = "1h"            # default: never repeat a firing Alert
/// auth_header = "Authorization: Bearer abc"  # optional, a secret too
/// ```
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct AlertsConfig {
    pub fire_after_windows: u32,
    pub resolve_after_windows: u32,
    /// An Alert that fires this many times for the same subject within
    /// `flap_window_windows` is flapping: from then on it resolves only after
    /// `flap_resolve_after_windows` good Windows, so a Pair that goes in and
    /// out of service is one open Alert, not a FIRING and RESOLVED each time.
    /// 0 turns the damping off.
    pub flap_after_fires: u32,
    pub flap_window_windows: u32,
    pub flap_resolve_after_windows: u32,
    pub probe_lost_after_windows: u32,
    /// The number of currently firing Alerts involving a Metro required
    /// before its webhook notifications are delivered (default 1, the old
    /// immediate behaviour). Below it, Alerts stay open in the UI/API and
    /// their notifications wait in the queue. Editable from the Primary's
    /// Probes page, where the value is persisted in ClickHouse and wins
    /// over this config default.
    pub min_firing_alerts_per_metro: u32,
    #[serde(deserialize_with = "crate::known_protocol::list")]
    pub protocols: Vec<pingmesh_export::Protocol>,
    /// Over how many Windows a Metro incident judges a path's loss with its
    /// protocols, Meshes and directions added together, so low loss spread
    /// over many paths opens it before each Pair's own 15-Window span turns
    /// red (ADR-0019). 0 counts red paths only.
    pub incident_loss_windows: u32,
    pub base_url: Option<String>,
    pub heartbeat_url: Option<String>,
    pub webhooks: Vec<WebhookConfig>,
}

impl Default for AlertsConfig {
    fn default() -> Self {
        Self {
            fire_after_windows: 3,
            resolve_after_windows: 15,
            flap_after_fires: 3,
            flap_window_windows: 360,
            flap_resolve_after_windows: 60,
            probe_lost_after_windows: 3,
            min_firing_alerts_per_metro: 1,
            protocols: vec![
                pingmesh_export::Protocol::Tcp,
                pingmesh_export::Protocol::Stamp,
            ],
            incident_loss_windows: 3,
            base_url: None,
            heartbeat_url: None,
            webhooks: Vec::new(),
        }
    }
}

impl std::fmt::Debug for AlertsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AlertsConfig")
            .field("fire_after_windows", &self.fire_after_windows)
            .field("resolve_after_windows", &self.resolve_after_windows)
            .field("probe_lost_after_windows", &self.probe_lost_after_windows)
            .field(
                "min_firing_alerts_per_metro",
                &self.min_firing_alerts_per_metro,
            )
            .field("protocols", &self.protocols)
            .field("incident_loss_windows", &self.incident_loss_windows)
            .field("base_url", &self.base_url)
            .field(
                "heartbeat_url",
                &self.heartbeat_url.as_ref().map(|_| "<redacted>"),
            )
            .field("webhooks", &self.webhooks)
            .finish()
    }
}

impl AlertsConfig {
    fn check(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.fire_after_windows >= 1
                && self.resolve_after_windows >= 1
                && self.flap_resolve_after_windows >= self.resolve_after_windows
                && self.probe_lost_after_windows >= 1,
            "alerts: fire_after_windows, resolve_after_windows and probe_lost_after_windows must be at least 1, and flap_resolve_after_windows at least resolve_after_windows"
        );
        anyhow::ensure!(
            self.min_firing_alerts_per_metro >= 1,
            "alerts.min_firing_alerts_per_metro must be at least 1"
        );
        anyhow::ensure!(
            !self.protocols.is_empty(),
            "alerts.protocols must list at least one protocol"
        );
        let is_http = |u: &str| u.starts_with("http://") || u.starts_with("https://");
        if let Some(u) = &self.heartbeat_url {
            anyhow::ensure!(is_http(u), "alerts.heartbeat_url must be an http(s) URL");
        }
        if let Some(u) = &self.base_url {
            anyhow::ensure!(is_http(u), "alerts.base_url must be an http(s) URL");
        }
        let mut seen = std::collections::HashSet::new();
        for w in &self.webhooks {
            anyhow::ensure!(!w.name.is_empty(), "an alerts.webhooks entry has no name");
            anyhow::ensure!(seen.insert(&w.name), "webhook {} is listed twice", w.name);
            anyhow::ensure!(
                is_http(&w.url),
                "webhook {}: url must be an http(s) URL",
                w.name
            );
            anyhow::ensure!(!w.kinds.is_empty(), "webhook {}: kinds is empty", w.name);
            if let Some(r) = &w.repeat_every {
                crate::alerts::parse_duration(r)
                    .map_err(|e| anyhow::anyhow!("webhook {}: repeat_every: {e}", w.name))?;
            }
            if let Some(h) = &w.auth_header {
                anyhow::ensure!(
                    h.split_once(':').is_some_and(|(n, _)| !n.trim().is_empty()),
                    "webhook {}: auth_header must look like `Name: value`",
                    w.name
                );
            }
        }
        Ok(())
    }

    /// The webhook called `name`.
    pub fn webhook(&self, name: &str) -> Option<&WebhookConfig> {
        self.webhooks.iter().find(|w| w.name == name)
    }
}

/// How a webhook wants its message.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WebhookFormat {
    /// `{"text": "..."}`, which Slack and Mattermost accept.
    Slack,
    /// A structured body, for Grafana and anything else.
    Json,
}

/// One webhook (`[[alerts.webhooks]]`). Its URL and auth header are
/// secrets: [`Debug`] hides them and nothing shows them.
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct WebhookConfig {
    pub name: String,
    pub url: String,
    pub format: WebhookFormat,
    #[serde(default = "default_min_severity")]
    pub min_severity: crate::alerts::AlertSeverity,
    #[serde(default = "default_kinds")]
    pub kinds: Vec<crate::alerts::AlertKind>,
    /// Re-send a firing Alert this often until it resolves, e.g. `"1h"`.
    #[serde(default)]
    pub repeat_every: Option<String>,
    /// `Name: value`, sent with every request.
    #[serde(default)]
    pub auth_header: Option<String>,
}

fn default_min_severity() -> crate::alerts::AlertSeverity {
    crate::alerts::AlertSeverity::Red
}

fn default_kinds() -> Vec<crate::alerts::AlertKind> {
    vec![
        crate::alerts::AlertKind::Network,
        crate::alerts::AlertKind::ProbeLost,
    ]
}

impl std::fmt::Debug for WebhookConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookConfig")
            .field("name", &self.name)
            .field("url", &"<redacted>")
            .field("format", &self.format)
            .field("min_severity", &self.min_severity)
            .field("kinds", &self.kinds)
            .field("repeat_every", &self.repeat_every)
            .field(
                "auth_header",
                &self.auth_header.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// The fleet (`[fleet]`): where the Probes come from (the Inventory,
/// ADR-0007) and how the Primary installs and configures them. See
/// [`crate::fleet`] and [`crate::inventory`].
///
/// With the CSV Inventory (the default) only these keys matter, and no
/// Vultr key is needed:
///
/// ```toml
/// [fleet]
/// inventory = "csv"             # default
/// inventory_csv = "/etc/pingmesh/inventory.csv" # default; one row per Metro
/// ssh_user = "root"             # default; the Controllers log in as this user
/// agent_tcp_port = 7070         # default; every Agent listens on it
/// agent_udp_port = 7071         # default; STAMP Pings go to it
/// agent_binary = "/usr/local/share/pingmesh/pingmesh" # default: this binary
/// reconcile_interval_secs = 300 # default; the CSV is re-read every round
/// ```
///
/// With the Vultr Inventory the Primary creates the wanted Metros' VMs
/// through the Cloud interface:
///
/// ```toml
/// [fleet]
/// inventory = "vultr"
/// os_id = 2284                  # the OS image (Vultr: Ubuntu 24.04 LTS x64)
/// controller_ssh_keys = [       # installed on every new Probe by cloud-init
///     "ssh-ed25519 AAAA... pingmesh-controller-ewr",
///     "ssh-ed25519 AAAA... pingmesh-controller-fra",
/// ]
/// tag = "pingmesh"              # default; marks the fleet's instances
/// ssh_user = "root"             # default; the Controllers log in as this user
/// agent_tcp_port = 7070         # default; every Agent listens on it
/// agent_udp_port = 7071         # default; STAMP Pings go to it
/// agent_binary = "/usr/local/share/pingmesh/pingmesh" # default: this binary
/// reconcile_interval_secs = 300 # default
/// controller_ips = [            # the Controllers' public IPs (both families): the
///     "203.0.113.10",           # only sources SSH is open to. Without them the
///     "2001:db8:a::10",         # Firewall Group is not managed at all
/// ]
/// firewall_group = "pingmesh"   # default; the Firewall Group's name
/// firewall = "host"             # default; "host": each Agent applies nftables
///                               # rules from its pushed config; "vultr": the
///                               # Firewall Group (needs the Vultr Inventory);
///                               # "none": neither. Without controller_ips no
///                               # firewall is pushed or managed
/// admin_cidrs = ["192.0.2.0/24"] # further ranges SSH is open to (operators)
///
/// [fleet.vultr]                 # the whole section is optional
/// api_url = "https://api.vultr.com/v2"   # default
/// api_key = "..."               # default: the VULTR_API_KEY environment variable
///
/// [[fleet.metros]]              # `pingmesh controller seed-metros` fills these
/// id = "ams"                    # the Cloud's region id
/// name = "Amsterdam"
/// continent = "Europe"
///
/// [[fleet.metros]]              # a site that is not in the public region list
/// id = "xyz1"
/// name = "Example private site"
/// continent = "Asia"
/// latitude = 1.29               # for the Map; public regions use a shipped table
/// longitude = 103.85
/// plan = "vc2-1c-1gb"           # optional: pin the plan, overriding the rule
/// ```
///
/// With the Vultr Inventory but no `[[fleet.metros]]`, the Controller
/// manages no fleet and makes no Cloud calls; `[[probes]]` alone then
/// lists the Probes. `[[fleet.metros]]` with the CSV Inventory is refused.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct FleetConfig {
    /// Where the Probe list comes from (ADR-0007): a hand-maintained CSV
    /// file (the default) or the Vultr API. See [`crate::inventory`].
    pub inventory: InventorySource,
    /// The CSV Inventory's file, re-read every reconcile round. Only used
    /// with `inventory = "csv"`.
    pub inventory_csv: PathBuf,
    /// The OS image new Probes are created with. Needed once there are Metros.
    pub os_id: Option<u32>,
    /// SSH public keys (one `authorized_keys` line each) of the Controllers,
    /// installed on every new Probe. Needed once there are Metros.
    pub controller_ssh_keys: Vec<String>,
    /// The tag on every fleet instance; instances without it are not ours.
    pub tag: String,
    /// The user the Controllers log in to Probes as.
    pub ssh_user: String,
    /// The TCP port every Agent listens on and pings its peers at.
    pub agent_tcp_port: u16,
    /// The UDP port every Agent sends STAMP Pings to and reflects them on
    /// (ADR-0013).
    pub agent_udp_port: u16,
    /// The `pingmesh` binary to install on Probes. Default: the running
    /// Controller's own executable (the same single binary).
    pub agent_binary: Option<PathBuf>,
    /// Seconds between fleet reconciliations.
    pub reconcile_interval_secs: u64,
    /// The Controllers' public IP addresses, IPv4 and IPv6: the only
    /// sources the Firewall Group lets reach SSH. Empty means the
    /// Firewall Group is not managed (a group without the Controllers'
    /// own addresses would lock the Primary out of its Probes).
    pub controller_ips: Vec<std::net::IpAddr>,
    /// The name (Vultr: description) of the Firewall Group that is kept
    /// in line with the fleet and attached to every Probe.
    pub firewall_group: String,
    /// How Probes are firewalled (ADR-0006).
    pub firewall: FirewallMode,
    /// Address ranges, besides `controller_ips`, that SSH is open to,
    /// e.g. operators' networks. Either firewall mechanism adds them.
    pub admin_cidrs: Vec<pingmesh_export::Cidr>,
    pub vultr: VultrConfig,
    /// The wanted Metros, one Probe each. Display order is decided by
    /// [`crate::order`] (by continent, alphabetically within it); this list
    /// is only the config input, not the Matrix order.
    pub metros: Vec<MetroConfig>,
}

impl Default for FleetConfig {
    fn default() -> Self {
        Self {
            inventory: InventorySource::default(),
            inventory_csv: "/etc/pingmesh/inventory.csv".into(),
            os_id: None,
            controller_ssh_keys: Vec::new(),
            tag: "pingmesh".into(),
            ssh_user: "root".into(),
            agent_tcp_port: 7070,
            agent_udp_port: pingmesh_export::DEFAULT_UDP_PORT,
            agent_binary: None,
            reconcile_interval_secs: 300,
            controller_ips: Vec::new(),
            firewall_group: "pingmesh".into(),
            firewall: FirewallMode::Host,
            admin_cidrs: Vec::new(),
            vultr: VultrConfig::default(),
            metros: Vec::new(),
        }
    }
}

/// Where the Probe list comes from (`fleet.inventory`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum InventorySource {
    /// A CSV file maintained by hand (`fleet.inventory_csv`); the VMs are
    /// provisioned by hand. No Cloud calls at all.
    #[default]
    Csv,
    /// The Vultr API: `fleet.metros` lists the wanted Metros and the
    /// Primary creates their VMs.
    Vultr,
}

impl FleetConfig {
    /// Whether this Controller manages a fleet at all: always with the CSV
    /// Inventory (a missing file is reported each round), and with the
    /// Vultr Inventory once `fleet.metros` lists a Metro.
    pub fn is_active(&self) -> bool {
        match self.inventory {
            InventorySource::Csv => true,
            InventorySource::Vultr => !self.metros.is_empty(),
        }
    }

    fn check(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.inventory == InventorySource::Vultr || self.metros.is_empty(),
            "fleet.metros lists Metros, but fleet.inventory is \"csv\" (the default), which \
             takes them from {}; set fleet.inventory = \"vultr\" to have the Primary create \
             them through the Vultr API",
            self.inventory_csv.display()
        );
        // The Firewall Group is attached to VMs the Vultr Inventory knows;
        // the CSV Inventory gives none to attach it to.
        anyhow::ensure!(
            self.firewall != FirewallMode::Vultr || self.inventory == InventorySource::Vultr,
            "fleet.firewall = \"vultr\" needs fleet.inventory = \"vultr\"; \
             use \"host\" to firewall Probes with nftables"
        );
        let mut seen = std::collections::HashSet::new();
        for m in &self.metros {
            anyhow::ensure!(!m.id.is_empty(), "fleet.metros: a Metro has an empty id");
            anyhow::ensure!(
                !m.continent.trim().is_empty(),
                "fleet.metros: Metro {} has an empty continent",
                m.id
            );
            anyhow::ensure!(seen.insert(&m.id), "Metro {} is listed twice", m.id);
            crate::coordinates::check(m)?;
        }
        if self.inventory == InventorySource::Vultr && self.is_active() {
            anyhow::ensure!(
                self.os_id.is_some(),
                "fleet.os_id must be set to create Probes"
            );
            anyhow::ensure!(
                !self.controller_ssh_keys.is_empty(),
                "fleet.controller_ssh_keys must list the Controllers' SSH public keys"
            );
            anyhow::ensure!(!self.tag.is_empty(), "fleet.tag must not be empty");
            anyhow::ensure!(
                !self.firewall_group.is_empty(),
                "fleet.firewall_group must not be empty"
            );
        }
        Ok(())
    }
}

/// How Probes are firewalled (`fleet.firewall`; ADR-0006, spec "Firewall").
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum FirewallMode {
    /// Each Agent applies nftables rules on its own host, from the
    /// Controller IPs, admin ranges and peers in the config the Primary
    /// pushes (see [`crate::host_firewall`]).
    #[default]
    Host,
    /// The Primary keeps a Vultr Firewall Group in line (see
    /// [`crate::firewall`]). Needs the Vultr Inventory.
    Vultr,
    /// Neither: Probes are left open (or to whatever else guards them).
    None,
}

/// The Vultr API (`[fleet.vultr]`).
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct VultrConfig {
    pub api_url: String,
    /// The API key. Default: the `VULTR_API_KEY` environment variable.
    /// Never commit it; prefer the environment.
    pub api_key: Option<String>,
}

impl Default for VultrConfig {
    fn default() -> Self {
        Self {
            api_url: "https://api.vultr.com/v2".into(),
            api_key: None,
        }
    }
}

impl std::fmt::Debug for VultrConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VultrConfig")
            .field("api_url", &self.api_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// One wanted Metro.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MetroConfig {
    /// The Cloud's region id. Need not be in the public region list.
    pub id: String,
    /// Display name, e.g. the city.
    pub name: String,
    /// The continent the Metro is in, e.g. `"Europe"`; must not be empty
    /// (views group and order Metros by it, see [`crate::order`]).
    /// Surrounding whitespace is ignored.
    pub continent: String,
    /// Map position, for sites the shipped table does not know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latitude: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub longitude: Option<f64>,
    /// Pins the plan for this Metro, overriding the selection rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
}
