//! Release B1 CLI seam: shared host trace lock (exit 75), separate
//! export-traces command, and outbox isolation from Window/watchdog state.

use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::process::Command;

use pingmesh_export::{AgentConfig, Limits, Peer};
use pingmesh_testkit::pingmesh_binary;

const REPORT: &str = "Start: 2026-12-20T10:00:00+0000
HOST: itm                         Loss%   Snt   Last   Avg  Best  Wrst StDev
  1.|-- 10.1.0.1                   0.0%    10    0.5   0.6   0.4   1.0   0.2
  2.|-- 203.0.113.9                0.0%    10  290.0 291.5 288.0 300.1   4.4
";

fn setup() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = AgentConfig {
        metro: "itm".into(),
        tcp_port: 7070,
        udp_port: 7071,
        peers: vec![Peer {
            metro: "sea".into(),
            ipv4: Some("203.0.113.9".parse().unwrap()),
            ipv6: None,
        }],
        limits: Limits::default(),
        firewall: None,
        early_traces: Some(true),
    };
    std::fs::write(
        dir.path().join("config.json"),
        serde_json::to_vec(&cfg).unwrap(),
    )
    .unwrap();
    let stub = dir.path().join("mtr-stub");
    std::fs::write(
        &stub,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'mtr 0.95'; exit 0; fi\nif [ \"$1\" = \"--raw\" ]; then\n  echo dest >> {0}/order\n  i=0; while [ $i -lt 100 ]; do echo 'x 29 33000'; echo 'h 29 203.0.113.9'; echo 'p 29 1000 33000'; i=$((i+1)); done; exit 0\nfi\necho path >> {0}/order\ncat <<'EOF'\n{REPORT}EOF\n",
            dir.path().display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    (dir, stub)
}

fn agent(dir: &tempfile::TempDir, args: &[&str], stub: &std::path::Path) -> std::process::Output {
    Command::new(pingmesh_binary())
        .args(["agent"])
        .args(args)
        .arg("--state-dir")
        .arg(dir.path())
        .env("PINGMESH_MTR", stub)
        .output()
        .unwrap()
}

#[test]
fn trace_lock_contention_exits_75_without_running_mtr() {
    let (dir, stub) = setup();
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.path().join("trace.lock"))
        .unwrap();
    // Hold the same advisory lock a running early/Controller/CLI trace holds.
    let rc = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(rc, 0);
    let out = agent(&dir, &["trace", "--peer", "sea"], &stub);
    assert_eq!(out.status.code(), Some(75));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr).trim(),
        "busy: trace lock held"
    );
    assert!(
        !dir.path().join("order").exists(),
        "no mtr may run while locked"
    );
    drop(lock);
    let out = agent(&dir, &["trace", "--peer", "sea"], &stub);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(dir.path().join("order").exists());
}

#[test]
fn export_traces_is_separate_non_destructive_and_does_not_touch_window_watchdog() {
    let (dir, stub) = setup();
    assert!(!dir.path().join("traces").exists(), "no outbox by default");
    std::fs::write(dir.path().join("last-export"), "12345").unwrap();
    let before = std::fs::read(dir.path().join("last-export")).unwrap();
    let out = Command::new(pingmesh_binary())
        .args(["agent", "export-traces", "--state-dir"])
        .arg(dir.path())
        .args(["--since", ""])
        .env("PINGMESH_MTR", &stub)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1, "empty outbox prints only a cursor: {text}");
    let cursor: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(cursor["type"], "cursor");
    assert!(cursor["cursor"].as_str().unwrap().ends_with(":0"));
    assert_eq!(
        std::fs::read(dir.path().join("last-export")).unwrap(),
        before,
        "export-traces must not touch the Window watchdog cursor"
    );
    // Repeat same cursor: same cursor, no error, no mutation of last-export.
    let again = Command::new(pingmesh_binary())
        .args(["agent", "export-traces", "--state-dir"])
        .arg(dir.path())
        .args(["--since", cursor["cursor"].as_str().unwrap()])
        .output()
        .unwrap();
    assert!(again.status.success());
    assert_eq!(
        std::fs::read(dir.path().join("last-export")).unwrap(),
        before
    );
}
