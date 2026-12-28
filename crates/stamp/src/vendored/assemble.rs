//! Reflected packet assembly (RFC 8762 §4.3). Only the unauthenticated assembler.

use super::clock_format::ClockFormat;
use super::packets::{PacketUnauthenticated, ReflectedPacketUnauthenticated};
use super::time::generate_timestamp;

/// Assembles an unauthenticated reflected packet from a received test packet.
///
/// `rcvt` is the receive timestamp, `ttl` the request's TTL/Hop Limit and
/// `reflector_error_estimate` the reflector's own estimate in wire format.
/// `reflector_seq` replaces the echoed Sequence Number in stateful mode
/// (RFC 8762 §4.3.1).
pub fn assemble_unauth_answer(
    packet: &PacketUnauthenticated,
    cs: ClockFormat,
    rcvt: u64,
    ttl: u8,
    reflector_error_estimate: u16,
    reflector_seq: Option<u32>,
) -> ReflectedPacketUnauthenticated {
    // RFC 8972 §3 Figure 2: the reflected packet carries the Session-Sender
    // Identifier once, in the two octets after the reflector's own Error
    // Estimate. The run after the Session-Sender Error Estimate stays MBZ.
    ReflectedPacketUnauthenticated {
        sess_sender_timestamp: packet.timestamp,
        sess_sender_err_estimate: packet.error_estimate,
        sess_sender_seq_number: packet.sequence_number,
        mbz2: [0; 2],
        sess_sender_ttl: ttl,
        sequence_number: reflector_seq.unwrap_or(packet.sequence_number),
        error_estimate: reflector_error_estimate,
        timestamp: generate_timestamp(cs),
        receive_timestamp: rcvt,
        ssid: packet.ssid,
        mbz3: [0; 3],
    }
}
