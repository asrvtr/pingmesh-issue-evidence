//! Historical path traces (ticket 22). Primary only, like Transitions and
//! Alerts (ADR-0003): the other Controller's UI has no traces.
//!
//! A trace is one `pingmesh agent trace` (a standard `mtr --report`) run on
//! the source Probe over SSH, towards a peer named in the Agent's config.
//! One row per direction, family and protocol:
//!
//! ```sql
//! CREATE TABLE traces (
//!     started_at  DateTime('UTC'),
//!     source      LowCardinality(String),
//!     destination LowCardinality(String),
//!     family      Enum8('ipv4' = 4, 'ipv6' = 6),
//!     protocol    Enum8('tcp' = 1, 'icmp' = 2),   -- new traces: icmp; tcp: historical rows
//!     reason      Enum8('manual' = 1, 'transition' = 2, 'periodic' = 3),
//!     path_hash   String,       -- hop addresses, last hop and silent hops left out
//!     hop_count   UInt16,
//!     reached     UInt8,        -- the destination answered at some TTL
//!     hops        String,       -- JSON, the Agent's `hops`
//!     raw         String,       -- mtr's own report
//!     requested_count UInt32,   -- probes per hop asked for; 0 on rows before issue #32
//!     destination_addr String,  -- the peer address traced; '' on rows before issue #32
//!     dest_probe String,        -- fixed-TTL outcome JSON; '' on old rows/Agents
//!     host_state String,        -- bounded Probe host-state JSON; '' on old rows/unavailable
//!     trace_id String DEFAULT '',           -- stable id for early/outbox dedup; '' on older rows
//!     origin LowCardinality(String) DEFAULT '', -- 'agent_early' on early rows; '' on older rows
//!     episode_key String DEFAULT '',        -- Agent early episode identity; '' on older rows
//!     timing String DEFAULT '',             -- trace-start-relative phase offsets JSON
//!     path_error String DEFAULT ''          -- bounded failed path-report error
//! ) ENGINE = MergeTree
//! PARTITION BY toYYYYMM(started_at)
//! ORDER BY (source, destination, family, protocol, started_at)
//! TTL started_at + INTERVAL 90 DAY;
//! ```
//!
//! **Why a trace runs**
//! - `manual`: the "Trace now" button on the Pair page or
//!   `pingmesh controller trace`. Both directions, both Meshes the two
//!   Probes share, using the standard ICMP `mtr` form for vendor reports.
//! - `transition`: loss, traced while it happens (issue #64, reopened #68),
//!   `loss_count` packets, ICMP. On every collection round the newest
//!   complete Window directly drives coverage, independent of Alerts,
//!   incidents and Silences: a Window is lossy when TCP or STAMP
//!   independently lost at least 3 Pings and 5%, and a red/unreachable run
//!   without a lossy Window starts a "red" episode at the red-run start.
//!   A red episode ends after two consecutive non-red Windows; one non-red
//!   Window keeps the same episode and its exemption.
//!   Every affected directed path queues both directions and both families;
//!   reverse and secondary-family jobs inherit the affected episode/onset.
//!   Each direction gets one exempt trace per episode, then normal intervals.
//! - `periodic`: a baseline, so a bad trace can be compared with a good one.
//!   Every Pair about every `traces.periodic_hours`, spread evenly over the
//!   collector rounds, oldest first. ICMP.
//!
//! **Limits** ([`crate::config::TracesConfig`]): an automatic trace of one
//! Pair, Mesh and direction at most every `min_interval_secs`, except the
//! first (exempt) trace of a loss episode; failures count when a trace
//! started, and a baseline before the episode does not consume its
//! exemption. At most `max_per_probe` running on one Probe and
//! `max_in_fleet` in the fleet (a manual trace also obeys these and says
//! "busy"); never from a Host-suspect Probe (automatic only). Automatic
//! traces are serialized per source Probe: one `mtr` at a time per Probe
//! across all destinations, families and protocols (issue #32). Scheduling
//! is global by priority: `peer -> Metro` inbound to the broadest affected
//! Metro first, primary family then secondary family, outbound last, and
//! periodic/alert attachments after loss work. Jobs have exact per-kind
//! expiry, stay queued while in cooldown without blocking runnable work,
//! and are bounded in total/per-source/per-round with visible `cap` reasons.
//! Manual traces keep `max_per_probe` and say "busy" at the limit.
//!
//! **Visibility.** The Pair page shows per-direction `Traced`, `Running`,
//! `Queued` or `Not traced since loss began ...` with the reason, labels
//! older traces as predating the loss, and carries the ICMP-only caveat.
//! Metro incident JSON/messages carry additive `traced_paths` /
//! `total_paths` (`Traced X of Y paths`), counting a path once if either
//! direction was traced since its onset.
//!
//! **Destination samples (issue #32).** A trace's verdict is about loss to
//! the destination only, and only when its last-hop sample is a whole-run
//! measurement: the destination must be the last hop's main address, have
//! answered at that single TTL, that TTL must show only the destination as
//! its responding address, and its `sent` must equal the requested count
//! (or the largest `sent` any hop reported, on rows stored before
//! `requested_count` existed). A partial last-hop sample, a destination
//! seen at several TTLs, several responders at the last TTL, an unparseable
//! report or an unknown count are all reported as "Inconclusive", naming no
//! loss; complete unambiguous final-hop loss (including high loss) still
//! says "a real loss signal". Each hop keeps every responding address,
//! including mtr's extra-address lines; a stored row from before that field
//! existed still reads, and for classification its extra addresses are
//! recovered from the kept `raw` report. The peer's address is stored
//! (`destination_addr`) so a destination that answered only at an earlier
//! TTL is inconclusive rather than "did not answer".
//!
//! New traces run `dest_probe` **first**: a fixed-first/max-TTL raw mtr run
//! in which every requested sequence can reach the destination. Complete
//! per-sequence outcomes, including late replies at 900 ms, are authoritative
//! for final-host loss. Failure, malformed output or another responder is
//! inconclusive; old rows without it use the path-only rules above. It never
//! identifies a first lossy hop because it is a separate packet run. The
//! trace's `timing` stores monotonic trace-start-relative offsets for both
//! phases and `measurement_order = "dest_first"`; hop diagnostics begin about
//! 20 s later. Additive `trace_id`, `origin` and `episode_key` columns default
//! to `''`; B2 populates them on ingested Agent early traces.
//!
//! **Path failure.** A failed path report still carries the destination
//! result, empty hops/`raw`, and a bounded `path_error`; the Controller stores
//! an empty `path_hash` (never a hash of empty hops) and `path_changed =
//! false`. Its verdict/UI says "Path report failed: ...; destination result:
//! ..." and never "did not reach the peer". Other verdict/inconclusive/
//! host-state rules are unchanged.
//!
//! **Path changes.** `path_hash` is a stable hash of the hop addresses in
//! order, with the last hop (the peer) and silent hops left out, so a router
//! that rate-limits its replies does not look like a route change. The
//! Pair page marks a trace whose hash differs from the last trace of the
//! same direction, Mesh and protocol with a valid non-empty hash; failed
//! rows with an empty hash are ignored in that comparison.
//!
//! `GET /api/traces?src=A&dst=B[&family=ipv4|ipv6]` lists the newest
//! [`LIST_LIMIT`] traces of the Pair, both directions, newest first, each
//! with its hops and `path_changed`. `POST /trace` (form fields `src`, `dst`)
//! runs a manual trace and redirects back to the Pair page.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::IpAddr;
use std::sync::Mutex;

use anyhow::{Context, bail};
use futures_util::StreamExt;
use pingmesh_export::dest::{DestOutcome, DestProbe};
use pingmesh_export::{
    EARLY_ORIGIN, Family, MAX_OUTBOX_ENTRY_BYTES, MAX_OUTBOX_EXPORT_ENTRIES, OUTBOX_TTL_SECS,
    Protocol, TraceExportLine, TraceOutboxEntry, TraceTiming, bound_path_error, early_trace_id,
    family_from_number, parse_outbox_cursor,
};
use serde::{Deserialize, Serialize};

use crate::Controller;
use crate::config::ProbeConfig;
use crate::edges::TraceProtocol;
use crate::host_state::{HostState, encode_host_state, parse_host_state_output};
use crate::primary::PrimaryRole;
use crate::store::Store;

/// A trace older than this is not attached to an Alert message: it no longer
/// says where the loss is.
pub const ATTACH_MAX_AGE_SECS: i64 = 30 * 60;

/// How many traces a list shows.
pub const LIST_LIMIT: usize = 40;

/// One trace deadline (matches the Agent trace DEADLINE): a waiting manual
/// request gets this long for an active trace/host lock to finish.
pub const TRACE_DEADLINE_SECS: i64 = 90;

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS traces (
        started_at  DateTime('UTC'),
        source      LowCardinality(String),
        destination LowCardinality(String),
        family      Enum8('ipv4' = 4, 'ipv6' = 6),
        protocol    Enum8('tcp' = 1, 'icmp' = 2),
        reason      Enum8('manual' = 1, 'transition' = 2, 'periodic' = 3),
        path_hash   String,
        hop_count   UInt16,
        reached     UInt8,
        hops        String,
        raw         String,
        requested_count UInt32,
        destination_addr String,
        dest_probe String,
        host_state String,
        trace_id    String DEFAULT '',
        origin      LowCardinality(String) DEFAULT '',
        episode_key String DEFAULT '',
        timing      String DEFAULT '',
        path_error  String DEFAULT ''
    ) ENGINE = MergeTree
    PARTITION BY toYYYYMM(started_at)
    ORDER BY (source, destination, family, protocol, started_at)
    TTL started_at + INTERVAL 90 DAY";

/// Controller-side validation bounds for early-trace outbox pulls.
const EARLY_MAX_FUTURE_SKEW_SECS: i64 = 300;

/// Per-Probe outbox cursors persist additively in their own small table so a
/// Controller restart or Primary takeover resumes without replaying the
/// whole outbox. Old binaries ignore the table.
const TRACE_CURSORS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS trace_cursors (
        metro      String,
        cursor     String,
        updated_at DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
    ) ENGINE = ReplacingMergeTree(updated_at)
    ORDER BY metro";

pub(crate) async fn prepare(store: &Store) -> anyhow::Result<()> {
    store.run_ddl(SCHEMA, &[], None, true).await?;
    store.run_ddl(TRACE_CURSORS_SCHEMA, &[], None, true).await?;
    // Tables made before issue #32 get the requested count and the peer
    // address; an old row keeps 0 / '' (infer the count from the hops, and
    // the destination from the last main hop when it was reached).
    store
        .run_ddl(
            "ALTER TABLE traces ADD COLUMN IF NOT EXISTS requested_count UInt32 DEFAULT 0",
            &[],
            None,
            true,
        )
        .await?;
    store
        .run_ddl(
            "ALTER TABLE traces ADD COLUMN IF NOT EXISTS destination_addr String DEFAULT ''",
            &[],
            None,
            true,
        )
        .await?;
    store
        .run_ddl(
            "ALTER TABLE traces ADD COLUMN IF NOT EXISTS dest_probe String DEFAULT ''",
            &[],
            None,
            true,
        )
        .await?;
    store
        .run_ddl(
            "ALTER TABLE traces ADD COLUMN IF NOT EXISTS host_state String DEFAULT ''",
            &[],
            None,
            true,
        )
        .await?;
    // Issue #68 Release A3/B2: additive trace identity/episode columns
    // (populated on ingested Agent early traces) and the bounded
    // path-failure and monotonic phase-timing fields. No row rewrite.
    for col in [
        "trace_id String DEFAULT ''",
        "origin LowCardinality(String) DEFAULT ''",
        "episode_key String DEFAULT ''",
        "timing String DEFAULT ''",
        "path_error String DEFAULT ''",
    ] {
        store
            .run_ddl(
                &format!("ALTER TABLE traces ADD COLUMN IF NOT EXISTS {col}"),
                &[],
                None,
                true,
            )
            .await?;
    }
    store
        .partition_by_time("traces", SCHEMA, "toYYYYMM(started_at)")
        .await?;
    Ok(())
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Reason {
    Manual,
    Transition,
    Periodic,
}

/// One hop, as the Agent prints it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Hop {
    pub ttl: u32,
    /// The address on mtr's main `N.|--` line, `None` for `???`.
    pub addr: Option<String>,
    /// Every address that answered at this TTL, including mtr's
    /// extra-address lines (issue #32). Empty on rows stored before it was
    /// kept; [`Hop::addresses`] then falls back to `addr`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addrs: Vec<String>,
    pub loss_pct: f64,
    pub sent: u32,
    pub last_ms: f64,
    pub avg_ms: f64,
    pub best_ms: f64,
    pub worst_ms: f64,
    pub stdev_ms: f64,
    /// The reverse DNS name of `addr`, looked up by the Controller when the
    /// trace was stored; `None` when it has none (or traces from before
    /// hostnames were kept).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Reverse DNS names by responding address, including secondary/ECMP
    /// addresses in `addrs`. `host` remains the primary address's name for
    /// compatibility with rows and readers from before this map was kept.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub hosts: HashMap<String, String>,
    /// The stored report could not be fully parsed; the sample is
    /// inconclusive rather than a whole-run measurement. Absent on rows
    /// stored before the parser reported this.
    #[serde(default, skip_serializing_if = "is_false")]
    pub incomplete: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl Hop {
    /// Every address that answered at this hop, the main line's address
    /// first. Falls back to `addr` for hop JSON stored before `addrs`.
    pub fn addresses(&self) -> Vec<&str> {
        if self.addrs.is_empty() {
            self.addr.iter().map(String::as_str).collect()
        } else {
            self.addrs.iter().map(String::as_str).collect()
        }
    }

    /// The reverse DNS name stored for one responding address. Old rows only
    /// have `host`, which names the primary address.
    pub fn hostname(&self, addr: &str) -> Option<&str> {
        if let Some(name) = self.hosts.get(addr) {
            return Some(name);
        }
        if self.addr.as_deref() == Some(addr) {
            return self.host.as_deref();
        }
        None
    }
}

/// What `pingmesh agent trace` prints (the parts the Controller keeps).
#[derive(Deserialize)]
struct AgentTrace {
    addr: String,
    #[serde(default)]
    count: u32,
    hops: Vec<Hop>,
    raw: String,
    #[serde(default)]
    dest_probe: Option<DestProbe>,
    #[serde(default)]
    path_error: Option<String>,
    #[serde(default)]
    timing: Option<TraceTiming>,
}

/// A stored trace.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Trace {
    pub started_at: i64,
    pub source: String,
    pub destination: String,
    pub family: Family,
    pub protocol: TraceProtocol,
    pub reason: Reason,
    pub path_hash: String,
    pub hop_count: u16,
    /// The destination answered at some TTL (on rows stored before issue
    /// #32 this keeps the old meaning: the last hop was the peer).
    pub reached: bool,
    /// The hop whose loss starts the loss that runs to the end of the path
    /// (the first hop worth a look), if any. See [`first_lossy_hop`].
    pub first_lossy_ttl: Option<u32>,
    /// What the hops say, in a sentence ([`verdict`]).
    pub verdict: String,
    /// The path differs from the previous trace of this direction, Mesh and
    /// protocol.
    pub path_changed: bool,
    pub hops: Vec<Hop>,
    /// mtr's own report text.
    pub raw: String,
    /// Whole-run destination outcomes from the supplementary fixed-TTL run.
    /// Absent on old rows and old Agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dest_probe: Option<DestProbe>,
    /// Trace-start-relative monotonic phase timing, when the Agent reported
    /// it (new Agents after issue #68 A3). Absent on old rows/Agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<TraceTiming>,
    /// Bounded error from a failed path report. The destination probe still
    /// supplies the verdict; the path hash is empty and `path_changed` is
    /// false. Absent on successful paths and old rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_error: Option<String>,
    /// Bounded Probe host state captured with the trace (issue #25), stored
    /// additively in `traces.host_state`. Absent on old rows and when capture
    /// was unavailable; never affects the trace verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_state: Option<HostState>,
}

/// FNV-1a, 64 bit: stable across runs and builds (unlike `DefaultHasher`).
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// The path's identity: the answering hops' addresses in order, without the
/// last hop (the peer, whose address does not say anything about the path).
pub fn path_hash(hops: &[Hop]) -> String {
    let body = hops.len().saturating_sub(1);
    let addrs: Vec<&str> = hops[..body]
        .iter()
        .filter_map(|h| h.addr.as_deref())
        .collect();
    format!("{:016x}", fnv1a(addrs.join("|").as_bytes()))
}

/// Why the destination's own replies cannot be read as a whole-run loss
/// measurement (issue #32). Any one of these makes the trace inconclusive:
/// the last hop's sample is only a subset of the requested probes (or
/// inconsistent with the requested count), the destination answered at more
/// than one TTL, the last hop is not the destination alone, the report was
/// not fully parsed, or the loss figure is invalid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SampleProblem {
    /// The last hop reports fewer probes than the trace asked for.
    PartialSample { sent: u32, requested: u32 },
    /// The last hop reports more probes than the trace asked for.
    InconsistentSample { sent: u32, requested: u32 },
    /// Neither a stored count nor any hop establishes the requested count.
    UnknownRequestedCount,
    /// A hop reports more probes than the trace asked for.
    HopSentExceedsRequested { ttl: u32, sent: u32, requested: u32 },
    /// The destination's address answered at this earlier TTL.
    DestinationAtEarlierTtl { ttl: u32 },
    /// More than one address answered at the last TTL.
    MultipleLastHopAddresses,
    /// The destination was seen, but the last hop's main address is not it.
    LastHopNotDestination,
    /// A loss percentage is not finite or not in 0..=100.
    InvalidLossPct,
    /// The report had lines or bounds the parser could not account for.
    IncompleteParse,
}

/// The destination sample assessment shared by every surface (verdict,
/// `first_lossy_ttl`, HTML badge, CLI, webhook).
#[derive(Clone, Debug, PartialEq, Eq)]
enum Assessment {
    NoHops,
    DestinationNotObserved,
    Inconclusive(Vec<SampleProblem>),
    NoDestinationLoss { ignored_intermediate: bool },
    RealLoss { first_lossy_ttl: u32 },
}

/// The probes per hop the trace asked for. Rows stored before issue #32
/// kept no requested count (`0`): every hop of an mtr run is sent that many
/// probes, so the largest `sent` any hop reports stands in for it.
pub fn requested_count(hops: &[Hop], requested: u32) -> u32 {
    if requested > 0 {
        requested
    } else {
        hops.iter().map(|h| h.sent).max().unwrap_or(0)
    }
}

/// The ways the destination's sample is not a whole-run measurement; empty
/// for a conclusive sample (or when the destination did not answer).
pub fn sample_problems(hops: &[Hop], reached: bool, requested: u32) -> Vec<SampleProblem> {
    sample_problems_at(hops, reached, requested, None)
}

/// [`sample_problems`] with the stored peer address known.
pub fn sample_problems_at(
    hops: &[Hop],
    reached: bool,
    requested: u32,
    destination: Option<&str>,
) -> Vec<SampleProblem> {
    match assess(hops, reached, requested, destination) {
        Assessment::Inconclusive(p) => p,
        _ => Vec::new(),
    }
}

