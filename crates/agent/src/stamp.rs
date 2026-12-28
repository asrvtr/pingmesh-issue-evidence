//! STAMP Pings (RFC 8762): the Agent's Session-Sender and Session-Reflector.
//!
//! Every Probe plays both parts. [`Session`] sends Pings to a peer and
//! reports what came back; [`answer_stamp_pings`] answers the Pings the
//! peers send here. The two together are what closes the Mesh: no Probe
//! needs anything but another Probe to be measured by.
//!
//! One Ping is one UDP test packet and the Session-Reflector's answer to
//! it. It carries four timestamps — T1 sent here, T2 received there, T3
//! sent back there, T4 received here — so the round-trip time this reports
//! is **corrected**: `(T4 - T1) - (T3 - T2)`. The far Probe's own handling
//! time is taken out, which is the whole reason STAMP is here and the one
//! thing TCP, ICMP and Payload Pings cannot do (ADR-0013).
//!
//! `T4 - T1` is read from the monotonic clock, so a step of the wall clock
//! mid-flight cannot turn into a round-trip time; `T3 - T2` can only be
//! read off the wire, where it is the far end's own clock measuring its own
//! interval, which a step there would spoil in the same way it spoils the
//! far end's other numbers.
//!
//! A [`Session`] is one UDP socket, and it is what makes the Ping's 5-tuple
//! — the session identity, there being no Session ID without RFC 8972 TLVs.
//! It lasts exactly one Window: within a Window every Ping goes from the
//! same source port, so the Pings of one Window take one path over ECMP and
//! can be compared; the next Window gets a new socket, so successive
//! Windows spread over the paths the way TCP Pings do.
//!
//! The Session-Reflector is **stateful** (ADR-0013): it keeps a [`Sessions`]
//! count of the Pings it has reflected on each session and answers with
//! that, rather than echoing the sender's sequence number. Only that form
//! can later tell a Ping lost on the way out from one lost on the way back,
//! which is the thing STAMP is here for. Its state is capped
//! ([`MAX_STAMP_SESSIONS`]) and idle sessions are released, and a reply is
//! never longer than the Ping that prompted it ([`same_length_as`]), so no
//! sender can grow a Probe's memory or use it to amplify traffic.
//!
//! The packets themselves are the vendored codec's ([`pingmesh_stamp`],
//! ADR-0014); nothing here writes bytes by hand, and nothing there owns a
//! socket.

use std::collections::HashMap;
use std::io;
use std::mem::size_of;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::{AsRawFd, RawFd};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(test)]
use pingmesh_export::LossDirection;
use pingmesh_export::LostCause;
use pingmesh_stamp::{
    ClockFormat, ErrorEstimate, PacketUnauthenticated, ReflectedPacketUnauthenticated,
    UNAUTH_BASE_SIZE, assemble_unauth_answer, unix_nanos, wire_timestamp,
};
use socket2::SockAddrStorage;
use tokio::io::Interest;
use tokio::net::UdpSocket;
use tokio::time::Instant;

use crate::tcp::{Outcome, cause_of};

/// The clock format this Session-Sender stamps T1 in. The Session-Reflector
/// answers in whichever format it likes and says which in its Error
/// Estimate, so [`corrected_rtt`] reads T2 and T3 in that one, not this.
const CLOCK: ClockFormat = ClockFormat::NTP;

/// Shortest answer a Session-Reflector may send: RFC 8762 §4.6, a
/// TWAMP-Light reflector's 41 octets against our 44. Anything shorter is
/// not a reply and is read no further.
const SHORTEST_REPLY: usize = 41;

/// One STAMP session with one peer: the UDP socket its Pings go from, and
/// where its sequence numbers have got to.
///
/// The socket is connected to the peer, so the kernel picks this Probe's
/// source address, delivers only that peer's answers, and reports an ICMP
/// error (a closed STAMP port, an unreachable host) as an error on this
/// socket rather than silently.
pub struct Session {
    socket: UdpSocket,
    next_sequence_number: u32,
    /// Which direction this session's lost Pings went missing in, from the
    /// far Probe's reflected count (ticket 28).
    attributor: Attributor,
}

impl Session {
    /// Opens a session to `peer` from a fresh ephemeral source port. Err if
    /// no socket could be set up, so no Ping was sent.
    pub async fn open(peer: SocketAddr) -> io::Result<Session> {
        let any: IpAddr = match peer {
            SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
            SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
        };
        let socket = UdpSocket::bind(SocketAddr::new(any, 0)).await?;
        socket.connect(peer).await?;
        Ok(Session {
            socket,
            next_sequence_number: 0,
            attributor: Attributor::new(),
        })
    }

    /// The source port this session's Pings go from: the flow they share,
    /// for the length of one Window.
    pub fn source_port(&self) -> Option<u16> {
        let port = self.socket.local_addr().ok()?.port();
        (port != 0).then_some(port)
    }

    /// Sends one STAMP Ping and waits up to `timeout` for its answer.
    ///
    /// Returns the corrected round-trip time (None if unanswered within
    /// `timeout`), the source port and why it was lost, together with what
    /// the far Probe's reflected count says about this session's earlier
    /// losses (see [`Attributor`]).
    pub async fn ping(&mut self, timeout: Duration) -> StampPing {
        let port = self.source_port();
        let sequence_number = self.next_sequence_number;
        self.next_sequence_number = self.next_sequence_number.wrapping_add(1);
        let (secs, nanos) = unix_now_parts();
        let t1_unix_ns = i128::from(secs) * 1_000_000_000 + i128::from(nanos);
        let sent = PacketUnauthenticated {
            sequence_number,
            timestamp: wire_timestamp(secs, nanos, CLOCK),
            // No RFC 8972 TLVs, so no Session-Sender Identifier: the
            // session is the 5-tuple (ADR-0013).
            ssid: 0,
            error_estimate: ErrorEstimate::unsynchronized_with_format(CLOCK).to_wire(),
            mbz: [0; 28],
        };
        let t1 = Instant::now();
        if let Err(e) = self.socket.send(&sent.to_bytes()).await {
            // A connected UDP socket reports here the ICMP error an earlier
            // packet drew, e.g. a peer whose STAMP port is shut.
            return self.lost(sequence_number, port, cause_of(&e), Vec::new());
        }
        let deadline = t1 + timeout;
        let mut buf = [0u8; 2048];
        // Corrections or settlements discovered while waiting for this
        // Ping's own answer (a late reply can name an earlier Ping of this
        // session). They are handed back with this Ping's result.
        let mut settled = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let received = match tokio::time::timeout(left, self.socket.recv(&mut buf)).await {
                Ok(Ok(n)) => n,
                Ok(Err(e)) => {
                    return self.lost(sequence_number, port, cause_of(&e), settled);
                }
                Err(_elapsed) => {
                    return self.lost(sequence_number, port, LostCause::Timeout, settled);
                }
            };
            let t4 = Instant::now();
            if received < SHORTEST_REPLY {
                continue;
            }
            // RFC 8762 §4.6: a shorter reply than ours is zero-filled, and
            // anything after the base packet is not interpreted.
            let reply = ReflectedPacketUnauthenticated::from_bytes_lenient(
                &buf[..received.min(UNAUTH_BASE_SIZE)],
            );
            // An answer to an earlier Ping of this session can still be in
            // flight: the one this Ping is waiting for echoes its sequence
            // number and its T1.
            if reply.sess_sender_seq_number != sent.sequence_number
                || reply.sess_sender_timestamp != sent.timestamp
            {
                // A stale reply for a Ping that timed out is not a guess:
                // the far Probe reflected it and its answer came back
                // late, so its direction cannot be blamed on Reverse loss
                // by the next count. Tell the Attributor.
                if let Some(correction) = self
                    .attributor
                    .late(reply.sess_sender_seq_number)
                {
                    settled.push(correction);
                }
                continue;
            }
            // The answer's own sequence number is the far Probe's count
            // of the Pings it has reflected on this session, not an echo
            // of ours: a stateful Session-Reflector (ADR-0013).
            settled.extend(
                self.attributor
                    .answered(sequence_number, reply.sequence_number),
            );
            return StampPing {
                outcome: (Some(corrected_rtt(t4 - t1, &reply)), port, None),
                sequence_number,
                reflected: self.attributor.reflected(),
                settled,
                one_way: one_way(t1_unix_ns, t4 - t1, &reply),
            };
        }
    }

    /// This Ping was not answered: one for the [`Attributor`] to settle
    /// when an answer next comes back, or never.
    fn lost(
        &mut self,
        sequence_number: u32,
        port: Option<u16>,
        cause: LostCause,
        settled: Vec<Settled>,
    ) -> StampPing {
        self.attributor.lost(sequence_number);
        StampPing {
            outcome: (None, port, Some(cause)),
            sequence_number,
            reflected: self.attributor.reflected(),
            settled,
            one_way: None,
        }
    }
}

/// What one STAMP Ping gave back.
pub struct StampPing {
    /// The round-trip time, source port and lost cause: the same triple
    /// the other three protocols report, so a STAMP Ping is recorded as a
    /// TCP one is.
    pub outcome: Outcome,
    /// Which Ping of its session this was ([`Session`] numbers them from
    /// 0): what a later [`Settled`] names.
    pub sequence_number: u32,
    /// What the far Probe's reflected count is for this session, as of
    /// this Ping. See [`Attributor::reflected`].
    pub reflected: ReflectedCount,
    /// Pings lost earlier in this session whose direction this answer
    /// settles, if it settled any.
    pub settled: Vec<Settled>,
    /// What this answer says about each direction on its own, where its
    /// timestamps can be believed (ticket 29).
    pub one_way: Option<OneWay>,
}

