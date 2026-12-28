//! Pair states over a span of Windows, read in a batch.
//!
//! The Triage view draws each Problem's last 60 Windows. Judging each of
//! them with [`Controller::matrix_at`] would run 60 Matrices, each reading
//! every Pair of the Mesh and merging a 7-day Baseline for all of them.
//! [`Controller::span_states`] gives the same states for just the Pairs
//! asked for, in one pass:
//!
//! - **one query** for the Pairs' rows in the span (plus the Windows before
//!   it that Payload loss is summed over, and the first Windows of the
//!   Baseline's 7 days, see below), one for the Windows each source
//!   delivered, one for the Rebuilds;
//! - **one Baseline merge** over the 7 days before the first Window (the
//!   rollup-aware [`crate::history::merged_histograms`]), and one more for
//!   each Rebuild that narrows a Baseline's span;
//! - each next Window's Baseline is that merge *slid* forward: add the
//!   Window that has just entered the span, subtract the one that has just
//!   left its far end. That is a bucket-by-bucket sum, so the result is
//!   exactly the histogram [`Controller::matrix_at`] merges for that
//!   Window. Only the first `n` Windows of the 7 days are read as
//!   one-minute rows for this.
//!
//! The state of every Pair and Window is then judged by
//! [`MatrixCell::of_pair`], the function the Matrix uses, from the same
//! inputs: whether the source delivered the Window, its counts, the Pair's
//! Baseline (restarted by the later of the two Probes' Rebuilds, with no
//! Baseline for 24 h after it) and, for Payload, the loss summed over the
//! trailing Windows. `tests/triage.rs` checks that every cell equals
//! `matrix_at`'s, across a Rebuild, Payload loss, gaps and Baselines that
//! slide over hour boundaries.
//!
//! One difference is possible in a transient: the Baseline merge reads
//! hours that are rolled up from `windows_hourly`, and the slid Windows
//! from `windows`. Between storing a late Window and rolling its hour up
//! again they can differ by that Window (which `matrix_at` also misses
//! then, see [`crate::history`]).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use anyhow::bail;
use pingmesh_export::{Family, Protocol, WINDOW_SECS};
use serde::Deserialize;

use crate::Controller;
use crate::config::Thresholds;
use crate::histogram_wire::{SparseHourRow, SparseMinuteRow};
use crate::matrix::{CellState, LossSpan, MatrixCell, bucket_p50_ms};
use crate::rebuild::RebuildMark;
use crate::state::{BaselineSpan, REBUILD_LOSS_ONLY_SECS};
use crate::narrowing::{CandidateHours, DayCandidates, HourStats};
use crate::store::{ReadThreads, Store};

/// A Pair of Probes' Metros: (source, destination).
pub(crate) type PairId = (String, String);

/// The states of some Pairs, and whether some sources had a Window, over
/// `windows` consecutive Windows.
pub(crate) struct SpanStates {
    /// Per source: whether this Controller has its Window, per Window.
    pub fresh: HashMap<String, Vec<bool>>,
    /// Per Pair: its cell in each Window, oldest first: the same cell
    /// `matrix_at` would give for that Window.
    pub cells: HashMap<PairId, Vec<MatrixCell>>,
}

/// The cells judged for one Pair: either the whole span (oldest first) or
/// only the requested Window indices. Member hydration uses the latter so
/// it never builds a whole-day model for a Pair it needs one cell of.
enum JudgedCells {
    All(Vec<MatrixCell>),
    Sparse(Vec<(usize, MatrixCell)>),
}

#[derive(Deserialize)]
struct Receipt {
    source: String,
    window_start: i64,
}

/// A string as a ClickHouse literal.
pub(crate) fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// The serde name of a contract enum, e.g. `Family::Ipv4` -> `"ipv4"`.
pub(crate) fn enum_name<T: serde::Serialize>(v: &T) -> anyhow::Result<String> {
    match serde_json::to_value(v)? {
        serde_json::Value::String(s) => Ok(s),
        other => anyhow::bail!("not a unit enum: {other}"),
    }
}

/// The p50 of a non-negative bucket sum, without allocating a copy of it.
/// A count below zero (a Window missing from the merge that is subtracted
/// from the slide) counts as none, as before.
fn p50_of_sum<F>(buckets: usize, mut count: F) -> Option<f64>
where
    F: FnMut(usize) -> i64,
{
    let mut total = 0u64;
    for i in 0..buckets {
        total += count(i).max(0) as u64;
    }
    if total == 0 {
        return None;
    }
    let rank = total.div_ceil(2);
    let mut seen = 0u64;
    for i in 0..buckets {
        seen += count(i).max(0) as u64;
        if seen >= rank {
            return Some(bucket_p50_ms(i));
        }
    }
    None
}

fn p50_of(sum: &[i64]) -> Option<f64> {
    p50_of_sum(sum.len(), |i| sum[i])
}

fn p50_of_added(base: &[i64], added: &[i64]) -> Option<f64> {
    let buckets = base.len().min(added.len());
    p50_of_sum(buckets, |i| {
        base.get(i).copied().unwrap_or(0) + added.get(i).copied().unwrap_or(0)
    })
}

/// The immutable inputs a chunk of Pairs needs to judge its Windows. Shared
/// by the spawned chunk tasks so that both the HTTP/RowBinary read and the
/// per-Window state computation run off the request task, in parallel.
struct SpanContext {
    store: Store,
    protocol: Protocol,
    family_name: String,
    protocol_name: String,
    first: i64,
    last_window: i64,
    days: i64,
    n: i64,
    windows: usize,
    loss_windows: i64,
    thresholds: Thresholds,
    default: Arc<HashMap<PairId, Vec<i64>>>,
    narrowed: Arc<HashMap<i64, HashMap<PairId, Vec<i64>>>>,
    fresh: HashMap<String, Vec<bool>>,
    marks: Vec<RebuildMark>,
    /// Metro -> Window start from which loss/state counts for alerting
    /// restarts after an automatic Silence release.
    boundaries: HashMap<String, i64>,
    threads: ReadThreads,
}

