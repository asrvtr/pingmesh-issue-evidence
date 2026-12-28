//! A stand-in STAMP Session-Reflector: a test-only UDP reflector that
//! answers a Session-Sender's test packets with timestamps the test chooses.
//!
//! It exists so the Agent's Session-Sender can be driven before any Agent
//! reflects (ticket 27), and so a test can make the far end's handling time
//! whatever it needs. The headline it proves is that a corrected round-trip
//! time drops that handling time: hold each packet for an interval, report
//! that interval honestly in T2 and T3, and the round-trip time the Probe
//! reports does not move. Hold it just the same and [`Reports::NoHandling`]
//! instead, and the whole interval lands in the reported figure.
//!
//! It is not an Agent's reflector: it answers anyone, keeps no cap on its
//! state and lives for the test. Everything on the wire is the vendored
//! codec's, so what it sends is what an Agent will have to read.

use std::collections::HashMap;
use std::io;
use std::mem::size_of;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pingmesh_stamp::{
    ClockFormat, ErrorEstimate, PacketUnauthenticated, ReflectedPacketUnauthenticated,
    UNAUTH_BASE_SIZE, assemble_unauth_answer, wire_timestamp,
};

use crate::Node;

/// The clock format this reflector stamps in. The Agent reads the format
/// from the Error Estimate it is sent, so this is the reflector's choice.
const CLOCK: ClockFormat = ClockFormat::NTP;

/// What a reply says about the time the reflector held the packet, i.e.
/// what it puts in T2 (received) and T3 (sent back).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reports {
    /// The truth: T2 is when the packet really arrived and T3 is when the
    /// answer really goes out, so T3 - T2 is [`Answers::hold`].
    Truthfully,
    /// T3 = T2: the answer claims it was turned round instantly, however
    /// long it was really held. A Session-Sender then has nothing to
    /// subtract, so the hold shows up in full in the round-trip time —
    /// which is what TCP, ICMP and Payload Pings can only ever report.
    NoHandling,
    /// T3 - T2 is exactly this, whatever the real hold was.
    Exactly(Duration),
}

/// How a [`Reflector`] answers.
#[derive(Clone, Copy, Debug)]
pub struct Answers {
    /// Time between receiving a test packet and sending its answer: the
    /// far end's handling time, as it really is on the wire.
    pub hold: Duration,
    /// What the answer says that handling time was.
    pub reports: Reports,
    /// Stateful (RFC 8762 §4.3, ADR-0013): the answer carries the
    /// reflector's own count of the packets it has reflected **on that
    /// session** in place of the sender's sequence number, as a Probe's
    /// own Session-Reflector does. False echoes the sender's.
    pub stateful: bool,
    /// Time a test packet is held before the reflector so much as looks
    /// at the clock for T2: delay on the way out, as the sender's
    /// timestamps will see it, added to the Forward path (ticket 29).
    pub forward_delay: Duration,
    /// Time an answer is held after T3 is stamped and before it is sent:
    /// delay on the way back, added to the Reverse path (ticket 29).
    pub reverse_delay: Duration,
    /// How far this reflector's clock is ahead of the sender's, in
    /// nanoseconds (negative: behind). Every timestamp it writes carries
    /// it, so Forward reads `forward path + offset` and Reverse reads
    /// `reverse path - offset`, which is the whole difficulty of one-way
    /// delay (ADR-0015). Their sum does not move.
    pub clock_offset_ns: i64,
    /// The TTL/Hop Limit stamped into replies. This stand-in is not the
    /// Agent's Session-Reflector (which echoes the request's TTL and is
    /// tested separately); the fixed default is 64 so a caller cannot
    /// mistake it for an echo test. Set it when a test needs a non-64 reply.
    pub ttl: u8,
}

impl Default for Answers {
    /// Answers at once, truthfully, statefully as ADR-0013 requires, on a
    /// clock that agrees with the sender's.
    fn default() -> Answers {
        Answers {
            hold: Duration::ZERO,
            reports: Reports::Truthfully,
            stateful: true,
            forward_delay: Duration::ZERO,
            reverse_delay: Duration::ZERO,
            clock_offset_ns: 0,
            ttl: 64,
        }
    }
}

impl Answers {
    /// Answers after holding each packet for `hold`, and says so.
    pub fn holding(hold: Duration) -> Answers {
        Answers {
            hold,
            ..Answers::default()
        }
    }

    /// Answers after holding each packet for `hold` without admitting to
    /// any handling time at all.
    pub fn holding_silently(hold: Duration) -> Answers {
        Answers {
            hold,
            reports: Reports::NoHandling,
            ..Answers::default()
        }
    }

