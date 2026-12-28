//! A real Agent (`pingmesh agent ...`) running inside a [`Node`], driven only
//! through its command line.

use std::io::{self, Write};
use std::net::IpAddr;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

use pingmesh_export::{AgentConfig, ExportLine, Window};
use tempfile::{NamedTempFile, TempDir};

use crate::{Node, Process, pingmesh_binary};

/// The cursor meaning "from the beginning" for `export --since`.
pub const CURSOR_START: &str = "";

pub struct Agent {
    node: Node,
    options: RunOptions,
    // Field order matters: the process must die before its state dir goes.
    _process: Process,
    state_dir: TempDir,
    /// The `run` process's stderr, i.e. its log.
    log: NamedTempFile,
}

/// How one `apply-config` call ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// Whether it exited with status 0.
    pub success: bool,
    /// What it printed on stderr.
    pub stderr: String,
}

/// Test-only settings for `pingmesh agent run`. They exist only in builds
/// with the `test-knobs` feature (which [`crate::pingmesh_binary`] enables)
/// and can only make the Agent stricter than production.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// Fail closed after this long without an `export`, instead of 24 h.
    /// Whole seconds; at least 1 s.
    pub fail_closed_after: Option<Duration>,
    /// Wait this long before the first Ping to a new peer. Whole seconds;
    /// tests default to none, production waits two minutes.
    pub peer_warmup: Option<Duration>,
    /// Extra environment variables for the Agent process only, e.g. a PATH
    /// holding a fake chronyc. Other tests and the Controller are unaffected.
    pub environment: Vec<(String, String)>,
}

/// The parsed output of one `export` call.
#[derive(Debug, Clone, PartialEq)]
pub struct Export {
    pub windows: Vec<Window>,
    pub cursor: String,
    /// The exact bytes printed, for byte-for-byte comparisons.
    pub raw: String,
}

impl Agent {
    /// Starts `pingmesh agent run` in `node` with a fresh, empty state dir.
    pub fn start(node: &Node) -> io::Result<Agent> {
        Agent::start_with(node, RunOptions::default())
    }

    /// Like [`Agent::start`], with test-only settings.
    pub fn start_with(node: &Node, options: RunOptions) -> io::Result<Agent> {
        let state_dir = tempfile::Builder::new()
            .prefix("pingmesh-agent-")
            .tempdir()?;
        let log = tempfile::Builder::new()
            .prefix("pingmesh-agent-log-")
            .tempfile()?;
        let process = spawn_run(node, &options, state_dir.path(), &log)?;
        Ok(Agent {
            node: node.clone(),
            options,
            _process: process,
            state_dir,
            log,
        })
    }

    /// Stops the `run` process and starts it again on the same state dir,
    /// as a reboot of the Probe or a restart of its service would.
    pub fn restart(&mut self) -> io::Result<()> {
        // Kill the old process (on drop) before the new one binds the port.
        self._process = Process::none();
        self._process = spawn_run(&self.node, &self.options, self.state_dir.path(), &self.log)?;
        Ok(())
    }

    /// Process id of the `run` process (`ip netns exec` runs the Agent in
    /// its own place), e.g. for a stand-in `systemctl` to stop it.
    pub fn pid(&self) -> u32 {
        self._process.id()
    }

    /// The node the Agent runs in.
    pub fn node(&self) -> &Node {
        &self.node
    }

    /// Everything the running Agent has logged so far.
    pub fn log(&self) -> String {
        std::fs::read_to_string(self.log.path()).unwrap_or_default()
    }

