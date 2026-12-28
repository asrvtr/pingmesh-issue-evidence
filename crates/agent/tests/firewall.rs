//! Seam 1: the Agent's host firewall (ticket 18, ADR-0006), black box.
//! Real `pingmesh` binaries in Linux network namespaces, driven only through
//! `apply-config` (with the `SSH_CONNECTION` sshd would give a pushing
//! session), `export`, and the network: TCP handshakes from other nodes to
//! the Agent's port and to an SSH port. The SSH port is a plain TCP
//! listener on 22 in the Probe's namespace; the firewall cannot tell it from
//! sshd.
//!
//! The Lab's roles (node i has `10.77.0.(i+1)` and `fd77::(i+1)`):
//!
//! | node | role                                        |
//! |------|---------------------------------------------|
//! | 0    | the firewalled Probe, Agent "ams"            |
//! | 1    | a peer, Agent "fra"                          |
//! | 2    | a Controller (in `controller_ips`)           |
//! | 3    | a stranger (nobody lists it)                 |
//! | 4    | another Probe, Agent "lax"                   |
//! | 5    | an admin, in the admin ranges `.6/31` `::6/127` |

use std::net::{IpAddr, SocketAddr, TcpListener};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pingmesh_export::{
    AgentConfig, Family, HostFirewall, PairWindow, Peer, Protocol, Window, check_sparse,
};
use pingmesh_testkit::agent::{Agent, CURSOR_START, ssh_connection};
use pingmesh_testkit::stamp::Pinger;
use pingmesh_testkit::{Lab, Node, ipv6_available};

const PORT: u16 = 7070;
const UDP_PORT: u16 = 7071;
const SSH: u16 = 22;

const PROBE: usize = 0;
const PEER: usize = 1;
const CONTROLLER: usize = 2;
const STRANGER: usize = 3;
const OTHER_PROBE: usize = 4;
const ADMIN: usize = 5;

fn peer(metro: &str, node: &Node) -> Peer {
    Peer {
        metro: metro.into(),
        ipv4: Some(node.addr()),
        ipv6: node.addr6(),
    }
}

fn config(metro: &str, peers: Vec<Peer>, firewall: Option<HostFirewall>) -> AgentConfig {
    AgentConfig {
        metro: metro.into(),
        tcp_port: PORT,
        udp_port: UDP_PORT,
        peers,
        limits: Default::default(),
        firewall,
        early_traces: None,
    }
}

/// SSH open to the Controller (both its addresses) and the admin ranges
/// `10.77.0.6/31` and `fd77::6/127`, which hold the admin node (`.6`,
/// `::6`) and nobody else in the Lab.
fn firewall(lab: &Lab) -> HostFirewall {
    let controller = lab.node(CONTROLLER);
    HostFirewall {
        controller_ips: [
            Some(IpAddr::V4(controller.addr())),
            controller.addr6().map(IpAddr::V6),
        ]
        .into_iter()
        .flatten()
        .collect(),
        admin_cidrs: vec![
            "10.77.0.6/31".parse().unwrap(),
            "fd77::6/127".parse().unwrap(),
        ],
        ssh_port: SSH,
    }
}

/// `SSH_CONNECTION` of a session from `client`'s IPv4 address to `probe`'s.
fn session_from(client: &Node, probe: &Node) -> String {
    ssh_connection(client.addr().into(), probe.addr().into(), SSH)
}

/// The probe's addresses (IPv4, and IPv6 if the kernel has it).
fn addrs(node: &Node) -> Vec<IpAddr> {
    [Some(IpAddr::V4(node.addr())), node.addr6().map(IpAddr::V6)]
        .into_iter()
        .flatten()
        .collect()
}

/// A plain TCP listener on `port` on each of `node`'s addresses, standing
/// in for sshd (or anything else listening).
fn listen(node: &Node, port: u16) -> Vec<TcpListener> {
    addrs(node)
        .into_iter()
        .map(|a| node.tcp_listener_at(SocketAddr::new(a, port)).unwrap())
        .collect()
}

/// How long to wait before calling silence a drop, for both the TCP and
/// the STAMP check below.
///
/// Nothing here asserts how *fast* the Probe answers: what is under test is
/// which sources and ports the firewall lets in. The timeout only has to
/// separate "answered" from "silent", and it is one-sided — a longer wait
/// can only turn a wrongly-read drop back into the "gets through" it really
/// was, never the other way round. So it is set well above anything a
/// handshake over a veth pair could honestly take, even on a machine
/// running the rest of this suite at the same time: long enough to cover
/// Linux's first three SYN retransmissions (at 1 s, 3 s and 7 s), so that
/// one lost SYN cannot read as a firewall drop. A handshake that really is
/// dropped costs the whole wait, which is why [`assert_access`] runs its
/// checks on a thread each.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(8);

