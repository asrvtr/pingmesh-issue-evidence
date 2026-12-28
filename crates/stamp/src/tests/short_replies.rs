//! Criterion 2: a reply shorter than a full STAMP packet is read without error (RFC 8762 §4.6).
//!
//! A TWAMP-Light reflector sends the RFC 5357 reply, which is 41 octets, not 44.

use super::fixtures::replies;
use crate::{PacketError, ReflectedPacketUnauthenticated, UNAUTH_BASE_SIZE};

/// The shortest reply RFC 5357 allows: everything up to and including the sender's TTL.
const TWAMP_LIGHT_REPLY_SIZE: usize = 41;

fn open_replies() -> Vec<Vec<u8>> {
    replies()
        .into_iter()
        .filter(|r| !r.vector.contains("-auth-"))
        .map(|r| r.bytes)
        .collect()
}

#[test]
fn a_41_octet_twamp_light_reply_reads_as_the_full_reply_does() {
    for full in open_replies() {
        let want = ReflectedPacketUnauthenticated::from_bytes(&full).unwrap();
        let got =
            ReflectedPacketUnauthenticated::from_bytes_lenient(&full[..TWAMP_LIGHT_REPLY_SIZE]);
        assert_eq!(got, want);
    }
}

#[test]
fn a_reply_cut_at_any_length_reads_without_error_and_missing_octets_are_zero() {
    for full in open_replies() {
        for len in 0..=UNAUTH_BASE_SIZE {
            let cut = &full[..len];
            let (got, canonical) =
                ReflectedPacketUnauthenticated::from_bytes_lenient_with_canonical(cut);
            assert_eq!(&canonical[..len], cut, "len {len}");
            assert!(canonical[len..].iter().all(|b| *b == 0), "len {len}");
            assert_eq!(got.to_bytes(), canonical, "len {len}");
        }
    }
}

#[test]
fn the_strict_reader_still_refuses_a_short_reply_so_the_choice_is_ours() {
    let full = &open_replies()[0];
    for len in 0..UNAUTH_BASE_SIZE {
        assert_eq!(
            ReflectedPacketUnauthenticated::from_bytes(&full[..len]),
            Err(PacketError::BufferTooSmall {
                expected: UNAUTH_BASE_SIZE,
                actual: len
            }),
        );
    }
}

#[test]
fn a_reply_with_octets_after_the_base_packet_reads_the_base_packet() {
    // 156-octet replies carry TLVs; the lenient reader reads the base and ignores the rest.
    let long = open_replies()
        .into_iter()
        .find(|r| r.len() > UNAUTH_BASE_SIZE)
        .unwrap();
    let want = ReflectedPacketUnauthenticated::from_bytes(&long[..UNAUTH_BASE_SIZE]).unwrap();
    assert_eq!(
        ReflectedPacketUnauthenticated::from_bytes_lenient(&long),
        want
    );
    assert_eq!(ReflectedPacketUnauthenticated::from_bytes(&long), Ok(want));
}

#[test]
fn an_empty_buffer_reads_as_an_all_zero_reply() {
    let got = ReflectedPacketUnauthenticated::from_bytes_lenient(&[]);
    assert_eq!(got.to_bytes(), [0; UNAUTH_BASE_SIZE]);
}

#[test]
fn the_reflector_can_answer_a_request_shorter_than_a_full_packet() {
    // The request side of the same rule: a TWAMP-Light sender's 14-octet packet is enough.
    use crate::{ClockFormat, PacketUnauthenticated, assemble_unauth_answer};
    let mut wire = [0u8; 14];
    wire[3] = 9; // sequence number
    wire[4..12].copy_from_slice(&0x1122_3344_5566_7788u64.to_be_bytes());
    wire[12..14].copy_from_slice(&0x8001u16.to_be_bytes());
    let sent = PacketUnauthenticated::from_bytes_lenient(&wire);
    let reply = assemble_unauth_answer(&sent, ClockFormat::NTP, 5, 64, 0x8001, None);
    assert_eq!(reply.sess_sender_seq_number, 9);
    assert_eq!(reply.sess_sender_timestamp, 0x1122_3344_5566_7788);
    assert_eq!(reply.sess_sender_err_estimate, 0x8001);
}
