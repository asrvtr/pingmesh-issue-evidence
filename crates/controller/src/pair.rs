//! The Pair drill-down: what the side panel beside the Matrix shows for one
//! Pair, and its JSON.
//!
//! `GET /api/pair?src=ams&dst=fra` (HTML: `GET /pair?...`, the Matrix with
//! the side panel open). Also takes `family` and `protocol` (defaults IPv4
//! and TCP: the Mesh, and the protocol whose cells are shown), `range=2h`
//! or `range=24h` for the history span (default `2h`) and, like the
//! Matrix, `window=<unix seconds>` or `at=YYYY-MM-DDTHH:MM` for a past
//! Window (see [`crate::navigation`]). `src` and `dst` must be two
//! different configured Probes (404 otherwise).
//!
//! ```json
//! {
//!   "source": "ams", "destination": "fra", "family": "ipv4", "protocol": "tcp",
//!   "window_start": 1766102400,
//!   "history": { "from": 1766095260, "to": 1766102400, "windows": 120 },
//!   "forward": {
//!     "source": "ams", "destination": "fra",
//!     "cell": { "destination": "fra", "state": "healthy", "level": null, "p50_ms": 19.978, "baseline_ms": 19.978, "sent": 60, "answered": 60 },
//!     "protocols": [
//!       { "protocol": "tcp", "baseline_ms": 19.978,
//!         "windows": [ { "window_start": 1766095260, "stale": false, "sent": 60, "answered": 59, "loss_pct": 1.667, "p50_ms": 19.978, "reflected": null }, ... ] },
//!       { "protocol": "stamp", "baseline_ms": 30.28,
//!         "windows": [ { "window_start": 1766095260, ..., "p50_ms": 30.28, "reflected": 60,
//!                        "loss_directions": { "forward": 0, "reverse": 0, "unknown": 0 },
//!                        "one_way": { "forward_change_ms": 0.0, "reverse_change_ms": -0.12 },
//!                        "one_way_absolute": { "forward_ms": 15.1, "reverse_ms": 15.18 } }, ... ] },
//!       { "protocol": "icmp", ... }
//!     ],
//!     "lost_pings": { "total": 4, "recent": [ { "at_ms": 1766102445000, "protocol": "tcp", "src_port": 33005, "cause": "timeout", "direction": null }, ... ] }
//!   },
//!   "reverse": { "source": "fra", "destination": "ams", ... the same ... },
//!   "rebuilds": [ { "metro": "fra", "at": 1766099000, "old_instance_id": "...", "new_instance_id": "...", "plan": "vc2-1c-1gb", "observed": false } ],
//!   "health": {
//!     "source": { "probe": "ams", "host_suspect": true, "threshold_pct": 10.0,
//!                 "now": { "steal_pct": 35.0, "load1": 2.25, "clock_offset_ms": -0.75 },
//!                 "history": [ { "window_start": 1766101800, "steal_pct": 12.5, "load1": 0.5, "clock_offset_ms": 0.1 }, ... ],
//!                 "windows_over_threshold": 2, "max_steal_pct": 35.0 },
//!     "destination": { "probe": "fra", ... the same ... }
//!   },
//!   "other_mesh": { "family": "ipv6", "applicable": true, "state": "healthy", "level": null, "p50_ms": 20.1,
//!                   "url": "/pair?src=ams&dst=fra&family=ipv6&protocol=tcp" }
//! }
//! ```
//!
//! - `history`: 120 one-minute Windows (`2h`, the default) or 1,440 (`24h`)
//!   up to and including `window_start`. The selected range covers the whole
//!   model: protocols, Probe health, Rebuilds and lost Pings.
//! - `forward` / `reverse`: the Pair and its reverse (B→A), each in the same
//!   Mesh:
//!   - `cell`: exactly the Matrix cell for `protocol` in `window_start`.
//!   - `protocols`: every protocol with any Window for this Pair in the
//!     history, in TCP, ICMP, Payload, STAMP order. `baseline_ms` is the Baseline
//!     as of `window_start` (the Matrix's: the p50 of the trailing 7 days of
//!     merged histograms), `null` if none. `windows` has one entry per
//!     Window of the history, oldest first: `stale` when this Controller
//!     has neither a receipt nor a stored row from the source Probe then
//!     (a stored measurement wins over a missing companion receipt);
//!     `sent` 0 when the source
//!     measured nothing for the Pair; `loss_pct` and `p50_ms` `null` when
//!     there is nothing to compute them from. `reflected` is the summary
//!     beside the Ping by Ping direction: how many of that Window's STAMP
//!     Pings the far Probe is known to have received, `null` for another
//!     protocol and where nothing came back to say.
//!   - `loss_directions`, on a STAMP Window that sent Pings and nowhere
//!     else (the key is left out): how the Window's lost Pings split by
//!     physical direction, relative to this Pair. `forward` went missing
//!     on the way out, source to destination (the request leg); `reverse`
//!     is the reply lost on the way back, destination to source; `unknown`
//!     is every other lost Ping — told-but-unknown as well as loss with
//!     no usable attribution, including historical Windows from Agents
//!     that predate direction. They add up to the Window's unanswered
//!     Pings (`sent - answered`), and a missing direction is never
//!     inferred from another field (issue #34).
//!   - `one_way`, on a STAMP Window that has direction readings and
//!     nowhere else (the key is left out): how far the median of each
//!     direction's delay in that Window is from the median of **its own**
//!     Baseline, in ms (ticket 29). `forward_change_ms` is the Pair's own
//!     direction, source to destination, and `reverse_change_ms` the way
//!     back, both as the source Probe measured them; either is `null`
//!     where there is no Baseline yet to compare it with.
//!     **These are changes, and only changes, on purpose.** Each reading
//!     is a delay plus or minus the two Probes' clock offset, which
//!     neither Probe can know on its own, so the figure itself is not a
//!     one-way latency and is never published here (ADR-0015). A change is
//!     clock-free because the offset drifts slowly and moves both readings
//!     of a direction together: a step in one direction that is not in the
//!     other is that direction's path. Equal and opposite changes in the
//!     two are the clocks moving, not the path. The Baseline is read
//!     through the hourly rollups, like the round-trip one.
//!   - `one_way_absolute`, on a STAMP Window that has both direction
//!     readings and nowhere else (the key is left out): the absolute
//!     one-way delay of each direction in this Window, corrected by the
//!     difference of the two Probes' reported clock offsets for that
//!     Window (ticket 30, ADR-0015). `forward_ms` is source to destination
//!     and `reverse_ms` the way back, both after the correction. Either
//!     both are numbers and `withheld` is absent, or both directions are
//!     left out and `withheld` says why in words as a machine-readable
//!     reason: `clock_suspect` (either Probe's clock offset is over the
//!     threshold), `clock_offset_unknown` (either Probe sent no offset for
//!     the Window, e.g. its clock is not synchronised or its Agent
//!     predates the reading) or `clock_error_too_large` (the remaining
//!     combined clock error is over the configured fraction of the delay,
//!     or a corrected direction is not positive). Withholding never touches
//!     `one_way`'s changes, the round-trip figures, loss or loss direction.
//!   - `lost_pings`: the lost-Ping records of this Pair in this Mesh, every
//!     protocol, sent during the history: `total` of them, the newest
//!     [`RECENT_LOST_PINGS`] in `recent`, newest first. `src_port` is the
//!     TCP source port or the ICMP echo identifier (see
//!     `pingmesh_export::LostPing`), `null` if the Agent could not tell.
//!     `direction` is `forward`, `reverse` or `unknown` for a STAMP Ping
//!     and `null` for every other protocol, none of which can tell
//!     (ADR-0013); `unknown` means the question was asked and the answer
//!     could not be told, which is never guessed at.
//! - `rebuilds`: the Rebuilds of either Probe inside the history
//!   (`from <= at < to + 1 Window`), oldest first, as the Probe list has
//!   them (see [`crate::rebuild`]). The page marks each one on every chart.
//!   A Rebuild restarts the Pair's Baseline, which is why the Baseline line
//!   can be missing after one.
//! - `health`: both Probes' health (see [`crate::health`]): `source` is
//!   `source`'s Probe and `destination` is `destination`'s. `now` holds the
//!   readings of the Window shown (`null` if the Probe sent none; a reading
//!   the Agent could not take is `null`, e.g. `clock_offset_ms` while the
//!   clock is not synchronised), `history` every Window of the page's
//!   history that has readings, and `host_suspect` says whether steal was
//!   over `threshold_pct` in the Window shown. `clock_suspect` says whether
//!   the reported clock offset was over `clock_threshold_ms` in magnitude
//!   in the Window shown. Health never changes a Pair's `cell`.
//! - `other_mesh`: the same Pair and protocol in the other Mesh in the same
//!   Window: its state as the other Matrix shows it (`not_applicable`, and
//!   `applicable` false, when a Probe has no address there) and the page.
//!
//! Lost Pings are stored in `lost_pings` (one row per record, 90 days):
//!
//! ```sql
//! CREATE TABLE lost_pings (
//!     source       LowCardinality(String),
//!     destination  LowCardinality(String),
//!     family       Enum8('ipv4' = 4, 'ipv6' = 6),
//!     protocol     Enum8('tcp' = 1, 'icmp' = 2, 'payload' = 3, 'stamp' = 4),
//!     sent_at      DateTime64(3, 'UTC'),
//!     source_port  Nullable(UInt16),   -- TCP source port or ICMP echo id
//!     cause        LowCardinality(String) DEFAULT '',  -- timeout, refused, unreachable, local; '' unknown
//!     direction    LowCardinality(String) DEFAULT '',  -- STAMP: forward, reverse, unknown; '' no direction at all
//!     inserted_at  DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
//! ) ENGINE = ReplacingMergeTree(inserted_at)
//! PARTITION BY toYYYYMMDD(sent_at)
//! ORDER BY (family, protocol, source, destination, sent_at)
//! TTL toDateTime(sent_at) + INTERVAL 90 DAY
//! SETTINGS ttl_only_drop_parts = 1;
//! ```
//!
//! The Agent sends at most one Ping per second per Pair and protocol, so the
//! key is unique per Ping and a redelivered Window stores each record once
//! (read with `FINAL`).

