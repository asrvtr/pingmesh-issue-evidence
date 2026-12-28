//! The contract between Agent and Controller.
//!
//! `pingmesh agent export --since <cursor>` writes newline-delimited JSON:
//! one [`ExportLine::Window`] per complete Window after the cursor, then
//! exactly one [`ExportLine::Cursor`] as the last line. The same cursor
//! always yields the same Windows (while they are still buffered).
//!
//! `pingmesh agent apply-config` reads one [`AgentConfig`] as JSON on stdin.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

mod attribution;
pub mod config_pull;
pub mod dest;
pub mod mtr;
pub mod trace_outbox;
pub mod versions;
pub use attribution::{Attributor, ReflectedCount, Settled};
pub use config_pull::{
    ConfigEnvelope, ConfigError, ConfigSigner, ConfigSourceState, GenerationDecision, TrustedKeys,
    VerifiedConfig, decide_generation,
};
pub use trace_outbox::{
    EARLY_ORIGIN, MAX_OUTBOX_BYTES, MAX_OUTBOX_ENTRIES, MAX_OUTBOX_ENTRY_BYTES,
    MAX_OUTBOX_EXPORT_ENTRIES, OUTBOX_FORMAT, OUTBOX_TTL_SECS, TraceExportLine, TraceOutboxEntry,
    early_trace_id, family_from_number, family_number, parse_outbox_cursor,
};
pub use versions::{DecodeError, decode_line, decode_line_among, decode_window};

/// Version of the export format. A Controller reads the current version and
/// the one before it ([`decode_line`]). [`versions`] (and ADR-0005) says
/// which changes need a bump and how to make one.
///
/// Version 2 added [`Protocol::Stamp`] and made a protocol name this build
/// does not know read as [`Protocol::Unknown`]. A Controller that does not
/// know a protocol cannot read the Window that names it, so adding one is
/// not additive (ADR-0013): the Controllers have to learn it before any
/// Agent sends it. Version 1 (the first released one) gained [`Window::lost_pings`] without a bump: the field is
/// additive both ways. A Controller reads a Window without it as having no
/// lost-Ping records (`#[serde(default)]`), and a Controller that predates
/// it ignores it (no Window type denies unknown fields), so mixed fleets
/// keep working. A bump would only make a Controller of the previous
/// version reject the new Agents' Windows. [`Window::health`] was added the
/// same way, and so were ticket 28's [`PairWindow::reflected`] and
/// [`LostPing::direction`]: both are new optional fields that an older
/// Controller ignores and that a newer one reads as `None` when they are
/// missing, and neither changes what any field already meant. Ticket 29's
/// [`PairWindow::forward_histogram`] and [`PairWindow::reverse_histogram`]
/// are two more, left out of the line when empty.
pub const FORMAT_VERSION: u32 = 2;

/// Every Window covers this many seconds and starts on a multiple of it
/// (Unix time), i.e. Windows are aligned to the wall-clock minute.
pub const WINDOW_SECS: i64 = 60;

/// Upper bound on a stored/returned trace `path_error` (issue #68).
pub const MAX_PATH_ERROR_BYTES: usize = 512;

/// Upper bound on probes per hop in an Agent trace.
pub const MAX_TRACE_COUNT: u32 = 100;

/// Truncates an error message to at most [`MAX_PATH_ERROR_BYTES`] bytes on a
/// UTF-8 character boundary. Used by both the Agent and the Controller so a
/// long mtr stderr line cannot bloat a trace row or the Pair page.
pub fn bound_path_error(error: &str) -> String {
    if error.len() <= MAX_PATH_ERROR_BYTES {
        return error.to_string();
    }
    let mut end = MAX_PATH_ERROR_BYTES;
    while !error.is_char_boundary(end) {
        end -= 1;
    }
    error[..end].to_string()
}

/// Monotonic offsets in milliseconds from the start of one trace. The Agent
/// records when the fixed-TTL destination probe and the path report began and
/// ended, and which measurement order it used. Additive: old Agent JSON and
/// stored rows have no timing object.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TraceTiming {
    pub dest_probe_start_ms: u64,
    pub dest_probe_end_ms: u64,
    pub path_report_start_ms: u64,
    pub path_report_end_ms: u64,
    pub measurement_order: String,
}

/// One line of `export` output.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExportLine {
    Window(Window),
    Cursor { cursor: String },
}

/// One source Probe's summary of one minute of Pings.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Window {
    pub version: u32,
    /// The source Probe, identified by its Metro.
    pub metro: String,
    /// Window start, Unix seconds, a multiple of [`WINDOW_SECS`].
    pub start: i64,
    pub pairs: Vec<PairWindow>,
    /// One record per Ping sent in this Window that was never answered,
    /// over every Pair, Mesh and protocol, in time order. For each Pair
    /// there are `sent - answered` of them. Absent (empty) in Windows from
    /// Agents that predate lost-Ping records, and left out when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lost_pings: Vec<LostPing>,
    /// The Probe's own health over this Window. Absent in Windows from
    /// Agents that predate it, and when the Agent could not sample it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<ProbeHealth>,
}

