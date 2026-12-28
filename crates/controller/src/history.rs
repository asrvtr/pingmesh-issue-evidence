//! History: hourly rollups of the one-minute Windows, and the Baseline read
//! through them.
//!
//! ```sql
//! CREATE TABLE windows_hourly (
//!     source       LowCardinality(String),
//!     destination  LowCardinality(String),
//!     family       Enum8('ipv4' = 4, 'ipv6' = 6),
//!     protocol     Enum8('tcp' = 1, 'icmp' = 2, 'payload' = 3, 'stamp' = 4),
//!     hour_start   DateTime('UTC'),
//!     windows      UInt32,          -- one-minute Windows merged into the row
//!     sent         UInt64,
//!     answered     UInt64,
//!     histogram    Array(UInt64),   -- the Windows' histograms, summed bucket by bucket
//!     forward_histogram Array(UInt64),  -- STAMP: the same for the Forward delay (ticket 29)
//!     reverse_histogram Array(UInt64),  -- STAMP: and for the Reverse delay
//!     rolled_at    DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
//! ) ENGINE = ReplacingMergeTree(rolled_at)
//! PARTITION BY toYYYYMM(hour_start)
//! ORDER BY (family, protocol, source, destination, hour_start)
//! TTL hour_start + INTERVAL 2 YEAR;
//!
//! CREATE TABLE rollup_progress (     -- one live row
//!     rolled_through Int64,          -- every hour before this is rolled up
//!     updated_at     DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
//! ) ENGINE = ReplacingMergeTree(updated_at)
//! ORDER BY tuple();
//! ```
//!
//! Retention (spec, "Storage"): one-minute `windows` (and `received_windows`)
//! are kept 90 days, `windows_hourly` 2 years. The `lost_pings` and `probe_health`
//! tables keep 90 days too.
//!
//! **Rolling up.** A row of `windows_hourly` is always the merge of the
//! one-minute rows (`windows FINAL`) of its Pair, Mesh, protocol and hour:
//! - At the end of each collection round, every hour that has ended by the
//!   Clock (its last Window is no later than the current Window) and is not
//!   yet rolled up is rolled up, and `rolled_through` moves past it. Hours
//!   with no data are skipped; one round rolls up at most
//!   [`MAX_HOURS_PER_ROUND`] hours, so a long backlog is spread out.
//! - Windows that arrive for an hour already rolled up (a gap fill after an
//!   outage) have that source's hours rolled up again as soon as they are
//!   stored, before the Probe's cursor moves. Hours within a day of the
//!   90-day expiry are left alone, so a partly expired hour never
//!   overwrites a complete rollup.
//!
//! A rollup is rewritten whole (the table keeps the latest row per key), so
//! rolling an hour up again is always safe.
//!
//! **One-way delay.** A STAMP row's two direction histograms are merged
//! the same way, bucket by bucket, because they are in the round-trip
//! histogram's own encoding: the hour's Forward p50 is the p50 of the
//! minutes' merged readings and not an average of their p50s. A minute
//! with no direction readings (another protocol, or an Agent that predates
//! them) contributes nothing to its hour's sum, and an hour with none
//! holds empty arrays. [`merged_one_way`] reads them through the rollups
//! for the Pair page's Baselines, as [`merged_histograms`] does the
//! round-trip one.
//!
//! **Baseline.** [`merged_histograms`] merges the hours of a
//! [`BaselineSpan`] that are wholly inside it and already rolled up from
//! `windows_hourly`, and the rest (the partial hours at either edge, and
//! hours not yet rolled up) from the one-minute `windows`. Merging is a
//! bucket-by-bucket sum, so the result is the same as merging only
//! one-minute rows, at a sixtieth of the rows for a 7-day Baseline.
//! (Between storing a late Window and rolling its hour up again, a
//! Baseline can briefly miss that Window.)

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, Mutex};

use anyhow::Context;
use pingmesh_export::{Family, Protocol, WINDOW_SECS, Window};
use serde::{Deserialize, Serialize};

use crate::Controller;
use crate::state::BaselineSpan;
use crate::store::{MergedOneWay, MergedPair, PairPings, Store, protocol_enum};
use crate::timeline::{PairId, quote};