use std::collections::{HashMap, HashSet};

use pingmesh_export::{Family, Protocol, WINDOW_SECS, Window};
use serde::{Deserialize, Serialize};

use crate::Controller;
use crate::health::ProbeHealthView;
use crate::matrix::{self, CellState, MatrixCell};
use crate::rebuild::{MarkQuery, RebuildMark};
use crate::state::{BaselineSpan, Level};
use crate::store::{Store, protocol_enum};

/// Default Windows of history on the Pair page: two hours.
pub const HISTORY_WINDOWS: i64 = 120;
/// Windows of history in the Pair page's full-day range.
pub const DAY_HISTORY_WINDOWS: i64 = 24 * 60;
/// Lost Pings listed per direction.
pub const RECENT_LOST_PINGS: usize = 100;

const SCHEMA: &str = concat!(
    "CREATE TABLE IF NOT EXISTS lost_pings (
        source       LowCardinality(String),
        destination  LowCardinality(String),
        family       Enum8('ipv4' = 4, 'ipv6' = 6),
        protocol     ",
    protocol_enum!(),
    ",
        sent_at      DateTime64(3, 'UTC'),
        source_port  Nullable(UInt16),
        cause        LowCardinality(String) DEFAULT '',
        direction    LowCardinality(String) DEFAULT '',
        inserted_at  DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
    ) ENGINE = ReplacingMergeTree(inserted_at)
    PARTITION BY toYYYYMMDD(sent_at)
    ORDER BY (family, protocol, source, destination, sent_at)
    TTL toDateTime(sent_at) + INTERVAL 90 DAY
    SETTINGS ttl_only_drop_parts = 1"
);

