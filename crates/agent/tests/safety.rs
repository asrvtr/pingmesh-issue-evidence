//! Seam 1, Agent safety: compiled-in caps, fail-closed and the bounded
//! buffer. Real `pingmesh` binaries run in Linux network namespaces and are
//! driven only through their command line and the network.

use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pingmesh_export::{AgentConfig, Limits, Peer, Protocol, Window};
use pingmesh_testkit::agent::{Agent, CURSOR_START, RunOptions};
use pingmesh_testkit::{Lab, pingmesh_binary};

const PORT: u16 = 7070;
const UDP_PORT: u16 = 7071;

fn peer(metro: &str, ipv4: Ipv4Addr) -> Peer {
    Peer {
        metro: metro.into(),
        ipv4: Some(ipv4),
        ipv6: None,
    }
}

fn config(metro: &str, peers: Vec<Peer>, limits: Limits) -> AgentConfig {
    AgentConfig {
        metro: metro.into(),
        tcp_port: PORT,
        udp_port: UDP_PORT,
        peers,
        limits,
        firewall: None,
        early_traces: None,
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// Start of the first Window that an Agent configured now covers in full:
/// the next minute boundary at least a few seconds (config pickup) away.
fn first_full_window_start() -> i64 {
    (unix_now() + 3) / 60 * 60 + 60
}

/// Polls `export` from the beginning until it contains the Window starting
/// at `start`, which happens shortly after `start + 60`.
fn wait_for_window(agent: &Agent, start: i64) -> Vec<Window> {
    let give_up = start + 60 + 20;
    loop {
        let export = agent.export(CURSOR_START).unwrap();
        if export.windows.iter().any(|w| w.start == start) {
            return export.windows;
        }
        assert!(
            unix_now() < give_up,
            "no Window starting at {start} by {give_up}; got {} Windows",
            export.windows.len()
        );
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// A TCP listener standing in for peers: records where each handshake came from.
struct Recorder {
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<SocketAddr>>>,
}

impl Recorder {
    fn start(listener: TcpListener) -> Recorder {
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (stop2, seen2) = (stop.clone(), seen.clone());
        std::thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((_, from)) => seen2.lock().unwrap().push(from),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1))
                    }
                    Err(e) => panic!("accept: {e}"),
                }
            }
        });
        Recorder { stop, seen }
    }

    /// Handshakes received so far from `ip`.
    fn count_from(&self, ip: Ipv4Addr) -> usize {
        let ip = IpAddr::V4(ip);
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.ip() == ip)
            .count()
    }

    /// Waits until at least `n` handshakes from `ip` have arrived; false on timeout.
    fn wait_for(&self, ip: Ipv4Addr, n: usize, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while self.count_from(ip) < n {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Lines of `log` that report a clamp of `setting`.
fn clamp_lines<'a>(log: &'a str, setting: &str) -> Vec<&'a str> {
    log.lines()
        .filter(|l| l.contains("clamped") && l.contains(setting))
        .collect()
}

