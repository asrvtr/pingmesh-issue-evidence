//! The day range's first pass: which Pairs, and which hours of the day,
//! *could* have been bad.
//!
//! The 60-Window strip is told which Pairs to read — the Pairs of the live
//! Problems. Over a day they are not known in advance: a Pair that was
//! Unreachable at 03:00 and is Healthy now leaves no trace in the current
//! Window. Judging every Pair over all 1,440 Windows answers that, but the
//! work is Pairs × Windows.
//!
//! So the day is read in two passes. This module is the first one:
//! [`Controller::pairs_that_could_be_bad`] asks the database a cheap
//! question that no Pair which went bad can answer "no" to, and returns
//! for each surviving Pair the clock hours that can hold a bad Window.
//! [`Controller::span_states_narrowed`] then reads one-minute rows (and
//! the minutes needed for the loss lookback and the sliding Baseline) only
//! for those hours, judging them exactly as the Matrix judges the strip's.
//!
//! **The first pass is a superset, and that is a correctness property.**
//! If it ever drops a Pair or an hour that could be bad, the day range
//! silently loses an outage, which no one would notice. Where a question
//! cannot be answered cheaply and exactly, this pass lets the Pair or hour
//! through. `tests/triage_narrowing.rs` judges whole scripted days both
//! ways and compares the Episodes, including strips.
//!
//! A Pair is let through (`All` hours judged) when a Rebuild can affect
//! its Baseline, when it has a Baseline but no lower bound to screen
//! latency with, or when a screening hour's hourly rollup disagrees with
//! the minute counts. Otherwise its candidate hours are the union of:
//!
//! 1. **Loss/Unreachable:** the exact Window starts where the counts-only
//!    loss question says a Window was Unreachable or lossy as the Matrix
//!    judges loss (over the trailing `loss_windows`, reaching back before
//!    the range).
//! 2. **Latency:** for each Pair, a lower bound on every Baseline of the
//!    range is computed once from the shared days' Ping count and the
//!    merge of the seven days before the range (`U`), read through
//!    `windows_hourly` and the partial edge minutes. A Window is
//!    latency-bad only if its median bucket is at or above the yellow
//!    bound of that lower bound. For a rolled-up full hour whose
//!    `windows`/`sent`/`answered` equal the minute counts and whose
//!    `rolled_at` is not older than the newest minute row, the hourly
//!    histogram says how many answered Pings fall in buckets at or above
//!    that bound: a bad Window needs at least
//!    `floor(min_answered / 2) + 1` of them in the hour, so an hour with
//!    fewer cannot contain a bad Window. Minute histograms are read in the
//!    first pass only for unrolled hours (aggregated by hour).
//! 3. **Fallback hours:** partial boundary hours use the rolled hour's
//!    histogram as a superset; an hour whose hourly rollup disagrees with
//!    the minute counts (including `rolled_at` older than a late Window)
//!    is screened from exact minute aggregates if unrolled, or marked as
//!    a whole candidate hour. Hours with no answered Pings are skipped;
//!    Unreachable is already condition 1.
//! 4. **Stale sources** and Pairs with no Baseline to bound: let through
//!    as before; Stale Windows are quiet in a Pair Episode and a Pair with
//!    no Baseline cannot be latency-Degraded.
//!
//! The bound on the Baseline is the superset argument of the original
//! narrowing: every trailing Baseline span `S` of the range contains the
//! shared span `I` with `|I| = shared_pings` and lies inside
//! `U = [first - 7d, window_start)`. If `S` has at least `shared_pings`
//! Pings, its median rank is at least `ceil(shared_pings/2)`, so its
//! median is at least the `ceil(shared_pings/2)`-th smallest Ping of `U`.
//! The history merge reads `U`'s whole rolled-up hours plus its partial
//! edge minutes with `max_threads = 1` to keep dense-array memory bounded.

use std::collections::{HashMap, HashSet};

use pingmesh_export::{BUCKETS, Family, Protocol, WINDOW_SECS};
use serde::Deserialize;