pub(crate) async fn prepare(store: &Store) -> anyhow::Result<()> {
    store.run_ddl(SCHEMA, &[], None, true).await?;
    store.extend_protocol_enum("lost_pings").await?;
    // Tables made before the cause existed get the column.
    store
        .run_ddl(
            "ALTER TABLE lost_pings ADD COLUMN IF NOT EXISTS cause LowCardinality(String) DEFAULT ''",
            &[],
            None,
            true,
        )
        .await?;
    // And the same for the direction a lost STAMP Ping went missing in.
    // A record stored before it keeps '': no direction at all, which is
    // not the same as `unknown` (see [`pingmesh_export::LossDirection`]).
    store
        .run_ddl(
            "ALTER TABLE lost_pings ADD COLUMN IF NOT EXISTS direction LowCardinality(String) DEFAULT ''",
            &[],
            None,
            true,
        )
        .await?;
    store
        .partition_by_time("lost_pings", SCHEMA, "toYYYYMMDD(sent_at)")
        .await?;
    Ok(())
}

/// Stores the Windows' lost-Ping records. Storing them again (a retried
/// pull) replaces them.
pub(crate) async fn store_lost_pings(store: &Store, windows: &[Window]) -> anyhow::Result<()> {
    let mut body = String::new();
    for w in windows {
        for l in &w.lost_pings {
            let row = serde_json::json!({
                "source": w.metro,
                "destination": l.dst,
                "family": l.family,
                "protocol": l.protocol,
                "sent_at": format!("{}.{:03}", l.at_ms.div_euclid(1000), l.at_ms.rem_euclid(1000)),
                "source_port": l.src_port,
                "cause": l.cause.map_or("", |c| c.as_str()),
                "direction": l.direction.map_or("", |d| d.as_str()),
            });
            body += &row.to_string();
            body.push('\n');
        }
    }
    if !body.is_empty() {
        store
            .run_write(
                "INSERT INTO lost_pings (source, destination, family, protocol, sent_at, source_port, cause, direction) FORMAT JSONEachRow",
                &[],
                Some(body),
                true,
            )
            .await?;
    }
    Ok(())
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PairView {
    pub source: String,
    pub destination: String,
    pub family: Family,
    pub protocol: Protocol,
    pub window_start: i64,
    pub history: HistorySpan,
    pub forward: Direction,
    pub reverse: Direction,
    /// Rebuilds of either Probe within the history, oldest first.
    pub rebuilds: Vec<RebuildMark>,
    /// Both Probes' health.
    pub health: PairHealth,
    pub other_mesh: OtherMesh,
}

/// The health of the Pair's two Probes.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PairHealth {
    pub source: ProbeHealthView,
    pub destination: ProbeHealthView,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct HistorySpan {
    /// Start of the oldest Window shown.
    pub from: i64,
    /// Start of the newest: the Window shown.
    pub to: i64,
    pub windows: i64,
}

/// One direction of the Pair.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Direction {
    pub source: String,
    pub destination: String,
    /// The Matrix cell for the chosen protocol in the Window shown.
    pub cell: MatrixCell,
    pub protocols: Vec<ProtocolHistory>,
    pub lost_pings: LostPings,
    /// Per-Window flags: whether the source Probe delivered a Window for
    /// each of the selected range's Windows. Not part of the JSON API;
    /// the archived HTML view uses it to draw an honest empty chart for a
    /// selected protocol whose history has no rows in the range.
    #[serde(skip, default)]
    pub received_windows: Vec<bool>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ProtocolHistory {
    pub protocol: Protocol,
    pub baseline_ms: Option<f64>,
    pub windows: Vec<HistoryPoint>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct HistoryPoint {
    pub window_start: i64,
    /// No receipt and no stored measurement from the source Probe:
    /// unknown, not a network fault.
    pub stale: bool,
    pub sent: u32,
    pub answered: u32,
    pub loss_pct: Option<f64>,
    pub p50_ms: Option<f64>,
    /// STAMP only: how many of the Window's Pings the far Probe is known
    /// to have received. `null` for another protocol, and for a Window
    /// whose Pings nothing came back from, where the count says nothing.
    pub reflected: Option<u32>,
    /// STAMP only, and only where the Window sent Pings: how its lost
    /// Pings split by direction relative to this ordered Pair. Left out of
    /// the JSON otherwise, so the other protocols' points are what they
    /// always were. `unknown` includes unattributable historical loss;
    /// nothing is guessed from another field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loss_directions: Option<LossDirections>,
    /// STAMP only, and only where the Window has direction readings: how
    /// each direction's delay has moved. Left out of the JSON otherwise,
    /// so the other protocols' points are what they always were.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub one_way: Option<OneWayChange>,
    /// STAMP only, and only where the Window has both direction readings:
    /// the clock-corrected absolute one-way delay of each direction, or
    /// the reason it is withheld (ticket 30, ADR-0015). Left out of the
    /// JSON otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub one_way_absolute: Option<OneWayAbsolute>,
}

/// One STAMP Window's lost Pings split by direction, relative to the
/// ordered Pair: `forward` is source to destination (the request leg),
/// `reverse` is destination to source (the reply leg), and `unknown` is
/// explicit unknown loss plus every lost Ping whose direction was not
/// recorded. The three sum to `sent - answered`; a missing direction is
/// never guessed at.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct LossDirections {
    pub forward: u32,
    pub reverse: u32,
    pub unknown: u32,
}

/// A STAMP Window's absolute one-way delay, corrected by both Probes'
/// reported clock offsets (ADR-0015), or the reason it is withheld.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct OneWayAbsolute {
    /// Source to destination, ms, after clock correction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forward_ms: Option<f64>,
    /// Destination to source, ms, after clock correction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverse_ms: Option<f64>,
    /// Set instead of the two figures when they cannot be trusted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withheld: Option<OneWayWithheld>,
}