/// Readings of a Probe's own VM over one Window: what lets an operator
/// rule the host out before blaming the network. Each reading is absent if
/// the Agent could not take it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct ProbeHealth {
    /// CPU time the hypervisor took from this VM during the Window, as a
    /// percentage of all CPU time of all its CPUs (0 to 100), from
    /// `/proc/stat`. Over the Controller's threshold (10% by default) makes
    /// the Probe Host-suspect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steal_pct: Option<f64>,
    /// The 1-minute load average at the end of the Window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load1: Option<f64>,
    /// The system clock's offset from its time source in milliseconds
    /// (positive: the clock is ahead), from chrony's tracking report at the
    /// end of the Window. Absent while chrony reports the clock is not
    /// synchronised or cannot be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock_offset_ms: Option<f64>,
}

/// Why a Ping counts as lost, as the sending Agent saw it. Tells a path
/// problem from a host problem: `timeout` and `unreachable` are the network
/// (or a firewall dropping silently), `refused` is the peer's host answering
/// with a reset, `local` is this Probe's own stack failing to send.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum LostCause {
    /// No answer within the Agent's timeout.
    Timeout,
    /// The peer's host reset the connection (connection refused or reset).
    Refused,
    /// An ICMP "unreachable" for the Ping came back from the path.
    Unreachable,
    /// This Probe could not send it (no route, no buffers, no free port...).
    Local,
}

impl LostCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Refused => "refused",
            Self::Unreachable => "unreachable",
            Self::Local => "local",
        }
    }
}

/// Which direction a lost STAMP Ping went missing in (ADR-0013).
///
/// The far Probe's Session-Reflector counts the Pings it has reflected on
/// a session and says so in every answer, so the gap in its count can be
/// compared with the gap in this Probe's own numbering: a Ping the far
/// Probe never counted went missing on the way out, and one it counted
/// whose answer never arrived went missing on the way back.
///
/// [`LossDirection::Unknown`] is a real answer and the default, not a
/// missing one: two cases cannot be told apart by any count and are never
/// guessed at. A Ping lost as the last of its Window has no later answer
/// to settle it, and inside a run of consecutive losses the count says how
/// many got through but not which. Direction is evidence on the Pair page;
/// it changes no Pair's state (ADR-0013).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum LossDirection {
    /// The far Probe never saw it: lost on the way out.
    Forward,
    /// The far Probe saw it and the answer never came back.
    Reverse,
    /// It cannot be told from what came back, and is not guessed at.
    Unknown,
}

impl LossDirection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Forward => "forward",
            Self::Reverse => "reverse",
            Self::Unknown => "unknown",
        }
    }
}

/// One Ping that was sent and never answered within the Agent's timeout.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct LostPing {
    /// When the Ping was sent, Unix milliseconds; inside its Window.
    pub at_ms: i64,
    /// Destination Probe's Metro.
    pub dst: String,
    pub family: Family,
    pub protocol: Protocol,
    /// The flow the Ping used, so that loss hitting only some flows (an
    /// ECMP path black-hole) shows up as loss on some ports only:
    /// - TCP and Payload: the ephemeral source port of its handshake;
    /// - ICMP: the echo identifier of its request as sent (the kernel's
    ///   per-socket identifier on an unprivileged ICMP socket, the Agent's
    ///   process id on a raw one).
    ///
    /// `None` when the Agent could not tell.
    #[serde(default)]
    pub src_port: Option<u16>,
    /// Why it was lost. Absent from Agents that predate it (and not
    /// written when unknown), so older Controllers read the record as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<LostCause>,
    /// Which direction it went missing in, for the one protocol that can
    /// tell: STAMP (ADR-0013). Every lost STAMP Ping carries one, and
    /// [`LossDirection::Unknown`] where it cannot be told.
    ///
    /// `None` is not "unknown": it is a record with no direction in it at
    /// all — a TCP, ICMP or Payload Ping, none of which can tell, or a
    /// record from an Agent that predates this field. Additive both ways
    /// (ADR-0005), like `cause` before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<LossDirection>,
}