const HOUR: i64 = 3600;
const DAY: i64 = 86_400;

/// The most hours one round rolls up: a whole default Baseline (7 days).
pub const MAX_HOURS_PER_ROUND: i64 = 7 * 24;

/// One-minute rows expire after 90 days; hours older than this are not
/// rolled up again, as some of their minutes may be gone.
const REROLL_LIMIT_SECS: i64 = 89 * DAY;

const SCHEMA: &[&str] = &[
    concat!(
        "CREATE TABLE IF NOT EXISTS windows_hourly (
        source       LowCardinality(String),
        destination  LowCardinality(String),
        family       Enum8('ipv4' = 4, 'ipv6' = 6),
        protocol     ",
        protocol_enum!(),
        ",
        hour_start   DateTime('UTC'),
        windows      UInt32,
        sent         UInt64,
        answered     UInt64,
        histogram    Array(UInt64),
        forward_histogram Array(UInt64),
        reverse_histogram Array(UInt64),
        rolled_at    DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
    ) ENGINE = ReplacingMergeTree(rolled_at)
    PARTITION BY toYYYYMM(hour_start)
    ORDER BY (family, protocol, source, destination, hour_start)
    TTL hour_start + INTERVAL 2 YEAR"
    ),
    "CREATE TABLE IF NOT EXISTS rollup_progress (
        rolled_through Int64,
        updated_at     DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
    ) ENGINE = ReplacingMergeTree(updated_at)
    ORDER BY tuple()",
];

/// Creates the tables if they are missing.
pub(crate) async fn prepare(store: &Store) -> anyhow::Result<()> {
    for ddl in SCHEMA {
        store.run_ddl(ddl, &[], None, true).await?;
    }
    store.extend_protocol_enum("windows_hourly").await?;
    // Rollups made before the one-way delay histograms existed get the
    // columns, empty; an hour rolled up again is rewritten whole.
    for column in ["forward_histogram", "reverse_histogram"] {
        store
            .run_ddl(
                &format!(
                    "ALTER TABLE windows_hourly ADD COLUMN IF NOT EXISTS {column} Array(UInt64)"
                ),
                &[],
                None,
                true,
            )
            .await?;
    }
    store
        .partition_by_time("windows_hourly", SCHEMA[0], "toYYYYMM(hour_start)")
        .await?;
    Ok(())
}

pub(crate) fn hour_of(t: i64) -> i64 {
    t.div_euclid(HOUR) * HOUR
}

/// The serde name of a contract enum, e.g. `Family::Ipv4` → `"ipv4"`.
fn name<T: Serialize>(v: &T) -> anyhow::Result<String> {
    match serde_json::to_value(v)? {
        serde_json::Value::String(s) => Ok(s),
        other => anyhow::bail!("not a unit enum: {other}"),
    }
}

/// Every hour before this one is rolled up; `None` if none is yet.
pub(crate) async fn rolled_through(store: &Store) -> anyhow::Result<Option<i64>> {
    #[derive(Deserialize)]
    struct Row {
        rolled_through: i64,
    }
    let rows: Vec<Row> = store
        .select(
            "SELECT rolled_through FROM rollup_progress FINAL
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[],
        )
        .await?;
    Ok(rows.into_iter().next().map(|r| r.rolled_through))
}

async fn set_rolled_through(store: &Store, hour: i64) -> anyhow::Result<()> {
    store
        .run_write(
            "INSERT INTO rollup_progress (rolled_through) FORMAT JSONEachRow",
            &[],
            Some(serde_json::json!({ "rolled_through": hour }).to_string()),
            true,
        )
        .await?;
    Ok(())
}