/// `round_trip` with the Session-Reflector's own handling time taken out:
/// `(T4 - T1) - (T3 - T2)`.
///
/// A reflector whose timestamps cannot be read, or that claims to have sent
/// the answer before it got the Ping, or more handling time than the whole
/// round trip, has nothing believable to subtract: the round trip is
/// reported as it was measured, which is what the other three protocols
/// report anyway, rather than a figure invented from a broken clock.
fn corrected_rtt(round_trip: Duration, reply: &ReflectedPacketUnauthenticated) -> Duration {
    reflector_times(reply)
        .and_then(|(t2, t3)| corrected(round_trip, t2, t3))
        .unwrap_or(round_trip)
}

/// The Session-Reflector's T2 and T3 as Unix nanoseconds, in whichever
/// clock format it says it stamped in (the Z bit of its own Error
/// Estimate, RFC 8762 §4.3.1). `None` if either cannot be read.
fn reflector_times(reply: &ReflectedPacketUnauthenticated) -> Option<(i128, i128)> {
    let format = ErrorEstimate::from_wire(reply.error_estimate).clock_format();
    let reference = unix_now_parts().0;
    Some((
        unix_nanos(reply.receive_timestamp, format, reference)?,
        unix_nanos(reply.timestamp, format, reference)?,
    ))
}

/// `round_trip` less the handling time `t3 - t2`, if that is a time at all
/// and fits in the round trip.
fn corrected(round_trip: Duration, t2: i128, t3: i128) -> Option<Duration> {
    let handling = u64::try_from(t3 - t2).ok()?;
    round_trip.checked_sub(Duration::from_nanos(handling))
}

/// What one answered STAMP Ping says about each direction on its own
/// (ticket 29), in nanoseconds because that is what the timestamps are
/// good for and a sum of rounded halves would not add up.
///
/// With `delta` the far Probe's clock less this one's, `forward` is the
/// Forward path's delay **plus `delta`** and `reverse` the Reverse path's
/// **minus `delta`**. Neither is a one-way latency: only their sum is clean
/// ([`OneWay::corrected_rtt`]), and what each is good for alone is how it
/// moves (ADR-0015). Either can be negative, when the clocks disagree by
/// more than the path's delay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OneWay {
    /// `T2 - T1`.
    pub forward_ns: i64,
    /// `T4 - T3`.
    pub reverse_ns: i64,
}

/// The two directions of an answered Ping, or `None` where the answer's
/// timestamps cannot be believed (the cases [`corrected_rtt`] reports the
/// round trip as measured for): there is no split to report from a clock
/// that is not telling the truth.
///
/// `t1_unix_ns` is when this Probe stamped the Ping, on its wall clock;
/// `round_trip` is the time between sending it and receiving the answer on
/// the monotonic clock, so T4 on the wall clock is `T1 + round_trip` and a
/// step of the wall clock mid-flight cannot become a delay. The two
/// readings then add up to `round_trip - (T3 - T2)` — the corrected round
/// trip — exactly, in integer nanoseconds, with the clock offset gone.
fn one_way(
    t1_unix_ns: i128,
    round_trip: Duration,
    reply: &ReflectedPacketUnauthenticated,
) -> Option<OneWay> {
    let (t2, t3) = reflector_times(reply)?;
    // Believable only if the far end's handling fits in the round trip.
    corrected(round_trip, t2, t3)?;
    let t4 = t1_unix_ns + i128::try_from(round_trip.as_nanos()).ok()?;
    Some(OneWay {
        forward_ns: i64::try_from(t2 - t1_unix_ns).ok()?,
        reverse_ns: i64::try_from(t4 - t3).ok()?,
    })
}

// ---------------------------------------------------------------------------
// Which direction a lost Ping went missing in (ticket 28)
// ---------------------------------------------------------------------------

pub use pingmesh_export::{Attributor, ReflectedCount, Settled};

/// Unix seconds and nanoseconds now.
fn unix_now_parts() -> (i64, u32) {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    (since_epoch.as_secs() as i64, since_epoch.subsec_nanos())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reply to `sent` whose T2 is `now` and whose T3 is `handling` later.
    fn answer(handling: Duration) -> ReflectedPacketUnauthenticated {
        let (secs, nanos) = unix_now_parts();
        let sent = PacketUnauthenticated {
            sequence_number: 7,
            timestamp: wire_timestamp(secs, nanos, CLOCK),
            error_estimate: ErrorEstimate::unsynchronized_with_format(CLOCK).to_wire(),
            ssid: 0,
            mbz: [0; 28],
        };
        let t2 = wire_timestamp(secs, nanos, CLOCK);
        let mut reply = assemble_unauth_answer(
            &sent,
            CLOCK,
            t2,
            64,
            ErrorEstimate::unsynchronized_with_format(CLOCK).to_wire(),
            Some(3),
        );
        // `assemble_unauth_answer` reads the clock for T3; choose it here.
        let t3 = i128::from(secs) * 1_000_000_000
            + i128::from(nanos)
            + i128::from(handling.as_nanos() as i64);
        reply.timestamp = wire_timestamp(
            t3.div_euclid(1_000_000_000) as i64,
            t3.rem_euclid(1_000_000_000) as u32,
            CLOCK,
        );
        reply
    }

    /// A reply with all four timestamps chosen, relative to a T1 of `t1`
    /// (Unix nanoseconds): T2 is `forward` after it, T3 is `handling`
    /// after that. Returns the reply and the round trip a Session-Sender
    /// would have timed if T4 is `reverse` after T3.
    fn chosen(
        t1: i128,
        forward_ns: i64,
        handling_ns: i64,
        reverse_ns: i64,
    ) -> (ReflectedPacketUnauthenticated, Duration) {
        chosen_in(CLOCK, t1, forward_ns, handling_ns, reverse_ns)
    }

    /// [`chosen`] in a chosen clock format: the reflector's Error Estimate
    /// carries the Z bit for PTP, and its timestamps are encoded in it.
    fn chosen_in(
        format: ClockFormat,
        t1: i128,
        forward_ns: i64,
        handling_ns: i64,
        reverse_ns: i64,
    ) -> (ReflectedPacketUnauthenticated, Duration) {
        let at = |ns: i128| {
            wire_timestamp(
                ns.div_euclid(1_000_000_000) as i64,
                ns.rem_euclid(1_000_000_000) as u32,
                format,
            )
        };
        let (t2, t3) = (
            t1 + i128::from(forward_ns),
            t1 + i128::from(forward_ns) + i128::from(handling_ns),
        );
        let t4 = t3 + i128::from(reverse_ns);
        let sent = PacketUnauthenticated {
            sequence_number: 7,
            timestamp: at(t1),
            error_estimate: ErrorEstimate::unsynchronized_with_format(format).to_wire(),
            ssid: 0,
            mbz: [0; 28],
        };
        let mut reply = assemble_unauth_answer(
            &sent,
            format,
            at(t2),
            64,
            ErrorEstimate::unsynchronized_with_format(format).to_wire(),
            Some(3),
        );
        // `assemble_unauth_answer` reads the clock for T3; choose it here.
        reply.timestamp = at(t3);
        (reply, Duration::from_nanos((t4 - t1) as u64))
    }

    /// The Agent reads the Z bit and decodes PTP timestamps exactly, not
    /// just NTP (RFC 8762 §4.3.1). A PTP reply's directions and corrected
    /// round trip come out exact to the nanosecond.
    #[test]
    fn a_ptp_reply_is_decoded_in_the_format_its_error_estimate_names() {
        let t1 = now_ns();
        let (reply, round_trip) =
            chosen_in(ClockFormat::PTP, t1, 23_000_000, 15_000_000, 7_000_000);
        assert_eq!(round_trip, Duration::from_millis(45));
        let got = one_way(t1, round_trip, &reply).expect("PTP reply is read");
        assert_eq!(got.forward_ns, 23_000_000);
        assert_eq!(got.reverse_ns, 7_000_000);
        assert_eq!(corrected_rtt(round_trip, &reply), Duration::from_millis(30));
    }

    /// An NTP reply whose T2/T3 straddle the 2036 era rollover is unfolded
    /// against the local clock, so the directions are the real delays and
    /// not a 68-year error (ADR-0005 codec era handling reaching the Agent).
    #[test]
    fn an_ntp_reply_straddling_the_era_rollover_keeps_the_real_directions() {
        // 2036-02-07 06:28:16 UTC, the NTP era 0 -> era 1 rollover.
        const ROLLOVER: i64 = 2_085_978_496;
        let t1 = i128::from(ROLLOVER - 1) * 1_000_000_000 + 990_000_000;
        // T1 is 10 ms before the rollover; Forward 20 ms, handling 5 ms,
        // Reverse 15 ms: T2 and T3 are on the far side of the rollover.
        let (reply, round_trip) = chosen(t1, 20_000_000, 5_000_000, 15_000_000);
        assert_eq!(round_trip, Duration::from_millis(40));
        let got = one_way(t1, round_trip, &reply).expect("rollover reply is read");
        assert!(near(got.forward_ns, 20_000_000), "Forward: {got:?}");
        assert!(near(got.reverse_ns, 15_000_000), "Reverse: {got:?}");
        assert_eq!(
            i128::from(got.forward_ns) + i128::from(got.reverse_ns),
            corrected_rtt(round_trip, &reply).as_nanos() as i128
        );
        assert!(
            corrected_rtt(round_trip, &reply).abs_diff(Duration::from_millis(35))
                < Duration::from_micros(10),
            "corrected round trip: {:?}",
            corrected_rtt(round_trip, &reply)
        );
    }

    fn now_ns() -> i128 {
        let (secs, nanos) = unix_now_parts();
        i128::from(secs) * 1_000_000_000 + i128::from(nanos)
    }

    /// Within what NTP's 2^-32 s steps leave of a chosen timestamp.
    fn near(got: i64, wanted: i64) -> bool {
        (got - wanted).abs() < 10_000
    }

    /// Criterion 2 at the arithmetic: four timestamps chosen, and each
    /// direction comes out as set. The Forward path takes 20 ms, the
    /// Reverse path 10 ms, and the far clock is 3 ms ahead, so Forward
    /// reads 23 ms and Reverse reads 7 ms; the far end holds the packet
    /// 15 ms, which neither direction has any of.
    #[test]
    fn each_direction_comes_out_as_the_timestamps_set_it_and_the_two_sum_to_the_corrected_round_trip()
     {
        let t1 = now_ns();
        let (reply, round_trip) = chosen(t1, 23_000_000, 15_000_000, 7_000_000);
        assert_eq!(round_trip, Duration::from_millis(45));
        let got = one_way(t1, round_trip, &reply).expect("a believable reply is read");
        assert!(near(got.forward_ns, 23_000_000), "Forward: {got:?}");
        assert!(near(got.reverse_ns, 7_000_000), "Reverse: {got:?}");
        // The sum is the corrected round-trip time, exactly: both come out
        // of the same two decoded timestamps and the same integer sum.
        let corrected = corrected_rtt(round_trip, &reply);
        assert_eq!(
            i128::from(got.forward_ns) + i128::from(got.reverse_ns),
            corrected.as_nanos() as i128,
            "{got:?} against a corrected round trip of {corrected:?}"
        );
        assert!(corrected.abs_diff(Duration::from_millis(30)) < Duration::from_micros(10));
    }

    /// The reason ticket 29 publishes movement and not a figure: move the
    /// far clock by 10 ms and each direction moves by 10 ms, in opposite
    /// directions, while their sum does not move at all.
    #[test]
    fn a_clock_offset_moves_the_two_directions_in_opposite_ways_and_their_sum_not_at_all() {
        let t1 = now_ns();
        let read = |delta_ns: i64| {
            // The same paths (20 ms out, 10 ms back, 15 ms held), the far
            // clock `delta_ns` ahead.
            let (reply, round_trip) =
                chosen(t1, 20_000_000 + delta_ns, 15_000_000, 10_000_000 - delta_ns);
            one_way(t1, round_trip, &reply).expect("read")
        };
        let (behind, ahead) = (read(-5_000_000), read(5_000_000));
        assert!(
            near(ahead.forward_ns - behind.forward_ns, 10_000_000),
            "Forward moves with the far clock: {behind:?} {ahead:?}"
        );
        assert!(
            near(ahead.reverse_ns - behind.reverse_ns, -10_000_000),
            "Reverse moves against it: {behind:?} {ahead:?}"
        );
        assert!(
            near(
                (behind.forward_ns + behind.reverse_ns) - (ahead.forward_ns + ahead.reverse_ns),
                0
            ),
            "the sum has no clock offset in it: {behind:?} {ahead:?}"
        );
    }

    /// A direction can read below zero when the clocks disagree by more
    /// than the path's delay. The arithmetic says so; it is what the
    /// Window's histogram does with it that has to be decided (see
    /// `windows`).
    #[test]
    fn a_direction_reads_negative_when_the_clocks_disagree_by_more_than_the_path() {
        let t1 = now_ns();
        // 1 ms each way and the far clock 4 ms behind: Forward -3 ms,
        // Reverse +5 ms.
        let (reply, round_trip) = chosen(t1, -3_000_000, 0, 5_000_000);
        let got = one_way(t1, round_trip, &reply).expect("read");
        assert!(near(got.forward_ns, -3_000_000), "{got:?}");
        assert!(near(got.reverse_ns, 5_000_000), "{got:?}");
    }

    /// Where the round trip is reported as it was measured because the
    /// reflector's timestamps cannot be believed, there is no split to
    /// report either: the same two reflectors the corrected round trip
    /// refuses.
    #[test]
    fn a_reflector_whose_timestamps_cannot_be_believed_gives_no_direction_at_all() {
        let t1 = now_ns();
        // More handling than the whole round trip.
        let (reply, round_trip) = chosen(t1, 1_000_000, 50_000_000, 0);
        let round_trip = round_trip.min(Duration::from_millis(10));
        assert_eq!(one_way(t1, round_trip, &reply), None);
        // Answered before it was asked.
        let (mut reply, round_trip) = chosen(t1, 1_000_000, 0, 5_000_000);
        reply.timestamp = reply.timestamp.wrapping_sub(1 << 32);
        assert_eq!(one_way(t1, round_trip, &reply), None);
        // And the believable one beside them is read.
        let (reply, round_trip) = chosen(t1, 1_000_000, 0, 5_000_000);
        assert!(one_way(t1, round_trip, &reply).is_some());
    }

    #[test]
    fn the_reflectors_handling_time_comes_off_the_round_trip() {
        let corrected = corrected_rtt(
            Duration::from_millis(60),
            &answer(Duration::from_millis(50)),
        );
        // NTP's 2^-32 s steps make the subtraction inexact by nanoseconds.
        assert!(
            corrected.abs_diff(Duration::from_millis(10)) < Duration::from_micros(10),
            "60 ms round trip less 50 ms of handling is 10 ms, not {corrected:?}"
        );
    }

    #[test]
    fn a_reflector_that_reports_no_handling_leaves_the_round_trip_alone() {
        let corrected = corrected_rtt(Duration::from_millis(60), &answer(Duration::ZERO));
        assert!(
            corrected.abs_diff(Duration::from_millis(60)) < Duration::from_micros(10),
            "nothing to subtract, so 60 ms stays 60 ms, not {corrected:?}"
        );
    }

    #[test]
    fn a_reflector_claiming_more_handling_than_the_whole_round_trip_is_not_believed() {
        let round_trip = Duration::from_millis(10);
        assert_eq!(
            corrected_rtt(round_trip, &answer(Duration::from_millis(50))),
            round_trip
        );
    }

    #[test]
    fn a_reflector_that_answered_before_it_was_asked_is_not_believed() {
        let round_trip = Duration::from_millis(10);
        let mut reply = answer(Duration::ZERO);
        // T3 a second before T2.
        reply.timestamp = reply.timestamp.wrapping_sub(1 << 32);
        assert_eq!(corrected_rtt(round_trip, &reply), round_trip);
    }
}