/// Pings from the Window's source Probe to one destination, for one address
/// family and protocol.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PairWindow {
    /// Destination Probe's Metro.
    pub dst: String,
    pub family: Family,
    pub protocol: Protocol,
    pub sent: u32,
    pub answered: u32,
    /// RTT histogram of answered Pings, sparse: `[bucket_index, count]`
    /// pairs for the non-empty buckets only, in ascending index order
    /// (indexes below [`BUCKETS`], see [`bucket_index`]). Counts sum to
    /// `answered`. Build with [`sparse_from_rtts`] or [`sparse_from_dense`],
    /// read back with [`dense_from_sparse`], check with [`check_sparse`].
    pub histogram: Vec<(u32, u32)>,
    /// STAMP only: how many of this Window's Pings the far Probe's
    /// Session-Reflector is known to have reflected, from the count it
    /// carries in every answer (ADR-0013). The summary beside the Ping by
    /// Ping [`LostPing::direction`]: `sent - reflected` went missing on
    /// the way out.
    ///
    /// It is a floor, not a total. Only an answer that comes back carries
    /// the count, so the Pings sent after the last answered one of the
    /// Window are not covered by it, and `answered <= reflected <= sent`.
    /// `None` where there is nothing to say: another protocol, a Window
    /// whose STAMP Pings went entirely unanswered (where the count says
    /// nothing at all), or an Agent that predates the field. Additive both
    /// ways (ADR-0005).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reflected: Option<u32>,
    /// STAMP only: the Forward delay of this Window's answered Pings, as a
    /// sparse histogram in the round-trip histogram's own encoding and
    /// bucket edges, so that it merges (into the hourly rollups, into a
    /// Baseline) exactly as that one does. A percentile could not.
    ///
    /// Forward is `T2 - T1`: the far Probe's receive time on the far
    /// Probe's clock, less this Probe's send time on this Probe's. With
    /// `delta` the far clock less this one, that is the Forward path's
    /// delay **plus `delta`**. **It is not a one-way latency.** What is
    /// meaningful is how it moves: `delta` drifts slowly and shifts every
    /// reading of a direction together, so a step in this histogram that
    /// is not matched in [`PairWindow::reverse_histogram`] is a change in
    /// the Forward path (ADR-0015). The absolute figure needs the two
    /// Probes' clock offsets and is published separately, gated.
    ///
    /// A reading below zero — the clocks disagreeing by more than the
    /// path's delay — is counted in the lowest bucket, as the last bucket
    /// takes everything above it: a histogram of delays has no bucket for
    /// less than nothing.
    ///
    /// Counts sum to the number of answered Pings whose timestamps could
    /// be read, which is at most `answered` (a Session-Reflector whose
    /// timestamps cannot be believed gives no reading, and the round-trip
    /// histogram counts that Ping all the same) and equals the count of
    /// [`PairWindow::reverse_histogram`], the two being read off the same
    /// Pings. Empty for every other protocol, for a Window nothing
    /// answered, and from an Agent that predates it; left out of the line
    /// when empty, so an Agent with nothing to say writes the bytes it
    /// wrote before and the export stays at version 2 (ADR-0005).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forward_histogram: Vec<(u32, u32)>,
    /// STAMP only: the Reverse delay, `T4 - T3`: this Probe's receive time
    /// less the far Probe's send time, which is the Reverse path's delay
    /// **minus `delta`** (see [`PairWindow::forward_histogram`], whose
    /// every property this shares). The two readings of one Ping sum to
    /// its corrected round-trip time, `delta` cancelling.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reverse_histogram: Vec<(u32, u32)>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Family {
    Ipv4,
    Ipv6,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Tcp,
    Icmp,
    Payload,
    /// STAMP (RFC 8762), the fourth protocol (ADR-0013). Named in the
    /// export from format version 2.
    Stamp,
    /// A protocol this build does not know: what any other name reads as, so
    /// that a protocol added later is not another format bump (ADR-0005). A
    /// Controller ignores what carries it. It is never written: serializing
    /// it is an error, so it cannot turn into a real protocol on the way out.
    #[serde(other, skip_serializing)]
    Unknown,
}

impl Protocol {
    /// Every protocol this build knows, in display order.
    pub const KNOWN: [Protocol; 4] = [
        Protocol::Tcp,
        Protocol::Icmp,
        Protocol::Payload,
        Protocol::Stamp,
    ];

    /// The name the export and the Controller's URLs and storage use:
    /// lowercase, e.g. `"stamp"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Protocol::Tcp => "tcp",
            Protocol::Icmp => "icmp",
            Protocol::Payload => "payload",
            Protocol::Stamp => "stamp",
            Protocol::Unknown => "unknown",
        }
    }

    /// The name a person reads on a toggle or a chart: `"TCP"`, `"STAMP"`.
    pub fn label(self) -> &'static str {
        match self {
            Protocol::Tcp => "TCP",
            Protocol::Icmp => "ICMP",
            Protocol::Payload => "Payload",
            Protocol::Stamp => "STAMP",
            Protocol::Unknown => "Unknown",
        }
    }

    /// False for [`Protocol::Unknown`] only.
    pub fn is_known(self) -> bool {
        self != Protocol::Unknown
    }
}