/// Rolls up (again) every hour in `[from, to)` (hour-aligned), for every
/// source or only `source`.
async fn roll_up(store: &Store, source: Option<&str>, from: i64, to: i64) -> anyhow::Result<()> {
    let only_source = if source.is_some() {
        "AND source = {source:String}"
    } else {
        ""
    };
    store
        .run_write(
            &format!(
                "INSERT INTO windows_hourly
                     (source, destination, family, protocol, hour_start, windows, sent, answered, histogram,
                      forward_histogram, reverse_histogram)
                 SELECT source, destination, family, protocol, toStartOfHour(window_start) AS hour,
                        count(), sum(sent), sum(answered), sumForEach(histogram),
                        sumForEach(forward_histogram), sumForEach(reverse_histogram)
                 FROM windows FINAL
                 WHERE window_start >= toDateTime({{from:Int64}}, 'UTC')
                   AND window_start < toDateTime({{to:Int64}}, 'UTC') {only_source}
                 GROUP BY source, destination, family, protocol, hour
                 SETTINGS max_block_size = {block}",
                block = crate::store::HISTOGRAM_BLOCK_ROWS,
            ),
            &[
                ("from", from.to_string()),
                ("to", to.to_string()),
                ("source", source.unwrap_or_default().to_string()),
            ],
            None,
            true,
        )
        .await?;
    Ok(())
}

impl Controller {
    /// After a pull from `source` stored `windows`: rolls up again the
    /// source's hours that were already rolled up (late Windows).
    pub(crate) async fn roll_up_late_windows(
        &self,
        source: &str,
        windows: &[Window],
    ) -> anyhow::Result<()> {
        let store = &self.inner.store;
        let Some(first) = windows.iter().map(|w| hour_of(w.start)).min() else {
            return Ok(());
        };
        let Some(rolled) = rolled_through(store).await? else {
            return Ok(());
        };
        let last = windows
            .iter()
            .map(|w| hour_of(w.start))
            .max()
            .unwrap_or(first);
        let oldest = hour_of(self.inner.clock.now() - REROLL_LIMIT_SECS) + HOUR;
        let from = first.max(oldest);
        let to = (last + HOUR).min(rolled);
        if from < to {
            roll_up(store, Some(source), from, to).await?;
        }
        Ok(())
    }

    /// Rolls up the hours that have ended since the last round (at most
    /// [`MAX_HOURS_PER_ROUND`] of them, skipping hours with no data).
    /// Returns whether any `windows_hourly` row was written, so the caller
    /// can invalidate cached Baselines.
    pub(crate) async fn roll_up_hours(&self) -> anyhow::Result<bool> {
        let store = &self.inner.store;
        // Hours whose last Window is no later than the current one.
        let ended = hour_of(self.current_window() + WINDOW_SECS);
        let rolled = rolled_through(store).await?;
        if rolled.is_some_and(|r| r >= ended) {
            return Ok(false);
        }
        #[derive(Deserialize)]
        struct First {
            first: i64,
            n: u64,
        }
        let first: Vec<First> = store
            .select(
                "SELECT toInt64(toUnixTimestamp(min(window_start))) AS first, count() AS n
                 FROM windows
                 WHERE window_start >= toDateTime({from:Int64}, 'UTC')
                   AND window_start < toDateTime({to:Int64}, 'UTC')
                 SETTINGS output_format_json_quote_64bit_integers = 0",
                &[
                    ("from", rolled.unwrap_or(0).max(0).to_string()),
                    ("to", ended.to_string()),
                ],
            )
            .await?;
        let (through, wrote) = match first.first().filter(|f| f.n > 0) {
            None => (ended, false),
            Some(f) => {
                let from = hour_of(f.first);
                let to = ended.min(from + MAX_HOURS_PER_ROUND * HOUR);
                roll_up(store, None, from, to).await?;
                (to, true)
            }
        };
        set_rolled_through(store, through).await?;
        Ok(wrote)
    }
}