// ---------------------------------------------------------------------------
// The Session-Reflector (ticket 27)
// ---------------------------------------------------------------------------

/// Most STAMP sessions a Probe keeps state for at once, as [`MAX_ECHOING`]
/// caps the TCP responder's connections (ADR-0013). A session is a 5-tuple
/// and lasts one Window, so a Mesh of about 60 Probes over two families
/// starts about 120 sessions a minute and, with [`SESSION_IDLE`], holds a
/// few hundred. The cap is what a Probe will hold whatever arrives: past it
/// the sessions heard from longest ago are released and every Ping is still
/// answered, so an unknown sender cannot grow a Probe's memory.
///
/// [`MAX_ECHOING`]: crate::run
pub const MAX_STAMP_SESSIONS: usize = 1024;

/// A session nothing has arrived on for this long is released. A sender's
/// session lives exactly one Window (60 s) and its Pings come one a second,
/// so twice a Window is far longer than a live session can be silent.
const SESSION_IDLE: Duration = Duration::from_secs(120);

/// Shortest packet this Session-Reflector will answer: the same 41 octets
/// it will accept as a reply (RFC 8762 §4.6). Anything shorter is not a
/// test packet, and answering it at the base size would be amplification.
const SHORTEST_PING: usize = SHORTEST_REPLY;

/// A reply of exactly `asked` octets: the base packet truncated if `asked`
/// is shorter, zero-padded if it is longer.
///
/// RFC 8762 keeps STAMP packets symmetrical, and this is where that is
/// made true: a reply is never longer than the test packet that prompted
/// it, so a Probe cannot be used to amplify traffic at a forged source. It
/// is a security property, not a formatting detail.
fn same_length_as(reply: &[u8; UNAUTH_BASE_SIZE], asked: usize) -> Vec<u8> {
    let mut out = vec![0u8; asked];
    let copied = asked.min(reply.len());
    out[..copied].copy_from_slice(&reply[..copied]);
    out
}

/// What the Session-Reflector remembers about one session.
struct Reflected {
    /// Pings reflected on this session so far: the reflector sequence
    /// number the next answer carries.
    count: u32,
    /// When the last Ping of this session arrived.
    last_seen: Instant,
}

/// The Session-Reflector's state: how many Pings it has reflected on each
/// session it still holds.
///
/// Stateful reflection (RFC 8762 §4.3, ADR-0013): the answer carries the
/// reflector's own count rather than echoing the sender's sequence number,
/// which is what later lets a lost Ping be blamed on the forward or the
/// reverse direction (ticket 28). The state stays bounded by the cap and
/// idle release.
///
/// There is no Session ID without RFC 8972 TLVs, so the session is the
/// 5-tuple: the local address, port and protocol are fixed here, and the
/// peer's address and port are what is left to key on.
pub struct Sessions {
    sessions: HashMap<SocketAddr, Reflected>,
    cap: usize,
}

impl Sessions {
    /// State for up to [`MAX_STAMP_SESSIONS`] sessions.
    pub fn new() -> Sessions {
        Sessions::with_cap(MAX_STAMP_SESSIONS)
    }

    /// State for up to `cap` sessions (tests use a small one).
    pub fn with_cap(cap: usize) -> Sessions {
        Sessions {
            sessions: HashMap::new(),
            cap: cap.max(1),
        }
    }

    /// How many sessions are held: the unit tests' window onto the cap and
    /// the idle release, which nothing in the Agent itself asks about.
    #[cfg(test)]
    pub fn held(&self) -> usize {
        self.sessions.len()
    }

    /// The reflector sequence number for a Ping that arrived from `peer`
    /// at `now`, and the count on.
    ///
    /// A Ping on a session already held costs a lookup. One that starts a
    /// session first releases the sessions nothing has come on for
    /// [`SESSION_IDLE`], and then, if the cap is still reached, the session
    /// heard from longest ago. Both sweeps are over the whole map, which
    /// is why they are on the rarer path: a Probe starts a couple of
    /// sessions a second and answers hundreds of Pings a second on them.
    pub fn reflect(&mut self, peer: SocketAddr, now: Instant) -> u32 {
        if let Some(held) = self.sessions.get_mut(&peer) {
            if now.saturating_duration_since(held.last_seen) < SESSION_IDLE {
                let number = held.count;
                held.count = held.count.wrapping_add(1);
                held.last_seen = now;
                return number;
            }
            // The session expired while idle. A returning sender starts a
            // fresh session (count from 0), not one continuing its old count.
            self.sessions.remove(&peer);
        }
        self.release_idle(now);
        self.make_room();
        self.sessions.insert(
            peer,
            Reflected {
                count: 1,
                last_seen: now,
            },
        );
        0
    }