/// Whether a TCP handshake from `from` to `to` gets through. A refusal
/// (RST) got through the firewall too; only silence counts as dropped.
fn gets_through(from: &Node, to: SocketAddr) -> bool {
    match from.tcp_connect(to, ANSWER_TIMEOUT) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => true,
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => false,
        Err(e) => panic!("connecting from {} to {to}: {e}", from.name()),
    }
}

/// Whether a STAMP Ping from `from` is answered by the Session-Reflector
/// at `to`. This is the UDP counterpart of [`gets_through`]: the firewall
/// opens the STAMP port to peers only, so a sender that is not a peer gets
/// silence. UDP has no SYN retransmissions, so a single dropped datagram
/// would read as a firewall drop; retry within the same deadline until an
/// answer arrives (expected-open) or the deadline passes (expected-closed).
fn stamp_answered_to(from: &Node, to: SocketAddr) -> bool {
    let deadline = Instant::now() + ANSWER_TIMEOUT;
    let mut pinger = Pinger::open(from, to).expect("a UDP socket in the node");
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        let wait = left.min(Duration::from_secs(2));
        if pinger.ping(wait).expect("sending a STAMP Ping").is_some() {
            return true;
        }
    }
}

/// Whether a STAMP Ping from `from` to `probe`'s IPv4 address is answered.
fn stamp_answered(from: &Node, probe: &Node) -> bool {
    stamp_answered_to(from, SocketAddr::from((probe.addr(), UDP_PORT)))
}

