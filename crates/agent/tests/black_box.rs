//! Seam 1: the Agent as a black box. Real `pingmesh` binaries run in Linux
//! network namespaces and are driven only through `apply-config`, `export`
//! and the network.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pingmesh_export::{
    AgentConfig, FORMAT_VERSION, Family, LostPing, PairWindow, Peer, Protocol, Window,
    bucket_upper_us, check_sparse,
};
use pingmesh_testkit::agent::{Agent, CURSOR_START, RunOptions};
use pingmesh_testkit::{Impairment, Lab, ipv6_available};

const PORT: u16 = 7070;
const UDP_PORT: u16 = 7071;

fn peer(metro: &str, ipv4: Ipv4Addr) -> Peer {
    Peer {
        metro: metro.into(),
        ipv4: Some(ipv4),
        ipv6: None,
    }
}

/// A peer in both Meshes.
fn dual_stack_peer(metro: &str, ipv4: Ipv4Addr, ipv6: Option<Ipv6Addr>) -> Peer {
    Peer {
        metro: metro.into(),
        ipv4: Some(ipv4),
        ipv6: Some(ipv6.expect("the node has an IPv6 address")),
    }
}

fn config(metro: &str, peers: Vec<Peer>) -> AgentConfig {
    AgentConfig {
        metro: metro.into(),
        tcp_port: PORT,
        udp_port: UDP_PORT,
        peers,
        limits: Default::default(),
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
            "no Window starting at {start} by {give_up}; got {export:?}"
        );
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// A TCP listener standing in for a peer: records when, and from where,
/// each handshake arrived.
struct Recorder {
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<(i64, SocketAddr)>>>,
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
                    Ok((_, from)) => seen2.lock().unwrap().push((unix_now(), from)),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1))
                    }
                    Err(e) => panic!("accept: {e}"),
                }
            }
        });
        Recorder { stop, seen }
    }

    fn sources(&self) -> Vec<SocketAddr> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, from)| *from)
            .collect()
    }

    fn total(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    /// Waits until at least `n` handshakes have arrived in all; false on timeout.
    fn wait_for_pings(&self, n: usize, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while self.total() < n {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    /// Handshakes that arrived in the Window starting at `start`.
    fn count_in_window(&self, start: i64) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, _)| *t >= start && *t < start + 60)
            .count()
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The one entry for the Pair to `dst` over `protocol` (IPv4) in `window`.
fn pair<'a>(window: &'a Window, dst: &str, protocol: Protocol) -> &'a PairWindow {
    pair_in(window, Family::Ipv4, dst, protocol)
}

/// The one entry for the Pair to `dst` in the `family` Mesh over `protocol`.
fn pair_in<'a>(
    window: &'a Window,
    family: Family,
    dst: &str,
    protocol: Protocol,
) -> &'a PairWindow {
    let mut matching = window
        .pairs
        .iter()
        .filter(|p| p.dst == dst && p.protocol == protocol && p.family == family);
    let pair = matching
        .next()
        .unwrap_or_else(|| panic!("no {family:?} {protocol:?} Pair to {dst} in {window:?}"));
    assert!(
        matching.next().is_none(),
        "two {family:?} {protocol:?} Pairs to {dst} in {window:?}"
    );
    pair
}

/// The median of a round trip that crossed nothing but a veth pair must be
/// at veth scale: the original 10 ms bound, now applied to the median (the
/// middle of about 60 readings) rather than the slowest single reading.
/// A quiet four-core box running the Agent suites in parallel produced one
/// reading of 11.6 ms in sixty while the median stayed well under 1 ms;
/// judging veth scale by the median keeps the assertion as strong against
/// any real slowdown (a hold or a wrong RTT moves the median) without
/// depending on a scheduler outlier.
const VETH_RTT_MEDIAN_US: f64 = 10_000.0;
/// Up to 5% of readings (at least one) may sit above the median bound: a
/// Ping that waited behind another test's process is not a path delay. No
/// reading may sit past this hard outlier ceiling.
const VETH_RTT_OUTLIER_CEILING_US: f64 = 25_000.0;

/// The bucket holding the lower median of a sparse histogram.
fn median_bucket_sparse(histogram: &[(u32, u32)]) -> usize {
    let total: u64 = histogram.iter().map(|&(_, c)| u64::from(c)).sum();
    assert!(total > 0, "no readings to take a median of");
    let rank = total.div_ceil(2);
    let mut seen = 0u64;
    for &(bucket, count) in histogram {
        seen += u64::from(count);
        if seen >= rank {
            return bucket as usize;
        }
    }
    unreachable!("the ranks add up to the total")
}

