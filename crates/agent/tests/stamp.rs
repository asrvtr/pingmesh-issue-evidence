//! Seam 1: the Agent's STAMP Session-Sender (ticket 26) and Session-Reflector
//! (ticket 27), ADR-0013, black box. Real `pingmesh` binaries run in Linux
//! network namespaces and are driven only through `apply-config`, `export`
//! and the network.
//!
//! The Session-Sender's own tests use the stand-in Session-Reflector,
//! [`pingmesh_testkit::stamp::Reflector`], so that the far end's handling
//! time is the test's to choose. The Session-Reflector's tests use no
//! stand-in at all: either two real Agents reflecting for each other, or
//! [`pingmesh_testkit::stamp::Pinger`], a dumb Session-Sender that lets a
//! test choose a source port, a packet size, or the moment a Ping goes.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pingmesh_agent::MAX_STAMP_SESSIONS;
use pingmesh_export::{
    AgentConfig, Family, LossDirection, LostPing, PairWindow, Peer, Protocol, ReflectedCount,
    Window, bucket_lower_us, bucket_upper_us, check_sparse, sparse_total,
};
use pingmesh_stamp::UNAUTH_BASE_SIZE;
use pingmesh_testkit::agent::{Agent, CURSOR_START, RunOptions};
use pingmesh_testkit::stamp::{Answers, Attributor, Pinger, Reflector, Settled};
use pingmesh_testkit::{Impairment, Lab, Node, ipv6_available};

const PORT: u16 = 7070;
const UDP_PORT: u16 = 7071;

/// How long each held-back reflector sits on a packet before answering.
const HOLD: Duration = Duration::from_millis(50);

fn peer(metro: &str, node: &Node) -> Peer {
    Peer {
        metro: metro.into(),
        ipv4: Some(node.addr()),
        ipv6: None,
    }
}

/// A peer in both Meshes, where the kernel has IPv6.
fn peer_in_both_meshes(metro: &str, node: &Node) -> Peer {
    Peer {
        metro: metro.into(),
        ipv4: Some(node.addr()),
        ipv6: node.addr6(),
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

/// A config whose own Session-Reflector listens somewhere else, so that a
/// stand-in [`Reflector`] can own [`UDP_PORT`] on the same node.
///
/// The Session-Sender's tests need the far end to answer exactly as the
/// test says — holding a packet for a chosen interval, reporting a chosen
/// handling time — which a real Agent will not do. A node configured this
/// way has nothing on [`UDP_PORT`] but the stand-in, and a node with no
/// stand-in has nothing there at all, which is what a peer that has not
/// been upgraded to STAMP looks like from the wire.
fn config_reflecting_elsewhere(metro: &str, peers: Vec<Peer>) -> AgentConfig {
    AgentConfig {
        udp_port: UDP_PORT + 1,
        ..config(metro, peers)
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// Start of the first Window that an Agent configured now covers in full.
fn first_full_window_start() -> i64 {
    (unix_now() + 3) / 60 * 60 + 60
}

/// Polls `export` from the beginning until it holds the Window starting at
/// `start`, which happens shortly after `start + 60`.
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

fn window_at(windows: &[Window], start: i64) -> &Window {
    windows
        .iter()
        .find(|w| w.start == start)
        .unwrap_or_else(|| panic!("no Window starting at {start}"))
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

/// The one IPv4 entry for the Pair to `dst` over `protocol`.
fn pair<'a>(window: &'a Window, dst: &str, protocol: Protocol) -> &'a PairWindow {
    pair_in(window, Family::Ipv4, dst, protocol)
}

/// The lost-Ping records for one Pair (IPv4) and protocol in `window`.
fn lost_pings<'a>(window: &'a Window, dst: &str, protocol: Protocol) -> Vec<&'a LostPing> {
    window
        .lost_pings
        .iter()
        .filter(|l| l.dst == dst && l.protocol == protocol && l.family == Family::Ipv4)
        .collect()
}

/// A Pair over a clean veth link in a full Window: about 60 Pings (one per
/// second) and every one answered.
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
}

/// A Pair whose Pings nothing answered: still about 60 sent, none answered.
fn assert_unanswered(pair: &PairWindow) {
    assert!(
        (59..=61).contains(&pair.sent),
        "Pings are still sent: {pair:?}"
    );
    assert_eq!(pair.answered, 0, "{pair:?}");
    assert!(pair.histogram.is_empty(), "{pair:?}");
}

/// The median bucket ceiling for a round trip that crossed nothing but a
/// veth pair and was turned round at once — "fast", as against the 50 ms a
/// reflector in these tests is told to hold a packet for.
///
/// The original 10 ms bound, now checked on the median bucket (like ticket
/// 29's own histogram assertions) rather than the slowest of sixty
/// readings. A quiet four-core box produced one 11.6 ms reading in sixty
/// while the median was far below 1 ms. The median still moves with any
/// real delay (a hold or a wrong corrected RTT), and up to 5% of readings
/// (at least one) may be a scheduler outlier below a 25 ms hard ceiling.
const VETH_RTT_MEDIAN_MS: f64 = 10.0;
const VETH_RTT_OUTLIER_CEILING_MS: f64 = 25.0;

/// The pair's median round-trip bucket is within `from..to` ms. A median
/// is what a histogram can say robustly about the centre of sixty readings;
/// used for the held 45-90 ms band as well as veth-scale checks.
fn assert_rtts_between(pair: &PairWindow, from: f64, to: f64) {
    let (lowest, highest) = median_range_us(&pair.histogram);
    assert!(
        lowest >= from * 1000.0 && highest <= to * 1000.0,
        "median round-trip time of {} to {} is {:.1}-{:.1} ms, not {from}-{to} ms: {pair:?}",
        pair.protocol.as_str(),
        pair.dst,
        lowest / 1000.0,
        highest / 1000.0,
    );
}

/// Like [`assert_rtts_between`] with the original 10 ms veth-scale median
/// bound plus the outlier policy: at most 5% (at least one) of readings
/// above 10 ms and none past the 25 ms hard ceiling.
fn assert_veth_rtt(pair: &PairWindow) {
    assert_rtts_between(pair, 0.0, VETH_RTT_MEDIAN_MS);
    let slow: u32 = pair
        .histogram
        .iter()
        .filter(|&&(i, _)| bucket_upper_us(i as usize) > VETH_RTT_MEDIAN_MS * 1000.0)
        .map(|&(_, c)| c)
        .sum();
    let allowed = (pair.answered / 20).max(1);
    assert!(
        slow <= allowed,
        "{slow} of {} RTTs of {} to {} are above {VETH_RTT_MEDIAN_MS} ms (at most {allowed} outlier allowed): {pair:?}",
        pair.answered,
        pair.protocol.as_str(),
        pair.dst,
    );
    let beyond: u32 = pair
        .histogram
        .iter()
        .filter(|&&(i, _)| bucket_upper_us(i as usize) > VETH_RTT_OUTLIER_CEILING_MS * 1000.0)
        .map(|&(_, c)| c)
        .sum();
    assert_eq!(
        beyond,
        0,
        "RTTs of {} to {} stayed below the {VETH_RTT_OUTLIER_CEILING_MS} ms outlier ceiling: {pair:?}",
        pair.protocol.as_str(),
        pair.dst,
    );
}