#[test]
fn config_beyond_a_cap_is_clamped_and_logged_while_config_below_it_is_obeyed() {
    let lab = Lab::new(4).unwrap();
    let (greedy, slow, thrifty, listener_node) =
        (lab.node(0), lab.node(1), lab.node(2), lab.node(3));
    let recorder = Recorder::start(listener_node.tcp_listener(PORT).unwrap());
    let icmp: Vec<_> = [greedy, slow, thrifty]
        .iter()
        .map(|n| listener_node.count_icmp_echo_requests_from(n).unwrap())
        .collect();
    // Nothing reflects STAMP here, so its Pings are counted as they arrive
    // rather than as they are answered.
    let stamp: Vec<_> = [greedy, slow, thrifty]
        .iter()
        .map(|n| listener_node.count_udp_to_port_from(n, UDP_PORT).unwrap())
        .collect();
    // Pings of every protocol received so far from each of the three
    // Agents (Payload Pings' handshakes count as TCP).
    let received = || -> Vec<u64> {
        [greedy, slow, thrifty]
            .iter()
            .zip(icmp.iter().zip(&stamp))
            .map(|(n, (icmp, stamp))| {
                recorder.count_from(n.addr()) as u64 + icmp.get().unwrap() + stamp.get().unwrap()
            })
            .collect()
    };
    let to = |metro: &str| peer(metro, listener_node.addr());

    // Asks for 10 Pings/s per Pair, 9000 B payloads, 5000 Pings/s and 1 TiB of buffer.
    let greedy_agent = Agent::start(greedy).unwrap();
    greedy_agent
        .apply_config(&config(
            "ams",
            vec![to("lhr")],
            Limits {
                ping_interval_ms: Some(100),
                max_payload_bytes: Some(9000),
                max_pings_per_sec: Some(5000),
                max_buffer_bytes: Some(1 << 40),
            },
        ))
        .unwrap();
    // Lowers the per-Pair rate: one Ping every 2 s.
    let slow_agent = Agent::start(slow).unwrap();
    slow_agent
        .apply_config(&config(
            "fra",
            vec![to("lhr")],
            Limits {
                ping_interval_ms: Some(2000),
                ..Limits::default()
            },
        ))
        .unwrap();
    // Lowers the total rate: 6 Pairs at 1/s would be 6 Pings/s, but only 2/s are allowed.
    let thrifty_agent = Agent::start(thrifty).unwrap();
    thrifty_agent
        .apply_config(&config(
            "waw",
            ["lhr", "cdg", "mad", "sto", "mil", "vie"]
                .into_iter()
                .map(to)
                .collect(),
            Limits {
                max_pings_per_sec: Some(2),
                ..Limits::default()
            },
        ))
        .unwrap();
    for node in [greedy, slow, thrifty] {
        assert!(
            recorder.wait_for(node.addr(), 1, Duration::from_secs(5)),
            "no Pings from {} within 5 s",
            node.name()
        );
    }

    // Per protocol too: the combined total alone would let STAMP ignore a
    // 2 s lower rate (TCP 6 + ICMP 6 + STAMP 6 = 18 still fits some old
    // combined bounds), so the per-protocol deltas are asserted directly.
    let per_protocol = || -> Vec<[u64; 3]> {
        [greedy, slow, thrifty]
            .iter()
            .zip(icmp.iter().zip(&stamp))
            .map(|(n, (icmp, stamp))| {
                [
                    recorder.count_from(n.addr()) as u64,
                    icmp.get().unwrap(),
                    stamp.get().unwrap(),
                ]
            })
            .collect()
    };
    let before = received();
    let before_by_protocol = per_protocol();
    std::thread::sleep(Duration::from_secs(6));
    let sent_in_6s: Vec<u64> = received()
        .iter()
        .zip(&before)
        .map(|(after, before)| after - before)
        .collect();
    let sent_by_protocol: Vec<[u64; 3]> = per_protocol()
        .iter()
        .zip(&before_by_protocol)
        .map(|(after, before)| {
            [
                after[0] - before[0],
                after[1] - before[1],
                after[2] - before[2],
            ]
        })
        .collect();

    // Every Agent pings each peer over TCP, ICMP and STAMP, plus a Payload
    // Ping every 10 main Ping intervals.
    // Greedy: clamped to 1 Ping/s per Pair per protocol, so about 18, plus
    // at most one Payload Ping (unclamped: 180, plus 6).
    assert!(
        (15..=21).contains(&sent_in_6s[0]),
        "greedy Agent sent {} Pings in 6 s",
        sent_in_6s[0]
    );
    // Slow: one Ping per 2 s per protocol, so about 9, plus at most one
    // Payload Ping (at the cap: 18).
    assert!(
        (6..=12).contains(&sent_in_6s[1]),
        "slow Agent sent {} Pings in 6 s",
        sent_in_6s[1]
    );
    // Greedy: each protocol is clamped to about one Ping a second.
    for (protocol, delta) in ["TCP", "ICMP", "STAMP"]
        .into_iter()
        .zip(sent_by_protocol[0])
    {
        assert!(
            (5..=8).contains(&delta),
            "greedy Agent sent {delta} {protocol} Pings in 6 s (per protocol at 1/s): {sent_by_protocol:?}"
        );
    }
    // Slow: each protocol is lowered to one Ping every 2 s, about 3 in 6 s.
    for (protocol, delta) in ["TCP", "ICMP", "STAMP"]
        .into_iter()
        .zip(sent_by_protocol[1])
    {
        assert!(
            (2..=4).contains(&delta),
            "slow Agent sent {delta} {protocol} Pings in 6 s (per protocol at one per 2 s): {sent_by_protocol:?}"
        );
    }
    // Thrifty: 2 Pings/s over every protocol together, plus at most a
    // 3-Ping burst, so 10 to 15 (at the cap: 108, plus Payload Pings).
    // STAMP shares the one bucket, so adding it does not raise this.
    assert!(
        (10..=15).contains(&sent_in_6s[2]),
        "thrifty Agent sent {} Pings in 6 s",
        sent_in_6s[2]
    );

    let log = greedy_agent.log();
    for (setting, cap) in [
        ("ping_interval_ms", "1000"),
        ("max_payload_bytes", "1500"),
        ("max_pings_per_sec", "1000"),
        ("max_buffer_bytes", ""),
    ] {
        let lines = clamp_lines(&log, setting);
        assert!(
            lines.iter().any(|l| l.contains(cap)),
            "no clamp of {setting} to {cap:?} logged:\n{log}"
        );
    }
    for agent in [&slow_agent, &thrifty_agent] {
        let log = agent.log();
        assert!(
            !log.contains("clamped"),
            "lowering a limit is not a clamp:\n{log}"
        );
    }
}