use crate::Controller;
use crate::matrix::bucket_p50_ms;
use crate::state::BaselineSpan;
use crate::timeline::{PairId, enum_name, quote};
use crate::history::hour_of;

const HOUR: i64 = 3600;

/// Counts and the measured-Window bitmask of one Pair's clock hour in the
/// day range, from the counts-only minute scan.
#[derive(Clone, Copy, Debug, Deserialize)]
pub(crate) struct HourStats {
    pub hour: i64,
    pub windows: u64,
    pub sent: u64,
    pub answered: u64,
    pub min_answered: u64,
    /// Bit `m` is set when the minute Window at offset `m` of the hour was
    /// measured (`sent > 0`). A cleared bit is NoData (`sent == 0` or no
    /// row), which is quiet in an Episode.
    pub measured_mask: u64,
    /// Newest minute row `inserted_at` in the hour (Unix microseconds),
    /// compared with windows_hourly's `rolled_at` to detect a late Window
    /// stored after its hour was rolled up.
    pub max_inserted_us: i64,
}

/// Which Windows of the day range a surviving Pair must have judged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CandidateHours {
    /// Every Window of the range, as the unaugmented narrowing judged.
    All,
    /// Clock-hour starts (Unix seconds, hour-aligned) that may hold a bad
    /// Window. Other Windows are synthesized from receipts and counts.
    Hours(HashSet<i64>),
}

/// The first pass's answer: the surviving Pairs with their candidate
/// hours, and the per-Pair/hour counts the second pass uses to synthesize
/// non-candidate Windows and check hourly consistency.
pub(crate) struct DayCandidates {
    pub hours: HashMap<PairId, CandidateHours>,
    pub stats: HashMap<PairId, HashMap<i64, HourStats>>,
}

impl DayCandidates {
    pub(crate) fn contains_pair(&self, pair: &PairId) -> bool {
        self.hours.contains_key(pair)
    }

    pub(crate) fn hours_of(&self, pair: &PairId) -> Option<&CandidateHours> {
        self.hours.get(pair)
    }
}

#[derive(Deserialize)]
struct HourRow {
    source: String,
    destination: String,
    hour: i64,
    #[serde(rename = "windows_count")]
    windows: u64,
    #[serde(rename = "sent_sum")]
    sent: u64,
    #[serde(rename = "answered_sum")]
    answered: u64,
    min_answered: u64,
    measured_mask: u64,
    max_inserted_us: i64,
}

/// One scalar screening row from ClickHouse: the metadata a screening
/// decision needs, the histogram length and the count of answered Pings in
/// buckets at or above the Pair's threshold (`high`), computed server-side.
/// Moving a dense 468-bucket histogram per Pair-hour to the Controller was
/// ~95 MB a protocol-day at production width; the decision only needs a
/// scalar row.
#[derive(Deserialize)]
struct ScreenRow {
    source: String,
    destination: String,
    start: i64,
    windows: u64,
    sent: u64,
    answered: u64,
    rolled_us: i64,
    tag: u8,
    high: u64,
    hist_len: u64,
}

/// A Window where a Pair was Unreachable or lossy as the Matrix judges loss.
#[derive(Deserialize)]
struct Lossy {
    source: String,
    destination: String,
    window_start: i64,
}

/// How many Windows of the range a source delivered.
#[derive(Deserialize)]
struct Delivered {
    source: String,
    windows: u64,
}

/// A Pair's merged histogram, by Pair.
type Merged = HashMap<PairId, Vec<u64>>;

fn merged(rows: Vec<crate::store::MergedPair>) -> Merged {
    rows.into_iter()
        .map(|p| ((p.source, p.destination), p.histogram))
        .collect()
}

/// The bucket of the `rank`-th fastest Ping of `histogram`, or `None` when
/// it holds fewer than `rank`.
fn bucket_at(histogram: &[u64], rank: u64) -> Option<usize> {
    if rank == 0 {
        return Some(0);
    }
    let mut seen = 0u64;
    histogram.iter().position(|c| {
        seen += *c;
        seen >= rank
    })
}

