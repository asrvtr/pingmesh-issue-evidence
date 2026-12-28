//! Release B1 black-box: a short (one-minute-class) TCP burst triggers an
//! Agent early trace whose destination phase starts while the loss is still
//! active, and the result lands in the separate trace outbox.

use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pingmesh_export::{AgentConfig, EARLY_ORIGIN, Limits, Peer, TraceExportLine};
use pingmesh_testkit::agent::{Agent, RunOptions};
use pingmesh_testkit::{Impairment, Lab, pingmesh_binary};

const REPORT: &str = "Start: 2026-12-20T10:00:00+0000
HOST: itm                         Loss%   Snt   Last   Avg  Best  Wrst StDev
  1.|-- 10.1.0.1                   0.0%    30    0.5   0.6   0.4   1.0   0.2
  2.|-- 203.0.113.9                0.0%    30  290.0 291.5 288.0 300.1   4.4
";

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn stub(path: &std::path::Path, log: &std::path::Path) {
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'mtr 0.95'; exit 0; fi\nif [ \"$1\" = \"--raw\" ]; then\n  date +%s%3N >> {log}\n  sleep 1\n  i=0; while [ $i -lt 100 ]; do echo 'x 29 33000'; echo 'h 29 203.0.113.9'; echo 'p 29 1000 33000'; i=$((i+1)); done; exit 0\nfi\ncat <<'EOF'\n{REPORT}EOF\n",
        log = log.display()
    );
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn config(metro: &str, peer: &str, peer_ip: std::net::Ipv4Addr, early: bool) -> AgentConfig {
    AgentConfig {
        metro: metro.into(),
        tcp_port: 7070,
        udp_port: 7071,
        peers: vec![Peer {
            metro: peer.into(),
            ipv4: Some(peer_ip),
            ipv6: None,
        }],
        limits: Limits::default(),
        firewall: None,
        early_traces: Some(early),
    }
}

#[test]
fn one_minute_class_tcp_burst_starts_destination_before_burst_ends_and_writes_outbox() {
    let lab = Lab::new(2).unwrap();
    let (src, dst) = (lab.node(0), lab.node(1));
    let tmp = tempfile::tempdir().unwrap();
    let src_stub = tmp.path().join("mtr-src");
    let dst_stub = tmp.path().join("mtr-dst");
    let src_log = tmp.path().join("dest-start");
    let dst_log = tmp.path().join("dst-dest-start");
    stub(&src_stub, &src_log);
    stub(&dst_stub, &dst_log);

    let src_agent = Agent::start_with(
        &src,
        RunOptions {
            environment: vec![(
                "PINGMESH_MTR".into(),
                src_stub.to_string_lossy().into_owned(),
            )],
            ..Default::default()
        },
    )
    .unwrap();
    let dst_agent = Agent::start_with(
        &dst,
        RunOptions {
            environment: vec![(
                "PINGMESH_MTR".into(),
                dst_stub.to_string_lossy().into_owned(),
            )],
            ..Default::default()
        },
    )
    .unwrap();
    src_agent
        .apply_config(&config("ams", "fra", dst.addr(), true))
        .unwrap();
    dst_agent
        .apply_config(&config("fra", "ams", src.addr(), false))
        .unwrap();

    // Let baseline Pings start, then burst TCP-only loss (STAMP stays clean,
    // so the pooled rolling 30 s window still crosses 4 lost / >=5%).
    std::thread::sleep(Duration::from_secs(1));
    let burst_start = now_ms();
    lab.impair(&src, &dst, Impairment::BlockTcp).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let outbox = src_agent.state_dir().join("traces");
    let mut dest_started = None;
    let mut entry = None;
    while Instant::now() < deadline {
        if dest_started.is_none() {
            if let Ok(text) = std::fs::read_to_string(&src_log) {
                if let Some(first) = text.lines().next().and_then(|l| l.parse::<i64>().ok()) {
                    dest_started = Some(first);
                }
            }
        }
        if entry.is_none() {
            if let Ok(files) = std::fs::read_dir(&outbox) {
                for f in files.flatten() {
                    if let Ok(bytes) = std::fs::read(f.path())
                        && let Ok(e) =
                            serde_json::from_slice::<pingmesh_export::TraceOutboxEntry>(&bytes)
                    {
                        entry = Some(e);
                        break;
                    }
                }
            }
        }
        if dest_started.is_some() && entry.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let burst_end = now_ms();
    lab.clear_impairment(&src, &dst).unwrap();
    let dest_started = dest_started.expect("early trace destination probe did not start");
    let entry = entry.expect("no early trace written to outbox");
    assert!(
        dest_started >= burst_start && dest_started < burst_end,
        "destination started at {dest_started}, burst [{burst_start}, {burst_end}]"
    );
    assert!(
        burst_end - burst_start < 60_000,
        "test burst stayed within a one-minute-class window"
    );
    assert_eq!(entry.origin, EARLY_ORIGIN);
    assert_eq!(entry.trace_id, entry.id);
    assert!(entry.id.starts_with("early:ams:"));
    assert_eq!(entry.peer, "fra");
    assert_eq!(entry.timing.measurement_order, "dest_first");
    assert_eq!(entry.timing.dest_probe_start_ms, 0);
    assert!(entry.timing.dest_probe_end_ms <= entry.timing.path_report_start_ms);
    entry.validate().unwrap();

    // The separate export-traces command prints it once, then cursor skips it.
    let bin = pingmesh_binary();
    let out = std::process::Command::new(bin)
        .args(["agent", "export-traces", "--state-dir"])
        .arg(src_agent.state_dir())
        .args(["--since", ""])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<TraceExportLine> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        lines
            .iter()
            .any(|l| matches!(l, TraceExportLine::Trace(e) if e.trace_id == entry.trace_id))
    );
    let cursor = match lines.last().unwrap() {
        TraceExportLine::Cursor { cursor } => cursor.clone(),
        _ => panic!("last line must be cursor"),
    };
    let again = std::process::Command::new(bin)
        .args(["agent", "export-traces", "--state-dir"])
        .arg(src_agent.state_dir())
        .args(["--since", &cursor])
        .output()
        .unwrap();
    let again: Vec<TraceExportLine> = String::from_utf8(again.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(again.len(), 1, "only cursor after consuming entry");
}

fn nft_packet_counter(node: &pingmesh_testkit::Node, table: &str) -> u64 {
    let text = node
        .nft(&["list", "counter", "inet", table, "seen"])
        .unwrap();
    let mut words = text.split_whitespace();
    while let Some(w) = words.next() {
        if w == "packets" {
            return words.next().unwrap().parse().unwrap();
        }
    }
    panic!("no packets count in nft output: {text}");
}

#[test]
fn ping_cadence_continues_on_all_measured_protocols_while_early_mtr_is_busy() {
    let lab = Lab::new(2).unwrap();
    let (src, dst) = (lab.node(0), lab.node(1));
    let tmp = tempfile::tempdir().unwrap();
    let src_stub = tmp.path().join("mtr-src");
    let path_started = tmp.path().join("path-started");
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'mtr 0.95'; exit 0; fi\nif [ \"$1\" = \"--raw\" ]; then\n  i=0; while [ $i -lt 100 ]; do echo 'x 29 33000'; echo 'h 29 203.0.113.9'; echo 'p 29 1000 33000'; i=$((i+1)); done; exit 0\nfi\necho path > {marker}\nsleep 30\ncat <<'REPORT'\n{REPORT}REPORT\n",
        marker = path_started.display(),
        REPORT = REPORT,
    );
    std::fs::write(&src_stub, script).unwrap();
    std::fs::set_permissions(&src_stub, std::fs::Permissions::from_mode(0o755)).unwrap();

    let dst_tcp_counter = "b1_cadence_tcp";
    dst.nft_script(&format!(
        "add table inet {dst_tcp_counter}\n\
         add counter inet {dst_tcp_counter} seen\n\
         add chain inet {dst_tcp_counter} in {{ type filter hook input priority 0; }}\n\
         add rule inet {dst_tcp_counter} in ip saddr {} tcp dport 7070 counter name seen\n",
        src.addr()
    ))
    .unwrap();

    let src_agent = Agent::start_with(
        &src,
        RunOptions {
            environment: vec![(
                "PINGMESH_MTR".into(),
                src_stub.to_string_lossy().into_owned(),
            )],
            ..Default::default()
        },
    )
    .unwrap();
    let dst_agent = Agent::start(&dst).unwrap();
    src_agent
        .apply_config(&config("ams", "fra", dst.addr(), true))
        .unwrap();
    dst_agent
        .apply_config(&config("fra", "ams", src.addr(), false))
        .unwrap();
    std::thread::sleep(Duration::from_secs(2));

    let icmp = dst.count_icmp_echo_requests_from(&src).unwrap();
    let stamp = dst.count_udp_to_port_from(&src, 7071).unwrap();
    let counts = || {
        (
            nft_packet_counter(&dst, dst_tcp_counter),
            icmp.get().unwrap(),
            stamp.get().unwrap(),
        )
    };
    let idle_start = counts();
    std::thread::sleep(Duration::from_secs(10));
    let idle_end = counts();
    let idle = (
        idle_end.0 - idle_start.0,
        idle_end.1 - idle_start.1,
        idle_end.2 - idle_start.2,
    );
    for (what, n) in [("TCP", idle.0), ("ICMP", idle.1), ("STAMP", idle.2)] {
        assert!(n >= 7, "idle {what} cadence too low: {n} in 10 s");
    }

    // Trigger one early trace with a TCP-only burst, then clear the loss so
    // all three measured protocols continue arriving while mtr is busy.
    lab.impair(&src, &dst, Impairment::BlockTcp).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !path_started.exists() {
        assert!(
            Instant::now() < deadline,
            "early trace path report did not start"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    lab.clear_impairment(&src, &dst).unwrap();
    let busy_start = counts();
    std::thread::sleep(Duration::from_secs(20));
    let busy_end = counts();
    let busy = (
        busy_end.0 - busy_start.0,
        busy_end.1 - busy_start.1,
        busy_end.2 - busy_start.2,
    );
    for ((what, idle_n), busy_n) in [("TCP", idle.0), ("ICMP", idle.1), ("STAMP", idle.2)]
        .into_iter()
        .zip([busy.0, busy.1, busy.2])
    {
        assert!(
            busy_n >= 14,
            "{what} cadence blocked during busy mtr: {busy_n} in 20 s (idle {idle_n} in 10 s)"
        );
        assert!(
            busy_n * 10 >= idle_n * 13,
            "{what} cadence fell during busy mtr: busy {busy_n} in 20 s vs idle {idle_n} in 10 s"
        );
    }
    assert!(
        path_started.exists(),
        "path report must still have been running during the measurement"
    );
}