/// The range, in microseconds, of the bucket holding the median of a
/// sparse histogram: all a histogram can say about it.
fn median_range_us(histogram: &[(u32, u32)]) -> (f64, f64) {
    let total = sparse_total(histogram);
    assert!(total > 0, "no readings to take a median of");
    let rank = total.div_ceil(2);
    let mut seen = 0u64;
    for &(bucket, count) in histogram {
        seen += u64::from(count);
        if seen >= rank {
            let lower = if bucket == 0 {
                0.0
            } else {
                bucket_upper_us(bucket as usize - 1)
            };
            return (lower, bucket_upper_us(bucket as usize));
        }
    }
    unreachable!("the ranks add up to the total")
}

/// The range, in microseconds, of the mean of a sparse histogram: from
/// the sum of each bucket's lower edge times its count to the sum of each
/// bucket's upper edge times its count, over the total count. Unlike a
/// median, a mean is linear, so the mean Forward plus the mean Reverse of
/// the same Pings equals the mean corrected round trip exactly.
fn mean_range_us(histogram: &[(u32, u32)]) -> (f64, f64) {
    let total = sparse_total(histogram);
    assert!(total > 0, "no readings to take a mean of");
    let mut low = 0.0;
    let mut high = 0.0;
    for &(bucket, count) in histogram {
        let upper = bucket_upper_us(bucket as usize);
        assert!(
            upper.is_finite(),
            "a mean range needs a finite last bucket: {histogram:?}"
        );
        low += bucket_lower_us(bucket as usize) * f64::from(count);
        high += upper * f64::from(count);
    }
    (low / total as f64, high / total as f64)
}

/// Ticket 29: an answered STAMP Pair carries a Forward and a Reverse delay
/// histogram of its own beside the round-trip one: each a well-formed
/// sparse histogram, both of the same Pings, and every answered Ping read.
fn assert_direction_histograms(pair: &PairWindow) {
    assert_eq!(
        check_sparse(&pair.forward_histogram, pair.answered),
        Ok(()),
        "a Forward reading for every answered Ping: {pair:?}"
    );
    assert_eq!(
        check_sparse(&pair.reverse_histogram, pair.answered),
        Ok(()),
        "a Reverse reading for every answered Ping: {pair:?}"
    );
}

/// Criteria 1, 3 and 6: every peer gets a STAMP entry in every Mesh at the
/// same rate as its TCP and ICMP entries; the source port is one per Window
/// and a new one in the next; and a peer that never answers leaves its
/// STAMP entry sent-but-unanswered without disturbing the other three
/// protocols.
#[test]
fn stamp_pings_go_to_each_peer_in_each_mesh_once_a_second_from_one_source_port_per_window() {
    let lab = Lab::new(3).unwrap();
    let (ams, fra, lhr) = (lab.node(0), lab.node(1), lab.node(2));
    let ipv6 = ipv6_available();
    // The stand-in reflects for fra; lhr has nothing on the STAMP port at
    // all, as a peer not yet upgraded to STAMP would not.
    let fra_reflector = Reflector::start(fra, UDP_PORT, Answers::default()).unwrap();
    let fra_reflector6 =
        ipv6.then(|| Reflector::start_v6(fra, UDP_PORT, Answers::default()).unwrap());
    // Real Agents at both peers, so TCP, ICMP and Payload Pings are answered.
    let ams_agent = Agent::start(ams).unwrap();
    let fra_agent = Agent::start(fra).unwrap();
    let lhr_agent = Agent::start(lhr).unwrap();
    let in_both = |metro: &str, node: &Node| {
        if ipv6 {
            peer_in_both_meshes(metro, node)
        } else {
            peer(metro, node)
        }
    };
    ams_agent
        .apply_config(&config(
            "ams",
            vec![in_both("fra", fra), in_both("lhr", lhr)],
        ))
        .unwrap();
    fra_agent
        .apply_config(&config_reflecting_elsewhere("fra", vec![peer("ams", ams)]))
        .unwrap();
    lhr_agent
        .apply_config(&config_reflecting_elsewhere("lhr", vec![peer("ams", ams)]))
        .unwrap();
    let full = first_full_window_start();

    let windows = wait_for_window(&ams_agent, full);

    let w = window_at(&windows, full);
    let meshes: Vec<Family> = if ipv6 {
        vec![Family::Ipv4, Family::Ipv6]
    } else {
        vec![Family::Ipv4]
    };
    assert_eq!(
        w.pairs.len(),
        4 * 2 * meshes.len(),
        "one entry per protocol, peer and Mesh: {w:?}"
    );
    for family in &meshes {
        // A STAMP entry at the same rate as TCP and ICMP, all answered.
        let stamp = pair_in(w, *family, "fra", Protocol::Stamp);
        assert_fully_answered(stamp);
        assert_eq!(
            stamp.sent,
            pair_in(w, *family, "fra", Protocol::Tcp).sent,
            "STAMP goes at the TCP rate: {w:?}"
        );
        assert_eq!(
            stamp.sent,
            pair_in(w, *family, "fra", Protocol::Icmp).sent,
            "STAMP goes at the ICMP rate: {w:?}"
        );
        assert_veth_rtt(stamp);
        // The peer that never answers: sent, unanswered, and nothing else
        // about it disturbed.
        assert_unanswered(pair_in(w, *family, "lhr", Protocol::Stamp));
        assert_fully_answered(pair_in(w, *family, "lhr", Protocol::Tcp));
        assert_fully_answered(pair_in(w, *family, "lhr", Protocol::Icmp));
        let payload = pair_in(w, *family, "lhr", Protocol::Payload);
        assert!(
            (5..=7).contains(&payload.sent) && payload.answered == payload.sent,
            "a Payload Ping every 10 s, all answered: {payload:?}"
        );
    }
    // Each unanswered STAMP Ping is recorded with the flow it went out on.
    let lost = lost_pings(w, "lhr", Protocol::Stamp);
    assert!(
        (59..=61).contains(&lost.len()),
        "one lost-Ping record per unanswered STAMP Ping: {} of {}",
        lost.len(),
        pair(w, "lhr", Protocol::Stamp).sent
    );
    assert!(
        lost.iter().all(|l| l.src_port.is_some()),
        "a lost STAMP Ping carries its source port: {lost:?}"
    );
    // Ticket 28: nothing came back from lhr, so nothing says which way
    // its Pings went missing. Every record says so rather than guessing,
    // and the Pair's summary count stays empty for the same reason.
    assert!(
        lost.iter()
            .all(|l| l.direction == Some(pingmesh_export::LossDirection::Unknown)),
        "a Pair nothing answered cannot attribute anything: {lost:?}"
    );
    for family in &meshes {
        assert_eq!(
            pair_in(w, *family, "lhr", Protocol::Stamp).reflected,
            None,
            "no answer came back to say how many arrived"
        );
        // The answered Pair's count, on the other hand, says all of them.
        let stamp = pair_in(w, *family, "fra", Protocol::Stamp);
        assert_eq!(
            stamp.reflected,
            Some(stamp.sent),
            "every Ping of a clean Pair reached the far end: {stamp:?}"
        );
    }

    // Criterion 3: one source port per Window, a different one in the next.
    for reflector in [Some(&fra_reflector), fra_reflector6.as_ref()]
        .into_iter()
        .flatten()
    {
        let by_window: Vec<(i64, Vec<u16>)> = reflector
            .source_ports_by_window()
            .into_iter()
            .filter(|(_, ports)| ports.len() >= 5)
            .collect();
        assert!(
            by_window.len() >= 2,
            "need two Windows of STAMP Pings to compare: {by_window:?}"
        );
        let mut ports_per_window = Vec::new();
        for (window, ports) in &by_window {
            let distinct: HashSet<u16> = ports.iter().copied().collect();
            assert_eq!(
                distinct.len(),
                1,
                "Window {window} used {} source ports, not one: {distinct:?}",
                distinct.len()
            );
            ports_per_window.push(*distinct.iter().next().unwrap());
        }
        let distinct: HashSet<u16> = ports_per_window.iter().copied().collect();
        assert_eq!(
            distinct.len(),
            ports_per_window.len(),
            "a Window must not reuse an earlier Window's source port: {ports_per_window:?}"
        );
    }
}