/// Judge the `pairs` of one chunk: read their Window rows, then build each
/// Pair's `MatrixCell`s for every Window of the span. Runs on its own Tokio
/// task (see [`read_pair_chunks`]).
async fn judge_pair_chunk(
    ctx: Arc<SpanContext>,
    pairs: Vec<PairId>,
) -> anyhow::Result<Vec<(PairId, Vec<MatrixCell>)>> {
    let mut timer = crate::triage_profile::JudgeTimer::start();
    let tuples = pairs
        .iter()
        .map(|(s, d)| format!("({},{})", quote(s), quote(d)))
        .collect::<Vec<_>>()
        .join(",");
    // The start columns are read by position (RowBinary) and must not be
    // aliased to the table column's own name: ClickHouse resolves `WHERE`
    // to the alias first, and then runs the alias's conversions for every
    // primary-key mark it considers (issue #38). Histograms come back
    // sparse (non-zero buckets only, packed) so a full-Pair chunk moves the
    // few buckets a Window has rather than a dense 468-count array.
    let sql = "SELECT source, destination, start, sent, answered, hist_len, nonzero
               FROM (
                   SELECT CAST(source AS String) AS source,
                          CAST(destination AS String) AS destination,
                          toInt64(toUnixTimestamp(window_start)) AS start,
                          sent, answered,
                          toUInt32(length(h)) AS hist_len,
                          arrayMap(x -> bitOr(bitShiftLeft(toUInt64(x.1 - 1), 32),
                                              toUInt64(x.2)),
                                   arrayFilter(x -> x.2 > 0,
                                               arrayZip(arrayEnumerate(h), h))) AS nonzero
                   FROM (
                       SELECT source, destination, window_start, sent, answered,
                              if(answered > 0, histogram, emptyArrayUInt32()) AS h
                       FROM windows FINAL
                       WHERE family = {family:String} AND protocol = {protocol:String}
                         AND (source, destination) IN {pairs:Array(Tuple(String, String))}
                         AND ((window_start >= toDateTime({span_from:Int64}, 'UTC')
                               AND window_start <= toDateTime({last:Int64}, 'UTC'))
                           OR (window_start >= toDateTime({slide_from:Int64}, 'UTC')
                               AND window_start < toDateTime({slide_to:Int64}, 'UTC')))
                   )
               )
               SETTINGS max_block_size = ".to_string()
        + &crate::store::HISTOGRAM_BLOCK_ROWS.to_string()
        + ctx.threads.setting();
    let params: Vec<(&'static str, String)> = vec![
        ("family", ctx.family_name.clone()),
        ("protocol", ctx.protocol_name.clone()),
        ("pairs", format!("[{tuples}]")),
        (
            "span_from",
            (ctx.first - (ctx.loss_windows - 1) * WINDOW_SECS).to_string(),
        ),
        ("last", ctx.last_window.to_string()),
        ("slide_from", (ctx.first - ctx.days).to_string()),
        ("slide_to", (ctx.last_window - ctx.days).to_string()),
    ];
    let span_started = Instant::now();
    let span_res = crate::query::in_stage(
        "chunks.span_select",
        ctx.store.select_sparse_minute_rows(&sql, &params),
    )
    .await;
    timer.record_select("chunks.span_select", span_started.elapsed());
    let rows = span_res?;
    let buckets = pingmesh_export::BUCKETS;
    let mut by_pair: HashMap<PairId, HashMap<i64, NarrowRow>> = HashMap::new();
    for r in rows {
        let hist_len = u64::from(r.hist_len);
        validate_packed(
            &r.nonzero,
            hist_len,
            u64::from(r.answered),
            buckets,
            "span row",
        )?;
        let pair = (r.source, r.destination);
        by_pair.entry(pair).or_default().insert(
            r.start,
            NarrowRow {
                sent: r.sent,
                answered: r.answered,
                hist_len: r.hist_len,
                nonzero: r.nonzero,
            },
        );
    }
    let loss_windows = ctx.loss_windows;
    let lwin = loss_windows.max(1) as usize;
    let recent_windows = ctx
        .thresholds
        .loss_recent_windows_for(ctx.protocol)
        .max(1) as usize;
    let recent = recent_windows.min(lwin).max(1);
    let mut out = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let none = HashMap::new();
        let rows = by_pair.get(&pair).unwrap_or(&none);
        let zeros = vec![0i64; buckets];
        // Rebuild marks that can affect this Pair, so the repair check is
        // one over a tiny list rather than a scan of every mark, twice,
        // every Window.
        let pair_marks: Vec<i64> = ctx
            .marks
            .iter()
            .filter(|m| m.metro == pair.0 || m.metro == pair.1)
            .map(|m| m.at)
            .collect();
        let pair_rebuilt = |at: i64| -> Option<i64> {
            pair_marks.iter().copied().filter(|r| *r <= at).max()
        };
        let has_rebuild = !pair_marks.is_empty();

        let mut slide = ctx.default.get(&pair).cloned().unwrap_or_else(|| zeros.clone());
        let mut added = vec![0i64; if has_rebuild { buckets } else { 0 }];

        // Loss is summed over a trailing span of Windows: prefix sums over
        // the span's counts turn the per-Window 15-lookup scan into O(1).
        let (pref_sent, pref_answered, pref_lost, pref_windows) = if loss_windows > 1 {
            let m = ctx.windows + lwin - 1;
            let mut ps = vec![0u64; m + 1];
            let mut pa = vec![0u64; m + 1];
            let mut pl = vec![0u64; m + 1];
            let mut pw = vec![0u64; m + 1];
            let base = ctx.first - (loss_windows - 1) * WINDOW_SECS;
            for idx in 0..m {
                let at = base + idx as i64 * WINDOW_SECS;
                let (s, a, l, w) = match rows.get(&at).filter(|r| r.sent > 0) {
                    Some(r) => (
                        u64::from(r.sent),
                        u64::from(r.answered),
                        u64::from(r.sent - r.answered.min(r.sent)),
                        1u64,
                    ),
                    None => (0, 0, 0, 0),
                };
                ps[idx + 1] = ps[idx] + s;
                pa[idx + 1] = pa[idx] + a;
                pl[idx + 1] = pl[idx] + l;
                pw[idx + 1] = pw[idx] + w;
            }
            (Some(ps), Some(pa), Some(pl), Some(pw))
        } else {
            (None, None, None, None)
        };

        let pair_bound = ctx
            .boundaries
            .get(&pair.0)
            .into_iter()
            .chain(ctx.boundaries.get(&pair.1))
            .copied()
            .max();
        let loss_base = ctx.first - (loss_windows - 1) * WINDOW_SECS;
        let bound_idx = pair_bound.map(|boundary| {
            ((boundary - loss_base).div_euclid(WINDOW_SECS)).max(0) as usize
        });
        let mut cells = Vec::with_capacity(ctx.windows);
        for k in 0..ctx.n {
            let at = ctx.first + k * WINDOW_SECS;
            if k > 0 {
                if let Some(e) = rows.get(&(at - WINDOW_SECS)) {
                    add_hist_packed(&mut slide, &e.nonzero, 1);
                    if has_rebuild {
                        add_hist_packed(&mut added, &e.nonzero, 1);
                    }
                }
                if let Some(l) = rows.get(&(ctx.first - ctx.days + (k - 1) * WINDOW_SECS)) {
                    add_hist_packed(&mut slide, &l.nonzero, -1);
                }
            }
            let rebuilt = pair_rebuilt(at);
            let baseline_ms = match rebuilt {
                // Only loss counts for 24 h after a Rebuild.
                Some(r) if at < r + REBUILD_LOSS_ONLY_SECS => None,
                // The span starts at the Rebuild.
                Some(r) if r > at - ctx.days => {
                    let base = ctx
                        .narrowed
                        .get(&r)
                        .and_then(|m| m.get(&pair))
                        .map(Vec::as_slice)
                        .unwrap_or(&zeros);
                    p50_of_added(base, &added)
                }
                // The trailing 7 days, slid forward.
                _ => p50_of(&slide),
            };
            let row = rows.get(&at);
            let loss = if loss_windows > 1 {
                let idx = k as usize + lwin - 1;
                let ps = pref_sent.as_ref().unwrap();
                let pa = pref_answered.as_ref().unwrap();
                let pl = pref_lost.as_ref().unwrap();
                let pw = pref_windows.as_ref().unwrap();
                // Pre-boundary Windows never contribute to the loss span
                // after an automatic Silence release.
                let lo = match bound_idx {
                    Some(b) => (idx + 1 - lwin).max(b),
                    None => idx + 1 - lwin,
                };
                if lo > idx {
                    None
                } else {
                    let recent_lo = match bound_idx {
                        Some(b) => (idx + 1 - recent).max(b),
                        None => idx + 1 - recent,
                    };
                    Some(LossSpan {
                        sent: ps[idx + 1] - ps[lo],
                        answered: pa[idx + 1] - pa[lo],
                        windows: (pw[idx + 1] - pw[lo]) as u32,
                        recent_lost: if recent_lo <= idx {
                            pl[idx + 1] - pl[recent_lo]
                        } else {
                            0
                        },
                    })
                }
            } else {
                None
            };
            // Windows before the release boundary are treated as healthy for
            // alert run/onset purposes; no candidate can count them.
            if pair_bound.is_some_and(|boundary| at < boundary) {
                cells.push(MatrixCell::synthesized(
                    pair.1.clone(),
                    crate::matrix::CellState::Healthy,
                ));
            } else {
                cells.push(MatrixCell::of_pair_sparse(
                    pair.1.clone(),
                    ctx.fresh[&pair.0][k as usize],
                    row.map(|r| (r.sent, r.answered, r.nonzero.as_slice(), r.hist_len)),
                    baseline_ms,
                    loss.filter(|l| l.windows > 0),
                    &ctx.thresholds,
                    ctx.protocol,
                ));
            }
        }
        out.push((pair, cells));
    }
    Ok(out)
}


/// One rolled-up hour as the narrowed day read uses it, with its histogram
/// as sparse packed non-zero buckets (`(bucket << 32) | count`) instead of a
/// dense 468-element array.
struct HourlyHour {
    windows: u64,
    sent: u64,
    answered: u64,
    rolled_us: i64,
    hist_len: u64,
    nonzero: Vec<u64>,
}

/// One minute Window as the narrowed chunk judges it. `nonzero` holds only
/// the non-zero buckets, ascending, packed as `(bucket << 32) | count`.
struct NarrowRow {
    sent: u32,
    answered: u32,
    hist_len: u32,
    nonzero: Vec<u64>,
}

#[derive(Deserialize)]
struct OldCountRow {
    source: String,
    destination: String,
    start: i64,
    windows: u64,
    sent: u64,
    answered: u64,
    max_inserted_us: i64,
}

#[derive(Clone, Copy)]
struct OldHourRow {
    windows: u64,
    sent: u64,
    answered: u64,
    max_inserted_us: i64,
}

/// The old-day (seven days before the range) counts-only hour statistics the
/// narrowed second pass checks against `windows_hourly` and uses for its
/// minute fallback. Read once for all narrowed Pairs instead of a repeated
/// old-day union branch in every chunk.
#[allow(clippy::too_many_arguments)]
async fn load_old_hour_counts(
    store: &Store,
    family: &Family,
    protocol: &Protocol,
    first: i64,
    last_window: i64,
    days: i64,
    pairs: &[PairId],
) -> anyhow::Result<HashMap<PairId, HashMap<i64, OldHourRow>>> {
    let old_from = first - days;
    let old_to = last_window - days;
    if pairs.is_empty() || old_from >= old_to {
        return Ok(HashMap::new());
    }
    let tuples = pairs
        .iter()
        .map(|(s, d)| format!("({},{})", quote(s), quote(d)))
        .collect::<Vec<_>>()
        .join(",");
    let rows: Vec<OldCountRow> = store
        .select(
            "SELECT source, destination,
                    toInt64(toUnixTimestamp(hour_start)) AS start,
                    toUInt64(count()) AS windows,
                    toUInt64(sum(sent)) AS sent,
                    toUInt64(sum(answered)) AS answered,
                    toInt64(toUnixTimestamp64Micro(max(inserted_at))) AS max_inserted_us
             FROM (
                 SELECT CAST(source AS String) AS source,
                        CAST(destination AS String) AS destination,
                        toStartOfHour(window_start) AS hour_start,
                        sent, answered, inserted_at
                 FROM windows FINAL
                 WHERE family = {family:String} AND protocol = {protocol:String}
                   AND (source, destination) IN {pairs:Array(Tuple(String, String))}
                   AND window_start >= toDateTime({old_from:Int64}, 'UTC')
                   AND window_start < toDateTime({old_to:Int64}, 'UTC')
             )
             GROUP BY source, destination, hour_start
             SETTINGS output_format_json_quote_64bit_integers = 0,
                      max_block_size = 512, max_threads = 1",
            &[
                ("family", enum_name(family)?),
                ("protocol", enum_name(protocol)?),
                ("pairs", format!("[{tuples}]")),
                ("old_from", old_from.to_string()),
                ("old_to", old_to.to_string()),
            ],
        )
        .await?;
    let mut out: HashMap<PairId, HashMap<i64, OldHourRow>> = HashMap::new();
    for r in rows {
        out.entry((r.source, r.destination)).or_default().insert(
            r.start,
            OldHourRow {
                windows: r.windows,
                sent: r.sent,
                answered: r.answered,
                max_inserted_us: r.max_inserted_us,
            },
        );
    }
    Ok(out)
}

