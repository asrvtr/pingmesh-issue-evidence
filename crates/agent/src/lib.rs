//! The Agent: see .scratch/pingmesh/spec.md.
//!
//! Commands (all take `--state-dir DIR`, the Agent's only shared state):
//! - `run`: the long-running Agent. Answers Pings on the config's TCP port,
//!   sends Pings, and writes complete Windows to the state dir.
//! - `apply-config`: atomically replaces the config with the JSON on stdin.
//!   A running Agent picks it up within about a second. It first applies
//!   the config's host firewall (see `firewall`), and refuses the whole
//!   config, exiting non-zero, if the firewall would shut out the SSH
//!   session that pushed it or cannot be applied.
//! - `export --since CURSOR`: prints complete Windows after the cursor, then
//!   the new cursor. The cursor is the start (Unix seconds, decimal) of the
//!   last Window exported; "" means from the beginning. Each call also tells
//!   the fail-closed watchdog that a Controller has pulled.
//! - `trace --peer METRO [--family 4|6] [--proto icmp] [--count N]`: runs
//!   the fixed-TTL destination probe first, then `mtr --report`, to a peer of
//!   the applied config and prints JSON with timing/path-error fields (see
//!   `trace`). Takes the shared host trace lock; exits 75 with stderr
//!   `busy: trace lock held` when another trace holds it.
//! - `export-traces --state-dir DIR --since CURSOR`: prints Agent early-trace
//!   outbox entries after CURSOR as NDJSON, then the new cursor. Separate from
//!   `export` (no ADR-0005 format change).
//! - `systemd-unit`: prints the systemd unit that runs the Agent under OS
//!   CPU and memory caps.
//! - `version`: prints one line naming this build and the export format
//!   version it writes, e.g. `pingmesh 0.2.0 (export format 2)`. The
//!   Primary checks it after each upgrade.
//!
//! Builds with the `test-knobs` feature (tests only) give `run` extra flags
//! that can only make the Agent stricter than production.

mod buffer;
mod caps;
mod config_pull;
mod early;
mod firewall;
mod gate;
mod health;
mod icmp;
mod lock;
mod outbox;
mod run;
mod stamp;
mod state;
mod tcp;
mod trace;
mod watchdog;
mod windows;

/// The cap on the Session-Reflector's state: the most STAMP sessions one
/// Probe holds before releasing its oldest. Public so a black-box test can
/// drive a real Agent past it without restating the compiled-in number.
pub use stamp::MAX_STAMP_SESSIONS;

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use pingmesh_export::{AgentConfig, ExportLine, FORMAT_VERSION};

use state::StateDir;