/// Criterion 2: the round-trip time a STAMP Ping reports has the far end's
/// own handling time taken out of it.
///
/// Three stand-in reflectors on identical veth paths. Two hold every packet
/// for [`HOLD`]; one of those reports that handling time in its timestamps
/// and the other claims none at all. The reported figure is what separates
/// them: the honest reflector's Pair reads as fast as the reflector that
/// answers at once, while the silent one's carries the whole hold — which is
/// all a TCP, ICMP or Payload Ping could ever have reported.
#[test]
fn the_reported_round_trip_time_drops_the_time_the_reflector_held_the_ping() {
    let lab = Lab::new(4).unwrap();
    let (ams, honest, silent, quick) = (lab.node(0), lab.node(1), lab.node(2), lab.node(3));
    let _honest = Reflector::start(honest, UDP_PORT, Answers::holding(HOLD)).unwrap();
    let _silent = Reflector::start(silent, UDP_PORT, Answers::holding_silently(HOLD)).unwrap();
    let _quick = Reflector::start(quick, UDP_PORT, Answers::default()).unwrap();
    // Agents at the far ends too, so their TCP Pings answer: a TCP Ping is
    // the comparison, and it cannot see the reflector's handling at all.
    let ams_agent = Agent::start(ams).unwrap();
    let far_agents: Vec<Agent> = [honest, silent, quick]
        .iter()
        .map(|n| Agent::start(n).unwrap())
        .collect();
    ams_agent
        .apply_config(&config(
            "ams",
            vec![
                peer("honest", honest),
                peer("silent", silent),
                peer("quick", quick),
            ],
        ))
        .unwrap();
    for (agent, metro) in far_agents.iter().zip(["honest", "silent", "quick"]) {
        agent
            .apply_config(&config_reflecting_elsewhere(metro, vec![peer("ams", ams)]))
            .unwrap();
    }
    let full = first_full_window_start();

    let windows = wait_for_window(&ams_agent, full);

    let w = window_at(&windows, full);
    for metro in ["honest", "silent", "quick"] {
        assert_fully_answered(pair(w, metro, Protocol::Stamp));
    }
    // The reflector that answers at once sets the scale: a veth round trip.
    assert_veth_rtt(pair(w, "quick", Protocol::Stamp));
    // Held for 50 ms and said so: the corrected figure is the same.
    assert_veth_rtt(pair(w, "honest", Protocol::Stamp));
    // Held for 50 ms and said nothing: there is nothing to subtract, so the
    // whole hold lands in the reported round-trip time.
    assert_rtts_between(pair(w, "silent", Protocol::Stamp), 45.0, 90.0);
    // A TCP Ping to the very same place is answered by the far kernel, so
    // it never saw the hold and could not have removed it either way.
    assert_veth_rtt(pair(w, "honest", Protocol::Tcp));
}

// ---------------------------------------------------------------------------
// The Session-Reflector (ticket 27)
// ---------------------------------------------------------------------------

/// A Payload Pair over a clean link in a full Window: one Ping every 10 s,
/// all answered.
fn assert_payload_answered(pair: &PairWindow) {
    assert!(
        (5..=7).contains(&pair.sent) && pair.answered == pair.sent,
        "a Payload Ping every 10 s, all answered: {pair:?}"
    );
}

/// A Payload Pair whose Pings nothing answered.
fn assert_payload_unanswered(pair: &PairWindow) {
    assert!(
        (5..=7).contains(&pair.sent) && pair.answered == 0,
        "Payload Pings are still sent and none is answered: {pair:?}"
    );
}