fn assess(hops: &[Hop], reached: bool, requested: u32, destination: Option<&str>) -> Assessment {
    let Some(last) = hops.last() else {
        return Assessment::NoHops;
    };
    // A report the parser could not fully account for might have hidden a
    // responder; never turn it into a conclusive (or "did not answer") claim.
    if hops.iter().any(|h| h.incomplete) {
        return Assessment::Inconclusive(vec![SampleProblem::IncompleteParse]);
    }
    let dest: Option<&str> = match destination {
        Some(d) if !d.is_empty() => Some(d),
        // Legacy rows (no `destination_addr`) with the old `reached` bit:
        // the destination was, by definition, the last main hop's address.
        _ if reached => last.addr.as_deref(),
        _ => None,
    };
    let Some(dest) = dest else {
        return Assessment::DestinationNotObserved;
    };
    let mut seen_ttls = HashSet::new();
    let dest_ttls: Vec<u32> = hops
        .iter()
        .filter(|h| h.addresses().contains(&dest))
        .map(|h| h.ttl)
        .filter(|ttl| seen_ttls.insert(*ttl))
        .collect();
    if dest_ttls.is_empty() {
        return Assessment::DestinationNotObserved;
    }
    let mut problems = Vec::new();
    for h in &hops[..hops.len() - 1] {
        if h.addresses().contains(&dest) {
            problems.push(SampleProblem::DestinationAtEarlierTtl { ttl: h.ttl });
        }
    }
    if last.addr.as_deref() != Some(dest) {
        problems.push(SampleProblem::LastHopNotDestination);
    }
    let distinct: HashSet<&str> = last.addresses().into_iter().collect();
    if distinct.len() > 1 {
        problems.push(SampleProblem::MultipleLastHopAddresses);
    }
    let requested = requested_count(hops, requested);
    if requested == 0 {
        problems.push(SampleProblem::UnknownRequestedCount);
    } else {
        if last.sent < requested {
            problems.push(SampleProblem::PartialSample {
                sent: last.sent,
                requested,
            });
        } else if last.sent > requested {
            problems.push(SampleProblem::InconsistentSample {
                sent: last.sent,
                requested,
            });
        }
        if let Some(h) = hops.iter().find(|h| h.sent > requested) {
            problems.push(SampleProblem::HopSentExceedsRequested {
                ttl: h.ttl,
                sent: h.sent,
                requested,
            });
        }
    }
    if hops
        .iter()
        .any(|h| !h.loss_pct.is_finite() || !(0.0..=100.0).contains(&h.loss_pct))
    {
        problems.push(SampleProblem::InvalidLossPct);
    }
    if !problems.is_empty() {
        return Assessment::Inconclusive(problems);
    }
    if last.loss_pct >= 0.5 {
        let mut first = last.ttl;
        for h in hops.iter().rev().skip(1) {
            if h.loss_pct >= 0.5 && h.loss_pct + 0.5 >= last.loss_pct {
                first = h.ttl;
            } else if h.addr.is_none() && h.loss_pct >= 99.9 {
                // A silent hop (no reply at all) says nothing either way.
                continue;
            } else {
                break;
            }
        }
        Assessment::RealLoss {
            first_lossy_ttl: first,
        }
    } else {
        let ignored_intermediate = hops[..hops.len() - 1].iter().any(|h| h.loss_pct >= 0.5);
        Assessment::NoDestinationLoss {
            ignored_intermediate,
        }
    }
}

/// The first hop from which loss runs on to the end of the path. Loss on an
/// intermediate hop is a signal only when the destination (the last hop, if
/// `reached`) loses packets too: routers rate-limit their own replies, so
/// loss on a middle hop that the destination does not show is harmless.
/// `None` when the destination shows no loss, was not reached, or its
/// sample is inconclusive (see [`sample_problems`]).
pub fn first_lossy_hop(hops: &[Hop], reached: bool) -> Option<u32> {
    first_lossy_hop_for(hops, reached, 0)
}

/// [`first_lossy_hop`] with the requested probe count known (0: infer it).
pub fn first_lossy_hop_for(hops: &[Hop], reached: bool, requested: u32) -> Option<u32> {
    first_lossy_hop_at(hops, reached, requested, None)
}

/// [`first_lossy_hop_for`] with the stored peer address known.
pub fn first_lossy_hop_at(
    hops: &[Hop],
    reached: bool,
    requested: u32,
    destination: Option<&str>,
) -> Option<u32> {
    match assess(hops, reached, requested, destination) {
        Assessment::RealLoss { first_lossy_ttl } => Some(first_lossy_ttl),
        _ => None,
    }
}

/// What a trace says, as one sentence, for every place it is shown. Only
/// loss to the destination counts; loss on intermediate hops is a signal
/// only together with it. See [`verdict_at`].
pub fn verdict(hops: &[Hop], reached: bool) -> String {
    verdict_for(hops, reached, 0)
}

/// [`verdict`] with the requested probe count known (0: infer it). A partial
/// last-hop sample or a destination observed at several TTLs is reported as
/// inconclusive, never as a real loss signal.
pub fn verdict_for(hops: &[Hop], reached: bool, requested: u32) -> String {
    verdict_at(hops, reached, requested, None)
}

/// [`verdict_for`] with the stored peer address known. Complete unambiguous
/// final-hop loss (including high loss) stays "a real loss signal"; partial,
/// multi-TTL, ambiguous or unparseable samples are "Inconclusive" and never
/// claim the loss is an artifact or that every probe answered.
pub fn verdict_at(
    hops: &[Hop],
    reached: bool,
    requested: u32,
    destination: Option<&str>,
) -> String {
    let Some(last) = hops.last() else {
        return "No hops.".into();
    };
    match assess(hops, reached, requested, destination) {
        Assessment::NoHops => "No hops.".into(),
        Assessment::DestinationNotObserved => {
            "The destination did not answer, so loss on the hops before it cannot be judged."
                .into()
        }
        Assessment::Inconclusive(problems) => inconclusive_verdict(&problems),
        Assessment::RealLoss { first_lossy_ttl } => format!(
            "{:.1}% loss to the destination, running on from hop {first_lossy_ttl}: a real loss signal.",
            last.loss_pct
        ),
        Assessment::NoDestinationLoss {
            ignored_intermediate: true,
        } => "No loss to the destination. Loss shown on intermediate hops is ignored: routers rate-limit their own replies.".into(),
        Assessment::NoDestinationLoss {
            ignored_intermediate: false,
        } => "No loss to the destination.".into(),
    }
}

/// Whether the fixed-TTL destination run is inconclusive: failed, incomplete
/// or answered by another address. Shared by the verdict and the UI badge so
/// a failed path report keeps the destination result's inconclusive state.
pub fn dest_probe_inconclusive(p: &DestProbe) -> bool {
    p.error.is_some()
        || p.requested == 0
        || p.probes.len() != p.requested as usize
        || p.probes.iter().any(|r| r.outcome == DestOutcome::Other)
}

/// Verdict from the separate fixed-TTL destination run. When present it is
/// authoritative for final-host loss, but never identifies a first lossy
/// router hop: it uses different packets from the path report.
pub fn dest_probe_verdict(p: &DestProbe) -> String {
    if let Some(error) = &p.error {
        return format!(
            "Inconclusive: the fixed-TTL destination probe failed ({error}); loss to the destination is unknown."
        );
    }
    if p.requested == 0 || p.probes.len() != p.requested as usize {
        return format!(
            "Inconclusive: the fixed-TTL destination probe recorded {} of {} requested probes; loss to the destination is unknown.",
            p.probes.len(),
            p.requested
        );
    }
    let other = p
        .probes
        .iter()
        .filter(|r| r.outcome == DestOutcome::Other)
        .count();
    if other > 0 {
        return format!(
            "Inconclusive: {other} of {} fixed-TTL probes were answered by another address; loss to the destination is unknown.",
            p.requested
        );
    }
    let lost = p
        .probes
        .iter()
        .filter(|r| matches!(r.outcome, DestOutcome::NoReply | DestOutcome::Late))
        .count();
    let answered = p.requested as usize - lost;
    if lost == 0 {
        format!(
            "No loss to the destination: {answered} of {} probes answered within {} ms.",
            p.requested, p.late_ms
        )
    } else {
        format!(
            "{lost} of {} probes to the destination got no answer within {} ms ({:.1}%): a real loss signal.",
            p.requested,
            p.late_ms,
            100.0 * lost as f64 / f64::from(p.requested)
        )
    }
}

fn inconclusive_verdict(problems: &[SampleProblem]) -> String {
    let mut details = Vec::new();
    for p in problems {
        let detail = match p {
            SampleProblem::PartialSample { sent, requested } => {
                format!("only {sent} of the {requested} requested probes at the last hop")
            }
            SampleProblem::InconsistentSample { sent, requested } => {
                format!("the last hop reports {sent} probes but {requested} were requested")
            }
            SampleProblem::UnknownRequestedCount => {
                "the requested probe count is not recorded".to_string()
            }
            SampleProblem::HopSentExceedsRequested {
                ttl,
                sent,
                requested,
            } => format!("hop {ttl} reports {sent} probes but {requested} were requested"),
            SampleProblem::DestinationAtEarlierTtl { ttl } => {
                format!("the destination also answered at hop {ttl}")
            }
            SampleProblem::MultipleLastHopAddresses => {
                "more than one address answered at the last hop".to_string()
            }
            SampleProblem::LastHopNotDestination => {
                "the destination is not the last hop's main address".to_string()
            }
            SampleProblem::InvalidLossPct => {
                "a loss percentage is not a valid 0-100 value".to_string()
            }
            SampleProblem::IncompleteParse => {
                "the stored report could not be fully parsed".to_string()
            }
        };
        if !details.contains(&detail) {
            details.push(detail);
        }
    }
    let has = |f: fn(&SampleProblem) -> bool| problems.iter().any(f);
    let incomplete = has(|p| {
        matches!(
            p,
            SampleProblem::IncompleteParse | SampleProblem::InvalidLossPct
        )
    });
    let unknown = has(|p| matches!(p, SampleProblem::UnknownRequestedCount));
    let partial = has(|p| {
        matches!(
            p,
            SampleProblem::PartialSample { .. }
                | SampleProblem::InconsistentSample { .. }
                | SampleProblem::HopSentExceedsRequested { .. }
        )
    });
    let earlier = has(|p| matches!(p, SampleProblem::DestinationAtEarlierTtl { .. }));
    let not_last = has(|p| matches!(p, SampleProblem::LastHopNotDestination));
    let ambiguous_last = has(|p| matches!(p, SampleProblem::MultipleLastHopAddresses)) || not_last;
    // "multi-TTL" is only accurate when the destination answered both at the
    // last hop and at an earlier TTL; a destination seen only earlier is a
    // variable-path sample, not a multi-TTL one.
    let multi_ttl = earlier && !not_last;
    let kind = if incomplete {
        "incomplete destination sample"
    } else if unknown {
        "unknown-count destination sample"
    } else if partial && multi_ttl {
        "partial/multi-TTL destination sample"
    } else if partial && earlier {
        "partial/variable-path destination sample"
    } else if partial && ambiguous_last {
        "partial/ambiguous last-hop destination sample"
    } else if partial {
        "partial destination sample"
    } else if multi_ttl {
        "multi-TTL destination sample"
    } else if earlier {
        "variable-path destination sample"
    } else {
        "ambiguous last-hop destination sample"
    };
    format!(
        "Inconclusive: {kind} ({}); loss to the destination is not a whole-run measurement.",
        details.join("; ")
    )
}

/// Fills in `addrs` on hops read from a row stored before issue #32 kept
/// extra addresses: the kept `raw` report is re-parsed for them, while the
/// stored primary `addr` and statistics stay exactly as they were. New rows
/// (already carrying `addrs`) and rows with no usable `raw` are left alone.
fn fill_addresses_from_raw(hops: &mut [Hop], raw: &str) {
    if hops.iter().any(|h| !h.addrs.is_empty()) || raw.trim().is_empty() {
        return;
    }
    let parsed = pingmesh_export::mtr::parse_report(raw);
    if parsed.is_empty() {
        return;
    }
    let incomplete = parsed.iter().any(|h| h.incomplete);
    let by_ttl: HashMap<u32, Vec<String>> = parsed.into_iter().map(|p| (p.ttl, p.addrs)).collect();
    for h in hops.iter_mut() {
        let Some(addrs) = by_ttl.get(&h.ttl) else {
            continue;
        };
        let mut all = Vec::new();
        if let Some(a) = &h.addr {
            all.push(a.clone());
        }
        for a in addrs {
            if !all.contains(a) {
                all.push(a.clone());
            }
        }
        h.addrs = all;
    }
    if incomplete {
        for h in hops.iter_mut() {
            h.incomplete = true;
        }
    }
}

/// Whether loss on `h` is shown but not counted: an intermediate hop with
/// loss that does not continue to the destination.
pub fn hop_loss_ignored(h: &Hop, hops: &[Hop], first_lossy: Option<u32>) -> bool {
    h.loss_pct >= 0.5
        && hops.last().is_some_and(|l| l.ttl != h.ttl)
        && first_lossy.is_none_or(|f| h.ttl < f)
}

/// Reverse DNS with the system resolver: `getent hosts ADDR`, a few at a
/// time, each given 2 s. The names come back as the resolver gives them.
pub async fn system_reverse_dns(addrs: &[String]) -> std::collections::HashMap<String, String> {
    use std::time::Duration;
    let lookups = addrs.iter().take(64).map(|a| async move {
        // An address from `mtr -n` only; refuse anything else before it
        // reaches a command line.
        a.parse::<std::net::IpAddr>().ok()?;
        let out = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::process::Command::new("getent")
                .args(["hosts", a])
                .kill_on_drop(true)
                .output(),
        )
        .await
        .ok()?
        .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let name = text
            .split_whitespace()
            .nth(1)?
            .trim_end_matches('.')
            .to_string();
        (name != *a).then(|| (a.clone(), name))
    });
    futures_util::future::join_all(lookups)
        .await
        .into_iter()
        .flatten()
        .collect()
}

/// The report of a trace as text, in the layout of `mtr --report`: with
/// `names`, hops that have a hostname show it instead of the address.
pub fn report_text(t: &Trace, names: bool) -> String {
    use std::fmt::Write;
    let shown_addr = |h: &Hop, a: &str| -> String {
        if names {
            if let Some(name) = h.hostname(a) {
                return name.to_string();
            }
        }
        a.to_string()
    };
    let width = t
        .hops
        .iter()
        .flat_map(|h| {
            h.addresses()
                .into_iter()
                .map(|a| shown_addr(h, a).chars().count())
        })
        .max()
        .unwrap_or(0)
        .max(t.source.chars().count() + 6);
    let mut out = String::new();
    let _ = writeln!(out, "Start: {}", crate::html::format_utc(t.started_at));
    let _ = writeln!(
        out,
        "HOST: {:<width$} Loss%   Snt   Last   Avg  Best  Wrst StDev",
        t.source
    );
    for h in &t.hops {
        let _ = writeln!(
            out,
            "{:>3}.|-- {:<width$} {:>5.1}% {:>5} {:>6.1} {:>5.1} {:>5.1} {:>5.1} {:>5.1}",
            h.ttl,
            h.addr
                .as_deref()
                .map_or_else(|| "???".to_string(), |a| shown_addr(h, a)),
            h.loss_pct,
            h.sent,
            h.last_ms,
            h.avg_ms,
            h.best_ms,
            h.worst_ms,
            h.stdev_ms
        );
        // The other addresses that answered at this TTL, as mtr prints them.
        for extra in h.addrs.iter().filter(|a| Some(*a) != h.addr.as_ref()) {
            let _ = writeln!(out, "        {}", shown_addr(h, extra));
        }
    }
    out
}

/// How soon a queued automatic trace must run. Ordered: the first runs first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Urgency {
    /// The worst paths of a Metro incident that just opened.
    Incident,
    /// A Pair that started losing Pings in the Window just collected.
    LossNow,
    /// Transitions and baselines, in the order they were queued.
    Normal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    LossEvidence,
    IncidentAttachment,
    Periodic,
}

/// A directed Pair path in one Mesh: the key of episode, cooldown, target
/// and trace status state.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct DirKey {
    pub source: String,
    pub destination: String,
    pub family: Family,
}

impl DirKey {
    fn new(source: &str, destination: &str, family: Family) -> Self {
        Self {
            source: source.to_string(),
            destination: destination.to_string(),
            family,
        }
    }
}

impl Job {
    fn key(&self) -> (JobKind, String, String, Family) {
        (
            self.kind,
            self.source.clone(),
            self.destination.clone(),
            self.family,
        )
    }

    fn dir_key(&self) -> DirKey {
        DirKey::new(&self.source, &self.destination, self.family)
    }
}

/// The last automatic trace of one direction in one Mesh.
#[derive(Clone, Copy, Debug)]
struct LastAuto {
    at: i64,
    reason: Reason,
    /// It saw every packet answered, so it says nothing about a loss that
    /// started after it.
    clean: bool,
}

/// A directed Pair worth a trace, with how bad it is (percent of Pings
/// lost; 100 for Unreachable), so the worst are traced first.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LossPath {
    pub source: String,
    pub destination: String,
    pub family: Family,
    pub loss_pct: f64,
}

/// Pings lost in one Window before it starts a trace at once, ahead of the
/// arrival grace: 3 of 60 is 5%.
pub(crate) const LOSS_NOW_MIN_LOST: u32 = 3;
/// ... and the least percentage of that Window's Pings.
pub(crate) const LOSS_NOW_MIN_PCT: u32 = 5;
/// A loss-evidence job expires this long after its newest evidence Window
/// starts (one Window burst + 180 s).
pub(crate) const EVIDENCE_EXPIRY_SECS: i64 = 180;
/// An incident-attachment job expires this long after the incident opening
/// Window starts.
pub(crate) const INCIDENT_EXPIRY_SECS: i64 = 300;
/// A periodic baseline job never expires at the short evidence deadline and
/// never waits indefinitely.
pub(crate) const PERIODIC_EXPIRY_SECS: i64 = 3600;
/// Two consecutive non-lossy Windows end a lossy episode; two consecutive
/// non-red Windows end a red episode.
pub(crate) const HEALTHY_GAP_WINDOWS: u8 = 2;
/// Total queued automatic jobs (all kinds).
const MAX_QUEUE_JOBS: usize = 512;
/// New automatic jobs queued in one collection round.
const MAX_NEW_JOBS_PER_ROUND: usize = 128;
/// Episode and last-trace state are bounded, but sized from the Probe
/// inventory in [`Controller::observe_trace_coverage`] so every directed
/// path in every family fits without eviction (2 * n * (n - 1)).
const EPISODE_MAX_KEYS: usize = 1024;
const EPISODE_TTL_SECS: i64 = 7200;
/// Operator-visible status is bounded, and likewise sized from inventory.
const STATUS_MAX_KEYS: usize = 2048;
const STATUS_TTL_SECS: i64 = 3600;
/// An incident may trace a direction again this soon if its last trace saw
/// no loss.
const RETRACE_CLEAN_SECS: i64 = 300;

/// A current loss/coverage target for one directed Pair path.
#[derive(Clone, Debug)]
pub(crate) struct CoverageTarget {
    pub onset: i64,
    pub episode_key: String,
    pub loss_pct: f64,
    pub evidence_at: i64,
    pub updated_at: i64,
    /// True when this exact direction/family is itself affected; false for
    /// the reverse direction or the other family queued for coverage.
    pub affected: bool,
}

/// What is publicly visible for one direction/family on the Pair page.
#[derive(Clone, Debug, Serialize)]
pub struct TraceCoverageStatus {
    pub source: String,
    pub destination: String,
    pub family: Family,
    /// `traced`, `running`, `queued` or `not_traced`.
    pub state: String,
    pub at: Option<i64>,
    pub reason: Option<String>,
    pub protocol: Option<String>,
    pub origin: Option<String>,
    pub loss_pct: f64,
    pub onset: i64,
}