/// The first bucket whose reported p50 reaches `threshold_ms`, or `None`
/// when even the last bucket's p50 is below it (no Window can be bad).
fn threshold_bucket(threshold_ms: f64) -> Option<usize> {
    (0..BUCKETS).find(|b| bucket_p50_ms(*b) >= threshold_ms)
}

impl Controller {
    /// The Pairs of `pairs` that could have been bad in any of the
    /// `windows` Windows ending with the one at `last_window`, and the
    /// candidate hours for each (see the module doc).
    pub(crate) async fn pairs_that_could_be_bad(
        &self,
        family: Family,
        protocol: Protocol,
        last_window: i64,
        windows: usize,
        pairs: &[PairId],
    ) -> anyhow::Result<DayCandidates> {
        let store = &self.inner.store;
        let thresholds = &self.inner.config.thresholds;
        let first = last_window - (windows as i64 - 1) * WINDOW_SECS;
        let days = i64::from(thresholds.baseline_days) * 86_400;
        // A Window's loss is summed over the trailing `loss_windows`, so
        // Pings lost that far before the range still colour Windows in it.
        let loss_windows = i64::from(thresholds.loss_windows(protocol)).max(1);
        let scan_from = first - (loss_windows - 1) * WINDOW_SECS;
        let mut selected: HashMap<PairId, CandidateHours> = HashMap::new();
        let mut all: HashSet<PairId> = HashSet::new();
        let mut candidates: HashMap<PairId, HashSet<i64>> = HashMap::new();
        // 1. Sources that missed a Window of the range: all their Pairs.
        let mut sources: Vec<String> = pairs.iter().map(|p| p.0.clone()).collect();
        sources.sort();
        sources.dedup();
        let delivered: Vec<Delivered> = store
            .select(
                "SELECT source, count(DISTINCT window_start) AS windows
                 FROM received_windows FINAL
                 WHERE source IN {sources:Array(String)}
                   AND window_start >= toDateTime({first:Int64}, 'UTC')
                   AND window_start <= toDateTime({last:Int64}, 'UTC')
                 GROUP BY source
                 SETTINGS output_format_json_quote_64bit_integers = 0",
                &[
                    (
                        "sources",
                        format!(
                            "[{}]",
                            sources
                                .iter()
                                .map(|s| quote(s))
                                .collect::<Vec<_>>()
                                .join(",")
                        ),
                    ),
                    ("first", first.to_string()),
                    ("last", last_window.to_string()),
                ],
            )
            .await?;
        let delivered: HashMap<String, u64> = delivered
            .into_iter()
            .map(|d| (d.source, d.windows))
            .collect();
        let complete: HashSet<&String> = sources
            .iter()
            .filter(|s| delivered.get(*s).copied().unwrap_or(0) >= windows as u64)
            .collect();
        for pair in pairs {
            if !complete.contains(&pair.0) {
                selected
                    .entry(pair.clone())
                    .or_insert_with(|| CandidateHours::Hours(HashSet::new()));
            }
        }

        // 2. Probes rebuilt in the range or the Baseline's days before it:
        // their Pairs' Baselines are not the ones bounded below here.
        let mut probes: Vec<String> = pairs
            .iter()
            .flat_map(|p| [p.0.clone(), p.1.clone()])
            .collect();
        probes.sort();
        probes.dedup();
        let marks = crate::rebuild::marks(
            store,
            &crate::rebuild::MarkQuery {
                metros: probes,
                from: Some(first - days),
                to: Some(last_window + 1),
            },
        )
        .await?;
        if !marks.is_empty() {
            let rebuilt: HashSet<&str> = marks.iter().map(|m| m.metro.as_str()).collect();
            for pair in pairs {
                if rebuilt.contains(pair.0.as_str()) || rebuilt.contains(pair.1.as_str()) {
                    all.insert(pair.clone());
                }
            }
        }

        // 3. Exact lossy/Unreachable Windows, by counts alone. Return the
        // qualifying Window starts so the second pass can keep to their
        // hours (and the hours of any other bad Window).
        let recent = thresholds.loss_recent_windows_for(protocol);
        let lossy: Vec<Lossy> = store
            .select(
                &format!(
                    "SELECT DISTINCT source, destination,
                            toInt64(toUnixTimestamp(window_start)) AS window_start
                     FROM (
                         SELECT source, destination, window_start, sent, answered,
                                sum(sent) OVER span AS sent_span,
                                sum(sent - least(answered, sent)) OVER span AS lost_span,
                                sum(sent - least(answered, sent)) OVER recent AS recent_lost
                         FROM windows FINAL
                         WHERE family = {{family:String}} AND protocol = {{protocol:String}}
                           AND window_start >= toDateTime({{scan_from:Int64}}, 'UTC')
                           AND window_start <= toDateTime({{last:Int64}}, 'UTC')
                         WINDOW
                           span AS (PARTITION BY source, destination
                                    ORDER BY toUnixTimestamp(window_start)
                                    RANGE BETWEEN {span_secs} PRECEDING AND CURRENT ROW),
                           recent AS (PARTITION BY source, destination
                                      ORDER BY toUnixTimestamp(window_start)
                                      RANGE BETWEEN {recent_secs} PRECEDING AND CURRENT ROW)
                     )
                     WHERE (sent > 0 AND answered = 0)
                        OR (sent_span >= {min_sent}
                            AND lost_span * 100.0 > {{yellow:Float64}} * {{factor:Float64}} * sent_span
                            {recent_clause})
                     SETTINGS output_format_json_quote_64bit_integers = 0",
                    span_secs = (loss_windows - 1) * WINDOW_SECS,
                    recent_secs = (i64::from(recent).max(1) - 1) * WINDOW_SECS,
                    min_sent = thresholds.loss_min_pings_for(protocol),
                    recent_clause = if recent > 0 { "AND recent_lost > 0" } else { "" },
                ),
                &[
                    ("family", enum_name(&family)?),
                    ("protocol", enum_name(&protocol)?),
                    ("scan_from", scan_from.to_string()),
                    ("last", last_window.to_string()),
                    ("yellow", thresholds.yellow_loss_pct.to_string()),
                    ("factor", thresholds.loss_factor_for(protocol).to_string()),
                ],
            )
            .await?;
        for l in lossy {
            let window_start = l.window_start;
            if window_start >= first && window_start <= last_window {
                let pair = (l.source, l.destination);
                selected
                    .entry(pair.clone())
                    .or_insert_with(|| CandidateHours::Hours(HashSet::new()));
                if !all.contains(&pair) {
                    candidates
                        .entry(pair)
                        .or_default()
                        .insert(hour_of(window_start));
                }
            }
        }

        // 4. Minute counts by Pair and hour over the range: no histograms.
        // This gives the per-hour statistics used to screen latency and the
        // measured-window bitmask the second pass synthesizes from.
        let stats_rows: Vec<HourRow> = store
            .select(
                "SELECT source, destination,
                        toInt64(toUnixTimestamp(toStartOfHour(window_start))) AS hour,
                        toUInt64(count()) AS windows_count,
                        toUInt64(sum(sent)) AS sent_sum,
                        toUInt64(sum(answered)) AS answered_sum,
                        toUInt64(minIf(answered, answered > 0)) AS min_answered,
                        groupBitOr(if(sent > 0,
                            bitShiftLeft(toUInt64(1),
                                toUInt8(intDiv(toUInt32(toUnixTimestamp(window_start)), 60) % 60)),
                            toUInt64(0))) AS measured_mask,
                        toInt64(toUnixTimestamp64Micro(max(inserted_at))) AS max_inserted_us
                 FROM windows FINAL
                 WHERE family = {family:String} AND protocol = {protocol:String}
                   AND window_start >= toDateTime({first:Int64}, 'UTC')
                   AND window_start <= toDateTime({last:Int64}, 'UTC')
                 GROUP BY source, destination, hour
                 SETTINGS output_format_json_quote_64bit_integers = 0",
                &[
                    ("family", enum_name(&family)?),
                    ("protocol", enum_name(&protocol)?),
                    ("first", first.to_string()),
                    ("last", last_window.to_string()),
                ],
            )
            .await?;
        let mut stats: HashMap<PairId, HashMap<i64, HourStats>> = HashMap::new();
        for r in stats_rows {
            stats.entry((r.source, r.destination)).or_default().insert(
                r.hour,
                HourStats {
                    hour: r.hour,
                    windows: r.windows,
                    sent: r.sent,
                    answered: r.answered,
                    min_answered: r.min_answered,
                    measured_mask: r.measured_mask,
                    max_inserted_us: r.max_inserted_us,
                },
            );
        }

        // 5. The lower bound on every Baseline of the range: the merge of
        // the whole seven days `U` and the shared span's Ping count. The
        // history merge reads whole rolled-up hours from windows_hourly and
        // only the partial edge minutes from windows; max_threads = 1 in
        // those queries keeps ClickHouse 26.11's dense-array memory
        // bounded.
        let whole_span = BaselineSpan(first - days..last_window);
        let whole = merged(
            crate::history::merged_histograms(
                store,
                family,
                protocol,
                &whole_span,
                None,
                crate::store::ReadThreads::Single,
            )
            .await?,
        );
        let shared_span = BaselineSpan(last_window - days..first);
        let shared: HashMap<PairId, u64> =
            crate::history::merged_ping_counts(store, family, protocol, &shared_span)
                .await?
                .into_iter()
                .map(|p| ((p.source, p.destination), p.pings))
                .collect();

        // Per-Pair yellow threshold bucket. A Pair with no lower bound is
        // let through as All hours; a Pair with no Baseline below and no
        // history below is left to loss/stale only.
        let mut threshold: HashMap<PairId, Option<usize>> = HashMap::new();
        for pair in pairs {
            if all.contains(pair) {
                continue;
            }
            let shared_pings = shared.get(pair).copied().unwrap_or(0);
            if shared_pings == 0 {
                // No shared Pings to bound the Baseline with. If the Pair
                // has any history in the seven days, the old narrowing let
                // it through wholly; keep doing so.
                if whole.contains_key(pair) {
                    all.insert(pair.clone());
                }
                continue;
            }
            let Some(hist) = whole.get(pair) else {
                // No answered Ping in the seven days: no Baseline anywhere
                // in the range, so only loss could have coloured it.
                continue;
            };
            let Some(bound_bucket) = bucket_at(hist, shared_pings.div_ceil(2)) else {
                all.insert(pair.clone());
                continue;
            };
            let bound = bucket_p50_ms(bound_bucket);
            let yellow = bound
                + (bound * thresholds.yellow_latency_pct / 100.0)
                    .max(thresholds.yellow_latency_floor_ms);
            // `None` means even the slowest bucket is below the yellow
            // threshold: no Window can be latency-Degraded.
            threshold.insert(pair.clone(), threshold_bucket(yellow));
        }

        // 6. Screen rolled-up, consistent full hours from windows_hourly's
        // histograms and the unrolled hours from their minute histograms,
        // with the thresholded high-bucket count computed in ClickHouse and
        // returned as scalar rows (not dense histograms streamed to the
        // Controller). A dense histogram per Pair-hour was ~95 MB a
        // protocol-day at production width; the screening decision only
        // needs the metadata, the histogram length and the sum of buckets at
        // or above the Pair's threshold. Pairs with no latency threshold
        // (`None`) are still joined, with a sentinel threshold, so their
        // consistent hours are marked screened and do not become candidates.
        // Any hour we cannot screen (partial, unrolled, inconsistent) is
        // marked as a whole candidate hour after the streams if it has
        // answered Pings.
        let rolled = crate::history::rolled_through(store).await?;
        let h_from = hour_of(first);
        let h_to = hour_of(last_window) + HOUR;
        let mut screened_ok: HashMap<PairId, HashSet<i64>> = HashMap::new();
        if !threshold.is_empty() && h_from < h_to {
            let family_txt = enum_name(&family)?;
            let protocol_txt = enum_name(&protocol)?;
            let last_end = last_window + WINDOW_SECS;
            let rolled_bound = rolled.unwrap_or(i64::MIN / 2);
            let mut threshold_pairs: Vec<(&PairId, u16)> = threshold
                .iter()
                .map(|(pair, thr)| (pair, thr.map_or(u16::MAX, |b| b as u16)))
                .collect();
            threshold_pairs.sort_by(|a, b| a.0.cmp(b.0));
            let mut values = String::from(
                "SELECT * FROM values('source String, destination String, thr UInt16'",
            );
            for (pair, thr) in &threshold_pairs {
                values += &format!(", ({}, {}, {})", quote(&pair.0), quote(&pair.1), thr);
            }
            values += ")";

            let mut screen_row = |row: ScreenRow| -> anyhow::Result<()> {
                let pair = (row.source, row.destination);
                let Some(by_hour) = stats.get(&pair) else {
                    return Ok(());
                };
                let Some(st) = by_hour.get(&row.start) else {
                    return Ok(());
                };
                let histogram_ok = row.hist_len == BUCKETS as u64
                    || (row.hist_len == 0 && row.answered == 0);
                let metadata_equal =
                    row.windows == st.windows && row.sent == st.sent && row.answered == st.answered;
                if row.tag == 1 {
                    // Unrolled hours: minute histograms aggregated by hour.
                    // There is no windows_hourly row and no rolled_at to
                    // compare; only the metadata and histogram shape check.
                    if !metadata_equal || !histogram_ok {
                        return Ok(());
                    }
                } else {
                    let full = row.start >= first && row.start + HOUR <= last_end;
                    let rolled_ok = row.start + HOUR <= rolled_bound;
                    let fresh_rollup = row.rolled_us >= st.max_inserted_us;
                    let consistent =
                        full && rolled_ok && metadata_equal && fresh_rollup && histogram_ok;
                    // A partial boundary hour's rolled row is a superset of
                    // the range's minutes in that hour (it may also hold
                    // minutes before the range). Screening a superset is
                    // still sound: high counts in the superset can only be
                    // larger. Require its counts to cover the range's.
                    let superset = !full
                        && rolled_ok
                        && fresh_rollup
                        && row.windows >= st.windows
                        && row.sent >= st.sent
                        && row.answered >= st.answered
                        && histogram_ok;
                    if !consistent && !superset {
                        return Ok(());
                    }
                }
                screened_ok
                    .entry(pair.clone())
                    .or_default()
                    .insert(row.start);
                if let Some(Some(_)) = threshold.get(&pair) {
                    if st.min_answered > 0 {
                        let need = st.min_answered / 2 + 1;
                        if row.high >= need && !all.contains(&pair) {
                            candidates
                                .entry(pair.clone())
                                .or_default()
                                .insert(row.start);
                        }
                    }
                }
                Ok(())
            };

            let sql = format!(
                "SELECT CAST(h.source AS String) AS source,
                        CAST(h.destination AS String) AS destination,
                        toInt64(toUnixTimestamp(h.hour_start)) AS start,
                        toUInt64(h.windows) AS windows,
                        toUInt64(h.sent) AS sent,
                        toUInt64(h.answered) AS answered,
                        toInt64(toUnixTimestamp64Micro(h.rolled_at)) AS rolled_us,
                        toUInt8(0) AS tag,
                        toUInt64(arraySum(arraySlice(h.histogram, toUInt32(t.thr) + 1))) AS high,
                        toUInt64(length(h.histogram)) AS hist_len
                 FROM windows_hourly AS h FINAL
                 INNER JOIN ({values}) AS t
                   ON CAST(h.source AS String) = t.source
                  AND CAST(h.destination AS String) = t.destination
                 WHERE h.family = {{family:String}} AND h.protocol = {{protocol:String}}
                   AND h.hour_start >= toDateTime({{h_from:Int64}}, 'UTC')
                   AND h.hour_start < toDateTime({{h_to:Int64}}, 'UTC')
                 SETTINGS output_format_json_quote_64bit_integers = 0,
                          max_block_size = 512, max_threads = 1"
            );
            let params: Vec<(&'static str, String)> = vec![
                ("family", family_txt.clone()),
                ("protocol", protocol_txt.clone()),
                ("h_from", h_from.to_string()),
                ("h_to", h_to.to_string()),
            ];
            let rows: Vec<ScreenRow> = store.select(&sql, &params).await?;
            for row in rows {
                screen_row(row)?;
            }

            // Hours at or after `rolled_through` are not in windows_hourly
            // yet: aggregate their minute histograms by hour in a second
            // request (split out so the union's two scans do not stack their
            // peak memory on ClickHouse 26.11), then join the thresholds so
            // only scalar rows cross to the Controller.
            let u_from = h_from.max(rolled_bound);
            let u_end = h_to.min(last_end);
            if u_from < u_end {
                let sql = format!(
                    "SELECT CAST(w.source AS String) AS source,
                            CAST(w.destination AS String) AS destination,
                            toInt64(toUnixTimestamp(w.hour_start)) AS start,
                            toUInt64(w.n_windows) AS windows,
                            toUInt64(w.n_sent) AS sent,
                            toUInt64(w.n_answered) AS answered,
                            toInt64(0) AS rolled_us,
                            toUInt8(1) AS tag,
                            toUInt64(arraySum(arraySlice(w.h, toUInt32(t.thr) + 1))) AS high,
                            toUInt64(length(w.h)) AS hist_len
                     FROM (
                         SELECT CAST(source AS String) AS source,
                                CAST(destination AS String) AS destination,
                                toStartOfHour(window_start) AS hour_start,
                                count() AS n_windows,
                                sum(sent) AS n_sent,
                                sum(answered) AS n_answered,
                                sumForEach(histogram) AS h
                         FROM windows FINAL
                         WHERE family = {{family:String}} AND protocol = {{protocol:String}}
                           AND window_start >= toDateTime({{u_from:Int64}}, 'UTC')
                           AND window_start < toDateTime({{u_end:Int64}}, 'UTC')
                           AND answered > 0
                         GROUP BY source, destination, hour_start
                     ) AS w
                     INNER JOIN ({values}) AS t
                       ON CAST(w.source AS String) = t.source
                      AND CAST(w.destination AS String) = t.destination
                     SETTINGS output_format_json_quote_64bit_integers = 0,
                              max_block_size = 512, max_threads = 1"
                );
                let params: Vec<(&'static str, String)> = vec![
                    ("family", family_txt),
                    ("protocol", protocol_txt),
                    ("u_from", u_from.to_string()),
                    ("u_end", u_end.to_string()),
                ];
                let rows: Vec<ScreenRow> = store.select(&sql, &params).await?;
                for row in rows {
                    screen_row(row)?;
                }
            }
        }

        // Fold screening results into `selected`.
        for pair in threshold.keys() {
            if all.contains(pair) {
                continue;
            }
            let Some(by_hour) = stats.get(pair) else {
                continue;
            };
            let ok = screened_ok.get(pair);
            for st in by_hour.values() {
                let screened = ok.is_some_and(|s| s.contains(&st.hour));
                if screened {
                    continue;
                }
                // Unrolled, partial or inconsistent hour: include the whole
                // hour when its minutes answered anything (latency could
                // only colour a Window with answered > 0; Unreachable is
                // already caught by the loss query).
                if st.answered > 0 && !all.contains(pair) {
                    candidates
                        .entry(pair.clone())
                        .or_default()
                        .insert(st.hour);
                }
            }
        }
        for (pair, hours) in candidates {
            if all.contains(&pair) {
                continue;
            }
            selected
                .entry(pair)
                .and_modify(|c| match c {
                    CandidateHours::All => {}
                    CandidateHours::Hours(set) => set.extend(hours.iter().copied()),
                })
                .or_insert_with(|| CandidateHours::Hours(hours));
        }
        for pair in all {
            // Keep only Pairs that are in the Mesh input.
            if pairs.iter().any(|p| *p == pair) {
                selected.insert(pair, CandidateHours::All);
            }
        }

        Ok(DayCandidates {
            hours: selected,
            stats,
        })
    }
}