/// Why a Pair's absolute one-way delay is withheld (ADR-0015, ticket 30).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OneWayWithheld {
    /// Either Probe's clock offset is over the configured threshold for
    /// the Window (Clock-suspect).
    ClockSuspect,
    /// Either Probe reported no clock offset for the Window.
    ClockOffsetUnknown,
    /// The combined clock error is too large a fraction of the delay, or a
    /// corrected direction is not positive.
    ClockErrorTooLarge,
}

/// How far each direction's median delay in one Window is from the median
/// of its own Baseline, in ms (ticket 29).
///
/// It is a **change**, never a delay: each direction's reading is the
/// path's delay plus or minus the two Probes' clock offset, so only how it
/// moves means anything on its own (ADR-0015, and [`crate::pair`]).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct OneWayChange {
    /// This Pair's own direction, source to destination.
    pub forward_change_ms: Option<f64>,
    /// The way back, destination to source, as the source Probe measured it.
    pub reverse_change_ms: Option<f64>,
}

/// A Pair's own Baselines of the two directions' delay: what a change is
/// measured from. Never published, because it is an absolute figure.
#[derive(Clone, Copy)]
struct OneWayBaseline {
    forward_ms: Option<f64>,
    reverse_ms: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct LostPings {
    pub total: u64,
    pub recent: Vec<RecentLostPing>,
    /// Counts over **every** lost Ping in the Pair's selected span, not just
    /// the newest [`RECENT_LOST_PINGS`] in `recent`: each protocol's total,
    /// distinct source ports / echo ids, and direction split. Left out of
    /// the JSON when there were no lost Pings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub summary: Vec<ProtocolLosses>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RecentLostPing {
    pub at_ms: i64,
    pub protocol: Protocol,
    pub src_port: Option<u16>,
    /// `timeout`, `refused`, `unreachable` or `local`; `null` if the Agent
    /// did not say (an older Agent).
    pub cause: Option<String>,
    /// Which direction it went missing in: `forward`, `reverse` or
    /// `unknown` for a STAMP Ping, `null` for a protocol that cannot tell
    /// and for an Agent that predates the field. `unknown` is an answer,
    /// `null` is the absence of the question (ADR-0013).
    pub direction: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct OtherMesh {
    pub family: Family,
    pub applicable: bool,
    pub state: CellState,
    pub level: Option<Level>,
    pub p50_ms: Option<f64>,
    /// The Pair page in the other Mesh.
    pub url: String,
}

/// Every protocol, in display order.
const PROTOCOLS: [Protocol; 4] = Protocol::KNOWN;

pub(crate) fn family_name(f: Family) -> &'static str {
    match f {
        Family::Ipv4 => "ipv4",
        Family::Ipv6 => "ipv6",
    }
}

pub(crate) fn protocol_name(p: Protocol) -> &'static str {
    p.as_str()
}

/// The Pair page for `src` → `dst`, with `keep` appended to it (e.g. a
/// past Window).
pub(crate) fn pair_url(src: &str, dst: &str, f: Family, p: Protocol, keep: &str) -> String {
    format!(
        "/pair?src={}&dst={}&family={}&protocol={}{keep}",
        url_part(src),
        url_part(dst),
        family_name(f),
        protocol_name(p)
    )
}