/// Each Pair's one-way delay histograms of one Mesh and protocol, merged
/// over the Windows starting in `span`, exactly as [`merged_histograms`]
/// merges the round-trip one: whole hours that are rolled up from
/// `windows_hourly`, the rest from `windows`, with the same result as the
/// one-minute rows alone. Pairs with no direction reading in the span are
/// left out. `only` narrows to those Pairs, as [`merged_histograms`] does.
pub(crate) async fn merged_one_way(
    store: &Store,
    family: Family,
    protocol: Protocol,
    span: &BaselineSpan,
    only: Option<&[PairId]>,
) -> anyhow::Result<Vec<MergedOneWay>> {
    let (from, to) = (span.0.start, span.0.end);
    let hours_from = hour_of(from + HOUR - 1);
    let hours_to = match rolled_through(store).await? {
        Some(rolled) => hour_of(to).min(rolled),
        None => hours_from,
    };
    if hours_from >= hours_to {
        return store.merged_one_way(family, protocol, span, only).await;
    }
    let (clause, tuples) = pair_filter(only);
    store
        .select(
            &format!(
                "SELECT source, destination,
                        sumForEach(forward_histogram) AS forward_histogram,
                        sumForEach(reverse_histogram) AS reverse_histogram FROM (
                     SELECT source, destination, forward_histogram, reverse_histogram
                     FROM windows_hourly FINAL
                     WHERE family = {{family:String}} AND protocol = {{protocol:String}}
                       AND hour_start >= toDateTime({{hours_from:Int64}}, 'UTC')
                       AND hour_start < toDateTime({{hours_to:Int64}}, 'UTC')
                       AND length(forward_histogram) > 0 {clause}
                     UNION ALL
                     SELECT source, destination,
                            CAST(forward_histogram AS Array(UInt64)) AS forward_histogram,
                            CAST(reverse_histogram AS Array(UInt64)) AS reverse_histogram
                     FROM windows FINAL
                     WHERE family = {{family:String}} AND protocol = {{protocol:String}}
                       AND ((window_start >= toDateTime({{from:Int64}}, 'UTC')
                             AND window_start < toDateTime({{hours_from:Int64}}, 'UTC'))
                         OR (window_start >= toDateTime({{hours_to:Int64}}, 'UTC')
                             AND window_start < toDateTime({{to:Int64}}, 'UTC')))
                       AND length(forward_histogram) > 0 {clause}
                 )
                 GROUP BY source, destination
                 SETTINGS output_format_json_quote_64bit_integers = 0,
                          max_block_size = {block}",
                block = crate::store::HISTOGRAM_BLOCK_ROWS,
            ),
            &[
                ("family", name(&family)?),
                ("protocol", name(&protocol)?),
                ("from", from.to_string()),
                ("to", to.to_string()),
                ("hours_from", hours_from.to_string()),
                ("hours_to", hours_to.to_string()),
                ("only", tuples),
            ],
        )
        .await
}

