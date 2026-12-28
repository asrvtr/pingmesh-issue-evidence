//! ICMP Pings: an echo request, answered by the peer's kernel.
//!
//! Each Ping opens its own socket, connected to the peer, so it only sees
//! that peer's packets. It prefers an unprivileged ICMP datagram socket
//! (allowed by `net.ipv4.ping_group_range`, for both families) and falls
//! back to a raw socket (needs CAP_NET_RAW). Replies are matched by sequence
//! number and a token unique to the Ping, not by echo id: a datagram
//! socket's kernel rewrites the id.
//!
//! IPv4 and IPv6 differ only in the echo types (8/0 for ICMP, 128/129 for
//! ICMPv6), in who computes the checksum (the kernel always does for
//! ICMPv6, on datagram and raw sockets alike), and in what a raw socket
//! reads (ICMPv4 comes with its IP header, ICMPv6 does not).
//!
//! The socket is driven through tokio's `UdpSocket`, which only needs a
//! connected datagram-style fd: `send` and `recv` work the same on ICMP
//! datagram and raw sockets.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::time::Instant;

/// What differs between ICMP over IPv4 and ICMPv6.
struct Flavour {
    domain: Domain,
    protocol: Protocol,
    echo_request: u8,
    echo_reply: u8,
    /// The sender fills in the checksum (ICMPv4); the kernel does for ICMPv6.
    sender_checksums: bool,
    /// A raw socket reads the IP header too (IPv4 only).
    raw_reads_ip_header: bool,
}

const ICMPV4: Flavour = Flavour {
    domain: Domain::IPV4,
    protocol: Protocol::ICMPV4,
    echo_request: 8,
    echo_reply: 0,
    sender_checksums: true,
    raw_reads_ip_header: true,
};

const ICMPV6: Flavour = Flavour {
    domain: Domain::IPV6,
    protocol: Protocol::ICMPV6,
    echo_request: 128,
    echo_reply: 129,
    sender_checksums: false,
    raw_reads_ip_header: false,
};
/// Bytes of payload: the Ping's token.
const TOKEN_LEN: usize = 16;

static NEXT_PING: AtomicU32 = AtomicU32::new(0);

/// One ICMP Ping to `addr`, timed from sending the echo request to
/// receiving its reply. The RTT is None if unanswered within `timeout` (or
/// the request could not be sent, e.g. a local firewall dropped it). Also
/// returns the echo identifier the request went out with: on a datagram
/// socket the kernel's identifier for that socket (its "port", read back
/// after sending; None if it has none yet), on a raw socket the one this
/// Agent wrote (its process id). Err if no socket could be set up (e.g. the
/// host has no IPv6), so no Ping was sent.
pub async fn ping(addr: IpAddr, timeout: Duration) -> io::Result<crate::tcp::Outcome> {
    let flavour = if addr.is_ipv4() { &ICMPV4 } else { &ICMPV6 };
    let (socket, raw) = open(flavour)?;
    socket.set_nonblocking(true)?;
    socket.connect(&SocketAddr::new(addr, 0).into())?;
    let socket = UdpSocket::from_std(socket.into())?;

    let n = NEXT_PING.fetch_add(1, Ordering::Relaxed);
    let seq = n as u16;
    let token = token(n);
    let raw_id = std::process::id() as u16;
    let request = echo_request(flavour, raw_id, seq, &token);

    let start = Instant::now();
    let exchange = async {
        socket.send(&request).await?;
        let mut buf = [0u8; 1500];
        loop {
            let len = socket.recv(&mut buf).await?;
            if is_reply(flavour, &buf[..len], raw, seq, &token) {
                return io::Result::Ok(start.elapsed());
            }
        }
    };
    let (rtt, cause) = match tokio::time::timeout(timeout, exchange).await {
        Ok(Ok(rtt)) => (Some(rtt), None),
        // The send or receive failed: this stack, or an ICMP error from the path.
        Ok(Err(e)) => (None, Some(crate::tcp::cause_of(&e))),
        Err(_) => (None, Some(pingmesh_export::LostCause::Timeout)),
    };
    let id = if raw {
        Some(raw_id)
    } else {
        // A datagram ICMP socket's local "port" is its echo identifier.
        socket
            .local_addr()
            .ok()
            .map(|a| a.port())
            .filter(|&id| id != 0)
    };
    Ok((rtt, id, cause))
}

/// An ICMP socket of this flavour, and whether it is raw.
fn open(f: &Flavour) -> io::Result<(Socket, bool)> {
    match Socket::new(f.domain, Type::DGRAM, Some(f.protocol)) {
        Ok(socket) => Ok((socket, false)),
        Err(_) => Ok((Socket::new(f.domain, Type::RAW, Some(f.protocol))?, true)),
    }
}

/// A token no other Ping from this host is likely to carry.
fn token(n: u32) -> [u8; TOKEN_LEN] {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut token = [0u8; TOKEN_LEN];
    token[..4].copy_from_slice(&std::process::id().to_be_bytes());
    token[4..8].copy_from_slice(&n.to_be_bytes());
    token[8..].copy_from_slice(&nanos.to_be_bytes());
    token
}

fn echo_request(f: &Flavour, id: u16, seq: u16, token: &[u8; TOKEN_LEN]) -> Vec<u8> {
    let mut packet = vec![f.echo_request, 0, 0, 0];
    packet.extend_from_slice(&id.to_be_bytes());
    packet.extend_from_slice(&seq.to_be_bytes());
    packet.extend_from_slice(token);
    if f.sender_checksums {
        let sum = checksum(&packet);
        packet[2..4].copy_from_slice(&sum.to_be_bytes());
    }
    packet
}

/// Whether `packet` (with its IPv4 header if read from a raw ICMPv4
/// socket) is the echo reply to the Ping `seq` carrying `token`.
fn is_reply(f: &Flavour, packet: &[u8], raw: bool, seq: u16, token: &[u8; TOKEN_LEN]) -> bool {
    let icmp = if raw && f.raw_reads_ip_header {
        let Some(&first) = packet.first() else {
            return false;
        };
        match packet.get(usize::from(first & 0x0f) * 4..) {
            Some(icmp) => icmp,
            None => return false,
        }
    } else {
        packet
    };
    icmp.len() >= 8 + TOKEN_LEN
        && icmp[0] == f.echo_reply
        && icmp[1] == 0
        && icmp[6..8] == seq.to_be_bytes()
        && icmp[8..8 + TOKEN_LEN] == token[..]
}

/// The Internet checksum (RFC 1071).
fn checksum(bytes: &[u8]) -> u16 {
    let mut sum: u32 = bytes
        .chunks(2)
        .map(|c| u32::from(u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)])))
        .sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}