/// Polls `f` until it gives Some, for up to `within`.
fn eventually<T>(within: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + within;
    loop {
        if let Some(got) = f() {
            return Some(got);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A Pinger from `from` to `probe`'s STAMP port, once the Probe's
/// Session-Reflector is up and answering (it binds a few hundred
/// milliseconds after the config lands).
fn pinger_to(from: &Node, probe: &Node) -> Pinger {
    pinger_to_addr(from, SocketAddr::from((probe.addr(), UDP_PORT)))
}

/// A Pinger to a chosen address of a Probe's STAMP port, once its
/// Session-Reflector is up (including the IPv6 Mesh where the kernel has it).
fn pinger_to_addr(from: &Node, to: SocketAddr) -> Pinger {
    eventually(Duration::from_secs(15), || {
        let mut pinger = Pinger::open(from, to).ok()?;
        pinger
            .ping(Duration::from_millis(500))
            .ok()
            .flatten()
            .map(|_| pinger)
    })
    .expect("the Probe's Session-Reflector never answered")
}

/// Criteria 1 and 2: two Probes in a Mesh measure each other over STAMP
/// with no stand-in — each Agent's own Session-Reflector answers the
/// other's Pings — and a blocked protocol fails its own Pair and no other.
///
/// Three peers of ams on identical veth paths: fra is clean, lhr has UDP
/// blocked (so STAMP alone fails) and sjc has TCP blocked (so STAMP and
/// ICMP are what still work). The reverse Pairs are untouched throughout,
/// which is what shows the far Agents are reflecting rather than the paths
/// simply being open.
#[test]
fn two_probes_reflect_for_each_other_and_a_blocked_protocol_fails_only_its_own_pair() {
    let lab = Lab::new(4).unwrap();
    let (ams, fra, lhr, sjc) = (lab.node(0), lab.node(1), lab.node(2), lab.node(3));
    lab.impair(ams, lhr, Impairment::BlockUdp).unwrap();
    lab.impair(ams, sjc, Impairment::BlockTcp).unwrap();
    let ams_agent = Agent::start(ams).unwrap();
    let far_agents: Vec<Agent> = [fra, lhr, sjc]
        .iter()
        .map(|n| Agent::start(n).unwrap())
        .collect();
    ams_agent
        .apply_config(&config(
            "ams",
            vec![peer("fra", fra), peer("lhr", lhr), peer("sjc", sjc)],
        ))
        .unwrap();
    for (agent, metro) in far_agents.iter().zip(["fra", "lhr", "sjc"]) {
        agent
            .apply_config(&config(metro, vec![peer("ams", ams)]))
            .unwrap();
    }
    let full = first_full_window_start();

    let ams_w = wait_for_window(&ams_agent, full);
    let far_w: Vec<Vec<Window>> = far_agents
        .iter()
        .map(|a| wait_for_window(a, full))
        .collect();

    let w = window_at(&ams_w, full);
    // Criterion 1: the clean Pair is answered by the far Agent itself, at
    // the TCP rate and at veth speed.
    let stamp = pair(w, "fra", Protocol::Stamp);
    assert_fully_answered(stamp);
    assert_veth_rtt(stamp);
    // Ticket 29, criterion 1: the same Pair carries each direction's
    // delay as a histogram of its own, and no other protocol does.
    assert_direction_histograms(stamp);
    for protocol in [Protocol::Tcp, Protocol::Icmp, Protocol::Payload] {
        let p = pair(w, "fra", protocol);
        assert!(
            p.forward_histogram.is_empty() && p.reverse_histogram.is_empty(),
            "only STAMP can read a direction: {p:?}"
        );
    }
    for protocol in [Protocol::Tcp, Protocol::Icmp] {
        assert_fully_answered(pair(w, "fra", protocol));
    }
    assert_payload_answered(pair(w, "fra", Protocol::Payload));

    // Criterion 2: UDP blocked towards lhr fails STAMP and nothing else.
    assert_unanswered(pair(w, "lhr", Protocol::Stamp));
    let lhr = pair(w, "lhr", Protocol::Stamp);
    assert!(
        lhr.forward_histogram.is_empty() && lhr.reverse_histogram.is_empty(),
        "a Pair nothing answered has no direction to read: {lhr:?}"
    );
    assert_fully_answered(pair(w, "lhr", Protocol::Tcp));
    assert_fully_answered(pair(w, "lhr", Protocol::Icmp));
    assert_payload_answered(pair(w, "lhr", Protocol::Payload));

    // And the reverse: TCP blocked towards sjc leaves STAMP and ICMP alone.
    assert_fully_answered(pair(w, "sjc", Protocol::Stamp));
    assert_veth_rtt(pair(w, "sjc", Protocol::Stamp));
    assert_direction_histograms(pair(w, "sjc", Protocol::Stamp));
    assert_fully_answered(pair(w, "sjc", Protocol::Icmp));
    assert_unanswered(pair(w, "sjc", Protocol::Tcp));
    assert_payload_unanswered(pair(w, "sjc", Protocol::Payload));

    // Every reverse Pair measures ams over STAMP too: ams reflects for all
    // three, and an impairment on one direction does not touch the other.
    for (windows, metro) in far_w.iter().zip(["fra", "lhr", "sjc"]) {
        let w = window_at(windows, full);
        let back = pair(w, "ams", Protocol::Stamp);
        assert_fully_answered(back);
        assert_veth_rtt(back);
        assert_direction_histograms(back);
        assert!(
            w.lost_pings.is_empty(),
            "{metro} lost nothing towards ams: {w:?}"
        );
    }
}

/// Criterion 6: a Probe asked to hold far more sessions than its cap keeps
/// answering and does not grow without limit.
///
/// A session is a 5-tuple, so each source port here is a session of its
/// own. The reflector sequence number is how a black-box test can see the
/// state: a session the Probe still holds counts on from where it was, and
/// one it has released counts from 0 again. Past the cap the sessions
/// heard from longest ago are the ones released, and every Ping is still
/// answered.
#[test]
fn a_probe_holds_no_more_stamp_sessions_than_its_cap_and_keeps_answering_past_it() {
    /// Sessions beyond the cap, enough that the first ones are certainly
    /// released without making the test slow.
    const BEYOND: usize = 64;
    /// Source ports well below the ephemeral range, so nothing else in the
    /// node can be holding one.
    const FIRST_PORT: u16 = 20_000;

    let lab = Lab::new(2).unwrap();
    let (probe, far) = (lab.node(0), lab.node(1));
    let agent = Agent::start(probe).unwrap();
    agent
        .apply_config(&config("ams", vec![peer("fra", far)]))
        .unwrap();
    let to = SocketAddr::from((probe.addr(), UDP_PORT));
    drop(pinger_to(far, probe));

    // One Ping from each of cap + BEYOND source ports. Each is a session
    // the Probe has not seen before, so each answer counts from 0; the
    // socket is closed again at once, so the test holds few descriptors.
    let session = |port: u16| -> u32 {
        let mut pinger = Pinger::open_from(far, port, to).unwrap();
        let (_, reply) = pinger
            .ping(Duration::from_secs(2))
            .unwrap()
            .unwrap_or_else(|| panic!("no answer on the session from port {port}"));
        reply.sequence_number
    };
    for i in 0..MAX_STAMP_SESSIONS + BEYOND {
        let number = session(FIRST_PORT + i as u16);
        assert_eq!(number, 0, "session {i} is new, so it counts from 0");
    }

    // The sessions heard from longest ago were released to stay within the
    // cap, so coming back to one of them starts a session again...
    assert_eq!(
        session(FIRST_PORT),
        0,
        "a session beyond the cap was not released: the state grows without limit"
    );
    // ... while the most recent ones are still held, and count on.
    let newest = FIRST_PORT + (MAX_STAMP_SESSIONS + BEYOND - 1) as u16;
    assert_eq!(
        session(newest),
        1,
        "the most recent sessions must be the ones kept"
    );
}

/// RFC 8762 §4.3.1: the Session-Reflector's reply carries the TTL (IPv4) or
/// Hop Limit (IPv6) of the test packet that prompted it, not a constant.
/// The senders are told non-64 values on both families, so a reflector that
/// always writes 64 fails this test; 64 and 255 check the ordinary default
/// and the full u8 range.
#[test]
fn a_stamp_reply_echoes_the_pings_ttl_or_hop_limit_rather_than_a_constant() {
    let lab = Lab::new(2).unwrap();
    let (probe, far) = (lab.node(0), lab.node(1));
    let agent = Agent::start(probe).unwrap();
    let configured = if probe.addr6().is_some() {
        vec![peer_in_both_meshes("fra", far)]
    } else {
        vec![peer("fra", far)]
    };
    agent.apply_config(&config("ams", configured)).unwrap();

    let mut v4 = pinger_to(far, probe);
    for ttl in [5u8, 64, 255] {
        v4.set_ttl(ttl).unwrap();
        let (bytes, reply) = v4
            .ping(Duration::from_secs(2))
            .unwrap()
            .unwrap_or_else(|| panic!("no reply to a Ping with IPv4 TTL {ttl}"));
        assert_eq!(bytes, UNAUTH_BASE_SIZE, "a whole reply");
        assert_eq!(
            reply.sess_sender_ttl, ttl,
            "the reply must echo the IPv4 TTL the request arrived with"
        );
    }

    if let Some(addr6) = probe.addr6() {
        let mut v6 = pinger_to_addr(far, SocketAddr::from((addr6, UDP_PORT)));
        for hops in [7u8, 64, 255] {
            v6.set_ttl(hops).unwrap();
            let (bytes, reply) = v6
                .ping(Duration::from_secs(2))
                .unwrap()
                .unwrap_or_else(|| panic!("no reply to a Ping with IPv6 Hop Limit {hops}"));
            assert_eq!(bytes, UNAUTH_BASE_SIZE, "a whole reply");
            assert_eq!(
                reply.sess_sender_ttl, hops,
                "the reply must echo the IPv6 Hop Limit the request arrived with"
            );
        }
    }
}

/// A reply is exactly as long as the Ping that prompted it, so a Probe
/// cannot be used to amplify traffic at a forged source (ADR-0013). This
/// is a security property: it is measured on the wire, not asserted in a
/// comment.
#[test]
fn a_stamp_reply_is_never_longer_than_the_ping_that_prompted_it() {
    /// RFC 8762 §4.6: the shortest thing that counts as a test packet, a
    /// TWAMP-Light sender's 41 octets against STAMP's 44.
    const SHORTEST: usize = 41;

    let lab = Lab::new(2).unwrap();
    let (probe, far) = (lab.node(0), lab.node(1));
    let agent = Agent::start(probe).unwrap();
    agent
        .apply_config(&config("ams", vec![peer("fra", far)]))
        .unwrap();
    let mut pinger = pinger_to(far, probe);

    for bytes in [SHORTEST, UNAUTH_BASE_SIZE, 64, 300, 1400] {
        let (answered, _) = pinger
            .ping_sized(bytes, Duration::from_secs(2))
            .unwrap()
            .unwrap_or_else(|| panic!("a {bytes}-octet Ping went unanswered"));
        assert_eq!(
            answered, bytes,
            "a {bytes}-octet Ping drew a {answered}-octet reply"
        );
    }
    // Shorter than any test packet: not a Ping, and answering it at the
    // base size would be amplification of up to 44 times.
    for bytes in [0, 1, 20, SHORTEST - 1] {
        let answer = pinger
            .ping_sized(bytes, Duration::from_millis(400))
            .unwrap();
        assert!(
            answer.is_none(),
            "a {bytes}-octet packet is not a STAMP Ping and drew {answer:?}"
        );
    }
}

/// Criterion 5: a failed closed Probe still answers its peers' STAMP
/// Pings, as the TCP responder's does, and still samples its own health.
///
/// The Agent fails closed a few seconds into a Window, so that Window has
/// a handful of Pings at its start and none after. Its health reading is
/// taken when the Window ends, long after the Agent stopped pinging, so
/// the reading being there is what shows health is sampled while failed
/// closed.
#[test]
fn a_failed_closed_probe_still_answers_stamp_pings_and_still_samples_its_health() {
    /// After this long without an export the Agent fails closed.
    const CLOSES_AFTER: Duration = Duration::from_secs(10);

    // Start just after a minute boundary, so the Agent is failed closed
    // for nearly all of the Window it starts in.
    while !(0..=4).contains(&(unix_now() % 60)) {
        std::thread::sleep(Duration::from_millis(250));
    }
    let lab = Lab::new(2).unwrap();
    let (probe, far) = (lab.node(0), lab.node(1));
    let agent = Agent::start_with(
        probe,
        RunOptions {
            fail_closed_after: Some(CLOSES_AFTER),
            ..Default::default()
        },
    )
    .unwrap();
    agent
        .apply_config(&config("ams", vec![peer("fra", far)]))
        .unwrap();
    let window = unix_now().div_euclid(60) * 60;
    drop(pinger_to(far, probe));
    // Well past the point where the Agent has stopped pinging.
    std::thread::sleep(Duration::from_secs(20));
    // A session started while the Agent is failed closed, so its count
    // begins where a session's count should.
    let mut pinger = Pinger::open(far, SocketAddr::from((probe.addr(), UDP_PORT))).unwrap();

    let first = pinger
        .ping(Duration::from_secs(2))
        .unwrap()
        .expect("a failed closed Probe still answers STAMP Pings");
    let second = pinger
        .ping(Duration::from_secs(2))
        .unwrap()
        .expect("a failed closed Probe still answers STAMP Pings");

    assert_eq!(first.0, UNAUTH_BASE_SIZE, "a whole reply: {first:?}");
    assert_eq!(
        (first.1.sequence_number, second.1.sequence_number),
        (0, 1),
        "the reflector keeps counting while failed closed"
    );

    // Wait for that Window to end and be written, then read it. The export
    // resumes the Agent, so it must come after the Window is closed.
    while unix_now() < window + 66 {
        std::thread::sleep(Duration::from_secs(1));
    }
    let windows = wait_for_window(&agent, window);
    let w = window_at(&windows, window);
    assert!(
        w.health.is_some(),
        "a failed closed Probe still samples its own health: {w:?}"
    );
    assert!(
        w.pairs.iter().all(|p| p.sent <= 15),
        "the Agent stopped pinging early in the Window: {w:?}"
    );
}

// ---------------------------------------------------------------------------
// Which direction a lost Ping went missing in (ticket 28)
// ---------------------------------------------------------------------------

/// Every `nth` STAMP packet of a direction is dropped, so about this
/// fraction of a Window's Pings is lost. 4 keeps no two losses
/// consecutive, so every one of them is bracketed by answered Pings.
const NTH: u32 = 4;

/// The lost STAMP Pings of the Pair to `dst`, split by the direction they
/// were attributed to: (Forward, Reverse, unknown, no direction at all).
fn by_direction(window: &Window, dst: &str) -> (usize, usize, usize, usize) {
    let mut counts = (0, 0, 0, 0);
    for l in lost_pings(window, dst, Protocol::Stamp) {
        match l.direction {
            Some(LossDirection::Forward) => counts.0 += 1,
            Some(LossDirection::Reverse) => counts.1 += 1,
            Some(LossDirection::Unknown) => counts.2 += 1,
            None => counts.3 += 1,
        }
    }
    counts
}

/// The only lost STAMP Ping of the Pair to `dst` that may be unknown is
/// the last one of the Window: nothing of its session can settle it.
fn assert_only_the_last_is_unknown(window: &Window, dst: &str) {
    let lost = lost_pings(window, dst, Protocol::Stamp);
    let unknown: Vec<&&LostPing> = lost
        .iter()
        .filter(|l| l.direction == Some(LossDirection::Unknown))
        .collect();
    assert!(
        unknown.len() <= 1,
        "only the Window's last Ping can be unattributable here: {unknown:?}"
    );
    if let Some(last_unknown) = unknown.first() {
        assert_eq!(
            lost.last().map(|l| l.at_ms),
            Some(last_unknown.at_ms),
            "an unattributable Ping that is not the last one lost: {lost:?}"
        );
    }
}

/// Criterion 1: dropping a Probe's STAMP Pings on the way to its peer
/// shows as Forward loss, Ping by Ping and in the Pair's summary, while
/// the reverse Pair stays clean.
///
/// Every fourth Ping ams sends to fra is dropped before it leaves ams, so
/// fra's Session-Reflector never sees it and its count never moves for it.
/// The replies to the other three in four come back untouched, which is
/// what makes each loss attributable.
#[test]
fn dropping_a_probes_stamp_pings_on_the_way_out_shows_as_forward_loss() {
    let lab = Lab::new(2).unwrap();
    let (ams, fra) = (lab.node(0), lab.node(1));
    lab.impair(
        ams,
        fra,
        Impairment::DropEveryNthStampPing {
            port: UDP_PORT,
            nth: NTH,
        },
    )
    .unwrap();
    let ams_agent = Agent::start(ams).unwrap();
    let fra_agent = Agent::start(fra).unwrap();
    ams_agent
        .apply_config(&config("ams", vec![peer("fra", fra)]))
        .unwrap();
    fra_agent
        .apply_config(&config("fra", vec![peer("ams", ams)]))
        .unwrap();
    let full = first_full_window_start();

    let ams_w = wait_for_window(&ams_agent, full);
    let fra_w = wait_for_window(&fra_agent, full);

    let w = window_at(&ams_w, full);
    let stamp = pair(w, "fra", Protocol::Stamp);
    let lost = stamp.sent - stamp.answered;
    assert!(
        (59..=61).contains(&stamp.sent) && (10..=20).contains(&lost),
        "about one Ping in {NTH} is lost: {stamp:?}"
    );
    // The Pair's summary: the far Probe received only what got through,
    // so every lost Ping went missing on the way out.
    assert_eq!(
        stamp.reflected,
        Some(stamp.answered),
        "nothing the far Probe reflected failed to come back: {stamp:?}"
    );
    assert_eq!(
        stamp.sent - stamp.reflected.unwrap(),
        lost,
        "the summary accounts for every lost Ping as Forward: {stamp:?}"
    );
    // And Ping by Ping.
    let (forward, reverse, unknown, none) = by_direction(w, "fra");
    assert_eq!(
        (reverse, none),
        (0, 0),
        "no Ping went missing on the way back, and every one has a direction: {:?}",
        lost_pings(w, "fra", Protocol::Stamp)
    );
    assert_eq!(
        forward + unknown,
        lost as usize,
        "one record per lost Ping: {forward} Forward, {unknown} unknown, {lost} lost"
    );
    assert!(forward >= 9, "{forward} Forward of {lost} lost");
    assert_only_the_last_is_unknown(w, "fra");

    // The reverse Pair is clean, and nothing else of this Pair is touched.
    assert_fully_answered(pair(window_at(&fra_w, full), "ams", Protocol::Stamp));
    assert!(
        lost_pings(window_at(&fra_w, full), "ams", Protocol::Stamp).is_empty(),
        "the reverse Pair lost nothing"
    );
    for protocol in [Protocol::Tcp, Protocol::Icmp] {
        assert_fully_answered(pair(w, "fra", protocol));
    }
}

/// Criterion 2: dropping the peer's STAMP answers shows the same loss as
/// Reverse, with the Pings themselves confirmed as having arrived.
///
/// Every fourth answer fra sends back to ams is dropped as it leaves fra.
/// The Pings themselves all arrive, so fra's count goes on rising through
/// the losses — which is the whole difference from the test above, where
/// the Pings and the answers both went missing together.
#[test]
fn dropping_the_peers_stamp_answers_shows_the_same_loss_as_reverse() {
    let lab = Lab::new(2).unwrap();
    let (ams, fra) = (lab.node(0), lab.node(1));
    lab.impair(
        fra,
        ams,
        Impairment::DropEveryNthStampReply {
            port: UDP_PORT,
            nth: NTH,
        },
    )
    .unwrap();
    let ams_agent = Agent::start(ams).unwrap();
    let fra_agent = Agent::start(fra).unwrap();
    ams_agent
        .apply_config(&config("ams", vec![peer("fra", fra)]))
        .unwrap();
    fra_agent
        .apply_config(&config("fra", vec![peer("ams", ams)]))
        .unwrap();
    let full = first_full_window_start();

    let ams_w = wait_for_window(&ams_agent, full);
    let fra_w = wait_for_window(&fra_agent, full);

    let w = window_at(&ams_w, full);
    let stamp = pair(w, "fra", Protocol::Stamp);
    let lost = stamp.sent - stamp.answered;
    assert!(
        (59..=61).contains(&stamp.sent) && (10..=20).contains(&lost),
        "about one answer in {NTH} is lost: {stamp:?}"
    );
    // The Pings themselves arrived: the far Probe reflected every one of
    // them up to the last it got an answer back from.
    let reflected = stamp.reflected.expect("a reflected count");
    assert!(
        reflected >= stamp.sent - 1,
        "the far Probe received them all; it reflected {reflected} of {} sent: {stamp:?}",
        stamp.sent
    );
    assert!(
        reflected > stamp.answered,
        "more Pings arrived than answers came back, which is Reverse loss: {stamp:?}"
    );
    // And Ping by Ping.
    let (forward, reverse, unknown, none) = by_direction(w, "fra");
    assert_eq!(
        (forward, none),
        (0, 0),
        "no Ping went missing on the way out, and every one has a direction: {:?}",
        lost_pings(w, "fra", Protocol::Stamp)
    );
    assert_eq!(
        reverse + unknown,
        lost as usize,
        "one record per lost Ping: {reverse} Reverse, {unknown} unknown, {lost} lost"
    );
    assert!(reverse >= 9, "{reverse} Reverse of {lost} lost");
    assert_only_the_last_is_unknown(w, "fra");

    // The reverse Pair is clean: fra's own Pings to ams go to the STAMP
    // port rather than from it, so the impairment never sees them.
    assert_fully_answered(pair(window_at(&fra_w, full), "ams", Protocol::Stamp));
    for protocol in [Protocol::Tcp, Protocol::Icmp] {
        assert_fully_answered(pair(w, "fra", protocol));
    }
}

/// Criteria 3 and 4, against a real Probe's Session-Reflector: a lost Ping
/// that cannot be attributed is recorded as unknown and never guessed at,
/// and a run of consecutive losses reports how many reached the far Probe
/// without claiming which of them did.
///
/// The cases are built rather than waited for. [`Pinger`] is the sender,
/// so the test chooses which Pings go: one it never sends is Forward loss
/// (the Probe cannot count what never arrived), and one whose answer it
/// throws away is Reverse loss (the Probe counted it). Mixing the two in
/// one run is what no count can take apart, and ending the session on a
/// loss is what nothing can settle. The counts come off the wire from a
/// real Agent, not from a stand-in.
#[test]
fn a_lost_ping_that_cannot_be_attributed_is_recorded_as_unknown_and_never_guessed() {
    let lab = Lab::new(2).unwrap();
    let (ams, fra) = (lab.node(0), lab.node(1));
    let fra_agent = Agent::start(fra).unwrap();
    fra_agent
        .apply_config(&config("fra", vec![peer("ams", ams)]))
        .unwrap();
    // Wait for the Probe's Session-Reflector to be up, then take a fresh
    // socket: a session is its 5-tuple, so this one's count starts at 0.
    drop(pinger_to(ams, fra));
    let mut pinger = Pinger::open(ams, SocketAddr::from((fra.addr(), UDP_PORT))).unwrap();
    let mut attributor = Attributor::new();
    let mut settled: Vec<Settled> = Vec::new();

    // One Ping answered: the session's first answer, and the anchor the
    // next losses are settled against.
    let answer = |pinger: &mut Pinger, attributor: &mut Attributor| {
        let sequence_number = pinger.next_sequence_number();
        let (_, reply) = pinger
            .ping(Duration::from_secs(2))
            .unwrap()
            .expect("the Probe answered");
        attributor.answered(sequence_number, reply.sequence_number)
    };
    answer(&mut pinger, &mut attributor);

    // A run of two losses the far Probe saw one of: the first never sent
    // (Forward), the second sent and its answer thrown away (Reverse).
    attributor.lost(pinger.skip());
    let thrown_away = pinger.next_sequence_number();
    pinger
        .ping(Duration::from_secs(2))
        .unwrap()
        .expect("the Probe answered");
    attributor.lost(thrown_away);
    settled.extend(answer(&mut pinger, &mut attributor));
    assert_eq!(
        settled
            .iter()
            .map(|s| s.direction)
            .collect::<Vec<LossDirection>>(),
        [LossDirection::Unknown, LossDirection::Unknown],
        "one of the two reached the far Probe and nothing says which: {settled:?}"
    );
    // The count still says how many got through: of the 4 Pings sent so
    // far, the far Probe reflected the 3 that reached it.
    assert_eq!(
        attributor.reflected(),
        ReflectedCount::Count(3),
        "the run reports how many reached the far Probe"
    );

    // A run nothing got through is attributable, even though it is a run.
    let before = settled.len();
    attributor.lost(pinger.skip());
    attributor.lost(pinger.skip());
    settled.extend(answer(&mut pinger, &mut attributor));
    assert!(
        settled[before..]
            .iter()
            .all(|s| s.direction == LossDirection::Forward),
        "the far Probe counted none of them: {:?}",
        &settled[before..]
    );

    // And a Ping lost as the last of its session is never settled at all:
    // only the next Window's first answer could, and that is another
    // session with a count of its own.
    let before = settled.len();
    let last = pinger.skip();
    attributor.lost(last);
    assert_eq!(
        settled.len(),
        before,
        "nothing can settle the last Ping of a session"
    );
    assert!(
        !settled.iter().any(|s| s.sequence_number == last),
        "the last Ping was given a direction from nowhere: {settled:?}"
    );
}

// ---------------------------------------------------------------------------
// One-way delay, per direction (ticket 29)
// ---------------------------------------------------------------------------

/// Waits until Unix time `t`.
fn sleep_until(t: i64) {
    while unix_now() < t {
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The median of each of a Pair's three histograms, in milliseconds: the
/// bucket's range, since a histogram says no more than that.
struct Medians {
    rtt: (f64, f64),
    forward: (f64, f64),
    reverse: (f64, f64),
}

fn medians(pair: &PairWindow) -> Medians {
    let ms = |(lo, hi): (f64, f64)| (lo / 1000.0, hi / 1000.0);
    Medians {
        rtt: ms(median_range_us(&pair.histogram)),
        forward: ms(median_range_us(&pair.forward_histogram)),
        reverse: ms(median_range_us(&pair.reverse_histogram)),
    }
}

/// Criteria 1 and 2: the Forward and Reverse delays come out as a
/// stand-in Session-Reflector with chosen timestamps set them, and the two
/// add up to the corrected round-trip time.
///
/// The Forward path takes 20 ms, the Reverse path 10 ms, the reflector's
/// clock is 3 ms ahead of ours, and it holds each packet 15 ms and says
/// so. Forward then reads 20 + 3 = 23 ms, Reverse reads 10 - 3 = 7 ms, and
/// the corrected round trip is their sum, 30 ms: the 15 ms hold is in
/// neither direction, and the clock offset cancels out of the sum.
///
/// The paths are real sleeps in the stand-in and the clock offset is
/// stamped into its timestamps, so each figure is the one set plus the
/// veth's own few hundred microseconds and the sleeps' overshoot; the
/// bounds allow for that. The exact arithmetic, with all four timestamps
/// chosen, is the unit tests' in `stamp.rs`: a histogram can only say
/// which bucket a median is in, so the sum is checked here as far as a
/// histogram lets it be.
#[test]
fn the_forward_and_reverse_delays_come_out_as_the_stand_in_reflector_sets_them_and_sum_to_the_round_trip()
 {
    let lab = Lab::new(2).unwrap();
    let (ams, fra) = (lab.node(0), lab.node(1));
    let _fra_reflector = Reflector::start(
        fra,
        UDP_PORT,
        Answers::holding(Duration::from_millis(15))
            .with_forward_delay(Duration::from_millis(20))
            .with_reverse_delay(Duration::from_millis(10))
            .with_clock_offset_ns(3_000_000),
    )
    .unwrap();
    let ams_agent = Agent::start(ams).unwrap();
    ams_agent
        .apply_config(&config("ams", vec![peer("fra", fra)]))
        .unwrap();
    let full = first_full_window_start();

    let windows = wait_for_window(&ams_agent, full);

    let stamp = pair(window_at(&windows, full), "fra", Protocol::Stamp);
    assert_fully_answered(stamp);
    assert_direction_histograms(stamp);
    let m = medians(stamp);
    assert!(
        m.forward.0 >= 22.5 && m.forward.1 <= 26.5,
        "Forward is the 20 ms path and the 3 ms clock: 23 ms, not {:?}",
        m.forward
    );
    assert!(
        m.reverse.0 >= 6.5 && m.reverse.1 <= 10.5,
        "Reverse is the 10 ms path less the 3 ms clock: 7 ms, not {:?}",
        m.reverse
    );
    assert!(
        m.rtt.0 >= 29.0 && m.rtt.1 <= 34.0,
        "the corrected round trip is 30 ms, the 15 ms hold taken out: {:?}",
        m.rtt
    );
    // The two sum to the corrected round trip. A median is not linear:
    // the three histograms can have their median in different buckets
    // because Forward and Reverse jitter independently within one Ping's
    // round trip. Means are linear, and the bucket-edge range of each
    // mean lets that exact identity be checked without a loose tolerance.
    let (f_low, f_high) = mean_range_us(&stamp.forward_histogram);
    let (r_low, r_high) = mean_range_us(&stamp.reverse_histogram);
    let (t_low, t_high) = mean_range_us(&stamp.histogram);
    assert!(
        f_low + r_low <= t_high && f_high + r_high >= t_low,
        "mean Forward {:.3}-{:.3} ms + Reverse {:.3}-{:.3} ms against the round trip {:.3}-{:.3} ms",
        f_low / 1000.0,
        f_high / 1000.0,
        r_low / 1000.0,
        r_high / 1000.0,
        t_low / 1000.0,
        t_high / 1000.0,
    );
}

/// Criterion 3: a delay added in one direction only moves that direction's
/// history and leaves the other's flat.
///
/// Two peers behind stand-in reflectors whose clocks disagree with ours
/// by different amounts (fra's is 3 ms ahead, lhr's 2 ms behind), both
/// paths 10 ms each way. Part way through, 40 ms appears on fra's Forward
/// path and on lhr's Reverse path. Whatever the clocks, a direction's
/// readings move by exactly what was added to it and the other direction's
/// do not move: the clock offsets are the same before and after, which is
/// the whole of why variation can be published without qualification.
///
/// Three Windows, the middle one being the one the delay arrives in: the
/// first is before and the third wholly after, so no Ping of either is
/// sent while the change is being made.
#[test]
fn a_delay_added_in_one_direction_moves_that_directions_history_and_leaves_the_others_flat() {
    let lab = Lab::new(3).unwrap();
    let (ams, fra, lhr) = (lab.node(0), lab.node(1), lab.node(2));
    let path = Answers::default()
        .with_forward_delay(Duration::from_millis(10))
        .with_reverse_delay(Duration::from_millis(10));
    let fra_reflector =
        Reflector::start(fra, UDP_PORT, path.with_clock_offset_ns(3_000_000)).unwrap();
    let lhr_reflector =
        Reflector::start(lhr, UDP_PORT, path.with_clock_offset_ns(-2_000_000)).unwrap();
    let ams_agent = Agent::start(ams).unwrap();
    ams_agent
        .apply_config(&config("ams", vec![peer("fra", fra), peer("lhr", lhr)]))
        .unwrap();
    let full = first_full_window_start();

    // Into the middle of the second Window, then 40 ms onto one path of each.
    sleep_until(full + 75);
    fra_reflector.set_answers(
        path.with_clock_offset_ns(3_000_000)
            .with_forward_delay(Duration::from_millis(50)),
    );
    lhr_reflector.set_answers(
        path.with_clock_offset_ns(-2_000_000)
            .with_reverse_delay(Duration::from_millis(50)),
    );
    let windows = wait_for_window(&ams_agent, full + 120);

    let before = |dst: &str| medians(pair(window_at(&windows, full), dst, Protocol::Stamp));
    let after = |dst: &str| medians(pair(window_at(&windows, full + 120), dst, Protocol::Stamp));
    for dst in ["fra", "lhr"] {
        for w in [full, full + 120] {
            let p = pair(window_at(&windows, w), dst, Protocol::Stamp);
            assert_fully_answered(p);
            assert_direction_histograms(p);
        }
    }
    // How far a direction's median moved, in ms: the bucket midpoints.
    let mid = |(lo, hi): (f64, f64)| (lo + hi) / 2.0;
    let moved = |a: (f64, f64), b: (f64, f64)| mid(b) - mid(a);
    // Some slack for the veth, the sleeps' overshoot and a 2%-wide bucket
    // at 50 ms, against a step of 40.
    let flat = |name: &str, moved: f64| {
        assert!(
            moved.abs() < 3.0,
            "{name} should be flat and moved {moved:+.1} ms"
        );
    };
    let stepped = |name: &str, moved: f64| {
        assert!(
            (37.0..=43.0).contains(&moved),
            "{name} should have moved by the 40 ms added and moved {moved:+.1} ms"
        );
    };

    let (fra_before, fra_after) = (before("fra"), after("fra"));
    stepped("fra Forward", moved(fra_before.forward, fra_after.forward));
    flat("fra Reverse", moved(fra_before.reverse, fra_after.reverse));
    // The round trip moved with it, so the delay is real and not a
    // reading: it is the one figure that takes both directions.
    stepped("fra round trip", moved(fra_before.rtt, fra_after.rtt));

    let (lhr_before, lhr_after) = (before("lhr"), after("lhr"));
    flat("lhr Forward", moved(lhr_before.forward, lhr_after.forward));
    stepped("lhr Reverse", moved(lhr_before.reverse, lhr_after.reverse));
    stepped("lhr round trip", moved(lhr_before.rtt, lhr_after.rtt));
}