/// Each Pair's histograms of one Mesh and protocol, merged over the Windows
/// starting in `span`: whole hours that are rolled up from
/// `windows_hourly`, the rest from `windows`. The same result as merging
/// the one-minute rows alone. Pairs with no answered Pings are left out.
///
/// `only` merges those Pairs alone. A Baseline is seven days of
/// histograms, so a caller that wants a handful of Pairs' Baselines —
/// [`crate::Controller::span_states`] judging the Pairs of a Problem or of
/// the day's Episodes, the Pair page reading one Pair — would otherwise
/// have the server merge the whole Mesh's and throw nearly all of it away.
/// `None` merges every Pair, which is what the Matrix wants.
///
/// `threads` lets the wide/day-read callers bound ClickHouse's reading
/// threads to one while the small interactive reads keep the default, see
/// [`crate::store::ReadThreads`].
pub(crate) async fn merged_histograms(
    store: &Store,
    family: Family,
    protocol: Protocol,
    span: &BaselineSpan,
    only: Option<&[PairId]>,
    threads: crate::store::ReadThreads,
) -> anyhow::Result<Vec<MergedPair>> {
    let (from, to) = (span.0.start, span.0.end);
    let hours_from = hour_of(from + HOUR - 1);
    let hours_to = match rolled_through(store).await? {
        Some(rolled) => hour_of(to).min(rolled),
        None => hours_from,
    };
    if hours_from >= hours_to {
        return store
            .merged_histograms(family, protocol, span, only, threads)
            .await;
    }
    if only.is_none() {
        return merged_whole_mesh(store, family, protocol, span, hours_from..hours_to, threads)
            .await;
    }
    // A day read's second pass asks for the trailing Baseline of most or all
    // of the Mesh. Reading the whole Mesh through the stamp-checked
    // HourlyMerges cache and keeping the requested Pairs produces exactly
    // the same histograms as the restricted union query, and reuses the
    // rolled-up hours across reads in the same hour instead of merging them
    // again. A small Pair set (a Problem's 60-Window span, one Pair's page,
    // member hydration) still uses the restricted query so it reads only
    // those Pairs.
    const WHOLE_MERGE_MIN_PAIRS: usize = 64;
    if let Some(pairs) = only
        && pairs.len() >= WHOLE_MERGE_MIN_PAIRS
    {
        let wanted: std::collections::HashSet<(&str, &str)> =
            pairs.iter().map(|(s, d)| (s.as_str(), d.as_str())).collect();
        let all =
            merged_whole_mesh(store, family, protocol, span, hours_from..hours_to, threads)
                .await?;
        return Ok(all
            .into_iter()
            .filter(|p| wanted.contains(&(p.source.as_str(), p.destination.as_str())))
            .collect());
    }
    let (clause, tuples) = pair_filter(only);
    store
        .select(
            &format!(
                "SELECT source, destination, sumForEach(histogram) AS histogram FROM (
                     SELECT source, destination, histogram FROM windows_hourly FINAL
                     WHERE family = {{family:String}} AND protocol = {{protocol:String}}
                       AND hour_start >= toDateTime({{hours_from:Int64}}, 'UTC')
                       AND hour_start < toDateTime({{hours_to:Int64}}, 'UTC')
                       AND answered > 0 {clause}
                     UNION ALL
                     SELECT source, destination, CAST(histogram AS Array(UInt64)) AS histogram
                     FROM windows FINAL
                     WHERE family = {{family:String}} AND protocol = {{protocol:String}}
                       AND ((window_start >= toDateTime({{from:Int64}}, 'UTC')
                             AND window_start < toDateTime({{hours_from:Int64}}, 'UTC'))
                         OR (window_start >= toDateTime({{hours_to:Int64}}, 'UTC')
                             AND window_start < toDateTime({{to:Int64}}, 'UTC')))
                       AND answered > 0 {clause}
                 )
                 GROUP BY source, destination
                 SETTINGS output_format_json_quote_64bit_integers = 0,
                          max_block_size = {block}{threads}",
                block = crate::store::HISTOGRAM_BLOCK_ROWS,
                threads = threads.setting(),
            ),
            &[
                ("family", name(&family)?),
                ("protocol", name(&protocol)?),
                ("from", from.to_string()),
                ("to", to.to_string()),
                ("hours_from", hours_from.to_string()),
                ("hours_to", hours_to.to_string()),
                ("only", tuples),
            ],
        )
        .await
}

/// [`merged_histograms`] for every Pair of the Mesh: the rolled-up `hours`
/// through [`HourlyMerges`], plus the edge minutes of `span` read each time.
///
/// Every Window of every Mesh and protocol is judged once a minute against
/// seven days that differ from the last minute's only at their edges, and
/// the rolled-up hours are most of the work of merging them.
async fn merged_whole_mesh(
    store: &Store,
    family: Family,
    protocol: Protocol,
    span: &BaselineSpan,
    hours: Range<i64>,
    threads: crate::store::ReadThreads,
) -> anyhow::Result<Vec<MergedPair>> {
    let hourly = hourly_merge(store, family, protocol, &hours, threads).await?;
    let edges: Vec<MergedPair> = store
        .select(
            &format!(
                "SELECT source, destination,
                        sumForEach(CAST(histogram AS Array(UInt64))) AS histogram
                 FROM windows FINAL
                 WHERE family = {{family:String}} AND protocol = {{protocol:String}}
                   AND ((window_start >= toDateTime({{from:Int64}}, 'UTC')
                         AND window_start < toDateTime({{hours_from:Int64}}, 'UTC'))
                     OR (window_start >= toDateTime({{hours_to:Int64}}, 'UTC')
                         AND window_start < toDateTime({{to:Int64}}, 'UTC')))
                   AND answered > 0
                 GROUP BY source, destination
                 SETTINGS output_format_json_quote_64bit_integers = 0,
                          max_block_size = {block}{threads}",
                block = crate::store::HISTOGRAM_BLOCK_ROWS,
                threads = threads.setting(),
            ),
            &[
                ("family", name(&family)?),
                ("protocol", name(&protocol)?),
                ("from", span.0.start.to_string()),
                ("to", span.0.end.to_string()),
                ("hours_from", hours.start.to_string()),
                ("hours_to", hours.end.to_string()),
            ],
        )
        .await?;
    let mut merged: HashMap<PairId, Vec<u64>> = edges
        .into_iter()
        .map(|p| ((p.source, p.destination), p.histogram))
        .collect();
    for (pair, counts) in hourly.iter() {
        let histogram = merged.entry(pair.clone()).or_default();
        for (bucket, count) in counts {
            let bucket = *bucket as usize;
            if histogram.len() <= bucket {
                histogram.resize(pingmesh_export::BUCKETS.max(bucket + 1), 0);
            }
            histogram[bucket] += count;
        }
    }
    Ok(merged
        .into_iter()
        .map(|((source, destination), histogram)| MergedPair {
            source,
            destination,
            histogram,
        })
        .collect())
}