/// Validates a packed sparse histogram returned by ClickHouse.
fn validate_packed(
    nonzero: &[u64],
    hist_len: u64,
    answered: u64,
    buckets: usize,
    what: &str,
) -> anyhow::Result<()> {
    if hist_len != 0 && hist_len != buckets as u64 {
        bail!(
            "ClickHouse narrowed {what}: histogram has {hist_len} counts, expected {buckets}"
        );
    }
    if hist_len == 0 && answered != 0 {
        bail!("ClickHouse narrowed {what}: empty histogram with answered = {answered}");
    }
    let mut prev: Option<u32> = None;
    for p in nonzero {
        let bucket = (p >> 32) as u32;
        let count = *p & 0xffff_ffff;
        if count == 0 || bucket as usize >= buckets {
            bail!("ClickHouse narrowed {what}: invalid sparse bucket {bucket} count {count}");
        }
        if let Some(prev) = prev
            && bucket <= prev
        {
            bail!("ClickHouse narrowed {what}: sparse buckets are not strictly ascending");
        }
        prev = Some(bucket);
    }
    Ok(())
}

/// The immutable inputs a narrowed chunk needs: candidate hours, per-hour
/// counts from the first pass, the Baseline at the range's start, and
/// receipts.
struct NarrowContext {
    store: Store,
    protocol: Protocol,
    family_name: String,
    protocol_name: String,
    first: i64,
    last_window: i64,
    days: i64,
    n: i64,
    loss_windows: i64,
    thresholds: Thresholds,
    fresh: HashMap<String, Vec<bool>>,
    default: Arc<HashMap<PairId, Vec<i64>>>,
    stats: HashMap<PairId, HashMap<i64, HourStats>>,
    old_counts: HashMap<PairId, HashMap<i64, OldHourRow>>,
    hours: HashMap<PairId, HashSet<i64>>,
    /// The Windows to build for each Pair, when only a handful are wanted
    /// (Episode member hydration). `None` builds every Window of the span.
    wanted: Option<HashMap<PairId, HashSet<usize>>>,
    rolled: Option<i64>,
}

/// Adds `sign` times an hourly sparse histogram to a dense Baseline slide.
fn add_hist_packed(slide: &mut [i64], nonzero: &[u64], sign: i64) {
    for p in nonzero {
        let bucket = (p >> 32) as usize;
        let count = (*p & 0xffff_ffff) as i64;
        if let Some(s) = slide.get_mut(bucket) {
            *s += sign * count;
        }
    }
}

/// Whether an hourly row's histogram can stand in for the hour's minute
/// histograms. A `BUCKETS` array always can; an empty one only when nothing
/// was answered (an empty array contributes zero). Anything else must fall
/// back to the minute rows.
fn hourly_histogram_ok(hr: &HourlyHour, buckets: usize) -> bool {
    hr.hist_len == buckets as u64 || (hr.hist_len == 0 && hr.answered == 0)
}

/// Adds `sign` times a minute row's sparse histogram to a dense slide.
fn sum_row_packed(slide: &mut [i64], row: Option<&NarrowRow>, sign: i64) {
    if let Some(r) = row {
        add_hist_packed(slide, &r.nonzero, sign);
    }
}

/// A Window's cell when the narrowed read can prove it is not bad without
/// reading its minute rows: Stale if the source did not deliver it,
/// Healthy if the first pass measured it, otherwise NoData.
fn synthesized_cell(
    destination: &str,
    k: usize,
    first: i64,
    stats_pair: Option<&HashMap<i64, HourStats>>,
    fresh_src: &[bool],
) -> MatrixCell {
    let t = first + k as i64 * WINDOW_SECS;
    let hour = crate::history::hour_of(t);
    let off = ((t - hour) / WINDOW_SECS) as u32;
    let measured = stats_pair
        .and_then(|m| m.get(&hour))
        .is_some_and(|st| st.measured_mask & (1u64 << off) != 0);
    let state = if !fresh_src.get(k).copied().unwrap_or(false) {
        CellState::Stale
    } else if measured {
        CellState::Healthy
    } else {
        CellState::NoData
    };
    MatrixCell::synthesized(destination.to_string(), state)
}

