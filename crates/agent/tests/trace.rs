//! `pingmesh agent trace`, driven through the real binary with a stub mtr.

use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use pingmesh_export::{AgentConfig, Limits, Peer};
use pingmesh_testkit::pingmesh_binary;

const REPORT: &str = "Start: 2026-12-20T10:00:00+0000
HOST: itm                         Loss%   Snt   Last   Avg  Best  Wrst StDev
  1.|-- 10.1.0.1                   0.0%    10    0.5   0.6   0.4   1.0   0.2
        10.1.0.2
  2.|-- ???                      100.0    10    0.0   0.0   0.0   0.0   0.0
  3.|-- 203.0.113.9                1.0%    10  290.0 291.5 288.0 300.1   4.4
";

fn setup() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = AgentConfig {
        metro: "itm".into(),
        tcp_port: 7070,
        udp_port: 7071,
        peers: vec![
            Peer {
                metro: "sea".into(),
                ipv4: Some("203.0.113.9".parse().unwrap()),
                ipv6: None,
            },
            Peer {
                metro: "fra".into(),
                ipv4: Some("203.0.113.10".parse().unwrap()),
                ipv6: Some("2001:db8::10".parse().unwrap()),
            },
        ],
        limits: Limits::default(),
        firewall: None,
        early_traces: None,
    };
    std::fs::write(
        dir.path().join("config.json"),
        serde_json::to_vec(&cfg).unwrap(),
    )
    .unwrap();
    // A stub mtr: records both invocations and emits ten fixed-TTL replies.
    let stub = dir.path().join("mtr-stub");
    std::fs::write(
        &stub,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then\n  echo \"mtr 0.95\"\n  exit 0\nfi\nfor last in \"$@\"; do :; done\nif [ \"$1\" = \"--raw\" ]; then\n  echo dest >> {0}/order\n  echo \"$@\" > {0}/args-dest\n  if [ -f {0}/dest-sleep ]; then sleep \"$(cat {0}/dest-sleep)\"; fi\n  if [ -f {0}/dest-fail ]; then\n    echo \"synthetic destination-probe failure\" >&2\n    exit 1\n  fi\n  i=0\n  while [ $i -lt 100 ]; do\n    echo \"x 29 $((33000 + i))\"\n    echo \"h 29 $last\"\n    echo \"p 29 1000 $((33000 + i))\"\n    i=$((i + 1))\n  done\n  exit 0\nfi\necho path >> {0}/order\necho \"$@\" > {0}/args\nif [ -f {0}/path-fail-msg ]; then cat {0}/path-fail-msg >&2; exit 1; fi\nif [ -f {0}/path-fail ]; then echo \"synthetic path-report failure\" >&2; exit 1; fi\nif [ -f {0}/path-sleep ]; then sleep \"$(cat {0}/path-sleep)\"; fi\ncat <<'EOF'\n{REPORT}EOF\n",
            dir.path().display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    (dir, stub)
}

fn trace(dir: &tempfile::TempDir, stub: &std::path::Path, extra: &[&str]) -> std::process::Output {
    Command::new(pingmesh_binary())
        .args(["agent", "trace", "--state-dir"])
        .arg(dir.path())
        .args(extra)
        .env("PINGMESH_MTR", stub)
        .output()
        .unwrap()
}