/// Each Pair's non-zero (bucket, count)s merged over a range of hours. A
/// Baseline fills a few dozen of the [`pingmesh_export::BUCKETS`] buckets.
type HourlyMerge = Vec<(PairId, Vec<(u32, u64)>)>;

/// What `windows_hourly` held for a range of hours: its row count and newest
/// `rolled_at`. Rolling an hour up again always inserts rows, so an answer
/// read at one stamp is good for as long as the stamp is the same.
#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
struct HourlyStamp {
    n: u64,
    newest: i64,
}

type HourlyKey = (Family, Protocol, Range<i64>);

/// The last [`HourlyMerges::MAX`] merges of rolled-up hours, most recently
/// used last. Each is checked against `windows_hourly` itself every time it
/// is used, not invalidated by the writer: a late Window's hour can be
/// rolled up again by another process (`upgrade-agents` collects too).
#[derive(Default)]
pub(crate) struct HourlyMerges(Mutex<Vec<(HourlyKey, HourlyStamp, Arc<HourlyMerge>)>>);

impl HourlyMerges {
    /// The three rolled-up Baseline spans a Mesh and protocol reads in a day
    /// view (the shown Window's Matrix Baseline, the first pass's eight-day
    /// `U`, and the second pass's trailing seven days) across all eight
    /// family/protocol combinations: 8 × 3 = 24 entries. Each entry is a
    /// sparse non-zero-bucket merge, not dense histograms; the unit test below
    /// measures a production-width entry (`history::tests`) and asserts the
    /// full 24 well under 16 MiB. Evicting an entry only costs one more
    /// merge, never correctness or an unbounded read, and LRU keeps the
    /// active combinations.
    const MAX: usize = 24;

    fn get(&self, key: &HourlyKey, stamp: HourlyStamp) -> Option<Arc<HourlyMerge>> {
        let mut entries = self.0.lock().unwrap();
        let at = entries.iter().position(|(k, s, _)| k == key && *s == stamp)?;
        let entry = entries.remove(at);
        let merge = Arc::clone(&entry.2);
        entries.push(entry);
        Some(merge)
    }

    fn put(&self, key: HourlyKey, stamp: HourlyStamp, merge: Arc<HourlyMerge>) {
        let mut entries = self.0.lock().unwrap();
        entries.retain(|(k, _, _)| *k != key);
        if entries.len() >= Self::MAX {
            entries.remove(0);
        }
        entries.push((key, stamp, merge));
    }
}

