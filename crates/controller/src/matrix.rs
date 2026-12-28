//! The Matrix model: what the JSON endpoint returns and the HTML view renders.
//!
//! JSON shape of `GET /api/matrix?family=ipv4&protocol=tcp` (both optional,
//! defaults IPv4 and TCP; `family` is `ipv4|ipv6`, `protocol` is
//! `tcp|icmp|payload`; add `window=<unix seconds>` or
//! `at=YYYY-MM-DDTHH:MM` (UTC) for a past Window, see
//! [`crate::navigation`]):
//!
//! ```json
//! {
//!   "family": "ipv4",
//!   "protocol": "tcp",
//!   "window_start": 1766102400,
//!   "probes": ["ams", "fra"],
//!   "groups": [ { "continent": "Europe", "probes": ["ams", "fra"] } ],
//!   "host_suspect": [ { "probe": "ams", "steal_pct": 35.0 } ],
//!   "clock_suspect": [ { "probe": "fra", "clock_offset_ms": 12.5 } ],
//!   "rows": [
//!     { "source": "ams",
//!       "cells": [
//!         { "destination": "ams", "state": "no_data",  "level": null,     "p50_ms": null,   "baseline_ms": null,   "sent": 0,  "answered": 0 },
//!         { "destination": "fra", "state": "degraded", "level": "yellow", "p50_ms": 30.28, "baseline_ms": 19.978, "sent": 60, "answered": 60 }
//!       ] },
//!     { "source": "fra",
//!       "cells": [
//!         { "destination": "ams", "state": "unreachable", "level": null, "p50_ms": null, "baseline_ms": 6.1, "sent": 60, "answered": 0 },
//!         { "destination": "fra", "state": "no_data",     "level": null, "p50_ms": null, "baseline_ms": null, "sent": 0, "answered": 0 }
//!       ] }
//!   ]
//! }
//! ```
//!
//! - `window_start`: the Window shown, Unix seconds. By default the current
//!   Window: the latest Window
//!   that ended at least the arrival grace ago by the Clock. The arrival
//!   grace is `collector.interval_secs` + `ssh.command_timeout_secs` + 5 s (30 s by default), so a
//!   collection round has run since the Window ended and a Probe is not
//!   shown Stale just because its pull had not come round yet.
//! - `probes`: every configured Probe (by Metro), grouped by continent:
//!   Metros alphabetical within each continent, continents in the fixed
//!   canonical order, Probes without a continent last (see
//!   [`crate::order`]). `rows` are source Probes and each row's `cells` are
//!   destination Probes, both in that order, so the Matrix is always square.
//! - `groups`: the same Metros by continent (`continent` is `null` for the
//!   last group of Probes without one).
//! - `host_suspect`: the Probes whose CPU steal in `window_start` was over
//!   `thresholds.host_suspect_steal_pct` (10 by default), with that steal.
//!   Each one's row and column are flagged. It is a flag on top of the
//!   cells, never a state: every cell is as it would be without it. A Probe
//!   that sent no health for the Window is not flagged. See
//!   [`crate::health`].
//! - `clock_suspect`: the Probes whose reported clock offset in
//!   `window_start` was over `thresholds.clock_suspect_offset_ms` (5 ms by
//!   default) in magnitude, with that offset (signed; positive is ahead).
//!   Each one's row and column are flagged. Like Host-suspect it is a flag
//!   on top of the cells, never a state, and it changes no Pair's
//!   round-trip time, loss or state; it withholds only the absolute
//!   one-way delay of every Pair touching it (ADR-0015). A Probe with no
//!   clock-offset reading for the Window is not flagged. See
//!   [`crate::health`].
//! - `state`: `not_applicable`, `stale`, `unreachable`, `degraded`,
//!   `healthy` or `no_data`, checked in that order (see [`crate::state`]).
//!   - `not_applicable`: in the IPv6 Matrix, the source or destination Probe
//!     has no IPv6 address (see the config), so this is not a Pair of the
//!     Mesh, whatever was measured. Never shown as Unreachable or Stale. Not
//!     a Pair state.
//!   - `stale`: this Controller has no Window from the source Probe for
//!     `window_start`, whatever the reason (a failed pull, a Probe that
//!     never answered). The Pair's state is unknown, not a network fault.
//!     The whole row is Stale except its own diagonal cell; the Probe's
//!     column still shows what the other Probes measured.
//!   - `unreachable`: Pings were sent and none were answered.
//!   - `degraded`: the p50 drifted from the Baseline, or loss is high;
//!     `level` says how far.
//!   - `healthy`: Pings were answered, latency and loss are near normal.
//!   - `no_data`: the source Probe has a Window, but it holds nothing for
//!     this Pair, Mesh or protocol; also a Probe's own diagonal cell. Not a
//!     Pair state.
//! - `level`: `yellow` or `red` when `degraded`, otherwise `null`.
//! - `p50_ms`: see [`p50_ms`]; `null` when nothing was answered.
//! - `loss_windows`, `loss_sent`, `loss_answered`: the span loss is judged
//!   over. Loss is `1 - loss_answered / loss_sent`. For TCP and ICMP it is
//!   summed over the shown Window and the previous `thresholds.loss_windows`
//!   minus 1 (default 15, about 900 Pings); Payload Pings run about 6 per Window,
//!   so theirs is summed over `thresholds.payload_loss_windows` (default 10,
//!   about 60 Pings). `loss_windows` counts the Windows in the span that hold
//!   Pings for the Pair; `sent` and `answered` are the shown Window's own.
//!   Unreachable (`sent` > 0, `answered` == 0) and latency stay per Window.
//!   Absent in older JSON (read as 0); 0 on cells that were not measured.
//! - `baseline_ms`: the Pair's Baseline, the p50 of its merged histograms
//!   over the trailing `thresholds.baseline_days` (7) before `window_start`;
//!   `null` when it has none (no answered Pings in that time), in which case
//!   only loss can make it `degraded`. Only set on measured cells. A Rebuild
//!   of either Probe restarts the Pair's Baseline (see [`crate::rebuild`]):
//!   for 24 h after it `baseline_ms` is `null`, and then it merges only
//!   Windows from after the Rebuild.