/// The UDP port STAMP Pings use when a config does not name one (ADR-0013).
pub const DEFAULT_UDP_PORT: u16 = 7071;

fn default_udp_port() -> u16 {
    DEFAULT_UDP_PORT
}

/// Configuration pushed to an Agent by `apply-config`. Replaces the previous one.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AgentConfig {
    /// This Agent's own Metro (its Probe identity).
    pub metro: String,
    /// TCP port every Agent listens on and pings its peers at.
    pub tcp_port: u16,
    /// UDP port every Agent sends its STAMP Pings to and reflects them on
    /// (ADR-0013): a high port, not the privileged 862 RFC 8762 names, so
    /// the Agent needs no capability for it. Absent in configs from before
    /// STAMP, which then read as [`DEFAULT_UDP_PORT`].
    #[serde(default = "default_udp_port")]
    pub udp_port: u16,
    pub peers: Vec<Peer>,
    /// Tunable limits. Absent in configs from before they existed.
    #[serde(default)]
    pub limits: Limits,
    /// The Probe's host firewall (ADR-0006). `None` (absent) means off:
    /// the Agent removes its nftables table. Absent in configs from before
    /// it existed, and left out when off, so older Agents (which ignore
    /// it) read the rest of the config as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firewall: Option<HostFirewall>,
    /// Opt in to Agent-triggered early traces (issue #68 Release B1).
    /// Absent/false disables early traces; only a Controller canary sets
    /// `Some(true)`. Old Agents ignore the additive field and old Controllers
    /// never send it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub early_traces: Option<bool>,
}

/// What a Probe's host firewall lets in (spec, "Firewall"). The Agent turns
/// it into one nftables table it owns, `inet pingmesh`, whose input chain
/// drops by default and accepts, for IPv4 and IPv6:
/// - established and related traffic, loopback, and ICMP and ICMPv6
///   (neighbour discovery included) from anywhere;
/// - the config's `tcp_port` (the Agent's) and its `udp_port` (STAMP) from
///   its peers' addresses only;
/// - `ssh_port` from `controller_ips` and `admin_cidrs` only.
///
/// `apply-config` refuses (keeping the previous rules and config) a
/// firewall that would not let SSH in from the session that pushed it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HostFirewall {
    /// The Controllers' addresses, both families.
    pub controller_ips: Vec<IpAddr>,
    /// Further ranges SSH is open to, e.g. operators' networks.
    #[serde(default)]
    pub admin_cidrs: Vec<Cidr>,
    /// The port sshd listens on.
    #[serde(default = "default_ssh_port")]
    pub ssh_port: u16,
}

fn default_ssh_port() -> u16 {
    22
}

impl HostFirewall {
    /// Whether this firewall lets in SSH from `addr`.
    pub fn admits_ssh_from(&self, addr: IpAddr) -> bool {
        let addr = addr.to_canonical();
        self.controller_ips
            .iter()
            .any(|ip| ip.to_canonical() == addr)
            || self.admin_cidrs.iter().any(|c| c.contains(addr))
    }
}

/// An address range, written `address/prefix-length` (e.g. `192.0.2.0/24`
/// or `2001:db8::/32`); a bare address means just that address. Bits past
/// the prefix are cleared when parsed, so `192.0.2.7/24` is `192.0.2.0/24`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Cidr {
    network: IpAddr,
    prefix_len: u8,
}

impl Cidr {
    /// The range's first address.
    pub fn network(&self) -> IpAddr {
        self.network
    }

    pub fn prefix_len(&self) -> u8 {
        self.prefix_len
    }

    /// Whether `addr` is in the range (an IPv4-mapped IPv6 address counts
    /// as its IPv4 address).
    pub fn contains(&self, addr: IpAddr) -> bool {
        match (self.network, addr.to_canonical()) {
            (IpAddr::V4(net), IpAddr::V4(a)) => mask4(a, self.prefix_len) == u32::from(net),
            (IpAddr::V6(net), IpAddr::V6(a)) => mask6(a, self.prefix_len) == u128::from(net),
            _ => false,
        }
    }
}

fn mask4(a: Ipv4Addr, len: u8) -> u32 {
    u32::from(a)
        .checked_shr(32 - u32::from(len))
        .unwrap_or(0)
        .checked_shl(32 - u32::from(len))
        .unwrap_or(0)
}

fn mask6(a: Ipv6Addr, len: u8) -> u128 {
    u128::from(a)
        .checked_shr(128 - u32::from(len))
        .unwrap_or(0)
        .checked_shl(128 - u32::from(len))
        .unwrap_or(0)
}

impl FromStr for Cidr {
    type Err = String;