    /// These answers, with the Forward path `delay` longer.
    pub fn with_forward_delay(self, delay: Duration) -> Answers {
        Answers {
            forward_delay: delay,
            ..self
        }
    }

    /// These answers, with the Reverse path `delay` longer.
    pub fn with_reverse_delay(self, delay: Duration) -> Answers {
        Answers {
            reverse_delay: delay,
            ..self
        }
    }

    /// These answers, from a clock `offset_ns` nanoseconds ahead of the
    /// sender's (negative: behind).
    pub fn with_clock_offset_ns(self, offset_ns: i64) -> Answers {
        Answers {
            clock_offset_ns: offset_ns,
            ..self
        }
    }
}

/// One test packet as the reflector saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seen {
    /// Where it came from: the Probe's address and its STAMP source port.
    pub from: SocketAddr,
    /// Unix seconds at which it arrived, so a test can tell which Window
    /// it belongs to.
    pub at: i64,
    /// The sender's sequence number.
    pub sequence_number: u32,
}

/// A stand-in Session-Reflector listening in a [`Node`]. It answers until
/// it is dropped.
pub struct Reflector {
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<Seen>>>,
    /// How it answers now: [`Reflector::set_answers`] changes it between
    /// one packet and the next.
    answers: Arc<Mutex<Answers>>,
    local: SocketAddr,
}

impl Reflector {
    /// Listens on `node`'s IPv4 address at `port`.
    pub fn start(node: &Node, port: u16, answers: Answers) -> io::Result<Reflector> {
        Reflector::start_at(node.udp_socket(port)?, answers)
    }

    /// Listens on `node`'s IPv6 address at `port`. Fails if the node has
    /// none (the kernel has no IPv6).
    pub fn start_v6(node: &Node, port: u16, answers: Answers) -> io::Result<Reflector> {
        let addr6 = node
            .addr6()
            .ok_or_else(|| io::Error::other(format!("{} has no IPv6 address", node.name())))?;
        Reflector::start_at(node.udp_socket_at((addr6, port).into())?, answers)
    }

    /// Listens on an already-open socket (e.g. one bound in a node by hand).
    pub fn start_at(socket: UdpSocket, answers: Answers) -> io::Result<Reflector> {
        let local = socket.local_addr()?;
        socket.set_read_timeout(Some(Duration::from_millis(50)))?;
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let answers = Arc::new(Mutex::new(answers));
        let (stop2, seen2, answers2) = (stop.clone(), seen.clone(), answers.clone());
        std::thread::spawn(move || reflect_until_stopped(&socket, &stop2, &seen2, &answers2));
        Ok(Reflector {
            stop,
            seen,
            answers,
            local,
        })
    }

    /// The address it is listening on.
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// How it answers.
    pub fn answers(&self) -> Answers {
        *self.answers.lock().unwrap()
    }

    /// Changes how it answers from the next packet on: a delay that
    /// appears on one path in the middle of a test (ticket 29).
    pub fn set_answers(&self, answers: Answers) {
        *self.answers.lock().unwrap() = answers;
    }

