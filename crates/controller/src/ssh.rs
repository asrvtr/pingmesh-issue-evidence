//! The production [`AgentTransport`]: the system OpenSSH client running
//! `pingmesh agent export` on the Probe.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use pingmesh_export::AgentConfig;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::config::{HostKeyChecking, ProbeConfig, SshConfig};
use crate::edges::{AgentTransport, TraceProtocol, TransportError};
use crate::primary::PrimaryRole;

/// Sums the per-CPU dropped column (field 2, hex) of `/proc/net/softnet_stat`.
/// Field 3 is `time_squeeze`, not drops.
const SOFTNET_AWK: &str = r#"{s=$2; n=0; for(i=1;i<=length(s);i++){c=substr(s,i,1); n=n*16+index("0123456789abcdef", tolower(c))-1} d+=n} END{print d+0}"#;

/// Sums `(dropped N, overlimits M ...)` from `tc -s qdisc show`. iproute2
/// emits the opening parenthesis attached to `dropped` and a comma after the
/// drop count, so strip punctuation from both the token and the value.
const QDISC_AWK: &str = r#"{ for (i=1;i<NF;i++) {
    tok=$i; gsub(/[()]/,"",tok)
    if (tok=="dropped") { v=$(i+1); gsub(/[^0-9]/,"",v); if (v!="") { d+=v; found=1 } }
    if (tok=="overlimits") { v=$(i+1); gsub(/[^0-9]/,"",v); if (v!="") { o+=v; found=1 } }
  } }
  END { if (found) printf "%d %d\n", d+0, o+0; else print "na na" }"#;

/// The read-only Probe script behind [`AgentTransport::host_state`]. It is
/// sent on stdin to `timeout 5 sh -s -- <state_dir>` and prints bounded
/// `h<TAB>key<TAB>value` lines. Every source is best effort: a missing file,
/// tool or permission prints `na` rather than failing the trace.
const HOST_STATE_SCRIPT: &str = r#"emit() { printf 'h\t%s\t%s\n' "$1" "$2"; }
STATE=${1:-/var/lib/pingmesh-agent}
numfile() {
  if [ -r "$2" ]; then
    v=$(tr -cd '0-9' < "$2" 2>/dev/null)
    if [ -n "$v" ]; then emit "$1" "$v"; else emit "$1" na; fi
  else
    emit "$1" na
  fi
}
numsum() {
  total=0
  seen=0
  for f in $2; do
    if [ -r "$f" ]; then
      v=$(tr -cd '0-9' < "$f" 2>/dev/null)
      if [ -n "$v" ]; then total=$((total + v)); seen=1; fi
    fi
  done
  if [ "$seen" = 1 ]; then emit "$1" "$total"; else emit "$1" na; fi
}
numfile conntrack_count /proc/sys/net/netfilter/nf_conntrack_count
numfile conntrack_max /proc/sys/net/netfilter/nf_conntrack_max
if [ -r /proc/loadavg ]; then
  v=$(awk '{print $1}' /proc/loadavg 2>/dev/null)
  if [ -n "$v" ]; then emit load1 "$v"; else emit load1 na; fi
else
  emit load1 na
fi
if [ -r /proc/stat ]; then
  a=$(awk '/^cpu /{t=0; for(i=2;i<=NF && i<=9;i++) t+=$i; s=(NF>=9?$9:0); print t, s}' /proc/stat 2>/dev/null)
  sleep 0.2 2>/dev/null || true
  b=$(awk '/^cpu /{t=0; for(i=2;i<=NF && i<=9;i++) t+=$i; s=(NF>=9?$9:0); print t, s}' /proc/stat 2>/dev/null)
  v=$(awk -v a="$a" -v b="$b" 'BEGIN{split(a,x," "); split(b,y," "); dt=y[1]-x[1]; ds=y[2]-x[2]; if(dt>0 && ds>=0) printf "%.2f", 100*ds/dt; else print "na"}')
  emit steal_pct "$v"
else
  emit steal_pct na
fi
if [ -r /proc/net/softnet_stat ]; then
  v=$(awk '__SOFTNET_AWK__' /proc/net/softnet_stat 2>/dev/null)
  if [ -n "$v" ]; then emit softnet_dropped "$v"; else emit softnet_dropped na; fi
else
  emit softnet_dropped na