/// A Pair's round trips over a clean veth link are at veth scale: median
/// within 10 ms, at most 5% (at least one) above 10 ms, and no reading
/// past the 25 ms outlier ceiling.
fn assert_veth_scale(pair: &PairWindow) {
    let median = bucket_upper_us(median_bucket_sparse(&pair.histogram));
    assert!(
        median <= VETH_RTT_MEDIAN_US,
        "the median RTT over a veth link is not at veth scale (median bucket upper {median} µs): {pair:?}"
    );
    let slow: u64 = pair
        .histogram
        .iter()
        .filter(|&&(i, _)| bucket_upper_us(i as usize) > VETH_RTT_MEDIAN_US)
        .map(|&(_, c)| u64::from(c))
        .sum();
    let allowed = u64::from(pair.answered / 20).max(1);
    assert!(
        slow <= allowed,
        "{slow} of {} RTTs over a veth link are above {VETH_RTT_MEDIAN_US} µs (at most {allowed} outlier allowed): {pair:?}",
        pair.answered
    );
    let beyond: u64 = pair
        .histogram
        .iter()
        .filter(|&&(i, _)| bucket_upper_us(i as usize) > VETH_RTT_OUTLIER_CEILING_US)
        .map(|&(_, c)| u64::from(c))
        .sum();
    assert_eq!(
        beyond, 0,
        "RTTs over a veth link stayed below the {VETH_RTT_OUTLIER_CEILING_US} µs outlier ceiling: {pair:?}"
    );
}

/// Checks a Pair over a clean veth link in a full Window: about 60 Pings
/// (one per second), all answered, every RTT at the veth scale.
fn assert_fully_answered(pair: &PairWindow) {
    assert!(
        (59..=61).contains(&pair.sent),
        "a Ping per second gives about 60 per Window: {pair:?}"
    );
    assert_eq!(pair.answered, pair.sent, "{pair:?}");
    assert_eq!(
        check_sparse(&pair.histogram, pair.answered),
        Ok(()),
        "sparse histogram must hold every answered Ping: {pair:?}"
    );
    assert_veth_scale(pair);
}

/// Checks a Pair whose Pings were all dropped in a full Window: still about
/// 60 sent, none answered, an empty histogram.
fn assert_unanswered(pair: &PairWindow) {
    assert!(
        (59..=61).contains(&pair.sent),
        "Pings are still sent: {pair:?}"
    );
    assert_eq!(pair.answered, 0, "{pair:?}");
    assert!(pair.histogram.is_empty(), "{pair:?}");
}

/// Checks the Payload Pings of a Pair over a clean veth link in a full
/// Window: one every 10 s, so about 6, all answered at the veth scale.
fn assert_payload_answered(pair: &PairWindow) {
    assert_eq!(pair.protocol, Protocol::Payload);
    assert!(
        (5..=7).contains(&pair.sent),
        "a Payload Ping every 10 s: {pair:?}"
    );
    assert_eq!(pair.answered, pair.sent, "{pair:?}");
    assert_eq!(
        check_sparse(&pair.histogram, pair.answered),
        Ok(()),
        "{pair:?}"
    );
    assert_veth_scale(pair);
}

/// Checks the Payload Pings of a Pair whose Payload Pings were all lost in a
/// full Window: still about 6 sent, none answered.
fn assert_payload_unanswered(pair: &PairWindow) {
    assert_eq!(pair.protocol, Protocol::Payload);
    assert!(
        (5..=7).contains(&pair.sent),
        "a Payload Ping every 10 s: {pair:?}"
    );
    assert_eq!((pair.answered, pair.histogram.len()), (0, 0), "{pair:?}");
}

/// The kernel's 1-minute load average, read now.
fn kernel_load1() -> f64 {
    std::fs::read_to_string("/proc/loadavg")
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

/// A log of the kernel's load average, sampled while a test runs, so that
/// a Window's recorded load can be compared with what the kernel was
/// saying *at the moment the Window recorded it* rather than with whatever
/// it says once the test is over.
///
/// The Agent reads `/proc/loadavg` when it closes a Window, so a Window
/// starting at `start` takes its reading just after `start + 60`. Comparing
/// that with a reading taken minutes later only works while the machine's
/// load is flat, which it is not when other tests are running: that is the
/// whole reason this suite used to need `--test-threads=1`.
struct LoadLog {
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<(i64, f64)>>>,
}

/// How close to the Window's own instant a reading has to be taken to
/// count as "at the same moment": the Agent ticks every 500 ms and the
/// kernel recomputes the load every 5 s, so this spans at least one whole
/// recomputation each side of the boundary.
const LOAD_BRACKET: (i64, i64) = (-3, 5);

impl LoadLog {
    /// Starts sampling, four times a second, until dropped.
    fn start() -> LoadLog {
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (stop2, seen2) = (stop.clone(), seen.clone());
        std::thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                seen2.lock().unwrap().push((unix_now(), kernel_load1()));
                std::thread::sleep(Duration::from_millis(250));
            }
        });
        LoadLog { stop, seen }
    }

    /// The lowest and highest load the kernel reported around `at` (Unix
    /// seconds); None if this log has no reading from then.
    fn around(&self, at: i64) -> Option<(f64, f64)> {
        let (before, after) = LOAD_BRACKET;
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, _)| (at + before..=at + after).contains(t))
            .fold(None, |range, &(_, load)| match range {
                None => Some((load, load)),
                Some((lo, hi)) => Some((lo.min(load), hi.max(load))),
            })
    }
}