/// A TCP listener standing in for peers that reads what each connection
/// sends: nothing for a TCP Ping, the payload for a Payload Ping.
struct PayloadRecorder {
    stop: Arc<AtomicBool>,
    /// (when, from, bytes received) for each connection that sent any.
    payloads: Arc<Mutex<Vec<(Instant, IpAddr, usize)>>>,
}

impl PayloadRecorder {
    fn start(listener: TcpListener) -> PayloadRecorder {
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let payloads = Arc::new(Mutex::new(Vec::new()));
        let (stop2, payloads2) = (stop.clone(), payloads.clone());
        std::thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, from)) => {
                        let payloads = payloads2.clone();
                        std::thread::spawn(move || {
                            let arrived = Instant::now();
                            stream.set_nonblocking(false).unwrap();
                            stream
                                .set_read_timeout(Some(Duration::from_millis(500)))
                                .unwrap();
                            let mut total = 0;
                            let mut buf = [0u8; 16384];
                            // Until the Agent resets the connection (or goes quiet).
                            while let Ok(n @ 1..) = stream.read(&mut buf) {
                                total += n;
                            }
                            if total > 0 {
                                payloads.lock().unwrap().push((arrived, from.ip(), total));
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1))
                    }
                    Err(e) => panic!("accept: {e}"),
                }
            }
        });
        PayloadRecorder { stop, payloads }
    }

    /// (seconds since the first, bytes) of each payload received from `ip`.
    fn from(&self, ip: Ipv4Addr) -> Vec<(f64, usize)> {
        let ip = IpAddr::V4(ip);
        let payloads = self.payloads.lock().unwrap();
        let from_ip = payloads.iter().filter(|(_, from, _)| *from == ip);
        let Some(&(first, _, _)) = from_ip.clone().next() else {
            return Vec::new();
        };
        from_ip
            .map(|&(at, _, bytes)| ((at - first).as_secs_f64(), bytes))
            .collect()
    }
}