    /// Drops every session nothing has arrived on for [`SESSION_IDLE`].
    fn release_idle(&mut self, now: Instant) {
        self.sessions
            .retain(|_, s| now.saturating_duration_since(s.last_seen) < SESSION_IDLE);
    }

    /// Drops the session heard from longest ago, until there is room for
    /// one more within the cap.
    fn make_room(&mut self) {
        while self.sessions.len() >= self.cap {
            let Some(oldest) = self
                .sessions
                .iter()
                .min_by_key(|(_, s)| s.last_seen)
                .map(|(peer, _)| *peer)
            else {
                return;
            };
            self.sessions.remove(&oldest);
        }
    }
}

impl Default for Sessions {
    fn default() -> Sessions {
        Sessions::new()
    }
}

/// Answers the STAMP Pings of this Probe's peers on `port`, over IPv4 and
/// IPv6 (on a host without IPv6, IPv4 only): the Session-Reflector.
///
/// It answers for as long as the Agent runs, the fail-closed watchdog
/// included — a Probe that has lost touch with its Controllers must still
/// let its peers measure it, exactly as the TCP responder does. Who may
/// reach the port at all is the host firewall's business
/// ([`crate::firewall`]), which opens it to the peers and to nobody else,
/// as it already does for the Agent's TCP port.
///
/// Each reply carries the TTL (IPv4) or Hop Limit (IPv6) of the test packet
/// that prompted it, as RFC 8762 §4.3.1 asks, read through `recvmsg`'s
/// ancillary data (`IP_RECVTTL` / `IPV6_RECVHOPLIMIT`). If the kernel does
/// not deliver it, the reply reports [`UNKNOWN_TTL`] (0) rather than
/// pretending the packet arrived with 64.
pub async fn answer_stamp_pings(port: u16) {
    let socket = loop {
        let bound = match bind_dual_stack(port) {
            Ok(s) => Ok(s),
            Err(_) => UdpSocket::bind(SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), port)).await,
        };
        match bound {
            Ok(s) => break s,
            Err(e) => {
                eprintln!("pingmesh agent: listening for STAMP on port {port}: {e}; retrying");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    };
    enable_reporting(&socket);
    let fd = socket.as_raw_fd();
    let mut sessions = Sessions::new();
    let mut buf = [0u8; 4096];
    loop {
        let received = match socket
            .async_io(Interest::READABLE, || recv_datagram(fd, &mut buf))
            .await
        {
            Ok(got) => got,
            // A connected peer that has gone leaves an ICMP error here;
            // there is nothing to do with it but carry on.
            Err(_) => continue,
        };
        let (t2_secs, t2_nanos) = unix_now_parts();
        if received.len < SHORTEST_PING {
            continue;
        }
        // RFC 8762 §4.6: read the base packet and interpret nothing after it.
        let ping =
            PacketUnauthenticated::from_bytes_lenient(&buf[..received.len.min(UNAUTH_BASE_SIZE)]);
        let number = sessions.reflect(received.from, Instant::now());
        let reply = assemble_unauth_answer(
            &ping,
            CLOCK,
            wire_timestamp(t2_secs, t2_nanos, CLOCK),
            received.ttl,
            ErrorEstimate::unsynchronized_with_format(CLOCK).to_wire(),
            Some(number),
        );
        let payload = same_length_as(&reply.to_bytes(), received.len);
        // Pin the reply's source address to the address the Ping was sent
        // to, when the kernel told us which that was: on a host with
        // several addresses, the kernel's default choice can be a
        // different one, and a connected sender drops such a reply.
        let _ = socket
            .async_io(Interest::WRITABLE, || {
                send_datagram(fd, &payload, received.from, received.local)
            })
            .await;
    }
}

/// The value put in `Ses-Sender TTL` when no TTL/Hop Limit was observed:
/// RFC 8762 asks for the received packet's value, and 0 says plainly that
/// we do not know it rather than claiming a TTL the packet did not have.
const UNKNOWN_TTL: u8 = 0;

/// Room for several ancillary messages; the kernel only writes TTL or Hop
/// Limit, one `cmsghdr` plus an `int` each. Aligned so the kernel's
/// `cmsghdr` accesses through `CMSG_*` are aligned.
const CONTROL_LEN: usize = 128;

#[repr(C, align(16))]
struct ControlBuffer {
    bytes: [u8; CONTROL_LEN],
}

impl ControlBuffer {
    fn zeroed() -> ControlBuffer {
        ControlBuffer {
            bytes: [0u8; CONTROL_LEN],
        }
    }
}

/// One received UDP datagram together with the TTL/Hop Limit and local
/// destination address the kernel observed on it, if any.
struct Datagram {
    len: usize,
    from: SocketAddr,
    ttl: u8,
    /// The address the datagram was sent to, so the reply can leave from
    /// the same one. `None` when the kernel did not say.
    local: Option<IpAddr>,
}

/// Receives one datagram with `recvmsg(2)` so the kernel's ancillary TTL
/// and destination-address data is captured alongside the payload. The
/// socket is non-blocking and its readiness is handled by the caller's
/// `async_io`.
fn recv_datagram(fd: RawFd, buf: &mut [u8]) -> io::Result<Datagram> {
    loop {
        let mut addr = SockAddrStorage::zeroed();
        let mut control = ControlBuffer::zeroed();
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        };
        let mut msghdr: libc::msghdr = unsafe { std::mem::zeroed() };
        msghdr.msg_name = unsafe { addr.view_as::<libc::sockaddr_storage>() }
            as *mut libc::sockaddr_storage as *mut libc::c_void;
        msghdr.msg_namelen = addr.size_of() as _;
        msghdr.msg_iov = &mut iov;
        msghdr.msg_iovlen = 1 as _;
        msghdr.msg_control = control.bytes.as_mut_ptr().cast();
        msghdr.msg_controllen = control.bytes.len() as _;
        let n = unsafe { libc::recvmsg(fd, &mut msghdr, 0) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        let from = unsafe { socket2::SockAddr::new(addr, msghdr.msg_namelen) }
            .as_socket()
            .ok_or_else(|| io::Error::other("STAMP datagram from an unknown address family"))?;
        let control_len = (msghdr.msg_controllen as usize).min(control.bytes.len());
        let control = &control.bytes[..control_len];
        let ttl = observed_ttl(control, msghdr.msg_flags, from.ip());
        let local = destination_from_cmsgs(control, msghdr.msg_flags, from.ip());
        return Ok(Datagram {
            len: n as usize,
            from,
            ttl,
            local,
        });
    }
}

/// Sends one reply with `sendmsg(2)`, pinning its source address to
/// `local` when known. If the kernel refuses the address option, the
/// reply is sent without it (the old kernel-chosen source) rather than
/// being dropped.
fn send_datagram(
    fd: RawFd,
    payload: &[u8],
    to: SocketAddr,
    local: Option<IpAddr>,
) -> io::Result<usize> {
    let dest = socket2::SockAddr::from(to);
    let mut control = ControlBuffer::zeroed();
    let control_len = local.map_or(0, |local| source_control(&mut control.bytes, local));
    match sendmsg_once(fd, payload, &dest, &control.bytes[..control_len]) {
        Ok(n) => Ok(n),
        Err(e) if control_len > 0 && refused_source_option(&e) => {
            sendmsg_once(fd, payload, &dest, &[])
        }
        Err(e) => Err(e),
    }
}

/// Whether a `sendmsg` error carrying a source-address option means the
/// kernel refused the option, so the reply may be sent again without it.
///
/// `EPERM` is deliberately **not** treated that way: an nftables `drop`
/// in the output chain also comes back as `EPERM`, and sending a second
/// copy would deliver a packet that was meant to be dropped (erasing a
/// reply-loss impairment and sending duplicates in production).
fn refused_source_option(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::EINVAL | libc::EADDRNOTAVAIL | libc::ENOPROTOOPT)
    )
}

/// One `sendmsg(2)` call, retrying `EINTR`.
fn sendmsg_once(
    fd: RawFd,
    payload: &[u8],
    dest: &socket2::SockAddr,
    control: &[u8],
) -> io::Result<usize> {
    let mut iov = libc::iovec {
        iov_base: payload.as_ptr() as *mut libc::c_void,
        iov_len: payload.len(),
    };
    let mut msghdr: libc::msghdr = unsafe { std::mem::zeroed() };
    msghdr.msg_name = dest.as_ptr() as *mut libc::c_void;
    msghdr.msg_namelen = dest.len();
    msghdr.msg_iov = &mut iov;
    msghdr.msg_iovlen = 1 as _;
    if !control.is_empty() {
        msghdr.msg_control = control.as_ptr() as *mut libc::c_void;
        msghdr.msg_controllen = control.len() as _;
    }
    loop {
        let n = unsafe { libc::sendmsg(fd, &msghdr, 0) };
        if n >= 0 {
            return Ok(n as usize);
        }
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(e);
    }
}