impl Drop for LoadLog {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Whether `load` is one the kernel really reported in the observed
/// range `lo..=hi`, allowing only the two-decimal print rounding.
fn load_is_plausible(load: f64, lo: f64, hi: f64) -> bool {
    (lo - 0.01..=hi + 0.01).contains(&load)
}

#[test]
fn a_fabricated_load_fails_the_observed_kernel_range() {
    assert!(load_is_plausible(0.2, 0.2, 0.25));
    assert!(load_is_plausible(0.25, 0.2, 0.25));
    assert!(
        !load_is_plausible(0.0, 0.2, 0.25),
        "a hard-coded 0.0 must not pass against a busy kernel"
    );
    assert!(!load_is_plausible(7.0, 0.2, 0.25));
}

/// The Window's Probe health is there and could be true: steal is a
/// percentage, the clock offset (when the clock is synchronised) is a
/// finite number, and the load is one the kernel really was reporting when
/// this Window closed, as `loads` recorded at the time.
fn assert_plausible_health(w: &Window, loads: &LoadLog) {
    let h = w
        .health
        .as_ref()
        .unwrap_or_else(|| panic!("Window {} of {} has no health", w.start, w.metro));
    let steal = h.steal_pct.expect("the kernel reports steal in /proc/stat");
    assert!((0.0..=100.0).contains(&steal), "steal {steal}% in {w:?}");
    let load = h.load1.expect("the kernel reports load in /proc/loadavg");
    assert!(load >= 0.0, "load {load} in {w:?}");
    // The Window's reading is taken on the Agent's first tick after the
    // Window ends, so it must be one of the values the kernel held then.
    // The kernel prints load to two decimals; a 0.01 margin covers only
    // float parse rounding, not a fabricated constant (the ±0.25 margin
    // this used to have accepted a hard-coded 0.0 on a quiet box).
    let (lo, hi) = loads
        .around(w.start + 60)
        .unwrap_or_else(|| panic!("no load reading taken as Window {} closed", w.start));
    assert!(
        load_is_plausible(load, lo, hi),
        "load {load} in {w:?}, but as it closed the kernel said {lo}..={hi}"
    );
    if let Some(offset) = h.clock_offset_ms {
        assert!(offset.is_finite(), "clock offset {offset} in {w:?}");
    }
}

#[test]
fn windows_are_minute_aligned_and_count_the_pings_sent_and_answered() {
    // Started before the Agents, so every Window this test waits for has a
    // reading of the kernel's load taken as it closed.
    let loads = LoadLog::start();
    let lab = Lab::new(3).unwrap();
    let (ams, fra, listener_node) = (lab.node(0), lab.node(1), lab.node(2));
    let recorder = Recorder::start(listener_node.tcp_listener(PORT).unwrap());
    let ams_agent = Agent::start(ams).unwrap();
    let fra_agent = Agent::start(fra).unwrap();
    ams_agent
        .apply_config(&config(
            "ams",
            vec![peer("fra", fra.addr()), peer("lhr", listener_node.addr())],
        ))
        .unwrap();
    fra_agent
        .apply_config(&config("fra", vec![peer("ams", ams.addr())]))
        .unwrap();
    let full = first_full_window_start();

    let ams_windows = wait_for_window(&ams_agent, full);
    let fra_windows = wait_for_window(&fra_agent, full);

    for (metro, windows) in [("ams", &ams_windows), ("fra", &fra_windows)] {
        for w in windows {
            assert_eq!(w.start % 60, 0, "Window not minute-aligned: {w:?}");
            assert_eq!(
                (w.metro.as_str(), w.version),
                (metro, FORMAT_VERSION),
                "{w:?}"
            );
        }
    }
    let ams_full = ams_windows.iter().find(|w| w.start == full).unwrap();
    let fra_full = fra_windows.iter().find(|w| w.start == full).unwrap();
    // Every Window carries the Probe's health: readings that can be true.
    // (Steal cannot be forced here; the Controller's seam scripts it. Load
    // is checked against what the kernel reported as that Window closed.)
    for w in ams_windows.iter().chain(&fra_windows) {
        assert_plausible_health(w, &loads);
    }
    assert_fully_answered(pair(ams_full, "fra", Protocol::Tcp));
    assert_fully_answered(pair(fra_full, "ams", Protocol::Tcp));
    assert_fully_answered(pair(ams_full, "lhr", Protocol::Tcp));
    assert_payload_answered(pair(ams_full, "fra", Protocol::Payload));
    // The stand-in peer completes Payload Pings' handshakes but echoes nothing.
    let to_lhr = pair(ams_full, "lhr", Protocol::Payload);
    assert_payload_unanswered(to_lhr);
    // The stand-in peer saw the same handshakes, TCP and Payload Pings' (±1
    // for a Ping right on the minute boundary, whose SYN-ACK lands in the
    // next Window).
    let seen = recorder.count_in_window(full) as i64;
    let handshakes = pair(ams_full, "lhr", Protocol::Tcp).answered + to_lhr.sent;
    assert!(
        (seen - handshakes as i64).abs() <= 1,
        "listener saw {seen}: {ams_full:?}"
    );
}

#[test]
fn export_with_the_same_cursor_returns_the_same_windows_and_never_repeats_them() {
    let lab = Lab::new(2).unwrap();
    let agent = Agent::start(lab.node(0)).unwrap();
    // Nothing listens at the peer: Windows still fill up (with refused Pings).
    agent
        .apply_config(&config("ams", vec![peer("fra", lab.node(1).addr())]))
        .unwrap();
    let full = first_full_window_start();

    wait_for_window(&agent, full - 60);
    let first = agent.export(CURSOR_START).unwrap();
    assert_eq!(
        first.windows.last().map(|w| w.start),
        Some(full - 60),
        "{first:?}"
    );
    wait_for_window(&agent, full);
    let next = agent.export(&first.cursor).unwrap();
    let next_again = agent.export(&first.cursor).unwrap();
    let after_next = agent.export(&next.cursor).unwrap();

    let starts: Vec<i64> = next.windows.iter().map(|w| w.start).collect();
    assert_eq!(
        starts,
        vec![full],
        "only the Window completed since the first export: {next:?}"
    );
    assert_eq!(next_again.raw, next.raw, "same cursor, same output");
    assert_eq!(
        after_next.windows,
        vec![],
        "nothing new after the latest cursor: {after_next:?}"
    );
}

/// A Window buffered by the previous Agent version is exported in that
/// version, and a buffered Window from a version this Agent cannot read is
/// refused instead of passed through (ADR-0005).
#[test]
fn a_window_buffered_by_an_older_agent_is_exported_in_its_own_version_and_a_future_one_is_refused()
{
    let lab = Lab::new(1).unwrap();
    let agent = Agent::start(lab.node(0)).unwrap();
    let start = unix_now() / 60 * 60 - 3600;
    let v1 = format!(
        r#"{{"version":1,"metro":"ams","start":{start},"pairs":[{{"dst":"fra","family":"ipv4","protocol":"tcp","sent":2,"answered":1,"histogram":[[270,1]]}}],"health":{{"steal_pct":1.5}}}}"#
    );
    let windows = agent.state_dir().join("windows");
    std::fs::create_dir_all(&windows).unwrap();
    std::fs::write(windows.join(format!("{start}.json")), v1.as_bytes()).unwrap();

    let export = agent.export(CURSOR_START).unwrap();
    assert_eq!(export.windows.len(), 1, "{export:?}");
    let w = &export.windows[0];
    assert_eq!((w.version, w.start, w.metro.as_str()), (1, start, "ams"));
    assert_eq!(w.pairs.len(), 1);
    assert_eq!(w.pairs[0].protocol, Protocol::Tcp);
    assert_eq!((w.pairs[0].sent, w.pairs[0].answered), (2, 1));
    assert_eq!(w.pairs[0].reflected, None);
    assert!(w.pairs[0].forward_histogram.is_empty());
    assert_eq!(w.health.as_ref().and_then(|h| h.steal_pct), Some(1.5));
    assert_eq!(export.cursor, start.to_string());
    assert!(export.raw.contains(r#""version":1"#), "{}", export.raw);

    let future = v1.replace(r#""version":1"#, r#""version":3"#);
    std::fs::write(
        windows.join(format!("{}.json", start + 60)),
        future.as_bytes(),
    )
    .unwrap();
    let err = agent.export(CURSOR_START).unwrap_err();
    assert!(
        err.to_string()
            .contains("unsupported export format version 3"),
        "{err}"
    );
}

#[test]
fn a_blocked_pair_shows_pings_sent_and_none_answered_while_its_reverse_is_unaffected() {
    let lab = Lab::new(2).unwrap();
    let (ams, fra) = (lab.node(0), lab.node(1));
    lab.impair(ams, fra, Impairment::Block).unwrap();
    let ams_agent = Agent::start(ams).unwrap();
    let fra_agent = Agent::start(fra).unwrap();
    ams_agent
        .apply_config(&config("ams", vec![peer("fra", fra.addr())]))
        .unwrap();
    fra_agent
        .apply_config(&config("fra", vec![peer("ams", ams.addr())]))
        .unwrap();
    let full = first_full_window_start();

    let ams_windows = wait_for_window(&ams_agent, full);
    let fra_windows = wait_for_window(&fra_agent, full);

    let ams_full = ams_windows.iter().find(|w| w.start == full).unwrap();
    let fra_full = fra_windows.iter().find(|w| w.start == full).unwrap();
    for protocol in [Protocol::Tcp, Protocol::Icmp] {
        assert_unanswered(pair(ams_full, "fra", protocol));
        assert_fully_answered(pair(fra_full, "ams", protocol));
    }
    assert_payload_unanswered(pair(ams_full, "fra", Protocol::Payload));
    assert_payload_answered(pair(fra_full, "ams", Protocol::Payload));
}

#[test]
fn tcp_and_icmp_pings_get_separate_windows_and_each_can_fail_alone() {
    let lab = Lab::new(3).unwrap();
    let (ams, fra, lhr) = (lab.node(0), lab.node(1), lab.node(2));
    lab.impair(ams, fra, Impairment::BlockIcmp).unwrap();
    lab.impair(ams, lhr, Impairment::BlockTcp).unwrap();
    let ams_agent = Agent::start(ams).unwrap();
    let fra_agent = Agent::start(fra).unwrap();
    let lhr_agent = Agent::start(lhr).unwrap();
    ams_agent
        .apply_config(&config(
            "ams",
            vec![peer("fra", fra.addr()), peer("lhr", lhr.addr())],
        ))
        .unwrap();
    fra_agent
        .apply_config(&config("fra", vec![peer("ams", ams.addr())]))
        .unwrap();
    lhr_agent
        .apply_config(&config("lhr", vec![peer("ams", ams.addr())]))
        .unwrap();
    let full = first_full_window_start();

    let ams_windows = wait_for_window(&ams_agent, full);
    let fra_windows = wait_for_window(&fra_agent, full);
    let lhr_windows = wait_for_window(&lhr_agent, full);

    let ams_full = ams_windows.iter().find(|w| w.start == full).unwrap();
    assert_eq!(
        ams_full.pairs.len(),
        8,
        "one TCP, one ICMP, one Payload and one STAMP entry per peer: {ams_full:?}"
    );
    // ICMP alone is dropped towards fra; TCP alone towards lhr, and Payload
    // Pings start with a TCP handshake.
    assert_unanswered(pair(ams_full, "fra", Protocol::Icmp));
    assert_fully_answered(pair(ams_full, "fra", Protocol::Tcp));
    assert_payload_answered(pair(ams_full, "fra", Protocol::Payload));
    assert_unanswered(pair(ams_full, "lhr", Protocol::Tcp));
    assert_payload_unanswered(pair(ams_full, "lhr", Protocol::Payload));
    assert_fully_answered(pair(ams_full, "lhr", Protocol::Icmp));
    // Neither impairment touches UDP, so both peers reflect STAMP.
    assert_fully_answered(pair(ams_full, "fra", Protocol::Stamp));
    assert_fully_answered(pair(ams_full, "lhr", Protocol::Stamp));
    // The reverse Pairs are untouched, over both protocols.
    for (windows, metro) in [(&fra_windows, "fra"), (&lhr_windows, "lhr")] {
        let w = windows.iter().find(|w| w.start == full).unwrap();
        assert_eq!(w.pairs.len(), 4, "{metro}: {w:?}");
        assert_fully_answered(pair(w, "ams", Protocol::Tcp));
        assert_fully_answered(pair(w, "ams", Protocol::Icmp));
        assert_fully_answered(pair(w, "ams", Protocol::Stamp));
        assert_payload_answered(pair(w, "ams", Protocol::Payload));
    }
}

#[test]
fn payload_pings_catch_a_large_packet_drop_that_tcp_and_icmp_pings_miss() {
    let lab = Lab::new(2).unwrap();
    let (ams, fra) = (lab.node(0), lab.node(1));
    // A path-MTU black-hole from ams to fra: packets over 1000 B are lost.
    lab.impair(ams, fra, Impairment::DropLargerThan(1000))
        .unwrap();
    let ams_agent = Agent::start(ams).unwrap();
    let fra_agent = Agent::start(fra).unwrap();
    ams_agent
        .apply_config(&config("ams", vec![peer("fra", fra.addr())]))
        .unwrap();
    fra_agent
        .apply_config(&config("fra", vec![peer("ams", ams.addr())]))
        .unwrap();
    let full = first_full_window_start();

    let ams_windows = wait_for_window(&ams_agent, full);
    let fra_windows = wait_for_window(&fra_agent, full);

    let ams_full = ams_windows.iter().find(|w| w.start == full).unwrap();
    let fra_full = fra_windows.iter().find(|w| w.start == full).unwrap();
    for w in [ams_full, fra_full] {
        assert_eq!(w.pairs.len(), 4, "TCP, ICMP, Payload and STAMP: {w:?}");
    }
    // Small Pings get through the black-hole.
    assert_fully_answered(pair(ams_full, "fra", Protocol::Tcp));
    assert_fully_answered(pair(ams_full, "fra", Protocol::Icmp));
    // Payload Pings do not.
    assert_payload_unanswered(pair(ams_full, "fra", Protocol::Payload));
    // Each lost one is recorded with its time and its handshake's port.
    let lost = lost_pings(ams_full, "fra", Protocol::Payload);
    assert_eq!(
        lost.len() as u32,
        pair(ams_full, "fra", Protocol::Payload).sent,
        "{ams_full:?}"
    );
    assert!(
        lost.iter()
            .all(|l| l.src_port.is_some() && (full * 1000..(full + 60) * 1000).contains(&l.at_ms)),
        "{lost:?}"
    );
    // A STAMP Ping is 44 B, so it goes through the black-hole and the far
    // Agent's Session-Reflector answers it; fra loses nothing at all.
    assert_fully_answered(pair(ams_full, "fra", Protocol::Stamp));
    assert!(fra_full.lost_pings.is_empty(), "{fra_full:?}");
    // The reverse Pair is untouched, Payload Pings included.
    assert_fully_answered(pair(fra_full, "ams", Protocol::Tcp));
    assert_fully_answered(pair(fra_full, "ams", Protocol::Icmp));
    assert_payload_answered(pair(fra_full, "ams", Protocol::Payload));
}

/// Needs a kernel with IPv6. Skipped (with a note) where it is disabled, as
/// in a sandbox booted with `ipv6.disable=1`.
#[test]
fn ipv4_and_ipv6_pings_get_separate_windows_and_each_mesh_can_fail_alone() {
    if !ipv6_available() {
        eprintln!("SKIPPED: this kernel has no IPv6");
        return;
    }
    let lab = Lab::new(3).unwrap();
    let (ams, fra, lhr) = (lab.node(0), lab.node(1), lab.node(2));
    // ams → fra loses only IPv6; fra → ams loses only IPv4.
    lab.impair(ams, fra, Impairment::BlockIpv6).unwrap();
    lab.impair(fra, ams, Impairment::BlockIpv4).unwrap();
    let ams_agent = Agent::start(ams).unwrap();
    let fra_agent = Agent::start(fra).unwrap();
    let lhr_agent = Agent::start(lhr).unwrap();
    ams_agent
        .apply_config(&config(
            "ams",
            vec![
                dual_stack_peer("fra", fra.addr(), fra.addr6()),
                // lhr is given no IPv6 address: it is in the IPv4 Mesh only.
                peer("lhr", lhr.addr()),
            ],
        ))
        .unwrap();
    fra_agent
        .apply_config(&config(
            "fra",
            vec![dual_stack_peer("ams", ams.addr(), ams.addr6())],
        ))
        .unwrap();
    lhr_agent.apply_config(&config("lhr", vec![])).unwrap();
    let full = first_full_window_start();

    let ams_windows = wait_for_window(&ams_agent, full);
    let fra_windows = wait_for_window(&fra_agent, full);

    let ams_full = ams_windows.iter().find(|w| w.start == full).unwrap();
    assert_eq!(
        ams_full.pairs.len(),
        12,
        "all four protocols to fra in each Mesh, to lhr in IPv4 only: {ams_full:?}"
    );
    let fra_full = fra_windows.iter().find(|w| w.start == full).unwrap();
    assert_eq!(fra_full.pairs.len(), 8, "{fra_full:?}");
    for protocol in [Protocol::Tcp, Protocol::Icmp] {
        assert_fully_answered(pair_in(ams_full, Family::Ipv4, "fra", protocol));
        assert_unanswered(pair_in(ams_full, Family::Ipv6, "fra", protocol));
        assert_unanswered(pair_in(fra_full, Family::Ipv4, "ams", protocol));
        assert_fully_answered(pair_in(fra_full, Family::Ipv6, "ams", protocol));
        assert_fully_answered(pair_in(ams_full, Family::Ipv4, "lhr", protocol));
    }
    let payload = Protocol::Payload;
    assert_payload_answered(pair_in(ams_full, Family::Ipv4, "fra", payload));
    assert_payload_unanswered(pair_in(ams_full, Family::Ipv6, "fra", payload));
    assert_payload_unanswered(pair_in(fra_full, Family::Ipv4, "ams", payload));
    assert_payload_answered(pair_in(fra_full, Family::Ipv6, "ams", payload));
    assert_payload_answered(pair_in(ams_full, Family::Ipv4, "lhr", payload));
}

#[test]
fn a_new_config_replaces_the_peers_within_a_few_seconds() {
    let lab = Lab::new(3).unwrap();
    let (probe, old_peer, new_peer) = (lab.node(0), lab.node(1), lab.node(2));
    let old = Recorder::start(old_peer.tcp_listener(PORT).unwrap());
    let new = Recorder::start(new_peer.tcp_listener(PORT).unwrap());
    let agent = Agent::start(probe).unwrap();

    agent
        .apply_config(&config("ams", vec![peer("fra", old_peer.addr())]))
        .unwrap();
    assert!(
        old.wait_for_pings(1, Duration::from_secs(3)),
        "first config not picked up within 3 s"
    );
    agent
        .apply_config(&config("ams", vec![peer("lhr", new_peer.addr())]))
        .unwrap();
    assert!(
        new.wait_for_pings(1, Duration::from_secs(3)),
        "second config not picked up within 3 s"
    );
    std::thread::sleep(Duration::from_millis(1100)); // let a Ping already in flight land
    let old_total = old.total();
    std::thread::sleep(Duration::from_secs(3));

    assert_eq!(old.total(), old_total, "the replaced peer is still pinged");
    assert!(
        new.total() >= 3,
        "the new peer gets a Ping per second: {}",
        new.total()
    );
}

#[test]
fn every_tcp_ping_uses_a_new_source_port() {
    let lab = Lab::new(2).unwrap();
    let (probe, fake_peer) = (lab.node(0), lab.node(1));
    let recorder = Recorder::start(fake_peer.tcp_listener(PORT).unwrap());
    let agent = Agent::start(probe).unwrap();
    agent
        .apply_config(&config("ams", vec![peer("fra", fake_peer.addr())]))
        .unwrap();

    // One Ping per second: 10 Pings take about 10 s (plus config pickup).
    assert!(
        recorder.wait_for_pings(10, Duration::from_secs(15)),
        "expected 10 Pings within 15 s"
    );

    let sources = recorder.sources();
    assert!(
        sources.iter().all(|s| s.ip() == probe.addr()),
        "Pings came from elsewhere: {sources:?}"
    );
    let ports: HashSet<u16> = sources.iter().map(|s| s.port()).collect();
    assert_eq!(
        ports.len(),
        sources.len(),
        "source ports repeat: {sources:?}"
    );
}

/// The lost-Ping records for one Pair (IPv4) and protocol in `window`.
fn lost_pings<'a>(window: &'a Window, dst: &str, protocol: Protocol) -> Vec<&'a LostPing> {
    window
        .lost_pings
        .iter()
        .filter(|l| l.dst == dst && l.protocol == protocol && l.family == Family::Ipv4)
        .collect()
}

/// Source ports with this bit set are black-holed, which is about half of
/// them however the kernel is handing ephemeral ports out: see
/// [`Impairment::DropTcpSourcePortsMasked`] for why a half of the port
/// *range* would not be about half of the Pings.
const BLACK_HOLED_PORT_BIT: u16 = 8;

#[test]
fn lost_pings_are_exported_with_their_time_and_source_port() {
    let lab = Lab::new(3).unwrap();
    let (ams, fra, lhr) = (lab.node(0), lab.node(1), lab.node(2));
    // ams → fra loses 30% of its Pings at random, TCP and ICMP alike;
    // ams → lhr loses only the TCP Pings from some source ports.
    lab.impair(ams, fra, Impairment::LosePings(30)).unwrap();
    lab.impair(
        ams,
        lhr,
        Impairment::DropTcpSourcePortsMasked(BLACK_HOLED_PORT_BIT),
    )
    .unwrap();
    let ams_agent = Agent::start(ams).unwrap();
    let fra_agent = Agent::start(fra).unwrap();
    let lhr_agent = Agent::start(lhr).unwrap();
    ams_agent
        .apply_config(&config(
            "ams",
            vec![peer("fra", fra.addr()), peer("lhr", lhr.addr())],
        ))
        .unwrap();
    // fra and lhr only answer.
    fra_agent.apply_config(&config("fra", vec![])).unwrap();
    lhr_agent.apply_config(&config("lhr", vec![])).unwrap();
    let full = first_full_window_start();

    let windows = wait_for_window(&ams_agent, full);
    let w = windows.iter().find(|w| w.start == full).unwrap();
    let in_window = (full * 1000)..(full + 60) * 1000;

    // Random loss: one record per lost Ping, at the time it was sent.
    // STAMP requests are included as the spec's third sibling alongside
    // TCP and ICMP (spec, Testing Decisions: Seam 1).
    for protocol in [Protocol::Tcp, Protocol::Icmp, Protocol::Stamp] {
        let p = pair(w, "fra", protocol);
        let lost = lost_pings(w, "fra", protocol);
        assert!(
            (5..=40).contains(&(p.sent - p.answered)),
            "30% of about 60 Pings lost: {p:?}"
        );
        assert_eq!(
            lost.len() as u32,
            p.sent - p.answered,
            "{protocol:?}: {w:?}"
        );
        assert!(
            lost.iter().all(|l| in_window.contains(&l.at_ms)),
            "sent inside the Window: {lost:?}"
        );
        assert!(
            lost.iter().all(|l| l.src_port.is_some()),
            "every lost {protocol:?} Ping names its flow: {lost:?}"
        );
    }
    // Each Ping gets a fresh ephemeral port, which the kernel picks at
    // random from about 14,000 (it prefers even ports for connect), so two
    // lost Pings may share one by chance: about 1% of runs for ~18 lost.
    let tcp_lost = lost_pings(w, "fra", Protocol::Tcp);
    let tcp_ports: HashSet<u16> = tcp_lost.iter().filter_map(|l| l.src_port).collect();
    assert!(
        tcp_ports.len() * 4 >= tcp_lost.len() * 3,
        "lost TCP Pings come from varied source ports: {tcp_lost:?}"
    );

    // A black-hole for some source ports: only those ports lose Pings.
    let p = pair(w, "lhr", Protocol::Tcp);
    let lost = lost_pings(w, "lhr", Protocol::Tcp);
    assert!(
        p.answered >= 5 && p.sent - p.answered >= 5,
        "about half lost: {p:?}"
    );
    assert_eq!(lost.len() as u32, p.sent - p.answered, "{w:?}");
    assert!(
        lost.iter().all(|l| l
            .src_port
            .is_some_and(|port| port & BLACK_HOLED_PORT_BIT != 0)),
        "only black-holed ports lose Pings: {lost:?}"
    );
    assert_fully_answered(pair(w, "lhr", Protocol::Icmp));
    assert!(lost_pings(w, "lhr", Protocol::Icmp).is_empty(), "{w:?}");
}

#[test]
fn a_lost_ping_says_why_a_silent_drop_is_a_timeout_and_a_reset_is_refused() {
    use pingmesh_export::LostCause;
    let lab = Lab::new(3).unwrap();
    let (ams, fra, lhr) = (lab.node(0), lab.node(1), lab.node(2));
    // ams -> fra: dropped on the way (nothing comes back).
    lab.impair(ams, fra, Impairment::Block).unwrap();
    let ams_agent = Agent::start(ams).unwrap();
    let fra_agent = Agent::start(fra).unwrap();
    // lhr runs no Agent: its host answers every SYN with a reset.
    ams_agent
        .apply_config(&config(
            "ams",
            vec![peer("fra", fra.addr()), peer("lhr", lhr.addr())],
        ))
        .unwrap();
    fra_agent.apply_config(&config("fra", vec![])).unwrap();
    let full = first_full_window_start();
    let windows = wait_for_window(&ams_agent, full);
    let w = windows.iter().find(|w| w.start == full).unwrap();

    let silent = lost_pings(w, "fra", Protocol::Tcp);
    assert!(silent.len() >= 30, "{w:?}");
    assert!(
        silent.iter().all(|l| l.cause == Some(LostCause::Timeout)),
        "a silent drop is a timeout: {silent:?}"
    );
    let reset = lost_pings(w, "lhr", Protocol::Tcp);
    assert!(reset.len() >= 30, "{w:?}");
    assert!(
        reset.iter().all(|l| l.cause == Some(LostCause::Refused)),
        "a reset from the peer's host is refused: {reset:?}"
    );
}

/// Connects from `client` to the Agent on `probe`, retrying while the
/// Agent starts up.
fn connect_to_agent(client: &pingmesh_testkit::Node, probe: &pingmesh_testkit::Node) -> TcpStream {
    let addr = SocketAddr::from((probe.addr(), PORT));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match client.tcp_connect(addr, Duration::from_secs(1)) {
            Ok(stream) => return stream,
            Err(e) if Instant::now() < deadline => {
                let _ = e;
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => panic!("the Agent never listened on {addr}: {e}"),
        }
    }
}

/// Everything `stream` gives back until it goes quiet for 700 ms or closes.
fn read_until_quiet(stream: &mut TcpStream) -> Vec<u8> {
    stream
        .set_read_timeout(Some(Duration::from_millis(700)))
        .unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => return got,
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return got;
            }
            Err(e) => panic!("reading the echo: {e} (after {} B)", got.len()),
        }
    }
}