/// Judge the narrowed `pairs` of one chunk: only their candidate hours and
/// the minutes needed for loss lookback and Baseline sliding are read.
async fn judge_narrow_chunk(
    ctx: Arc<NarrowContext>,
    pairs: Vec<PairId>,
) -> anyhow::Result<Vec<(PairId, JudgedCells)>> {
    let mut timer = crate::triage_profile::JudgeTimer::start();
    let buckets = pingmesh_export::BUCKETS;
    let days = ctx.days;
    let lwin = ctx.loss_windows.max(1);
    let recent = i64::from(ctx.thresholds.loss_recent_windows_for(ctx.protocol))
        .max(1)
        .min(lwin);
    let h_first = crate::history::hour_of(ctx.first);
    let h_last_range = crate::history::hour_of(ctx.last_window);
    let last_end = ctx.last_window + WINDOW_SECS;

    let work: Vec<(PairId, HashSet<i64>)> = pairs
        .iter()
        .filter_map(|p| {
            let hours = ctx.hours.get(p)?;
            if hours.is_empty() {
                return None;
            }
            Some((p.clone(), hours.clone()))
        })
        .collect();
    let work_pairs: Vec<PairId> = work.iter().map(|(p, _)| p.clone()).collect();

    let mut hourly: HashMap<PairId, HashMap<i64, HourlyHour>> = HashMap::new();
    let mut rows_by_pair: HashMap<PairId, HashMap<i64, NarrowRow>> = HashMap::new();

    if !work.is_empty() {
        let tuples = work_pairs
            .iter()
            .map(|(s, d)| format!("({},{})", quote(s), quote(d)))
            .collect::<Vec<_>>()
            .join(",");
        let pairs_param = format!("[{tuples}]");
        // 1. Rolled-up hourly histograms for the range day and the day 7d
        // earlier, restricted to this chunk's Pairs, with each row's
        // non-zero buckets packed into scalars instead of a dense 468-count
        // array. The old-day counts-only consistency statistics were read
        // with the range's statistics in the first pass, not per chunk.
        let old_from = ctx.first - days;
        let old_to = ctx.last_window - days;
        let sql = "SELECT CAST(source AS String) AS source,
                          CAST(destination AS String) AS destination,
                          toInt64(toUnixTimestamp(hour_start)) AS start,
                          toUInt64(windows) AS windows,
                          toUInt64(sent) AS sent,
                          toUInt64(answered) AS answered,
                          toInt64(toUnixTimestamp64Micro(rolled_at)) AS rolled_us,
                          toUInt64(length(h)) AS hist_len,
                          arrayMap(x -> bitOr(bitShiftLeft(toUInt64(x.1 - 1), 32), toUInt64(x.2)),
                                   arrayFilter(x -> x.2 > 0,
                                       arrayZip(arrayEnumerate(h), h))) AS nonzero
                   FROM (
                       SELECT CAST(source AS String) AS source,
                              CAST(destination AS String) AS destination,
                              hour_start, windows, sent, answered, rolled_at,
                              histogram AS h
                       FROM windows_hourly FINAL
                       WHERE family = {family:String} AND protocol = {protocol:String}
                         AND (source, destination) IN {pairs:Array(Tuple(String, String))}
                         AND ((hour_start >= toDateTime({cur_from:Int64}, 'UTC')
                               AND hour_start < toDateTime({cur_to:Int64}, 'UTC'))
                           OR (hour_start >= toDateTime({old_from:Int64}, 'UTC')
                               AND hour_start < toDateTime({old_to:Int64}, 'UTC')))
                   )
                   SETTINGS output_format_json_quote_64bit_integers = 0,
                            max_block_size = 512, max_threads = 1";
        let params: Vec<(&'static str, String)> = vec![
            ("family", ctx.family_name.clone()),
            ("protocol", ctx.protocol_name.clone()),
            ("pairs", pairs_param),
            ("cur_from", h_first.to_string()),
            ("cur_to", (h_last_range + 3600).to_string()),
            ("old_from", old_from.to_string()),
            ("old_to", old_to.to_string()),
        ];
        let hourly_started = Instant::now();
        let hourly_res = crate::query::in_stage(
            "chunks.hourly_count_select",
            ctx.store.select_sparse_hour_rows(&sql, &params),
        )
        .await;
        timer.record_select("chunks.hourly_count_select", hourly_started.elapsed());
        let hourly_rows: Vec<SparseHourRow> = hourly_res?;
        for row in hourly_rows {
            validate_packed(
                &row.nonzero,
                row.hist_len,
                row.answered,
                buckets,
                "hourly row",
            )?;
            let pair = (row.source, row.destination);
            hourly.entry(pair).or_default().insert(
                row.start,
                HourlyHour {
                    windows: row.windows,
                    sent: row.sent,
                    answered: row.answered,
                    rolled_us: row.rolled_us,
                    hist_len: row.hist_len,
                    nonzero: row.nonzero,
                },
            );
        }

        // 3. Classify each Pair's hours and list the clock hours whose minute
        // rows are needed: candidate hours, fallback hours
        // (partial/unrolled/inconsistent), and the loss lookback before
        // candidate hours. Whole hours can bring minutes no judgement asks
        // for; rows are looked up by their exact time, so those are unused.
        let mut wanted_hours: Vec<String> = Vec::new();
        for (pair, hours) in &work {
            let last_h = *hours.iter().max().unwrap_or(&h_first);
            let mut cur_ints: Vec<(i64, i64)> = Vec::new();
            let mut old_ints: Vec<(i64, i64)> = Vec::new();
            let base_old = (ctx.first - days, ctx.last_window - days);
            for h in (h_first..=last_h).step_by(3600) {
                let seg = (h.max(ctx.first), (h + 3600).min(last_end));
                let is_cand = hours.contains(&h);
                let st = ctx.stats.get(pair).and_then(|m| m.get(&h));
                let hr = hourly.get(pair).and_then(|m| m.get(&h));
                let full_cur = h >= ctx.first && h + 3600 <= last_end;
                let cur_ok = match (st, hr) {
                    (None, None) => true,
                    (Some(st), Some(hr)) => {
                        full_cur
                            && ctx.rolled.is_some_and(|r| h + 3600 <= r)
                            && hr.rolled_us >= st.max_inserted_us
                            && hr.windows == st.windows
                            && hr.sent == st.sent
                            && hr.answered == st.answered
                            && hourly_histogram_ok(hr, buckets)
                    }
                    _ => false,
                };
                if is_cand {
                    cur_ints.push((
                        (seg.0 - (lwin - 1) * WINDOW_SECS)
                            .max(ctx.first - (lwin - 1) * WINDOW_SECS),
                        seg.1,
                    ));
                    let a = (seg.0 - days).max(base_old.0);
                    let b = (seg.1 - days).min(base_old.1);
                    if a < b {
                        old_ints.push((a, b));
                    }
                }
                if !is_cand && !cur_ok && st.is_some() {
                    cur_ints.push(seg);
                }
                let old_h = h - days;
                let ost = ctx.old_counts.get(pair).and_then(|m| m.get(&old_h));
                let ohr = hourly.get(pair).and_then(|m| m.get(&old_h));
                let full_old = old_h >= base_old.0 && old_h + 3600 <= base_old.1;
                let old_ok = match (ost, ohr) {
                    (None, None) => true,
                    (Some(ost), Some(ohr)) => {
                        full_old
                            && ctx.rolled.is_some_and(|r| old_h + 3600 <= r)
                            && ohr.rolled_us >= ost.max_inserted_us
                            && ohr.windows == ost.windows
                            && ohr.sent == ost.sent
                            && ohr.answered == ost.answered
                            && hourly_histogram_ok(ohr, buckets)
                    }
                    _ => false,
                };
                if !old_ok && (ost.is_some() || ohr.is_some()) {
                    let a = (seg.0 - days).max(base_old.0);
                    let b = (seg.1 - days).min(base_old.1);
                    if a < b {
                        old_ints.push((a, b));
                    }
                }
            }
            let mut starts: HashSet<i64> = HashSet::new();
            for (a, b) in cur_ints.into_iter().chain(old_ints) {
                starts.extend((crate::history::hour_of(a)..b).step_by(3600));
            }
            let (source, destination) = (quote(&pair.0), quote(&pair.1));
            wanted_hours.extend(
                starts
                    .into_iter()
                    .map(|h| format!("({source},{destination},{h})")),
            );
        }
        if !wanted_hours.is_empty() {
            // One set lookup a row, not an `OR` of every Pair's intervals:
            // ClickHouse walked that whole tree for each primary-key mark
            // while planning, which was most of a cold day read (issue
            // #38). The Pair set and the two time ranges are what the
            // primary key and the partitions are narrowed by. The start is
            // not aliased to its column's name; see `judge_pair_chunk`.
            // Histograms come back sparse (non-zero buckets only, packed),
            // so a chunk moves its candidate rows' few buckets rather than a
            // dense 468-count array a Window.
            let sql = format!(
                "SELECT source, destination, start, sent, answered, hist_len, nonzero
                 FROM (
                     SELECT CAST(source AS String) AS source,
                            CAST(destination AS String) AS destination,
                            toInt64(toUnixTimestamp(window_start)) AS start,
                            sent, answered,
                            toUInt32(length(h)) AS hist_len,
                            arrayMap(x -> bitOr(bitShiftLeft(toUInt64(x.1 - 1), 32), toUInt64(x.2)),
                                     arrayFilter(x -> x.2 > 0,
                                         arrayZip(arrayEnumerate(h), h))) AS nonzero
                     FROM (
                         SELECT source, destination, window_start, sent, answered,
                                if(answered > 0, histogram, emptyArrayUInt32()) AS h
                         FROM windows FINAL
                         WHERE family = {{family:String}} AND protocol = {{protocol:String}}
                           AND (source, destination) IN ({pairs})
                           AND ((window_start >= toDateTime({{cur_from:Int64}}, 'UTC')
                                 AND window_start < toDateTime({{cur_to:Int64}}, 'UTC'))
                             OR (window_start >= toDateTime({{old_from:Int64}}, 'UTC')
                                 AND window_start < toDateTime({{old_to:Int64}}, 'UTC')))
                           AND (source, destination, toUnixTimestamp(toStartOfHour(window_start)))
                               IN ({hours})
                     )
                 )
                 SETTINGS output_format_json_quote_64bit_integers = 0,
                          max_block_size = 512, max_threads = 1",
                pairs = tuples,
                hours = wanted_hours.join(","),
            );
            let params: Vec<(&'static str, String)> = vec![
                ("family", ctx.family_name.clone()),
                ("protocol", ctx.protocol_name.clone()),
                ("cur_from", (ctx.first - (lwin - 1) * WINDOW_SECS).to_string()),
                ("cur_to", last_end.to_string()),
                ("old_from", old_from.to_string()),
                ("old_to", old_to.to_string()),
            ];
            let minute_started = Instant::now();
            let minute_res = crate::query::in_stage(
                "chunks.minutes_select",
                ctx.store.select_sparse_minute_rows(&sql, &params),
            )
            .await;
            timer.record_select("chunks.minutes_select", minute_started.elapsed());
            let rows: Vec<SparseMinuteRow> = minute_res?;
            for r in rows {
                let hist_len = u64::from(r.hist_len);
                validate_packed(
                    &r.nonzero,
                    hist_len,
                    u64::from(r.answered),
                    buckets,
                    "minute row",
                )?;
                let pair = (r.source, r.destination);
                rows_by_pair.entry(pair).or_default().insert(
                    r.start,
                    NarrowRow {
                        sent: r.sent,
                        answered: r.answered,
                        hist_len: r.hist_len,
                        nonzero: r.nonzero,
                    },
                );
            }
        }
    }

    let mut out = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let hours = ctx.hours.get(&pair).cloned().unwrap_or_default();
        let by_time = rows_by_pair.get(&pair);
        let stats_pair = ctx.stats.get(&pair);
        let fresh_src = ctx.fresh.get(&pair.0).map(Vec::as_slice).unwrap_or(&[]);
        // Synthesize the Windows, then overwrite the candidate hours. A
        // member-hydration call only synthesizes the handful of wanted
        // Windows rather than a whole day model per affected Pair.
        let wanted = ctx.wanted.as_ref().and_then(|w| w.get(&pair));
        let mut cells: Vec<MatrixCell> = match wanted {
            None => (0..ctx.n as usize)
                .map(|k| synthesized_cell(&pair.1, k, ctx.first, stats_pair, fresh_src))
                .collect(),
            Some(_) => Vec::new(),
        };
        let mut sparse: Vec<(usize, MatrixCell)> = match wanted {
            Some(ws) => ws
                .iter()
                .map(|&k| {
                    (
                        k,
                        synthesized_cell(&pair.1, k, ctx.first, stats_pair, fresh_src),
                    )
                })
                .collect(),
            None => Vec::new(),
        };
        if hours.is_empty() {
            let judged = match wanted {
                None => JudgedCells::All(cells),
                Some(_) => {
                    sparse.sort_by_key(|(k, _)| *k);
                    JudgedCells::Sparse(sparse)
                }
            };
            out.push((pair, judged));
            continue;
        }
        let last_h = *hours.iter().max().unwrap_or(&h_first);
        let mut slide: Vec<i64> = ctx
            .default
            .get(&pair)
            .map(|h| h.iter().map(|c| *c as i64).collect())
            .unwrap_or_else(|| vec![0i64; buckets]);

        let hourly_pair = hourly.get(&pair);
        let old_pair = ctx.old_counts.get(&pair);
        let base_old = (ctx.first - days, ctx.last_window - days);

        for h in (h_first..=last_h).step_by(3600) {
            let seg_start = h.max(ctx.first);
            let seg_end = (h + 3600).min(last_end);
            if seg_start >= seg_end {
                continue;
            }
            let is_cand = hours.contains(&h);
            if is_cand {
                // Loss is summed over the trailing `loss_windows` span.
                // Prefix sums over this candidate hour plus its loss
                // lookback turn every candidate Window's per-Window scan
                // into O(1); the lookback rows are already part of the
                // wanted hours read for this Pair.
                let loss_pref = if ctx.loss_windows > 1 {
                    let look_from =
                        seg_start - (lwin - 1) * WINDOW_SECS;
                    let m = ((seg_end - look_from) / WINDOW_SECS).max(0) as usize;
                    let mut ps = vec![0u64; m + 1];
                    let mut pa = vec![0u64; m + 1];
                    let mut pl = vec![0u64; m + 1];
                    let mut pw = vec![0u64; m + 1];
                    for idx in 0..m {
                        let at = look_from + idx as i64 * WINDOW_SECS;
                        let (sent, answered, lost, windows) =
                            match by_time.and_then(|x| x.get(&at)).filter(|r| r.sent > 0) {
                                Some(r) => (
                                    u64::from(r.sent),
                                    u64::from(r.answered),
                                    u64::from(r.sent.saturating_sub(r.answered.min(r.sent))),
                                    1u64,
                                ),
                                None => (0, 0, 0, 0),
                            };
                        ps[idx + 1] = ps[idx] + sent;
                        pa[idx + 1] = pa[idx] + answered;
                        pl[idx + 1] = pl[idx] + lost;
                        pw[idx + 1] = pw[idx] + windows;
                    }
                    Some((look_from, ps, pa, pl, pw))
                } else {
                    None
                };
                let mut t = seg_start;
                while t <= ctx.last_window && t < seg_end {
                    if t > seg_start {
                        let prev = t - WINDOW_SECS;
                        sum_row_packed(&mut slide, by_time.and_then(|m| m.get(&prev)), 1);
                        sum_row_packed(
                            &mut slide,
                            by_time.and_then(|m| m.get(&(prev - days))),
                            -1,
                        );
                    }
                    let row = by_time.and_then(|m| m.get(&t));
                    let loss = match &loss_pref {
                        Some((look_from, ps, pa, pl, pw)) => {
                            let idx = ((t - look_from) / WINDOW_SECS) as usize;
                            let start = idx + 1 - lwin as usize;
                            let recent_start = idx + 1 - recent as usize;
                            Some(LossSpan {
                                sent: ps[idx + 1] - ps[start],
                                answered: pa[idx + 1] - pa[start],
                                windows: (pw[idx + 1] - pw[start]) as u32,
                                recent_lost: pl[idx + 1] - pl[recent_start],
                            })
                            .filter(|l| l.windows > 0)
                        }
                        None => None,
                    };
                    let baseline_ms = p50_of(&slide);
                    let k = ((t - ctx.first) / WINDOW_SECS) as usize;
                    let source_has_window = fresh_src.get(k).copied().unwrap_or(false);
                    let cell = MatrixCell::of_pair_sparse(
                        pair.1.clone(),
                        source_has_window,
                        row.map(|r| (r.sent, r.answered, r.nonzero.as_slice(), r.hist_len)),
                        baseline_ms,
                        loss,
                        &ctx.thresholds,
                        ctx.protocol,
                    );
                    if wanted.is_some() {
                        if let Some(slot) = sparse.iter_mut().find(|(idx, _)| *idx == k) {
                            slot.1 = cell;
                        }
                    } else {
                        cells[k] = cell;
                    }
                    let last_t = seg_end - WINDOW_SECS;
                    if t >= last_t || t >= ctx.last_window {
                        break;
                    }
                    t += WINDOW_SECS;
                }
                let last_t = seg_end - WINDOW_SECS;
                if last_t + WINDOW_SECS <= ctx.last_window {
                    // Move the Baseline from the last judged Window to the
                    // next clock-hour boundary.
                    sum_row_packed(&mut slide, by_time.and_then(|m| m.get(&last_t)), 1);
                    sum_row_packed(
                        &mut slide,
                        by_time.and_then(|m| m.get(&(last_t - days))),
                        -1,
                    );
                }
            } else {
                let st = stats_pair.and_then(|m| m.get(&h));
                let hr = hourly_pair.and_then(|m| m.get(&h));
                let full_cur = h >= ctx.first && h + 3600 <= last_end;
                let cur_ok = match (st, hr) {
                    (None, None) => true,
                    (Some(st), Some(hr)) => {
                        full_cur
                            && ctx.rolled.is_some_and(|r| h + 3600 <= r)
                            && hr.rolled_us >= st.max_inserted_us
                            && hr.windows == st.windows
                            && hr.sent == st.sent
                            && hr.answered == st.answered
                            && hourly_histogram_ok(hr, buckets)
                    }
                    _ => false,
                };
                if cur_ok {
                    if let Some(hr) = hr {
                        add_hist_packed(&mut slide, &hr.nonzero, 1);
                    }
                } else {
                    let mut t = seg_start;
                    while t < seg_end {
                        sum_row_packed(&mut slide, by_time.and_then(|m| m.get(&t)), 1);
                        t += WINDOW_SECS;
                    }
                }
                let old_h = h - days;
                let ost = old_pair.and_then(|m| m.get(&old_h));
                let ohr = hourly_pair.and_then(|m| m.get(&old_h));
                let full_old = old_h >= base_old.0 && old_h + 3600 <= base_old.1;
                let old_ok = match (ost, ohr) {
                    (None, None) => true,
                    (Some(ost), Some(ohr)) => {
                        full_old
                            && ctx.rolled.is_some_and(|r| old_h + 3600 <= r)
                            && ohr.rolled_us >= ost.max_inserted_us
                            && ohr.windows == ost.windows
                            && ohr.sent == ost.sent
                            && ohr.answered == ost.answered
                            && hourly_histogram_ok(ohr, buckets)
                    }
                    _ => false,
                };
                if old_ok {
                    if let Some(ohr) = ohr {
                        add_hist_packed(&mut slide, &ohr.nonzero, -1);
                    }
                } else {
                    let mut t = (seg_start - days).max(base_old.0);
                    let end = (seg_end - days).min(base_old.1);
                    while t < end {
                        sum_row_packed(&mut slide, by_time.and_then(|m| m.get(&t)), -1);
                        t += WINDOW_SECS;
                    }
                }
            }
        }
        let judged = match wanted {
            None => JudgedCells::All(cells),
            Some(_) => {
                sparse.sort_by_key(|(k, _)| *k);
                JudgedCells::Sparse(sparse)
            }
        };
        out.push((pair, judged));
    }
    Ok(out)
}