/// Percent-encodes anything but unreserved characters.
pub(crate) fn url_part(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The Window and selected history span of one Pair read, plus the query
/// suffix retained by links in the resulting model.
#[derive(Clone)]
pub struct PairOptions {
    pub window_start: i64,
    pub history_windows: i64,
    pub keep: String,
}

impl Controller {
    /// Whether `metro` is a Probe: configured by hand or in the fleet.
    pub(crate) fn has_probe(&self, metro: &str) -> bool {
        self.probes().iter().any(|p| p.metro == metro)
    }

    /// The Pair page model for `src` → `dst` in one Mesh, with `protocol`'s
    /// cells, as of `options.window_start`. `options.history_windows` selects
    /// 120 or 1,440 Windows; `options.keep` is retained in its links.
    pub async fn pair_at(
        &self,
        src: &str,
        dst: &str,
        family: Family,
        protocol: Protocol,
        options: PairOptions,
    ) -> anyhow::Result<PairView> {
        let key = crate::cache::ReadKey::Pair {
            src: src.to_string(),
            dst: dst.to_string(),
            family,
            protocol,
            window: options.window_start,
            history_windows: options.history_windows,
            keep: options.keep.clone(),
        };
        let cached = self
            .inner
            .read_cache
            .get_or_load(key, self.inner.clock.as_ref(), || {
                let options = options.clone();
                async move {
                    Ok(crate::cache::Cached::Pair(std::sync::Arc::new(
                        self.pair_at_uncached(src, dst, family, protocol, options)
                            .await?,
                    )))
                }
            })
            .await?;
        match cached {
            crate::cache::Cached::Pair(pair) => Ok((*pair).clone()),
            _ => unreachable!("a Pair key holds a PairView"),
        }
    }

    async fn pair_at_uncached(
        &self,
        src: &str,
        dst: &str,
        family: Family,
        protocol: Protocol,
        options: PairOptions,
    ) -> anyhow::Result<PairView> {
        let window_start = options.window_start;
        let history_windows = options.history_windows;
        let store = &self.inner.store;
        let from = window_start - (history_windows - 1) * WINDOW_SECS;
        let matrix = self.matrix_at(family, protocol, window_start).await?;
        // The Matrix has already merged the selected protocol's seven days
        // through `windows_hourly` (and any Rebuild cuts). Reuse that
        // derived Baseline for this Pair instead of merging the same span a
        // second time; the other protocols still read just these two Pairs.
        let matrix_baselines = self.baselines(family, protocol, window_start).await?;
        let cell_of = |m: &matrix::Matrix, a: &str, b: &str| -> Option<MatrixCell> {
            m.rows
                .iter()
                .find(|r| r.source == a)?
                .cells
                .iter()
                .find(|c| c.destination == b)
                .cloned()
        };
        let rows = history_rows(store, src, dst, family, from, window_start).await?;
        let received = received(store, src, dst, from, window_start).await?;
        let stamp_losses = if rows.iter().any(|r| r.protocol == Protocol::Stamp) {
            stamp_loss_directions(store, src, dst, family, from, window_start).await?
        } else {
            HashMap::new()
        };
        let mut baselines = HashMap::new();
        let span = BaselineSpan::trailing(window_start, &self.inner.config.thresholds);
        for p in PROTOCOLS {
            if !rows.iter().any(|r| r.protocol == p) {
                continue;
            }
            if p == protocol {
                for a in [src, dst] {
                    if let Some(base) =
                        matrix_baselines.default_of(a, if a == src { dst } else { src })
                    {
                        baselines.insert((a.to_string(), p), Some(base));
                    }
                }
                continue;
            }
            // This Pair, both ways round: the Baseline of the whole Mesh
            // is seven days of every Pair's histograms, and this page
            // wants two of them.
            let both = [
                (src.to_string(), dst.to_string()),
                (dst.to_string(), src.to_string()),
            ];
            for m in crate::history::merged_histograms(
                store,
                family,
                p,
                &span,
                Some(&both),
                crate::store::ReadThreads::Default,
            )
            .await?
            {
                baselines.insert((m.source.clone(), p), matrix::p50_ms(&m.histogram));
            }
        }
        // STAMP's one-way delay Baselines, per source Probe: each
        // direction's own, read through the hourly rollups. They are what a
        // Window's one-way change is measured from, and go no further.
        let mut one_way_baselines: HashMap<String, OneWayBaseline> = HashMap::new();
        if rows.iter().any(|r| r.protocol == Protocol::Stamp) {
            let both = [
                (src.to_string(), dst.to_string()),
                (dst.to_string(), src.to_string()),
            ];
            for m in
                crate::history::merged_one_way(store, family, Protocol::Stamp, &span, Some(&both))
                    .await?
            {
                one_way_baselines.insert(
                    m.source,
                    OneWayBaseline {
                        forward_ms: matrix::p50_ms(&m.forward_histogram),
                        reverse_ms: matrix::p50_ms(&m.reverse_histogram),
                    },
                );
            }
        }
        let [source_health, destination_health] =
            self.health_views([src, dst], from, window_start).await?;
        let mut offsets: HashMap<(String, i64), Option<f64>> = HashMap::new();
        for health in [&source_health, &destination_health] {
            for point in &health.history {
                offsets.insert(
                    (health.probe.clone(), point.window_start),
                    point.reading.clock_offset_ms,
                );
            }
        }
        let thresholds = &self.inner.config.thresholds;
        let direction = async |a: &str, b: &str| -> anyhow::Result<Direction> {
            let mine: Vec<&HistoryRow> = rows.iter().filter(|r| r.source == a).collect();
            let protocols = PROTOCOLS
                .into_iter()
                .filter(|p| mine.iter().any(|r| r.protocol == *p))
                .map(|p| ProtocolHistory {
                    protocol: p,
                    baseline_ms: baselines.get(&(a.to_string(), p)).copied().flatten(),
                    windows: (0..history_windows)
                        .map(|i| {
                            let w = from + i * WINDOW_SECS;
                            let row = mine.iter().find(|r| r.protocol == p && r.window_start == w);
                            point(
                                w,
                                received.contains(&(a.to_string(), w)),
                                row.copied(),
                                stamp_losses.get(&(a.to_string(), w)).copied(),
                                PointContext {
                                    one_way_baseline: one_way_baselines.get(a),
                                    source_offset_ms: offsets
                                        .get(&(a.to_string(), w))
                                        .copied()
                                        .flatten(),
                                    destination_offset_ms: offsets
                                        .get(&(b.to_string(), w))
                                        .copied()
                                        .flatten(),
                                    thresholds,
                                },
                            )
                        })
                        .collect(),
                })
                .collect();
            Ok(Direction {
                source: a.to_string(),
                destination: b.to_string(),
                cell: cell_of(&matrix, a, b).expect("both are configured Probes"),
                protocols,
                lost_pings: lost_pings(store, a, b, family, from, window_start).await?,
                received_windows: (0..history_windows)
                    .map(|i| received.contains(&(a.to_string(), from + i * WINDOW_SECS)))
                    .collect(),
            })
        };
        let forward = direction(src, dst).await?;
        let reverse = direction(dst, src).await?;
        let rebuilds = self
            .rebuild_marks(&MarkQuery {
                metros: vec![src.to_string(), dst.to_string()],
                from: Some(from),
                to: Some(window_start + WINDOW_SECS),
            })
            .await?;
        let other = match family {
            Family::Ipv4 => Family::Ipv6,
            Family::Ipv6 => Family::Ipv4,
        };
        let other_cell = cell_of(
            &self.matrix_at(other, protocol, window_start).await?,
            src,
            dst,
        )
        .expect("both are configured Probes");
        Ok(PairView {
            source: src.to_string(),
            destination: dst.to_string(),
            family,
            protocol,
            window_start,
            history: HistorySpan {
                from,
                to: window_start,
                windows: history_windows,
            },
            forward,
            reverse,
            rebuilds,
            health: PairHealth {
                source: source_health,
                destination: destination_health,
            },
            other_mesh: OtherMesh {
                family: other,
                applicable: other_cell.state != CellState::NotApplicable,
                state: other_cell.state,
                level: other_cell.level,
                p50_ms: other_cell.p50_ms,
                url: pair_url(src, dst, other, protocol, &options.keep),
            },
        })
    }
}

struct PointContext<'a> {
    one_way_baseline: Option<&'a OneWayBaseline>,
    source_offset_ms: Option<f64>,
    destination_offset_ms: Option<f64>,
    thresholds: &'a crate::config::Thresholds,
}