#[test]
fn an_icmp_trace_to_a_peer_runs_standard_mtr_and_prints_the_hops() {
    let (dir, stub) = setup();
    let out = trace(&dir, &stub, &["--peer", "sea"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["addr"], "203.0.113.9");
    assert_eq!(v["protocol"], "icmp");
    assert!(v["port"].is_null());
    assert_eq!(v["hops"].as_array().unwrap().len(), 3);
    assert_eq!(v["hops"][0]["addr"], "10.1.0.1");
    assert_eq!(v["hops"][0]["addrs"][0], "10.1.0.1");
    assert_eq!(
        v["hops"][0]["addrs"][1], "10.1.0.2",
        "the extra address is kept"
    );
    assert!(v["hops"][1]["addr"].is_null());
    assert!(
        v["hops"][1].get("addrs").is_none(),
        "a silent hop has no responding addresses"
    );
    assert_eq!(v["hops"][2]["loss_pct"], 1.0);
    assert_eq!(v["count"], 10);
    assert!(
        v["hops"][0].get("incomplete").is_none(),
        "a normal report is complete"
    );
    assert_eq!(
        v["raw"].as_str().unwrap(),
        REPORT,
        "raw is preserved byte for byte"
    );
    let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
    assert!(args.contains("--report") && args.contains("-n") && args.contains("-4"));
    assert!(!args.contains("--tcp") && !args.contains("--port"), "{args}");
    assert!(args.trim_end().ends_with("-- 203.0.113.9"), "{args}");
    assert_eq!(v["dest_probe"]["requested"], 100);
    assert_eq!(v["dest_probe"]["ttl"], 30);
    assert_eq!(v["dest_probe"]["probes"].as_array().unwrap().len(), 100);
    assert!(
        v["dest_probe"]["probes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["outcome"] == "answered")
    );
    let dest_args = std::fs::read_to_string(dir.path().join("args-dest")).unwrap();
    assert!(
        dest_args.contains("--raw -n -c 100 -f 30 -m 30 -i 6 -Z 1 -G 2 -4"),
        "{dest_args}"
    );
    assert!(!dest_args.contains("--tcp") && !dest_args.contains("--port"), "{dest_args}");
}

#[test]
fn an_icmp_ipv6_trace_has_no_tcp_flags() {
    let (dir, stub) = setup();
    let out = trace(
        &dir,
        &stub,
        &["--peer", "fra", "--family", "6", "--proto", "icmp"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
    assert!(args.contains("-6") && !args.contains("--tcp"), "{args}");
    assert!(args.trim_end().ends_with("-- 2001:db8::10"), "{args}");
}

#[test]
fn mtr_097_uses_its_changed_raw_pacing_interval() {
    let (dir, stub) = setup();
    let script = std::fs::read_to_string(&stub)
        .unwrap()
        .replace("mtr 0.95", "mtr 0.97");
    std::fs::write(&stub, script).unwrap();
    let out = trace(&dir, &stub, &["--peer", "sea", "--proto", "icmp"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let args = std::fs::read_to_string(dir.path().join("args-dest")).unwrap();
    assert!(args.contains("-f 30 -m 30 -i 0.2 -Z 1"), "{args}");
}

#[test]
fn a_failed_destination_probe_keeps_the_path_trace_and_records_unknown() {
    let (dir, stub) = setup();
    std::fs::write(dir.path().join("dest-fail"), "x").unwrap();
    let out = trace(&dir, &stub, &["--peer", "sea", "--proto", "icmp"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["hops"].as_array().unwrap().len(), 3);
    assert!(
        v["dest_probe"]["error"]
            .as_str()
            .unwrap()
            .contains("synthetic destination-probe failure")
    );
    assert_eq!(v["dest_probe"]["probes"].as_array().unwrap().len(), 0);
}

#[test]
fn destination_probe_runs_before_the_path_report_with_monotonic_timing_offsets() {
    let (dir, stub) = setup();
    std::fs::write(dir.path().join("dest-sleep"), "0.12").unwrap();
    std::fs::write(dir.path().join("path-sleep"), "0.12").unwrap();
    let out = trace(&dir, &stub, &["--peer", "sea"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let order = std::fs::read_to_string(dir.path().join("order")).unwrap();
    assert_eq!(
        order.lines().collect::<Vec<_>>(),
        vec!["dest", "path"],
        "the fixed-TTL destination probe runs first"
    );
    let timing = &v["timing"];
    assert_eq!(timing["measurement_order"], "dest_first");
    let dest_start = timing["dest_probe_start_ms"].as_u64().unwrap();
    let dest_end = timing["dest_probe_end_ms"].as_u64().unwrap();
    let path_start = timing["path_report_start_ms"].as_u64().unwrap();
    let path_end = timing["path_report_end_ms"].as_u64().unwrap();
    assert!(dest_start <= dest_end, "{timing}");
    assert!(dest_end <= path_start, "{timing}");
    assert!(path_start <= path_end, "{timing}");
    assert!(dest_end - dest_start >= 80, "dest phase elapsed: {timing}");
    assert!(path_end - path_start >= 80, "path phase elapsed: {timing}");
    assert!(
        v.get("path_error").is_none(),
        "a successful path report has no path_error: {v}"
    );
}

#[test]
fn a_failed_path_report_keeps_the_destination_result_and_bounds_the_error() {
    let (dir, stub) = setup();
    let huge = format!("synthetic path-report failure: {}", "x".repeat(5000));
    std::fs::write(dir.path().join("path-fail-msg"), huge).unwrap();
    let out = trace(&dir, &stub, &["--peer", "sea"]);
    assert!(
        out.status.success(),
        "a path failure still returns the destination measurement: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["addr"], "203.0.113.9");
    assert_eq!(v["hops"].as_array().unwrap().len(), 0);
    assert_eq!(v["raw"], "");
    let error = v["path_error"].as_str().unwrap();
    assert!(error.contains("synthetic path-report failure"), "{error}");
    assert!(
        error.len() <= 512,
        "path_error is bounded to 512 bytes, got {}",
        error.len()
    );
    assert!(v["dest_probe"]["error"].is_null());
    assert_eq!(v["dest_probe"]["probes"].as_array().unwrap().len(), 100);
    let timing = &v["timing"];
    assert_eq!(timing["measurement_order"], "dest_first");
    assert!(
        timing["path_report_end_ms"].as_u64().unwrap()
            >= timing["path_report_start_ms"].as_u64().unwrap()
    );
}

#[test]
fn only_peers_of_the_config_can_be_traced() {
    let (dir, stub) = setup();
    for extra in [
        vec!["--peer", "8.8.8.8"],
        vec!["--peer", "sea", "--family", "6"],
        vec!["--peer", "sea", "--proto", "tcp"],
        vec!["--peer", "sea", "--proto", "udp"],
    ] {
        let out = trace(&dir, &stub, &extra);
        assert!(!out.status.success(), "{extra:?} should be refused");
        assert!(out.stdout.is_empty());
    }
    assert!(!dir.path().join("args").exists(), "mtr must not have run");
}

#[test]
fn a_missing_mtr_says_how_to_install_it() {
    let (dir, _) = setup();
    let out = trace(
        &dir,
        std::path::Path::new("/nonexistent/mtr"),
        &["--peer", "sea"],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("mtr-tiny"));
}

#[test]
fn a_failed_path_and_destination_probe_return_a_bounded_error_naming_both() {
    let (dir, stub) = setup();
    let huge = format!("synthetic path-report failure: {}", "x".repeat(5000));
    std::fs::write(dir.path().join("path-fail-msg"), huge).unwrap();
    std::fs::write(dir.path().join("dest-fail"), "x").unwrap();
    let out = trace(&dir, &stub, &["--peer", "sea"]);
    assert!(
        !out.status.success(),
        "both failed probes must not look like a successful trace"
    );
    assert!(out.stdout.is_empty(), "no trace document is printed");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("synthetic path-report failure"), "{stderr}");
    assert!(
        stderr.contains("synthetic destination-probe failure"),
        "{stderr}"
    );
    let payload = stderr
        .strip_prefix("pingmesh agent: ")
        .unwrap_or(&stderr)
        .trim_end();
    assert!(
        payload.len() <= 512,
        "the combined error is bounded to 512 bytes, got {}: {payload}",
        payload.len()
    );
}