#[test]
fn the_responder_echoes_payloads_up_to_the_payload_cap_and_still_takes_bare_handshakes() {
    let lab = Lab::new(2).unwrap();
    let (probe, client) = (lab.node(0), lab.node(1));
    let agent = Agent::start(probe).unwrap();
    agent.apply_config(&config("ams", vec![])).unwrap();

    // TCP Pings from peers: a bare handshake, then a reset.
    for _ in 0..20 {
        let stream = connect_to_agent(client, probe);
        socket2::SockRef::from(&stream)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
    }
    // A Payload Ping: 1400 B come back unchanged.
    let payload: Vec<u8> = (0..1400u32).map(|i| (i * 7 % 251) as u8).collect();
    let mut stream = connect_to_agent(client, probe);
    stream.write_all(&payload).unwrap();
    let echo = read_until_quiet(&mut stream);
    // More than the 1500 B payload cap: only the first 1500 B come back.
    let oversized: Vec<u8> = (0..4000u32).map(|i| (i * 13 % 241) as u8).collect();
    let mut big = connect_to_agent(client, probe);
    big.write_all(&oversized).unwrap();
    let big_echo = read_until_quiet(&mut big);

    assert_eq!(echo.len(), 1400, "the whole payload comes back");
    assert!(echo == payload, "the echo differs from the payload");
    assert_eq!(big_echo.len(), 1500, "at most 1500 B are echoed");
    assert!(
        big_echo[..] == oversized[..1500],
        "the echo differs from the payload"
    );
}

