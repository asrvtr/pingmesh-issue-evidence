//! The state engine: a Pair's state in one Window (spec, "State engine
//! rules"; ADR-0004).
//!
//! The checks run in this order:
//!
//! 1. **Stale:** this Controller has no Window from the source Probe.
//! 2. **Unreachable:** Pings were sent and none were answered.
//! 3. **Degraded:** red if p50 > Baseline + max(25%, 15 ms) or loss > 1%
//!    (loss is summed over the trailing `loss_windows`, 15 by default, and
//!    for Payload `payload_loss_windows`; ADR-0008); otherwise yellow if
//!    p50 > Baseline + max(10%, 5 ms) or loss > 0.5%.
//!    With no Baseline only loss counts.
//! 4. **Healthy:** otherwise.
//!
//! The limits are [`Thresholds`] from the config. Latency is compared using
//! the p50s as the Matrix reports them (rounded to the µs).
//!
//! **Baseline:** the p50 of the Pair's histograms merged over a
//! [`BaselineSpan`]: by default the trailing `baseline_days` (7) of Windows
//! before the one being judged. The current Window is not part of its own
//! Baseline.
//!
//! **Rebuild:** a Pair's Baseline restarts at the later of its two Probes'
//! last Rebuilds ([`BaselineSpan::after_rebuild`]): Windows before it are
//! left out, and for 24 h after it there is no Baseline at all, so only
//! loss counts. A past Window is judged by the Rebuilds that had happened
//! by then.
//!
//! **Resolution:** RTTs reach the Controller as 2%-wide histogram buckets
//! (`pingmesh_export::BUCKETS`), well inside the 10% yellow limit: the p50
//! is within 1% of the true value, so a rise just under 10% (+8% is four
//! buckets, and the estimate is off by at most 1% either way) stays
//! Healthy and one clearly over it (+12.5%) is yellow.

use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::config::Thresholds;

/// How Degraded a Pair is.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Yellow,
    Red,
}

/// The Windows (by start, Unix seconds) a Baseline is merged from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BaselineSpan(pub Range<i64>);

/// For this long after a Rebuild a Pair has no Baseline, so only loss can
/// make it Degraded (spec, "State engine rules"; ADR-0004).
pub(crate) const REBUILD_LOSS_ONLY_SECS: i64 = 24 * 3600;

impl BaselineSpan {
    /// The default span for the Window at `window_start`: the trailing
    /// `thresholds.baseline_days`, up to but not including that Window.
    pub fn trailing(window_start: i64, thresholds: &Thresholds) -> Self {
        let days = i64::from(thresholds.baseline_days);
        Self(window_start - days * 86_400..window_start)
    }

    /// The span for a Pair whose Probes were last rebuilt (the later of
    /// the two) at `rebuilt_at`, at or before the Window: Windows before
    /// the Rebuild are left out, so the span starts there if that is
    /// later than the trailing span's start. `None` for the first
    /// [`REBUILD_LOSS_ONLY_SECS`] after the Rebuild: there is no Baseline,
    /// and only loss counts (judge with `baseline_ms = None`).
    pub fn after_rebuild(
        window_start: i64,
        thresholds: &Thresholds,
        rebuilt_at: Option<i64>,
    ) -> Option<Self> {
        let trailing = Self::trailing(window_start, thresholds);
        let Some(rebuilt_at) = rebuilt_at else {
            return Some(trailing);
        };
        if window_start < rebuilt_at + REBUILD_LOSS_ONLY_SECS {
            return None;
        }
        Some(Self(trailing.0.start.max(rebuilt_at)..trailing.0.end))
    }
}

/// What the Pings of one Pair in one Window say, given its Baseline. Pings
/// were sent in it. `p50_ms` is `None` when nothing was answered.
///
/// Loss is judged over `loss_sent` and `loss_answered`: the shown Window's
/// counts summed with those of the Windows before it, as many as
/// `Thresholds::loss_windows` for the protocol (`loss_windows` for TCP and
/// ICMP, `payload_loss_windows` for Payload: one Window holds too few Pings,
/// 60 or about 6, for a loss of 1% to be told from chance).
/// Unreachable and latency stay per Window.
pub(crate) struct Reading {
    pub answered: u32,
    pub loss_sent: u64,
    pub loss_answered: u64,
    /// Pings the loss span must hold before loss counts at all
    /// ([`Thresholds::loss_min_pings_for`]); 0 for none.
    pub min_sent: u64,
    /// Pings lost in the span's last `loss_recent_windows` Windows; `None`
    /// when loss is not held to still be happening.
    pub recent_lost: Option<u64>,
    /// The loss limits are multiplied by this ([`Thresholds::loss_factor_for`]).
    pub loss_factor: f64,
    pub p50_ms: Option<f64>,
    pub baseline_ms: Option<f64>,
}

/// Whether loss is over `loss_pct` (before the protocol's factor) for a
/// reading: over a span that holds enough Pings, and still happening.
pub(crate) fn loss_over(r: &Reading, loss_pct: f64, need_recent: bool) -> bool {
    let lost = r.loss_sent.saturating_sub(r.loss_answered) as f64;
    // loss% > limit, without dividing: lost * 100 > limit * sent.
    // A thin span says nothing (ADR-0008): 1 lost of 82 is 1.2%, and a
    // true 0.3% loss gives that about one time in five.
    let enough = r.loss_sent >= r.min_sent;
    // A burst that is over leaves the span only 15 Windows later; it stops
    // colouring once a few Windows have passed without another loss.
    let ongoing = !need_recent || r.recent_lost.is_none_or(|n| n > 0);
    enough && ongoing && lost * 100.0 > loss_pct * r.loss_factor * r.loss_sent as f64
}

/// The state of a Pair whose source Probe delivered the Window and that
/// sent Pings in it (Stale and "no data" are decided before this).
pub(crate) fn judge(r: &Reading, t: &Thresholds) -> Judgement {
    if r.answered == 0 {
        return Judgement::Unreachable;
    }
    let over = |latency_pct: f64, floor_ms: f64, loss_pct: f64| {
        let lossy = loss_over(r, loss_pct, true);
        let slow = match (r.p50_ms, r.baseline_ms) {
            (Some(p50), Some(base)) => p50 > base + (base * latency_pct / 100.0).max(floor_ms),
            _ => false,
        };
        lossy || slow
    };
    if over(t.red_latency_pct, t.red_latency_floor_ms, t.red_loss_pct) {
        Judgement::Degraded(Level::Red)
    } else if over(
        t.yellow_latency_pct,
        t.yellow_latency_floor_ms,
        t.yellow_loss_pct,
    ) {
        Judgement::Degraded(Level::Yellow)
    } else {
        Judgement::Healthy
    }
}

/// A measured Pair's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Judgement {
    Unreachable,
    Degraded(Level),
    Healthy,
}