fi
numsum nic_rx_dropped '/sys/class/net/*/statistics/rx_dropped'
numsum nic_tx_dropped '/sys/class/net/*/statistics/tx_dropped'
numsum nic_rx_errors '/sys/class/net/*/statistics/rx_errors'
numsum nic_tx_errors '/sys/class/net/*/statistics/tx_errors'
if command -v tc >/dev/null 2>&1; then
  q=$(tc -s qdisc show 2>/dev/null | awk '__QDISC_AWK__')
  set -- $q
  emit qdisc_dropped "${1:-na}"
  emit qdisc_overlimits "${2:-na}"
else
  emit qdisc_dropped na
  emit qdisc_overlimits na
fi
if command -v dmesg >/dev/null 2>&1; then
  if dmesg >/dev/null 2>&1; then
    v=$(dmesg 2>/dev/null | grep -c 'nf_conntrack: table full')
    emit dmesg_table_full "$v"
  else
    emit dmesg_table_full na
  fi
else
  emit dmesg_table_full na
fi
if command -v nft >/dev/null 2>&1 && nft list table inet pingmesh >/dev/null 2>&1; then
  emit nft_present 1
  h=$(nft -a list table inet pingmesh 2>/dev/null | sed -n '1s/.*# handle \([0-9][0-9]*\).*/\1/p')
  if [ -n "$h" ]; then emit nft_table_handle "$h"; else emit nft_table_handle na; fi
  nft list table inet pingmesh 2>/dev/null | grep 'counter packets' | head -n 32 | while IFS= read -r line; do emit nft_line "$line"; done
else
  emit nft_present 0
  emit nft_table_handle na
fi
if [ -r "$STATE/firewall-applied" ]; then
  set -- $(cat "$STATE/firewall-applied" 2>/dev/null)
  if [ -n "${1:-}" ]; then emit firewall_generation "$1"; else emit firewall_generation na; fi
  if [ -n "${2:-}" ]; then emit firewall_applied_at "$2"; else emit firewall_applied_at na; fi
else
  emit firewall_generation na
  emit firewall_applied_at na
fi
"#;

/// The Probe script with the awk programs substituted, so tests can run the
/// same field-extraction rules against fixtures.
fn host_state_script() -> String {
    HOST_STATE_SCRIPT
        .replace("__SOFTNET_AWK__", SOFTNET_AWK)
        .replace("__QDISC_AWK__", QDISC_AWK)
}

/// Pulls Agents by running `ssh <address> <agent_command> agent export
/// --state-dir <dir> --since <cursor>` and returning its stdout.
///
/// ssh runs non-interactively (`BatchMode`), with a connect timeout and an
/// overall timeout, after which it is killed, so one hung Probe cannot stall
/// a collection round. A non-zero exit or a timeout is a [`TransportError`]
/// that includes ssh's (and so the Agent's) stderr.
pub struct SshTransport {
    config: SshConfig,
}

impl SshTransport {
    pub fn new(config: SshConfig) -> Self {
        Self { config }
    }

    /// The remote command line. ssh hands it to the Probe's login shell
    /// (POSIX `sh` syntax), so every word is single-quoted: a cursor or a
    /// path with spaces or shell metacharacters stays one argument.
    fn remote_command(&self, probe: &ProbeConfig, since: Option<&str>) -> String {
        let state_dir = self.state_dir(probe);
        [
            self.config.agent_command.as_str(),
            "agent",
            "export",
            "--state-dir",
            state_dir,
            "--since",
            // `None` (never pulled) is the empty cursor: from the beginning.
            since.unwrap_or(""),
        ]
        .map(sh_quote)
        .join(" ")
    }

    /// `pingmesh agent export-traces --state-dir <dir> --since <cursor>`:
    /// the separate early-trace outbox command.
    fn export_traces_command(&self, probe: &ProbeConfig, since: Option<&str>) -> String {
        [
            self.config.agent_command.as_str(),
            "agent",
            "export-traces",
            "--state-dir",
            self.state_dir(probe),
            "--since",
            since.unwrap_or(""),
        ]
        .map(sh_quote)
        .join(" ")
    }

    fn state_dir<'a>(&'a self, probe: &'a ProbeConfig) -> &'a str {
        probe.state_dir.as_deref().unwrap_or(&self.config.state_dir)
    }

    /// `pingmesh agent apply-config`, reading the config from stdin.
    fn apply_config_command(&self, probe: &ProbeConfig) -> String {
        [
            self.config.agent_command.as_str(),
            "agent",
            "apply-config",
            "--state-dir",
            self.state_dir(probe),
        ]
        .map(sh_quote)
        .join(" ")
    }

