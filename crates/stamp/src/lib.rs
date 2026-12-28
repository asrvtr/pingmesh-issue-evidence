//! STAMP (RFC 8762) test and reflected packets, as bytes.
//!
//! This crate encodes and decodes the unauthenticated Session-Sender test packet and the
//! Session-Reflector reply, the NTP/PTP timestamp format with its era rollover, and the error
//! estimate. It owns no sockets and no scheduling: it turns values into byte buffers and back,
//! and whoever calls it decides when a packet goes out (ADR-0013, ADR-0014).
//!
//! The codec itself is borrowed from `stamp-suite` and lives in the `vendored` module; read
//! `src/vendored/README.md` before touching it. Nothing here carries RFC 8972 TLVs. A packet
//! with octets after the base packet reads as its base packet; the rest is not interpreted.
//!
//! Reading a reply: [`ReflectedPacketUnauthenticated::from_bytes`] insists on 44 octets, and
//! [`ReflectedPacketUnauthenticated::from_bytes_lenient`] zero-fills a short one, which is what
//! RFC 8762 §4.6 asks of a Session-Sender talking to a TWAMP-Light reflector (41 octets).
//!
//! Reflecting: [`assemble_unauth_answer`] builds the reply. Pass `None` for the reflector
//! sequence number to be stateless (echo the sender's), or `Some(n)` from a per-session counter
//! to be stateful.

mod timestamp;
mod vendored;

pub use timestamp::{unix_nanos, wire_timestamp};
pub use vendored::assemble::assemble_unauth_answer;
pub use vendored::clock_format::ClockFormat;
pub use vendored::error_estimate::{ErrorEstimate, ErrorEstimateError};
pub use vendored::packets::{
    AUTH_BASE_SIZE, BasePacket, PacketAuthenticated, PacketError, PacketUnauthenticated,
    ReflectedPacketAuthenticated, ReflectedPacketUnauthenticated, UNAUTH_BASE_SIZE,
};
pub use vendored::time::generate_timestamp;

#[cfg(test)]
mod tests;