/// Writes the `IP_PKTINFO` (IPv4) or `IPV6_PKTINFO` (IPv6) ancillary
/// message that asks the kernel to send from `local`, and returns the
/// control length used (0 if the buffer cannot hold it).
fn source_control(buffer: &mut [u8], local: IpAddr) -> usize {
    let space = match local {
        IpAddr::V4(_) => unsafe {
            libc::CMSG_SPACE(size_of::<libc::in_pktinfo>() as u32) as usize
        },
        IpAddr::V6(_) => unsafe {
            libc::CMSG_SPACE(size_of::<libc::in6_pktinfo>() as u32) as usize
        },
    };
    if buffer.len() < space {
        return 0;
    }
    buffer.fill(0);
    let mut mhdr: libc::msghdr = unsafe { std::mem::zeroed() };
    mhdr.msg_control = buffer.as_mut_ptr().cast();
    mhdr.msg_controllen = buffer.len() as _;
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&mhdr);
        if cmsg.is_null() {
            return 0;
        }
        match local {
            IpAddr::V4(ip) => {
                (*cmsg).cmsg_level = libc::IPPROTO_IP;
                (*cmsg).cmsg_type = libc::IP_PKTINFO;
                (*cmsg).cmsg_len = libc::CMSG_LEN(size_of::<libc::in_pktinfo>() as u32) as _;
                let addr = libc::in_addr {
                    s_addr: u32::from_ne_bytes(ip.octets()),
                };
                let info = libc::in_pktinfo {
                    ipi_ifindex: 0,
                    ipi_spec_dst: addr,
                    ipi_addr: addr,
                };
                std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast(), info);
            }
            IpAddr::V6(ip) => {
                (*cmsg).cmsg_level = libc::IPPROTO_IPV6;
                (*cmsg).cmsg_type = libc::IPV6_PKTINFO;
                (*cmsg).cmsg_len = libc::CMSG_LEN(size_of::<libc::in6_pktinfo>() as u32) as _;
                let info = libc::in6_pktinfo {
                    ipi6_addr: libc::in6_addr {
                        s6_addr: ip.octets(),
                    },
                    ipi6_ifindex: 0,
                };
                std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast(), info);
            }
        }
    }
    space
}

/// Extracts the address a datagram was sent to from `recvmsg` control
/// messages: `IPPROTO_IP`/`IP_PKTINFO` for IPv4 (including IPv4-mapped
/// sources on a dual-stack socket) and `IPPROTO_IPV6`/`IPV6_PKTINFO` for
/// IPv6. Missing, truncated, malformed or unspecified data yields `None`,
/// in which case the reply falls back to the kernel's source choice.
fn destination_from_cmsgs(
    control: &[u8],
    msg_flags: libc::c_int,
    from: IpAddr,
) -> Option<IpAddr> {
    if msg_flags & libc::MSG_CTRUNC != 0 {
        return None;
    }
    let mut mhdr: libc::msghdr = unsafe { std::mem::zeroed() };
    mhdr.msg_control = control.as_ptr() as *mut libc::c_void;
    mhdr.msg_controllen = control.len() as _;
    let start = control.as_ptr() as usize;
    let end = start.checked_add(control.len())?;
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&mhdr);
        while !cmsg.is_null() {
            let at = cmsg as usize;
            let cmsg_len = (*cmsg).cmsg_len as usize;
            if cmsg_len < size_of::<libc::cmsghdr>()
                || at.checked_add(cmsg_len).is_none_or(|e| e > end)
            {
                return None;
            }
            let data = libc::CMSG_DATA(cmsg);
            let data_at = data as usize;
            let cmsg_end = at + cmsg_len;
            if data_at < at || data_at > cmsg_end {
                return None;
            }
            let data_len = cmsg_end - data_at;
            let level = (*cmsg).cmsg_level;
            let kind = (*cmsg).cmsg_type;
            match from.to_canonical() {
                IpAddr::V4(_)
                    if level == libc::IPPROTO_IP
                        && kind == libc::IP_PKTINFO
                        && data_len >= size_of::<libc::in_pktinfo>() =>
                {
                    let info =
                        std::ptr::read_unaligned(data.cast::<libc::in_pktinfo>());
                    let addr = Ipv4Addr::from(u32::from_be(info.ipi_addr.s_addr));
                    if !addr.is_unspecified() {
                        return Some(addr.into());
                    }
                }
                IpAddr::V6(_)
                    if level == libc::IPPROTO_IPV6
                        && kind == libc::IPV6_PKTINFO
                        && data_len >= size_of::<libc::in6_pktinfo>() =>
                {
                    let info = std::ptr::read_unaligned(data.cast::<libc::in6_pktinfo>());
                    let addr = Ipv6Addr::from(info.ipi6_addr.s6_addr);
                    if !addr.is_unspecified() {
                        return Some(addr.into());
                    }
                }
                _ => {}
            }
            cmsg = libc::CMSG_NXTHDR(&mhdr, cmsg);
        }
    }
    None
}

/// Asks the kernel to deliver each datagram's IPv4 TTL / IPv6 Hop Limit
/// and the local destination address as `recvmsg` ancillary data, so a
/// reply can echo the TTL and leave from the address that was pinged. A
/// failure is reported but does not stop the reflector: replies then
/// carry [`UNKNOWN_TTL`] and use the kernel's source address choice.
fn enable_reporting(socket: &UdpSocket) {
    let Ok(local) = socket.local_addr() else {
        return;
    };
    let wants: &[(libc::c_int, libc::c_int, &str, &str)] = match local {
        SocketAddr::V4(_) => &[
            (
                libc::IPPROTO_IP,
                libc::IP_RECVTTL,
                "IP_RECVTTL",
                "STAMP replies will report an unknown TTL",
            ),
            (
                libc::IPPROTO_IP,
                libc::IP_PKTINFO,
                "IP_PKTINFO",
                "STAMP replies will use the kernel's chosen source address",
            ),
        ],
        SocketAddr::V6(_) => &[
            (
                libc::IPPROTO_IP,
                libc::IP_RECVTTL,
                "IP_RECVTTL",
                "STAMP replies will report an unknown TTL",
            ),
            (
                libc::IPPROTO_IPV6,
                libc::IPV6_RECVHOPLIMIT,
                "IPV6_RECVHOPLIMIT",
                "STAMP replies will report an unknown Hop Limit",
            ),
            (
                libc::IPPROTO_IP,
                libc::IP_PKTINFO,
                "IP_PKTINFO",
                "STAMP replies to IPv4 will use the kernel's chosen source address",
            ),
            (
                libc::IPPROTO_IPV6,
                libc::IPV6_RECVPKTINFO,
                "IPV6_RECVPKTINFO",
                "STAMP replies to IPv6 will use the kernel's chosen source address",
            ),
        ],
    };
    let on: libc::c_int = 1;
    let fd = socket.as_raw_fd();
    for &(level, option, name, consequence) in wants {
        let rc = unsafe {
            libc::setsockopt(
                fd,
                level,
                option,
                (&on as *const libc::c_int).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            let e = io::Error::last_os_error();
            eprintln!("pingmesh agent: {consequence} ({name} unavailable: {e})");
        }
    }
}

/// The TTL/Hop Limit to put in a reply: the observed value, or
/// [`UNKNOWN_TTL`] when the kernel did not provide a usable one.
fn observed_ttl(control: &[u8], msg_flags: libc::c_int, from: IpAddr) -> u8 {
    ttl_from_cmsgs(control, msg_flags, from).unwrap_or(UNKNOWN_TTL)
}

/// Extracts the request's TTL/Hop Limit from `recvmsg` control messages.
///
/// IPv4 packets carry `IPPROTO_IP`/`IP_TTL`; IPv6 packets carry
/// `IPPROTO_IPV6`/`IPV6_HOPLIMIT`. On a dual-stack socket an IPv4 packet's
/// peer may appear as an IPv4-mapped IPv6 address, so the family is
/// canonicalised first. Anything missing, truncated (`MSG_CTRUNC`), the
/// wrong level/type, too short, or outside 1..=255 yields `None`, which the
/// caller turns into [`UNKNOWN_TTL`].
fn ttl_from_cmsgs(control: &[u8], msg_flags: libc::c_int, from: IpAddr) -> Option<u8> {
    if msg_flags & libc::MSG_CTRUNC != 0 {
        return None;
    }
    let (want_level, want_type) = match from.to_canonical() {
        IpAddr::V4(_) => (libc::IPPROTO_IP, libc::IP_TTL),
        IpAddr::V6(_) => (libc::IPPROTO_IPV6, libc::IPV6_HOPLIMIT),
    };
    let mut mhdr: libc::msghdr = unsafe { std::mem::zeroed() };
    mhdr.msg_control = control.as_ptr() as *mut libc::c_void;
    mhdr.msg_controllen = control.len() as _;
    let start = control.as_ptr() as usize;
    let end = start.checked_add(control.len())?;
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&mhdr);
        while !cmsg.is_null() {
            let at = cmsg as usize;
            let cmsg_len = (*cmsg).cmsg_len as usize;
            if cmsg_len < size_of::<libc::cmsghdr>()
                || at.checked_add(cmsg_len).is_none_or(|e| e > end)
            {
                return None;
            }
            let data = libc::CMSG_DATA(cmsg);
            let data_at = data as usize;
            let data_end = data_at.checked_add(size_of::<libc::c_int>())?;
            if data_at >= at
                && data_end <= at + cmsg_len
                && (*cmsg).cmsg_level == want_level
                && (*cmsg).cmsg_type == want_type
            {
                let raw = std::ptr::read_unaligned(data.cast::<libc::c_int>());
                return u8::try_from(raw).ok().filter(|v| (1..=255).contains(v));
            }
            cmsg = libc::CMSG_NXTHDR(&mhdr, cmsg);
        }
    }
    None
}

/// A UDP socket on `[::]:port` that takes IPv4 packets too.
fn bind_dual_stack(port: u16) -> std::io::Result<UdpSocket> {
    let socket = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::DGRAM, None)?;
    socket.set_only_v6(false)?;
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port).into())?;
    UdpSocket::from_std(socket.into())
}

