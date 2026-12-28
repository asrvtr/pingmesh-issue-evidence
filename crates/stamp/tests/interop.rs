//! Criterion 4: our codec against the upstream implementation's own binary, as a live peer.
//!
//! Upstream's `stamp-suite` binary is run as an independent RFC 8762 implementation and the two
//! exchange real packets over loopback UDP, in both directions:
//!
//! * our encoder and decoder as the Session-Sender, upstream as the Session-Reflector, stateless
//!   and stateful;
//! * upstream as the Session-Sender, our decoder and reply assembler as the Session-Reflector.
//!
//! The sockets are the test's, not the crate's: the crate owns none. These tests need the
//! binary, so they are `#[ignore]`d in an ordinary `cargo test` and run by the `stamp-interop`
//! workflow (`.github/workflows/stamp-interop.yml`) with `STAMP_SUITE_BIN` set. To run them by
//! hand:
//!
//! ```text
//! cargo install stamp-suite --version =1.1.0 --locked --root /tmp/stamp-suite
//! STAMP_SUITE_BIN=/tmp/stamp-suite/bin/stamp-suite \
//!     cargo test --locked -p pingmesh-stamp --test interop -- --ignored
//! ```
//!
//! With the variable unset an ignored test fails rather than passes: skipping would look like
//! agreement.

use std::net::{SocketAddr, UdpSocket};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pingmesh_stamp::{
    ClockFormat, ErrorEstimate, PacketUnauthenticated, ReflectedPacketUnauthenticated,
    UNAUTH_BASE_SIZE, assemble_unauth_answer, unix_nanos, wire_timestamp,
};

const LOOPBACK: &str = "127.0.0.1";

fn upstream() -> String {
    std::env::var("STAMP_SUITE_BIN").expect(
        "STAMP_SUITE_BIN must name the upstream stamp-suite binary; see the header of tests/interop.rs",
    )
}

fn now() -> (i64, u32) {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    (d.as_secs() as i64, d.subsec_nanos())
}

fn now_nanos() -> i128 {
    let (secs, nanos) = now();
    i128::from(secs) * 1_000_000_000 + i128::from(nanos)
}