    /// `pingmesh agent version`.
    fn version_command(&self) -> String {
        [self.config.agent_command.as_str(), "agent", "version"]
            .map(sh_quote)
            .join(" ")
    }

    /// `pingmesh agent trace`, towards a peer named in the Agent's config.
    fn trace_command(
        &self,
        probe: &ProbeConfig,
        peer: &str,
        family: u8,
        protocol: TraceProtocol,
        count: u32,
    ) -> String {
        [
            self.config.agent_command.as_str(),
            "agent",
            "trace",
            "--state-dir",
            self.state_dir(probe),
            "--peer",
            peer,
            "--family",
            &family.to_string(),
            "--proto",
            protocol.as_str(),
            "--count",
            &count.to_string(),
        ]
        .map(sh_quote)
        .join(" ")
    }

    /// The remote command for the bounded host-state snapshot: `sh` reads
    /// `HOST_STATE_SCRIPT` from stdin and receives the Probe's state dir as
    /// an argument, so no part of it is interpolated into shell code.
    fn host_state_command(&self, probe: &ProbeConfig) -> String {
        format!("timeout 5 sh -s -- {}", sh_quote(self.state_dir(probe)))
    }

    /// The systemd unit name (file name of `agent_unit_path`).
    fn service_name(&self) -> String {
        Path::new(&self.config.agent_unit_path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "pingmesh-agent.service".into())
    }

    /// Stop the Agent and remove only its buffered Windows, keeping
    /// `config.json` and `last-export` for the older Agent being installed.
    fn clear_windows_command(&self, probe: &ProbeConfig) -> String {
        let state_dir = sh_quote(self.state_dir(probe));
        let service = sh_quote(&self.service_name());
        let systemctl = sh_quote(&self.config.systemctl_command);
        format!("set -e; {systemctl} stop {service}; rm -f -- {state_dir}/windows/*.json")
    }

    /// The install script, reading the binary from stdin: put it in place
    /// atomically, install the unit it prints, enable and (re)start it.
    fn install_command(&self) -> String {
        let c = &self.config;
        let bin = sh_quote(&c.agent_command);
        let bin_new = sh_quote(&format!("{}.new", c.agent_command));
        let unit = sh_quote(&c.agent_unit_path);
        let unit_new = sh_quote(&format!("{}.new", c.agent_unit_path));
        let service = sh_quote(&self.service_name());
        let systemctl = sh_quote(&c.systemctl_command);
        format!(
            "set -e; umask 022; \
             mkdir -p \"$(dirname {bin})\" \"$(dirname {unit})\"; \
             cat > {bin_new}; chmod 755 {bin_new}; mv -f {bin_new} {bin}; \
             {bin} agent systemd-unit > {unit_new}; mv -f {unit_new} {unit}; \
             {systemctl} daemon-reload; {systemctl} enable {service}; {systemctl} restart {service}"
        )
    }