/// The shared inputs of a span read: receipts, Rebuild marks, the Baseline
/// at the span's start and the Baselines cut short by Rebuilds.
pub(crate) struct SpanInputs {
    fresh: HashMap<String, Vec<bool>>,
    marks: Vec<RebuildMark>,
    default: Arc<HashMap<PairId, Vec<i64>>>,
    narrowed: Arc<HashMap<i64, HashMap<PairId, Vec<i64>>>>,
}

impl Controller {
    /// The cell of each of `pairs` in each of the `windows` Windows ending
    /// with the one at `last_window`, and whether each of `sources` (every
    /// source of `pairs` is added) delivered each Window. The Pairs are
    /// Pairs of the Mesh (both Probes have an address in it).
    ///
    /// This is the small interactive read (a Problem's 60-Window span, an
    /// Alert's lookback): it keeps ClickHouse's default reading threads.
    pub(crate) async fn span_states(
        &self,
        family: Family,
        protocol: Protocol,
        last_window: i64,
        windows: usize,
        pairs: &[PairId],
        sources: &[String],
    ) -> anyhow::Result<SpanStates> {
        Ok(self
            .span_states_with(
                family,
                protocol,
                last_window,
                windows,
                pairs,
                sources,
                None,
                ReadThreads::Default,
                None,
            )
            .await?
            .0)
    }

    /// Like [`Self::span_states`], but Windows before each Metro's release
    /// boundary are excluded from loss spans and shown as Healthy for alert
    /// run/onset purposes.
    pub(crate) async fn span_states_bounded(
        &self,
        family: Family,
        protocol: Protocol,
        last_window: i64,
        windows: usize,
        pairs: &[PairId],
        sources: &[String],
        boundaries: &std::collections::BTreeMap<String, i64>,
    ) -> anyhow::Result<SpanStates> {
        Ok(self
            .span_states_with(
                family,
                protocol,
                last_window,
                windows,
                pairs,
                sources,
                None,
                ReadThreads::Default,
                Some(boundaries),
            )
            .await?
            .0)
    }

    /// The full-day read (`?read=every-pair`, or a Mesh whose narrowing
    /// left no candidate Pairs): the same answer as [`Self::span_states`],
    /// with the full-span chunk reads single-threaded for ClickHouse 26.11's
    /// memory ceiling.
    pub(crate) async fn span_states_day(
        &self,
        family: Family,
        protocol: Protocol,
        last_window: i64,
        windows: usize,
        pairs: &[PairId],
        sources: &[String],
    ) -> anyhow::Result<SpanStates> {
        Ok(self
            .span_states_with(
                family,
                protocol,
                last_window,
                windows,
                pairs,
                sources,
                None,
                ReadThreads::Single,
                None,
            )
            .await?
            .0)
    }

    /// The narrowed day read's second pass: only the candidate hours of
    /// each Pair are judged from minute rows; other Windows are synthesized
    /// from receipts and the first pass's measured-window bitmasks.
    pub(crate) async fn span_states_narrowed(
        &self,
        family: Family,
        protocol: Protocol,
        last_window: i64,
        windows: usize,
        pairs: &[PairId],
        sources: &[String],
        candidates: &DayCandidates,
    ) -> anyhow::Result<(SpanStates, SpanInputs)> {
        self.span_states_with(
            family,
            protocol,
            last_window,
            windows,
            pairs,
            sources,
            Some(candidates),
            ReadThreads::Single,
            None,
        )
        .await
    }

