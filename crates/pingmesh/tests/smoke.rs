//! End-to-end smoke test (slow, deliberately few): the real `pingmesh`
//! binary as Agents and as the Controller, wired together the way
//! production is.
//!
//! - three Agents in network namespaces (ams, fra, sjc), each pinging the
//!   other two;
//! - a real `sshd` on localhost with keys generated for this run, and a real
//!   `ssh` client inside `pingmesh controller run` pulling the Agents;
//! - a real ClickHouse (Docker);
//! - one injected impairment: the Pair ams -> fra is blocked (nftables);
//!   and, if the kernel has IPv6, fra -> sjc is blocked over IPv6 only.
//!
//! It checks the wiring, not the logic: SSH, the export format and
//! ClickHouse end to end. The Matrix, over HTTP as JSON and as HTML, must
//! show ams -> fra Unreachable and every other Pair Healthy. The IPv6
//! Matrix must show ams -> fra and fra -> sjc Unreachable and the rest
//! Healthy; on a kernel without IPv6 the Probes have no IPv6 addresses, and
//! every IPv6 cell is not applicable. It takes about two minutes: a Pair's
//! state is only shown for a complete one-minute Window.
//!
//! Needs root, network namespaces, nftables, Docker, `ssh` and
//! `/usr/sbin/sshd`. Everything it starts (sshd, Agents, Controller,
//! namespaces) is torn down when it ends, pass or fail.

use std::fs::File;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pingmesh_export::{AgentConfig, Peer};
use pingmesh_testkit::agent::Agent;
use pingmesh_testkit::sshd::Sshd;
use pingmesh_testkit::{Impairment, Lab, Process, clickhouse, ipv6_available, pingmesh_binary};
use scraper::{Html, Selector};
use serde_json::Value;

const METROS: [&str; 3] = ["ams", "fra", "sjc"];
const TCP_PORT: u16 = 7070;
const UDP_PORT: u16 = 7071;

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// `GET path` from the Controller, as plain HTTP/1.0 so the body is not chunked.
fn http_get(addr: &str, path: &str) -> Result<String, String> {
    let mut stream = TcpStream::connect(addr).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .map_err(|e| e.to_string())?;
    write!(stream, "GET {path} HTTP/1.0\r\nHost: {addr}\r\n\r\n").map_err(|e| e.to_string())?;
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .map_err(|e| e.to_string())?;
    let (head, body) = response
        .split_once("\r\n\r\n")
        .ok_or("malformed HTTP response")?;
    if !head.starts_with("HTTP/1.0 200") && !head.starts_with("HTTP/1.1 200") {
        return Err(format!("GET {path}: {}", head.lines().next().unwrap_or("")));
    }
    Ok(body.to_string())
}

fn matrix_json(addr: &str, path: &str) -> Result<Value, String> {
    http_get(addr, path).and_then(|b| serde_json::from_str(&b).map_err(|e| e.to_string()))
}

/// The Matrix cell `src` -> `dst` from the JSON.
fn cell<'a>(matrix: &'a Value, src: &str, dst: &str) -> &'a Value {
    matrix["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["source"] == src)
        .and_then(|r| {
            r["cells"]
                .as_array()?
                .iter()
                .find(|c| c["destination"] == dst)
        })
        .unwrap_or_else(|| panic!("no cell {src}->{dst} in {matrix}"))
}

fn off_diagonal() -> impl Iterator<Item = (&'static str, &'static str)> {
    METROS
        .into_iter()
        .flat_map(|s| METROS.into_iter().map(move |d| (s, d)))
        .filter(|(s, d)| s != d)
}