fn point(
    window_start: i64,
    has_window: bool,
    row: Option<&HistoryRow>,
    stamp_loss: Option<(u32, u32)>,
    ctx: PointContext<'_>,
) -> HistoryPoint {
    let (sent, answered, p50_ms) = match row {
        Some(r) => (r.sent, r.answered, matrix::p50_ms(&r.histogram)),
        None => (0, 0, None),
    };
    let reflected = row.and_then(|r| r.reflected);
    let total_lost = sent.saturating_sub(answered);
    let loss_pct = (sent > 0).then(|| {
        let lost = f64::from(total_lost);
        (lost * 100.0 / f64::from(sent) * 1000.0).round() / 1000.0
    });
    // Only a STAMP Window that sent Pings has a direction split to show.
    // Directional counts come from the stored lost-Ping records; anything
    // left over (explicit unknown, a record with no direction, or history
    // from before directions were recorded) stays unknown, never guessed.
    let loss_directions = row
        .filter(|r| r.protocol == Protocol::Stamp && sent > 0)
        .map(|_| {
            let (raw_forward, raw_reverse) = stamp_loss.unwrap_or((0, 0));
            let forward = raw_forward.min(total_lost);
            let reverse = raw_reverse.min(total_lost - forward);
            LossDirections {
                forward,
                reverse,
                unknown: total_lost - forward - reverse,
            }
        });
    // Only a Window with direction readings has a change to show. With no
    // Baseline yet it has the readings and nothing to compare them with.
    // Also remember whether either raw median is in the lowest bucket:
    // the Agent clamps negative readings to zero there, so that bucket
    // cannot support a corrected absolute figure (ADR-0015, ticket 30).
    let readings = row.filter(|r| r.protocol == Protocol::Stamp).and_then(|r| {
        let forward = matrix::p50_ms(&r.forward_histogram)?;
        let reverse = matrix::p50_ms(&r.reverse_histogram)?;
        let at_lowest_bucket = matrix::median_bucket(&r.forward_histogram) == Some(0)
            || matrix::median_bucket(&r.reverse_histogram) == Some(0);
        Some((forward, reverse, at_lowest_bucket))
    });
    let one_way = readings.map(|(forward, reverse, _)| {
        let change = |now: f64, baseline: Option<f64>| {
            baseline.map(|b| ((now - b) * 1000.0).round() / 1000.0)
        };
        OneWayChange {
            forward_change_ms: change(forward, ctx.one_way_baseline.and_then(|b| b.forward_ms)),
            reverse_change_ms: change(reverse, ctx.one_way_baseline.and_then(|b| b.reverse_ms)),
        }
    });
    let one_way_absolute = readings.map(|(forward, reverse, at_lowest_bucket)| {
        crate::clock::corrected_one_way(
            forward,
            reverse,
            at_lowest_bucket,
            ctx.source_offset_ms,
            ctx.destination_offset_ms,
            ctx.thresholds,
        )
    });
    HistoryPoint {
        window_start,
        // A stored row is data even if the receipt marker is missing (the
        // companion write can lag or age out on a different partition);
        // Stale is reserved for a Window with neither receipt nor row.
        stale: !has_window && row.is_none(),
        sent,
        answered,
        loss_pct,
        p50_ms,
        reflected,
        loss_directions,
        one_way,
        one_way_absolute,
    }
}

