//! The Controller's narrow interfaces to the outside world (besides
//! ClickHouse): the Agent transport and the Clock.

use std::fmt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use pingmesh_export::AgentConfig;

use crate::config::ProbeConfig;
use crate::primary::PrimaryRole;

/// Reaches a Probe's Agent. In production: SSH running
/// `pingmesh agent export --since <cursor>` and returning its stdout.
#[async_trait]
pub trait AgentTransport: Send + Sync {
    /// Runs the Agent's `export` on `probe` and returns its whole stdout:
    /// NDJSON [`pingmesh_export::ExportLine`]s, Windows then one Cursor.
    ///
    /// `since` is the cursor from this Controller's previous successful
    /// pull of this Probe, or `None` if it has never pulled it; then the
    /// transport asks for everything the Agent still buffers (for SSH, run
    /// `export` without `--since`).
    async fn export(
        &self,
        probe: &ProbeConfig,
        since: Option<&str>,
    ) -> Result<String, TransportError>;

    /// Runs the Agent's separate `export-traces --since <cursor>` command and
    /// returns its NDJSON early-trace outbox stream. `Ok(None)` means the
    /// Agent does not support the command (an old Agent exiting 2 on the
    /// unknown subcommand): a quiet capability-absent no-op, never a
    /// collection failure. An empty outbox on a new Agent returns a stream
    /// ending in its cursor line.
    async fn export_traces(
        &self,
        probe: &ProbeConfig,
        cursor: Option<&str>,
    ) -> Result<Option<String>, TransportError> {
        let _ = (probe, cursor);
        Ok(None)
    }

    /// Replaces the Agent's config on `probe` (`pingmesh agent
    /// apply-config`): its peer list and settings. Primary only.
    async fn apply_config(
        &self,
        role: &PrimaryRole,
        probe: &ProbeConfig,
        config: &AgentConfig,
    ) -> Result<(), TransportError>;

    /// Installs the Agent on `probe`: copies the `pingmesh` binary at
    /// `binary` (a local path), installs the systemd unit it prints
    /// (`pingmesh agent systemd-unit`), enables the service and (re)starts
    /// it. Primary only.
    async fn install_agent(
        &self,
        role: &PrimaryRole,
        probe: &ProbeConfig,
        binary: &Path,
    ) -> Result<(), TransportError>;

    /// Prepares `probe` for a probe-first rollback across an export-format
    /// bump: stops its Agent service and removes only its buffered
    /// `windows/*.json` files, preserving `config.json` and `last-export`
    /// (the Controller already believes the Probe has its config). Primary
    /// only. The default is an error, for transports that cannot clear them.
    async fn clear_agent_windows(
        &self,
        role: &PrimaryRole,
        probe: &ProbeConfig,
    ) -> Result<(), TransportError> {
        let _ = role;
        Err(TransportError::new(format!(
            "this transport cannot clear the Agent Windows on {}",
            probe.metro
        )))
    }

    /// What the Agent binary on `probe` answers to `pingmesh agent version`
    /// (one line, trimmed). Changes nothing, so it needs no role. The
    /// default is an error, for transports that cannot ask.
    async fn agent_version(&self, probe: &ProbeConfig) -> Result<String, TransportError> {
        Err(TransportError::new(format!(
            "this transport cannot ask the Agent on {} its version",
            probe.metro
        )))
    }

    /// Reverse DNS names of `addrs` (address -> name), for the hops of a
    /// trace; an address with no name is left out. Runs here, on the
    /// Controller. The default asks the system resolver (`getent hosts`).
    async fn reverse_dns(&self, addrs: &[String]) -> std::collections::HashMap<String, String> {
        crate::traces::system_reverse_dns(addrs).await
    }

    /// Reads a bounded, read-only host-state snapshot from `probe` as the
    /// tab-separated lines of the Controller's host-state script (see
    /// [`crate::host_state`]). Called beside a trace; its failure never
    /// discards the trace. The default is an error, for transports that
    /// cannot read host state.
    async fn host_state(&self, probe: &ProbeConfig) -> Result<String, TransportError> {
        Err(TransportError::new(format!(
            "this transport cannot read host state from {}",
            probe.metro
        )))
    }

    /// Runs `pingmesh agent trace` on `probe` towards its peer `peer` and
    /// returns the JSON it prints (see the Agent's `trace` module). Changes
    /// nothing on the Probe. The default is an error, for transports that
    /// cannot trace.
    async fn trace(
        &self,
        probe: &ProbeConfig,
        peer: &str,
        family: u8,
        protocol: TraceProtocol,
        count: u32,
    ) -> Result<String, TransportError> {
        let _ = (peer, family, protocol, count);
        Err(TransportError::new(format!(
            "this transport cannot trace from {}",
            probe.metro
        )))
    }
}

/// Which probes a trace sends (`pingmesh agent trace --proto`). New traces
/// are ICMP-only; Tcp remains so historical stored rows still deserialize.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TraceProtocol {
    /// Historical rows only. New traces never select this variant.
    Tcp,
    Icmp,
}

impl TraceProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Icmp => "icmp",
        }
    }
}

/// The transport could not get an export from the Probe (connection
/// refused, command failed, timeout...).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportError(pub String);

impl TransportError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }

    /// Whether the Agent refused `trace` because the shared host trace lock
    /// was held (exit 75, `busy: trace lock held`). Controllers requeue this
    /// as `Busy` without stamping `last_auto`.
    pub fn is_busy(&self) -> bool {
        self.0.contains("busy: trace lock held")
            || self.0.contains("(exit status: 75)")
            || self.0.contains("exit status: 75")
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TransportError {}

/// Wall-clock time as the Controller sees it.
pub trait Clock: Send + Sync {
    /// Now, in Unix seconds.
    fn now(&self) -> i64;
}

/// The real clock.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }
}