    /// Hydrate only the requested Windows of `wanted`'s Pairs from the
    /// narrowed day read: an Episode member that was Healthy at the
    /// Episode's `worst` Window still needs that Window's exact cell, but
    /// not a whole-day model of every affected Pair.
    ///
    /// The caller passes the [`SpanInputs`] of the day read that already
    /// judged these Pairs, so receipts, Rebuild marks and the seven-day
    /// Baselines are reused rather than read again. Chunks are judged and
    /// dropped one at a time, and only the wanted cells are kept: pairs
    /// already in `dst` (the day read's judged Pairs) have those cells
    /// replaced in place, and the others go into the sparse `hydrated`
    /// map. The wide reads inside still run single-threaded, as the day
    /// read does.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn hydrate_narrowed_cells(
        &self,
        family: Family,
        protocol: Protocol,
        last_window: i64,
        windows: usize,
        wanted: &HashMap<PairId, HashSet<usize>>,
        candidates: &DayCandidates,
        inputs: &SpanInputs,
        dst: &mut HashMap<PairId, Vec<MatrixCell>>,
        hydrated: &mut HashMap<PairId, HashMap<usize, MatrixCell>>,
    ) -> anyhow::Result<()> {
        if wanted.is_empty() {
            return Ok(());
        }
        let store = &self.inner.store;
        let thresholds = &self.inner.config.thresholds;
        let n = windows as i64;
        let first = last_window - (n - 1) * WINDOW_SECS;
        let days = i64::from(thresholds.baseline_days) * 86_400;
        let loss_windows = i64::from(thresholds.loss_windows(protocol));

        let mut pairs: Vec<PairId> = wanted.keys().cloned().collect();
        pairs.sort();
        let mut hours: HashMap<PairId, HashSet<i64>> = HashMap::new();
        for pair in &pairs {
            let hs = match candidates.hours_of(pair) {
                Some(CandidateHours::Hours(h)) => h.clone(),
                _ => HashSet::new(),
            };
            hours.insert(pair.clone(), hs);
        }
        let old_counts =
            load_old_hour_counts(store, &family, &protocol, first, last_window, days, &pairs)
                .await?;
        let ctx = Arc::new(NarrowContext {
            store: Store::clone(store),
            protocol,
            family_name: enum_name(&family)?,
            protocol_name: enum_name(&protocol)?,
            first,
            last_window,
            days,
            n,
            loss_windows,
            thresholds: thresholds.clone(),
            fresh: inputs.fresh.clone(),
            default: Arc::clone(&inputs.default),
            stats: candidates.stats.clone(),
            old_counts,
            hours,
            wanted: Some(wanted.clone()),
            rolled: crate::history::rolled_through(store).await?,
        });
        const PAIRS_PER_CHUNK: usize = 32;
        const CHUNK_CONCURRENCY: usize = 4;
        let read_ctx = Arc::clone(&ctx);
        read_pair_chunks(
            &pairs,
            PAIRS_PER_CHUNK,
            CHUNK_CONCURRENCY,
            move |_, chunk| {
                let ctx = Arc::clone(&read_ctx);
                let pairs = chunk.to_vec();
                async move { judge_narrow_chunk(ctx, pairs).await }
            },
            |_, _, judged| {
                for (pair, cells) in judged {
                    let JudgedCells::Sparse(cells) = cells else {
                        unreachable!("a hydration read returns only the wanted cells");
                    };
                    if let Some(existing) = dst.get_mut(&pair) {
                        for (k, cell) in cells {
                            if let Some(slot) = existing.get_mut(k) {
                                *slot = cell;
                            }
                        }
                    } else {
                        let entry = hydrated.entry(pair).or_default();
                        for (k, cell) in cells {
                            entry.insert(k, cell);
                        }
                    }
                }
                Ok(())
            },
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn span_inputs(
        &self,
        family: Family,
        protocol: Protocol,
        last_window: i64,
        windows: usize,
        pairs: &[PairId],
        sources: &[String],
        threads: ReadThreads,
    ) -> anyhow::Result<SpanInputs> {
        let store = &self.inner.store;
        let thresholds = &self.inner.config.thresholds;
        let n = windows as i64;
        let first = last_window - (n - 1) * WINDOW_SECS;
        let days = i64::from(thresholds.baseline_days) * 86_400;

        let mut all_sources: Vec<String> = sources.to_vec();
        all_sources.extend(pairs.iter().map(|p| p.0.clone()));
        all_sources.sort();
        all_sources.dedup();

        let mut fresh: HashMap<String, Vec<bool>> = HashMap::new();
        // Who delivered which Window.
        let receipts: Vec<Receipt> = store
            .select(
                "SELECT source, toInt64(toUnixTimestamp(window_start)) AS window_start
                 FROM received_windows FINAL
                 WHERE source IN {sources:Array(String)}
                   AND window_start >= toDateTime({first:Int64}, 'UTC')
                   AND window_start <= toDateTime({last:Int64}, 'UTC')
                 SETTINGS output_format_json_quote_64bit_integers = 0",
                &[
                    (
                        "sources",
                        format!(
                            "[{}]",
                            all_sources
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
        for s in &all_sources {
            fresh.insert(s.clone(), vec![false; windows]);
        }
        for r in receipts {
            let k = (r.window_start - first) / WINDOW_SECS;
            if let Some(f) = fresh.get_mut(&r.source)
                && (0..n).contains(&k)
            {
                f[k as usize] = true;
            }
        }
        if pairs.is_empty() {
            return Ok(SpanInputs {
                fresh,
                marks: Vec::new(),
                default: Arc::new(HashMap::new()),
                narrowed: Arc::new(HashMap::new()),
            });
        }

        // Rebuilds: a Pair restarts at the later of its two Probes' last
        // Rebuild at or before each Window.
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
                from: None,
                to: Some(last_window + 1),
            },
        )
        .await?;
        let rebuilt_by = |metro: &str, at: i64| {
            marks
                .iter()
                .filter(|m| m.metro == metro && m.at <= at)
                .map(|m| m.at)
                .max()
        };
        let pair_rebuilt = |pair: &PairId, at: i64| -> Option<i64> {
            rebuilt_by(&pair.0, at).max(rebuilt_by(&pair.1, at))
        };

        // The Baseline merges: the 7 days before the first Window, and for
        // each Rebuild that cuts a span short (it is later than the span's
        // start, and 24 h old by then) the Windows from it to the first.
        let merged = |m: Vec<crate::store::MergedPair>| -> HashMap<PairId, Vec<i64>> {
            m.into_iter()
                .map(|p| {
                    (
                        (p.source, p.destination),
                        p.histogram.iter().map(|c| *c as i64).collect(),
                    )
                })
                .collect()
        };
        let trailing = BaselineSpan::trailing(first, thresholds);
        let default = merged(
            crate::history::merged_histograms(
                store,
                family,
                protocol,
                &trailing,
                Some(pairs),
                threads,
            )
            .await?,
        );
        let mut cut_at: HashSet<i64> = HashSet::new();
        for pair in pairs {
            for k in 0..n {
                let at = first + k * WINDOW_SECS;
                if let Some(r) = pair_rebuilt(pair, at)
                    && at >= r + REBUILD_LOSS_ONLY_SECS
                    && r > at - days
                {
                    cut_at.insert(r);
                }
            }
        }
        let mut narrowed: HashMap<i64, HashMap<PairId, Vec<i64>>> = HashMap::new();
        for r in cut_at {
            let span = BaselineSpan(r..first);
            // Only the rebuilt Probe's Pairs are ever judged by this span.
            let cut: Vec<PairId> = pairs
                .iter()
                .filter(|p| {
                    marks
                        .iter()
                        .any(|m| m.at == r && (m.metro == p.0 || m.metro == p.1))
                })
                .cloned()
                .collect();
            narrowed.insert(
                r,
                merged(
                    crate::history::merged_histograms(
                        store, family, protocol, &span, Some(&cut), threads,
                    )
                    .await?,
                ),
            );
        }
        Ok(SpanInputs {
            fresh,
            marks,
            default: Arc::new(default),
            narrowed: Arc::new(narrowed),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn span_states_with(
        &self,
        family: Family,
        protocol: Protocol,
        last_window: i64,
        windows: usize,
        pairs: &[PairId],
        sources: &[String],
        candidates: Option<&DayCandidates>,
        threads: ReadThreads,
        boundaries: Option<&std::collections::BTreeMap<String, i64>>,
    ) -> anyhow::Result<(SpanStates, SpanInputs)> {
        let store = &self.inner.store;
        let thresholds = &self.inner.config.thresholds;
        let n = windows as i64;
        let first = last_window - (n - 1) * WINDOW_SECS;
        let days = i64::from(thresholds.baseline_days) * 86_400;
        let loss_windows = i64::from(thresholds.loss_windows(protocol));

        let inputs = self
            .span_inputs(
                family,
                protocol,
                last_window,
                windows,
                pairs,
                sources,
                threads,
            )
            .await?;
        let fresh = inputs.fresh.clone();
        if pairs.is_empty() {
            return Ok((
                SpanStates {
                    fresh,
                    cells: HashMap::new(),
                },
                inputs,
            ));
        }

        // A day read can pass hundreds of Pairs (a Mesh's worth, when
        // `read=every-pair` or when many Pairs are lossy). Each Pair's
        // Window rows carry a dense histogram, so holding all of them in
        // the Controller took gigabytes and starved ClickHouse of the
        // memory its own limit is derived from. Read and judge the rows a
        // bounded number of Pairs at a time, four chunks at once, and drop
        // each chunk's rows as soon as its cells are built.
        const PAIRS_PER_CHUNK: usize = 32;
        const CHUNK_CONCURRENCY: usize = 4;
        let mut full_pairs: Vec<PairId> = Vec::new();
        let mut narrow_pairs: Vec<PairId> = Vec::new();
        if let Some(cand) = candidates {
            for pair in pairs {
                match cand.hours_of(pair) {
                    Some(CandidateHours::Hours(_)) => narrow_pairs.push(pair.clone()),
                    _ => full_pairs.push(pair.clone()),
                }
            }
        } else {
            full_pairs.extend(pairs.iter().cloned());
        }
        // Read chunks in the table's primary-key order, so each chunk covers
        // a contiguous (source, destination) key range instead of scattering
        // across granules shared with Pairs of another chunk.
        full_pairs.sort();
        narrow_pairs.sort();
        let mut cells: HashMap<PairId, Vec<MatrixCell>> = HashMap::new();
        if !full_pairs.is_empty() {
            let ctx = Arc::new(SpanContext {
                store: Store::clone(store),
                protocol,
                family_name: enum_name(&family)?,
                protocol_name: enum_name(&protocol)?,
                first,
                last_window,
                days,
                n,
                windows,
                loss_windows,
                thresholds: thresholds.clone(),
                default: Arc::clone(&inputs.default),
                narrowed: Arc::clone(&inputs.narrowed),
                fresh: inputs.fresh.clone(),
                marks: inputs.marks.clone(),
                boundaries: boundaries
                    .map(|b| b.iter().map(|(k, v)| (k.clone(), *v)).collect())
                    .unwrap_or_default(),
                threads,
            });
            let read_ctx = Arc::clone(&ctx);
            let full = full_pairs.clone();
            read_pair_chunks(
                &full,
                PAIRS_PER_CHUNK,
                CHUNK_CONCURRENCY,
                move |_, chunk| {
                    let ctx = Arc::clone(&read_ctx);
                    let pairs = chunk.to_vec();
                    async move { judge_pair_chunk(ctx, pairs).await }
                },
                |_, _, judged| {
                    for (pair, pair_cells) in judged {
                        cells.insert(pair, pair_cells);
                    }
                    Ok(())
                },
            )
            .await?;
        }
        if !narrow_pairs.is_empty() {
            let cand = candidates.expect("narrow pairs only come from candidates");
            let mut hours: HashMap<PairId, HashSet<i64>> = HashMap::new();
            for pair in &narrow_pairs {
                if let Some(CandidateHours::Hours(h)) = cand.hours_of(pair) {
                    hours.insert(pair.clone(), h.clone());
                }
            }
            let old_counts = load_old_hour_counts(
                store,
                &family,
                &protocol,
                first,
                last_window,
                days,
                &narrow_pairs,
            )
            .await?;
            let ctx = Arc::new(NarrowContext {
                store: Store::clone(store),
                protocol,
                family_name: enum_name(&family)?,
                protocol_name: enum_name(&protocol)?,
                first,
                last_window,
                days,
                n,
                loss_windows,
                thresholds: thresholds.clone(),
                fresh: fresh.clone(),
                default: Arc::clone(&inputs.default),
                stats: cand.stats.clone(),
                old_counts,
                hours,
                wanted: None,
                rolled: crate::history::rolled_through(store).await?,
            });
            let read_ctx = Arc::clone(&ctx);
            let narrow = narrow_pairs.clone();
            read_pair_chunks(
                &narrow,
                PAIRS_PER_CHUNK,
                CHUNK_CONCURRENCY,
                move |_, chunk| {
                    let ctx = Arc::clone(&read_ctx);
                    let pairs = chunk.to_vec();
                    async move { judge_narrow_chunk(ctx, pairs).await }
                },
                |_, _, judged| {
                    for (pair, pair_cells) in judged {
                        let JudgedCells::All(pair_cells) = pair_cells else {
                            unreachable!("a full narrowed read returns whole cells");
                        };
                        cells.insert(pair, pair_cells);
                    }
                    Ok(())
                },
            )
            .await?;
        }
        Ok((SpanStates { fresh, cells }, inputs))
    }
}

/// Reads `pairs` in chunks of `chunk_size`, running at most `concurrency`
/// reads at once on their own Tokio tasks. Each chunk's rows are handed to
/// `process` on this task as soon as they arrive, and dropped before the
/// next result is processed. The always-on [`crate::query::QueryScope`] and
/// optional request timing are captured before spawning and re-entered in
/// every chunk task, so chunk queries keep the request's query ids, deadline
/// and cancellation token even when `server_timing` is off. On the first
/// read/process error or scope cancellation, no further chunk is spawned,
/// the scope's cancellation token is cancelled, sibling tasks are aborted and
/// drained within `cancel_grace_ms` so every sibling [`QueryGuard`] Drop
/// enqueues its exact query id for KILL, and the sibling cancellation is
/// logged.
async fn read_pair_chunks<T, R, F, P>(
    pairs: &[PairId],
    chunk_size: usize,
    concurrency: usize,
    mut read: R,
    mut process: P,
) -> anyhow::Result<()>
where
    T: Send + 'static,
    R: for<'a> FnMut(usize, &'a [PairId]) -> F,
    F: std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
    P: for<'a> FnMut(usize, &'a [PairId], T) -> anyhow::Result<()>,
{
    let chunks: Vec<Vec<PairId>> = pairs.chunks(chunk_size).map(|c| c.to_vec()).collect();
    if chunks.is_empty() {
        return Ok(());
    }
    let concurrency = concurrency.max(1);
    let request_timing = crate::timing::current();
    let scope = crate::query::QueryScope::current().unwrap_or_else(crate::query::fallback_scope);
    let profile = scope.profile();
    struct ChunkSession {
        started: std::time::Instant,
        profile: Arc<crate::triage_profile::Profile>,
    }
    impl Drop for ChunkSession {
        fn drop(&mut self) {
            self.profile
                .record_chunk_session(self.started, std::time::Instant::now());
        }
    }
    let _session = ChunkSession {
        started: std::time::Instant::now(),
        profile: Arc::clone(&profile),
    };
    let grace = scope.cancel_grace();
    let mut tasks: tokio::task::JoinSet<(usize, anyhow::Result<T>)> = tokio::task::JoinSet::new();
    let mut next = 0usize;
    let mut in_flight = 0usize;
    let mut failure: Option<anyhow::Error> = None;

    'chunks: loop {
        while next < chunks.len() && in_flight < concurrency {
            if failure.is_some() || scope.is_cancelled() {
                break;
            }
            let idx = next;
            next += 1;
            in_flight += 1;
            let future = read(idx, &chunks[idx]);
            let timing = request_timing.clone();
            let task_scope = scope.clone();
            tasks.spawn(async move {
                let rows = crate::query::in_scope(
                    task_scope,
                    crate::timing::in_scope(timing, async move { future.await }),
                )
                .await;
                (idx, rows)
            });
        }
        if failure.is_none() && scope.is_cancelled() {
            failure = Some(cancel_reason_error(
                scope
                    .cancel_reason()
                    .unwrap_or(crate::query::CancelReason::Cancelled),
            ));
        }
        if failure.is_some() {
            break 'chunks;
        }
        if in_flight == 0 {
            if next >= chunks.len() {
                break 'chunks;
            }
            continue;
        }
        let idle_slot = in_flight < concurrency;
        let idle_started = std::time::Instant::now();
        let joined = tokio::select! {
            biased;
            joined = tasks.join_next() => joined,
            reason = scope.cancelled() => {
                if idle_slot {
                    crate::triage_profile::record_stage_on(
                        &profile,
                        "chunks.slot_idle",
                        idle_started.elapsed(),
                    );
                }
                if failure.is_none() {
                    failure = Some(cancel_reason_error(reason));
                }
                break 'chunks;
            }
        };
        if idle_slot {
            crate::triage_profile::record_stage_on(
                &profile,
                "chunks.slot_idle",
                idle_started.elapsed(),
            );
        }
        let Some(joined) = joined else {
            break 'chunks;
        };
        in_flight -= 1;
        match joined {
            Ok((idx, result)) => match result {
                Ok(rows) => {
                    if failure.is_none()
                        && let Err(e) = process(idx, &chunks[idx], rows)
                    {
                        failure = Some(e);
                    }
                }
                Err(e) => {
                    if failure.is_none() {
                        failure = Some(e);
                    }
                }
            },
            Err(e) => {
                if failure.is_none() {
                    failure = Some(anyhow::anyhow!("a span row read task failed: {e}"));
                }
            }
        }
        if failure.is_some() {
            break 'chunks;
        }
    }

    if let Some(err) = failure {
        if !scope.is_cancelled() {
            scope.cancel(crate::query::CancelReason::Cancelled);
        }
        let active = scope.active_query_ids().len();
        let siblings = active.max(in_flight);
        tasks.abort_all();
        let drained =
            tokio::time::timeout(grace, async { while tasks.join_next().await.is_some() {} })
                .await
                .is_ok();
        drop(tasks);
        if siblings > 0 || !drained {
            crate::query_log::sibling_cancelled(
                scope.request_id(),
                scope.origin(),
                scope.route(),
                scope.operation(),
                "chunks",
                scope.params(),
                siblings,
                scope
                    .cancel_reason()
                    .map(|r| r.as_str())
                    .unwrap_or("cancelled"),
            );
        }
        return Err(err);
    }
    Ok(())
}

fn cancel_reason_error(reason: crate::query::CancelReason) -> anyhow::Error {
    anyhow::Error::new(match reason {
        crate::query::CancelReason::Deadline => crate::query::StoreError::timeout(),
        crate::query::CancelReason::Cancelled => crate::query::StoreError::cancelled(),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use pingmesh_export::{BUCKETS, Protocol};
    use tokio::sync::{mpsc, oneshot};

    use super::*;
    use crate::config::Thresholds;
    use crate::matrix::{MatrixCell, sparse_p50_ms};

    type Gate = oneshot::Receiver<Result<(), String>>;

    /// A controllable reader: each spawned read announces itself, then
    /// waits on its own oneshot gate until the test releases or fails it.
    struct ReaderState {
        gates: Mutex<HashMap<usize, Gate>>,
        started: mpsc::UnboundedSender<usize>,
        ended: mpsc::UnboundedSender<usize>,
        processed: mpsc::UnboundedSender<usize>,
        active: AtomicUsize,
        max_active: AtomicUsize,
    }

    struct ActiveGuard {
        state: Arc<ReaderState>,
        idx: usize,
    }

    impl ActiveGuard {
        fn enter(state: Arc<ReaderState>, idx: usize) -> Self {
            let active = state.active.fetch_add(1, Ordering::SeqCst) + 1;
            state.max_active.fetch_max(active, Ordering::SeqCst);
            Self { state, idx }
        }
    }

    impl Drop for ActiveGuard {
        fn drop(&mut self) {
            self.state.active.fetch_sub(1, Ordering::SeqCst);
            let _ = self.state.ended.send(self.idx);
        }
    }

    struct Harness {
        state: Arc<ReaderState>,
        senders: Vec<Option<oneshot::Sender<Result<(), String>>>>,
        started: mpsc::UnboundedReceiver<usize>,
        ended: mpsc::UnboundedReceiver<usize>,
        processed: mpsc::UnboundedReceiver<usize>,
    }

    fn make_pairs(n: usize) -> Vec<PairId> {
        (0..n)
            .map(|i| (format!("s{i}"), format!("d{i}")))
            .collect()
    }

    fn row_for(chunk_idx: usize, (source, destination): &PairId) -> SparseMinuteRow {
        let i: usize = source.trim_start_matches('s').parse().unwrap();
        let bucket = (5 + (i + chunk_idx) % 20) as u64;
        SparseMinuteRow {
            source: source.clone(),
            destination: destination.clone(),
            start: 60,
            sent: 10,
            answered: if i.is_multiple_of(7) { 9 } else { 10 },
            hist_len: BUCKETS as u32,
            nonzero: vec![(bucket << 32) | 10],
        }
    }

    type ChunkFuture = std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<Vec<SparseMinuteRow>>> + Send>,
    >;

    fn harness(chunks: usize) -> Harness {
        let mut gates = HashMap::new();
        let mut senders = Vec::with_capacity(chunks);
        for idx in 0..chunks {
            let (tx, rx) = oneshot::channel();
            gates.insert(idx, rx);
            senders.push(Some(tx));
        }
        let (started_tx, started) = mpsc::unbounded_channel();
        let (ended_tx, ended) = mpsc::unbounded_channel();
        let (processed_tx, processed) = mpsc::unbounded_channel();
        let state = Arc::new(ReaderState {
            gates: Mutex::new(gates),
            started: started_tx,
            ended: ended_tx,
            processed: processed_tx,
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
        });
        Harness {
            state,
            senders,
            started,
            ended,
            processed,
        }
    }

    fn make_reader(
        state: Arc<ReaderState>,
    ) -> impl for<'a> FnMut(usize, &'a [PairId]) -> ChunkFuture {
        move |idx: usize, chunk: &[PairId]| {
            let rx = state
                .gates
                .lock()
                .unwrap()
                .remove(&idx)
                .expect("a gate per chunk");
            let chunk = chunk.to_vec();
            let state = Arc::clone(&state);
            Box::pin(async move {
                let _guard = ActiveGuard::enter(Arc::clone(&state), idx);
                let _ = state.started.send(idx);
                match rx.await.map_err(|_| anyhow::anyhow!("gate closed"))? {
                    Ok(()) => Ok(chunk.iter().map(|p| row_for(idx, p)).collect()),
                    Err(msg) => Err(anyhow::anyhow!("{msg}")),
                }
            })
        }
    }

    fn cell_for(pair: &PairId, row: &SparseMinuteRow, thresholds: &Thresholds) -> MatrixCell {
        MatrixCell::of_pair_sparse(
            pair.1.clone(),
            true,
            Some((row.sent, row.answered, row.nonzero.as_slice(), row.hist_len)),
            None,
            None,
            thresholds,
            Protocol::Tcp,
        )
    }

    #[tokio::test]
    async fn chunks_complete_out_of_order_with_bounded_reads_and_identical_cells() {
        // 130 Pairs is five chunks at 32 Pairs: the first four run at once,
        // and the fifth is spawned only as a slot is freed.
        let pairs = make_pairs(130);
        let mut h = harness(5);
        let reader = make_reader(Arc::clone(&h.state));
        let capture = Arc::clone(&h.state);
        let thresholds = Thresholds::default();
        let mut cells: HashMap<PairId, MatrixCell> = HashMap::new();
        let process = |idx: usize, chunk: &[PairId], rows: Vec<SparseMinuteRow>| {
            let mut by_pair: HashMap<PairId, SparseMinuteRow> = rows
                .into_iter()
                .map(|r| ((r.source.clone(), r.destination.clone()), r))
                .collect();
            for pair in chunk {
                let row = by_pair.remove(pair).expect("a row per pair");
                cells.insert(pair.clone(), cell_for(pair, &row, &thresholds));
            }
            let _ = capture.processed.send(idx);
            Ok(())
        };

        let control = async {
            let mut initial = Vec::new();
            for _ in 0..4 {
                initial.push(h.started.recv().await.unwrap());
            }
            initial.sort();
            assert_eq!(initial, [0, 1, 2, 3]);
            assert_eq!(h.state.active.load(Ordering::SeqCst), 4);
            assert_eq!(h.state.max_active.load(Ordering::SeqCst), 4);

            // Complete chunk 2 before the others: it frees the slot that
            // starts chunk 4, all while chunks 0, 1 and 3 are still open.
            h.senders[2].take().unwrap().send(Ok(())).unwrap();
            assert_eq!(h.processed.recv().await.unwrap(), 2);
            assert_eq!(h.started.recv().await.unwrap(), 4);
            assert_eq!(h.state.max_active.load(Ordering::SeqCst), 4);

            let mut order = vec![2];
            h.senders[4].take().unwrap().send(Ok(())).unwrap();
            assert_eq!(h.processed.recv().await.unwrap(), 4);
            order.push(4);
            for idx in [3, 1, 0] {
                h.senders[idx].take().unwrap().send(Ok(())).unwrap();
                assert_eq!(h.processed.recv().await.unwrap(), idx);
                order.push(idx);
            }
            assert_eq!(order, [2, 4, 3, 1, 0]);
            order
        };

        let (read, order) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                read_pair_chunks(&pairs, 32, 4, reader, process),
                control
            )
        })
        .await
        .expect("the controlled reads did not finish");
        read.expect("all chunks read");
        assert_eq!(order, [2, 4, 3, 1, 0]);
        assert_eq!(h.state.max_active.load(Ordering::SeqCst), 4);
        assert_eq!(h.state.active.load(Ordering::SeqCst), 0);

        // Cells from the out-of-order chunks equal the sequential cells.
        let expected: HashMap<PairId, MatrixCell> = pairs
            .iter()
            .map(|pair| {
                let i: usize = pair.0.trim_start_matches('s').parse().unwrap();
                let chunk_idx = i / 32;
                let row = row_for(chunk_idx, pair);
                (pair.clone(), cell_for(pair, &row, &thresholds))
            })
            .collect();
        assert_eq!(cells.len(), pairs.len());
        assert_eq!(cells, expected);
    }

    #[tokio::test]
    async fn a_failed_chunk_aborts_the_other_reads_promptly() {
        let pairs = make_pairs(160); // five chunks
        let mut h = harness(5);
        let reader = make_reader(Arc::clone(&h.state));
        let capture = Arc::clone(&h.state);
        let mut processed = Vec::new();
        let process = |idx: usize, _chunk: &[PairId], _rows: Vec<SparseMinuteRow>| {
            processed.push(idx);
            let _ = capture.processed.send(idx);
            Ok(())
        };

        let control = async {
            let mut initial = Vec::new();
            for _ in 0..4 {
                initial.push(h.started.recv().await.unwrap());
            }
            initial.sort();
            assert_eq!(initial, [0, 1, 2, 3]);

            // Fail chunk 1 while the other three are still waiting.
            h.senders[1]
                .take()
                .unwrap()
                .send(Err("boom".into()))
                .unwrap();

            // All four initial reads end: chunk 1 by failing, the other
            // three by being aborted, and chunk 4 never starts.
            let mut ended = Vec::new();
            for _ in 0..4 {
                ended.push(h.ended.recv().await.unwrap());
            }
            ended.sort();
            assert_eq!(ended, [0, 1, 2, 3]);
            assert!(h.started.try_recv().is_err(), "no chunk should be refilled");
            assert!(h.processed.try_recv().is_err());
        };

        let (read, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                read_pair_chunks(&pairs, 32, 4, reader, process),
                control
            )
        })
        .await
        .expect("the failed read did not stop promptly");
        let err = read.unwrap_err().to_string();
        assert!(err.contains("boom"), "{err}");
        assert!(processed.is_empty());
        assert_eq!(h.state.active.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn packed_slide_updates_match_dense_and_clamp_negative_counts() {
        let buckets = pingmesh_export::BUCKETS;
        let dense_add: Vec<u32> = (0..buckets)
            .map(|i| if i % 17 == 0 { (i % 7 + 1) as u32 } else { 0 })
            .collect();
        let packed: Vec<u64> = dense_add
            .iter()
            .enumerate()
            .filter(|(_, c)| **c > 0)
            .map(|(i, c)| ((i as u64) << 32) | u64::from(*c))
            .collect();
        let mut dense_slide: Vec<i64> = vec![0; buckets];
        let mut sparse_slide = vec![0; buckets];
        // A negative slide: subtract a Window the Baseline never added.
        for i in 0..buckets {
            dense_slide[i] -= i64::from(dense_add[i]);
        }
        add_hist_packed(&mut sparse_slide, &packed, -1);
        assert_eq!(sparse_slide, dense_slide);
        assert_eq!(p50_of(&dense_slide), None);
        assert_eq!(p50_of(&sparse_slide), p50_of(&dense_slide));
        // Then add two Windows: negative buckets clamp to zero for both.
        for i in 0..buckets {
            dense_slide[i] += i64::from(dense_add[i]);
            dense_slide[i] += i64::from(dense_add[i]);
        }
        add_hist_packed(&mut sparse_slide, &packed, 1);
        add_hist_packed(&mut sparse_slide, &packed, 1);
        assert_eq!(sparse_slide, dense_slide);
        assert_eq!(p50_of(&sparse_slide), sparse_p50_ms(&packed));
    }

    #[test]
    fn span_validation_rejects_malformed_sparse_rows_before_judgment() {
        let buckets = pingmesh_export::BUCKETS;
        let valid = vec![(230u64 << 32) | 20];
        validate_packed(&valid, buckets as u64, 20, buckets, "span row").unwrap();
        validate_packed(&[], 0, 0, buckets, "span row").unwrap();

        for (nonzero, hist_len, answered) in [
            // Wrong hist_len.
            (valid.clone(), 467u64, 20u64),
            // Out-of-range bucket.
            (vec![((buckets as u64 + 1) << 32) | 20], buckets as u64, 20),
            // Not strictly ascending.
            (
                vec![(230u64 << 32) | 20, (230u64 << 32) | 5],
                buckets as u64,
                25,
            ),
            // Zero count in a packed bucket.
            (vec![(230u64 << 32) | 0], buckets as u64, 0),
            // Empty histogram with answered pings.
            (vec![], 0, 20),
        ] {
            let err = validate_packed(&nonzero, hist_len, answered, buckets, "span row")
                .unwrap_err()
                .to_string();
            assert!(err.contains("span row"), "{err}");
        }
    }
}