#[derive(Deserialize)]
struct HistoryRow {
    source: String,
    protocol: Protocol,
    window_start: i64,
    sent: u32,
    answered: u32,
    histogram: Vec<u32>,
    reflected: Option<u32>,
    /// STAMP only; empty where the Window has no direction readings.
    forward_histogram: Vec<u32>,
    reverse_histogram: Vec<u32>,
}

fn name<T: Serialize>(v: &T) -> anyhow::Result<String> {
    match serde_json::to_value(v)? {
        serde_json::Value::String(s) => Ok(s),
        other => anyhow::bail!("not a unit enum: {other}"),
    }
}

/// Both directions' stored Windows in `from..=to`.
async fn history_rows(
    store: &Store,
    a: &str,
    b: &str,
    family: Family,
    from: i64,
    to: i64,
) -> anyhow::Result<Vec<HistoryRow>> {
    store
        .select(
            "SELECT source, toString(protocol) AS protocol,
                    toInt64(toUnixTimestamp(window_start)) AS window_start,
                    sent, answered, histogram, reflected, forward_histogram, reverse_histogram
             FROM windows FINAL
             WHERE family = {family:String}
               AND ((source = {a:String} AND destination = {b:String})
                 OR (source = {b:String} AND destination = {a:String}))
               AND window_start >= toDateTime({from:Int64}, 'UTC')
               AND window_start <= toDateTime({to:Int64}, 'UTC')
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[
                ("family", name(&family)?),
                ("a", a.to_string()),
                ("b", b.to_string()),
                ("from", from.to_string()),
                ("to", to.to_string()),
            ],
        )
        .await
}

/// STAMP lost Pings split into Forward and Reverse counts, keyed by
/// (source, Window start), across `a` and `b` in both directions. Any lost
/// STAMP Ping not counted in either is unattributable or Unknown and is
/// derived by the caller as the remainder of the Window's unanswered Pings.
async fn stamp_loss_directions(
    store: &Store,
    a: &str,
    b: &str,
    family: Family,
    from: i64,
    to: i64,
) -> anyhow::Result<HashMap<(String, i64), (u32, u32)>> {
    #[derive(Deserialize)]
    struct Row {
        source: String,
        window_start: i64,
        forward_lost: u32,
        reverse_lost: u32,
    }
    let rows: Vec<Row> = store
        .select(
            "SELECT source,
                    toInt64(intDiv(toUnixTimestamp64Milli(sent_at), 60000) * 60) AS window_start,
                    toUInt32(countIf(direction = 'forward')) AS forward_lost,
                    toUInt32(countIf(direction = 'reverse')) AS reverse_lost
             FROM lost_pings FINAL
             WHERE family = {family:String}
               AND protocol = 'stamp'
               AND ((source = {a:String} AND destination = {b:String})
                 OR (source = {b:String} AND destination = {a:String}))
               AND sent_at >= fromUnixTimestamp64Milli({from_ms:Int64}, 'UTC')
               AND sent_at < fromUnixTimestamp64Milli({to_ms:Int64}, 'UTC')
             GROUP BY source, window_start
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[
                ("family", name(&family)?),
                ("a", a.to_string()),
                ("b", b.to_string()),
                ("from_ms", (from * 1000).to_string()),
                ("to_ms", ((to + WINDOW_SECS) * 1000).to_string()),
            ],
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| ((r.source, r.window_start), (r.forward_lost, r.reverse_lost)))
        .collect())
}

/// (source, Window start) of every Window this Controller has from `a`
/// and `b` in `from..=to`.
async fn received(
    store: &Store,
    a: &str,
    b: &str,
    from: i64,
    to: i64,
) -> anyhow::Result<HashSet<(String, i64)>> {
    #[derive(Deserialize)]
    struct Row {
        source: String,
        window_start: i64,
    }
    let rows: Vec<Row> = store
        .select(
            "SELECT source, toInt64(toUnixTimestamp(window_start)) AS window_start
             FROM received_windows FINAL
             WHERE source IN ({a:String}, {b:String})
               AND window_start >= toDateTime({from:Int64}, 'UTC')
               AND window_start <= toDateTime({to:Int64}, 'UTC')
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[
                ("a", a.to_string()),
                ("b", b.to_string()),
                ("from", from.to_string()),
                ("to", to.to_string()),
            ],
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.source, r.window_start))
        .collect())
}