async fn hourly_merge(
    store: &Store,
    family: Family,
    protocol: Protocol,
    hours: &Range<i64>,
    threads: crate::store::ReadThreads,
) -> anyhow::Result<Arc<HourlyMerge>> {
    let params = [
        ("family", name(&family)?),
        ("protocol", name(&protocol)?),
        ("hours_from", hours.start.to_string()),
        ("hours_to", hours.end.to_string()),
    ];
    // Read before the merge: a roll-up that lands between the two leaves an
    // old stamp on a newer answer, which only costs one more merge.
    let stamp: Vec<HourlyStamp> = store
        .select(
            "SELECT count() AS n, toInt64(toUnixTimestamp64Nano(max(rolled_at))) AS newest
             FROM windows_hourly
             WHERE family = {family:String} AND protocol = {protocol:String}
               AND hour_start >= toDateTime({hours_from:Int64}, 'UTC')
               AND hour_start < toDateTime({hours_to:Int64}, 'UTC')
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &params,
        )
        .await?;
    let stamp = *stamp
        .first()
        .context("ClickHouse answered an aggregate with no row")?;
    let key = (family, protocol, hours.clone());
    if let Some(hit) = store.hourly_merges.get(&key, stamp) {
        return Ok(hit);
    }
    let rows: Vec<MergedPair> = store
        .select(
            &format!(
                "SELECT source, destination, sumForEach(histogram) AS histogram
                 FROM windows_hourly FINAL
                 WHERE family = {{family:String}} AND protocol = {{protocol:String}}
                   AND hour_start >= toDateTime({{hours_from:Int64}}, 'UTC')
                   AND hour_start < toDateTime({{hours_to:Int64}}, 'UTC')
                   AND answered > 0
                 GROUP BY source, destination
                 SETTINGS output_format_json_quote_64bit_integers = 0,
                          max_block_size = {block}{threads}",
                block = crate::store::HISTOGRAM_BLOCK_ROWS,
                threads = threads.setting(),
            ),
            &params,
        )
        .await?;
    let merge: Arc<HourlyMerge> = Arc::new(
        rows.into_iter()
            .map(|p| {
                let counts = (0u32..)
                    .zip(p.histogram)
                    .filter(|(_, count)| *count > 0)
                    .collect();
                ((p.source, p.destination), counts)
            })
            .collect(),
    );
    store.hourly_merges.put(key, stamp, Arc::clone(&merge));
    Ok(merge)
}

/// The `WHERE` clause that keeps `only`'s Pairs (empty for `None`, which
/// keeps every Pair), and the `only` parameter it reads them from.
pub(crate) fn pair_filter(only: Option<&[PairId]>) -> (&'static str, String) {
    match only {
        None => ("", "[]".to_string()),
        Some(pairs) => (
            "AND (source, destination) IN {only:Array(Tuple(String, String))}",
            format!(
                "[{}]",
                pairs
                    .iter()
                    .map(|(s, d)| format!("({},{})", quote(s), quote(d)))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        ),
    }
}

/// Each Pair's answered Pings of one Mesh and protocol over the Windows
/// starting in `span`, read exactly as [`merged_histograms`] reads them —
/// whole rolled-up hours from `windows_hourly`, the rest from `windows` —
/// but counted rather than merged.
///
/// A Window's histogram counts sum to its `answered` ([`pingmesh_export::check_sparse`],
/// which every stored Window passes), and a rollup's `answered` is the sum
/// of its Windows', so this is the total of the histogram
/// [`merged_histograms`] would return, over the same rows. Reading it this
/// way leaves the histogram column, which is `BUCKETS` counts a row,
/// unread: a caller that only wants how many Pings a Baseline holds does
/// not have to merge them to find out.
pub(crate) async fn merged_ping_counts(
    store: &Store,
    family: Family,
    protocol: Protocol,
    span: &BaselineSpan,
) -> anyhow::Result<Vec<PairPings>> {
    let (from, to) = (span.0.start, span.0.end);
    let hours_from = hour_of(from + HOUR - 1);
    let hours_to = match rolled_through(store).await? {
        Some(rolled) => hour_of(to).min(rolled),
        None => hours_from,
    };
    if hours_from >= hours_to {
        return store.ping_counts(family, protocol, span).await;
    }
    store
        .select(
            "SELECT source, destination, sum(answered) AS pings FROM (
                 SELECT source, destination, answered FROM windows_hourly FINAL
                 WHERE family = {family:String} AND protocol = {protocol:String}
                   AND hour_start >= toDateTime({hours_from:Int64}, 'UTC')
                   AND hour_start < toDateTime({hours_to:Int64}, 'UTC')
                   AND answered > 0
                 UNION ALL
                 SELECT source, destination, toUInt64(answered) AS answered
                 FROM windows FINAL
                 WHERE family = {family:String} AND protocol = {protocol:String}
                   AND ((window_start >= toDateTime({from:Int64}, 'UTC')
                         AND window_start < toDateTime({hours_from:Int64}, 'UTC'))
                     OR (window_start >= toDateTime({hours_to:Int64}, 'UTC')
                         AND window_start < toDateTime({to:Int64}, 'UTC')))
                   AND answered > 0
             )
             GROUP BY source, destination
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[
                ("family", name(&family)?),
                ("protocol", name(&protocol)?),
                ("from", from.to_string()),
                ("to", to.to_string()),
                ("hours_from", hours_from.to_string()),
                ("hours_to", hours_to.to_string()),
            ],
        )
        .await
}


