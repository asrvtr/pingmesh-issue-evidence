//! Criterion 1: every wire vector upstream publishes round-trips byte for byte, both ways.
//!
//! Upstream captured these with RFC 8972 TLVs after the base packet. We do not parse TLVs
//! (ADR-0013), so a vector round-trips when its base packet decodes and re-encodes to exactly
//! the same octets and the TLV octets behind it are left alone.

use super::fixtures::{ReplyVector, RequestVector, replies, requests};
use crate::{
    AUTH_BASE_SIZE, BasePacket, ClockFormat, ErrorEstimate, PacketAuthenticated,
    PacketUnauthenticated, ReflectedPacketAuthenticated, ReflectedPacketUnauthenticated,
    UNAUTH_BASE_SIZE, assemble_unauth_answer,
};

/// Decodes the base packet, re-encodes it and puts the untouched tail back.
fn round_trip<P: BasePacket>(wire: &[u8]) -> Vec<u8> {
    let packet = P::from_wire(wire).expect("a full base packet");
    let mut again = packet.to_wire().as_ref().to_vec();
    again.extend_from_slice(&wire[P::SIZE..]);
    again
}

#[test]
fn every_upstream_request_vector_round_trips_byte_for_byte() {
    let vectors = requests();
    assert_eq!(vectors.len(), 24, "upstream publishes 24 request vectors");
    for v in &vectors {
        for (which, wire) in [("burst", &v.burst), ("ordinary", &v.ordinary)] {
            let again = if v.auth {
                round_trip::<PacketAuthenticated>(wire)
            } else {
                round_trip::<PacketUnauthenticated>(wire)
            };
            assert_eq!(&again, wire, "{} {which}", v.id);
        }
    }
}

#[test]
fn every_upstream_reply_vector_round_trips_byte_for_byte() {
    let vectors = replies();
    assert_eq!(vectors.len(), 16, "upstream publishes 4 cases of 4 replies");
    for v in &vectors {
        let again = if v.vector.contains("-auth-") {
            round_trip::<ReflectedPacketAuthenticated>(&v.bytes)
        } else {
            round_trip::<ReflectedPacketUnauthenticated>(&v.bytes)
        };
        assert_eq!(again, v.bytes, "{} reply {}", v.vector, v.index);
    }
}

fn request_for<'a>(all: &'a [RequestVector], reply: &ReplyVector) -> &'a RequestVector {
    all.iter()
        .find(|r| r.id == reply.vector)
        .expect("the case names a request vector")
}

/// The unauthenticated requests a reply may be answering: the burst and the ordinary packet.
fn sent_packets(r: &RequestVector) -> [PacketUnauthenticated; 2] {
    [&r.burst, &r.ordinary].map(|w| PacketUnauthenticated::from_bytes(w).unwrap())
}

#[test]
fn a_decoded_request_carries_what_the_vector_says_it_sent() {
    for v in requests().iter().filter(|v| !v.auth) {
        for wire in [&v.burst, &v.ordinary] {
            let p = PacketUnauthenticated::from_bytes(wire).unwrap();
            assert_eq!(p.ssid, v.ssid, "{}", v.id);
            assert_eq!(p.mbz, [0; 28], "{}", v.id);
            let estimate = ErrorEstimate::from_wire(p.error_estimate);
            let want = if v.sender_clock == "PTP" {
                ClockFormat::PTP
            } else {
                ClockFormat::NTP
            };
            assert_eq!(estimate.clock_format(), want, "{}", v.id);
        }
    }
}

#[test]
fn every_unauthenticated_reply_echoes_one_of_its_requests() {
    let all = requests();
    let mut checked = 0;
    for reply in replies().iter().filter(|r| !r.vector.contains("-auth-")) {
        let got = ReflectedPacketUnauthenticated::from_bytes(&reply.bytes).unwrap();
        let echoed = sent_packets(request_for(&all, reply))
            .into_iter()
            .any(|sent| {
                got.sess_sender_seq_number == sent.sequence_number
                    && got.sess_sender_timestamp == sent.timestamp
                    && got.sess_sender_err_estimate == sent.error_estimate
                    && got.ssid == sent.ssid
            });
        assert!(
            echoed,
            "{} reply {} echoes neither request",
            reply.vector, reply.index
        );
        checked += 1;
    }
    assert_eq!(checked, 8);
}

/// Assembling a reply from the request, with the receive time, TTL, error estimate and sequence
/// number the upstream reflector used, reproduces the upstream reflector's reply octet for octet.
/// Only the reply's own send time comes from the clock, so the test sets it from the vector.
#[test]
fn assembling_a_reply_reproduces_upstreams_reflector_stateless_and_stateful() {
    let all = requests();
    let mut stateless = 0;
    let mut stateful = 0;
    for reply in replies().iter().filter(|r| !r.vector.contains("-auth-")) {
        let want = ReflectedPacketUnauthenticated::from_bytes(&reply.bytes).unwrap();
        let clock = if reply.reflector_clock == "PTP" {
            ClockFormat::PTP
        } else {
            ClockFormat::NTP
        };
        let sent = sent_packets(request_for(&all, reply))
            .into_iter()
            .find(|s| s.sequence_number == want.sess_sender_seq_number)
            .expect("an echoed request");
        let reflector_seq = reply.stateful.then_some(want.sequence_number);
        let mut got = assemble_unauth_answer(
            &sent,
            clock,
            want.receive_timestamp,
            want.sess_sender_ttl,
            want.error_estimate,
            reflector_seq,
        );
        got.timestamp = want.timestamp;
        assert_eq!(got, want, "{} reply {}", reply.vector, reply.index);
        assert_eq!(got.to_bytes()[..], reply.bytes[..UNAUTH_BASE_SIZE]);
        if reply.stateful {
            stateful += 1;
        } else {
            assert_eq!(
                want.sequence_number, sent.sequence_number,
                "stateless echoes the sequence"
            );
            stateless += 1;
        }
    }
    assert_eq!((stateless, stateful), (4, 4));
}

#[test]
fn a_stateful_reflector_numbers_its_own_replies_and_a_stateless_one_echoes_the_sender() {
    let sent = PacketUnauthenticated::from_bytes(&requests()[0].burst).unwrap();
    let stateless = assemble_unauth_answer(&sent, ClockFormat::NTP, 1, 64, 0x8001, None);
    let stateful = assemble_unauth_answer(&sent, ClockFormat::NTP, 1, 64, 0x8001, Some(1234));
    assert_eq!(stateless.sequence_number, sent.sequence_number);
    assert_eq!(stateful.sequence_number, 1234);
    // Either way the sender's own sequence number is echoed, which is what tells loss apart.
    assert_eq!(stateless.sess_sender_seq_number, sent.sequence_number);
    assert_eq!(stateful.sess_sender_seq_number, sent.sequence_number);
}

#[test]
fn base_packet_sizes_are_the_rfc_sizes() {
    assert_eq!(UNAUTH_BASE_SIZE, 44);
    assert_eq!(AUTH_BASE_SIZE, 112);
}