impl Drop for PayloadRecorder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[test]
fn payload_pings_never_exceed_the_payload_cap_and_go_far_less_often_than_the_rate_cap() {
    let lab = Lab::new(4).unwrap();
    let (greedy, small, none, listener_node) = (lab.node(0), lab.node(1), lab.node(2), lab.node(3));
    let recorder = PayloadRecorder::start(listener_node.tcp_listener(PORT).unwrap());
    let to_lhr = || vec![peer("lhr", listener_node.addr())];
    let with_payload = |max_payload_bytes| Limits {
        max_payload_bytes: Some(max_payload_bytes),
        ..Limits::default()
    };
    // Asks for 10 Pings/s per Pair and 9000 B payloads.
    let greedy_agent = Agent::start(greedy).unwrap();
    greedy_agent
        .apply_config(&config(
            "ams",
            to_lhr(),
            Limits {
                ping_interval_ms: Some(100),
                max_payload_bytes: Some(9000),
                ..Limits::default()
            },
        ))
        .unwrap();
    let small_agent = Agent::start(small).unwrap();
    small_agent
        .apply_config(&config("fra", to_lhr(), with_payload(600)))
        .unwrap();
    let none_agent = Agent::start(none).unwrap();
    none_agent
        .apply_config(&config("waw", to_lhr(), with_payload(0)))
        .unwrap();

    std::thread::sleep(Duration::from_secs(25));

    // Greedy: clamped to a Ping per second, so a Payload Ping every 10 s
    // (at 1400 B, within the 1500 B cap): 3 in 25 s, at 0, 10 and 20 s.
    // Unclamped: one per second.
    let greedy_payloads = recorder.from(greedy.addr());
    assert_eq!(greedy_payloads.len(), 3, "{greedy_payloads:?}");
    for (i, &(at, bytes)) in greedy_payloads.iter().enumerate() {
        assert_eq!(bytes, 1400, "{greedy_payloads:?}");
        let due = 10.0 * i as f64;
        assert!((at - due).abs() < 1.0, "{greedy_payloads:?}");
    }
    // Config can lower the payload...
    let small_payloads = recorder.from(small.addr());
    assert_eq!(
        small_payloads.iter().map(|&(_, b)| b).collect::<Vec<_>>(),
        [600, 600, 600],
        "{small_payloads:?}"
    );
    // ...down to no Payload Pings at all.
    assert_eq!(recorder.from(none.addr()), [], "no payload allowed");
}

#[test]
fn total_pings_never_exceed_1000_per_second_even_when_config_asks_for_more() {
    let lab = Lab::new(2).unwrap();
    let (probe, far) = (lab.node(0), lab.node(1));
    // 1500 peers at 1 Ping/s each over TCP, ICMP and STAMP, plus a Payload
    // Ping every 10 s, would be 4650 Pings/s. Nothing listens at the far
    // node, so every TCP, Payload and STAMP Ping is refused at once and
    // costs little; its kernel answers the ICMP Pings.
    let peers = (0..1500)
        .map(|i| peer(&format!("m{i:04}"), far.addr()))
        .collect();
    let agent = Agent::start(probe).unwrap();
    agent
        .apply_config(&config(
            "ams",
            peers,
            Limits {
                max_pings_per_sec: Some(5000),
                ..Limits::default()
            },
        ))
        .unwrap();
    let full = first_full_window_start();

    let windows = wait_for_window(&agent, full);

    let window = windows.iter().find(|w| w.start == full).unwrap();
    let sent_over = |protocol: Protocol| -> u64 {
        window
            .pairs
            .iter()
            .filter(|p| p.protocol == protocol)
            .map(|p| u64::from(p.sent))
            .sum()
    };
    let (tcp, icmp, payload, stamp) = (
        sent_over(Protocol::Tcp),
        sent_over(Protocol::Icmp),
        sent_over(Protocol::Payload),
        sent_over(Protocol::Stamp),
    );
    // Every protocol shares the one cap: 1000 Pings/s for 60 s, plus at
    // most a burst of one second's worth and one, is 61,001. Without the
    // cap: 90,000 TCP, 90,000 ICMP, 90,000 STAMP and 9,000 Payload Pings.
    assert!(
        (50_000..=61_001).contains(&(tcp + icmp + payload + stamp)),
        "{tcp} TCP + {icmp} ICMP + {payload} Payload + {stamp} STAMP Pings sent in one Window"
    );
    assert!(
        tcp >= 3_000 && icmp >= 3_000 && payload >= 300 && stamp >= 3_000,
        "every protocol gets Pings: {tcp} TCP, {icmp} ICMP, {payload} Payload, {stamp} STAMP"
    );
    let log = agent.log();
    assert!(
        log.lines()
            .any(|l| l.contains("max_pings_per_sec") && l.contains("refused")),
        "Pings refused for the rate cap are not logged:\n{log}"
    );
}