/// One trace to run.
#[derive(Clone, Debug)]
pub(crate) struct Job {
    pub source: String,
    pub destination: String,
    pub family: Family,
    pub protocol: TraceProtocol,
    pub reason: Reason,
    pub urgency: Urgency,
    pub kind: JobKind,
    /// Smaller tier runs first: 0 inbound primary family, 1 inbound second
    /// family, 2 outbound primary, 3 outbound second, 4 incident attachment,
    /// 5 periodic.
    pub tier: u8,
    pub episode_key: String,
    pub onset: i64,
    pub evidence_at: i64,
    pub expires_at: i64,
    pub loss_pct: f64,
    pub lost: u32,
    pub enqueued_at: i64,
    pub deferred_reason: Option<String>,
}

/// Admission refused because a limit is momentarily full (not a trace
/// attempt that failed; the scheduler requeues it without stamping
/// `last_auto`).
#[derive(Debug)]
pub(crate) struct Busy(pub String);

impl fmt::Display for Busy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Busy {}

/// Holds one running slot; frees it when dropped.
pub(crate) struct Permit<'a> {
    gate: &'a Gate,
    source: String,
    automatic: bool,
}

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        let mut s = self.gate.state.lock().unwrap();
        s.remove_running(&self.key, self.id);
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        {
            let mut s = self.gate.state.lock().unwrap();
            s.running_in_fleet = s.running_in_fleet.saturating_sub(1);
            if let Some(n) = s.running_on.get_mut(&self.source) {
                *n = n.saturating_sub(1);
            }
            if self.automatic {
                if let Some(n) = s.running_auto_on.get_mut(&self.source) {
                    *n = n.saturating_sub(1);
                }
            } else if let Some(n) = s.manual_active.get_mut(&self.source) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    s.manual_active.remove(&self.source);
                }
            }
        }
        self.gate.notify.notify_waiters();
    }
}

/// Marks one manual request waiting on `source`; dropping clears it (unless
/// it moved on to run and was replaced by `manual_active` in the Permit) and
/// wakes priority waiters/scheduler observers.
pub(crate) struct ManualWaiting<'a> {
    gate: &'a Gate,
    source: String,
    waiting: bool,
}

impl ManualWaiting<'_> {
    fn mark_started(&mut self) {
        if !self.waiting {
            return;
        }
        self.waiting = false;
        let mut s = self.gate.state.lock().unwrap();
        if let Some(n) = s.manual_waiting.get_mut(&self.source) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                s.manual_waiting.remove(&self.source);
            }
        }
        drop(s);
        self.gate.notify.notify_waiters();
    }
}

impl Drop for ManualWaiting<'_> {
    fn drop(&mut self) {
        if self.waiting {
            let mut s = self.gate.state.lock().unwrap();
            if let Some(n) = s.manual_waiting.get_mut(&self.source) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    s.manual_waiting.remove(&self.source);
                }
            }
            drop(s);
            self.gate.notify.notify_waiters();
        }
    }
}

fn cmp_priority(a: &Job, b: &Job) -> std::cmp::Ordering {
    a.tier
        .cmp(&b.tier)
        .then_with(|| b.loss_pct.total_cmp(&a.loss_pct))
        .then_with(|| b.lost.cmp(&a.lost))
        .then_with(|| a.evidence_at.cmp(&b.evidence_at))
        .then_with(|| a.source.cmp(&b.source))
        .then_with(|| a.destination.cmp(&b.destination))
        .then_with(|| a.family.cmp(&b.family))
        .then_with(|| a.kind.cmp(&b.kind))
}

fn is_protocol_lossy(pair: &pingmesh_export::PairWindow) -> bool {
    if !matches!(
        pair.protocol,
        pingmesh_export::Protocol::Tcp | pingmesh_export::Protocol::Stamp
    ) || pair.sent == 0
    {
        return false;
    }
    let lost = pair.sent.saturating_sub(pair.answered);
    lost >= LOSS_NOW_MIN_LOST && lost * 100 >= LOSS_NOW_MIN_PCT * pair.sent
}

#[derive(Clone, Debug)]
struct Episode {
    key: String,
    onset: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EpisodeKind {
    Loss,
    Red,
}

impl EpisodeKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Loss => "loss",
            Self::Red => "red",
        }
    }
}

#[derive(Clone, Debug)]
struct EpisodeState {
    last_window_start: Option<i64>,
    last_seen: i64,
    healthy_gap: u8,
    active_loss: Option<Episode>,
    red_run_start: Option<i64>,
    red_has_lossy: bool,
    red_healthy_gap: u8,
    tcp: std::collections::VecDeque<(i64, u32, u32)>,
    stamp: std::collections::VecDeque<(i64, u32, u32)>,
}

impl Default for EpisodeState {
    fn default() -> Self {
        Self {
            last_window_start: None,
            last_seen: 0,
            healthy_gap: HEALTHY_GAP_WINDOWS,
            active_loss: None,
            red_run_start: None,
            red_has_lossy: false,
            red_healthy_gap: HEALTHY_GAP_WINDOWS,
            tcp: std::collections::VecDeque::new(),
            stamp: std::collections::VecDeque::new(),
        }
    }
}

fn episode_key(key: &DirKey, onset: i64, kind: EpisodeKind) -> String {
    let fam = match key.family {
        Family::Ipv4 => "ipv4",
        Family::Ipv6 => "ipv6",
    };
    format!(
        "{}>{}|{fam}|{onset}|{}",
        key.source,
        key.destination,
        kind.as_str()
    )
}

fn push_trailing(
    deque: &mut std::collections::VecDeque<(i64, u32, u32)>,
    window_start: i64,
    sent: u32,
    answered: u32,
) {
    if deque.back().is_some_and(|(w, _, _)| *w == window_start) {
        deque.pop_back();
    }
    deque.push_back((window_start, sent, answered));
    while deque.len() > 64 {
        deque.pop_front();
    }
}

/// Red/unreachable due to loss for one protocol in the newest Window: either
/// the newest Window is unreachable, or the trailing loss span is over the
/// red loss limit and still losing (the same rule as the Matrix, ignoring
/// latency so a latency-only red path never triggers loss coverage).
fn protocol_red_due_loss(
    deque: &std::collections::VecDeque<(i64, u32, u32)>,
    newest_sent: u32,
    newest_answered: u32,
    protocol: pingmesh_export::Protocol,
    thresholds: &crate::config::Thresholds,
) -> bool {
    if newest_sent > 0 && newest_answered == 0 {
        return true;
    }
    let windows = thresholds.loss_windows(protocol).max(1) as usize;
    let span = windows.min(deque.len());
    if span == 0 {
        return false;
    }
    let mut sent = 0u64;
    let mut answered = 0u64;
    for (_, s, a) in deque.iter().rev().take(span) {
        sent += u64::from(*s);
        answered += u64::from(*a);
    }
    let recent_n = thresholds.loss_recent_windows_for(protocol) as usize;
    let recent_lost: u64 = if recent_n == 0 {
        0
    } else {
        deque
            .iter()
            .rev()
            .take(recent_n.min(deque.len()))
            .map(|(_, s, a)| u64::from(s.saturating_sub(*a)))
            .sum()
    };
    let min_sent = thresholds.loss_min_pings_for(protocol);
    let enough = sent >= min_sent;
    let ongoing = recent_n == 0 || recent_lost > 0;
    let lost = sent.saturating_sub(answered) as f64;
    let factor = thresholds.loss_factor_for(protocol);
    enough && ongoing && sent > 0 && lost * 100.0 > thresholds.red_loss_pct * factor * sent as f64
}

/// In-memory state: the job queue, episode/cooldown state, and the bounded
/// operator-visible status map. Lost on restart, which permits at most one
/// exemption per currently active episode key.
pub(crate) struct Gate {
    state: Mutex<GateState>,
    /// Wakes manual "Trace now" waiters when a permit is released.
    notify: tokio::sync::Notify,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            state: Mutex::new(GateState::default()),
            notify: tokio::sync::Notify::new(),
        }
    }
}

#[derive(Default)]
struct GateState {
    queue: Vec<Job>,
    running_in_fleet: u32,
    running_on: HashMap<String, u32>,
    /// Automatic traces running on each Probe. At most one at a time per
    /// source Probe, whatever the destination or Mesh (issue #32).
    running_auto_on: HashMap<String, u32>,
    /// When an automatic trace of (source, destination, family) was last
    /// started, successful or not.
    last_auto: HashMap<(String, String, Family), LastAuto>,
    /// Per directed path episode state (2 h TTL), sized from the Probe
    /// inventory so active/recent episodes are never evicted.
    episodes: HashMap<DirKey, EpisodeState>,
    /// Inventory-derived minimum keys for episodes and status maps.
    episode_max: usize,
    status_max: usize,
    /// Current coverage targets shown on the Pair page and used for incident
    /// traced-path counts (1 h, 2048 keys).
    targets: HashMap<DirKey, CoverageTarget>,
    /// Last status outcome for a direction (1 h, 2048 keys).
    outcomes: HashMap<DirKey, Outcome>,
    /// Running traces by direction.
    running_jobs: HashMap<DirKey, Vec<RunningJob>>,
    next_running_id: u64,
    /// Last successful trace start/store by direction, with origin.
    traced: HashMap<DirKey, (i64, TraceProtocol, String)>,
    /// Probes with at least one manual request waiting for a slot. New
    /// automatic traces on these Probes stop, and the last fleet slot(s)
    /// stay reserved for manual work.
    manual_waiting: HashMap<String, u32>,
    /// Probes currently running a manual trace; new automatic traces on
    /// these Probes also stop (manual traces do not overlap on one host).
    manual_active: HashMap<String, u32>,
}

#[derive(Clone, Debug)]
struct RunningJob {
    id: u64,
    at: i64,
    protocol: TraceProtocol,
}

/// Holds one `running_jobs` entry; removes only its own unique entry when
/// dropped, so a cancelled trace never leaves a stale `running` status and
/// ending one trace cannot clear another still running on the same key.
struct RunningGuard<'a> {
    gate: &'a Gate,
    key: DirKey,
    id: u64,
}

#[derive(Clone, Debug)]
enum Outcome {
    Queued { at: i64, reason: Option<String> },
    NotTraced { at: i64, reason: String },
}

impl GateState {
    fn remove_running(&mut self, key: &DirKey, id: u64) {
        let empty = if let Some(jobs) = self.running_jobs.get_mut(key) {
            jobs.retain(|j| j.id != id);
            jobs.is_empty()
        } else {
            false
        };
        if empty {
            self.running_jobs.remove(key);
        }
    }

    fn prune(&mut self, now: i64) {
        self.episodes
            .retain(|_, e| now - e.last_seen <= EPISODE_TTL_SECS);
        let episode_max = self.episode_max.max(EPISODE_MAX_KEYS);
        if self.episodes.len() > episode_max {
            // Never evict an active episode or one seen within the healthy
            // gap: doing so would reset its onset and exemption.
            let recent = now - i64::from(HEALTHY_GAP_WINDOWS) * 60;
            let mut keys: Vec<(DirKey, i64)> = self
                .episodes
                .iter()
                .filter(|(_, e)| {
                    e.active_loss.is_none() && e.red_run_start.is_none() && e.last_seen <= recent
                })
                .map(|(k, e)| (k.clone(), e.last_seen))
                .collect();
            keys.sort_by_key(|(_, seen)| *seen);
            let drop_n = self.episodes.len() - episode_max;
            for (k, _) in keys.into_iter().take(drop_n) {
                self.episodes.remove(&k);
            }
        }
        self.last_auto.retain(|_, l| now - l.at <= EPISODE_TTL_SECS);
        self.outcomes.retain(|_, o| match o {
            Outcome::Queued { at, .. } | Outcome::NotTraced { at, .. } => {
                now - *at <= STATUS_TTL_SECS
            }
        });
        self.targets
            .retain(|_, t| now - t.updated_at <= STATUS_TTL_SECS);
        let status_max = self.status_max.max(STATUS_MAX_KEYS);
        let trim_map = |len: usize, max: usize| len.saturating_sub(max);
        if self.targets.len() > status_max {
            let mut keys: Vec<(DirKey, i64)> = self
                .targets
                .iter()
                .map(|(k, t)| (k.clone(), t.updated_at))
                .collect();
            keys.sort_by_key(|(_, at)| *at);
            let drop_n = trim_map(self.targets.len(), status_max);
            for (k, _) in keys.into_iter().take(drop_n) {
                self.targets.remove(&k);
            }
        }
        if self.outcomes.len() > status_max {
            let mut keys: Vec<(DirKey, i64)> = self
                .outcomes
                .iter()
                .map(|(k, o)| {
                    let at = match o {
                        Outcome::Queued { at, .. } | Outcome::NotTraced { at, .. } => *at,
                    };
                    (k.clone(), at)
                })
                .collect();
            keys.sort_by_key(|(_, at)| *at);
            let drop_n = self.outcomes.len() - status_max;
            for (k, _) in keys.into_iter().take(drop_n) {
                self.outcomes.remove(&k);
            }
        }
        if self.traced.len() > 4096 {
            let mut keys: Vec<(DirKey, i64)> = self
                .traced
                .iter()
                .map(|(k, (at, _, _))| (k.clone(), *at))
                .collect();
            keys.sort_by_key(|(_, at)| *at);
            let drop_n = self.traced.len() - 4096;
            for (k, _) in keys.into_iter().take(drop_n) {
                self.traced.remove(&k);
            }
        }
    }

    /// Queues `job`, or refreshes the same queued job: newest evidence,
    /// maximum loss, highest urgency, highest priority and latest expiry.
    /// The episode onset/identity follows the newest onset not yet traced,
    /// independent of insertion order across directions and families.
    fn push(&mut self, job: Job, now: i64) -> bool {
        self.prune(now);
        let idx = self.queue.iter().position(|j| j.key() == job.key());
        if let Some(idx) = idx {
            let last_at = self
                .last_auto
                .get(&(job.source.clone(), job.destination.clone(), job.family))
                .map(|l| l.at);
            let queued = &self.queue[idx];
            let candidate_untraced = last_at.is_none_or(|at| at < job.onset);
            let queued_untraced = last_at.is_none_or(|at| at < queued.onset);
            let take_episode = match (candidate_untraced, queued_untraced) {
                (true, false) => true,
                (false, true) => false,
                _ => {
                    job.onset > queued.onset
                        || (job.onset == queued.onset && job.evidence_at > queued.evidence_at)
                }
            };
            let queued = &mut self.queue[idx];
            queued.evidence_at = queued.evidence_at.max(job.evidence_at);
            queued.expires_at = queued.expires_at.max(job.expires_at);
            queued.loss_pct = queued.loss_pct.max(job.loss_pct);
            queued.lost = queued.lost.max(job.lost);
            if job.urgency < queued.urgency {
                queued.urgency = job.urgency;
                queued.reason = job.reason;
            }
            queued.tier = queued.tier.min(job.tier);
            if take_episode {
                queued.episode_key = job.episode_key.clone();
                queued.onset = job.onset;
            }
            queued.deferred_reason = None;
            self.outcomes.insert(
                queued.dir_key(),
                Outcome::Queued {
                    at: queued.enqueued_at,
                    reason: None,
                },
            );
            false
        } else {
            let key = job.dir_key();
            let enqueued_at = job.enqueued_at;
            self.outcomes.insert(
                key,
                Outcome::Queued {
                    at: enqueued_at,
                    reason: None,
                },
            );
            self.queue.push(job);
            true
        }
    }

    /// Whether this direction was traced too recently to run `job`. A loss
    /// episode's first trace is exempt (one per direction per episode); a
    /// trace started during the episode consumes that exemption and normal
    /// intervals apply after it. A baseline before the episode does not stop
    /// the episode's exempt trace.
    fn too_soon(&self, job: &Job, now: i64, min_interval: i64) -> bool {
        let Some(last) =
            self.last_auto
                .get(&(job.source.clone(), job.destination.clone(), job.family))
        else {
            return false;
        };
        if matches!(
            job.kind,
            JobKind::LossEvidence | JobKind::IncidentAttachment
        ) && last.at < job.onset
        {
            return false;
        }
        if last.reason == Reason::Periodic && job.reason != Reason::Periodic {
            return false;
        }
        let wait = if job.urgency == Urgency::Incident && last.clean {
            min_interval.min(RETRACE_CLEAN_SECS)
        } else {
            min_interval
        };
        now - last.at < wait
    }

    fn mark_not_traced(&mut self, key: DirKey, at: i64, reason: &str) {
        let reason: String = reason.chars().take(200).collect();
        self.outcomes.insert(key, Outcome::NotTraced { at, reason });
    }

    fn sweep_expired(&mut self, now: i64) -> usize {
        let mut expired = Vec::new();
        self.queue.retain(|j| {
            if now >= j.expires_at {
                expired.push(j.clone());
                false
            } else {
                true
            }
        });
        for j in &expired {
            self.outcomes.insert(
                j.dir_key(),
                Outcome::NotTraced {
                    at: now,
                    reason: "expired".to_string(),
                },
            );
        }
        expired.len()
    }

    /// Takes the best runnable queued job whose source is available. Expired
    /// jobs are removed and recorded; cooldown jobs stay queued with their
    /// reason and never block a runnable job.
    fn pop_best(
        &mut self,
        available_sources: &HashSet<String>,
        now: i64,
        min_interval: i64,
    ) -> Option<(DirKey, Job)> {
        self.sweep_expired(now);
        let mut best: Option<usize> = None;
        let mut cooldown: Vec<(usize, String)> = Vec::new();
        for (i, job) in self.queue.iter().enumerate() {
            if !available_sources.contains(&job.source) {
                continue;
            }
            if self.too_soon(job, now, min_interval) {
                let until = self
                    .last_auto
                    .get(&(job.source.clone(), job.destination.clone(), job.family))
                    .map(|l| l.at + min_interval);
                cooldown.push((
                    i,
                    format!(
                        "cooldown until {}{}",
                        crate::html::format_utc(until.unwrap_or(now)),
                        ""
                    ),
                ));
                continue;
            }
            if best.is_none_or(|b| cmp_priority(job, &self.queue[b]) == std::cmp::Ordering::Less) {
                best = Some(i);
            }
        }
        for (i, reason) in cooldown {
            if let Some(job) = self.queue.get_mut(i) {
                job.deferred_reason = Some(reason.clone());
                self.outcomes.insert(
                    job.dir_key(),
                    Outcome::Queued {
                        at: job.enqueued_at,
                        reason: Some(reason),
                    },
                );
            }
        }
        let idx = best?;
        let job = self.queue.remove(idx);
        let key = job.dir_key();
        Some((key, job))
    }
}

