//! Regression for the SGP STAMP timeout: a chronyc that cannot finish its
//! DNS lookup must not stall the Agent's single-threaded runtime or its
//! STAMP Session-Reflector. Driven through the real Agent and network.

use std::net::SocketAddr;
use std::time::Duration;

use pingmesh_export::{AgentConfig, Peer};
use pingmesh_testkit::Lab;
use pingmesh_testkit::agent::{Agent, RunOptions};
use pingmesh_testkit::stamp::Pinger;

const PORT: u16 = 7070;
const UDP_PORT: u16 = 7071;

fn peer(metro: &str, node: &pingmesh_testkit::Node) -> Peer {
    Peer {
        metro: metro.into(),
        ipv4: Some(node.addr()),
        ipv6: None,
    }
}

/// The fake also records its arguments, proving that chrony is asked for no
/// name resolution rather than merely being fast by accident.
#[test]
fn a_slow_chronyc_does_not_stall_stamp_replies() {
    let chronyc_dir = tempfile::Builder::new()
        .prefix("pingmesh-chronyc-")
        .tempdir()
        .unwrap();
    let chronyc = chronyc_dir.path().join("chronyc");
    let arguments = chronyc_dir.path().join("arguments");
    std::fs::write(
        &chronyc,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'; sleep 10\n",
            arguments.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&chronyc, std::fs::Permissions::from_mode(0o755)).unwrap();

    let lab = Lab::new(2).unwrap();
    let (probe, far) = (lab.node(0), lab.node(1));
    let path = std::env::var("PATH").unwrap_or_default();
    let agent = Agent::start_with(
        probe,
        RunOptions {
            environment: vec![(
                "PATH".into(),
                format!("{}:{path}", chronyc_dir.path().display()),
            )],
            ..Default::default()
        },
    )
    .unwrap();
    agent
        .apply_config(&AgentConfig {
            metro: "ams".into(),
            tcp_port: PORT,
            udp_port: UDP_PORT,
            peers: vec![peer("fra", far)],
            limits: Default::default(),
            firewall: None,
            early_traces: None,
        })
        .unwrap();
    let mut pinger = Pinger::open(far, SocketAddr::from((probe.addr(), UDP_PORT))).unwrap();

    // Once the health sampler really invokes the fake, require replies
    // during that invocation rather than assuming a particular minute phase.
    let started = std::time::Instant::now();
    while !arguments.exists() {
        assert!(started.elapsed() < Duration::from_secs(75));
        match pinger.ping(Duration::from_millis(200)) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => std::panic::panic_any(e),
        }
    }
    for _ in 0..3 {
        let answer = pinger.ping(Duration::from_millis(900)).unwrap();
        assert!(answer.is_some(), "chronyc stalled the STAMP reflector");
    }
    drop(agent);
    assert!(
        std::fs::read_to_string(arguments)
            .unwrap_or_default()
            .split_whitespace()
            .any(|arg| arg == "-n"),
        "chronyc was not told to suppress reverse DNS lookup"
    );
}