#[derive(Parser)]
#[command(name = "pingmesh agent", about = "The Pingmesh Agent")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the Agent: answer and send Pings, write complete Windows.
    Run {
        /// Directory holding the config and the complete Windows.
        #[arg(long)]
        state_dir: PathBuf,
        /// Test builds only: fail closed after this many seconds without an
        /// export. Can only shorten the compiled-in 24 h.
        #[cfg(feature = "test-knobs")]
        #[arg(long)]
        test_fail_closed_after_secs: Option<u64>,
        /// Test builds only: wait this many seconds (instead of the
        /// production default) before the first Ping to a new peer.
        #[cfg(feature = "test-knobs")]
        #[arg(long)]
        test_peer_warmup_secs: Option<u64>,
        /// Opt in to signed HTTPS config pull from this local JSON file.
        #[arg(long)]
        pull_config: Option<PathBuf>,
    },
    /// Replace the Agent's config with the AgentConfig JSON read from stdin.
    ApplyConfig {
        /// Directory holding the config and the complete Windows.
        #[arg(long)]
        state_dir: PathBuf,
    },
    /// Fetch signed config over HTTPS once (or loop without --once).
    PullConfig {
        /// Directory holding the Agent's state (config and accepted generation).
        #[arg(long)]
        state_dir: PathBuf,
        /// Local Agent pull config JSON (URLs, CA, token file, trusted keys).
        #[arg(long)]
        config: PathBuf,
        /// Fetch once and exit; failure raises a non-zero exit status.
        #[arg(long)]
        once: bool,
        /// Verify and compare only; never change the active config or firewall.
        #[arg(long)]
        shadow: bool,
    },
    /// Print complete Windows after CURSOR as NDJSON, then the new cursor.
    Export {
        /// Directory holding the config and the complete Windows.
        #[arg(long)]
        state_dir: PathBuf,
        /// Cursor from the previous export; "" means from the beginning.
        #[arg(long, allow_hyphen_values = true)]
        since: String,
    },
    /// Print early-trace outbox entries after CURSOR as NDJSON, then new cursor.
    ExportTraces {
        /// Directory holding the config, Windows and trace outbox.
        #[arg(long)]
        state_dir: PathBuf,
        /// Cursor `<outbox_id>:<sequence>`; "" means from the beginning.
        #[arg(long, allow_hyphen_values = true)]
        since: String,
    },
    /// Trace the path to a peer with `mtr --report` and print it as JSON.
    Trace {
        /// Directory holding the config and the complete Windows.
        #[arg(long)]
        state_dir: PathBuf,
        /// The peer's Metro, as in the config (the address comes from it).
        #[arg(long)]
        peer: String,
        /// 4 or 6.
        #[arg(long, default_value_t = 4)]
        family: u8,
        /// Only `icmp`: the standard form used for vendor path reports.
        #[arg(long, default_value = "icmp")]
        proto: String,
        /// Probes per hop (mtr -c).
        #[arg(long, default_value_t = trace::DEFAULT_COUNT)]
        count: u32,
    },
    /// Print the systemd unit that runs the Agent under CPU and memory caps.
    SystemdUnit,
    /// Print this build's version and the export format version it writes.
    Version,
}

/// The systemd unit the Agent ships with; see `pingmesh agent systemd-unit`.
pub const SYSTEMD_UNIT: &str = include_str!("../pingmesh-agent.service");

/// Entry point for `pingmesh agent <args...>`; `args` excludes "pingmesh" and "agent".
pub fn cli_main(args: Vec<OsString>) -> ExitCode {
    let cli =
        match Cli::try_parse_from(std::iter::once(OsString::from("pingmesh agent")).chain(args)) {
            Ok(cli) => cli,
            Err(e) => {
                let _ = e.print();
                return if e.use_stderr() {
                    ExitCode::from(2)
                } else {
                    ExitCode::SUCCESS
                };
            }
        };
    let result = match cli.command {
        Command::Run {
            state_dir,
            #[cfg(feature = "test-knobs")]
            test_fail_closed_after_secs,
            #[cfg(feature = "test-knobs")]
            test_peer_warmup_secs,
            pull_config,
        } => {
            let fail_closed_after = watchdog::FAIL_CLOSED_AFTER;
            #[cfg(feature = "test-knobs")]
            let fail_closed_after = test_fail_closed_after_secs.map_or(fail_closed_after, |secs| {
                fail_closed_after.min(std::time::Duration::from_secs(secs))
            });
            let peer_warmup = run::PEER_WARMUP;
            #[cfg(feature = "test-knobs")]
            let peer_warmup =
                test_peer_warmup_secs.map_or(peer_warmup, std::time::Duration::from_secs);
            run::run(
                StateDir::new(state_dir),
                fail_closed_after,
                peer_warmup,
                pull_config,
            )
        }
        Command::ApplyConfig { state_dir } => apply_config(&StateDir::new(state_dir)),
        Command::PullConfig {
            state_dir,
            config,
            once,
            shadow,
        } => pull_config(&StateDir::new(state_dir), &config, once, shadow),
        Command::Export { state_dir, since } => export(&StateDir::new(state_dir), &since),
        Command::ExportTraces { state_dir, since } => {
            export_traces(&StateDir::new(state_dir), &since)
        }
        Command::Trace {
            state_dir,
            peer,
            family,
            proto,
            count,
        } => match trace::run(&StateDir::new(state_dir), &peer, family, &proto, count) {
            Ok(json) => {
                println!("{json}");
                Ok(())
            }
            Err(trace::TraceError::Busy) => {
                eprintln!("busy: trace lock held");
                return ExitCode::from(75);
            }
            Err(trace::TraceError::Failed(e)) => Err(e),
        },
        Command::SystemdUnit => {
            print!("{SYSTEMD_UNIT}");
            Ok(())
        }
        Command::Version => {
            println!("{}", version());
            Ok(())
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("pingmesh agent: {e}");
            ExitCode::FAILURE
        }
    }
}