impl Gate {
    pub(crate) fn wait_manual(&self, source: &str) -> ManualWaiting<'_> {
        {
            let mut s = self.state.lock().unwrap();
            *s.manual_waiting.entry(source.to_string()).or_default() += 1;
        }
        ManualWaiting {
            gate: self,
            source: source.to_string(),
            waiting: true,
        }
    }

    pub(crate) async fn notified(&self) {
        self.notify.notified().await;
    }

    /// Starts a manual trace only when its source Probe has no active trace
    /// and fleet capacity is available. Waits are handled by the caller,
    /// bounded by one trace deadline.
    fn try_begin_manual(
        &self,
        source: &str,
        max_per_probe: u32,
        max_in_fleet: u32,
    ) -> Result<Permit<'_>, Busy> {
        let mut s = self.state.lock().unwrap();
        if s.running_in_fleet >= max_in_fleet {
            return Err(Busy(format!(
                "busy: {max_in_fleet} traces are already running in the fleet"
            )));
        }
        let on = s.running_on.get(source).copied().unwrap_or(0);
        if on > 0 || on >= max_per_probe.max(1) {
            return Err(Busy(format!(
                "busy: an automatic or manual trace is already running on {source}"
            )));
        }
        *s.running_on.entry(source.to_string()).or_default() += 1;
        *s.manual_active.entry(source.to_string()).or_default() += 1;
        s.running_in_fleet += 1;
        Ok(Permit {
            gate: self,
            source: source.to_string(),
            automatic: false,
        })
    }

    /// Atomically checks fleet and per-Probe capacity, marks Host-suspect
    /// jobs, takes the best runnable job and reserves its automatic slot.
    /// Returns `None` when capacity is full (so the caller can stop
    /// dispatching instead of spinning on Busy).
    fn next_automatic(
        &self,
        in_flight_sources: &HashSet<String>,
        skipped_sources: &HashSet<String>,
        suspects: &HashSet<String>,
        now: i64,
        min_interval: i64,
        max_per_probe: u32,
        max_in_fleet: u32,
    ) -> Option<(Job, Permit<'_>)> {
        let mut s = self.state.lock().unwrap();
        s.prune(now);
        s.sweep_expired(now);
        for job in s.queue.iter_mut() {
            if suspects.contains(&job.source) {
                job.deferred_reason = Some("Host-suspect".into());
            }
        }
        if s.running_in_fleet >= max_in_fleet {
            return None;
        }
        let manual_sources: HashSet<String> = s
            .manual_waiting
            .keys()
            .chain(s.manual_active.keys())
            .cloned()
            .collect();
        // A manual request that has started is in both maps until its trace
        // ends; do not count it twice against the fleet reservation.
        let pending_manual: u32 = s
            .manual_waiting
            .iter()
            .map(|(source, count)| {
                count.saturating_sub(s.manual_active.get(source).copied().unwrap_or(0))
            })
            .sum();
        if pending_manual > 0 && s.running_in_fleet.saturating_add(pending_manual) >= max_in_fleet {
            return None;
        }
        let sources: HashSet<String> = s
            .queue
            .iter()
            .filter(|j| {
                !in_flight_sources.contains(&j.source)
                    && !skipped_sources.contains(&j.source)
                    && !manual_sources.contains(&j.source)
                    && !suspects.contains(&j.source)
                    && s.running_auto_on.get(&j.source).copied().unwrap_or(0) == 0
                    && s.running_on.get(&j.source).copied().unwrap_or(0) < max_per_probe
            })
            .map(|j| j.source.clone())
            .collect();
        if sources.is_empty() {
            return None;
        }
        let (_, job) = s.pop_best(&sources, now, min_interval)?;
        let source = job.source.clone();
        *s.running_on.entry(source.clone()).or_default() += 1;
        *s.running_auto_on.entry(source.clone()).or_default() += 1;
        s.running_in_fleet += 1;
        drop(s);
        Some((
            job,
            Permit {
                gate: self,
                source,
                automatic: true,
            },
        ))
    }

    fn try_begin(
        &self,
        source: &str,
        max_per_probe: u32,
        max_in_fleet: u32,
        automatic: bool,
    ) -> Result<Permit<'_>, Busy> {
        let mut s = self.state.lock().unwrap();
        if s.running_in_fleet >= max_in_fleet {
            return Err(Busy(format!(
                "busy: {max_in_fleet} traces are already running in the fleet"
            )));
        }
        if automatic
            && (s.manual_waiting.contains_key(source) || s.manual_active.contains_key(source))
        {
            return Err(Busy(format!("busy: manual trace waiting on {source}")));
        }
        // Automatic traces are serialized per source Probe: overlapping mtr
        // runs from one Probe are not proven harmless and were correlated
        // with destination-loss verdicts (issue #32). Manual traces now wait
        // for the active trace/host lock and then run in priority.
        if automatic && s.running_auto_on.get(source).copied().unwrap_or(0) > 0 {
            return Err(Busy(format!(
                "busy: an automatic trace is already running on {source}"
            )));
        }
        let on = s.running_on.entry(source.to_string()).or_default();
        if *on >= max_per_probe {
            return Err(Busy(format!(
                "busy: {max_per_probe} traces are already running on {source}"
            )));
        }
        *on += 1;
        s.running_in_fleet += 1;
        if automatic {
            *s.running_auto_on.entry(source.to_string()).or_default() += 1;
        }
        Ok(Permit {
            gate: self,
            source: source.to_string(),
            automatic,
        })
    }

    fn begin_running(&self, key: &DirKey, at: i64, protocol: TraceProtocol) -> RunningGuard<'_> {
        let mut s = self.state.lock().unwrap();
        s.next_running_id = s.next_running_id.wrapping_add(1);
        let id = s.next_running_id;
        s.running_jobs
            .entry(key.clone())
            .or_default()
            .push(RunningJob { id, at, protocol });
        RunningGuard {
            gate: self,
            key: key.clone(),
            id,
        }
    }

    fn finish_running(
        &self,
        key: &DirKey,
        running_id: u64,
        started_at: i64,
        protocol: TraceProtocol,
        origin: &str,
        error: Option<String>,
    ) {
        let mut s = self.state.lock().unwrap();
        s.remove_running(key, running_id);
        match error {
            None => {
                s.traced
                    .insert(key.clone(), (started_at, protocol, origin.to_string()));
                s.outcomes.insert(
                    key.clone(),
                    Outcome::Queued {
                        at: started_at,
                        reason: Some("traced".to_string()),
                    },
                );
            }
            Some(reason) => {
                let at = s
                    .last_auto
                    .get(&(key.source.clone(), key.destination.clone(), key.family))
                    .map_or(started_at, |l| l.at);
                let reason: String = reason.chars().take(200).collect();
                s.outcomes
                    .insert(key.clone(), Outcome::NotTraced { at, reason });
            }
        }
    }

    /// Number of distinct unordered paths with a trace in either direction
    /// in one of the incident's families started at or after `since`.
    pub(crate) fn traced_paths_count(
        &self,
        paths: &[String],
        since: i64,
        families: &[String],
    ) -> u32 {
        let s = self.state.lock().unwrap();
        let mut count = 0u32;
        for p in paths {
            let Some((a, b)) = p.split_once('>') else {
                continue;
            };
            let fams: Vec<Family> = families
                .iter()
                .filter_map(|f| match f.as_str() {
                    "ipv4" => Some(Family::Ipv4),
                    "ipv6" => Some(Family::Ipv6),
                    _ => None,
                })
                .collect();
            let families = if fams.is_empty() {
                vec![Family::Ipv4, Family::Ipv6]
            } else {
                fams
            };
            let covered = families.into_iter().any(|family| {
                [DirKey::new(a, b, family), DirKey::new(b, a, family)]
                    .into_iter()
                    .any(|k| s.traced.get(&k).is_some_and(|(at, _, _)| *at >= since))
            });
            if covered {
                count += 1;
            }
        }
        count
    }
}

struct ValidatedEarly {
    source: String,
    destination: String,
    family: Family,
    started_at: i64,
    trace_id: String,
    clean: bool,
    row: String,
}

fn clickhouse_quote(text: &str) -> String {
    text.replace('\\', "\\\\").replace('\'', "\\'")
}

fn inventory_ipv4(address: &str) -> Option<std::net::Ipv4Addr> {
    let host = address.rsplit_once('@').map(|(_, h)| h).unwrap_or(address);
    host.parse().ok()
}

impl Controller {
    fn trace_config(&self) -> &crate::config::TracesConfig {
        &self.inner.config.traces
    }

    /// The families a trace between these two Probes can use.
    fn trace_families(a: &ProbeConfig, b: &ProbeConfig) -> Vec<Family> {
        let mut f = vec![Family::Ipv4];
        if a.ipv6.is_some() && b.ipv6.is_some() {
            f.push(Family::Ipv6);
        }
        f
    }

    /// Runs one trace now and stores it. Primary only.
    pub async fn trace_pair(
        &self,
        role: &PrimaryRole,
        source: &str,
        destination: &str,
        family: Family,
        protocol: TraceProtocol,
        reason: Reason,
    ) -> anyhow::Result<Trace> {
        let probes = self.probes();
        let src = probes
            .iter()
            .find(|p| p.metro == source)
            .with_context(|| format!("no Probe {source}"))?;
        let dst = probes
            .iter()
            .find(|p| p.metro == destination)
            .with_context(|| format!("no Probe {destination}"))?;
        if source == destination {
            bail!("a Pair needs two different Probes");
        }
        if !Self::trace_families(src, dst).contains(&family) {
            bail!("{source} and {destination} have no common IPv6 address");
        }
        let cfg = self.trace_config();
        let automatic = reason != Reason::Manual;
        if !automatic {
            // Manual "Trace now": mark the Probe manual_waiting so no new
            // automatic trace starts there, wait for an active trace or host
            // lock to finish (bounded by one 90 s trace deadline), then run
            // ahead of queued automatic work. Manual runs during Silences.
            let mut waiting = self.inner.traces.wait_manual(source);
            let deadline = self.inner.clock.now().saturating_add(TRACE_DEADLINE_SECS);
            // A busy host lock is retried at a bounded interval instead of
            // opening a new SSH trace request every 100 ms.
            let retry = std::time::Duration::from_secs(1);
            loop {
                if self.inner.clock.now() >= deadline {
                    return Err(anyhow::Error::new(Busy(
                        "busy: Probe is already tracing; try again".into(),
                    )));
                }
                match self.inner.traces.try_begin_manual(
                    source,
                    cfg.max_per_probe.max(1),
                    cfg.max_in_fleet,
                ) {
                    Ok(permit) => {
                        // Keep manual_waiting set during the attempt so no
                        // automatic trace can slip into the retry gap; it is
                        // cleared once the attempt has finished.
                        let result = self
                            .trace_pair_with_permit(
                                role,
                                source,
                                destination,
                                family,
                                protocol,
                                reason,
                                permit,
                            )
                            .await;
                        match result {
                            Err(e)
                                if e.downcast_ref::<Busy>().is_some()
                                    && self.inner.clock.now() < deadline =>
                            {
                                let _ =
                                    tokio::time::timeout(retry, self.inner.traces.notified()).await;
                                continue;
                            }
                            other => {
                                waiting.mark_started();
                                return other;
                            }
                        }
                    }
                    Err(_busy) => {
                        let _ = tokio::time::timeout(retry, self.inner.traces.notified()).await;
                    }
                }
            }
        }
        let permit = self
            .inner
            .traces
            .try_begin(source, cfg.max_per_probe, cfg.max_in_fleet, automatic)
            .map_err(anyhow::Error::new)?;
        self.trace_pair_with_permit(role, source, destination, family, protocol, reason, permit)
            .await
    }

    async fn trace_pair_with_permit(
        &self,
        _role: &PrimaryRole,
        source: &str,
        destination: &str,
        family: Family,
        protocol: TraceProtocol,
        reason: Reason,
        _permit: Permit<'_>,
    ) -> anyhow::Result<Trace> {
        let probes = self.probes();
        let src = probes
            .iter()
            .find(|p| p.metro == source)
            .with_context(|| format!("no Probe {source}"))?;
        let _dst = probes
            .iter()
            .find(|p| p.metro == destination)
            .with_context(|| format!("no Probe {destination}"))?;
        let cfg = self.trace_config();
        let fam = if family == Family::Ipv4 { 4 } else { 6 };
        // A trace of loss sends more packets: ten see no loss at all in 60%
        // of runs over a path that loses 5%.
        let count = if reason == Reason::Transition {
            cfg.count.max(cfg.loss_count)
        } else {
            cfg.count
        };
        // When it began, so it can be compared with the loss: storing the
        // time after mtr, the host state and the names made every trace look
        // later than it was.
        let started_at = self.inner.clock.now();
        let dir_key = DirKey::new(source, destination, family);
        let running = self
            .inner
            .traces
            .begin_running(&dir_key, started_at, protocol);
        let running_id = running.id;
        let result: anyhow::Result<Trace> = async {
            let out = match self
                .inner
                .transport
                .trace(src, destination, fam, protocol, count)
                .await
            {
                Ok(out) => out,
                Err(e) if e.is_busy() => {
                    return Err(anyhow::Error::new(Busy(
                        "busy: trace lock held".into(),
                    )));
                }
                Err(e) => {
                    return Err(anyhow::anyhow!(
                        "tracing {source} -> {destination}: {e}"
                    ));
                }
            };
            let mut parsed: AgentTrace = serde_json::from_str(out.trim())
                .with_context(|| format!("the trace from {source} is not valid JSON"))?;
            let path_error = parsed
                .path_error
                .as_deref()
                .map(str::trim)
                .filter(|e| !e.is_empty())
                .map(bound_path_error);
            let path_failed = path_error.is_some();
            if path_failed {
                if !parsed.dest_probe.as_ref().is_some_and(DestProbe::has_usable_result) {
                    let dest_error = parsed
                        .dest_probe
                        .as_ref()
                        .and_then(|p| p.error.as_deref())
                        .unwrap_or("no probes recorded");
                    let message = format!(
                        "destination probe has no usable result ({dest_error}); path report failed: {}",
                        path_error.as_deref().unwrap_or("")
                    );
                    anyhow::bail!("{}", bound_path_error(&message));
                }
                // A failed path report has no hops and no raw report; keep
                // the destination measurement and error instead.
                parsed.hops.clear();
                parsed.raw.clear();
            }
            // Host state is captured beside the trace and stored additively. A
            // failed or empty capture leaves the old-row-compatible empty string
            // and never discards the trace itself.
            let host_state = self
                .inner
                .transport
                .host_state(src)
                .await
                .ok()
                .map(|raw| parse_host_state_output(&raw))
                .filter(HostState::has_data);
            let host_state_json = host_state
                .as_ref()
                .map(encode_host_state)
                .unwrap_or_default();
            if cfg.resolve_hostnames {
                let mut seen = HashSet::new();
                let addrs: Vec<String> = parsed
                    .hops
                    .iter()
                    .flat_map(|h| h.addresses())
                    .filter(|a| seen.insert((*a).to_string()))
                    .map(str::to_string)
                    .collect();
                let names = self.inner.transport.reverse_dns(&addrs).await;
                for h in &mut parsed.hops {
                    h.host = h.addr.as_ref().and_then(|a| names.get(a).cloned());
                    h.hosts = h
                        .addresses()
                        .into_iter()
                        .filter_map(|a| names.get(a).map(|n| (a.to_string(), n.clone())))
                        .collect();
                }
            }
            let hash = if path_failed {
                String::new()
            } else {
                path_hash(&parsed.hops)
            };
            // The destination answered anywhere (main line or an extra-address
            // line at any TTL): an earlier-TTL response is not "did not reach".
            // On a failed path report the destination probe is the evidence:
            // any probe answered by the peer (including a late reply) reached it.
            let reached = if path_failed {
                parsed.dest_probe.as_ref().is_some_and(|p| {
                    p.probes.iter().any(|r| {
                        matches!(r.outcome, DestOutcome::Answered | DestOutcome::Late)
                    })
                })
            } else {
                parsed
                    .hops
                    .iter()
                    .any(|h| h.addresses().into_iter().any(|a| a == parsed.addr))
            };
            let timing_json = parsed
                .timing
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?
                .unwrap_or_default();
            let row = serde_json::json!({
                "started_at": started_at,
                "source": source,
                "destination": destination,
                "family": family,
                "protocol": protocol,
                "reason": reason,
                "path_hash": hash,
                "hop_count": parsed.hops.len().min(u16::MAX as usize),
                "reached": u8::from(reached),
                "hops": serde_json::to_string(&parsed.hops)?,
                "raw": parsed.raw,
                "requested_count": parsed.count,
                "destination_addr": parsed.addr,
                "dest_probe": parsed.dest_probe.as_ref().map(serde_json::to_string).transpose()?.unwrap_or_default(),
                "host_state": host_state_json,
                "timing": timing_json,
                "path_error": path_error.as_deref().unwrap_or(""),
            })
            .to_string();
            self.inner
                .store
                .run_write(
                    "INSERT INTO traces (started_at, source, destination, family, protocol, reason, path_hash, hop_count, reached, hops, raw, requested_count, destination_addr, dest_probe, host_state, timing, path_error) FORMAT JSONEachRow",
                    &[],
                    Some(row),
                    true,
                )
                .await?;
            // Compare with the one before, as the list will.
            let list = self
                .traces_of(source, destination, Some(family), 2 * LIST_LIMIT)
                .await?;
            list.into_iter()
                .find(|t| {
                    t.started_at == started_at
                        && t.source == source
                        && t.destination == destination
                        && t.family == family
                        && t.protocol == protocol
                })
                .context("the trace just stored is missing")
        }
        .await;
        match &result {
            Ok(_) => self.inner.traces.finish_running(
                &dir_key,
                running_id,
                started_at,
                protocol,
                "Controller",
                None,
            ),
            Err(e) => self.inner.traces.finish_running(
                &dir_key,
                running_id,
                started_at,
                protocol,
                "Controller",
                Some(format!("failed: {e:#}")),
            ),
        }
        result
    }

    /// A manual trace of a Pair: both directions, both Meshes the Probes
    /// share, using ICMP `mtr` for the standard vendor-report form. One result per trace.
    pub async fn trace_pair_everything(
        &self,
        role: &PrimaryRole,
        a: &str,
        b: &str,
        only_family: Option<Family>,
    ) -> anyhow::Result<Vec<Result<Trace, String>>> {
        let probes = self.probes();
        let pa = probes
            .iter()
            .find(|p| p.metro == a)
            .with_context(|| format!("no Probe {a}"))?;
        let pb = probes
            .iter()
            .find(|p| p.metro == b)
            .with_context(|| format!("no Probe {b}"))?;
        // One ICMP chain per direction, each running its Meshes one after
        // the other. The two directions run side by side.
        let families: Vec<Family> = Self::trace_families(pa, pb)
            .into_iter()
            .filter(|f| only_family.is_none_or(|o| o == *f))
            .collect();
        let mut chains = Vec::new();
        for (s, d) in [(a, b), (b, a)] {
            chains.push((s, d, TraceProtocol::Icmp));
        }
        let families = &families;
        let futs = chains.into_iter().map(|(s, d, protocol)| async move {
            let mut done = Vec::new();
            for &family in families {
                done.push(
                    self.trace_pair(role, s, d, family, protocol, Reason::Manual)
                        .await
                        .map_err(|e| format!("{e:#}")),
                );
            }
            done
        });
        Ok(futures_util::future::join_all(futs)
            .await
            .into_iter()
            .flatten()
            .collect())
    }

    /// Loads each Probe's checkpointed early-trace outbox cursor once at
    /// Controller startup, alongside the Window ingest cursors.
    pub(crate) async fn outbox_cursors(store: &Store) -> anyhow::Result<HashMap<String, String>> {
        #[derive(Deserialize)]
        struct Row {
            metro: String,
            cursor: String,
        }
        let rows: Vec<Row> = store
            .select("SELECT metro, cursor FROM trace_cursors FINAL", &[])
            .await?;
        Ok(rows.into_iter().map(|r| (r.metro, r.cursor)).collect())
    }

    /// Writes one batched checkpoint of dirty early-trace outbox cursors.
    pub(crate) async fn insert_outbox_cursors(
        store: &Store,
        cursors: &[(String, String)],
    ) -> anyhow::Result<()> {
        let mut body = String::new();
        for (metro, cursor) in cursors {
            body += &serde_json::json!({ "metro": metro, "cursor": cursor }).to_string();
            body.push('\n');
        }
        if !body.is_empty() {
            store
                .run_write(
                    "INSERT INTO trace_cursors (metro, cursor) FORMAT JSONEachRow",
                    &[],
                    Some(body),
                    true,
                )
                .await?;
        }
        Ok(())
    }