/// The lost Pings of `a` → `b` in one Mesh sent in the Windows `from..=to`.
async fn lost_pings(
    store: &Store,
    a: &str,
    b: &str,
    family: Family,
    from: i64,
    to: i64,
) -> anyhow::Result<LostPings> {
    #[derive(Deserialize)]
    struct Row {
        at_ms: i64,
        protocol: Protocol,
        source_port: Option<u16>,
        cause: String,
        direction: String,
        total: u64,
    }
    let rows: Vec<Row> = store
        .select(
            "SELECT toInt64(toUnixTimestamp64Milli(sent_at)) AS at_ms,
                    toString(protocol) AS protocol, source_port, toString(cause) AS cause,
                    toString(direction) AS direction,
                    count() OVER () AS total
             FROM lost_pings FINAL
             WHERE family = {family:String}
               AND source = {a:String} AND destination = {b:String}
               AND sent_at >= fromUnixTimestamp64Milli({from_ms:Int64}, 'UTC')
               AND sent_at < fromUnixTimestamp64Milli({to_ms:Int64}, 'UTC')
             ORDER BY sent_at DESC, protocol
             LIMIT {limit:UInt32}
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[
                ("family", name(&family)?),
                ("a", a.to_string()),
                ("b", b.to_string()),
                ("from_ms", (from * 1000).to_string()),
                ("to_ms", ((to + WINDOW_SECS) * 1000).to_string()),
                ("limit", RECENT_LOST_PINGS.to_string()),
            ],
        )
        .await?;
    let total = rows.first().map_or(0, |r| r.total);
    let summary = if total == 0 {
        Vec::new()
    } else {
        #[derive(Deserialize)]
        struct SummaryRow {
            protocol: Protocol,
            lost: u64,
            ports: u64,
            forward: u64,
            reverse: u64,
            unknown: u64,
            counted: u64,
        }
        let agg: Vec<SummaryRow> = store
            .select(
                "SELECT toString(protocol) AS protocol,
                        count() AS lost,
                        uniqExactIf(source_port, isNotNull(source_port)) AS ports,
                        countIf(direction = 'forward') AS forward,
                        countIf(direction = 'reverse') AS reverse,
                        countIf(direction != '' AND direction != 'forward' AND direction != 'reverse') AS unknown,
                        countIf(direction != '') AS counted
                 FROM lost_pings FINAL
                 WHERE family = {family:String}
                   AND source = {a:String} AND destination = {b:String}
                   AND sent_at >= fromUnixTimestamp64Milli({from_ms:Int64}, 'UTC')
                   AND sent_at < fromUnixTimestamp64Milli({to_ms:Int64}, 'UTC')
                 GROUP BY protocol
                 SETTINGS output_format_json_quote_64bit_integers = 0",
                &[
                    ("family", name(&family)?),
                    ("a", a.to_string()),
                    ("b", b.to_string()),
                    ("from_ms", (from * 1000).to_string()),
                    ("to_ms", ((to + WINDOW_SECS) * 1000).to_string()),
                ],
            )
            .await?;
        let mut agg = agg;
        agg.sort_by_key(|r| {
            PROTOCOLS
                .iter()
                .position(|p| *p == r.protocol)
                .unwrap_or(usize::MAX)
        });
        agg.into_iter()
            .map(|r| ProtocolLosses {
                protocol: r.protocol,
                lost: r.lost as usize,
                ports: r.ports as usize,
                directions: (r.counted > 0).then_some(Directions {
                    forward: r.forward as usize,
                    reverse: r.reverse as usize,
                    unknown: r.unknown as usize,
                }),
            })
            .collect()
    };
    Ok(LostPings {
        total,
        recent: rows
            .into_iter()
            .map(|r| RecentLostPing {
                at_ms: r.at_ms,
                protocol: r.protocol,
                src_port: r.source_port,
                cause: (!r.cause.is_empty()).then_some(r.cause),
                direction: (!r.direction.is_empty()).then_some(r.direction),
            })
            .collect(),
        summary,
    })
}

/// Lost Pings summed up per protocol over the whole selected span. Counted
/// in ClickHouse over every matching `lost_pings` row, not from `recent`
/// (which is capped at [`RECENT_LOST_PINGS`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ProtocolLosses {
    pub protocol: Protocol,
    /// How many were lost.
    pub lost: usize,
    /// Over how many distinct source ports (ICMP: echo identifiers).
    pub ports: usize,
    /// How many went missing Forward, Reverse, and told-but-unknown: the
    /// summary beside the Ping by Ping direction, for the one protocol
    /// that can tell. `None` where no record carries a direction at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directions: Option<Directions>,
}

/// Lost Pings counted by the direction they went missing in.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Directions {
    pub forward: usize,
    pub reverse: usize,
    /// Asked and not answerable: the last Ping of a Window, or one inside
    /// a run of losses the count cannot name (ADR-0013). Never a guess.
    pub unknown: usize,
}