    /// Every test packet it has seen, in arrival order.
    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// How many test packets it has seen.
    pub fn total(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    /// Waits until at least `n` test packets have arrived; false on timeout.
    pub fn wait_for_pings(&self, n: usize, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while self.total() < n {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    /// The source ports it was reached from, one entry per Window
    /// (one-minute, as the export's Windows are), oldest first: a test can
    /// check that a Window's Pings are one session and the next Window's
    /// are another.
    pub fn source_ports_by_window(&self) -> Vec<(i64, Vec<u16>)> {
        let mut by_window: Vec<(i64, Vec<u16>)> = Vec::new();
        for s in self.seen() {
            let window = s.at.div_euclid(60) * 60;
            match by_window.last_mut() {
                Some((w, ports)) if *w == window => ports.push(s.from.port()),
                _ => by_window.push((window, vec![s.from.port()])),
            }
        }
        by_window
    }
}

impl Drop for Reflector {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn reflect_until_stopped(
    socket: &UdpSocket,
    stop: &AtomicBool,
    seen: &Mutex<Vec<Seen>>,
    answers: &Mutex<Answers>,
) {
    // Per session, as a Probe's own Session-Reflector counts: without
    // RFC 8972 TLVs the session is the 5-tuple, so the peer's address and
    // port are the key (ADR-0013). A reflector counting every sender
    // together would hand a Session-Sender a count that is not about its
    // own Pings, and the loss direction read off it would be nonsense.
    let mut reflected: HashMap<SocketAddr, u32> = HashMap::new();
    let mut buf = [0u8; 2048];
    while !stop.load(Ordering::Relaxed) {
        let (n, from) = match socket.recv_from(&mut buf) {
            Ok(got) => got,
            // The read timeout, so that `stop` is noticed; or an ICMP error
            // left by an earlier answer to a sender that has gone.
            Err(_) => continue,
        };
        let answers = *answers.lock().unwrap();
        // The Forward path's extra delay: the packet has not arrived, as
        // far as any timestamp here is concerned, until it is over.
        if !answers.forward_delay.is_zero() {
            std::thread::sleep(answers.forward_delay);
        }
        let (t2_secs, t2_nanos) = unix_now();
        // RFC 8762 §4.6: read what arrives, however short.
        let packet = PacketUnauthenticated::from_bytes_lenient(&buf[..n]);
        seen.lock().unwrap().push(Seen {
            from,
            at: t2_secs,
            sequence_number: packet.sequence_number,
        });
        if !answers.hold.is_zero() {
            std::thread::sleep(answers.hold);
        }
        let t2_ns = unix_ns(t2_secs, t2_nanos);
        let offset = i128::from(answers.clock_offset_ns);
        let receive_timestamp = wire_ns(t2_ns + offset);
        let counted = reflected.entry(from).or_insert(0);
        let reflector_seq = answers.stateful.then_some(*counted);
        let mut reply = assemble_unauth_answer(
            &packet,
            CLOCK,
            receive_timestamp,
            answers.ttl,
            ErrorEstimate::unsynchronized_with_format(CLOCK).to_wire(),
            reflector_seq,
        );
        // `assemble_unauth_answer` reads the system clock for T3; say what
        // this reflector was told to say instead.
        let (t3_secs, t3_nanos) = unix_now();
        reply.timestamp =
            reply_timestamp(answers.reports, t2_ns, unix_ns(t3_secs, t3_nanos), offset);
        // The Reverse path's extra delay: T3 is already stamped.
        if !answers.reverse_delay.is_zero() {
            std::thread::sleep(answers.reverse_delay);
        }
        if socket.send_to(&reply.to_bytes(), from).is_ok() {
            *counted = counted.wrapping_add(1);
        }
    }
}

// The sender attribution model is the production one from
// `pingmesh-export`, shared with the Agent so the black-box suite cannot
// drift from what the Agent actually records.
pub use pingmesh_export::{Attributor, ReflectedCount, Settled};

/// A stand-in Session-Sender: one UDP socket in a [`Node`], for the tests
/// that must drive a real Agent's Session-Reflector by hand — to choose the
/// source port a session comes from, the size of the packet, or to send one
/// Ping at a moment of the test's choosing (while the Agent is failed
/// closed, say). The Agent's own Session-Sender is the thing under test
/// elsewhere; this one is deliberately dumb.
pub struct Pinger {
    socket: UdpSocket,
    next_sequence_number: u32,
}

/// A UDP socket in `node` bound to its own address of the peer's family,
/// so a Pinger can send into either Mesh.
fn bind_for(node: &Node, peer: SocketAddr, port: u16) -> io::Result<UdpSocket> {
    match peer {
        SocketAddr::V4(_) => node.udp_socket(port),
        SocketAddr::V6(_) => {
            let addr6 = node
                .addr6()
                .ok_or_else(|| io::Error::other(format!("{} has no IPv6 address", node.name())))?;
            node.udp_socket_at(SocketAddr::new(IpAddr::V6(addr6), port))
        }
    }
}

impl Pinger {
    /// A sender to `peer` from an ephemeral source port in `node`.
    pub fn open(node: &Node, peer: SocketAddr) -> io::Result<Pinger> {
        Pinger::connect(bind_for(node, peer, 0)?, peer)
    }

    /// A sender to `peer` from `source_port` in `node`: the 5-tuple, and so
    /// the STAMP session, is the test's to choose and to come back to.
    pub fn open_from(node: &Node, source_port: u16, peer: SocketAddr) -> io::Result<Pinger> {
        Pinger::connect(bind_for(node, peer, source_port)?, peer)
    }

    fn connect(socket: UdpSocket, peer: SocketAddr) -> io::Result<Pinger> {
        socket.connect(peer)?;
        Ok(Pinger {
            socket,
            next_sequence_number: 0,
        })
    }

    /// The source port this sender's Pings go from.
    pub fn source_port(&self) -> u16 {
        self.socket.local_addr().expect("bound").port()
    }

    /// Sets the TTL (IPv4) or Hop Limit (IPv6) this sender's Pings leave
    /// with, so a test can choose a value a real Session-Reflector must
    /// echo back rather than the kernel's default 64.
    pub fn set_ttl(&self, ttl: u8) -> io::Result<()> {
        let peer = self.socket.peer_addr()?;
        let (level, option) = match peer {
            SocketAddr::V4(_) => (libc::IPPROTO_IP, libc::IP_TTL),
            SocketAddr::V6(_) => (libc::IPPROTO_IPV6, libc::IPV6_UNICAST_HOPS),
        };
        let value = libc::c_int::from(ttl);
        let rc = unsafe {
            libc::setsockopt(
                self.socket.as_raw_fd(),
                level,
                option,
                (&value as *const libc::c_int).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Uses up a sequence number without sending anything: a Ping the
    /// sender counted and the far end never saw.
    ///
    /// It is how a test constructs Forward loss deliberately, rather than
    /// hoping an impairment drops the Ping it wanted dropped — the far
    /// Session-Reflector's count simply never moves for it. Sending the
    /// Ping and throwing its answer away is the Reverse case, and needs
    /// nothing here.
    pub fn skip(&mut self) -> u32 {
        let skipped = self.next_sequence_number;
        self.next_sequence_number = self.next_sequence_number.wrapping_add(1);
        skipped
    }

    /// The sequence number the next Ping will carry.
    pub fn next_sequence_number(&self) -> u32 {
        self.next_sequence_number
    }

    /// Sends one test packet and waits `within` for its answer: how many
    /// octets came back and what they decode to, or None if nothing came.
    pub fn ping(
        &mut self,
        within: Duration,
    ) -> io::Result<Option<(usize, ReflectedPacketUnauthenticated)>> {
        self.ping_sized(UNAUTH_BASE_SIZE, within)
    }

    /// Like [`Pinger::ping`], with a test packet of exactly `bytes` octets:
    /// zero-padded past the base packet, truncated below it. This is how a
    /// test checks that an answer is never longer than what prompted it.
    pub fn ping_sized(
        &mut self,
        bytes: usize,
        within: Duration,
    ) -> io::Result<Option<(usize, ReflectedPacketUnauthenticated)>> {
        let (secs, nanos) = unix_now();
        let sent = PacketUnauthenticated {
            sequence_number: self.next_sequence_number,
            timestamp: wire_timestamp(secs, nanos, CLOCK),
            ssid: 0,
            error_estimate: ErrorEstimate::unsynchronized_with_format(CLOCK).to_wire(),
            mbz: [0; 28],
        };
        self.next_sequence_number = self.next_sequence_number.wrapping_add(1);
        let mut out = vec![0u8; bytes];
        let base = sent.to_bytes();
        let copied = bytes.min(base.len());
        out[..copied].copy_from_slice(&base[..copied]);
        self.socket.send(&out)?;
        let mut buf = [0u8; 4096];
        let deadline = Instant::now() + within;
        let n = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            self.socket.set_read_timeout(Some(left))?;
            match self.socket.recv(&mut buf) {
                Ok(n) => break n,
                // Not an answer and not a timeout: a signal cut the wait
                // short. A test process starts a great many children, so
                // its threads see SIGCHLD often, and the longer the wait
                // the likelier it is to be interrupted. Waiting out what is
                // left keeps "nothing came back" meaning what it says.
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e),
            }
        };
        let reply =
            ReflectedPacketUnauthenticated::from_bytes_lenient(&buf[..n.min(UNAUTH_BASE_SIZE)]);
        Ok(Some((n, reply)))
    }
}

/// T3 for a packet received at `t2_ns` (Unix nanoseconds, the reflector's
/// clock before any offset), given what the reflector reports. `now_ns` is
/// the moment the answer is really stamped, and `offset_ns` is how far the
/// reflector's clock is ahead of the sender's, which every timestamp it
/// writes carries.
fn reply_timestamp(reports: Reports, t2_ns: i128, now_ns: i128, offset_ns: i128) -> u64 {
    wire_ns(
        offset_ns
            + match reports {
                Reports::Truthfully => now_ns,
                Reports::NoHandling => t2_ns,
                Reports::Exactly(handling) => t2_ns + i128::from(handling.as_nanos() as i64),
            },
    )
}

/// Unix nanoseconds from seconds and nanoseconds.
fn unix_ns(secs: i64, nanos: u32) -> i128 {
    i128::from(secs) * 1_000_000_000 + i128::from(nanos)
}

/// A wire timestamp, in the format this reflector stamps in, for a time
/// in Unix nanoseconds.
fn wire_ns(ns: i128) -> u64 {
    wire_timestamp(
        ns.div_euclid(1_000_000_000) as i64,
        ns.rem_euclid(1_000_000_000) as u32,
        CLOCK,
    )
}

fn unix_now() -> (i64, u32) {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    (d.as_secs() as i64, d.subsec_nanos())
}
