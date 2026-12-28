//! TCP Pings: a handshake with the peer Agent's listener.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use pingmesh_export::LostCause;
use socket2::{Domain, Socket, Type};
use tokio::net::TcpStream;
use tokio::time::Instant;

/// One TCP Ping to `addr`: a fresh socket, so the kernel picks a fresh
/// ephemeral source port, timed from connect start (SYN) to handshake
/// completion (SYN-ACK). Returns the RTT, or None if unanswered within
/// `timeout` (timed out, refused or failed in flight), the source port
/// the handshake used (None if the kernel did not say), and why it was lost.
/// Err if the socket could not even be set up, so no Ping was sent.
pub async fn ping(addr: SocketAddr, timeout: Duration) -> io::Result<Outcome> {
    let (connected, port, cause) = connect(addr, timeout).await?;
    Ok((connected.map(|(_stream, rtt)| rtt), port, cause))
}

/// A Ping's result: RTT if answered, the flow's port, and the cause if lost.
pub type Outcome = (Option<Duration>, Option<u16>, Option<LostCause>);

/// Sorts an errno from a connect into a [`LostCause`].
pub fn cause_of(e: &io::Error) -> LostCause {
    match e.raw_os_error() {
        Some(libc::ECONNREFUSED) | Some(libc::ECONNRESET) => LostCause::Refused,
        Some(libc::EHOSTUNREACH) | Some(libc::ENETUNREACH) | Some(libc::EHOSTDOWN)
        | Some(libc::ENETDOWN) => LostCause::Unreachable,
        _ => LostCause::Local,
    }
}

/// The handshake of a TCP Ping (see [`ping`]): the connected stream and the
/// handshake's RTT if it completed within `timeout`, the source port, and
/// why it did not complete. The stream closes with a reset when dropped.
pub async fn connect(
    addr: SocketAddr,
    timeout: Duration,
) -> io::Result<(Option<(TcpStream, Duration)>, Option<u16>, Option<LostCause>)> {
    let domain = match addr {
        SocketAddr::V4(_) => Domain::IPV4,
        SocketAddr::V6(_) => Domain::IPV6,
    };
    let socket = Socket::new(domain, Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    // Close with RST, so Pings at 1/s per Pair leave no TIME_WAIT behind.
    socket.set_linger(Some(Duration::ZERO))?;
    let start = Instant::now();
    // A non-blocking connect sends the SYN and returns at once; the kernel
    // has picked the source port by then.
    match socket.connect(&addr.into()) {
        Ok(()) => {}
        Err(e) if e.raw_os_error() == Some(libc::EINPROGRESS) => {}
        // Failed before anything was sent: this Probe's own stack.
        Err(e) => {
            let cause = match cause_of(&e) {
                LostCause::Unreachable => LostCause::Unreachable,
                _ => LostCause::Local,
            };
            return Ok((None, source_port(&socket), Some(cause)));
        }
    }
    let port = source_port(&socket);
    let stream = TcpStream::from_std(socket.into())?;
    let done = tokio::time::timeout(timeout, stream.writable()).await;
    let rtt = start.elapsed();
    if !matches!(done, Ok(Ok(()))) {
        return Ok((None, port, Some(LostCause::Timeout)));
    }
    // Writable means the handshake finished, or failed (e.g. refused).
    match stream.take_error() {
        Ok(None) if stream.peer_addr().is_ok() => Ok((Some((stream, rtt)), port, None)),
        Ok(Some(e)) => Ok((None, port, Some(cause_of(&e)))),
        _ => Ok((None, port, Some(LostCause::Local))),
    }
}

fn source_port(socket: &Socket) -> Option<u16> {
    let port = socket.local_addr().ok()?.as_socket()?.port();
    (port != 0).then_some(port)
}