/// Checks, over every family the Lab has, whether a STAMP Ping from each
/// source is answered by `probe`. Checked in parallel like [`assert_access`].
fn assert_stamp_access(lab: &Lab, probe: &Node, expected: &[(usize, bool)]) {
    let checks: Vec<(usize, SocketAddr, bool)> = expected
        .iter()
        .flat_map(|&(src, open)| {
            addrs(probe)
                .into_iter()
                .map(move |a| (src, SocketAddr::new(a, UDP_PORT), open))
        })
        .collect();
    let wrong: Vec<String> = std::thread::scope(|s| {
        let handles: Vec<_> = checks
            .iter()
            .map(|&(src, to, open)| {
                let from = lab.node(src).clone();
                s.spawn(move || {
                    let got = stamp_answered_to(&from, to);
                    (got != open).then(|| {
                        format!(
                            "node {src} -> {to}: STAMP {} but should {}",
                            if got { "answered" } else { "silent" },
                            if open { "be answered" } else { "be silent" }
                        )
                    })
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().unwrap())
            .collect()
    });
    assert!(
        wrong.is_empty(),
        "wrong STAMP access:\n{}",
        wrong.join("\n")
    );
}

/// Checks, over every family the Lab has, whether each (source node, port)
/// gets through to `probe`. Checked in parallel: a dropped handshake takes
/// the full [`ANSWER_TIMEOUT`]. Panics listing every mismatch.
fn assert_access(lab: &Lab, probe: &Node, expected: &[(usize, u16, bool)]) {
    let checks: Vec<(usize, SocketAddr, bool)> = expected
        .iter()
        .flat_map(|&(src, port, open)| {
            addrs(probe)
                .into_iter()
                .map(move |a| (src, SocketAddr::new(a, port), open))
        })
        .collect();
    let wrong: Vec<String> = std::thread::scope(|s| {
        let handles: Vec<_> = checks
            .iter()
            .map(|&(src, to, open)| {
                let from = lab.node(src).clone();
                s.spawn(move || {
                    let got = gets_through(&from, to);
                    (got != open).then(|| {
                        format!(
                            "node {src} -> {to}: {} but should {}",
                            if got { "gets through" } else { "is dropped" },
                            if open { "get through" } else { "be dropped" }
                        )
                    })
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().unwrap())
            .collect()
    });
    assert!(wrong.is_empty(), "wrong access:\n{}", wrong.join("\n"));
}

/// Polls until `check` holds, for up to `within`.
fn eventually(within: Duration, mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + within;
    loop {
        if check() {
            return true;
        }
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// Start of the first Window that Agents configured now cover in full.
fn first_full_window_start() -> i64 {
    (unix_now() + 3) / 60 * 60 + 60
}

/// Polls `export` until it holds the Window starting at `start`; returns it.
fn wait_for_window(agent: &Agent, start: i64) -> Window {
    let give_up = start + 60 + 20;
    loop {
        let export = agent.export(CURSOR_START).unwrap();
        if let Some(w) = export.windows.into_iter().find(|w| w.start == start) {
            return w;
        }
        assert!(
            unix_now() < give_up,
            "no Window starting at {start} by {give_up}"
        );
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn pair<'a>(w: &'a Window, family: Family, dst: &str, protocol: Protocol) -> &'a PairWindow {
    w.pairs
        .iter()
        .find(|p| p.dst == dst && p.family == family && p.protocol == protocol)
        .unwrap_or_else(|| panic!("no {family:?} {protocol:?} Pair to {dst} in {w:?}"))
}

/// Every Ping of the Pair was answered: TCP and ICMP about one a second,
/// Payload one every 10 s.
fn assert_all_answered(p: &PairWindow) {
    let expected = match p.protocol {
        Protocol::Payload => 5..=7,
        _ => 59..=61,
    };
    assert!(expected.contains(&p.sent), "{p:?}");
    assert_eq!(p.answered, p.sent, "{p:?}");
    assert_eq!(check_sparse(&p.histogram, p.answered), Ok(()), "{p:?}");
}

/// Pings of the Pair were sent all Window long and none was answered.
fn assert_none_answered(p: &PairWindow) {
    assert!((59..=61).contains(&p.sent), "{p:?}");
    assert_eq!(p.answered, 0, "{p:?}");
}

fn families() -> Vec<Family> {
    if ipv6_available() {
        vec![Family::Ipv4, Family::Ipv6]
    } else {
        vec![Family::Ipv4]
    }
}

#[test]
fn a_firewalled_probe_lets_in_its_peers_to_the_agent_port_and_controllers_and_admins_to_ssh_only() {
    let lab = Lab::new(6).unwrap();
    let (probe, fra, stranger) = (lab.node(PROBE), lab.node(PEER), lab.node(STRANGER));
    let _ssh = listen(probe, SSH);
    let _other = listen(probe, 8080);
    let ams = Agent::start(probe).unwrap();
    let fra_agent = Agent::start(fra).unwrap();
    // The stranger runs an Agent that pings the Probe, which does not list it.
    let sjc = Agent::start(stranger).unwrap();
    fra_agent
        .apply_config(&config("fra", vec![peer("ams", probe)], None))
        .unwrap();
    sjc.apply_config(&config("sjc", vec![peer("ams", probe)], None))
        .unwrap();
    // Without a firewall everything gets in: the checks below are not vacuous.
    ams.apply_config(&config("ams", vec![peer("fra", fra)], None))
        .unwrap();
    assert_access(
        &lab,
        probe,
        &[(STRANGER, PORT, true), (STRANGER, SSH, true)],
    );

    let pushed = ams
        .try_apply_config(
            &config("ams", vec![peer("fra", fra)], Some(firewall(&lab))),
            Some(&session_from(lab.node(CONTROLLER), probe)),
        )
        .unwrap();
    let window = first_full_window_start();

    assert!(
        pushed.success,
        "the Controller's push is applied: {pushed:?}"
    );
    assert_access(
        &lab,
        probe,
        &[
            (PEER, PORT, true),
            (PEER, SSH, false),
            (CONTROLLER, PORT, false),
            (CONTROLLER, SSH, true),
            (ADMIN, PORT, false),
            (ADMIN, SSH, true),
            (STRANGER, PORT, false),
            (STRANGER, SSH, false),
            (OTHER_PROBE, PORT, false),
            // Any other port is closed to everyone.
            (PEER, 8080, false),
            (CONTROLLER, 8080, false),
            (ADMIN, 8080, false),
        ],
    );

    // The STAMP port is open to peers and to nobody else, over every
    // family the Lab has: the peer's Session-Sender is answered and every
    // other sender gets silence, as on the Agent's TCP port.
    assert_stamp_access(
        &lab,
        probe,
        &[
            (PEER, true),
            (CONTROLLER, false),
            (ADMIN, false),
            (STRANGER, false),
            (OTHER_PROBE, false),
        ],
    );

    // Pings keep working both ways between the Probe and its peer, in every
    // Mesh and protocol; the stranger gets ICMP answers (ICMP is open to
    // anyone) but no TCP, Payload or STAMP ones.
    let ams_w = wait_for_window(&ams, window);
    let fra_w = wait_for_window(&fra_agent, window);
    let sjc_w = wait_for_window(&sjc, window);
    for family in families() {
        for protocol in [
            Protocol::Tcp,
            Protocol::Icmp,
            Protocol::Payload,
            Protocol::Stamp,
        ] {
            assert_all_answered(pair(&ams_w, family, "fra", protocol));
            assert_all_answered(pair(&fra_w, family, "ams", protocol));
        }
        assert_all_answered(pair(&sjc_w, family, "ams", Protocol::Icmp));
        assert_none_answered(pair(&sjc_w, family, "ams", Protocol::Tcp));
        assert_none_answered(pair(&sjc_w, family, "ams", Protocol::Stamp));
    }

    // The rules count what they accept from peers and what they drop, so a
    // loss episode can be told from a host drop (ADR-0009): the stranger's
    // SYNs to the Agent port land in the "not a peer" counter, the peer's in
    // the accept counter, and nothing the Probe's own peers sent is dropped.
    let rules = String::from_utf8(
        probe
            .command("nft")
            .args(["list", "table", "inet", "pingmesh"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let packets = |needle: &str| -> Vec<u64> {
        rules
            .lines()
            .filter(|l| l.contains(needle))
            .filter_map(|l| {
                let rest = l.split("counter packets ").nth(1)?;
                rest.split_whitespace().next()?.parse().ok()
            })
            .collect()
    };
    let accepted = packets("@probes4 counter");
    assert!(
        accepted.iter().sum::<u64>() > 0,
        "peer SYNs counted:\n{rules}"
    );
    let not_a_peer = packets("not a peer");
    assert!(
        not_a_peer.iter().sum::<u64>() > 0,
        "the stranger's SYNs counted:\n{rules}"
    );
    // The STAMP port's rules count the same way, in the same table.
    assert!(
        packets(&format!("udp dport {UDP_PORT} ip saddr @probes4"))
            .iter()
            .sum::<u64>()
            > 0,
        "peer IPv4 STAMP Pings counted:\n{rules}"
    );
    if probe.addr6().is_some() {
        assert!(
            packets(&format!("udp dport {UDP_PORT} ip6 saddr @probes6"))
                .iter()
                .sum::<u64>()
                > 0,
            "peer IPv6 STAMP Pings counted:\n{rules}"
        );
    }
    assert!(
        packets("STAMP port from a sender that is not a peer")
            .iter()
            .sum::<u64>()
            > 0,
        "the stranger's STAMP Pings counted:\n{rules}"
    );
    assert_eq!(packets("dropped by policy").len(), 1, "{rules}");
}

#[test]
fn a_firewall_that_would_shut_out_the_pushing_session_is_refused_and_the_previous_rules_stay() {
    let lab = Lab::new(6).unwrap();
    let (probe, fra, controller, stranger) = (
        lab.node(PROBE),
        lab.node(PEER),
        lab.node(CONTROLLER),
        lab.node(STRANGER),
    );
    let _ssh = listen(probe, SSH);
    let stranger_port = stranger.tcp_listener(PORT).unwrap();
    stranger_port.set_nonblocking(true).unwrap();
    let ams = Agent::start(probe).unwrap();
    let before = ams
        .try_apply_config(
            &config("ams", vec![peer("fra", fra)], Some(firewall(&lab))),
            Some(&session_from(controller, probe)),
        )
        .unwrap();
    assert!(before.success, "{before:?}");

    // A mistyped Controller address, no admin ranges, and a new peer (the
    // stranger), pushed from the real Controller.
    let mistyped = config(
        "ams",
        vec![peer("fra", fra), peer("sjc", stranger)],
        Some(HostFirewall {
            controller_ips: vec!["10.77.0.99".parse().unwrap()],
            admin_cidrs: vec![],
            ssh_port: SSH,
        }),
    );
    let refused = ams
        .try_apply_config(&mistyped, Some(&session_from(controller, probe)))
        .unwrap();
    // The right addresses, but SSH on a port other than the one the session
    // came in on.
    let other_port = ams
        .try_apply_config(
            &config(
                "ams",
                vec![peer("fra", fra)],
                Some(HostFirewall {
                    ssh_port: 2222,
                    ..firewall(&lab)
                }),
            ),
            Some(&session_from(controller, probe)),
        )
        .unwrap();

    assert!(!refused.success, "{refused:?}");
    assert!(
        refused.stderr.contains("10.77.0.3") && refused.stderr.contains("SSH"),
        "the refusal names the pushing address and SSH: {refused:?}"
    );
    assert!(!other_port.success, "{other_port:?}");
    assert!(other_port.stderr.contains("22"), "{other_port:?}");
    // The previous rules (and peers) stay: the Controller still gets in,
    // the stranger still does not, and is not pinged either.
    assert_access(
        &lab,
        probe,
        &[
            (CONTROLLER, SSH, true),
            (STRANGER, PORT, false),
            (PEER, PORT, true),
        ],
    );
    // The STAMP port kept the refused config's predecessor too: open to
    // the peer the applied config listed, shut to the one it did not.
    assert!(
        stamp_answered(fra, probe),
        "the peer's STAMP Ping is dropped"
    );
    assert!(
        !stamp_answered(stranger, probe),
        "the refused config's new peer reaches the STAMP port"
    );
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        matches!(stranger_port.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "the refused config's new peer is pinged"
    );

    // Over IPv6 too: a session from the Controller's IPv6 address is not
    // let in by a firewall that lists only its IPv4 one.
    if let (Some(c6), Some(p6)) = (controller.addr6(), probe.addr6()) {
        let v4_only = config(
            "ams",
            vec![peer("fra", fra)],
            Some(HostFirewall {
                controller_ips: vec![controller.addr().into()],
                admin_cidrs: vec![],
                ssh_port: SSH,
            }),
        );
        let from_v6 = ams
            .try_apply_config(&v4_only, Some(&ssh_connection(c6.into(), p6.into(), SSH)))
            .unwrap();
        assert!(!from_v6.success, "{from_v6:?}");
        assert!(from_v6.stderr.contains(&c6.to_string()), "{from_v6:?}");
    }

    // Run locally (no SSH session), the same config is applied: nobody's
    // session is at stake.
    let local = ams.try_apply_config(&mistyped, None).unwrap();
    assert!(local.success, "{local:?}");
    assert_access(
        &lab,
        probe,
        &[(CONTROLLER, SSH, false), (STRANGER, PORT, true)],
    );
}

#[test]
fn peer_changes_update_the_rules_a_restart_restores_them_and_off_removes_them_leaving_other_tables_alone()
 {
    let lab = Lab::new(6).unwrap();
    let (probe, fra, lax, controller) = (
        lab.node(PROBE),
        lab.node(PEER),
        lab.node(OTHER_PROBE),
        lab.node(CONTROLLER),
    );
    let _ssh = listen(probe, SSH);
    // An operator's own table on the Probe, which the Agent must not touch.
    probe
        .nft_script(
            "table inet operator {\n\
               set blocked { type ipv4_addr; elements = { 192.0.2.1 } }\n\
               chain in { type filter hook input priority 10; policy accept; ip saddr @blocked drop; }\n\
             }\n",
        )
        .unwrap();
    let operator = || probe.nft(&["list", "table", "inet", "operator"]).unwrap();
    let operator_before = operator();
    let mut ams = Agent::start(probe).unwrap();
    let push = |peers: Vec<Peer>, firewall: Option<HostFirewall>| {
        let out = ams
            .try_apply_config(
                &config("ams", peers, firewall),
                Some(&session_from(controller, probe)),
            )
            .unwrap();
        assert!(out.success, "{out:?}");
    };

    push(vec![peer("fra", fra)], Some(firewall(&lab)));
    assert_access(
        &lab,
        probe,
        &[(PEER, PORT, true), (OTHER_PROBE, PORT, false)],
    );

    // lax joins and fra leaves.
    push(vec![peer("lax", lax)], Some(firewall(&lab)));
    assert_access(
        &lab,
        probe,
        &[(OTHER_PROBE, PORT, true), (PEER, PORT, false)],
    );
    assert_eq!(operator(), operator_before);

    // A reboot loses the rules; the Agent restores them when it starts.
    probe.nft_script("delete table inet pingmesh\n").unwrap();
    assert_access(&lab, probe, &[(PEER, PORT, true)]);
    ams.restart().unwrap();
    assert!(
        eventually(Duration::from_secs(10), || !gets_through(
            fra,
            SocketAddr::new(probe.addr().into(), PORT)
        )),
        "the restarted Agent did not restore its rules; log:\n{}",
        ams.log()
    );
    assert_access(
        &lab,
        probe,
        &[
            (OTHER_PROBE, PORT, true),
            (PEER, PORT, false),
            (CONTROLLER, SSH, true),
        ],
    );

    // Off: the Agent's table goes, and everything gets in again.
    let off = ams
        .try_apply_config(
            &config("ams", vec![peer("lax", lax)], None),
            Some(&session_from(controller, probe)),
        )
        .unwrap();
    assert!(off.success, "{off:?}");
    assert_access(
        &lab,
        probe,
        &[
            (PEER, PORT, true),
            (STRANGER, PORT, true),
            (STRANGER, SSH, true),
        ],
    );
    let tables = probe.nft(&["list", "tables"]).unwrap();
    assert!(!tables.contains("pingmesh"), "{tables}");
    assert_eq!(operator(), operator_before);
}