#[test]
fn without_an_export_the_agent_stops_pinging_but_still_answers_and_the_next_export_resumes_it() {
    let lab = Lab::new(3).unwrap();
    let (probe, listener_node, other) = (lab.node(0), lab.node(1), lab.node(2));
    let recorder = Recorder::start(listener_node.tcp_listener(PORT).unwrap());
    let icmp = listener_node.count_icmp_echo_requests_from(probe).unwrap();
    // Nothing reflects STAMP here, so its Pings are counted as they arrive.
    let stamp = listener_node
        .count_udp_to_port_from(probe, UDP_PORT)
        .unwrap();
    let started = Instant::now();
    // A test build may shorten the 24 h timeout.
    let agent = Agent::start_with(
        probe,
        RunOptions {
            fail_closed_after: Some(Duration::from_secs(6)),
            ..Default::default()
        },
    )
    .unwrap();
    agent
        .apply_config(&config(
            "ams",
            vec![peer("lhr", listener_node.addr())],
            Limits::default(),
        ))
        .unwrap();
    assert!(
        recorder.wait_for(probe.addr(), 1, Duration::from_secs(3)),
        "no Pings before the timeout"
    );

    // 6 s after start, plus time for a Ping in flight to land.
    std::thread::sleep(
        (started + Duration::from_secs(8)).saturating_duration_since(Instant::now()),
    );
    let pinged_before_timeout = recorder.count_from(probe.addr());
    let icmp_before_timeout = icmp.get().unwrap();
    let stamp_before_timeout = stamp.get().unwrap();
    std::thread::sleep(Duration::from_secs(3));
    let pinged_after_timeout = recorder.count_from(probe.addr());
    let icmp_after_timeout = icmp.get().unwrap();
    let stamp_after_timeout = stamp.get().unwrap();
    let answered = other.tcp_connect(
        SocketAddr::from((probe.addr(), PORT)),
        Duration::from_secs(2),
    );
    agent.export(CURSOR_START).unwrap();
    let resumed = recorder.wait_for(
        probe.addr(),
        pinged_after_timeout + 2,
        Duration::from_secs(4),
    );
    let icmp_resumed = icmp.get().unwrap() - icmp_after_timeout;
    let stamp_resumed = stamp.get().unwrap() - stamp_after_timeout;

    assert!(
        (3..=8).contains(&pinged_before_timeout),
        "about 6 s of TCP Pings before failing closed: {pinged_before_timeout}"
    );
    assert!(
        (3..=8).contains(&icmp_before_timeout),
        "about 6 s of ICMP Pings before failing closed: {icmp_before_timeout}"
    );
    assert!(
        (3..=8).contains(&stamp_before_timeout),
        "about 6 s of STAMP Pings before failing closed: {stamp_before_timeout}"
    );
    assert_eq!(
        pinged_after_timeout, pinged_before_timeout,
        "still sending TCP Pings after the timeout"
    );
    assert_eq!(
        icmp_after_timeout, icmp_before_timeout,
        "still sending ICMP Pings after the timeout"
    );
    assert_eq!(
        stamp_after_timeout, stamp_before_timeout,
        "still sending STAMP Pings after the timeout"
    );
    assert!(
        icmp_resumed >= 1,
        "ICMP Pings did not resume after an export"
    );
    assert!(
        stamp_resumed >= 1,
        "STAMP Pings did not resume after an export"
    );
    assert!(
        answered.is_ok(),
        "a peer's Ping is not answered after failing closed: {answered:?}"
    );
    assert!(resumed, "pinging did not resume after an export");
}