    /// The newest traces of a Pair, both directions (`a` and `b` in either
    /// order), newest first, with `path_changed` worked out.
    pub async fn traces_of(
        &self,
        a: &str,
        b: &str,
        family: Option<Family>,
        limit: usize,
    ) -> anyhow::Result<Vec<Trace>> {
        #[derive(Deserialize)]
        struct Row {
            ts: i64,
            source: String,
            destination: String,
            family: Family,
            protocol: TraceProtocol,
            reason: Reason,
            path_hash: String,
            reached: u8,
            hops: String,
            raw: String,
            #[serde(default)]
            requested_count: u32,
            #[serde(default)]
            destination_addr: String,
            #[serde(default)]
            dest_probe: String,
            #[serde(default)]
            host_state: String,
            #[serde(default)]
            timing: String,
            #[serde(default)]
            path_error: String,
            prev_hash: String,
        }
        let fam = match family {
            Some(Family::Ipv4) => "AND family = 'ipv4'",
            Some(Family::Ipv6) => "AND family = 'ipv6'",
            None => "",
        };
        // `prev_hash`: the hash of the last trace **with a valid non-empty
        // path hash** before this one, in the same direction, Mesh and
        // protocol, over all the Pair's history. Empty-hash failed path
        // reports are excluded from the window and unioned back with no
        // previous hash, so they cause no false route change and neither
        // they nor the next valid trace compare against an empty hash.
        let rows: Vec<Row> = self
            .inner
            .store
            .select(
                &format!(
                    "SELECT ts, source, destination, family, protocol, reason,
                        path_hash, reached, hops, raw, requested_count,
                        destination_addr, dest_probe, host_state, timing,
                        path_error, prev_hash
                     FROM (
                        SELECT toUnixTimestamp(started_at) AS ts, source, destination,
                            family, protocol, reason, path_hash, reached, hops, raw,
                            requested_count, destination_addr, dest_probe, host_state, timing,
                            path_error,
                            lagInFrame(path_hash, 1, '') OVER (
                                PARTITION BY source, destination, family, protocol
                                ORDER BY started_at
                                ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS prev_hash
                         FROM traces
                         WHERE ((source = {{a:String}} AND destination = {{b:String}})
                             OR (source = {{b:String}} AND destination = {{a:String}})) {fam}
                           AND path_hash != ''
                        UNION ALL
                        SELECT toUnixTimestamp(started_at) AS ts, source, destination,
                            family, protocol, reason, path_hash, reached, hops, raw,
                            requested_count, destination_addr, dest_probe, host_state, timing,
                            path_error, '' AS prev_hash
                         FROM traces
                         WHERE ((source = {{a:String}} AND destination = {{b:String}})
                             OR (source = {{b:String}} AND destination = {{a:String}})) {fam}
                           AND path_hash = ''
                     )
                     ORDER BY ts DESC, source
                     LIMIT {limit}
                     SETTINGS output_format_json_quote_64bit_integers = 0"
                ),
                &[("a", a.to_string()), ("b", b.to_string())],
            )
            .await?;
        rows.into_iter()
            .map(|r| {
                let mut hops: Vec<Hop> = serde_json::from_str(&r.hops)?;
                fill_addresses_from_raw(&mut hops, &r.raw);
                let reached = r.reached != 0;
                let requested = r.requested_count;
                let dest = (!r.destination_addr.is_empty()).then_some(r.destination_addr.as_str());
                let dest_probe: Option<DestProbe> = if r.dest_probe.is_empty() {
                    None
                } else {
                    Some(serde_json::from_str(&r.dest_probe).unwrap_or_else(|e| {
                        DestProbe::failure(
                            30,
                            requested,
                            900,
                            "unknown",
                            format!("invalid stored destination probe: {e}"),
                        )
                    }))
                };
                let path_error =
                    (!r.path_error.is_empty()).then(|| bound_path_error(&r.path_error));
                let destination_verdict = dest_probe.as_ref().map(dest_probe_verdict);
                let verdict = match &path_error {
                    Some(error) => {
                        let result = destination_verdict
                            .unwrap_or_else(|| "unknown (no destination probe)".into());
                        format!("Path report failed: {error}; destination result: {result}")
                    }
                    None => destination_verdict
                        .unwrap_or_else(|| verdict_at(&hops, reached, requested, dest)),
                };
                let first_lossy_ttl = if dest_probe.is_some() || path_error.is_some() {
                    None
                } else {
                    first_lossy_hop_at(&hops, reached, requested, dest)
                };
                let host_state = if r.host_state.is_empty() {
                    None
                } else {
                    serde_json::from_str(&r.host_state).ok()
                };
                let timing = if r.timing.is_empty() {
                    None
                } else {
                    serde_json::from_str(&r.timing).ok()
                };
                Ok(Trace {
                    started_at: r.ts,
                    source: r.source,
                    destination: r.destination,
                    family: r.family,
                    protocol: r.protocol,
                    reason: r.reason,
                    hop_count: hops.len() as u16,
                    reached,
                    first_lossy_ttl,
                    verdict,
                    path_changed: path_error.is_none()
                        && !r.prev_hash.is_empty()
                        && r.prev_hash != r.path_hash,
                    path_hash: r.path_hash,
                    hops,
                    raw: r.raw,
                    dest_probe,
                    timing,
                    path_error,
                    host_state,
                })
            })
            .collect()
    }

    /// The traces to attach to a firing message of `a` (ticket 23): for a
    /// Pair Alert, the newest trace of each direction in the Alert's Mesh
    /// from the last [`ATTACH_MAX_AGE_SECS`] that began at or after `since`,
    /// when the Alert's trouble started: an older one, such as a clean
    /// baseline, says nothing about it. Never runs a trace and never fails:
    /// the message must not wait for mtr. With none, a trace of the Pair is
    /// queued so the next message (a repeat) has one.
    pub(crate) async fn trace_reports_for(
        &self,
        pair: &crate::webhook::PairRef,
        family: Family,
        since: i64,
    ) -> Vec<crate::webhook::TraceReport> {
        let cfg = self.trace_config();
        if !cfg.enabled {
            return Vec::new();
        }
        let now = self.inner.clock.now();
        let list = self
            .traces_of(&pair.source, &pair.destination, Some(family), LIST_LIMIT)
            .await
            .unwrap_or_default();
        let mut out = Vec::new();
        for (s, d) in [
            (&pair.source, &pair.destination),
            (&pair.destination, &pair.source),
        ] {
            if let Some(t) = list.iter().find(|t| {
                t.source == *s
                    && t.destination == *d
                    && t.started_at >= since
                    && now - t.started_at <= ATTACH_MAX_AGE_SECS
            }) {
                out.push(crate::webhook::TraceReport {
                    source: t.source.clone(),
                    destination: t.destination.clone(),
                    mesh: if t.family == Family::Ipv4 {
                        "ipv4"
                    } else {
                        "ipv6"
                    }
                    .into(),
                    protocol: t.protocol.as_str().into(),
                    traced_at: t.started_at,
                    path_changed: t.path_changed,
                    loss_starts_at_hop: t.first_lossy_ttl,
                    verdict: t.verdict.clone(),
                    report: t.raw.clone(),
                });
            } else {
                self.queue_one(s, d, family);
            }
        }
        out
    }

    /// The families a trace between these two Probes can use (helper reused
    /// by the coverage scheduler).
    fn trace_families_for_probes(&self, a: &str, b: &str) -> Vec<Family> {
        let probes = self.probes();
        let (Some(pa), Some(pb)) = (
            probes.iter().find(|p| p.metro == a),
            probes.iter().find(|p| p.metro == b),
        ) else {
            return Vec::new();
        };
        Self::trace_families(pa, pb)
    }

    /// Admits candidates with runnable jobs first. Cooldown jobs stay
    /// queued with their visible reason but are excluded from the per-round,
    /// per-source and global limits; only runnable jobs use cap slots.
    fn admit_trace_candidates(&self, candidates: Vec<Job>, now: i64, label: &str) {
        let total_candidates = candidates.len();
        if total_candidates == 0 {
            return;
        }
        let min_interval = self.trace_config().min_interval_secs as i64;
        let probes_len = self.probes().len();
        let per_source_max = 64usize.max(2 * probes_len.saturating_sub(1));
        let (new_queued, dropped) = {
            let mut gate = self.inner.traces.state.lock().unwrap();
            gate.prune(now);
            let _ = gate.sweep_expired(now);
            let mut classified: Vec<(bool, Job)> = candidates
                .into_iter()
                .map(|job| {
                    let cooldown = gate.too_soon(&job, now, min_interval);
                    (cooldown, job)
                })
                .collect();
            classified.sort_by(|(ac, a), (bc, b)| ac.cmp(bc).then_with(|| cmp_priority(a, b)));
            let mut counts: HashMap<String, usize> = HashMap::new();
            let mut runnable_total = 0usize;
            for j in &gate.queue {
                if !gate.too_soon(j, now, min_interval) {
                    runnable_total += 1;
                    *counts.entry(j.source.clone()).or_default() += 1;
                }
            }
            let mut new_queued = 0usize;
            let mut runnable_new = 0usize;
            let mut dropped = 0usize;
            for (cooldown, job) in classified {
                let existing_idx = gate.queue.iter().position(|j| j.key() == job.key());
                if let Some(idx) = existing_idx {
                    let existing_cooldown = {
                        let existing = &gate.queue[idx];
                        gate.too_soon(existing, now, min_interval)
                    };
                    if existing_cooldown && !cooldown {
                        let source_n = counts.get(&job.source).copied().unwrap_or(0);
                        if runnable_total >= MAX_QUEUE_JOBS
                            || source_n >= per_source_max
                            || runnable_new >= MAX_NEW_JOBS_PER_ROUND
                        {
                            gate.queue.remove(idx);
                            dropped += 1;
                            gate.mark_not_traced(job.dir_key(), now, "cap");
                            continue;
                        }
                        runnable_total += 1;
                        runnable_new += 1;
                        *counts.entry(job.source.clone()).or_default() += 1;
                    }
                    let _ = gate.push(job, now);
                } else if !cooldown {
                    let source_n = counts.get(&job.source).copied().unwrap_or(0);
                    if runnable_total >= MAX_QUEUE_JOBS
                        || source_n >= per_source_max
                        || runnable_new >= MAX_NEW_JOBS_PER_ROUND
                    {
                        dropped += 1;
                        gate.mark_not_traced(job.dir_key(), now, "cap");
                        continue;
                    }
                    let source = job.source.clone();
                    if gate.push(job, now) {
                        new_queued += 1;
                        runnable_total += 1;
                        runnable_new += 1;
                        *counts.entry(source).or_default() += 1;
                    }
                } else if gate.push(job, now) {
                    // Cooldown jobs are visible but do not consume limits.
                    new_queued += 1;
                }
            }
            (new_queued, dropped)
        };
        if dropped > 0 {
            eprintln!(
                "pingmesh controller: traces: queued {new_queued} of {total_candidates} {label} jobs, {dropped} capped"
            );
        }
    }

    /// Pulls every Probe's separate early-trace outbox. Primary only, after
    /// the Window round's own storage and cursor commit, so an outbox failure
    /// never changes Window collection or its cursors.
    pub(crate) async fn pull_early_traces(
        &self,
        _role: &PrimaryRole,
        probes: &[ProbeConfig],
    ) {
        let mut tasks = tokio::task::JoinSet::new();
        for probe in probes.iter().cloned() {
            let this = self.clone();
            tasks.spawn(async move {
                this.pull_early_probe(&probe).await;
            });
        }
        let _ = tasks.join_all().await;
    }

    fn outbox_cursor_for(&self, metro: &str) -> Option<String> {
        self.inner
            .ingest
            .lock()
            .unwrap()
            .outbox_cursors
            .get(metro)
            .cloned()
    }

    fn commit_outbox_success(&self, metro: &str, cursor: &str) {
        let mut state = self.inner.ingest.lock().unwrap();
        if state.outbox_cursors.get(metro).map(String::as_str) == Some(cursor) {
            return;
        }
        state
            .outbox_cursors
            .insert(metro.to_string(), cursor.to_string());
        state.dirty_outbox_cursors.insert(metro.to_string());
    }

    async fn pull_early_probe(&self, probe: &ProbeConfig) {
        let cursor = self.outbox_cursor_for(&probe.metro);
        let stream = match self
            .inner
            .transport
            .export_traces(probe, cursor.as_deref())
            .await
        {
            Ok(Some(stream)) => stream,
            Ok(None) => return, // old Agent: quiet capability-absent no-op
            Err(e) => {
                let msg: String = format!("{e}").chars().take(200).collect();
                eprintln!(
                    "pingmesh controller: early traces {}: export failed: {msg}",
                    probe.metro
                );
                return;
            }
        };
        if let Err(e) = self.ingest_early_stream(probe, &stream).await {
            let msg: String = e.chars().take(200).collect();
            eprintln!(
                "pingmesh controller: early traces {}: {msg}",
                probe.metro
            );
        }
    }

    /// Parses, validates, deduplicates and stores one outbox pull. Returns
    /// `Err` only for a fatal stream/storage failure (cursor unchanged); a
    /// malformed, oversized, forged, stale or above-32 entry is logged
    /// boundedly, skipped and the cursor advances past it so poison cannot
    /// stall collection. The first 32 parsed entries are retained.
    async fn ingest_early_stream(
        &self,
        probe: &ProbeConfig,
        stream: &str,
    ) -> Result<(), String> {
        let mut entries: Vec<(TraceOutboxEntry, usize)> = Vec::new();
        let mut cursor: Option<String> = None;
        let mut rejected = 0usize;
        let mut logged = 0usize;
        for (index, line) in stream.lines().enumerate() {
            if cursor.is_some() {
                return Err("data after the early-trace cursor line".into());
            }
            if line.trim().is_empty() {
                continue;
            }
            if line.len() > MAX_OUTBOX_ENTRY_BYTES {
                rejected += 1;
                if logged < 8 {
                    logged += 1;
                    eprintln!(
                        "pingmesh controller: early traces {}: line {} rejected: exceeds {} bytes",
                        probe.metro,
                        index + 1,
                        MAX_OUTBOX_ENTRY_BYTES
                    );
                }
                continue;
            }
            match serde_json::from_str::<TraceExportLine>(line) {
                Ok(TraceExportLine::Cursor { cursor: c }) => cursor = Some(c),
                Ok(TraceExportLine::Trace(entry)) => {
                    if entries.len() < MAX_OUTBOX_EXPORT_ENTRIES {
                        entries.push((entry, line.len()));
                    } else {
                        rejected += 1;
                        if logged < 8 {
                            logged += 1;
                            eprintln!(
                                "pingmesh controller: early traces {}: line {} rejected: pull exceeds {} entries",
                                probe.metro,
                                index + 1,
                                MAX_OUTBOX_EXPORT_ENTRIES
                            );
                        }
                    }
                }
                Err(e) => {
                    rejected += 1;
                    if logged < 8 {
                        logged += 1;
                        let e: String = e.to_string().chars().take(160).collect();
                        eprintln!(
                            "pingmesh controller: early traces {}: line {} rejected: {e}",
                            probe.metro,
                            index + 1
                        );
                    }
                }
            }
        }
        let cursor = cursor.ok_or_else(|| "export ended without a cursor line".to_string())?;
        if parse_outbox_cursor(&cursor).is_none() || cursor.len() > 512 {
            return Err("invalid early-trace outbox cursor".into());
        }
        let now = self.inner.clock.now();
        let now_ms = now.saturating_mul(1000);
        let probes = self.probes();
        let Some(src_probe) = probes.iter().find(|p| p.metro == probe.metro) else {
            return Err("source Probe is not in current inventory".into());
        };
        let mut accepted: Vec<ValidatedEarly> = Vec::new();
        for (entry, line_len) in entries {
            match self.validate_early_entry(
                &probe.metro,
                src_probe,
                &probes,
                &entry,
                line_len,
                now_ms,
            ) {
                Ok(v) => accepted.push(v),
                Err(e) => {
                    rejected += 1;
                    if logged < 8 {
                        logged += 1;
                        let e: String = e.chars().take(160).collect();
                        let id: String = entry.trace_id.chars().take(80).collect();
                        eprintln!(
                            "pingmesh controller: early traces {}: entry {id:?} rejected: {e}",
                            probe.metro
                        );
                    }
                }
            }
        }
        if rejected > logged {
            eprintln!(
                "pingmesh controller: early traces {}: {} more rejected entries not logged",
                probe.metro,
                rejected - logged
            );
        }
        if !accepted.is_empty() {
            let ids = format!(
                "[{}]",
                accepted
                    .iter()
                    .map(|v| format!("'{}'", clickhouse_quote(&v.trace_id)))
                    .collect::<Vec<_>>()
                    .join(",")
            );
            #[derive(Deserialize)]
            struct Existing {
                trace_id: String,
            }
            let existing: Vec<Existing> = self
                .inner
                .store
                .select(
                    "SELECT trace_id FROM traces
                     WHERE has({ids:Array(String)}, trace_id)",
                    &[("ids", ids)],
                )
                .await
                .map_err(|e| format!("checking existing early traces: {e:#}"))?;
            let existing: HashSet<String> =
                existing.into_iter().map(|r| r.trace_id).collect();
            let rows: Vec<&str> = accepted
                .iter()
                .filter(|v| !existing.contains(&v.trace_id))
                .map(|v| v.row.as_str())
                .collect();
            if !rows.is_empty() {
                let mut body = rows.join("\n");
                body.push('\n');
                self.inner
                    .store
                    .run_write(
                        "INSERT INTO traces (started_at, source, destination, family, protocol, reason, path_hash, hop_count, reached, hops, raw, requested_count, destination_addr, dest_probe, host_state, trace_id, origin, episode_key, timing, path_error) FORMAT JSONEachRow",
                        &[],
                        Some(body),
                        true,
                    )
                    .await
                    .map_err(|e| format!("storing early traces: {e:#}"))?;
            }
            for v in &accepted {
                self.register_early_trace(v, now);
            }
        }
        self.commit_outbox_success(&probe.metro, &cursor);
        Ok(())
    }

    fn validate_early_entry(
        &self,
        source: &str,
        src_probe: &ProbeConfig,
        probes: &[ProbeConfig],
        entry: &TraceOutboxEntry,
        line_len: usize,
        now_ms: i64,
    ) -> Result<ValidatedEarly, String> {
        if line_len > MAX_OUTBOX_ENTRY_BYTES {
            return Err("entry exceeds 2 MiB".into());
        }
        entry.validate()?;
        let family = family_from_number(entry.family)
            .ok_or_else(|| format!("invalid family {}", entry.family))?;
        let expected_id = early_trace_id(source, entry.started_at_ms, &entry.peer, family);
        if entry.id != expected_id || entry.trace_id != expected_id {
            return Err("trace_id does not match source, start, peer and family".into());
        }
        if entry.peer == source {
            return Err("peer is the source Probe".into());
        }
        let dst_probe = probes
            .iter()
            .find(|p| p.metro == entry.peer)
            .ok_or_else(|| "peer is not in current inventory".to_string())?;
        if !Self::trace_families(src_probe, dst_probe).contains(&family) {
            return Err("family is not supported by current inventory".into());
        }
        let parsed_addr: IpAddr = entry
            .addr
            .parse()
            .map_err(|_| "destination address is not an IP address".to_string())?;
        match family {
            Family::Ipv4 => {
                if !parsed_addr.is_ipv4() {
                    return Err("destination address is not IPv4".into());
                }
                if let Some(expected) = inventory_ipv4(&dst_probe.address)
                    && expected != parsed_addr
                {
                    return Err("destination address does not match current inventory".into());
                }
            }
            Family::Ipv6 => {
                let expected = dst_probe
                    .ipv6
                    .ok_or_else(|| "peer has no IPv6 in current inventory".to_string())?;
                if !parsed_addr.is_ipv6() || parsed_addr != IpAddr::V6(expected) {
                    return Err("destination IPv6 does not match current inventory".into());
                }
            }
        }
        // When this Controller knows the config it pushed to the source, the
        // peer/family/address must also be in that signed config.
        {
            let fleet = self.inner.fleet.read().unwrap();
            if let Some((_, config)) = fleet.pushed.get(source) {
                let peer = config
                    .peers
                    .iter()
                    .find(|p| p.metro == entry.peer)
                    .ok_or_else(|| "peer is not in the source signed config".to_string())?;
                let ok = match family {
                    Family::Ipv4 => peer.ipv4.is_some(),
                    Family::Ipv6 => peer.ipv6.is_some(),
                };
                if !ok {
                    return Err("family is not in the source signed config".into());
                }
            }
        }
        let max_age_ms = OUTBOX_TTL_SECS.saturating_mul(1000);
        if entry.started_at_ms > now_ms.saturating_add(EARLY_MAX_FUTURE_SKEW_SECS * 1000) {
            return Err("started_at_ms is in the future".into());
        }
        if now_ms.saturating_sub(entry.started_at_ms) > max_age_ms {
            return Err("started_at_ms is stale".into());
        }
        let mut hops: Vec<Hop> = serde_json::from_value(entry.hops.clone())
            .map_err(|e| format!("invalid hops schema: {e}"))?;
        let dest_probe: DestProbe = serde_json::from_value(entry.dest_probe.clone())
            .map_err(|e| format!("invalid dest_probe schema: {e}"))?;
        let path_error = entry
            .path_error
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .map(bound_path_error);
        let path_failed = path_error.is_some();
        if path_failed && !dest_probe.has_usable_result() {
            let dest_error = dest_probe
                .error
                .as_deref()
                .unwrap_or("no probes recorded");
            return Err(format!(
                "destination probe has no usable result ({dest_error}); path report failed: {}",
                path_error.as_deref().unwrap_or("")
            ));
        }
        let mut raw = entry.raw.clone();
        if path_failed {
            hops.clear();
            raw.clear();
        }
        let hash = if path_failed {
            String::new()
        } else {
            path_hash(&hops)
        };
        let reached = if path_failed {
            dest_probe
                .probes
                .iter()
                .any(|r| matches!(r.outcome, DestOutcome::Answered | DestOutcome::Late))
        } else {
            hops.iter()
                .any(|h| h.addresses().into_iter().any(|a| a == entry.addr))
        };
        let clean = dest_probe.error.is_none()
            && !dest_probe.probes.is_empty()
            && dest_probe
                .probes
                .iter()
                .all(|r| r.outcome == DestOutcome::Answered);
        let started_at = entry.started_at_ms.div_euclid(1000);
        let row = serde_json::json!({
            "started_at": started_at,
            "source": source,
            "destination": entry.peer,
            "family": family,
            "protocol": "icmp",
            "reason": "transition",
            "path_hash": hash,
            "hop_count": hops.len().min(u16::MAX as usize),
            "reached": u8::from(reached),
            "hops": serde_json::to_string(&hops).map_err(|e| e.to_string())?,
            "raw": raw,
            "requested_count": entry.count,
            "destination_addr": entry.addr,
            "dest_probe": serde_json::to_string(&dest_probe).map_err(|e| e.to_string())?,
            "host_state": "",
            "trace_id": entry.trace_id,
            "origin": EARLY_ORIGIN,
            "episode_key": entry.episode_key,
            "timing": serde_json::to_string(&entry.timing).map_err(|e| e.to_string())?,
            "path_error": path_error.as_deref().unwrap_or(""),
        })
        .to_string();
        Ok(ValidatedEarly {
            source: source.to_string(),
            destination: entry.peer.clone(),
            family,
            started_at,
            trace_id: entry.trace_id.clone(),
            clean,
            row,
        })
    }

    fn register_early_trace(&self, v: &ValidatedEarly, now: i64) {
        let key = DirKey::new(&v.source, &v.destination, v.family);
        let mut g = self.inner.traces.state.lock().unwrap();
        g.traced.insert(
            key.clone(),
            (v.started_at, TraceProtocol::Icmp, EARLY_ORIGIN.to_string()),
        );
        g.outcomes.insert(
            key,
            Outcome::Queued {
                at: v.started_at,
                reason: Some("traced".into()),
            },
        );
        g.last_auto.insert(
            (v.source.clone(), v.destination.clone(), v.family),
            LastAuto {
                at: v.started_at,
                reason: Reason::Transition,
                clean: v.clean,
            },
        );
        g.prune(now);
    }

    /// Observes the newest complete Windows directly from the current pull:
    /// updates loss episodes and red-without-lossy-window runs, then queues
    /// loss-evidence jobs for both directions and both families. Independent
    /// of Alerts, incidents and Silences.
    pub(crate) fn observe_trace_coverage(&self, pulled: &[crate::PulledProbe]) {
        if !self.trace_config().enabled {
            return;
        }
        let now = self.inner.clock.now();
        let thresholds = self.inner.config.thresholds.clone();
        #[derive(Clone)]
        struct Newest {
            window_start: i64,
            lost: u32,
            loss_pct: f64,
            episode: Option<Episode>,
            affected: bool,
        }
        let mut newest: HashMap<DirKey, Newest> = HashMap::new();
        let mut targets_to_remove: Vec<DirKey> = Vec::new();
        {
            let probe_count = self.probes().len();
            let inventory_keys = 2usize
                .saturating_mul(probe_count)
                .saturating_mul(probe_count.saturating_sub(1));
            let mut gate = self.inner.traces.state.lock().unwrap();
            gate.episode_max = gate.episode_max.max(inventory_keys);
            gate.status_max = gate.status_max.max(inventory_keys);
            gate.prune(now);
            for p in pulled {
                let mut windows: Vec<&pingmesh_export::Window> = p.windows.iter().collect();
                windows.sort_by_key(|w| w.start);
                for w in windows {
                    let mut groups: HashMap<
                        (String, Family),
                        (
                            Option<&pingmesh_export::PairWindow>,
                            Option<&pingmesh_export::PairWindow>,
                        ),
                    > = HashMap::new();
                    for pair in &w.pairs {
                        match pair.protocol {
                            Protocol::Tcp => {
                                groups.entry((pair.dst.clone(), pair.family)).or_default().0 =
                                    Some(pair);
                            }
                            Protocol::Stamp => {
                                groups.entry((pair.dst.clone(), pair.family)).or_default().1 =
                                    Some(pair);
                            }
                            _ => {}
                        }
                    }
                    for ((dst, family), (tcp, stamp)) in groups {
                        let key = DirKey::new(&p.metro, &dst, family);
                        let mut ep = gate.episodes.get(&key).cloned().unwrap_or_default();
                        if ep.last_window_start.is_some_and(|l| w.start <= l) {
                            continue;
                        }
                        ep.last_window_start = Some(w.start);
                        ep.last_seen = now;

                        let tcp_lost = tcp.map_or(0, |x| x.sent.saturating_sub(x.answered));
                        let stamp_lost = stamp.map_or(0, |x| x.sent.saturating_sub(x.answered));
                        let tcp_pct = tcp.map_or(0.0, |x| {
                            if x.sent == 0 {
                                0.0
                            } else {
                                f64::from(tcp_lost) * 100.0 / f64::from(x.sent)
                            }
                        });
                        let stamp_pct = stamp.map_or(0.0, |x| {
                            if x.sent == 0 {
                                0.0
                            } else {
                                f64::from(stamp_lost) * 100.0 / f64::from(x.sent)
                            }
                        });
                        let loss_pct = tcp_pct.max(stamp_pct);
                        let lost = tcp_lost + stamp_lost;
                        let lossy_tcp = tcp.is_some_and(is_protocol_lossy);
                        let lossy_stamp = stamp.is_some_and(is_protocol_lossy);
                        let lossy_window = lossy_tcp || lossy_stamp;

                        let mut red_tcp = false;
                        if let Some(x) = tcp {
                            push_trailing(&mut ep.tcp, w.start, x.sent, x.answered);
                            red_tcp = protocol_red_due_loss(
                                &ep.tcp,
                                x.sent,
                                x.answered,
                                Protocol::Tcp,
                                &thresholds,
                            );
                        }
                        let mut red_stamp = false;
                        if let Some(x) = stamp {
                            push_trailing(&mut ep.stamp, w.start, x.sent, x.answered);
                            red_stamp = protocol_red_due_loss(
                                &ep.stamp,
                                x.sent,
                                x.answered,
                                Protocol::Stamp,
                                &thresholds,
                            );
                        }
                        let red_due_loss = red_tcp || red_stamp;

                        if red_due_loss {
                            if ep.red_run_start.is_none() {
                                ep.red_run_start = Some(w.start);
                                ep.red_has_lossy = false;
                            }
                            ep.red_healthy_gap = 0;
                            if lossy_window {
                                ep.red_has_lossy = true;
                            }
                        } else {
                            ep.red_healthy_gap = ep.red_healthy_gap.saturating_add(1);
                            if ep.red_healthy_gap >= HEALTHY_GAP_WINDOWS {
                                ep.red_run_start = None;
                                ep.red_has_lossy = false;
                            }
                        }

                        if lossy_window {
                            let new_episode = match &ep.active_loss {
                                Some(_) if ep.healthy_gap < HEALTHY_GAP_WINDOWS => false,
                                _ => true,
                            };
                            if new_episode {
                                ep.active_loss = Some(Episode {
                                    key: episode_key(&key, w.start, EpisodeKind::Loss),
                                    onset: w.start,
                                });
                            }
                            ep.healthy_gap = 0;
                        } else {
                            ep.healthy_gap = ep.healthy_gap.saturating_add(1);
                            if ep.healthy_gap >= HEALTHY_GAP_WINDOWS {
                                ep.active_loss = None;
                            }
                        }

                        let episode = if lossy_window || ep.active_loss.is_some() {
                            ep.active_loss.clone()
                        } else if red_due_loss {
                            let onset = ep.red_run_start.unwrap_or(w.start);
                            Some(Episode {
                                key: episode_key(&key, onset, EpisodeKind::Red),
                                onset,
                            })
                        } else {
                            None
                        };
                        let affected = lost >= 1 && (lossy_window || red_due_loss);
                        gate.episodes.insert(key.clone(), ep);
                        newest.insert(
                            key,
                            Newest {
                                window_start: w.start,
                                lost,
                                loss_pct,
                                episode,
                                affected,
                            },
                        );
                    }
                }
            }

            // A direction whose newest Window is healthy/not affected is no
            // longer a current coverage target, regardless of a lingering
            // red span.
            for (key, n) in &newest {
                if !n.affected || n.window_start + EVIDENCE_EXPIRY_SECS <= now {
                    targets_to_remove.push(key.clone());
                }
            }
            for key in &targets_to_remove {
                gate.targets.remove(key);
            }
            let _ = gate.sweep_expired(now);
        }

        let events: Vec<(DirKey, i64, u32, f64, Episode)> = newest
            .into_iter()
            .filter_map(|(key, n)| {
                if !n.affected || n.window_start + EVIDENCE_EXPIRY_SECS <= now {
                    return None;
                }
                let episode = n.episode?;
                Some((key, n.window_start, n.lost, n.loss_pct, episode))
            })
            .collect();
        if events.is_empty() {
            return;
        }
        let mut metro_paths: HashMap<String, HashSet<String>> = HashMap::new();
        let mut pair_family_loss: HashMap<(String, String, Family), f64> = HashMap::new();
        for (key, _window, _lost, loss_pct, _ep) in &events {
            let (a, b) = if key.source <= key.destination {
                (key.source.as_str(), key.destination.as_str())
            } else {
                (key.destination.as_str(), key.source.as_str())
            };
            let path_id = format!("{a}>{b}");
            metro_paths
                .entry(a.to_string())
                .or_default()
                .insert(path_id.clone());
            metro_paths
                .entry(b.to_string())
                .or_default()
                .insert(path_id);
            pair_family_loss
                .entry((a.to_string(), b.to_string(), key.family))
                .and_modify(|v| *v = v.max(*loss_pct))
                .or_insert(*loss_pct);
        }

        let mut candidates: Vec<Job> = Vec::new();
        {
            let mut gate = self.inner.traces.state.lock().unwrap();
            for (key, window_start, lost, loss_pct, episode) in &events {
                let (a, b) = if key.source <= key.destination {
                    (key.source.as_str(), key.destination.as_str())
                } else {
                    (key.destination.as_str(), key.source.as_str())
                };
                let breadth_s = metro_paths.get(&key.source).map(HashSet::len).unwrap_or(1);
                let breadth_d = metro_paths
                    .get(&key.destination)
                    .map(HashSet::len)
                    .unwrap_or(1);
                // Tie: the destination of the affected direction is "hot".
                let hot = if breadth_d >= breadth_s {
                    key.destination.clone()
                } else {
                    key.source.clone()
                };
                let loss_v4 = pair_family_loss
                    .get(&(a.to_string(), b.to_string(), Family::Ipv4))
                    .copied()
                    .unwrap_or(-1.0);
                let loss_v6 = pair_family_loss
                    .get(&(a.to_string(), b.to_string(), Family::Ipv6))
                    .copied()
                    .unwrap_or(-1.0);
                let primary_family = if loss_v6 > loss_v4 {
                    Family::Ipv6
                } else {
                    Family::Ipv4
                };
                let supported = self.trace_families_for_probes(&key.source, &key.destination);
                let mut families: Vec<Family> = Vec::new();
                if supported.contains(&primary_family) {
                    families.push(primary_family);
                }
                for f in supported {
                    if !families.contains(&f) {
                        families.push(f);
                    }
                }
                for (dir_s, dir_d) in [
                    (&key.source, &key.destination),
                    (&key.destination, &key.source),
                ] {
                    for fam in &families {
                        let is_inbound = dir_d == &hot;
                        let is_primary = *fam == primary_family;
                        let tier = match (is_inbound, is_primary) {
                            (true, true) => 0,
                            (true, false) => 1,
                            (false, true) => 2,
                            (false, false) => 3,
                        };
                        let exact =
                            dir_s == &key.source && dir_d == &key.destination && *fam == key.family;
                        let target_key = DirKey::new(dir_s, dir_d, *fam);
                        let target = gate.targets.entry(target_key).or_insert(CoverageTarget {
                            onset: episode.onset,
                            episode_key: episode.key.clone(),
                            loss_pct: *loss_pct,
                            evidence_at: *window_start,
                            updated_at: now,
                            affected: exact,
                        });
                        let newer = *window_start > target.evidence_at;
                        let same_affected = *window_start == target.evidence_at && exact;
                        if newer || same_affected {
                            target.onset = episode.onset;
                            target.episode_key = episode.key.clone();
                            target.evidence_at = *window_start;
                            target.loss_pct = *loss_pct;
                            target.affected = exact;
                        } else {
                            target.loss_pct = target.loss_pct.max(*loss_pct);
                        }
                        target.updated_at = now;
                        candidates.push(Job {
                            source: dir_s.to_string(),
                            destination: dir_d.to_string(),
                            family: *fam,
                            protocol: TraceProtocol::Icmp,
                            reason: Reason::Transition,
                            urgency: Urgency::LossNow,
                            kind: JobKind::LossEvidence,
                            tier,
                            episode_key: episode.key.clone(),
                            onset: episode.onset,
                            evidence_at: *window_start,
                            expires_at: *window_start + EVIDENCE_EXPIRY_SECS,
                            loss_pct: *loss_pct,
                            lost: *lost,
                            enqueued_at: now,
                            deferred_reason: None,
                        });
                    }
                }
            }
        }
        self.admit_trace_candidates(candidates, now, "coverage");
    }

    /// Current pair-visible trace coverage status for both directions of a
    /// Pair in one Mesh.
    pub fn trace_coverage(&self, a: &str, b: &str, family: Family) -> Vec<TraceCoverageStatus> {
        let g = self.inner.traces.state.lock().unwrap();
        let mut out = Vec::new();
        for (source, destination) in [(a, b), (b, a)] {
            let key = DirKey::new(source, destination, family);
            let Some(target) = g.targets.get(&key) else {
                continue;
            };
            let mut status = TraceCoverageStatus {
                source: source.to_string(),
                destination: destination.to_string(),
                family,
                state: "not_traced".to_string(),
                at: None,
                reason: None,
                protocol: None,
                origin: None,
                loss_pct: target.loss_pct,
                onset: target.onset,
            };
            if let Some(job) = g
                .running_jobs
                .get(&key)
                .and_then(|jobs| jobs.iter().max_by_key(|j| j.id))
            {
                status.state = "running".into();
                status.at = Some(job.at);
                status.protocol = Some(job.protocol.as_str().into());
                status.origin = Some("Controller".into());
            } else if let Some((at, protocol, origin)) = g.traced.get(&key)
                && *at >= target.onset
            {
                status.state = "traced".into();
                status.at = Some(*at);
                status.protocol = Some(protocol.as_str().into());
                status.origin = Some(origin.clone());
            } else if let Some(job) = g.queue.iter().find(|j| j.dir_key() == key) {
                status.state = "queued".into();
                status.at = Some(job.enqueued_at);
                status.reason = Some(
                    job.deferred_reason
                        .clone()
                        .unwrap_or_else(|| "waiting".into()),
                );
            } else if let Some(outcome) = g.outcomes.get(&key) {
                match outcome {
                    Outcome::NotTraced { at, reason } => {
                        status.at = Some(*at);
                        status.reason = Some(reason.clone());
                    }
                    Outcome::Queued { at, reason } => {
                        status.at = Some(*at);
                        status.reason = Some(
                            reason
                                .clone()
                                .filter(|r| r != "traced")
                                .unwrap_or_else(|| "waiting".into()),
                        );
                    }
                }
            }
            out.push(status);
        }
        out
    }

    /// When current loss began on a directed path, if a coverage target is
    /// active. Used to label older traces as predating the loss.
    pub fn coverage_onset(&self, source: &str, destination: &str, family: Family) -> Option<i64> {
        self.inner
            .traces
            .state
            .lock()
            .unwrap()
            .targets
            .get(&DirKey::new(source, destination, family))
            .map(|t| t.onset)
    }

    /// Queues one automatic ICMP trace (a no-op for an unknown Probe).
    fn queue_one(&self, source: &str, destination: &str, family: Family) {
        let probes = self.probes();
        let (Some(a), Some(b)) = (
            probes.iter().find(|p| p.metro == source),
            probes.iter().find(|p| p.metro == destination),
        ) else {
            return;
        };
        if !Self::trace_families(a, b).contains(&family) {
            return;
        }
        let now = self.inner.clock.now();
        let job = Job {
            source: source.into(),
            destination: destination.into(),
            family,
            protocol: TraceProtocol::Icmp,
            reason: Reason::Transition,
            urgency: Urgency::LossNow,
            kind: JobKind::IncidentAttachment,
            tier: 4,
            episode_key: String::new(),
            onset: now,
            evidence_at: now,
            expires_at: now + INCIDENT_EXPIRY_SECS,
            loss_pct: 0.0,
            lost: 0,
            enqueued_at: now,
            deferred_reason: None,
        };
        self.inner.traces.state.lock().unwrap().push(job, now);
    }

    /// Adds incident-attachment jobs for all assigned paths, both directions
    /// and both families, expiring 300 s after the opening Window starts.
    pub(crate) fn queue_incident_traces(
        &self,
        paths: Vec<LossPath>,
        opening_window: i64,
        urgency: Urgency,
    ) {
        let now = self.inner.clock.now();
        self.queue_path_jobs(paths, urgency, opening_window, INCIDENT_EXPIRY_SECS, now);
    }

    fn queue_path_jobs(
        &self,
        mut paths: Vec<LossPath>,
        urgency: Urgency,
        evidence_at: i64,
        ttl: i64,
        now: i64,
    ) {
        if !self.trace_config().enabled || paths.is_empty() {
            return;
        }
        paths.sort_by(|a, b| {
            b.loss_pct
                .total_cmp(&a.loss_pct)
                .then_with(|| a.source.cmp(&b.source))
                .then_with(|| a.destination.cmp(&b.destination))
                .then_with(|| a.family.cmp(&b.family))
        });
        let probes = self.probes();
        let kind = if urgency == Urgency::Incident {
            JobKind::IncidentAttachment
        } else {
            JobKind::LossEvidence
        };
        let mut candidates = Vec::new();
        for p in &paths {
            let (Some(a), Some(b)) = (
                probes.iter().find(|x| x.metro == p.source),
                probes.iter().find(|x| x.metro == p.destination),
            ) else {
                continue;
            };
            let supported = Self::trace_families(a, b);
            let mut families = vec![p.family];
            for f in &supported {
                if !families.contains(f) {
                    families.push(*f);
                }
            }
            for family in families {
                if !supported.contains(&family) {
                    continue;
                }
                for (x, y) in [(a, b), (b, a)] {
                    candidates.push(Job {
                        source: x.metro.clone(),
                        destination: y.metro.clone(),
                        family,
                        protocol: TraceProtocol::Icmp,
                        reason: Reason::Transition,
                        urgency,
                        kind,
                        tier: if kind == JobKind::IncidentAttachment {
                            4
                        } else {
                            2
                        },
                        episode_key: String::new(),
                        onset: evidence_at,
                        evidence_at,
                        expires_at: evidence_at + ttl,
                        loss_pct: p.loss_pct,
                        lost: 0,
                        enqueued_at: now,
                        deferred_reason: None,
                    });
                }
            }
        }
        self.admit_trace_candidates(candidates, now, "incident");
    }

    /// What the collector does after each round on the Primary: queues the
    /// periodic traces that are due, then runs everything queued. A no-op
    /// elsewhere.
    pub async fn trace_round(&self) {
        let Some(role) = self.primary_role() else {
            return;
        };
        if let Err(e) = self.queue_periodic_traces(&role).await {
            eprintln!("pingmesh controller: queueing periodic traces: {e:#}");
        }
        self.run_trace_jobs(&role).await;
    }

    /// Queues the periodic baseline traces due now: every Pair about every
    /// `periodic_hours`, a few per call so the load is level. Primary only.
    pub async fn queue_periodic_traces(&self, _role: &PrimaryRole) -> anyhow::Result<usize> {
        let cfg = self.trace_config();
        if !cfg.enabled || cfg.periodic_hours == 0 {
            return Ok(0);
        }
        #[derive(Deserialize)]
        struct Last {
            source: String,
            destination: String,
            family: Family,
            last: i64,
        }
        let lasts: Vec<Last> = self
            .inner
            .store
            .select(
                "SELECT source, destination, family, toUnixTimestamp(max(started_at)) AS last
                 FROM traces WHERE protocol = 'icmp'
                 GROUP BY source, destination, family
                 SETTINGS output_format_json_quote_64bit_integers = 0",
                &[],
            )
            .await?;
        let last: HashMap<(String, String, Family), i64> = lasts
            .into_iter()
            .map(|l| ((l.source, l.destination, l.family), l.last))
            .collect();
        let probes = self.probes();
        let now = self.inner.clock.now();
        let period = i64::from(cfg.periodic_hours) * 3600;
        let mut due: Vec<(i64, Job)> = Vec::new();
        {
            let g = self.inner.traces.state.lock().unwrap();
            for a in &probes {
                for b in &probes {
                    if a.metro == b.metro {
                        continue;
                    }
                    for f in Self::trace_families(a, b) {
                        let key = (a.metro.clone(), b.metro.clone(), f);
                        let newest = last
                            .get(&key)
                            .copied()
                            .max(g.last_auto.get(&key).map(|l| l.at))
                            .unwrap_or(0);
                        if now - newest >= period {
                            due.push((
                                newest,
                                Job {
                                    source: a.metro.clone(),
                                    destination: b.metro.clone(),
                                    family: f,
                                    protocol: TraceProtocol::Icmp,
                                    reason: Reason::Periodic,
                                    urgency: Urgency::Normal,
                                    kind: JobKind::Periodic,
                                    tier: 5,
                                    episode_key: String::new(),
                                    onset: now,
                                    evidence_at: now,
                                    expires_at: now + PERIODIC_EXPIRY_SECS,
                                    loss_pct: 0.0,
                                    lost: 0,
                                    enqueued_at: now,
                                    deferred_reason: None,
                                },
                            ));
                        }
                    }
                }
            }
        }
        // Spread: the share of the period one round is, rounded up.
        let pairs: usize = probes.len() * probes.len().saturating_sub(1) * 2;
        let rounds = (period as u64 / self.inner.config.collector.interval_secs.max(1)).max(1);
        let per_round = (pairs as u64).div_ceil(rounds).max(1) as usize;
        due.sort_by_key(|(newest, _)| *newest);
        let mut g = self.inner.traces.state.lock().unwrap();
        g.prune(now);
        let mut queued = 0;
        for (_, job) in due.into_iter().take(per_round) {
            if g.push(job, now) {
                queued += 1;
            }
        }
        Ok(queued)
    }

    /// Runs queued traces with a global priority scheduler: inbound jobs to
    /// the broadest-affected Metro first, primary family then second family,
    /// outbound last, and periodic/alert attachments after loss work. Jobs
    /// deferred by cooldown stay queued and never block runnable jobs;
    /// expired jobs are swept with an observable reason. Skips a source that
    /// is Host-suspect (recording the reason) and requeues Busy work without
    /// stamping `last_auto`.
    pub async fn run_trace_jobs(&self, role: &PrimaryRole) -> usize {
        let cfg = self.trace_config().clone();
        let min_interval = cfg.min_interval_secs as i64;
        let now0 = self.inner.clock.now();
        {
            let mut g = self.inner.traces.state.lock().unwrap();
            g.prune(now0);
            g.sweep_expired(now0);
            if g.queue.is_empty() {
                return 0;
            }
        }
        let suspects: HashSet<String> = match self.host_suspects(self.current_window()).await {
            Ok(s) => s.into_iter().map(|h| h.probe).collect(),
            Err(_) => HashSet::new(),
        };
        let max_fleet = cfg.max_in_fleet.max(1) as usize;
        let mut in_flight_sources: HashSet<String> = HashSet::new();
        // Sources whose host trace lock was busy this round: skip them for
        // the rest of the round so free Probes are still traced.
        let mut skipped_sources: HashSet<String> = HashSet::new();
        let mut running = futures_util::stream::FuturesUnordered::new();
        let mut stored = 0usize;

        let mut dispatch_paused = false;
        loop {
            // Dispatch runnable jobs while there is fleet room and a free
            // source. Capacity is reserved atomically with taking the job,
            // so a full fleet stops dispatching instead of taking and
            // requeueing the same job in a busy loop.
            if !dispatch_paused {
                loop {
                    if running.len() >= max_fleet {
                        break;
                    }
                    let now = self.inner.clock.now();
                    let Some((job, permit)) = self.inner.traces.next_automatic(
                        &in_flight_sources,
                        &skipped_sources,
                        &suspects,
                        now,
                        min_interval,
                        cfg.max_per_probe,
                        cfg.max_in_fleet,
                    ) else {
                        break;
                    };
                    in_flight_sources.insert(job.source.clone());
                    let at_start = now;
                    let job_for_task = job.clone();
                    let fut = async move {
                        let result = self
                            .trace_pair_with_permit(
                                role,
                                &job_for_task.source,
                                &job_for_task.destination,
                                job_for_task.family,
                                job_for_task.protocol,
                                job_for_task.reason,
                                permit,
                            )
                            .await;
                        (job_for_task, result, at_start)
                    };
                    running.push(fut);
                }
            }
            let Some(done) = running.next().await else {
                break;
            };
            dispatch_paused = false;
            match done {
                (job, Ok(t), at_start) => {
                    in_flight_sources.remove(&job.source);
                    stored += 1;
                    let clean = t.saw_no_loss();
                    self.inner.traces.state.lock().unwrap().last_auto.insert(
                        (job.source.clone(), job.destination.clone(), job.family),
                        LastAuto {
                            at: at_start,
                            reason: job.reason,
                            clean,
                        },
                    );
                    let _ = t;
                }
                (job, Err(e), at_start) => {
                    in_flight_sources.remove(&job.source);
                    if let Some(busy) = e.downcast_ref::<Busy>() {
                        let fleet_full =
                            busy.0.contains("fleet") || busy.0.contains("running in the fleet");
                        let reason = if fleet_full {
                            "fleet cap"
                        } else if busy.0.contains("lock") {
                            "lock busy"
                        } else if busy.0.contains("manual") {
                            "manual ahead"
                        } else {
                            "source busy"
                        };
                        let now = self.inner.clock.now();
                        {
                            let mut g = self.inner.traces.state.lock().unwrap();
                            let mut requeued = job.clone();
                            requeued.deferred_reason = Some(reason.into());
                            requeued.enqueued_at = now;
                            g.mark_not_traced(job.dir_key(), now, reason);
                            g.push(requeued, now);
                        }
                        if fleet_full {
                            // Stop dispatching until a running trace
                            // finishes; if none is running, end this run.
                            if running.is_empty() {
                                break;
                            }
                            dispatch_paused = true;
                            continue;
                        }
                        // Exit-75 lock busy (or another per-source busy):
                        // skip this source for the rest of the round and
                        // keep dispatching other free sources.
                        skipped_sources.insert(job.source.clone());
                        continue;
                    }
                    eprintln!("pingmesh controller: trace: {e:#}");
                    let key = (job.source.clone(), job.destination.clone(), job.family);
                    let reason = format!("failed: {e:#}");
                    let mut g = self.inner.traces.state.lock().unwrap();
                    g.last_auto.insert(
                        key,
                        LastAuto {
                            at: at_start,
                            reason: job.reason,
                            clean: false,
                        },
                    );
                    g.mark_not_traced(job.dir_key(), at_start, &reason);
                }
            }
        }
        stored
    }
}

impl Trace {
    /// Whether every packet to the destination was answered.
    fn saw_no_loss(&self) -> bool {
        match &self.dest_probe {
            Some(p) => {
                p.error.is_none()
                    && !p.probes.is_empty()
                    && p.probes.iter().all(|r| r.outcome == DestOutcome::Answered)
            }
            None => self.reached && self.first_lossy_ttl.is_none(),
        }
    }
}

/// A trace as text, for `pingmesh controller trace`.
pub fn render_text(t: &Trace) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} -> {}  IPv{}  {}  {} hops, path {}{}",
        t.source,
        t.destination,
        if t.family == Family::Ipv4 { 4 } else { 6 },
        t.protocol.as_str(),
        t.hop_count,
        &t.path_hash[..8.min(t.path_hash.len())],
        if t.path_changed {
            "  (PATH CHANGED since the trace before)"
        } else {
            ""
        },
    );
    let _ = writeln!(
        out,
        "  TTL  {:<40} {:>6} {:>8} {:>8} {:>8}",
        "address", "loss", "last", "avg", "worst"
    );
    for h in &t.hops {
        let _ = writeln!(
            out,
            "  {:>3}  {:<40} {:>5.1}% {:>8.1} {:>8.1} {:>8.1}{}",
            h.ttl,
            h.addr.as_deref().unwrap_or("(no reply)"),
            h.loss_pct,
            h.last_ms,
            h.avg_ms,
            h.worst_ms,
            if t.first_lossy_ttl == Some(h.ttl) {
                "  <- loss starts here"
            } else if t.verdict.starts_with(
                "No loss to the destination. Loss shown on intermediate hops is ignored"
            ) && hop_loss_ignored(h, &t.hops, t.first_lossy_ttl)
            {
                "  (ignored: not seen at the destination)"
            } else {
                ""
            },
        );
    }
    let _ = writeln!(out, "  {}", t.verdict);
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hop(ttl: u32, addr: Option<&str>, loss: f64) -> Hop {
        Hop {
            ttl,
            addr: addr.map(str::to_string),
            addrs: addr.map(|a| vec![a.to_string()]).unwrap_or_default(),
            loss_pct: loss,
            sent: 10,
            last_ms: 1.0,
            avg_ms: 1.0,
            best_ms: 1.0,
            worst_ms: 1.0,
            stdev_ms: 0.0,
            host: None,
            hosts: HashMap::new(),
            incomplete: false,
        }
    }

    fn auto_key(j: &Job) -> (String, String, Family) {
        (j.source.clone(), j.destination.clone(), j.family)
    }

    fn job(destination: &str, reason: Reason, urgency: Urgency) -> Job {
        let kind = match (reason, urgency) {
            (Reason::Periodic, _) => JobKind::Periodic,
            (_, Urgency::Incident) => JobKind::IncidentAttachment,
            _ => JobKind::LossEvidence,
        };
        let tier = match kind {
            JobKind::Periodic => 5,
            JobKind::IncidentAttachment => 4,
            JobKind::LossEvidence => match (destination, urgency) {
                ("c", _) => 0,
                ("b", _) => 2,
                _ => 0,
            },
        };
        Job {
            source: "ams".into(),
            destination: destination.into(),
            family: Family::Ipv4,
            protocol: TraceProtocol::Icmp,
            reason,
            urgency,
            kind,
            tier,
            episode_key: String::new(),
            onset: -1,
            evidence_at: 0,
            expires_at: 180,
            loss_pct: 0.0,
            lost: 0,
            enqueued_at: 0,
            deferred_reason: None,
        }
    }

    #[test]
    fn loss_work_runs_before_periodic_and_duplicate_push_refreshes_all_fields() {
        let mut g = GateState::default();
        assert!(g.push(job("a", Reason::Periodic, Urgency::Normal), 0));
        assert!(g.push(job("b", Reason::Transition, Urgency::Normal), 0));
        assert!(g.push(job("c", Reason::Transition, Urgency::LossNow), 0));
        // A duplicate refreshes newer evidence, max loss, higher priority and
        // later expiry without adding another job.
        let mut refresh = job("b", Reason::Transition, Urgency::LossNow);
        refresh.evidence_at = 60;
        refresh.expires_at = 240;
        refresh.loss_pct = 25.0;
        refresh.tier = 0;
        refresh.lost = 15;
        assert!(!g.push(refresh, 60));
        assert_eq!(g.queue.len(), 3, "deduplicated by key");
        let queued_b = g.queue.iter().find(|j| j.destination == "b").unwrap();
        assert_eq!(queued_b.evidence_at, 60);
        assert_eq!(queued_b.expires_at, 240);
        assert_eq!(queued_b.loss_pct, 25.0);
        assert_eq!(queued_b.tier, 0);
        let sources: HashSet<String> = ["ams".to_string()].into_iter().collect();
        let order: Vec<_> = std::iter::from_fn(|| g.pop_best(&sources, 60, 600))
            .map(|(_, j)| (j.destination, j.reason))
            .collect();
        assert_eq!(
            order,
            [
                ("b".to_string(), Reason::Transition),
                ("c".to_string(), Reason::Transition),
                ("a".to_string(), Reason::Periodic),
            ],
            "loss work before the periodic tail"
        );
    }

    #[test]
    fn only_a_trace_that_could_have_seen_the_loss_holds_back_another_and_episode_first_is_exempt() {
        let mut g = GateState::default();
        let loss = job("fra", Reason::Transition, Urgency::LossNow);
        let incident = job("fra", Reason::Transition, Urgency::Incident);
        let mut last = |reason, clean| {
            g.last_auto.insert(
                auto_key(&loss),
                LastAuto {
                    at: 0,
                    reason,
                    clean,
                },
            );
            [
                g.too_soon(&loss, 60, 600),
                g.too_soon(&incident, 299, 600),
                g.too_soon(&incident, 300, 600),
            ]
        };
        assert_eq!(last(Reason::Periodic, true), [false; 3], "a baseline");
        assert_eq!(last(Reason::Transition, true), [true, true, false]);
        assert_eq!(
            last(Reason::Transition, false),
            [true; 3],
            "it has the loss"
        );
        // A trace before a new episode does not consume its exemption; one
        // started after onset does.
        let mut exempt = job("fra", Reason::Transition, Urgency::LossNow);
        exempt.onset = 10;
        assert!(!g.too_soon(&exempt, 60, 600), "before onset => exempt");
        let mut consumed = exempt.clone();
        consumed.onset = -10;
        assert!(g.too_soon(&consumed, 60, 600), "started during episode");
    }

    #[test]
    fn deferred_cooldown_job_stays_queued_does_not_block_and_expires_exactly() {
        let mut g = GateState::default();
        let mut blocked = job("fra", Reason::Transition, Urgency::LossNow);
        blocked.onset = -1;
        blocked.evidence_at = 100;
        blocked.expires_at = 280;
        let runnable = job("lon", Reason::Transition, Urgency::LossNow);
        g.last_auto.insert(
            auto_key(&blocked),
            LastAuto {
                at: 100,
                reason: Reason::Transition,
                clean: false,
            },
        );
        assert!(g.push(blocked.clone(), 100));
        assert!(g.push(runnable.clone(), 100));
        let sources: HashSet<String> = ["ams".to_string()].into_iter().collect();
        // At 160 the cooldown head does not block the runnable job.
        let (_, popped) = g.pop_best(&sources, 160, 600).unwrap();
        assert_eq!(popped.destination, "lon");
        assert_eq!(g.queue.len(), 1, "cooldown job stays queued");
        assert!(
            g.queue[0]
                .deferred_reason
                .as_deref()
                .is_some_and(|r| r.starts_with("cooldown"))
        );
        // Exactly at evidence start + 180 s it is expired, not run.
        assert!(g.pop_best(&sources, 280, 600).is_none());
        assert!(g.queue.is_empty());
        assert!(matches!(
            g.outcomes.get(&blocked.dir_key()),
            Some(Outcome::NotTraced { reason, .. }) if reason == "expired"
        ));
        // The periodic expiry is a full hour.
        let mut periodic = job("sac", Reason::Periodic, Urgency::Normal);
        periodic.expires_at = 100 + PERIODIC_EXPIRY_SECS;
        assert!(g.push(periodic, 100));
        assert_eq!(g.sweep_expired(100 + PERIODIC_EXPIRY_SECS - 1), 0);
        assert_eq!(g.sweep_expired(100 + PERIODIC_EXPIRY_SECS), 1);
    }

    #[test]
    fn newest_untraced_episode_wins_regardless_of_push_order_direction_or_family() {
        for family in [Family::Ipv4, Family::Ipv6] {
            for (source, destination) in [("p00", "p01"), ("p01", "p00")] {
                for newest_first in [false, true] {
                    let mut g = GateState::default();
                    let mut older = job("dst", Reason::Transition, Urgency::LossNow);
                    older.source = source.into();
                    older.destination = destination.into();
                    older.family = family;
                    older.onset = 100;
                    older.evidence_at = 300;
                    older.episode_key = "older".into();
                    let mut newer = older.clone();
                    newer.onset = 300;
                    newer.episode_key = "newer".into();
                    // The older episode was already traced at 150; the newer
                    // onset at 300 has not been traced and keeps its exemption.
                    g.last_auto.insert(
                        auto_key(&older),
                        LastAuto {
                            at: 150,
                            reason: Reason::Transition,
                            clean: false,
                        },
                    );
                    if newest_first {
                        assert!(g.push(newer, 300));
                        assert!(!g.push(older, 300));
                    } else {
                        assert!(g.push(older, 300));
                        assert!(!g.push(newer, 300));
                    }
                    assert_eq!(g.queue.len(), 1);
                    assert_eq!(
                        g.queue[0].onset, 300,
                        "family={family:?} {source}->{destination} newest_first={newest_first}"
                    );
                    assert_eq!(g.queue[0].episode_key, "newer");
                }
            }
        }
    }

    #[test]
    fn equal_untraced_episodes_also_choose_newest_onset_both_orders() {
        for newest_first in [false, true] {
            for (older_onset, newer_onset) in [(100, 300), (300, 100)] {
                let mut g = GateState::default();
                let mut first = job("dst", Reason::Transition, Urgency::LossNow);
                first.onset = older_onset;
                first.evidence_at = 300;
                first.episode_key = format!("o{older_onset}");
                let mut second = first.clone();
                second.onset = newer_onset;
                second.episode_key = format!("o{newer_onset}");
                if newest_first {
                    assert!(g.push(second, 300));
                    assert!(!g.push(first, 300));
                } else {
                    assert!(g.push(first, 300));
                    assert!(!g.push(second, 300));
                }
                assert_eq!(
                    g.queue[0].onset,
                    older_onset.max(newer_onset),
                    "newest onset wins when neither episode was traced"
                );
            }
        }
    }

    /// The stored hops of trace 1797910660 (issue #32) as the new parser
    /// keeps them: the extra-address line at TTL 15 names the destination,
    /// and TTL 16 has only 8 of the 10 requested probes.
    fn issue_32_hops() -> Vec<Hop> {
        let mut edge = hop(15, Some("66.55.132.245"), 10.0);
        edge.addrs = vec!["66.55.132.245".into(), "64.176.215.47".into()];
        let mut dest = hop(16, Some("64.176.215.47"), 12.5);
        dest.sent = 8;
        vec![edge, dest]
    }

    #[test]
    fn the_path_hash_ignores_the_last_hop_and_silent_hops() {
        let a = vec![
            hop(1, Some("a"), 0.0),
            hop(2, Some("b"), 0.0),
            hop(3, Some("dst"), 0.0),
        ];
        let silent = vec![
            hop(1, Some("a"), 0.0),
            hop(2, None, 100.0),
            hop(3, Some("b"), 0.0),
            hop(4, Some("other-dst"), 0.0),
        ];
        let moved = vec![
            hop(1, Some("a"), 0.0),
            hop(2, Some("c"), 0.0),
            hop(3, Some("dst"), 0.0),
        ];
        assert_eq!(path_hash(&a), path_hash(&silent));
        assert_ne!(path_hash(&a), path_hash(&moved));
        assert_eq!(path_hash(&[]), path_hash(&[hop(1, Some("only"), 0.0)]));
        // The algorithm is pinned, so a new hop shape cannot silently change it.
        assert_eq!(format!("{:016x}", fnv1a(b"a|b")), "e726b11905478f76");
        assert_eq!(format!("{:016x}", fnv1a(b"")), "cbf29ce484222325");
        assert_eq!(
            path_hash(&[
                hop(1, Some("a"), 0.0),
                hop(2, Some("b"), 0.0),
                hop(3, Some("dst"), 0.0)
            ]),
            "e726b11905478f76"
        );
    }

    #[test]
    fn extra_responding_addresses_do_not_change_the_path_hash() {
        let plain = vec![
            hop(1, Some("a"), 0.0),
            hop(2, Some("b"), 0.0),
            hop(3, Some("dst"), 0.0),
        ];
        let mut with_extras = plain.clone();
        with_extras[1].addrs = vec!["b".into(), "b2".into()];
        with_extras[2].addrs = vec!["dst".into(), "dst2".into()];
        // The primary address at each hop is still what the hash is of:
        // a second responder (ECMP, or the destination at an earlier TTL)
        // must not read as a route change.
        assert_eq!(path_hash(&with_extras), path_hash(&plain));
    }

    #[test]
    fn old_stored_hop_json_still_reads_and_falls_back_to_addr() {
        let legacy: Hop = serde_json::from_str(
            r#"{"ttl":15,"addr":"66.55.132.245","loss_pct":10.0,"sent":10,"last_ms":1.0,"avg_ms":1.0,"best_ms":1.0,"worst_ms":1.0,"stdev_ms":0.0}"#,
        )
        .unwrap();
        assert!(legacy.addrs.is_empty());
        assert_eq!(legacy.addresses(), vec!["66.55.132.245"]);
        assert_eq!(legacy.host, None);
        assert!(!legacy.incomplete);
        let current: Hop = serde_json::from_str(
            r#"{"ttl":15,"addr":"66.55.132.245","addrs":["66.55.132.245","64.176.215.47"],"loss_pct":10.0,"sent":10,"last_ms":1.0,"avg_ms":1.0,"best_ms":1.0,"worst_ms":1.0,"stdev_ms":0.0}"#,
        )
        .unwrap();
        assert_eq!(current.addresses(), vec!["66.55.132.245", "64.176.215.47"]);
    }

    #[test]
    fn loss_on_a_middle_hop_that_does_not_continue_is_not_blamed() {
        let rate_limited = vec![
            hop(1, Some("a"), 0.0),
            hop(2, Some("b"), 40.0),
            hop(3, Some("dst"), 0.0),
        ];
        assert_eq!(first_lossy_hop(&rate_limited, true), None);
        assert!(verdict(&rate_limited, true).contains("No loss to the destination"));
        assert!(verdict(&rate_limited, true).contains("ignored"));
        assert!(hop_loss_ignored(&rate_limited[1], &rate_limited, None));
        // The destination never answered: nothing to compare against.
        let silent_end = vec![
            hop(1, Some("a"), 0.0),
            hop(2, Some("b"), 40.0),
            hop(3, None, 100.0),
        ];
        assert_eq!(first_lossy_hop(&silent_end, false), None);
        assert!(verdict(&silent_end, false).contains("did not answer"));
        let real = vec![
            hop(1, Some("a"), 0.0),
            hop(2, Some("b"), 2.0),
            hop(3, Some("c"), 2.0),
            hop(4, Some("dst"), 2.0),
        ];
        assert_eq!(first_lossy_hop(&real, true), Some(2));
        assert_eq!(
            verdict(&real, true),
            "2.0% loss to the destination, running on from hop 2: a real loss signal."
        );
        // Loss on the way is blamed only because the destination shows it too.
        let mut healed = real.clone();
        healed[3].loss_pct = 0.0;
        assert_eq!(first_lossy_hop(&healed, true), None);
    }

    #[test]
    fn a_partial_or_multi_ttl_destination_sample_is_inconclusive_not_real_loss() {
        let hops = issue_32_hops();
        assert!(
            sample_problems(&hops, true, 10).contains(&SampleProblem::PartialSample {
                sent: 8,
                requested: 10
            })
        );
        assert!(
            sample_problems(&hops, true, 10)
                .contains(&SampleProblem::DestinationAtEarlierTtl { ttl: 15 })
        );
        assert_eq!(first_lossy_hop_for(&hops, true, 10), None);
        assert_eq!(
            first_lossy_hop(&hops, true),
            None,
            "the requested count is inferred too"
        );
        let v = verdict_for(&hops, true, 10);
        assert!(v.starts_with("Inconclusive:"), "{v}");
        assert!(v.contains("partial/multi-TTL destination sample"), "{v}");
        assert!(v.contains("only 8 of the 10 requested probes"), "{v}");
        assert!(v.contains("answered at hop 15"), "{v}");
        assert!(!v.contains("real loss signal"), "{v}");
        assert!(!v.contains("artifact"), "{v}");
        assert!(!v.contains("all 10"), "{v}");
        assert!(!v.contains("12.5%"), "{v}");
        assert_eq!(
            verdict(&hops, true),
            v,
            "without a stored count, 10 is inferred from the hops"
        );

        // A partial last-hop sample on its own.
        let mut partial = vec![hop(1, Some("a"), 0.0), hop(2, Some("dst"), 20.0)];
        partial[1].sent = 5;
        let v = verdict_for(&partial, true, 10);
        assert!(
            v.contains("Inconclusive: partial destination sample"),
            "{v}"
        );
        assert!(!v.contains("real loss signal"), "{v}");
        assert_eq!(first_lossy_hop_for(&partial, true, 10), None);

        // The destination answered at an earlier TTL on a main line too:
        // still a variable path, not a whole-run sample.
        let repeated = vec![
            hop(1, Some("a"), 0.0),
            hop(2, Some("dst"), 10.0),
            hop(3, Some("dst"), 20.0),
        ];
        let v = verdict_for(&repeated, true, 10);
        assert!(
            v.contains("Inconclusive: multi-TTL destination sample"),
            "{v}"
        );
        assert!(v.contains("also answered at hop 2"), "{v}");
        assert_eq!(first_lossy_hop_for(&repeated, true, 10), None);

        // Several addresses at the last hop: the destination's own count is
        // not separable either.
        let mut multi_addr = vec![hop(1, Some("a"), 0.0), hop(2, Some("dst"), 30.0)];
        multi_addr[1].addrs = vec!["dst".into(), "dst2".into()];
        let v = verdict_for(&multi_addr, true, 10);
        assert!(
            v.starts_with("Inconclusive: ambiguous last-hop destination sample"),
            "{v}"
        );
        assert!(v.contains("more than one address"), "{v}");
        assert!(!v.contains("multi-TTL"), "not a multi-TTL case: {v}");
        assert!(!v.contains("real loss signal"), "{v}");
        assert!(!v.contains("artifact"), "{v}");
        assert_eq!(first_lossy_hop_for(&multi_addr, true, 10), None);
    }

    #[test]
    fn destination_at_an_earlier_ttl_only_is_inconclusive_not_unreached() {
        let mut hops = vec![
            hop(1, Some("a"), 0.0),
            hop(2, Some("66.55.132.245"), 50.0),
            hop(3, None, 100.0),
        ];
        hops[1].addrs = vec!["66.55.132.245".into(), "64.176.215.47".into()];
        // New row: the destination address is stored even though the last
        // hop is silent, and `reached` is false.
        let v = verdict_at(&hops, false, 10, Some("64.176.215.47"));
        assert!(v.starts_with("Inconclusive:"), "{v}");
        assert!(v.contains("answered at hop 2"), "{v}");
        assert!(!v.contains("did not answer"), "{v}");
        assert!(!v.contains("real loss signal"), "{v}");
        assert_eq!(
            first_lossy_hop_at(&hops, false, 10, Some("64.176.215.47")),
            None
        );
        // A destination that truly answered nowhere keeps the old wording.
        let v = verdict_at(&hops, false, 10, Some("203.0.113.9"));
        assert!(v.contains("did not answer"), "{v}");
    }

    #[test]
    fn a_high_loss_complete_final_hop_stays_real_loss_and_is_never_an_artifact() {
        let mut hops = vec![
            hop(1, Some("a"), 0.0),
            hop(2, Some("b"), 80.0),
            hop(3, Some("dst"), 80.0),
        ];
        // Realistic ECMP continuations on intermediate hops only.
        hops[1].addrs = vec!["b".into(), "b2".into()];
        let v = verdict_at(&hops, true, 10, Some("dst"));
        assert_eq!(
            v,
            "80.0% loss to the destination, running on from hop 2: a real loss signal."
        );
        assert!(!v.contains("artifact"), "{v}");
        assert_eq!(first_lossy_hop_at(&hops, true, 10, Some("dst")), Some(2));
    }

    #[test]
    fn incomplete_or_inconsistent_samples_fail_closed_to_inconclusive() {
        // A destination seen only in extra responders at the last hop.
        let mut last_extra = vec![hop(1, Some("a"), 0.0), hop(2, Some("router"), 20.0)];
        last_extra[1].addrs = vec!["router".into(), "dst".into()];
        let v = verdict_at(&last_extra, true, 10, Some("dst"));
        assert!(v.starts_with("Inconclusive:"), "{v}");
        assert!(!v.contains("real loss signal"), "{v}");
        // More requested than the last hop reports.
        let mut more = vec![hop(1, Some("a"), 0.0), hop(2, Some("dst"), 20.0)];
        more[1].sent = 12;
        let v = verdict_at(&more, true, 10, Some("dst"));
        assert!(v.contains("12 probes but 10 were requested"), "{v}");
        assert_eq!(first_lossy_hop_at(&more, true, 10, Some("dst")), None);
        // Unknown count when every hop reports 0 sent.
        let mut zero = vec![hop(1, Some("a"), 0.0), hop(2, Some("dst"), 20.0)];
        zero[0].sent = 0;
        zero[1].sent = 0;
        let v = verdict_at(&zero, true, 0, Some("dst"));
        assert!(v.contains("requested probe count is not recorded"), "{v}");
        assert!(!v.contains("real loss signal"), "{v}");
        // Stored report parse incomplete.
        let mut bad = vec![hop(1, Some("a"), 0.0), hop(2, Some("dst"), 20.0)];
        bad[0].incomplete = true;
        let v = verdict_at(&bad, true, 10, Some("dst"));
        assert!(
            v.starts_with("Inconclusive: incomplete destination sample"),
            "{v}"
        );
        assert!(!v.contains("real loss signal"), "{v}");
        // Invalid stored loss percentage.
        let mut nan = vec![hop(1, Some("a"), 0.0), hop(2, Some("dst"), 20.0)];
        nan[1].loss_pct = f64::NAN;
        let v = verdict_at(&nan, true, 10, Some("dst"));
        assert!(v.starts_with("Inconclusive:"), "{v}");
        assert!(!v.contains("real loss signal"), "{v}");
    }

    #[test]
    fn a_complete_unambiguous_destination_sample_still_reports_real_loss() {
        let hops = vec![
            hop(1, Some("a"), 0.0),
            hop(2, Some("b"), 3.0),
            hop(3, Some("c"), 3.0),
            hop(4, Some("dst"), 3.0),
        ];
        assert!(sample_problems(&hops, true, 10).is_empty());
        assert_eq!(first_lossy_hop_for(&hops, true, 10), Some(2));
        let v = verdict_for(&hops, true, 10);
        assert_eq!(
            v,
            "3.0% loss to the destination, running on from hop 2: a real loss signal."
        );
        // Rows from before requested_count was kept: 10 is the largest sent.
        assert!(sample_problems(&hops, true, 0).is_empty());
        assert!(verdict(&hops, true).contains("3.0% loss to the destination"));
    }

    #[test]
    fn a_complete_sample_with_only_intermediate_loss_keeps_ignoring_it() {
        let hops = vec![
            hop(1, Some("a"), 0.0),
            hop(2, Some("b"), 70.0),
            hop(3, Some("c"), 50.0),
            hop(4, Some("dst"), 0.0),
        ];
        assert!(sample_problems(&hops, true, 10).is_empty());
        assert_eq!(first_lossy_hop_for(&hops, true, 10), None);
        assert_eq!(
            verdict_for(&hops, true, 10),
            "No loss to the destination. Loss shown on intermediate hops is ignored: routers rate-limit their own replies."
        );
    }

    #[test]
    fn legacy_rows_recover_extra_addresses_from_their_kept_raw_report() {
        let mut hops = vec![
            {
                let mut h = hop(15, Some("66.55.132.245"), 10.0);
                h.addrs.clear();
                h
            },
            {
                let mut h = hop(16, Some("64.176.215.47"), 12.5);
                h.addrs.clear();
                h.sent = 8;
                h
            },
        ];
        let raw = "Start: 2026-12-22T03:37:24+0000\nHOST: ord        Loss%   Snt   Last   Avg  Best  Wrst StDev\n 15.|-- 66.55.132.245   10.0%    10   80.1  81.0  79.5  90.2   2.1\n        64.176.215.47\n 16.|-- 64.176.215.47   12.5%     8   82.0  83.2  81.1  95.0   3.4\n";
        fill_addresses_from_raw(&mut hops, raw);
        assert_eq!(
            hops[0].addr.as_deref(),
            Some("66.55.132.245"),
            "the stored primary stays"
        );
        assert_eq!(hops[0].addrs, ["66.55.132.245", "64.176.215.47"]);
        assert_eq!(hops[1].addrs, ["64.176.215.47"]);
        assert!(
            sample_problems(&hops, true, 10)
                .contains(&SampleProblem::DestinationAtEarlierTtl { ttl: 15 })
        );
    }

    #[test]
    fn render_text_marks_loss_only_for_a_conclusive_verdict_and_never_for_inconclusive_or_unreached()
     {
        let mut bad = vec![
            hop(1, Some("a"), 0.0),
            hop(2, Some("b"), 40.0),
            hop(3, Some("dst"), 12.5),
        ];
        bad[2].sent = 8;
        let v = verdict_at(&bad, true, 10, Some("dst"));
        assert!(v.starts_with("Inconclusive:"), "{v}");
        let t = Trace {
            started_at: 0,
            source: "ams".into(),
            destination: "fra".into(),
            family: Family::Ipv4,
            protocol: TraceProtocol::Tcp,
            reason: Reason::Manual,
            path_hash: String::new(),
            hop_count: 3,
            reached: true,
            first_lossy_ttl: first_lossy_hop_at(&bad, true, 10, Some("dst")),
            verdict: v,
            path_changed: false,
            hops: bad,
            raw: String::new(),
            dest_probe: None,
            timing: None,
            path_error: None,
            host_state: None,
        };
        let text = render_text(&t);
        assert!(
            !text.contains("ignored: not seen at the destination"),
            "{text}"
        );
        assert!(!text.contains("loss starts here"), "{text}");
        // Unreached destination with a lossy middle hop: also not "ignored".
        let unreached = vec![
            hop(1, Some("a"), 0.0),
            hop(2, Some("b"), 40.0),
            hop(3, None, 100.0),
        ];
        let t = Trace {
            started_at: 0,
            source: "ams".into(),
            destination: "fra".into(),
            family: Family::Ipv4,
            protocol: TraceProtocol::Tcp,
            reason: Reason::Manual,
            path_hash: String::new(),
            hop_count: 3,
            reached: false,
            first_lossy_ttl: None,
            verdict: verdict(&unreached, false),
            path_changed: false,
            hops: unreached,
            raw: String::new(),
            dest_probe: None,
            timing: None,
            path_error: None,
            host_state: None,
        };
        let text = render_text(&t);
        assert!(text.contains("did not answer"), "{text}");
        assert!(
            !text.contains("ignored: not seen at the destination"),
            "{text}"
        );
    }

    #[test]
    fn the_report_shows_addresses_or_hostnames_and_falls_back_to_the_address() {
        let mut hops = vec![
            hop(1, Some("10.0.0.1"), 0.0),
            hop(2, None, 100.0),
            hop(3, Some("192.0.2.9"), 1.5),
        ];
        hops[2].host = Some("dst.example.net".into());
        hops[2].addrs = vec!["192.0.2.9".into(), "192.0.2.10".into()];
        hops[2].hosts = HashMap::from([("192.0.2.10".into(), "ecmp.example.net".into())]);
        let t = Trace {
            started_at: 0,
            source: "ams".into(),
            destination: "fra".into(),
            family: Family::Ipv4,
            protocol: TraceProtocol::Tcp,
            reason: Reason::Manual,
            path_hash: String::new(),
            hop_count: 3,
            reached: true,
            first_lossy_ttl: None,
            verdict: String::new(),
            path_changed: false,
            hops,
            raw: String::new(),
            dest_probe: None,
            timing: None,
            path_error: None,
            host_state: None,
        };
        let ip = report_text(&t, false);
        let host = report_text(&t, true);
        assert!(
            ip.contains("3.|-- 192.0.2.9") && !ip.contains("dst.example.net"),
            "{ip}"
        );
        assert!(
            host.contains("3.|-- dst.example.net") && !host.contains("192.0.2.9"),
            "{host}"
        );
        // The extra responder is shown on its own indented line, as mtr does.
        assert!(ip.contains("\n        192.0.2.10\n"), "{ip}");
        assert!(
            host.contains("\n        ecmp.example.net\n") && !host.contains("192.0.2.10"),
            "{host}"
        );
        // No name: the address; no reply: mtr's ???.
        assert!(
            host.contains("1.|-- 10.0.0.1") && host.contains("2.|-- ???"),
            "{host}"
        );
        assert!(ip.lines().nth(1).unwrap().starts_with("HOST: ams"));
    }

    #[tokio::test]
    async fn only_ip_addresses_reach_the_resolver_command() {
        let names =
            system_reverse_dns(&["--help".to_string(), "not an address; rm -rf /".to_string()])
                .await;
        assert!(names.is_empty());
    }
}