    /// Bytes of complete Windows the Agent currently keeps on disk: the
    /// apparent size of every `windows/<start>.json` in its state dir.
    pub fn buffer_disk_use(&self) -> io::Result<u64> {
        let entries = match std::fs::read_dir(self.state_dir.path().join("windows")) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        let mut total = 0;
        for entry in entries {
            let entry = entry?;
            if entry.file_name().to_string_lossy().ends_with(".json") {
                match entry.metadata() {
                    Ok(m) => total += m.len(),
                    // Dropped between listing and stat.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(total)
    }

    /// The Agent's state directory. A Controller's SSH transport can point
    /// `export` at it: Agent state is plain files, so `export` does not have
    /// to run inside the Agent's namespace.
    pub fn state_dir(&self) -> &std::path::Path {
        self.state_dir.path()
    }

    /// Runs `pingmesh agent apply-config` with `config` as JSON on stdin,
    /// as a local run (no SSH session). Fails unless it succeeds.
    pub fn apply_config(&self, config: &AgentConfig) -> io::Result<()> {
        let out = self.try_apply_config(config, None)?;
        if !out.success {
            return Err(io::Error::other(format!(
                "apply-config failed: {}",
                out.stderr
            )));
        }
        Ok(())
    }

    /// Runs `pingmesh agent apply-config` with `config` as JSON on stdin and
    /// reports how it ended. `ssh_connection` is the `SSH_CONNECTION` it
    /// sees, as sshd would set it for a pushing session
    /// (`"<client ip> <client port> <server ip> <server port>"`, see
    /// [`ssh_connection`]); `None` is a local run.
    pub fn try_apply_config(
        &self,
        config: &AgentConfig,
        ssh_connection: Option<&str>,
    ) -> io::Result<ApplyOutcome> {
        let mut cmd = self.cli("apply-config");
        cmd.env_remove("SSH_CONNECTION")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(conn) = ssh_connection {
            cmd.env("SSH_CONNECTION", conn);
        }
        let mut child = cmd.spawn()?;
        let json = serde_json::to_vec(config).map_err(io::Error::other)?;
        child.stdin.take().expect("piped").write_all(&json)?;
        let out = child.wait_with_output()?;
        Ok(ApplyOutcome {
            success: out.status.success(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    /// Runs `pingmesh agent export --since <since>` and parses its NDJSON.
    /// Fails unless the output is Windows followed by exactly one cursor line.
    pub fn export(&self, since: &str) -> io::Result<Export> {
        let out = self
            .cli("export")
            .args(["--since", since])
            .stdin(Stdio::null())
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "export failed: {}",
                String::from_utf8_lossy(&out.stderr)
            )));
        }
        let raw = String::from_utf8(out.stdout).map_err(io::Error::other)?;
        let mut windows = Vec::new();
        let mut cursor = None;
        for line in raw.lines() {
            if cursor.is_some() {
                return Err(io::Error::other(format!("line after the cursor: {line}")));
            }
            match serde_json::from_str::<ExportLine>(line).map_err(io::Error::other)? {
                ExportLine::Window(w) => windows.push(w),
                ExportLine::Cursor { cursor: c } => cursor = Some(c),
            }
        }
        let cursor = cursor.ok_or_else(|| io::Error::other("export printed no cursor line"))?;
        Ok(Export {
            windows,
            cursor,
            raw,
        })
    }

    fn cli(&self, subcommand: &str) -> Command {
        let mut cmd = self.node.command(pingmesh_binary());
        cmd.args(["agent", subcommand, "--state-dir"])
            .arg(self.state_dir.path());
        cmd
    }
}

/// The `SSH_CONNECTION` sshd sets for a session from `client` to `server`
/// on port `server_port`.
pub fn ssh_connection(client: IpAddr, server: IpAddr, server_port: u16) -> String {
    format!("{client} 50022 {server} {server_port}")
}

fn spawn_run(
    node: &Node,
    options: &RunOptions,
    state_dir: &std::path::Path,
    log: &NamedTempFile,
) -> io::Result<Process> {
    let mut cmd = node.command(pingmesh_binary());
    cmd.args(["agent", "run", "--state-dir"])
        .arg(state_dir)
        .stdin(Stdio::null())
        .stderr(log.reopen()?);
    if let Some(after) = options.fail_closed_after {
        cmd.arg("--test-fail-closed-after-secs")
            .arg(after.as_secs().max(1).to_string());
    }
    cmd.arg("--test-peer-warmup-secs")
        .arg(options.peer_warmup.map_or(0, |d| d.as_secs()).to_string())
        .envs(options.environment.iter().map(|(k, v)| (k, v)));
    // The Agent's systemd unit sets LimitNOFILE=4096 (one lasting STAMP
    // socket per peer plus in-flight Ping sockets). A test container's
    // inherited soft limit can be much lower (Docker defaults to 1024), which
    // is not the Agent's production limit; raise the child's soft limit to
    // the production value (bounded by the hard limit) without touching any
    // test assertion.
    const PRODUCTION_NOFILE: u64 = 4096;
    // SAFETY: the closure runs in the forked child before exec and calls
    // only async-signal-safe libc getrlimit/setrlimit.
    unsafe {
        cmd.pre_exec(|| {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
                let want = limit.rlim_max.min(PRODUCTION_NOFILE);
                if limit.rlim_cur < want {
                    limit.rlim_cur = want;
                    let _ = libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
                }
            }
            Ok(())
        });
    }
    Process::spawn(&mut cmd)
}

impl Drop for Agent {
    fn drop(&mut self) {
        // Show the Agent's log next to a failing test's output.
        if std::thread::panicking() {
            eprintln!(
                "---- log of the Agent in {} ----\n{}",
                self.node.name(),
                self.log()
            );
        }
    }
}