#[cfg(test)]
mod reflector_tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn peer(n: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 77, 0, 1)), 30_000 + n)
    }

    /// ADR-0013: the reflector counts the Pings it has reflected on a
    /// session instead of echoing the sender's sequence number, which is
    /// what later tells Forward loss from Reverse loss.
    #[test]
    fn a_session_counts_the_pings_it_reflected_and_each_session_counts_on_its_own() {
        let mut sessions = Sessions::new();
        let now = Instant::now();
        assert_eq!(
            [
                sessions.reflect(peer(1), now),
                sessions.reflect(peer(1), now),
                sessions.reflect(peer(1), now)
            ],
            [0, 1, 2]
        );
        // A different 5-tuple is a different session, counting from 0.
        assert_eq!(sessions.reflect(peer(2), now), 0);
        assert_eq!(sessions.reflect(peer(1), now), 3);
    }

    /// Criterion 6: the state a Probe holds is capped, as `MAX_ECHOING`
    /// caps the TCP responder's. Past the cap the session not heard from
    /// for longest goes, and the Probe keeps answering.
    #[test]
    fn no_more_sessions_are_held_than_the_cap_and_the_longest_silent_goes_first() {
        let mut sessions = Sessions::with_cap(4);
        let t0 = Instant::now();
        for n in 0..4 {
            assert_eq!(
                sessions.reflect(peer(n), t0 + Duration::from_millis(n.into())),
                0
            );
        }
        assert_eq!(sessions.held(), 4);
        // A fifth session: still answered, still within the cap.
        assert_eq!(sessions.reflect(peer(4), t0 + Duration::from_millis(4)), 0);
        assert_eq!(sessions.held(), 4, "the cap is not exceeded");
        // The one heard from longest ago was released, so it counts anew;
        // the rest kept their counts.
        assert_eq!(sessions.reflect(peer(0), t0 + Duration::from_millis(5)), 0);
        assert_eq!(sessions.reflect(peer(3), t0 + Duration::from_millis(6)), 1);
    }

    /// Criterion 6, the other half: a session nothing has been heard from
    /// is released, so a Probe does not hold a minute's sessions for ever.
    #[test]
    fn an_idle_session_is_released_without_waiting_for_the_cap() {
        let mut sessions = Sessions::with_cap(1024);
        let t0 = Instant::now();
        assert_eq!(sessions.reflect(peer(1), t0), 0);
        assert_eq!(sessions.reflect(peer(1), t0 + Duration::from_secs(1)), 1);
        assert_eq!(sessions.held(), 1);
        // Far from the cap, but nothing has come on that session since.
        let later = t0 + SESSION_IDLE + Duration::from_secs(2);
        assert_eq!(sessions.reflect(peer(2), later), 0);
        assert_eq!(sessions.held(), 1, "the idle session was released");
        assert_eq!(
            sessions.reflect(peer(1), later),
            0,
            "a released session counts from 0 again"
        );
    }

    /// A sender that comes back after the idle period starts a new session
    /// even when no *other* new session has swept the map in between.
    #[test]
    fn a_session_returning_after_an_idle_gap_counts_from_zero() {
        let mut sessions = Sessions::with_cap(1024);
        let t0 = Instant::now();
        assert_eq!(sessions.reflect(peer(1), t0), 0);
        assert_eq!(sessions.reflect(peer(1), t0 + Duration::from_secs(1)), 1);
        let later = t0 + SESSION_IDLE + Duration::from_secs(1);
        assert_eq!(
            sessions.reflect(peer(1), later),
            0,
            "the expired session must not continue its old count"
        );
        assert_eq!(sessions.held(), 1);
    }

    /// A reply is never longer than the Ping that prompted it: a Probe
    /// cannot be made to amplify traffic at a forged source (ADR-0013).
    #[test]
    fn a_reply_is_exactly_as_long_as_the_ping_that_prompted_it() {
        let reply = [7u8; UNAUTH_BASE_SIZE];
        for asked in [SHORTEST_REPLY, UNAUTH_BASE_SIZE, 100, 1400] {
            assert_eq!(same_length_as(&reply, asked).len(), asked);
        }
        // Padding past the base packet is zeroes, and the base packet is
        // still there to be read.
        let padded = same_length_as(&reply, 100);
        assert_eq!(&padded[..UNAUTH_BASE_SIZE], &reply[..]);
        assert!(padded[UNAUTH_BASE_SIZE..].iter().all(|b| *b == 0));
    }

    /// Appends one `cmsg(level, kind) = value` to `buf` at `offset` and
    /// returns the new offset (aligned for the next message).
    fn put_cmsg(
        buf: &mut ControlBuffer,
        offset: usize,
        level: libc::c_int,
        kind: libc::c_int,
        value: libc::c_int,
    ) -> usize {
        let len = unsafe { libc::CMSG_LEN(size_of::<libc::c_int>() as _) } as usize;
        let space = unsafe { libc::CMSG_SPACE(size_of::<libc::c_int>() as _) } as usize;
        let cmsg = unsafe { buf.bytes.as_mut_ptr().add(offset).cast::<libc::cmsghdr>() };
        unsafe {
            (*cmsg).cmsg_len = len as _;
            (*cmsg).cmsg_level = level;
            (*cmsg).cmsg_type = kind;
            std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<libc::c_int>(), value);
        }
        offset + space
    }

    fn v4() -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(10, 77, 0, 2))
    }

    fn v6() -> IpAddr {
        IpAddr::V6("fd77::2".parse().unwrap())
    }

    /// The TTL/Hop Limit the kernel reports is put in the reply, for both
    /// families, including an IPv4 packet seen through a dual-stack socket
    /// as an IPv4-mapped IPv6 source.
    #[test]
    fn the_received_ttl_or_hop_limit_is_read_for_the_packets_family() {
        let mut buf = ControlBuffer::zeroed();
        let used = put_cmsg(&mut buf, 0, libc::IPPROTO_IP, libc::IP_TTL, 5);
        assert_eq!(ttl_from_cmsgs(&buf.bytes[..used], 0, v4()), Some(5));
        // A dual-stack socket reports an IPv4 sender as ::ffff:a.b.c.d.
        let mapped: IpAddr = "::ffff:10.77.0.2".parse().unwrap();
        assert_eq!(ttl_from_cmsgs(&buf.bytes[..used], 0, mapped), Some(5));
        // An IPv4 TTL must not be taken for an IPv6 Hop Limit.
        assert_eq!(ttl_from_cmsgs(&buf.bytes[..used], 0, v6()), None);

        let mut buf6 = ControlBuffer::zeroed();
        let used6 = put_cmsg(&mut buf6, 0, libc::IPPROTO_IPV6, libc::IPV6_HOPLIMIT, 7);
        assert_eq!(ttl_from_cmsgs(&buf6.bytes[..used6], 0, v6()), Some(7));
        assert_eq!(ttl_from_cmsgs(&buf6.bytes[..used6], 0, v4()), None);
    }

    /// Ancillary messages before the TTL are skipped, and 255 is a valid
    /// value not confused with an overflow sentinel.
    #[test]
    fn ttl_parsing_skips_other_cmsgs_and_accepts_the_full_u8_range() {
        let mut buf = ControlBuffer::zeroed();
        let mut used = put_cmsg(&mut buf, 0, libc::IPPROTO_IP, libc::IP_TOS, 16);
        used = put_cmsg(&mut buf, used, libc::IPPROTO_IP, libc::IP_TTL, 255);
        assert_eq!(ttl_from_cmsgs(&buf.bytes[..used], 0, v4()), Some(255));
    }

    /// Safe failure modes: missing, truncated, malformed or out-of-range
    /// ancillary data yields no observation (the caller's unknown 0), never
    /// a fabricated 64 or a panic.
    #[test]
    fn missing_truncated_or_malformed_ttl_ancillary_data_is_unknown() {
        assert_eq!(ttl_from_cmsgs(&[], 0, v4()), None);
        assert_eq!(
            observed_ttl(&[], 0, v4()),
            0,
            "no observation means 0, not 64"
        );

        let mut buf = ControlBuffer::zeroed();
        let used = put_cmsg(&mut buf, 0, libc::IPPROTO_IP, libc::IP_TTL, 5);
        // The kernel says the control buffer was cut short: trust nothing.
        assert_eq!(
            ttl_from_cmsgs(&buf.bytes[..used], libc::MSG_CTRUNC, v4()),
            None
        );
        assert_eq!(observed_ttl(&buf.bytes[..used], libc::MSG_CTRUNC, v4()), 0);

        // Only a prefix of the cmsg made it into the buffer.
        assert_eq!(
            ttl_from_cmsgs(&buf.bytes[..size_of::<libc::cmsghdr>()], 0, v4()),
            None
        );
        assert_eq!(
            observed_ttl(&buf.bytes[..size_of::<libc::cmsghdr>()], 0, v4()),
            0
        );

        // Header claims data beyond the supplied buffer.
        let mut bad = ControlBuffer::zeroed();
        put_cmsg(&mut bad, 0, libc::IPPROTO_IP, libc::IP_TTL, 5);
        unsafe {
            (*bad.bytes.as_mut_ptr().cast::<libc::cmsghdr>()).cmsg_len += 64;
        }
        assert_eq!(ttl_from_cmsgs(&bad.bytes[..used], 0, v4()), None);

        // Header's length does not include a full int of data.
        let mut short = ControlBuffer::zeroed();
        put_cmsg(&mut short, 0, libc::IPPROTO_IP, libc::IP_TTL, 5);
        unsafe {
            (*short.bytes.as_mut_ptr().cast::<libc::cmsghdr>()).cmsg_len =
                size_of::<libc::cmsghdr>() as _;
        }
        assert_eq!(ttl_from_cmsgs(&short.bytes[..used], 0, v4()), None);

        // Observed value outside 1..=255 is not a TTL.
        for bogus in [0, -1, 256, 1000] {
            let mut out = ControlBuffer::zeroed();
            let used_out = put_cmsg(&mut out, 0, libc::IPPROTO_IP, libc::IP_TTL, bogus);
            assert_eq!(
                ttl_from_cmsgs(&out.bytes[..used_out], 0, v4()),
                None,
                "bogus cmsg int {bogus}"
            );
        }
    }

    /// The reply's source address is read from `IP_PKTINFO` for IPv4
    /// (including an IPv4-mapped sender on the dual-stack socket) and
    /// `IPV6_PKTINFO` for IPv6, and the same option is built back for the
    /// reply.
    #[test]
    fn the_destination_address_is_read_and_built_back_for_both_families() {
        let local4 = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
        let mut buf4 = ControlBuffer::zeroed();
        let used4 = source_control(&mut buf4.bytes, local4);
        assert!(used4 > 0);
        assert_eq!(
            destination_from_cmsgs(&buf4.bytes[..used4], 0, v4()),
            Some(local4)
        );
        let mapped: IpAddr = "::ffff:10.77.0.2".parse().unwrap();
        assert_eq!(
            destination_from_cmsgs(&buf4.bytes[..used4], 0, mapped),
            Some(local4),
            "an IPv4-mapped dual-stack sender still reads IP_PKTINFO"
        );
        assert_eq!(destination_from_cmsgs(&buf4.bytes[..used4], 0, v6()), None);

        let local6 = IpAddr::V6("fd77::2".parse().unwrap());
        let mut buf6 = ControlBuffer::zeroed();
        let used6 = source_control(&mut buf6.bytes, local6);
        assert!(used6 > 0);
        assert_eq!(
            destination_from_cmsgs(&buf6.bytes[..used6], 0, v6()),
            Some(local6)
        );
        assert_eq!(destination_from_cmsgs(&buf6.bytes[..used6], 0, v4()), None);

        // Safe failures: no observation means the kernel chooses.
        assert_eq!(destination_from_cmsgs(&[], 0, v4()), None);
        assert_eq!(
            destination_from_cmsgs(&buf4.bytes[..used4], libc::MSG_CTRUNC, v4()),
            None
        );
        assert_eq!(
            destination_from_cmsgs(&buf4.bytes[..size_of::<libc::cmsghdr>()], 0, v4()),
            None
        );
        let mut bad = ControlBuffer::zeroed();
        let used_bad = source_control(&mut bad.bytes, local4);
        unsafe {
            (*bad.bytes.as_mut_ptr().cast::<libc::cmsghdr>()).cmsg_len += 64;
        }
        assert_eq!(
            destination_from_cmsgs(&bad.bytes[..used_bad], 0, v4()),
            None
        );
    }

    /// On a host with more than one address, a reply must leave from the
    /// address the Ping was sent to, not whichever address the kernel
    /// would pick: a connected sender drops a reply from any other source.
    #[tokio::test]
    async fn a_reply_leaves_from_the_address_that_was_pinged() {
        let socket = bind_dual_stack(0).expect("a dual-stack UDP socket");
        enable_reporting(&socket);
        let port = socket.local_addr().unwrap().port();
        let sender = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let pinged = SocketAddr::from(([127, 0, 0, 2], port));
        sender.send_to(b"x", pinged).await.unwrap();

        let fd = socket.as_raw_fd();
        let mut buf = [0u8; 64];
        let got = socket
            .async_io(Interest::READABLE, || recv_datagram(fd, &mut buf))
            .await
            .unwrap();
        assert_eq!(
            got.local,
            Some(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2))),
            "the kernel reported 127.0.0.2 as the local destination"
        );
        let reply = b"y";
        let sent = socket
            .async_io(Interest::WRITABLE, || {
                send_datagram(fd, reply, got.from, got.local)
            })
            .await
            .unwrap();
        assert_eq!(sent, reply.len());
        let mut rbuf = [0u8; 64];
        let (_, source) = sender.recv_from(&mut rbuf).await.unwrap();
        assert_eq!(
            source.ip(),
            IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)),
            "the reply left from the address that was pinged"
        );
    }

    /// An nftables output-chain drop returns `EPERM` from `sendmsg`. It
    /// must not be mistaken for a refused source-address option and
    /// retried without it: the retry would bypass the drop.
    #[test]
    fn an_output_drop_is_not_retried_as_a_refused_source_option() {
        assert!(
            !refused_source_option(&io::Error::from_raw_os_error(libc::EPERM)),
            "EPERM can be a firewall drop, not just a refused address option"
        );
        for errno in [libc::EINVAL, libc::EADDRNOTAVAIL, libc::ENOPROTOOPT] {
            assert!(
                refused_source_option(&io::Error::from_raw_os_error(errno)),
                "errno {errno} is a refused source-address option"
            );
        }
    }
}