#[test]
fn a_full_buffer_drops_its_oldest_windows_and_stays_within_its_cap() {
    let lab = Lab::new(2).unwrap();
    let (probe, far) = (lab.node(0), lab.node(1));
    // Start early enough in a minute that the Agent's first Window holds
    // Pings at all, and so is exported: a Window with nothing in it is not.
    while unix_now() % 60 > 45 {
        std::thread::sleep(Duration::from_secs(1));
    }
    let agent = Agent::start(probe).unwrap();
    let peers = vec![peer("fra", far.addr())];
    agent
        .apply_config(&config("ams", peers.clone(), Limits::default()))
        .unwrap();

    // The cap has to be measured from a Window the Agent saw all of, so
    // measure the disk the buffer takes before and after one whole Window
    // and subtract. Sizing the cap from the Agent's *first* Window is what
    // this test used to do, and that Window is only however much of a
    // minute was left when the Agent started: a cap sized from a quarter of
    // a Window leaves no room for a whole one, the Agent rightly drops a
    // Window that cannot fit at all ("its 15167 B alone exceed the 9339 B
    // buffer cap"), and the test waits out its timeout for a Window that
    // will never be exported. Parallelism only made it likelier, by
    // delaying the Agent's start within the minute.
    let partial = (unix_now() / 60) * 60;
    wait_for_window(&agent, partial);
    let through_partial = agent.buffer_disk_use().unwrap();
    assert!(through_partial > 0, "the first Window takes no disk");
    let full = partial + 60;
    wait_for_window(&agent, full);
    let one_window = agent.buffer_disk_use().unwrap() - through_partial;
    assert!(one_window > 0, "a full Window takes no disk");

    // Room for one Window of this size, not two.
    let cap = one_window * 3 / 2;
    agent
        .apply_config(&config(
            "ams",
            peers,
            Limits {
                max_buffer_bytes: Some(cap),
                ..Limits::default()
            },
        ))
        .unwrap();
    let windows = wait_for_window(&agent, full + 60);

    let starts: Vec<i64> = windows.iter().map(|w| w.start).collect();
    assert_eq!(
        starts,
        vec![full + 60],
        "the oldest Window is dropped first"
    );
    let disk_use = agent.buffer_disk_use().unwrap();
    assert!(
        disk_use <= cap,
        "the buffer takes {disk_use} B, over its {cap} B cap"
    );
}

/// The value of `key` in the `[Service]` section of a systemd unit.
fn service_setting<'a>(unit: &'a str, key: &str) -> Option<&'a str> {
    let mut in_service = false;
    for line in unit.lines().map(str::trim) {
        if line.starts_with('[') {
            in_service = line == "[Service]";
        } else if in_service
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == key
        {
            return Some(v.trim());
        }
    }
    None
}

#[test]
fn the_shipped_systemd_unit_caps_the_agents_cpu_and_memory() {
    let out = std::process::Command::new(pingmesh_binary())
        .args(["agent", "systemd-unit"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let unit = String::from_utf8(out.stdout).unwrap();

    let cpu = service_setting(&unit, "CPUQuota").expect("no CPUQuota");
    let percent: u32 = cpu
        .strip_suffix('%')
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("CPUQuota={cpu} is not a percentage"));
    assert!(
        (1..100).contains(&percent),
        "CPUQuota={cpu}: the Agent must not get even one whole CPU"
    );
    let memory = service_setting(&unit, "MemoryMax").expect("no MemoryMax");
    assert!(
        memory.ends_with('M')
            && memory[..memory.len() - 1]
                .parse::<u32>()
                .is_ok_and(|m| m > 0 && m <= 1024),
        "MemoryMax={memory}: expected a few hundred MiB at most"
    );
    let exec = service_setting(&unit, "ExecStart").expect("no ExecStart");
    assert!(exec.contains(" agent run --state-dir "), "ExecStart={exec}");

    // systemd itself accepts every setting (it only warns about bad ones).
    if std::process::Command::new("systemd-analyze")
        .arg("--version")
        .output()
        .is_ok()
    {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pingmesh-agent.service");
        let program = exec.split_whitespace().next().unwrap();
        let runnable = unit.replace(program, pingmesh_binary().to_str().unwrap());
        std::fs::write(&path, runnable).unwrap();
        let verify = std::process::Command::new("systemd-analyze")
            .arg("verify")
            .arg(&path)
            .output()
            .unwrap();
        let complaints: Vec<String> = String::from_utf8_lossy(&verify.stderr)
            .lines()
            .filter(|l| l.contains("pingmesh-agent.service"))
            .map(String::from)
            .collect();
        assert!(
            verify.status.success() && complaints.is_empty(),
            "systemd-analyze verify: {complaints:#?}"
        );
    }
}