/// What `pingmesh agent version` prints.
pub fn version() -> String {
    format!(
        "pingmesh {} (export format {FORMAT_VERSION})",
        env!("CARGO_PKG_VERSION")
    )
}

fn apply_config(dir: &StateDir) -> Result<(), String> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .map_err(|e| format!("reading stdin: {e}"))?;
    let config: AgentConfig =
        serde_json::from_str(&input).map_err(|e| format!("invalid config: {e}"))?;
    // The firewall goes first: a config whose firewall is refused or fails
    // is not stored at all, so the previous rules and peers stay together.
    if let Some(fw) = &config.firewall {
        let session = std::env::var("SSH_CONNECTION").ok();
        firewall::check_session(fw, session.as_deref())?;
    }
    firewall::apply(&config)?;
    if let Err(e) = dir.record_firewall_apply(run::unix_now()) {
        eprintln!("pingmesh agent: recording the firewall apply: {e}");
    }
    dir.write_config(&config)
        .map_err(|e| format!("writing config: {e}"))
}

fn pull_config(
    dir: &StateDir,
    config_path: &std::path::Path,
    once: bool,
    shadow: bool,
) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("starting runtime: {e}"))?;
    let client = config_pull::PullClient::from_file(config_path, dir.clone_for_pull())?;
    if once {
        let outcome = runtime.block_on(client.poll_once(shadow))?;
        println!("{}", outcome.summary());
        Ok(())
    } else {
        runtime.block_on(client.run_loop(shadow));
        Ok(())
    }
}

/// Export cursor: the start (Unix seconds, decimal) of the last Window
/// exported; "" means from the beginning. Windows complete in start order,
/// so "every Window with a later start" is exactly the Windows not yet seen.
fn export(dir: &StateDir, since: &str) -> Result<(), String> {
    let after = match since {
        "" => None,
        s => Some(
            s.parse::<i64>()
                .map_err(|_| format!("invalid cursor {s:?}"))?,
        ),
    };
    // A failure here only means the Agent may fail closed early: still export.
    if let Err(e) = watchdog::record_export(dir, run::unix_now()) {
        eprintln!("pingmesh agent: recording this export for the fail-closed watchdog: {e}");
    }
    let windows = dir
        .windows_after(after)
        .map_err(|e| format!("reading Windows: {e}"))?;
    let cursor = windows
        .last()
        .map(|w| w.start.to_string())
        .unwrap_or_else(|| since.to_string());
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let lines = windows
        .into_iter()
        .map(ExportLine::Window)
        .chain([ExportLine::Cursor { cursor }]);
    for line in lines {
        serde_json::to_writer(&mut out, &line).map_err(|e| format!("writing export: {e}"))?;
        out.write_all(b"\n")
            .map_err(|e| format!("writing export: {e}"))?;
    }
    out.flush().map_err(|e| format!("writing export: {e}"))
}

/// Exports early-trace outbox entries after a separate `<outbox_id>:<seq>`
/// cursor. Reads are non-destructive; this never touches Window cursor or
/// watchdog state.
fn export_traces(dir: &StateDir, since: &str) -> Result<(), String> {
    let lines = outbox::export_lines(dir, since, outbox::now_ms())?;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for line in lines {
        serde_json::to_writer(&mut out, &line).map_err(|e| format!("writing trace export: {e}"))?;
        out.write_all(b"\n")
            .map_err(|e| format!("writing trace export: {e}"))?;
    }
    out.flush()
        .map_err(|e| format!("writing trace export: {e}"))
}