#[cfg(test)]
mod attribution_tests {
    use super::*;

    /// Settles `events` against a fresh session: `Ok(reflected)` is an
    /// answered Ping carrying that count, `Err(())` one that was lost.
    /// Returns everything settled, in order, and what the session says
    /// about the far Probe's reflected count.
    fn session(events: &[Result<u32, ()>]) -> (Vec<Settled>, ReflectedCount) {
        let mut a = Attributor::new();
        let mut settled = Vec::new();
        for (sequence_number, event) in events.iter().enumerate() {
            let sequence_number = sequence_number as u32;
            match event {
                Ok(reflected) => settled.extend(a.answered(sequence_number, *reflected)),
                Err(()) => a.lost(sequence_number),
            }
        }
        (settled, a.reflected())
    }

    fn settled(sequence_number: u32, direction: LossDirection) -> Settled {
        Settled {
            sequence_number,
            direction,
        }
    }

    /// Pings 0 and 1 were answered and 2 was lost; the answer to 3 says the
    /// far Probe has reflected 2 Pings before it, so it never saw 2.
    #[test]
    fn a_ping_the_far_probe_never_counted_went_missing_on_the_way_out() {
        let (settlements, reflected) = session(&[Ok(0), Ok(1), Err(()), Ok(2)]);
        assert_eq!(settlements, [settled(2, LossDirection::Forward)]);
        assert_eq!(
            reflected,
            ReflectedCount::Count(3),
            "3 of the 4 Pings reached the far Probe"
        );
    }

    /// The same losses, but the answer to 3 says the far Probe had already
    /// reflected 3: it saw 2 and the answer to it is what went missing.
    #[test]
    fn a_ping_the_far_probe_counted_went_missing_on_the_way_back() {
        let (settlements, reflected) = session(&[Ok(0), Ok(1), Err(()), Ok(3)]);
        assert_eq!(settlements, [settled(2, LossDirection::Reverse)]);
        assert_eq!(
            reflected,
            ReflectedCount::Count(4),
            "every Ping reached the far Probe"
        );
    }

    /// Three Pings in a row are lost and the far Probe counted one of
    /// them. Which one it was cannot be told, and is not guessed at.
    #[test]
    fn inside_a_run_of_losses_the_count_says_how_many_got_through_not_which() {
        let (settlements, reflected) = session(&[Ok(0), Err(()), Err(()), Err(()), Ok(2)]);
        assert_eq!(
            settlements,
            [
                settled(1, LossDirection::Unknown),
                settled(2, LossDirection::Unknown),
                settled(3, LossDirection::Unknown),
            ],
            "one of the three got through, so none of them can be named"
        );
        assert_eq!(
            reflected,
            ReflectedCount::Count(3),
            "the count still says how many of the 5 reached the far Probe"
        );
    }

    /// A run nothing got through is a run, and still attributable: the
    /// count did not move, so none of them arrived.
    #[test]
    fn a_run_the_far_probe_counted_none_of_is_still_forward() {
        let (settlements, _) = session(&[Ok(0), Err(()), Err(()), Ok(1)]);
        assert_eq!(
            settlements,
            [
                settled(1, LossDirection::Forward),
                settled(2, LossDirection::Forward),
            ]
        );
    }

    /// And a run it counted all of is Reverse for the same reason.
    #[test]
    fn a_run_the_far_probe_counted_all_of_is_still_reverse() {
        let (settlements, _) = session(&[Ok(0), Err(()), Err(()), Ok(3)]);
        assert_eq!(
            settlements,
            [
                settled(1, LossDirection::Reverse),
                settled(2, LossDirection::Reverse),
            ]
        );
    }

    /// A Ping lost as the last of its Window has no later answer of its
    /// session to settle it, and a session is one Window: it stays unknown.
    #[test]
    fn a_ping_lost_as_the_last_of_its_window_is_never_settled() {
        let (settlements, reflected) = session(&[Ok(0), Ok(1), Err(())]);
        assert_eq!(
            settlements,
            [],
            "nothing can settle the last Ping of a session"
        );
        assert_eq!(
            reflected,
            ReflectedCount::Count(2),
            "what is known is still reported"
        );
    }

    /// Before the first answer the session's own start is the anchor:
    /// nothing sent and nothing reflected.
    #[test]
    fn losses_before_the_first_answer_are_settled_against_the_sessions_start() {
        for (reflected, direction) in [
            (0, LossDirection::Forward),
            (2, LossDirection::Reverse),
            (1, LossDirection::Unknown),
        ] {
            let (settlements, _) = session(&[Err(()), Err(()), Ok(reflected)]);
            assert_eq!(
                settlements,
                [settled(0, direction), settled(1, direction)],
                "a first answer counting {reflected} before it"
            );
        }
    }

    /// The far Probe cannot have reflected more of this session's Pings
    /// than were sent on it. A count that says it did is not this
    /// session's, so nothing is settled from it and none is reported.
    #[test]
    fn a_count_that_outruns_our_own_numbering_settles_nothing() {
        let (settlements, reflected) = session(&[Err(()), Ok(5)]);
        assert_eq!(settlements, [settled(0, LossDirection::Unknown)]);
        assert_eq!(
            reflected,
            ReflectedCount::Untrusted,
            "an unbelievable count is not a count"
        );
    }

    /// And once it has said something impossible it is not believed again.
    #[test]
    fn a_far_probe_that_has_lied_once_settles_nothing_afterwards() {
        let (settlements, reflected) = session(&[Ok(9), Ok(1), Err(()), Ok(3)]);
        assert_eq!(
            settlements,
            [settled(2, LossDirection::Unknown)],
            "the first answer already outran the numbering"
        );
        assert_eq!(reflected, ReflectedCount::Untrusted);
    }