use pingmesh_export::{BUCKETS, Family, Protocol, bucket_lower_us, bucket_upper_us};
use serde::{Deserialize, Serialize};

use crate::config::Thresholds;
use crate::state::{Judgement, Level, Reading, judge};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Matrix {
    pub family: Family,
    pub protocol: Protocol,
    /// Start of the Window shown, Unix seconds.
    pub window_start: i64,
    /// Every configured Probe's Metro, grouped by continent (see
    /// [`crate::order`]): the same order in every view.
    pub probes: Vec<String>,
    /// The same Metros by continent, in the same order.
    #[serde(default)]
    pub groups: Vec<crate::order::MetroGroup>,
    /// The Probes that are Host-suspect in this Window (CPU steal over the
    /// threshold), in `probes` order: the flag applies to the Probe's row
    /// and its column. It does not change any Pair's state.
    #[serde(default)]
    pub host_suspect: Vec<crate::health::HostSuspect>,
    /// The Probes that are Clock-suspect in this Window (clock offset over
    /// the threshold in magnitude), in `probes` order: the flag applies to
    /// the Probe's row and its column. It leaves every Pair's state alone.
    #[serde(default)]
    pub clock_suspect: Vec<crate::health::ClockSuspect>,
    /// One row per source Probe, in `probes` order.
    pub rows: Vec<MatrixRow>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MatrixRow {
    pub source: String,
    /// One cell per destination Probe, in `probes` order.
    pub cells: Vec<MatrixCell>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MatrixCell {
    pub destination: String,
    pub state: CellState,
    /// How Degraded: only set when `state` is Degraded.
    pub level: Option<Level>,
    pub p50_ms: Option<f64>,
    pub baseline_ms: Option<f64>,
    pub sent: u32,
    pub answered: u32,
    /// What loss was judged over: the Pings sent and answered in the
    /// `loss_windows` Windows up to and including this one that hold Pings
    /// for the Pair: up to `thresholds.loss_windows` for TCP and ICMP, up to
    /// `thresholds.payload_loss_windows` for Payload.
    /// 0 on cells that were not measured.
    #[serde(default)]
    pub loss_windows: u32,
    #[serde(default)]
    pub loss_sent: u64,
    #[serde(default)]
    pub loss_answered: u64,
    /// `false` while the span holds fewer Pings than
    /// `thresholds.loss_min_pings`: the counts are shown but say nothing
    /// yet, so loss colours nothing (a Pair's first minutes, or after a gap).
    #[serde(default = "yes")]
    pub loss_judged: bool,
    /// `false` when the span's loss is over the limit but no Ping was lost
    /// in the last `thresholds.loss_recent_windows` Windows: the burst is
    /// over, so it no longer colours the cell.
    #[serde(default = "yes")]
    pub loss_recent: bool,
    /// Loss is over the yellow limit and counts (judged and recent): what
    /// makes a cell lossy for the Problems view.
    #[serde(default)]
    pub loss_over_yellow: bool,
    /// Loss is over the red limit and counts (judged and recent). Internal
    /// to the Problems view's cause classification; not serialized, so the
    /// Matrix JSON shape is unchanged (ADR-0020).
    #[serde(default, skip_serializing)]
    pub loss_over_red: bool,
}

fn yes() -> bool {
    true
}

/// A Pair's state in one Window.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CellState {
    /// One of the two Probes has no address in this Mesh, so there is no
    /// Pair. Checked first. Not a Pair state.
    NotApplicable,
    /// No Window from the source Probe: the state is unknown. Checked before
    /// every other state.
    Stale,
    /// Pings were sent and none were answered.
    Unreachable,
    /// Pings were answered, but latency drifted from the Baseline or loss
    /// is high. Comes with a [`Level`].
    Degraded,
    /// Pings were answered; latency and loss are close to the Baseline.
    Healthy,
    /// The source Probe's Window holds nothing for this Pair. Not a Pair state.
    NoData,
}

impl MatrixCell {
    /// A cell with no measurements.
    fn empty(destination: String, state: CellState) -> Self {
        Self {
            destination,
            state,
            level: None,
            p50_ms: None,
            baseline_ms: None,
            sent: 0,
            answered: 0,
            loss_windows: 0,
            loss_sent: 0,
            loss_answered: 0,
            loss_judged: true,
            loss_recent: true,
            loss_over_yellow: false,
            loss_over_red: false,
        }
    }

    /// A Probe's own diagonal cell: not a Pair.
    pub(crate) fn own(destination: String) -> Self {
        Self::empty(destination, CellState::NoData)
    }

    /// A cell whose source or destination has no address in this Mesh.
    pub(crate) fn not_applicable(destination: String) -> Self {
        Self::empty(destination, CellState::NotApplicable)
    }

    /// A synthetic cell for a Window the narrowed day read did not judge:
    /// Stale, NoData or Healthy, guaranteed not bad by the first pass.
    /// Its tones drive Episode strips; `problem_pair` only reads a
    /// candidate Window's judged cell (an Episode's worst Window).
    pub(crate) fn synthesized(destination: String, state: CellState) -> Self {
        Self::empty(destination, state)
    }

    /// The cell for one Pair in one Window. `source_has_window`: this
    /// Controller has the source Probe's Window. `counts`: the Pair's stored
    /// (sent, answered, histogram), if any. `baseline_ms`: its Baseline.
    pub(crate) fn of_pair(
        destination: String,
        source_has_window: bool,
        counts: Option<(u32, u32, &[u32])>,
        baseline_ms: Option<f64>,
        loss: Option<LossSpan>,
        thresholds: &Thresholds,
        protocol: Protocol,
    ) -> Self {
        // Stale is checked before every other state.
        if !source_has_window {
            return Self::empty(destination, CellState::Stale);
        }
        let Some((sent, answered, histogram)) = counts.filter(|(sent, _, _)| *sent > 0) else {
            return Self::empty(destination, CellState::NoData);
        };
        Self::from_reading(
            destination,
            sent,
            answered,
            p50_ms(histogram),
            baseline_ms,
            loss,
            thresholds,
            protocol,
        )
    }

    /// The cell for one Pair in one Window when the histogram came over the
    /// sparse wire: `packed` holds one `(bucket << 32) | count` per non-zero
    /// bucket, in ascending bucket order, and `hist_len` is the dense array
    /// length (0 or `BUCKETS`) the row declared. Same result as
    /// [`Self::of_pair`] on the dense histogram.
    pub(crate) fn of_pair_sparse(
        destination: String,
        source_has_window: bool,
        counts: Option<(u32, u32, &[u64], u32)>,
        baseline_ms: Option<f64>,
        loss: Option<LossSpan>,
        thresholds: &Thresholds,
        protocol: Protocol,
    ) -> Self {
        if !source_has_window {
            return Self::empty(destination, CellState::Stale);
        }
        let Some((sent, answered, packed, hist_len)) = counts.filter(|(sent, _, _, _)| *sent > 0)
        else {
            return Self::empty(destination, CellState::NoData);
        };
        let p50 = if hist_len == 0 {
            None
        } else {
            sparse_p50_ms(packed)
        };
        Self::from_reading(
            destination,
            sent,
            answered,
            p50,
            baseline_ms,
            loss,
            thresholds,
            protocol,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn from_reading(
        destination: String,
        sent: u32,
        answered: u32,
        p50_ms: Option<f64>,
        baseline_ms: Option<f64>,
        loss: Option<LossSpan>,
        thresholds: &Thresholds,
        protocol: Protocol,
    ) -> Self {
        // Without a span, the shown Window alone.
        let loss = loss.unwrap_or(LossSpan {
            sent: sent.into(),
            answered: answered.into(),
            windows: 1,
            recent_lost: 0,
        });
        let reading = Reading {
            answered,
            loss_sent: loss.sent,
            loss_answered: loss.answered,
            min_sent: thresholds.loss_min_pings_for(protocol),
            recent_lost: (thresholds.loss_recent_windows_for(protocol) > 0)
                .then_some(loss.recent_lost),
            loss_factor: thresholds.loss_factor_for(protocol),
            p50_ms,
            baseline_ms,
        };
        let (state, level) = match judge(&reading, thresholds) {
            Judgement::Unreachable => (CellState::Unreachable, None),
            Judgement::Degraded(level) => (CellState::Degraded, Some(level)),
            Judgement::Healthy => (CellState::Healthy, None),
        };
        Self {
            destination,
            state,
            level,
            p50_ms: reading.p50_ms,
            baseline_ms,
            sent,
            answered,
            loss_windows: loss.windows,
            loss_sent: loss.sent,
            loss_answered: loss.answered,
            loss_judged: loss.sent >= reading.min_sent,
            // Over the limit on the span alone, but nothing lost lately.
            loss_recent: !(crate::state::loss_over(&reading, thresholds.yellow_loss_pct, false)
                && !crate::state::loss_over(&reading, thresholds.yellow_loss_pct, true)),
            loss_over_yellow: crate::state::loss_over(&reading, thresholds.yellow_loss_pct, true),
            loss_over_red: crate::state::loss_over(&reading, thresholds.red_loss_pct, true),
        }
    }
}

/// The p50 of a sparse histogram packed as `(bucket << 32) | count` in
/// ascending bucket order, or `None` when every count is zero. Produces the
/// same bucket [`median_bucket`] would on the dense array.
pub(crate) fn sparse_p50_ms(packed: &[u64]) -> Option<f64> {
    let mut total = 0u64;
    for p in packed {
        total += *p & 0xffff_ffff;
    }
    if total == 0 {
        return None;
    }
    let rank = total.div_ceil(2);
    let mut seen = 0u64;
    for p in packed {
        let count = *p & 0xffff_ffff;
        if count == 0 {
            continue;
        }
        seen += count;
        if seen >= rank {
            let bucket = usize::try_from(*p >> 32).ok()?;
            if bucket >= BUCKETS {
                return None;
            }
            return Some(bucket_p50_ms(bucket));
        }
    }
    None
}

/// A Pair's counts summed over the Windows its loss is judged over.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LossSpan {
    pub sent: u64,
    pub answered: u64,
    pub windows: u32,
    /// Pings lost in the span's last `loss_recent_windows` Windows.
    pub recent_lost: u64,
}

/// The p50 RTT in ms from an RTT histogram, or `None` if it is empty.
///
/// With `n` answered Pings, the p50 is the RTT of the `ceil(n / 2)`-th
/// fastest (the lower median). Within the bucket holding it, the value is
/// the bucket's geometric midpoint `sqrt(lower * upper)`, which is within 5%
/// of any RTT in a 2%-wide bucket (so within 1%). Two edge buckets have no finite
/// midpoint: bucket 0 (below 100 µs) reports half its upper edge, and the
/// open-ended last bucket reports its lower edge. Rounded to the µs.
pub fn p50_ms<C: Copy + Into<u64>>(histogram: &[C]) -> Option<f64> {
    median_bucket(histogram).map(bucket_p50_ms)
}

/// The bucket holding the median of `histogram` (the same rank and
/// lower-median choice [`p50_ms`] uses), or `None` for an empty one.
/// Callers that need to know *which* bucket the median is in — bucket 0
/// cannot be told from a negative reading clamped to zero — use this;
/// [`p50_ms`] alone has already lost that fact.
pub(crate) fn median_bucket<C: Copy + Into<u64>>(histogram: &[C]) -> Option<usize> {
    let n: u64 = histogram.iter().map(|&c| c.into()).sum();
    if n == 0 {
        return None;
    }
    let rank = n.div_ceil(2);
    let mut seen = 0u64;
    histogram.iter().position(|&c| {
        seen += c.into();
        seen >= rank
    })
}

/// What [`p50_ms`] reports for a p50 that falls in `bucket`: the bucket's
/// geometric midpoint in ms, rounded to the µs. It rises with the bucket,
/// so comparing buckets compares the p50s they stand for.
pub(crate) fn bucket_p50_ms(bucket: usize) -> f64 {
    let us = if bucket == 0 {
        bucket_upper_us(0) / 2.0
    } else if bucket + 1 >= BUCKETS {
        bucket_lower_us(bucket)
    } else {
        (bucket_lower_us(bucket) * bucket_upper_us(bucket)).sqrt()
    };
    us.round() / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Thresholds;

    #[test]
    fn loss_over_red_is_internal_and_false_on_unmeasured_cells() {
        let unmeasured = [
            MatrixCell::empty("dst".into(), CellState::NoData),
            MatrixCell::own("dst".into()),
            MatrixCell::not_applicable("dst".into()),
            MatrixCell::synthesized("dst".into(), CellState::Stale),
        ];
        for cell in unmeasured {
            assert!(!cell.loss_over_red, "{cell:?}");
            let json = serde_json::to_string(&cell).unwrap();
            assert!(!json.contains("loss_over_red"), "{json}");
        }

        let t = Thresholds {
            loss_windows: 1,
            ..Default::default()
        };
        // 3% loss > red 1%: parsed from a sparse/empty histogram, judged by
        // loss alone on a cell with no Baseline.
        let red_loss = MatrixCell::of_pair(
            "dst".into(),
            true,
            Some((100, 97, &[])),
            None,
            None,
            &t,
            Protocol::Tcp,
        );
        assert_eq!(red_loss.level, Some(Level::Red), "{red_loss:?}");
        assert!(red_loss.loss_over_red);
        let json = serde_json::to_string(&red_loss).unwrap();
        assert!(!json.contains("loss_over_red"), "{json}");

        // 1% is over yellow 0.5% but not over red 1% (strictly greater).
        let yellow_loss = MatrixCell::of_pair(
            "dst".into(),
            true,
            Some((100, 99, &[])),
            None,
            None,
            &t,
            Protocol::Tcp,
        );
        assert_eq!(yellow_loss.level, Some(Level::Yellow), "{yellow_loss:?}");
        assert!(!yellow_loss.loss_over_red);
    }

    fn next_u64(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *state >> 33
    }

    fn pack_dense(dense: &[u32]) -> Vec<u64> {
        dense
            .iter()
            .enumerate()
            .filter(|(_, c)| **c > 0)
            .map(|(i, c)| ((i as u64) << 32) | u64::from(*c))
            .collect()
    }

    /// Deterministic randomized equivalence: the sparse judgment and p50
    /// match the dense ones across empty, full, sparse, Stale, loss and
    /// rebuilt-Baseline inputs (a Baseline from a negative slide is passed
    /// as `baseline_ms` the same way to both paths).
    #[test]
    fn sparse_judgment_matches_dense_across_histograms_and_contexts() {
        let buckets = BUCKETS;
        let thresholds = Thresholds::default();
        let mut state = 0x5eed_u64;

        // Named edge cases first: empty, full, sparse, Stale, loss and a
        // rebuilt Baseline.
        let mut edge = Vec::new();
        edge.push((Some((0u32, 0u32, Vec::new())), true, None, None));
        edge.push((Some((20, 20, vec![0; buckets])), true, None, None));
        edge.push((Some((20, 0, Vec::new())), true, None, None));
        edge.push((Some((20, 20, vec![1; buckets])), false, None, None));
        let mut sparse = vec![0u32; buckets];
        sparse[230] = 20;
        edge.push((
            Some((20, 20, sparse)),
            true,
            Some(LossSpan {
                sent: 300,
                answered: 280,
                windows: 15,
                recent_lost: 4,
            }),
            Some(12.5),
        ));
        edge.push((None, true, None, Some(5.0)));
        for (counts, fresh, loss, baseline) in edge {
            let protocol = Protocol::Tcp;
            let dense_counts = counts
                .as_ref()
                .map(|(s, a, h)| (*s, *a, h.as_slice()));
            let (packed, hist_len) = match &counts {
                Some((_, _, h)) => (pack_dense(h), h.len() as u32),
                None => (Vec::new(), 0),
            };
            let sparse_counts = counts
                .as_ref()
                .map(|(s, a, _)| (*s, *a, packed.as_slice(), hist_len));
            assert_eq!(
                MatrixCell::of_pair_sparse(
                    "dst".into(),
                    fresh,
                    sparse_counts,
                    baseline,
                    loss,
                    &thresholds,
                    protocol,
                ),
                MatrixCell::of_pair(
                    "dst".into(),
                    fresh,
                    dense_counts,
                    baseline,
                    loss,
                    &thresholds,
                    protocol,
                ),
            );
        }

        for round in 0..300 {
            let mut dense = vec![0u32; buckets];
            let mode = round % 4;
            match mode {
                0 => {} // empty
                1 => {
                    for i in 0..buckets {
                        if next_u64(&mut state) % 5 == 0 {
                            dense[i] = (next_u64(&mut state) % 50) as u32 + 1;
                        }
                    }
                }
                2 => {
                    // Sparse: a handful of non-zero buckets.
                    for _ in 0..(1 + next_u64(&mut state) % 5) {
                        dense[(next_u64(&mut state) as usize) % buckets] =
                            (next_u64(&mut state) % 20) as u32 + 1;
                    }
                }
                _ => {
                    for i in 0..buckets {
                        dense[i] = (next_u64(&mut state) % 7) as u32;
                    }
                }
            }
            let packed = pack_dense(&dense);
            assert_eq!(p50_ms(&dense), sparse_p50_ms(&packed));
            let hist_len = if mode == 0 && next_u64(&mut state) % 2 == 0 {
                0
            } else {
                buckets as u32
            };
            let dense_h: &[u32] = if hist_len == 0 { &[] } else { &dense };
            let packed_h: &[u64] = if hist_len == 0 { &[] } else { &packed };
            let answered = if hist_len == 0 {
                0
            } else {
                next_u64(&mut state) as u32 % 100
            };
            let sent = answered + next_u64(&mut state) as u32 % 50;
            let fresh = mode != 3 || next_u64(&mut state) % 2 == 0;
            let baseline = match next_u64(&mut state) % 3 {
                0 => None,
                _ => Some((next_u64(&mut state) % 100) as f64 / 2.0),
            };
            let loss = (round % 2 == 0).then(|| LossSpan {
                sent: u64::from(sent) + next_u64(&mut state) % 400,
                answered: u64::from(answered) + next_u64(&mut state) % 200,
                windows: 1 + (next_u64(&mut state) % 15) as u32,
                recent_lost: next_u64(&mut state) % 10,
            });
            let protocol = Protocol::KNOWN[(round / 4) % Protocol::KNOWN.len()];
            assert_eq!(
                MatrixCell::of_pair_sparse(
                    "dst".into(),
                    fresh,
                    Some((sent, answered, packed_h, hist_len)),
                    baseline,
                    loss,
                    &thresholds,
                    protocol,
                ),
                MatrixCell::of_pair(
                    "dst".into(),
                    fresh,
                    Some((sent, answered, dense_h)),
                    baseline,
                    loss,
                    &thresholds,
                    protocol,
                ),
                "round {round} mode {mode}",
            );
        }
    }
}