/// An unused UDP port. Another process could take it before the reflector does; loopback in a
/// test job makes that rare enough to retry rather than design around.
fn free_port() -> u16 {
    UdpSocket::bind((LOOPBACK, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Kills the upstream process on drop so a failed assertion leaves nothing listening.
struct Reflector(Child);

impl Drop for Reflector {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_upstream_reflector(port: u16, stateful: bool) -> Reflector {
    let mut cmd = Command::new(upstream());
    cmd.args(["--is-reflector", "--local-addr", LOOPBACK, "--local-port"])
        .arg(port.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if stateful {
        cmd.arg("--stateful-reflector");
    }
    Reflector(cmd.spawn().expect("start the upstream reflector"))
}

/// What our Session-Sender got back for one test packet.
struct Exchange {
    sent: PacketUnauthenticated,
    reply: ReflectedPacketUnauthenticated,
    reply_len: usize,
    t4: i128,
}

/// Sends one test packet built by our encoder and reads the reply with our decoder.
/// Returns `None` if nothing came back within `wait`.
fn probe(socket: &UdpSocket, sequence_number: u32, wait: Duration) -> Option<Exchange> {
    let (secs, nanos) = now();
    let sent = PacketUnauthenticated {
        sequence_number,
        timestamp: wire_timestamp(secs, nanos, ClockFormat::NTP),
        error_estimate: ErrorEstimate::unsynchronized().to_wire(),
        ssid: 0,
        mbz: [0; 28],
    };
    socket.send(&sent.to_bytes()).unwrap();
    socket.set_read_timeout(Some(wait)).unwrap();
    let mut buf = [0u8; 2048];
    let reply_len = socket.recv(&mut buf).ok()?;
    let t4 = now_nanos();
    // Strict: the upstream reflector must send a whole base packet.
    let reply = ReflectedPacketUnauthenticated::from_bytes(&buf[..reply_len])
        .expect("upstream's reply is a full base packet");
    Some(Exchange {
        sent,
        reply,
        reply_len,
        t4,
    })
}

/// T1 <= T2 <= T3 <= T4, each read with our timestamp decoder, on one host's clock.
fn assert_timestamps_ordered(x: &Exchange) {
    let at = |wire| unix_nanos(wire, ClockFormat::NTP, now().0).expect("a valid NTP timestamp");
    let slack = 2; // ns: NTP's 2^-32 s resolution
    let (t1, t2, t3) = (
        at(x.sent.timestamp),
        at(x.reply.receive_timestamp),
        at(x.reply.timestamp),
    );
    assert!(t1 <= t2 + slack, "T1 {t1} after T2 {t2}");
    assert!(t2 <= t3 + slack, "T2 {t2} after T3 {t3}");
    assert!(t3 <= x.t4 + slack, "T3 {t3} after T4 {}", x.t4);
    assert!(
        x.t4 - t1 < 5_000_000_000,
        "a loopback round trip took {} ns",
        x.t4 - t1
    );
}

fn sender_against_upstream_reflector(stateful: bool) {
    let port = free_port();
    let _reflector = start_upstream_reflector(port, stateful);
    let socket = UdpSocket::bind((LOOPBACK, 0)).unwrap();
    socket.connect((LOOPBACK, port)).unwrap();

    // The reflector takes a moment to bind; resend the first packet until it answers. A packet
    // that was not answered was not received, so it does not advance a stateful counter.
    const FIRST_SEQUENCE: u32 = 1000;
    // Before it binds, the connected socket reads ICMP "port unreachable" as an instant error, so
    // pause between attempts rather than rely on the read timeout.
    let first = (0..100)
        .find_map(|_| {
            probe(&socket, FIRST_SEQUENCE, Duration::from_millis(100)).or_else(|| {
                std::thread::sleep(Duration::from_millis(100));
                None
            })
        })
        .expect("the upstream reflector answered within 20 s");
    let mut exchanges = vec![first];
    for i in 1..10 {
        let x = probe(&socket, FIRST_SEQUENCE + i, Duration::from_secs(2))
            .unwrap_or_else(|| panic!("probe {i} got no reply from the upstream reflector"));
        exchanges.push(x);
    }

    for (i, x) in exchanges.iter().enumerate() {
        let i = i as u32;
        // Whatever the mode, the sender's own sequence number and T1 come back untouched.
        assert_eq!(x.reply.sess_sender_seq_number, FIRST_SEQUENCE + i);
        assert_eq!(x.reply.sess_sender_timestamp, x.sent.timestamp);
        assert_eq!(x.reply.sess_sender_err_estimate, x.sent.error_estimate);
        assert_eq!(x.reply_len, UNAUTH_BASE_SIZE, "symmetric size");
        assert_timestamps_ordered(x);
    }
    let reflector_seqs: Vec<u32> = exchanges.iter().map(|x| x.reply.sequence_number).collect();
    if stateful {
        // The reflector's own counter: consecutive, and not the sender's numbers.
        let base = reflector_seqs[0];
        assert!(
            base < FIRST_SEQUENCE,
            "stateful reflector echoed the sender: {reflector_seqs:?}"
        );
        let want: Vec<u32> = (base..base + 10).collect();
        assert_eq!(reflector_seqs, want);
    } else {
        let want: Vec<u32> = (FIRST_SEQUENCE..FIRST_SEQUENCE + 10).collect();
        assert_eq!(
            reflector_seqs, want,
            "stateless reflector must echo the sender's number"
        );
    }
}

#[test]
#[ignore = "needs the upstream binary: run by the stamp-interop job with STAMP_SUITE_BIN set"]
fn our_sender_against_upstreams_stateless_reflector() {
    sender_against_upstream_reflector(false);
}

#[test]
#[ignore = "needs the upstream binary: run by the stamp-interop job with STAMP_SUITE_BIN set"]
fn our_sender_against_upstreams_stateful_reflector() {
    sender_against_upstream_reflector(true);
}

/// Our Session-Reflector: decode each test packet, assemble a reply, send it back.
/// Returns how many packets it answered once `done` says upstream has finished.
fn reflect_until_exit(socket: &UdpSocket, sender: &mut Child, stateful: bool) -> u32 {
    /// Deliberately not 64: proves this stand-in reflector writes the TTL it
    /// was given rather than a codec default, and cannot mask an Agent echo
    /// regression with an accidental 64.
    const REFLECTOR_TTL: u8 = 57;
    socket
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let mut buf = [0u8; 65535];
    let mut counter = 0u32;
    let mut answered = 0u32;
    loop {
        match socket.recv_from(&mut buf) {
            Ok((len, from)) => {
                let rcvt = wire_timestamp(now().0, now().1, ClockFormat::NTP);
                // Lenient, as RFC 8762 §4.6 asks of a reflector; octets past the base are ignored.
                let request = PacketUnauthenticated::from_bytes_lenient(&buf[..len]);
                let seq = stateful.then(|| {
                    counter += 1;
                    counter - 1
                });
                let reply = assemble_unauth_answer(
                    &request,
                    ClockFormat::NTP,
                    rcvt,
                    REFLECTOR_TTL,
                    ErrorEstimate::unsynchronized().to_wire(),
                    seq,
                );
                assert_eq!(reply.sess_sender_ttl, REFLECTOR_TTL);
                socket.send_to(&reply.to_bytes(), from).unwrap();
                answered += 1;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                if sender.try_wait().unwrap().is_some() {
                    return answered;
                }
            }
            Err(e) => panic!("recv: {e}"),
        }
    }
}

fn upstream_sender_against_our_reflector(stateful: bool) {
    const COUNT: u32 = 8;
    let socket = UdpSocket::bind((LOOPBACK, 0)).unwrap();
    let SocketAddr::V4(addr) = socket.local_addr().unwrap() else {
        unreachable!()
    };
    let mut child = Command::new(upstream())
        .args(["--remote-addr", LOOPBACK, "--remote-port"])
        .arg(addr.port().to_string())
        .args([
            "--count",
            &COUNT.to_string(),
            "--send-delay",
            "50",
            "--timeout",
            "2",
        ])
        .args(["--output-format", "json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the upstream sender");
    let answered = reflect_until_exit(&socket, &mut child, stateful);
    let Output { status, stdout, .. } = child.wait_with_output().unwrap();
    assert!(status.success(), "upstream sender exited with {status}");
    assert_eq!(answered, COUNT, "upstream sent {COUNT} packets");

    // Its summary is what it made of our replies. Any disagreement over the wire format shows
    // up as a lost, mismatched or unknown reply.
    let text = String::from_utf8(stdout).unwrap();
    let summary: serde_json::Value = text
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v["type"] == "summary")
        .unwrap_or_else(|| panic!("no summary in upstream's output:\n{text}"));
    // The full summary is several KB; show only what decides the verdict.
    let brief = format!(
        "sent {} received {} lost {} mismatched {} unknown {} duplicate {} reordered {} owd samples {}",
        summary["packets_sent"],
        summary["packets_received"],
        summary["packets_lost"],
        summary["measurements"]["mismatched_replies"],
        summary["measurements"]["unknown_replies"],
        summary["measurements"]["duplicate_replies"],
        summary["measurements"]["reordered_replies"],
        summary["owd"]["samples"],
    );
    let n = |key: &str| {
        summary[key]
            .as_u64()
            .unwrap_or_else(|| panic!("no {key} in {brief}"))
    };
    assert_eq!(n("packets_sent"), u64::from(COUNT));
    assert_eq!(n("packets_received"), u64::from(COUNT), "{brief}");
    assert_eq!(n("packets_lost"), 0, "{brief}");
    let m = &summary["measurements"];
    for key in [
        "mismatched_replies",
        "unknown_replies",
        "duplicate_replies",
        "reordered_replies",
    ] {
        assert_eq!(m[key].as_u64(), Some(0), "{key}: {brief}");
    }
    // It read both of our timestamps: a one-way delay per direction for every packet.
    assert_eq!(
        summary["owd"]["samples"].as_u64(),
        Some(u64::from(COUNT)),
        "{brief}"
    );
    if stateful {
        assert_eq!(
            m["last_reflector_sequence"].as_u64(),
            Some(u64::from(COUNT) - 1),
            "{brief}"
        );
    }
}

#[test]
#[ignore = "needs the upstream binary: run by the stamp-interop job with STAMP_SUITE_BIN set"]
fn upstreams_sender_against_our_stateless_reflector() {
    upstream_sender_against_our_reflector(false);
}

#[test]
#[ignore = "needs the upstream binary: run by the stamp-interop job with STAMP_SUITE_BIN set"]
fn upstreams_sender_against_our_stateful_reflector() {
    upstream_sender_against_our_reflector(true);
}