    /// A clean session settles nothing and reports what came back.
    #[test]
    fn a_session_that_lost_nothing_settles_nothing() {
        let (settlements, reflected) = session(&[Ok(0), Ok(1), Ok(2)]);
        assert_eq!(settlements, []);
        assert_eq!(reflected, ReflectedCount::Count(3));
    }

    /// Before any answer there is no count at all; that ordinary absence
    /// is distinct from a count the far Probe made unbelievable.
    #[test]
    fn no_answer_yet_is_absent_not_untrusted() {
        assert_eq!(session(&[]), (Vec::new(), ReflectedCount::Absent));
        assert_eq!(session(&[Err(())]), (Vec::new(), ReflectedCount::Absent));
        let mut no_answer = Attributor::new();
        no_answer.lost(0);
        assert_eq!(no_answer.reflected(), ReflectedCount::Absent);
        let mut answered = Attributor::new();
        answered.answered(0, 0);
        assert_eq!(answered.reflected(), ReflectedCount::Count(1));
        let mut impossible = Attributor::new();
        impossible.answered(0, 5);
        assert_eq!(impossible.reflected(), ReflectedCount::Untrusted);
    }

    /// The exact duplicate-packet sequence: the far Probe counts the
    /// duplicate, so the next answer shows one more counted between them
    /// than this Probe sent. The count is untrusted, not a stale number.
    #[test]
    fn a_duplicated_packet_makes_the_count_untrusted() {
        let (settlements, reflected) = session(&[Ok(0), Ok(1), Ok(3), Ok(4)]);
        assert_eq!(settlements, []);
        assert_eq!(
            reflected,
            ReflectedCount::Untrusted,
            "counted_between = 1 for sent_between = 0"
        );
    }

    /// A far Agent restarting mid-session restarts its count at 0. Every
    /// count up to 20 was believable; the first answer after the restart
    /// makes the session's count untrusted rather than stale at 20.
    #[test]
    fn a_far_probe_restart_mid_session_makes_an_earlier_count_untrusted() {
        // Pings 0..=19 answered with counts 0..=19: 20 Pings reflected.
        let mut events: Vec<Result<u32, ()>> = (0..20).map(Ok).collect();
        let (_, reflected) = session(&events);
        assert_eq!(reflected, ReflectedCount::Count(20));
        // The restarted reflector answers Ping 20 with count 0.
        events.push(Ok(0));
        let (settlements, reflected) = session(&events);
        assert_eq!(settlements, []);
        assert_eq!(reflected, ReflectedCount::Untrusted);
    }

    /// A reply seen after its Ping timed out proves the Ping arrived and
    /// its answer came back late. It must not be labelled Reverse by the
    /// next answer's count; it is Unknown, while the other losses in the
    /// same gap are still attributable.
    #[test]
    fn a_late_answer_settles_as_unknown_and_does_not_spoil_the_run() {
        let mut a = Attributor::new();
        a.answered(0, 0); // Ping 0: count 0.
        a.lost(1); // Ping 1: timed out.
        a.lost(2); // Ping 2: never arrived.
        a.late(1); // Ping 1's answer arrives late, before Ping 3's answer.
        // Ping 3's answer carries count 2: Pings 1 and 3 were reflected,
        // Ping 2 was not (or count would be 3; here 2 means Ping 2 did not
        // arrive, and Ping 1 did).
        let outcome = a.answered(3, 2);
        assert_eq!(
            outcome,
            [
                settled(1, LossDirection::Unknown),
                settled(2, LossDirection::Forward),
            ],
            "the late Ping is Unknown, the truly missing one Forward"
        );
        assert_eq!(a.reflected(), ReflectedCount::Count(3));
    }

    /// A late answer arriving after the next answer already called the
    /// Ping Reverse corrects it back to Unknown.
    #[test]
    fn a_late_answer_after_the_fact_corrects_a_reverse_label() {
        let mut a = Attributor::new();
        a.answered(0, 0);
        a.lost(1);
        // Ping 1 reached the far end and its answer was slow; Ping 2's
        // answer arrives first with count 2, so Ping 1 looks Reverse.
        assert_eq!(a.answered(2, 2), [settled(1, LossDirection::Reverse)]);
        assert_eq!(
            a.late(1),
            Some(settled(1, LossDirection::Unknown)),
            "the stale reply finally arrives and corrects the guess"
        );
        assert_eq!(a.late(1), None, "a repeated stale reply changes nothing");
    }
}

#[cfg(test)]
mod late_reply_tests {
    use super::*;
    use std::net::UdpSocket as StdUdpSocket;
    use std::sync::Arc;
    use std::thread;

    /// A reply to `packet` carrying the far Probe's reflected `count`.
    fn reply(packet: &[u8], count: u32) -> Vec<u8> {
        let (secs, nanos) = unix_now_parts();
        let packet = PacketUnauthenticated::from_bytes_lenient(packet);
        assemble_unauth_answer(
            &packet,
            CLOCK,
            wire_timestamp(secs, nanos, CLOCK),
            64,
            ErrorEstimate::unsynchronized_with_format(CLOCK).to_wire(),
            Some(count),
        )
        .to_bytes()
        .to_vec()
    }

    /// A loopback stand-in reflector whose reply to Ping 1 arrives late,
    /// while Ping 2 waits; Ping 2's answer then arrives normally.
    #[tokio::test]
    async fn a_stale_reply_seen_while_waiting_settles_the_ping_as_unknown() {
        let socket = Arc::new(StdUdpSocket::bind("127.0.0.1:0").unwrap());
        let peer = socket.local_addr().unwrap();
        let server = socket.clone();
        let handle = thread::spawn(move || {
            let mut buf = [0u8; 2048];
            // Ping 0 answered at once (count 0).
            let (n, from) = server.recv_from(&mut buf).unwrap();
            server.send_to(&reply(&buf[..n], 0), from).unwrap();
            // Ping 1 is reflected (count 1) but its answer is held past
            // the Session-Sender's timeout.
            let (n, from) = server.recv_from(&mut buf).unwrap();
            let late = reply(&buf[..n], 1);
            thread::sleep(Duration::from_millis(90));
            server.send_to(&late, from).unwrap();
            // Ping 2 is reflected (count 2) and answered at once; the
            // sender sees the stale answer for Ping 1 first.
            let (n, from) = server.recv_from(&mut buf).unwrap();
            server.send_to(&reply(&buf[..n], 2), from).unwrap();
        });
        let mut session = Session::open(peer).await.unwrap();

        let first = session.ping(Duration::from_millis(250)).await;
        assert!(first.outcome.0.is_some());
        assert_eq!(first.reflected, ReflectedCount::Count(1));

        let second = session.ping(Duration::from_millis(60)).await;
        assert!(second.outcome.0.is_none(), "Ping 1 timed out");
        assert_eq!(second.reflected, ReflectedCount::Count(1));
        assert!(second.settled.is_empty());

        let third = session.ping(Duration::from_millis(500)).await;
        assert!(third.outcome.0.is_some());
        assert_eq!(
            third.settled,
            [Settled {
                sequence_number: 1,
                direction: LossDirection::Unknown
            }],
            "the late reply was seen, so Ping 1 is Unknown, not Reverse"
        );
        assert_eq!(third.reflected, ReflectedCount::Count(3));
        handle.join().unwrap();
    }

    /// Ping 1's late reply arrives only after Ping 2's answer already
    /// settled Ping 1 as Reverse; seeing the stale reply corrects it to
    /// Unknown and hands the correction back with Ping 3's result.
    #[tokio::test]
    async fn a_stale_reply_seen_after_the_fact_corrects_the_settlement() {
        let socket = Arc::new(StdUdpSocket::bind("127.0.0.1:0").unwrap());
        let peer = socket.local_addr().unwrap();
        let server = socket.clone();
        let handle = thread::spawn(move || {
            let mut buf = [0u8; 2048];
            // Ping 0 answered at once (count 0).
            let (n, from) = server.recv_from(&mut buf).unwrap();
            server.send_to(&reply(&buf[..n], 0), from).unwrap();
            // Hold Ping 1's answer (count 1).
            let (n, from) = server.recv_from(&mut buf).unwrap();
            let late = reply(&buf[..n], 1);
            // Ping 2 answered immediately (count 2), before Ping 1's reply.
            let (n2, from2) = server.recv_from(&mut buf).unwrap();
            server.send_to(&reply(&buf[..n2], 2), from2).unwrap();
            // Ping 3 reflected (count 3): send Ping 1's stale reply first,
            // then Ping 3's own answer.
            let (n3, from3) = server.recv_from(&mut buf).unwrap();
            let third = reply(&buf[..n3], 3);
            server.send_to(&late, from).unwrap();
            server.send_to(&third, from3).unwrap();
        });
        let mut session = Session::open(peer).await.unwrap();

        let first = session.ping(Duration::from_millis(250)).await;
        assert!(first.outcome.0.is_some());
        let second = session.ping(Duration::from_millis(60)).await;
        assert!(second.outcome.0.is_none(), "Ping 1 timed out");

        let third = session.ping(Duration::from_millis(500)).await;
        assert!(third.outcome.0.is_some());
        assert_eq!(
            third.settled,
            [Settled {
                sequence_number: 1,
                direction: LossDirection::Reverse
            }],
            "with no stale reply yet, the count alone reads as Reverse"
        );
        assert_eq!(third.reflected, ReflectedCount::Count(3));

        let fourth = session.ping(Duration::from_millis(500)).await;
        assert!(fourth.outcome.0.is_some());
        assert_eq!(
            fourth.settled,
            [Settled {
                sequence_number: 1,
                direction: LossDirection::Unknown
            }],
            "the stale reply corrects the completed settlement"
        );
        assert_eq!(fourth.reflected, ReflectedCount::Count(4));
        handle.join().unwrap();
    }
}