#[test]
fn matrix_shows_a_blocked_pair_as_unreachable_over_real_ssh() {
    let work = tempfile::Builder::new()
        .prefix("pingmesh-smoke-")
        .tempdir()
        .unwrap();

    // Everything below cleans itself up on drop (in reverse order), also
    // when an assertion panics.
    let sshd = Sshd::start().expect("start sshd");
    let ch = clickhouse::clickhouse();
    let lab = Lab::new(3).expect("create network namespaces (needs root)");
    let agents: Vec<Agent> = (0..3)
        .map(|i| Agent::start(lab.node(i)).expect("start Agent"))
        .collect();

    // The Controller: the real binary, in the root namespace.
    let config = work.path().join("controller.toml");
    let probes: String = METROS
        .iter()
        .zip(&agents)
        .zip(lab.nodes())
        .map(|((metro, agent), node)| {
            let ipv6 = node
                .addr6()
                .map(|a| format!("ipv6 = \"{a}\"\n"))
                .unwrap_or_default();
            format!(
                "[[probes]]\nmetro = \"{metro}\"\naddress = \"root@127.0.0.1\"\nstate_dir = {:?}\n{ipv6}\n",
                agent.state_dir().display().to_string()
            )
        })
        .collect();
    std::fs::write(
        &config,
        format!(
            "[http]\nbind = \"127.0.0.1:0\"\n\n\
             [clickhouse]\nurl = {:?}\ndatabase = {:?}\nuser = {:?}\npassword = {:?}\n\n\
             [collector]\ninterval_secs = 5\n\n\
             [ssh]\nidentity_file = {:?}\nport = {}\nknown_hosts_file = {:?}\n\
             host_key_checking = \"yes\"\nconnect_timeout_secs = 5\ncommand_timeout_secs = 20\n\
             agent_command = {:?}\n\n{probes}",
            ch.url,
            clickhouse::fresh_database(),
            clickhouse::USER,
            clickhouse::PASSWORD,
            sshd.identity_file().display().to_string(),
            sshd.port(),
            sshd.known_hosts_file().display().to_string(),
            pingmesh_binary().display().to_string(),
        ),
    )
    .unwrap();
    let log_path = work.path().join("controller.log");
    let _controller = Process::spawn(
        Command::new(pingmesh_binary())
            .args(["controller", "run", "--config"])
            .arg(&config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&log_path).unwrap()),
    )
    .expect("start the Controller");
    let controller_log = || std::fs::read_to_string(&log_path).unwrap_or_default();
    let addr = {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let log = controller_log();
            if let Some(rest) = log.split("serving on http://").nth(1) {
                break rest.lines().next().unwrap().trim().to_string();
            }
            assert!(Instant::now() < deadline, "Controller did not start: {log}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };

    // Configure the mesh: every Agent pings the other two. Then inject the
    // impairment before the first full Window begins.
    let nodes = lab.nodes();
    for i in 0..3 {
        let peers = (0..3)
            .filter(|&j| j != i)
            .map(|j| Peer {
                metro: METROS[j].into(),
                ipv4: Some(nodes[j].addr()),
                ipv6: nodes[j].addr6(),
            })
            .collect();
        agents[i]
            .apply_config(&AgentConfig {
                metro: METROS[i].into(),
                tcp_port: TCP_PORT,
                udp_port: UDP_PORT,
                peers,
                limits: Default::default(),
                firewall: None,
                early_traces: None,
            })
            .expect("apply-config");
    }
    lab.impair(&nodes[0], &nodes[1], Impairment::Block)
        .expect("block ams -> fra");
    // UDP alone blocked on ams -> sjc: TCP/ICMP stay Healthy there while
    // STAMP is Unreachable (ticket 27 criterion 2, whole-system).
    lab.impair(&nodes[0], &nodes[2], Impairment::BlockUdp)
        .expect("block STAMP ams -> sjc");
    let ipv6 = ipv6_available();
    if ipv6 {
        lab.impair(&nodes[1], &nodes[2], Impairment::BlockIpv6)
            .expect("block fra -> sjc over IPv6");
    }
    // First Window that the Agents see from its first second to its last.
    let first_full_window = (unix_now() + 3) / 60 * 60 + 60;

    // Wait for the Matrix to show a Window of that kind, with data for every
    // Pair, which takes until a collection round after it ends.
    let deadline =
        Instant::now() + Duration::from_secs((first_full_window + 60 + 60 - unix_now()) as u64);
    // Both Meshes' TCP and STAMP Matrices, for the same Window.
    let mut last: String;
    let (matrix, matrix6, stamp_matrix, stamp_matrix6) = loop {
        let fetched = (|| -> Result<(Value, Value, Value, Value), String> {
            Ok((
                matrix_json(&addr, "/api/matrix?family=ipv4")?,
                matrix_json(&addr, "/api/matrix?family=ipv6")?,
                matrix_json(&addr, "/api/matrix?protocol=stamp&family=ipv4")?,
                matrix_json(&addr, "/api/matrix?protocol=stamp&family=ipv6")?,
            ))
        })();
        match fetched {
            Ok((m, m6, sm, sm6)) => {
                let complete = |m: &Value| {
                    m["window_start"].as_i64().unwrap() >= first_full_window
                        && off_diagonal().all(|(s, d)| {
                            !matches!(cell(m, s, d)["state"].as_str(), Some("no_data" | "stale"))
                        })
                };
                if complete(&m)
                    && complete(&m6)
                    && complete(&sm)
                    && complete(&sm6)
                    && m["window_start"] == m6["window_start"]
                    && m["window_start"] == sm["window_start"]
                    && m["window_start"] == sm6["window_start"]
                {
                    break (m, m6, sm, sm6);
                }
                last = format!("{m}\n{m6}\n{sm}\n{sm6}");
            }
            Err(e) => last = e,
        }
        assert!(
            Instant::now() < deadline,
            "no complete Matrix for the Window at {first_full_window}.\n\
             last response: {last}\ncontroller log:\n{}\nsshd log:\n{}",
            controller_log(),
            sshd.log()
        );
        std::thread::sleep(Duration::from_secs(2));
    };

    // JSON: the blocked Pair is Unreachable, every other Pair is Healthy.
    for (src, dst) in off_diagonal() {
        let c = cell(&matrix, src, dst);
        if (src, dst) == ("ams", "fra") {
            assert_eq!(c["state"], "unreachable", "ams->fra: {c}");
            assert_eq!(c["answered"], 0, "ams->fra: {c}");
            assert!(c["sent"].as_u64().unwrap() > 0, "ams->fra: {c}");
            assert!(c["p50_ms"].is_null(), "ams->fra: {c}");
        } else {
            let (sent, answered) = (c["sent"].as_u64().unwrap(), c["answered"].as_u64().unwrap());
            // A Ping lost on the way up is loss, which makes a Pair Degraded.
            let want: &[&str] = if answered == sent {
                &["healthy"]
            } else {
                &["healthy", "degraded"]
            };
            assert!(
                want.contains(&c["state"].as_str().unwrap()),
                "{src}->{dst}: {c}"
            );
            assert!(sent > 0 && answered * 10 >= sent * 9, "{src}->{dst}: {c}");
            assert!(c["p50_ms"].as_f64().unwrap() > 0.0, "{src}->{dst}: {c}");
        }
    }

    // The IPv6 Mesh: its own Matrix, Unreachable only where IPv6 is blocked.
    for (src, dst) in off_diagonal() {
        let c = cell(&matrix6, src, dst);
        let want = match (ipv6, (src, dst)) {
            (false, _) => "not_applicable",
            (true, ("ams", "fra") | ("fra", "sjc")) => "unreachable",
            (true, _) => "healthy",
        };
        assert_eq!(c["state"], want, "IPv6 {src}->{dst}: {c}");
    }

    // STAMP over the real export/SSH/ClickHouse: UDP blocked (BlockUdp)
    // makes ams->sjc Unreachable under STAMP while TCP stays Healthy
    // there; ams->fra is Unreachable (Block blocks UDP too); IPv6 fra->sjc
    // is blocked by BlockIpv6. Every other STAMP Pair is Healthy.
    for (src, dst) in off_diagonal() {
        let c = cell(&stamp_matrix, src, dst);
        let blocked_v4 = (src, dst) == ("ams", "fra") || (src, dst) == ("ams", "sjc");
        if blocked_v4 {
            assert_eq!(c["state"], "unreachable", "STAMP {src}->{dst}: {c}");
            assert_eq!(c["answered"], 0, "STAMP {src}->{dst}: {c}");
            assert!(c["sent"].as_u64().unwrap() > 0, "STAMP {src}->{dst}: {c}");
        } else {
            let (sent, answered) = (c["sent"].as_u64().unwrap(), c["answered"].as_u64().unwrap());
            assert_eq!(c["state"], "healthy", "STAMP {src}->{dst}: {c}");
            assert!(
                sent > 0 && answered * 10 >= sent * 9,
                "STAMP {src}->{dst}: {c}"
            );
            assert!(
                c["p50_ms"].as_f64().unwrap() > 0.0,
                "STAMP {src}->{dst}: {c}"
            );
        }
        let c6 = cell(&stamp_matrix6, src, dst);
        let blocked_v6 = (ipv6, (src, dst)) == (true, ("ams", "fra"))
            || (ipv6, (src, dst)) == (true, ("ams", "sjc"))
            || (ipv6, (src, dst)) == (true, ("fra", "sjc"));
        if !ipv6 {
            assert_eq!(
                c6["state"], "not_applicable",
                "STAMP IPv6 {src}->{dst}: {c6}"
            );
        } else if blocked_v6 {
            assert_eq!(c6["state"], "unreachable", "STAMP IPv6 {src}->{dst}: {c6}");
            assert_eq!(c6["answered"], 0, "STAMP IPv6 {src}->{dst}: {c6}");
        } else {
            assert_eq!(c6["state"], "healthy", "STAMP IPv6 {src}->{dst}: {c6}");
        }
    }
    // The TCP Matrix still has ams->sjc Healthy despite STAMP being blocked.
    assert_eq!(cell(&matrix, "ams", "sjc")["state"], "healthy");

    // The real STAMP export carries direction readings and absolute
    // one-way delay (withheld as clock_offset_unknown when unsynchronised)
    // through the Pair JSON, and the Pair page renders them.
    let shown = matrix["window_start"].as_i64().unwrap();
    let pair: Value = matrix_json(
        &addr,
        &format!("/api/pair?src=fra&dst=ams&protocol=stamp&window={shown}"),
    )
    .expect("STAMP Pair JSON");
    let stamp_history = pair["forward"]["protocols"]
        .as_array()
        .expect("protocols")
        .iter()
        .find(|p| p["protocol"] == "stamp")
        .expect("STAMP history on the Pair page");
    let now = stamp_history["windows"].as_array().unwrap().last().unwrap();
    assert!(
        now["one_way"].is_object(),
        "direction changes from the real Agent: {now}"
    );
    let absolute = &now["one_way_absolute"];
    assert!(
        absolute.is_object(),
        "absolute one-way block present: {now}"
    );
    if let Some(reason) = absolute["withheld"].as_str() {
        assert!(
            [
                "clock_suspect",
                "clock_offset_unknown",
                "clock_error_too_large"
            ]
            .contains(&reason),
            "withheld reason {reason}: {now}"
        );
    } else {
        assert!(
            absolute["forward_ms"].is_number() && absolute["reverse_ms"].is_number(),
            "published absolute delay has both directions: {now}"
        );
    }

    // The STAMP HTML view renders through the switch, not just the default.
    let stamp_html =
        Html::parse_document(&http_get(&addr, "/?protocol=stamp").expect("GET /?protocol=stamp"));
    let html_stamp_cell = |src: &str, dst: &str| {
        let sel = Selector::parse(&format!(r#"td[data-src="{src}"][data-dst="{dst}"]"#)).unwrap();
        stamp_html
            .select(&sel)
            .next()
            .unwrap_or_else(|| panic!("no STAMP HTML cell {src}->{dst}"))
            .value()
            .attr("data-state")
            .unwrap()
            .to_string()
    };
    assert_eq!(html_stamp_cell("ams", "sjc"), "unreachable");
    assert_eq!(html_stamp_cell("fra", "ams"), "healthy");

    // HTML: the same blocked cell is shown as Unreachable, the reverse Pair
    // as Healthy.
    let html = Html::parse_document(&http_get(&addr, "/").expect("GET /"));
    let html_cell = |src: &str, dst: &str| {
        let sel = Selector::parse(&format!(r#"td[data-src="{src}"][data-dst="{dst}"]"#)).unwrap();
        let td = html
            .select(&sel)
            .next()
            .unwrap_or_else(|| panic!("no HTML cell {src}->{dst}"));
        (
            td.value().attr("data-state").unwrap().to_string(),
            td.text().collect::<String>(),
        )
    };
    let (state, text) = html_cell("ams", "fra");
    assert_eq!(state, "unreachable");
    assert!(text.contains("Unreachable"), "{text}");
    let (state, text) = html_cell("fra", "ams");
    assert_eq!(state, "healthy");
    assert!(text.contains("Healthy"), "{text}");
}

/// The Matrix of the IPv4 TCP Mesh in the Window at `start`, once every
/// off-diagonal cell in it has data (not `no_data`, not `stale`), or the
/// last one seen when `deadline` passes.
fn settled_matrix_for(
    addr: &str,
    protocol: Option<&str>,
    start: i64,
    deadline: Instant,
) -> Result<Value, String> {
    let path = match protocol {
        Some(p) => format!("/api/matrix?protocol={p}&window={start}"),
        None => format!("/api/matrix?window={start}"),
    };
    let mut last;
    loop {
        match http_get(addr, &path) {
            Ok(body) => {
                let m: Value = serde_json::from_str(&body).expect("Matrix JSON");
                let fresh = off_diagonal().all(|(s, d)| {
                    !matches!(cell(&m, s, d)["state"].as_str(), Some("no_data" | "stale"))
                });
                if fresh || Instant::now() >= deadline {
                    return Ok(m);
                }
                last = body;
            }
            Err(e) => last = e,
        }
        if Instant::now() >= deadline {
            return Err(last);
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn settled_matrix(addr: &str, start: i64, deadline: Instant) -> Result<Value, String> {
    settled_matrix_for(addr, None, start, deadline)
}

/// One Agent upgrade over real SSH: `pingmesh controller upgrade-agents
/// --metro sjc` copies the binary to the "Probe", restarts its service
/// (here a stand-in `systemctl` that restarts sjc's Agent in its
/// namespace from the installed binary), checks its version and pulls it,
/// while `pingmesh controller run` keeps collecting. sjc's row stays
/// Healthy across the upgrade, apart from at most the one Window in which
/// its Agent restarted.
#[test]
fn upgrading_one_agent_keeps_its_row_healthy_over_real_ssh() {
    let work = tempfile::Builder::new()
        .prefix("pingmesh-smoke-upgrade-")
        .tempdir()
        .unwrap();
    let w = work.path();
    let sshd = Sshd::start().expect("start sshd");
    let ch = clickhouse::clickhouse();
    let lab = Lab::new(3).expect("create network namespaces (needs root)");
    let agents: Vec<Agent> = (0..3)
        .map(|i| Agent::start(lab.node(i)).expect("start Agent"))
        .collect();
    let sjc = &agents[2];

    // What is "installed on the Probes": a copy of the release, which the
    // Controllers run `export` with.
    let installed = w.join("bin/pingmesh");
    std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
    std::fs::copy(pingmesh_binary(), &installed).unwrap();
    // systemctl on sjc: `restart` stops the running Agent and starts the
    // installed binary in sjc's namespace on the same state dir.
    let pid_file = w.join("sjc.pid");
    std::fs::write(&pid_file, sjc.pid().to_string()).unwrap();
    let systemctl = w.join("systemctl");
    let systemctl_log = w.join("systemctl.log");
    std::fs::write(
        &systemctl,
        format!(
            "#!/bin/sh\n\
             echo \"$@\" >> '{log}'\n\
             [ \"$1\" = restart ] || exit 0\n\
             kill \"$(cat '{pid}')\"; sleep 0.3\n\
             setsid ip netns exec '{ns}' '{bin}' agent run --state-dir '{state}' \
             </dev/null >>'{agent_log}' 2>&1 &\n\
             echo $! > '{pid}'\n",
            log = systemctl_log.display(),
            pid = pid_file.display(),
            ns = sjc.node().name(),
            bin = installed.display(),
            state = sjc.state_dir().display(),
            agent_log = w.join("sjc-upgraded.log").display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o755)).unwrap();

    let probes: String = METROS
        .iter()
        .zip(&agents)
        .map(|(metro, agent)| {
            format!(
                "[[probes]]\nmetro = \"{metro}\"\naddress = \"root@127.0.0.1\"\nstate_dir = {:?}\n\n",
                agent.state_dir().display().to_string()
            )
        })
        .collect();
    let config = w.join("controller.toml");
    std::fs::write(
        &config,
        format!(
            "primary = true\n\n[http]\nbind = \"127.0.0.1:0\"\n\n\
             [clickhouse]\nurl = {:?}\ndatabase = {:?}\nuser = {:?}\npassword = {:?}\n\n\
             [collector]\ninterval_secs = 5\n\n\
             [ssh]\nidentity_file = {:?}\nport = {}\nknown_hosts_file = {:?}\n\
             host_key_checking = \"yes\"\nconnect_timeout_secs = 5\ncommand_timeout_secs = 20\n\
             agent_command = {:?}\nagent_unit_path = {:?}\nsystemctl_command = {:?}\n\n{probes}",
            ch.url,
            clickhouse::fresh_database(),
            clickhouse::USER,
            clickhouse::PASSWORD,
            sshd.identity_file().display().to_string(),
            sshd.port(),
            sshd.known_hosts_file().display().to_string(),
            installed.display().to_string(),
            w.join("units/pingmesh-agent.service").display().to_string(),
            systemctl.display().to_string(),
        ),
    )
    .unwrap();
    let log_path = w.join("controller.log");
    let _controller = Process::spawn(
        Command::new(pingmesh_binary())
            .args(["controller", "run", "--config"])
            .arg(&config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&log_path).unwrap()),
    )
    .expect("start the Controller");
    let controller_log = || std::fs::read_to_string(&log_path).unwrap_or_default();
    let addr = {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let log = controller_log();
            if let Some(rest) = log.split("serving on http://").nth(1) {
                break rest.lines().next().unwrap().trim().to_string();
            }
            assert!(Instant::now() < deadline, "Controller did not start: {log}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let nodes = lab.nodes();
    for i in 0..3 {
        let peers = (0..3)
            .filter(|&j| j != i)
            .map(|j| Peer {
                metro: METROS[j].into(),
                ipv4: Some(nodes[j].addr()),
                ipv6: nodes[j].addr6(),
            })
            .collect();
        agents[i]
            .apply_config(&AgentConfig {
                metro: METROS[i].into(),
                tcp_port: TCP_PORT,
                udp_port: UDP_PORT,
                peers,
                limits: Default::default(),
                firewall: None,
                early_traces: None,
            })
            .expect("apply-config");
    }
    // A Window before the upgrade, the one it happens in, and one after.
    let before = (unix_now() + 3) / 60 * 60 + 60;
    let during = before + 60;
    let after = during + 60;

    // Upgrade sjc a third of the way into its Window.
    std::thread::sleep(Duration::from_secs((during + 20 - unix_now()).max(0) as u64));
    let old_inode = std::fs::metadata(&installed).unwrap().ino();
    let upgrade = Command::new(pingmesh_binary())
        .args(["controller", "upgrade-agents", "--config"])
        .arg(&config)
        .args(["--metro", "sjc"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let upgrade_log = String::from_utf8_lossy(&upgrade.stderr);
    assert!(
        upgrade.status.success(),
        "upgrade-agents failed: {upgrade_log}\nsshd log:\n{}",
        sshd.log()
    );
    assert!(upgrade_log.contains("upgraded sjc"), "{upgrade_log}");
    assert!(unix_now() < after, "the upgrade ran past its Window");

    // The release went in place of the installed binary, the service was
    // restarted, and sjc's Agent now runs from the new file.
    assert_ne!(std::fs::metadata(&installed).unwrap().ino(), old_inode);
    assert_eq!(
        std::fs::read(&installed).unwrap(),
        std::fs::read(pingmesh_binary()).unwrap()
    );
    assert_eq!(
        std::fs::read_to_string(&systemctl_log).unwrap(),
        "daemon-reload\nenable pingmesh-agent.service\nrestart pingmesh-agent.service\n"
    );
    let new_pid = std::fs::read_to_string(&pid_file).unwrap();
    assert_ne!(new_pid.trim(), sjc.pid().to_string());
    assert_eq!(
        std::fs::read_link(format!("/proc/{}/exe", new_pid.trim())).unwrap(),
        installed
    );

    // sjc's row, Window by Window: Healthy apart from at most one Window.
    // The peers pinging sjc must also keep exporting: a stale reflected
    // count in their STAMP Windows must not make the Controller refuse
    // their entire stream and grey out ams's and fra's rows.
    let deadline = Instant::now() + Duration::from_secs((after + 60 + 60 - unix_now()) as u64);
    let mut not_healthy = Vec::new();
    let mut stale_peers = Vec::new();
    for start in [before, during, after] {
        let m = settled_matrix(&addr, start, deadline).unwrap_or_else(|e| {
            panic!(
                "no Matrix for the Window at {start}: {e}\ncontroller log:\n{}",
                controller_log()
            )
        });
        for dst in ["ams", "fra"] {
            let c = cell(&m, "sjc", dst);
            if c["state"] != "healthy" {
                not_healthy.push((start, dst, c.clone()));
            }
            let peer = cell(&m, dst, "sjc");
            if peer["state"] == "stale" {
                stale_peers.push((start, dst, peer.clone()));
            }
        }
    }
    // Keep a copy of the Controller's log outside the TempDir that is
    // about to disappear, so a failure's evidence survives for the report.
    let controller_log = controller_log();
    let preserved_log = std::env::temp_dir().join(format!(
        "pingmesh-smoke-upgrade-controller-{}.log",
        std::process::id()
    ));
    std::fs::write(&preserved_log, &controller_log).expect("preserve controller log");
    let windows: std::collections::BTreeSet<i64> = not_healthy.iter().map(|n| n.0).collect();
    assert!(
        windows.len() <= 1 && !windows.contains(&after),
        "sjc's row (upgrade in the Window at {during}): {not_healthy:?}\n\
         log of the upgraded Agent:\n{}\ncontroller log (kept at {}):\n{controller_log}",
        std::fs::read_to_string(w.join("sjc-upgraded.log")).unwrap_or_default(),
        preserved_log.display()
    );
    assert!(
        stale_peers.is_empty(),
        "ams and fra stopped being ingested while/after sjc restarted \
         (upgrade in the Window at {during}): {stale_peers:?}\n\
         controller log (kept at {}):\n{controller_log}",
        preserved_log.display()
    );
    assert!(
        !controller_log.contains("reflected count"),
        "the Controller complained about a reflected count across the restart; \
         it should never see an inconsistent one from the Agent, and if it does \
         it drops it with a warning rather than refusing the stream\n\
         controller log (kept at {}):\n{controller_log}",
        preserved_log.display()
    );
    for metro in ["ams", "fra"] {
        assert!(
            !controller_log.contains(&format!("pulling {metro}:")),
            "the Controller failed to pull {metro} across sjc's restart\n\
             controller log (kept at {}):\n{controller_log}",
            preserved_log.display()
        );
    }
}

/// The CSV Inventory end to end, with no API: three Agents' "VMs" are
/// Lab nodes, each with its own `sshd` (the shared key installed, as when
/// VMs are provisioned by hand) and its own files at the same paths.
/// `pingmesh controller run`, as the Primary, reads them from a CSV,
/// installs the Agent over real SSH (a stand-in `systemctl` starts the
/// installed binary on that node), pushes the peer lists, pulls the Agents
/// and shows the Mesh in the Matrix and the Probe list. Its SSH client
/// reaches the nodes from a fourth node, the Controllers' network. Nothing
/// is configured on the Agents by the test.
#[test]
fn a_csv_inventory_is_installed_pushed_and_shown_over_real_ssh_with_no_api() {
    use pingmesh_testkit::sshd::SshKeys;

    let work = tempfile::Builder::new()
        .prefix("pingmesh-smoke-csv-")
        .tempdir()
        .unwrap();
    let w = work.path();
    let ch = clickhouse::clickhouse();
    let lab = Lab::new(4).expect("create network namespaces (needs root)");
    let nodes = lab.nodes();
    let controllers = &nodes[3];

    // Each "VM" has its own disk, seen at `probe` by its sshd and every
    // session and process it starts.
    let probe = w.join("probe");
    std::fs::create_dir_all(&probe).unwrap();
    let keys = SshKeys::new().expect("generate SSH keys");
    let port = 2200;
    let sshds: Vec<Sshd> = (0..3)
        .map(|i| {
            let disk = w.join("vm").join(METROS[i]);
            std::fs::create_dir_all(&disk).unwrap();
            Sshd::start_in_node(&nodes[i], port, &keys, Some((&disk, &probe)))
                .expect("start sshd in a node")
        })
        .collect();
    let known_hosts = keys
        .known_hosts(
            &nodes[..3]
                .iter()
                .map(|n| n.addr().into())
                .collect::<Vec<_>>(),
            port,
        )
        .unwrap();

    // systemctl on a VM: `restart` starts the installed Agent there.
    let systemctl = w.join("systemctl");
    std::fs::write(
        &systemctl,
        format!(
            "#!/bin/sh\n\
             echo \"$@\" >> '{p}/systemctl.log'\n\
             [ \"$1\" = restart ] || exit 0\n\
             [ -f '{p}/agent.pid' ] && kill \"$(cat '{p}/agent.pid')\"\n\
             setsid '{p}/bin/pingmesh' agent run --state-dir '{p}/state' --test-peer-warmup-secs 0 \
             </dev/null >>'{p}/agent.log' 2>&1 &\n\
             echo $! > '{p}/agent.pid'\n",
            p = probe.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o755)).unwrap();
    // The Controller's `ssh` runs in the Controllers' network.
    let bin = w.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let ssh = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v ssh"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    std::fs::write(
        bin.join("ssh"),
        format!(
            "#!/bin/sh\nexec ip netns exec '{}' '{}' \"$@\"\n",
            controllers.name(),
            ssh.trim()
        ),
    )
    .unwrap();
    std::fs::set_permissions(bin.join("ssh"), std::fs::Permissions::from_mode(0o755)).unwrap();

    // The Inventory: the three VMs' addresses, one with its own continent.
    let csv = w.join("inventory.csv");
    let ipv6 = |i: usize| nodes[i].addr6().map(|a| a.to_string()).unwrap_or_default();
    std::fs::write(
        &csv,
        format!(
            "metro,ipv4,ipv6,continent\nams,{},{},\nfra,{},{},\nsjc,{},{},North America\n",
            nodes[0].addr(),
            ipv6(0),
            nodes[1].addr(),
            ipv6(1),
            nodes[2].addr(),
            ipv6(2),
        ),
    )
    .unwrap();
    let config = w.join("controller.toml");
    std::fs::write(
        &config,
        format!(
            "primary = true\n\n[http]\nbind = \"127.0.0.1:0\"\n\n\
             [clickhouse]\nurl = {:?}\ndatabase = {:?}\nuser = {:?}\npassword = {:?}\n\n\
             [collector]\ninterval_secs = 5\n\n\
             [ssh]\nidentity_file = {:?}\nport = {port}\nknown_hosts_file = {:?}\n\
             connect_timeout_secs = 5\ncommand_timeout_secs = 10\n\
             agent_command = {:?}\nstate_dir = {:?}\nagent_unit_path = {:?}\nsystemctl_command = {:?}\n\n\
             [fleet]\ninventory_csv = {:?}\nreconcile_interval_secs = 10\nfirewall = \"none\"\n\n\
             [fleet.vultr]\napi_url = \"http://127.0.0.1:9/v2\" # nothing answers here\n",
            ch.url,
            clickhouse::fresh_database(),
            clickhouse::USER,
            clickhouse::PASSWORD,
            keys.identity_file().display().to_string(),
            known_hosts.display().to_string(),
            probe.join("bin/pingmesh").display().to_string(),
            probe.join("state").display().to_string(),
            probe.join("units/pingmesh-agent.service").display().to_string(),
            systemctl.display().to_string(),
            csv.display().to_string(),
        ),
    )
    .unwrap();
    let log_path = w.join("controller.log");
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let _controller = Process::spawn(
        Command::new(pingmesh_binary())
            .args(["controller", "run", "--config"])
            .arg(&config)
            .env("PATH", path)
            .env_remove("VULTR_API_KEY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&log_path).unwrap()),
    )
    .expect("start the Controller");
    let controller_log = || std::fs::read_to_string(&log_path).unwrap_or_default();
    let vm_log = |m: &str, file: &str| {
        std::fs::read_to_string(w.join("vm").join(m).join(file)).unwrap_or_default()
    };
    let addr = {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let log = controller_log();
            if let Some(rest) = log.split("serving on http://").nth(1) {
                break rest.lines().next().unwrap().trim().to_string();
            }
            assert!(Instant::now() < deadline, "Controller did not start: {log}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };

    // Wait for every VM's Agent to be installed, started and configured.
    let deadline = Instant::now() + Duration::from_secs(90);
    while !METROS
        .iter()
        .all(|m| w.join("vm").join(m).join("state/config.json").exists())
    {
        assert!(
            Instant::now() < deadline,
            "not every Agent got its config.\ncontroller log:\n{}\nsshd logs:\n{}",
            controller_log(),
            sshds.iter().map(|s| s.log()).collect::<Vec<_>>().join("\n")
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    let configured = unix_now();
    for (i, m) in METROS.iter().enumerate() {
        let vm = w.join("vm").join(m);
        assert_eq!(
            std::fs::read(vm.join("bin/pingmesh")).unwrap(),
            std::fs::read(pingmesh_binary()).unwrap(),
            "{m}: the installed binary"
        );
        assert_eq!(
            vm_log(m, "systemctl.log"),
            "daemon-reload\nenable pingmesh-agent.service\nrestart pingmesh-agent.service\n",
            "{m}"
        );
        let pushed: AgentConfig =
            serde_json::from_str(&std::fs::read_to_string(vm.join("state/config.json")).unwrap())
                .unwrap();
        assert_eq!(pushed.metro, *m);
        let peers: Vec<(String, Option<std::net::Ipv4Addr>)> = pushed
            .peers
            .iter()
            .map(|p| (p.metro.clone(), p.ipv4))
            .collect();
        let want: Vec<(String, Option<std::net::Ipv4Addr>)> = (0..3)
            .filter(|&j| j != i)
            .map(|j| (METROS[j].to_string(), Some(nodes[j].addr())))
            .collect();
        assert_eq!(peers, want, "{m}'s peer list");
    }

    // The Matrix: a complete Window from the configured Agents, every Pair
    // measured over the network between the nodes.
    let first_full_window = (configured + 3) / 60 * 60 + 60;
    let deadline =
        Instant::now() + Duration::from_secs((first_full_window + 60 + 60 - unix_now()) as u64);
    let matrix = settled_matrix(&addr, first_full_window, deadline).unwrap_or_else(|e| {
        panic!(
            "no Matrix for the Window at {first_full_window}: {e}\ncontroller log:\n{}\nams Agent:\n{}",
            controller_log(),
            vm_log("ams", "agent.log")
        )
    });
    for (src, dst) in off_diagonal() {
        let c = cell(&matrix, src, dst);
        let (sent, answered) = (c["sent"].as_u64().unwrap(), c["answered"].as_u64().unwrap());
        assert!(
            sent > 0 && answered * 10 >= sent * 9,
            "{src}->{dst}: {c}\n{matrix}"
        );
        assert!(c["p50_ms"].as_f64().unwrap() > 0.0, "{src}->{dst}: {c}");
    }
    // The same real Agents answer each other over STAMP; the CSV smoke
    // also shows the STAMP Matrix healthy end to end.
    let stamp_matrix = settled_matrix_for(&addr, Some("stamp"), first_full_window, deadline)
        .unwrap_or_else(|e| panic!("no STAMP Matrix for {first_full_window}: {e}"));
    for (src, dst) in off_diagonal() {
        let c = cell(&stamp_matrix, src, dst);
        let (sent, answered) = (c["sent"].as_u64().unwrap(), c["answered"].as_u64().unwrap());
        assert_eq!(c["state"], "healthy", "STAMP {src}->{dst}: {c}");
        assert!(
            sent > 0 && answered * 10 >= sent * 9,
            "STAMP {src}->{dst}: {c}"
        );
        assert!(
            c["p50_ms"].as_f64().unwrap() > 0.0,
            "STAMP {src}->{dst}: {c}"
        );
    }

    // Continents from the built-in table (ams, fra) and the CSV (sjc),
    // in the canonical display order (ADR-0011: North America before Europe).
    assert_eq!(
        matrix["groups"],
        serde_json::json!([
            {"continent": "North America", "probes": ["sjc"]},
            {"continent": "Europe", "probes": ["ams", "fra"]},
        ])
    );
    let list: Value =
        serde_json::from_str(&http_get(&addr, "/api/probes").expect("GET /api/probes")).unwrap();
    for (i, m) in METROS.iter().enumerate() {
        let row = list["probes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["metro"] == *m)
            .unwrap_or_else(|| panic!("{m} not in {list}"));
        assert_eq!(row["source"], "csv");
        assert_eq!(row["ipv4"], nodes[i].addr().to_string());
        assert!(row["last_pull"].as_i64().is_some(), "{row}");
    }
    let html = http_get(&addr, "/").expect("GET /");
    assert!(
        html.contains(r#"data-src="ams""#),
        "the Matrix page shows the Probes"
    );
    // No Cloud was ever asked for anything.
    assert!(
        !controller_log().contains("127.0.0.1:9"),
        "{}",
        controller_log()
    );
}