    fn from_str(s: &str) -> Result<Cidr, String> {
        let (addr, len) = match s.split_once('/') {
            Some((a, l)) => (a, Some(l)),
            None => (s, None),
        };
        let addr: IpAddr = addr
            .trim()
            .parse()
            .map_err(|_| format!("{s:?} is not an address range (e.g. 192.0.2.0/24)"))?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix_len = match len {
            None => max,
            Some(l) => l
                .trim()
                .parse::<u8>()
                .ok()
                .filter(|l| *l <= max)
                .ok_or_else(|| format!("{s:?}: the prefix length must be 0 to {max}"))?,
        };
        let network = match addr {
            IpAddr::V4(a) => IpAddr::V4(Ipv4Addr::from(mask4(a, prefix_len))),
            IpAddr::V6(a) => IpAddr::V6(Ipv6Addr::from(mask6(a, prefix_len))),
        };
        Ok(Cidr {
            network,
            prefix_len,
        })
    }
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.network, self.prefix_len)
    }
}

impl Serialize for Cidr {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Cidr {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Cidr, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// Tunable limits. Each may only make the Agent gentler than its
/// compiled-in caps: a value beyond a cap is clamped to the cap (and the
/// Agent logs the clamp). `None` means "use the cap".
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct Limits {
    /// Milliseconds between Pings for the same Pair and protocol. The cap is
    /// a minimum: at least 1000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ping_interval_ms: Option<u64>,
    /// Largest payload a Ping may carry, in bytes. At most 1500.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_payload_bytes: Option<u32>,
    /// Most Pings sent per second, over every Pair and protocol. At most 1000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_pings_per_sec: Option<u32>,
    /// Most bytes of complete Windows kept on disk; the oldest are dropped
    /// first. At most the Agent's compiled-in buffer cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_buffer_bytes: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Peer {
    pub metro: String,
    pub ipv4: Option<Ipv4Addr>,
    pub ipv6: Option<Ipv6Addr>,
}

// ---- Histogram bucket edges (fixed, log-scale) ----
//
// Bucket 0 holds RTTs below `LOWEST_EDGE_US`. Bucket i (i >= 1) holds RTTs in
// [LOWEST_EDGE_US * GROWTH^(i-1), LOWEST_EDGE_US * GROWTH^i). The last bucket
// also takes everything above its lower edge.

const LOWEST_EDGE_US: f64 = 100.0;
const GROWTH: f64 = 1.02;

/// Number of histogram buckets: 2% steps from 100 µs. The last bucket starts
/// at 100 µs * 1.02^466, about 1.017 s (bucket 466 starts at about 0.998 s,
/// just under 1 s), and takes everything slower.
pub const BUCKETS: usize = 468;

/// Lower edge of bucket `i` in microseconds (0 for bucket 0).
pub fn bucket_lower_us(i: usize) -> f64 {
    if i == 0 {
        0.0
    } else {
        LOWEST_EDGE_US * GROWTH.powi(i as i32 - 1)
    }
}

/// Upper edge of bucket `i` in microseconds (infinite for the last bucket).
pub fn bucket_upper_us(i: usize) -> f64 {
    if i + 1 >= BUCKETS {
        f64::INFINITY
    } else {
        LOWEST_EDGE_US * GROWTH.powi(i as i32)
    }
}

/// The bucket an RTT falls into.
pub fn bucket_index(rtt_us: u64) -> usize {
    let rtt = rtt_us as f64;
    // Estimate from the logarithm, then settle it against the exact edges.
    let guess = if rtt < LOWEST_EDGE_US {
        0
    } else {
        ((rtt / LOWEST_EDGE_US).ln() / GROWTH.ln()) as usize + 1
    };
    let mut i = guess.min(BUCKETS - 1);
    while i > 0 && rtt < bucket_lower_us(i) {
        i -= 1;
    }
    while i + 1 < BUCKETS && rtt >= bucket_upper_us(i) {
        i += 1;
    }
    i
}

// ---- Sparse histograms ----

/// Counts one more RTT into a sparse histogram, keeping it sorted.
pub fn sparse_add(histogram: &mut Vec<(u32, u32)>, rtt_us: u64) {
    let index = bucket_index(rtt_us) as u32;
    match histogram.binary_search_by_key(&index, |&(i, _)| i) {
        Ok(at) => histogram[at].1 += 1,
        Err(at) => histogram.insert(at, (index, 1)),
    }
}

/// A sparse histogram of these RTTs (microseconds).
pub fn sparse_from_rtts(rtts_us: impl IntoIterator<Item = u64>) -> Vec<(u32, u32)> {
    let mut histogram = Vec::new();
    for rtt in rtts_us {
        sparse_add(&mut histogram, rtt);
    }
    histogram
}

/// The sparse form of a dense histogram (one count per bucket).
pub fn sparse_from_dense(dense: &[u32]) -> Vec<(u32, u32)> {
    dense
        .iter()
        .enumerate()
        .filter(|&(_, &c)| c > 0)
        .map(|(i, &c)| (i as u32, c))
        .collect()
}

/// The dense form of a sparse histogram: exactly [`BUCKETS`] counts. The
/// histogram must be valid (see [`check_sparse`]).
pub fn dense_from_sparse(sparse: &[(u32, u32)]) -> Vec<u32> {
    let mut dense = vec![0; BUCKETS];
    for &(i, c) in sparse {
        dense[i as usize] += c;
    }
    dense
}

/// How many readings a sparse histogram holds: the sum of its counts.
pub fn sparse_total(sparse: &[(u32, u32)]) -> u64 {
    sparse.iter().map(|&(_, c)| u64::from(c)).sum()
}

/// Checks a sparse histogram of `answered` Pings: indexes below [`BUCKETS`],
/// strictly ascending (so no duplicates), counts non-zero and summing to
/// `answered`.
pub fn check_sparse(sparse: &[(u32, u32)], answered: u32) -> Result<(), String> {
    let mut previous: Option<u32> = None;
    let mut sum = 0u64;
    for &(i, c) in sparse {
        if i as usize >= BUCKETS {
            return Err(format!("bucket index {i} is not below {BUCKETS}"));
        }
        if previous.is_some_and(|p| i <= p) {
            return Err(format!("bucket index {i} is duplicate or out of order"));
        }
        if c == 0 {
            return Err(format!("bucket {i} has a zero count"));
        }
        previous = Some(i);
        sum += u64::from(c);
    }
    if sum != u64::from(answered) {
        return Err(format!(
            "histogram counts sum to {sum}, not answered {answered}"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Edges worked by hand: bucket i >= 1 starts at 100 µs * 1.02^(i-1), so
    // bucket 1 starts at 100, bucket 2 at 102, bucket 3 at 104.04, bucket 268
    // at 19780.9, bucket 466 at 997883.6 and the last, 467, at 1017841.2.
    #[test]
    fn rtts_fall_into_two_percent_buckets_from_100_us() {
        for (rtt_us, bucket) in [
            (0, 0),
            (99, 0),
            (100, 1),
            (101, 1),
            (102, 2),
            (103, 2),
            (105, 3),
            (20_000, 268),
            (997_000, 465),
            (998_000, 466),
            (1_017_000, 466),
            (1_018_000, 467),
            (30_000_000, 467),
        ] {
            assert_eq!(bucket_index(rtt_us), bucket, "{rtt_us} µs");
        }
        assert_eq!(BUCKETS, 468);
        assert!(bucket_lower_us(BUCKETS - 1) >= 1_000_000.0);
        assert!(bucket_lower_us(BUCKETS - 2) < 1_000_000.0);
        assert!(bucket_upper_us(BUCKETS - 1).is_infinite());
    }

    #[test]
    fn a_sparse_histogram_lists_only_non_empty_buckets_in_order() {
        let sparse = sparse_from_rtts([20_000, 103, 20_000, 30_000_000]);
        assert_eq!(sparse, [(2, 1), (268, 2), (467, 1)]);
        assert_eq!(
            serde_json::to_string(&sparse).unwrap(),
            "[[2,1],[268,2],[467,1]]"
        );

        let dense = dense_from_sparse(&sparse);
        assert_eq!(dense.len(), BUCKETS);
        assert_eq!((dense[2], dense[268], dense[467]), (1, 2, 1));
        assert_eq!(dense.iter().sum::<u32>(), 4);
        assert_eq!(sparse_from_dense(&dense), sparse);
        assert!(sparse_from_rtts([]).is_empty());
    }

    #[test]
    fn lost_ping_records_are_optional_in_both_directions() {
        // A Window from an Agent that predates lost-Ping records.
        let old = r#"{"version":1,"metro":"ams","start":1766102400,"pairs":[]}"#;
        let w: Window = serde_json::from_str(old).unwrap();
        assert!(w.lost_pings.is_empty());
        assert_eq!(w.health, None);
        // A Window with none says nothing about them.
        assert_eq!(serde_json::to_string(&w).unwrap(), old);

        let new = r#"{"version":1,"metro":"ams","start":1766102400,"pairs":[],"lost_pings":[{"at_ms":1766102401234,"dst":"fra","family":"ipv4","protocol":"tcp","src_port":40001},{"at_ms":1766102402000,"dst":"fra","family":"ipv4","protocol":"icmp"}]}"#;
        let w: Window = serde_json::from_str(new).unwrap();
        assert_eq!(
            w.lost_pings,
            [
                LostPing {
                    cause: None,
                    at_ms: 1_766_102_401_234,
                    dst: "fra".into(),
                    family: Family::Ipv4,
                    protocol: Protocol::Tcp,
                    src_port: Some(40001),
                    direction: None,
                },
                LostPing {
                    cause: None,
                    at_ms: 1_766_102_402_000,
                    dst: "fra".into(),
                    family: Family::Ipv4,
                    protocol: Protocol::Icmp,
                    src_port: None,
                    direction: None,
                },
            ]
        );
    }

    /// ADR-0005: ticket 28's two fields are additive, so no bump. A
    /// Controller that predates them never sees them (they are not
    /// written when there is nothing to say), and one that knows them
    /// reads a Window without them exactly as it did before.
    #[test]
    fn the_reflected_count_and_a_lost_pings_direction_are_optional_in_both_directions() {
        // What a version 2 Agent that predates them writes: byte for byte
        // what it wrote before, so an older reader sees no new field.
        let without = r#"{"version":2,"metro":"ams","start":1766102400,"pairs":[{"dst":"fra","family":"ipv4","protocol":"stamp","sent":2,"answered":1,"histogram":[[268,1]]}],"lost_pings":[{"at_ms":1766102401234,"dst":"fra","family":"ipv4","protocol":"stamp","src_port":40001,"cause":"timeout"}]}"#;
        let w: Window = serde_json::from_str(without).unwrap();
        assert_eq!(w.pairs[0].reflected, None);
        assert_eq!(w.lost_pings[0].direction, None);
        assert_eq!(serde_json::to_string(&w).unwrap(), without);

        // And with them: two more fields an older reader skips, with no
        // other field's meaning touched.
        let with = r#"{"version":2,"metro":"ams","start":1766102400,"pairs":[{"dst":"fra","family":"ipv4","protocol":"stamp","sent":2,"answered":1,"histogram":[[268,1]],"reflected":2}],"lost_pings":[{"at_ms":1766102401234,"dst":"fra","family":"ipv4","protocol":"stamp","src_port":40001,"cause":"timeout","direction":"reverse"}]}"#;
        let w: Window = serde_json::from_str(with).unwrap();
        assert_eq!(w.pairs[0].reflected, Some(2));
        assert_eq!(w.lost_pings[0].direction, Some(LossDirection::Reverse));
        assert_eq!(serde_json::to_string(&w).unwrap(), with);

        for (direction, name) in [
            (LossDirection::Forward, "forward"),
            (LossDirection::Reverse, "reverse"),
            (LossDirection::Unknown, "unknown"),
        ] {
            let json = format!("\"{name}\"");
            assert_eq!(serde_json::to_string(&direction).unwrap(), json);
            assert_eq!(
                serde_json::from_str::<LossDirection>(&json).unwrap(),
                direction
            );
            assert_eq!(direction.as_str(), name);
        }
    }

    /// ADR-0005, ticket 29: the two one-way delay histograms are additive,
    /// so no bump. An Agent with no one-way reading to report (every
    /// protocol but STAMP, and a STAMP Window nothing answered) writes the
    /// bytes it wrote before, which is what lets a Controller of the
    /// previous release go on reading it; one that knows them reads a
    /// Window without them as having none.
    #[test]
    fn the_one_way_delay_histograms_are_optional_in_both_directions() {
        // Byte for byte what a ticket 28 Agent writes: a STAMP Pair with a
        // reflected count, and a TCP Pair.
        let without = r#"{"version":2,"metro":"ams","start":1766102400,"pairs":[{"dst":"fra","family":"ipv4","protocol":"stamp","sent":2,"answered":1,"histogram":[[268,1]],"reflected":2},{"dst":"fra","family":"ipv4","protocol":"tcp","sent":1,"answered":1,"histogram":[[270,1]]}]}"#;
        let w: Window = serde_json::from_str(without).unwrap();
        assert!(w.pairs.iter().all(|p| p.forward_histogram.is_empty()));
        assert!(w.pairs.iter().all(|p| p.reverse_histogram.is_empty()));
        assert_eq!(serde_json::to_string(&w).unwrap(), without);

        // With them: two more fields an older reader skips, each in the
        // round-trip histogram's own sparse encoding, and no other field's
        // meaning touched.
        let with = r#"{"version":2,"metro":"ams","start":1766102400,"pairs":[{"dst":"fra","family":"ipv4","protocol":"stamp","sent":2,"answered":1,"histogram":[[268,1]],"reflected":2,"forward_histogram":[[250,1]],"reverse_histogram":[[230,1]]}]}"#;
        let w: Window = serde_json::from_str(with).unwrap();
        assert_eq!(w.pairs[0].forward_histogram, [(250, 1)]);
        assert_eq!(w.pairs[0].reverse_histogram, [(230, 1)]);
        assert_eq!(serde_json::to_string(&w).unwrap(), with);
        // An older reader's view of the same line: the two new fields are
        // unknown to it and the rest reads as it always did.
        #[derive(serde::Deserialize, PartialEq, Debug)]
        struct Ticket28Pair {
            dst: String,
            sent: u32,
            answered: u32,
            histogram: Vec<(u32, u32)>,
            reflected: Option<u32>,
        }
        #[derive(serde::Deserialize)]
        struct Ticket28Window {
            pairs: Vec<Ticket28Pair>,
        }
        let old: Ticket28Window = serde_json::from_str(with).unwrap();
        assert_eq!(
            old.pairs,
            [Ticket28Pair {
                dst: "fra".into(),
                sent: 2,
                answered: 1,
                histogram: vec![(268, 1)],
                reflected: Some(2),
            }]
        );
    }

    #[test]
    fn probe_health_is_optional_in_both_directions() {
        let with = r#"{"version":1,"metro":"ams","start":1766102400,"pairs":[],"health":{"steal_pct":12.5,"load1":0.75}}"#;
        let w: Window = serde_json::from_str(with).unwrap();
        assert_eq!(
            w.health,
            Some(ProbeHealth {
                steal_pct: Some(12.5),
                load1: Some(0.75),
                clock_offset_ms: None,
            })
        );
        // What the Agent could not sample stays out of the export.
        assert_eq!(serde_json::to_string(&w).unwrap(), with);
    }

    #[test]
    fn every_known_protocol_round_trips_by_its_lowercase_name() {
        for (protocol, name) in [
            (Protocol::Tcp, "tcp"),
            (Protocol::Icmp, "icmp"),
            (Protocol::Payload, "payload"),
            (Protocol::Stamp, "stamp"),
        ] {
            let json = format!("\"{name}\"");
            assert_eq!(serde_json::to_string(&protocol).unwrap(), json);
            assert_eq!(serde_json::from_str::<Protocol>(&json).unwrap(), protocol);
            assert_eq!(protocol.as_str(), name);
            assert!(protocol.label().eq_ignore_ascii_case(name));
            assert!(protocol.is_known());
        }
        assert_eq!(
            Protocol::KNOWN,
            [
                Protocol::Tcp,
                Protocol::Icmp,
                Protocol::Payload,
                Protocol::Stamp
            ]
        );
    }

    #[test]
    fn a_protocol_this_build_does_not_know_reads_as_unknown_and_is_never_written() {
        for name in ["sctp", "twamp", "", "STAMP"] {
            let json = format!("\"{name}\"");
            let p: Protocol = serde_json::from_str(&json).unwrap();
            assert_eq!(p, Protocol::Unknown, "{name:?}");
            assert!(!p.is_known());
        }
        // Not a string at all is still malformed, not a fifth protocol.
        assert!(serde_json::from_str::<Protocol>("4").is_err());
        assert!(serde_json::from_str::<Protocol>("null").is_err());
        // It must not become a real protocol on the way out.
        assert!(serde_json::to_string(&Protocol::Unknown).is_err());
        let pair = PairWindow {
            dst: "fra".into(),
            family: Family::Ipv4,
            protocol: Protocol::Unknown,
            sent: 0,
            answered: 0,
            histogram: Vec::new(),
            reflected: None,
            forward_histogram: Vec::new(),
            reverse_histogram: Vec::new(),
        };
        assert!(serde_json::to_string(&pair).is_err());
    }

    #[test]
    fn an_agent_config_without_udp_port_reads_as_the_default_and_an_explicit_one_is_kept() {
        // A config stored before STAMP existed has no udp_port field.
        let old = r#"{"metro":"ams","tcp_port":7070,"peers":[]}"#;
        let c: AgentConfig = serde_json::from_str(old).unwrap();
        assert_eq!(c.udp_port, DEFAULT_UDP_PORT);
        assert_eq!(c.udp_port, 7071);
        assert_eq!(c.tcp_port, 7070);
        let explicit = r#"{"metro":"ams","tcp_port":7070,"udp_port":8081,"peers":[]}"#;
        let c: AgentConfig = serde_json::from_str(explicit).unwrap();
        assert_eq!((c.tcp_port, c.udp_port), (7070, 8081));
    }

    #[test]
    fn check_sparse_rejects_what_a_well_formed_histogram_never_is() {
        assert_eq!(check_sparse(&[], 0), Ok(()));
        assert_eq!(check_sparse(&[(2, 1), (467, 3)], 4), Ok(()));
        assert!(check_sparse(&[(468, 1)], 1).is_err(), "index past the end");
        assert!(check_sparse(&[(9, 1), (3, 1)], 2).is_err(), "unsorted");
        assert!(check_sparse(&[(3, 1), (3, 1)], 2).is_err(), "duplicate");
        assert!(check_sparse(&[(3, 1)], 2).is_err(), "sum below answered");
        assert!(check_sparse(&[(3, 2)], 1).is_err(), "sum above answered");
        assert!(check_sparse(&[(3, 0), (4, 1)], 1).is_err(), "zero count");
    }
}