#[test]
fn a_new_peer_is_left_alone_for_the_warm_up_but_a_restart_and_the_old_peers_are_not() {
    // Peer lists reach Probes one at a time; a peer that is new to this Agent may not have this
    // Probe in its firewall yet. So the first Ping to a new peer waits (production: 120 s; 6 s here).
    let lab = Lab::new(3).unwrap();
    let (probe, first_peer, second_peer) = (lab.node(0), lab.node(1), lab.node(2));
    let first = Recorder::start(first_peer.tcp_listener(PORT).unwrap());
    let second = Recorder::start(second_peer.tcp_listener(PORT).unwrap());
    let mut agent = Agent::start_with(
        probe,
        RunOptions {
            peer_warmup: Some(Duration::from_secs(6)),
            ..Default::default()
        },
    )
    .unwrap();

    // The first config of an Agent that started empty: every peer is new.
    agent
        .apply_config(&config("ams", vec![peer("fra", first_peer.addr())]))
        .unwrap();
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(first.total(), 0, "pinged during the warm-up");
    assert!(
        first.wait_for_pings(1, Duration::from_secs(8)),
        "never pinged after the warm-up"
    );

    // A second peer joins: only it waits; the first keeps being pinged.
    agent
        .apply_config(&config(
            "ams",
            vec![
                peer("fra", first_peer.addr()),
                peer("lhr", second_peer.addr()),
            ],
        ))
        .unwrap();
    let before = first.total();
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(
        second.total(),
        0,
        "the new peer was pinged during its warm-up"
    );
    assert!(
        first.total() >= before + 3,
        "the old peer paused: {} -> {}",
        before,
        first.total()
    );
    assert!(
        second.wait_for_pings(1, Duration::from_secs(8)),
        "the new peer was never pinged"
    );

    // A restart on the stored config is not a new peer: no warm-up.
    agent.restart().unwrap();
    let (a, b) = (first.total(), second.total());
    std::thread::sleep(Duration::from_secs(4));
    assert!(
        first.total() >= a + 2 && second.total() >= b + 2,
        "a restart waited"
    );
}