    /// Runs `remote` on `probe` with `stdin` as its input, within `limit`;
    /// returns its stdout.
    async fn run_remote(
        &self,
        probe: &ProbeConfig,
        remote: String,
        stdin: Vec<u8>,
        limit: Duration,
    ) -> Result<Vec<u8>, TransportError> {
        let mut cmd = self.ssh_base(&probe.address, remote);
        cmd.stdin(Stdio::piped());
        let run = async {
            let mut child = cmd
                .spawn()
                .map_err(|e| TransportError::new(format!("running ssh: {e}")))?;
            let mut input = child.stdin.take().expect("stdin is piped");
            // Feed stdin while ssh runs; a failed write shows in the exit status.
            let feed = async move {
                let _ = input.write_all(&stdin).await;
                drop(input);
            };
            let (_, out) = tokio::join!(feed, child.wait_with_output());
            out.map_err(|e| TransportError::new(format!("running ssh: {e}")))
        };
        let out = match tokio::time::timeout(limit, run).await {
            Err(_) => {
                return Err(TransportError::new(format!(
                    "ssh to {} timed out after {} s",
                    probe.address,
                    limit.as_secs()
                )));
            }
            Ok(r) => r?,
        };
        if !out.status.success() {
            return Err(TransportError::new(format!(
                "ssh to {} failed ({}): {}",
                probe.address,
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(out.stdout)
    }

    fn ssh_command(&self, probe: &ProbeConfig, since: Option<&str>) -> Command {
        let mut cmd = self.ssh_base(&probe.address, self.remote_command(probe, since));
        cmd.stdin(Stdio::null());
        cmd
    }

    fn ssh_export_traces_command(&self, probe: &ProbeConfig, since: Option<&str>) -> Command {
        let mut cmd = self.ssh_base(&probe.address, self.export_traces_command(probe, since));
        cmd.stdin(Stdio::null());
        cmd
    }

    /// ssh to `address` running `remote`, with stdout and stderr piped.
    fn ssh_base(&self, address: &str, remote: String) -> Command {
        let c = &self.config;
        let mut cmd = Command::new("ssh");
        cmd.arg("-T")
            .args(["-o", "BatchMode=yes"])
            .args([
                "-o",
                &format!("ConnectTimeout={}", c.connect_timeout_secs.max(1)),
            ])
            .args([
                "-o",
                &format!(
                    "StrictHostKeyChecking={}",
                    strict_value(c.host_key_checking)
                ),
            ])
            // Not the user's ControlMaster/ControlPath: each pull is its own session.
            .args(["-o", "ControlPath=none"])
            // Keep ssh's own chatter ("Permanently added ...") out of stderr.
            .args(["-o", "LogLevel=ERROR"]);
        if let Some(file) = &c.known_hosts_file {
            cmd.arg("-o")
                .arg(format!("UserKnownHostsFile={}", file.display()));
        }
        if let Some(key) = &c.identity_file {
            cmd.arg("-i").arg(key).args(["-o", "IdentitiesOnly=yes"]);
        }
        if let Some(port) = c.port {
            cmd.args(["-p", &port.to_string()]);
        }
        // `--`: an address can never be taken for an option.
        cmd.arg("--")
            .arg(address)
            .arg(remote)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd
    }
}

#[async_trait]
impl AgentTransport for SshTransport {
    async fn export(
        &self,
        probe: &ProbeConfig,
        since: Option<&str>,
    ) -> Result<String, TransportError> {
        let limit = Duration::from_secs(self.config.command_timeout_secs.max(1));
        let mut cmd = self.ssh_command(probe, since);
        // Dropping the future on timeout kills ssh (kill_on_drop).
        let out = match tokio::time::timeout(limit, cmd.output()).await {
            Err(_) => {
                return Err(TransportError::new(format!(
                    "ssh to {} timed out after {} s",
                    probe.address,
                    limit.as_secs()
                )));
            }
            Ok(Err(e)) => {
                return Err(TransportError::new(format!("running ssh: {e}")));
            }
            Ok(Ok(out)) => out,
        };
        if !out.status.success() {
            return Err(TransportError::new(format!(
                "ssh to {} failed ({}): {}",
                probe.address,
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        String::from_utf8(out.stdout).map_err(|_| {
            TransportError::new(format!("export from {} is not valid UTF-8", probe.address))
        })
    }

    async fn export_traces(
        &self,
        probe: &ProbeConfig,
        cursor: Option<&str>,
    ) -> Result<Option<String>, TransportError> {
        let limit = Duration::from_secs(self.config.command_timeout_secs.max(1));
        let mut cmd = self.ssh_export_traces_command(probe, cursor);
        let out = match tokio::time::timeout(limit, cmd.output()).await {
            Err(_) => {
                return Err(TransportError::new(format!(
                    "ssh to {} timed out after {} s",
                    probe.address,
                    limit.as_secs()
                )));
            }
            Ok(Err(e)) => {
                return Err(TransportError::new(format!("running ssh: {e}")));
            }
            Ok(Ok(out)) => out,
        };
        if !out.status.success() {
            // Old Agents know no `export-traces` subcommand and exit 2 from
            // their CLI parser. That is capability-absent, not a failure.
            if out.status.code() == Some(2) {
                return Ok(None);
            }
            return Err(TransportError::new(format!(
                "ssh to {} failed ({}): {}",
                probe.address,
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        String::from_utf8(out.stdout)
            .map(Some)
            .map_err(|_| {
                TransportError::new(format!(
                    "trace export from {} is not valid UTF-8",
                    probe.address
                ))
            })
    }

    async fn apply_config(
        &self,
        _role: &PrimaryRole,
        probe: &ProbeConfig,
        config: &AgentConfig,
    ) -> Result<(), TransportError> {
        let json = serde_json::to_vec(config)
            .map_err(|e| TransportError::new(format!("encoding the Agent config: {e}")))?;
        let limit = Duration::from_secs(self.config.command_timeout_secs.max(1));
        self.run_remote(probe, self.apply_config_command(probe), json, limit)
            .await
            .map(drop)
    }

    async fn clear_agent_windows(
        &self,
        _role: &PrimaryRole,
        probe: &ProbeConfig,
    ) -> Result<(), TransportError> {
        let limit = Duration::from_secs(self.config.command_timeout_secs.max(1));
        self.run_remote(probe, self.clear_windows_command(probe), Vec::new(), limit)
            .await
            .map(drop)
    }

    async fn install_agent(
        &self,
        _role: &PrimaryRole,
        probe: &ProbeConfig,
        binary: &Path,
    ) -> Result<(), TransportError> {
        let bytes = tokio::fs::read(binary).await.map_err(|e| {
            TransportError::new(format!(
                "reading the Agent binary {}: {e}",
                binary.display()
            ))
        })?;
        let limit = Duration::from_secs(self.config.install_timeout_secs.max(1));
        self.run_remote(probe, self.install_command(), bytes, limit)
            .await
            .map(drop)
    }

    async fn trace(
        &self,
        probe: &ProbeConfig,
        peer: &str,
        family: u8,
        protocol: TraceProtocol,
        count: u32,
    ) -> Result<String, TransportError> {
        // mtr takes about `count` seconds plus its timeouts; the Agent kills
        // it after 90 s, so leave room for that and the connection.
        let limit = Duration::from_secs(self.config.command_timeout_secs.max(1) + 100);
        let out = self
            .run_remote(
                probe,
                self.trace_command(probe, peer, family, protocol, count),
                Vec::new(),
                limit,
            )
            .await?;
        String::from_utf8(out).map_err(|_| {
            TransportError::new(format!("trace from {} is not valid UTF-8", probe.address))
        })
    }

    async fn host_state(&self, probe: &ProbeConfig) -> Result<String, TransportError> {
        let limit = Duration::from_secs(self.config.command_timeout_secs.clamp(1, 10));
        let out = self
            .run_remote(
                probe,
                self.host_state_command(probe),
                host_state_script().into_bytes(),
                limit,
            )
            .await?;
        String::from_utf8(out).map_err(|_| {
            TransportError::new(format!(
                "host state from {} is not valid UTF-8",
                probe.address
            ))
        })
    }

    async fn agent_version(&self, probe: &ProbeConfig) -> Result<String, TransportError> {
        let limit = Duration::from_secs(self.config.command_timeout_secs.max(1));
        let out = self
            .run_remote(probe, self.version_command(), Vec::new(), limit)
            .await?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }
}

fn strict_value(policy: HostKeyChecking) -> &'static str {
    match policy {
        HostKeyChecking::Yes => "yes",
        HostKeyChecking::AcceptNew => "accept-new",
        HostKeyChecking::No => "no",
    }
}

/// Quotes `word` for a POSIX shell: inside single quotes nothing is special,
/// and a single quote itself is written `'\''`.
fn sh_quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn run_awk(program: &str, input: &str) -> String {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut child = Command::new("awk")
            .arg(program)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("awk is available");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{:?}", out);
        String::from_utf8(out.stdout).unwrap()
    }

    #[test]
    fn softnet_script_sums_field_two_dropped_not_field_three_time_squeeze() {
        // Field 2 is dropped (5), field 3 is time_squeeze (3). Two CPUs sum.
        let fixture = "\
00001a2f 00000005 00000003 00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000\n\
00000001 00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000\n";
        assert_eq!(run_awk(SOFTNET_AWK, fixture).trim(), "5");
        let only_squeeze = "00001a2f 00000000 00000003 00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000\n";
        assert_eq!(run_awk(SOFTNET_AWK, only_squeeze).trim(), "0");
    }

    #[test]
    fn qdisc_script_parses_parenthesized_dropped_and_overlimits() {
        let fixture = "\
qdisc noqueue 0: root refcnt 2
 Sent 1234 bytes 5678 pkt (dropped 17, overlimits 9 requeues 0)
qdisc fq_codel 0: parent 1: limit 10240p flows 1024 quantum 1514
 Sent 10 bytes 20 pkt (dropped 0, overlimits 0 requeues 0)
";
        assert_eq!(run_awk(QDISC_AWK, fixture).trim(), "17 9");
        // A qdisc reporting real zero drops is 0, not absent.
        let no_drops = "qdisc noqueue 0: root refcnt 2\n Sent 1 bytes 2 pkt (dropped 0, overlimits 0 requeues 0)\n";
        assert_eq!(run_awk(QDISC_AWK, no_drops).trim(), "0 0");
        // No qdisc output at all is absent.
        assert_eq!(run_awk(QDISC_AWK, "").trim(), "na na");
    }

    #[test]
    fn host_state_script_parses_and_reports_unreadable_dmesg_as_na() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let state = dir.path().join("state");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&state).unwrap();
        let dmesg = bin.join("dmesg");
        let script = host_state_script();
        // `sh -n` accepts the generated script.
        let check = Command::new("sh")
            .args(["-n", "-c", &script])
            .status()
            .unwrap();
        assert!(check.success(), "host-state script has a syntax error");

        fs::write(&dmesg, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&dmesg, fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let run = |script: &str, path: &str| -> String {
            let mut child = Command::new("sh")
                .args(["-s", "--", &state.display().to_string()])
                .env("PATH", path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(script.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap()
        };
        let output = run(&script, &path);
        assert!(
            output.lines().any(|l| l == "h\tdmesg_table_full\tna"),
            "{output}"
        );

        fs::write(
            &dmesg,
            "#!/bin/sh\necho 'nf_conntrack: table full, dropping packet'\necho 'unrelated'\n",
        )
        .unwrap();
        let output = run(&script, &path);
        assert!(
            output.lines().any(|l| l == "h\tdmesg_table_full\t1"),
            "{output}"
        );
        assert!(output.contains("h\tnft_present\t0") || output.contains("h\tnft_present\t1"));
    }

    #[test]
    fn export_traces_command_is_separate_quoted_and_uses_the_outbox_cursor() {
        let config = SshConfig::default();
        let transport = SshTransport::new(config);
        let probe = ProbeConfig {
            metro: "ams".into(),
            address: "root@127.0.0.1".into(),
            state_dir: Some("/var/lib/agent state".into()),
            ipv6: None,
            continent: None,
        };
        let cmd = transport.export_traces_command(&probe, Some("abc:12"));
        assert_eq!(
            cmd,
            "'/usr/local/bin/pingmesh' 'agent' 'export-traces' '--state-dir' '/var/lib/agent state' '--since' 'abc:12'"
        );
        let cmd = transport.export_traces_command(&probe, None);
        assert!(cmd.ends_with("'--since' ''"), "{cmd}");
    }

    #[test]
    fn quotes_for_a_posix_shell() {
        assert_eq!(sh_quote(""), "''");
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn clearing_windows_stops_the_agent_then_removes_only_buffered_windows() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let windows = state.join("windows");
        fs::create_dir_all(&windows).unwrap();
        fs::write(state.join("config.json"), "{\"metro\":\"ams\"}").unwrap();
        fs::write(state.join("last-export"), "1766102460").unwrap();
        fs::write(windows.join("100.json"), "window 100").unwrap();
        fs::write(windows.join("200.json"), "window 200").unwrap();
        fs::write(windows.join("keep.txt"), "not a window").unwrap();
        let log = dir.path().join("calls.log");
        let systemctl = dir.path().join("systemctl");
        fs::write(
            &systemctl,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{log}'\necho \"windows at stop: $(ls '{windows}' | tr '\\n' ' ')\" >> '{log}'\nexit 0\n",
                log = log.display(),
                windows = windows.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o755)).unwrap();
        let config = SshConfig {
            state_dir: state.display().to_string(),
            systemctl_command: systemctl.display().to_string(),
            ..SshConfig::default()
        };
        let transport = SshTransport::new(config);
        let probe = ProbeConfig {
            metro: "ams".into(),
            address: "root@127.0.0.1".into(),
            state_dir: None,
            ipv6: None,
            continent: None,
        };

        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(transport.clear_windows_command(&probe))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!windows.join("100.json").exists());
        assert!(!windows.join("200.json").exists());
        assert!(windows.join("keep.txt").exists(), "only *.json is removed");
        assert_eq!(
            fs::read_to_string(state.join("config.json")).unwrap(),
            "{\"metro\":\"ams\"}",
            "config.json must be preserved for the older Agent"
        );
        assert_eq!(
            fs::read_to_string(state.join("last-export")).unwrap(),
            "1766102460",
            "last-export must be preserved"
        );
        let log = fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines[0], "stop pingmesh-agent.service", "{log}");
        assert!(
            lines[1].starts_with("windows at stop: ")
                && lines[1].contains("100.json")
                && lines[1].contains("200.json"),
            "windows are still there when the Agent is stopped, so removal happens after stop: {log}"
        );
    }
}