#[cfg(test)]
mod tests {
    use super::*;

    fn key(family: Family, protocol: Protocol, from: i64, to: i64) -> HourlyKey {
        (family, protocol, from..to)
    }

    fn stamp(n: u64, newest: i64) -> HourlyStamp {
        HourlyStamp { n, newest }
    }

    fn entry(pairs: usize, buckets: usize) -> Arc<HourlyMerge> {
        Arc::new(
            (0..pairs)
                .map(|p| {
                    (
                        (format!("s{p}"), format!("d{p}")),
                        (0..buckets as u32).map(|b| (b, u64::from(b) + 1)).collect(),
                    )
                })
                .collect(),
        )
    }

    fn heap_bytes(entry: &HourlyMerge) -> usize {
        let vec = entry.capacity() * std::mem::size_of::<(PairId, Vec<(u32, u64)>)>();
        entry
            .iter()
            .map(|((s, d), counts)| {
                s.capacity()
                    + d.capacity()
                    + counts.capacity() * std::mem::size_of::<(u32, u64)>()
            })
            .sum::<usize>()
            + vec
    }

    #[test]
    fn hourly_merges_are_stamp_checked_and_lru_bounded() {
        let cache = HourlyMerges::default();
        let k = key(Family::Ipv4, Protocol::Tcp, 0, 100);
        assert!(cache.get(&k, stamp(1, 2)).is_none());
        cache.put(k.clone(), stamp(1, 2), entry(2, 4));
        assert!(cache.get(&k, stamp(1, 2)).is_some());
        // A changed stamp (a late roll-up) is a miss; the same key is
        // replaced with the newer answer, keeping one entry.
        assert!(cache.get(&k, stamp(2, 2)).is_none());
        cache.put(k.clone(), stamp(2, 2), entry(3, 4));
        assert!(cache.get(&k, stamp(2, 2)).is_some());
        assert_eq!(cache.0.lock().unwrap().len(), 1);

        // Fill past MAX: the cache never holds more than MAX entries, and
        // the oldest unused key is evicted first.
        for i in 0..HourlyMerges::MAX + 8 {
            let k = key(Family::Ipv4, Protocol::Tcp, i as i64 * 10, i as i64 * 10 + 1);
            cache.put(k, stamp(1, 1), entry(1, 1));
        }
        let entries = cache.0.lock().unwrap();
        assert_eq!(entries.len(), HourlyMerges::MAX);
        // The first inserted key (oldest) is gone; the last inserted remains.
        assert!(!entries.iter().any(|(k, _, _)| *k == key(Family::Ipv4, Protocol::Tcp, 0, 1)));
        assert!(
            entries
                .iter()
                .any(|(k, _, _)| *k == key(Family::Ipv4, Protocol::Tcp, (HourlyMerges::MAX + 7) as i64 * 10, (HourlyMerges::MAX + 7) as i64 * 10 + 1))
        );
    }

    #[test]
    fn hourly_merges_production_width_fits_the_memory_bound() {
        // Production shape: 1,056 Pairs, each with at most a few dozen
        // non-zero Baseline buckets. `MAX` entries (all 8 Mesh/protocol
        // combinations × 3 spans) must fit the 16 MiB budget without ever
        // holding dense 468-bucket histograms.
        let one = entry(1056, 32);
        let per_entry = heap_bytes(&one);
        let total = per_entry * HourlyMerges::MAX;
        assert!(
            total < 16 * 1024 * 1024,
            "HourlyMerges MAX={} production entries hold {} bytes ({:.1} MiB), over 16 MiB",
            HourlyMerges::MAX,
            total,
            total as f64 / 1024.0 / 1024.0
        );
        assert!(
            std::mem::size_of::<HourlyMerge>() > 0 && per_entry > 0,
            "sanity"
        );
    }
}
