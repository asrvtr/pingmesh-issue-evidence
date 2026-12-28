//! The Problems model: what the Triage view lists, and what
//! `GET /api/problems` returns.
//!
//! `GET /api/problems?family=ipv4&protocol=tcp` (`family`, `protocol`,
//! `window` and `at` as for the Matrix, see [`crate::navigation`]):
//!
//! ```json
//! {
//!   "family": "ipv4", "protocol": "tcp", "window_start": 1766102400,
//!   "count": 2,
//!   "pair_counts": { "pairs": 20, "healthy": 15, "yellow": 1, "red": 3,
//!                    "unreachable": 0, "stale": 1, "bad": 4 },
//!   "thumbnail": { "probes": ["ams", "fra"],
//!                  "rows": [[null, "healthy"], ["red", null]] },
//!   "timeline_start": 1766098860,
//!   "problems": [
//!     { "id": "probe:sjc", "kind": "probe", "severity": "red",
//!       "probe": "sjc", "flow": "both", "host_suspect": null,
//!       "counts": { "outbound": 4, "outbound_bad": 4, "inbound": 4, "inbound_bad": 4 },
//!       "one_way": null, "cause": null, "unknown_pairs": 0,
//!       "lasted_windows": 12, "lasted_at_least": false,
//!       "timeline": ["healthy", "red", "..."],
//!       "pairs": [ { "source": "sjc", "destination": "ams", "state": "degraded",
//!                    "level": "red", "p50_ms": 50.1, "baseline_ms": 30.2,
//!                    "drift_ms": 19.9, "loss_pct": 0.0, "sent": 10, "answered": 10,
//!                    "cause": "latency_drift" } ] }
//!   ]
//! }
//! ```
//!
//! Everything is derived from [`Controller::matrix_at`] for the same Mesh,
//! protocol and Window, so a Pair has the state here that the Matrix gives
//! it; the timelines come from [`Controller::span_states`], which gives the
//! same states for the Windows before it (see [`crate::timeline`]).
//!
//! **Problems** group the *bad* Pairs: Unreachable, or Degraded (yellow or
//! red). Stale and no-data Pairs are never bad, so a Stale Probe's row does
//! not count against anything. Each bad Pair is in exactly one Problem.
//! They are made in this order, each taking the bad Pairs the earlier ones
//! did not:
//!
//! 1. **Probe Problem** (`kind` `probe`): a Probe is *sick* when 30% or
//!    more of its Pairs in the Mesh (both directions, not N/A, the Map's
//!    rule) are bad. Its Problem holds its bad Pairs in both directions.
//!    `flow` says whether they are `inbound` only, `outbound` only or
//!    `both` (judged on all the Probe's bad Pairs), `counts` how many of
//!    its outbound and inbound Pairs are bad. A Pair between two sick
//!    Probes goes to the one with more bad Pairs (then the first in Matrix
//!    display order), so a sick Probe whose bad Pairs are all explained by a worse
//!    one has no Problem of its own. A Probe that is also Host-suspect
//!    carries `host_suspect`, its CPU steal in the Window.
//! 2. **Host-suspect Problem** (`host_suspect`): a Host-suspect Probe's
//!    bad outbound Pairs that no Probe Problem took. The Probe's readings
//!    may reflect its host, not the network. `host_suspect` is its steal.
//! 3. **Pair Problem** (`pair`): any other bad Pair, merged with its
//!    reverse when that is bad too and is not in another Problem
//!    (`one_way` is `false`, else `true`). `cause` is `unreachable`,
//!    `loss`, `latency_drift` or `loss_and_latency_drift` (of the worst
//!    Pair).
//!    A red Pair is classified with the red loss/latency limits and a
//!    yellow Pair with the yellow limits (ADR-0020), so red latency with
//!    only yellow-band loss is `latency_drift`; `/api/problems` causes for
//!    red Pairs can therefore change from earlier releases.
//! 4. **Stale Problem** (`stale`): a Probe this Controller has no Window
//!    from. Its row is unknown (`unknown_pairs` Pairs); it has no `pairs`.
//!    A Stale Probe's inbound Pairs are measured by the others and count
//!    as usual, so it can also be a Probe Problem.
//!
//! **Order:** worst first: Unreachable, then red, then yellow, then Stale
//! (a Problem's `severity` is its worst Pair's state); within one
//! severity, the Problem with more Pairs first, then Probe, Host-suspect,
//! Pair and Stale Problems in that order, then in Matrix display order. A
//! Problem's `pairs` are worst first, then by drift.
//!
//! **Timeline:** `timeline` has one entry per Window, oldest first, the
//! last being `window_start` (`timeline_start` is the first's start): the
//! worst state among the Problem's Pairs (`unreachable`, `red`, `yellow`,
//! `stale`, `healthy`), `null` when none of them measured anything. A
//! Stale Problem's is `stale` or `healthy` by whether the Probe delivered
//! the Window. `lasted_windows` is how many Windows up to and including
//! the last were bad in a row (a Stale Problem's: Stale), a minute each;
//! `lasted_at_least` is true when that is the whole timeline, so it is
//! longer.
//!
//! `pairs[].p50_ms`, `baseline_ms`, `sent`, `answered`, `state` and `level`
//! are the Pair's Matrix cell; `drift_ms` is `p50_ms - baseline_ms`;
//! `loss_pct` is the loss the state was judged on (for Payload, over the
//! trailing Windows, see [`crate::matrix`]).

use std::collections::{BTreeMap, HashSet};

use pingmesh_export::{Family, Protocol};
use serde::{Deserialize, Serialize};

use crate::Controller;
use crate::config::Thresholds;
use crate::map::Tone;
use crate::matrix::{CellState, Matrix, MatrixCell};
use crate::state::Level;
use crate::timeline::PairId;

/// How many Windows a Problem's timeline shows.
pub const TIMELINE_WINDOWS: usize = 60;

/// A Probe is sick when this share (percent) of its Pairs are bad: the
/// Map's rule.
pub(crate) const SICK_PERCENT: usize = 30;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Problems {
    pub family: Family,
    pub protocol: Protocol,
    /// Start of the Window shown, Unix seconds.
    pub window_start: i64,
    /// How many Problems there are.
    pub count: usize,
    pub pair_counts: PairCounts,
    /// The whole Matrix in one tone per cell.
    pub thumbnail: Thumbnail,
    /// Start of the first Window of every timeline.
    pub timeline_start: i64,
    /// Worst first.
    pub problems: Vec<Problem>,
}

/// The Pairs of the Mesh by state in the Window. No-data and N/A cells are
/// not Pairs here.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct PairCounts {
    pub pairs: u32,
    pub healthy: u32,
    pub yellow: u32,
    pub red: u32,
    pub unreachable: u32,
    pub stale: u32,
    /// Yellow, red and Unreachable.
    pub bad: u32,
}

/// The Matrix as one tone per cell, in the Matrix's order. `null`: the
/// Probe's own cell, no data, or N/A.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Thumbnail {
    pub probes: Vec<String>,
    pub rows: Vec<Vec<Option<Tone>>>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProblemKind {
    Probe,
    HostSuspect,
    Pair,
    Stale,
}

/// Which way a sick Probe's bad Pairs go.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Flow {
    Inbound,
    Outbound,
    Both,
}

/// What is wrong with a bad Pair.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    Unreachable,
    Loss,
    LatencyDrift,
    LossAndLatencyDrift,
}

/// A Probe's Pairs in the Mesh, both directions, and how many are bad.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProbeCounts {
    pub outbound: u32,
    pub outbound_bad: u32,
    pub inbound: u32,
    pub inbound_bad: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Problem {
    /// `probe:ams`, `host_suspect:ams`, `stale:ams` or `pair:ams>fra`
    /// (a merged Pair Problem: its first Pair).
    pub id: String,
    pub kind: ProblemKind,
    /// The worst state among its Pairs: `unreachable`, `red`, `yellow`, or
    /// `stale` for a Stale Problem.
    pub severity: Tone,
    /// The Probe of a Probe, Host-suspect or Stale Problem.
    pub probe: Option<String>,
    /// Probe Problems only.
    pub flow: Option<Flow>,
    pub counts: Option<ProbeCounts>,
    /// The Probe's CPU steal when it is Host-suspect in the Window.
    pub host_suspect: Option<f64>,
    /// Pair Problems only: the reverse Pair is not bad.
    pub one_way: Option<bool>,
    /// Pair Problems only.
    pub cause: Option<Cause>,
    /// Stale Problems only: the Probe's outbound Pairs whose state is
    /// unknown.
    pub unknown_pairs: u32,
    pub lasted_windows: u32,
    /// The Problem has lasted the whole timeline, so for longer.
    pub lasted_at_least: bool,
    pub timeline: Vec<Option<Tone>>,
    pub pairs: Vec<ProblemPair>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ProblemPair {
    pub source: String,
    pub destination: String,
    pub state: CellState,
    pub level: Option<Level>,
    pub p50_ms: Option<f64>,
    pub baseline_ms: Option<f64>,
    pub drift_ms: Option<f64>,
    pub loss_pct: Option<f64>,
    pub sent: u32,
    pub answered: u32,
    pub cause: Option<Cause>,
    /// Trailing Windows, ending at this one, in which this Pair was red or
    /// Unreachable (data-derived, at most [`TIMELINE_WINDOWS`]). Internal to
    /// the incident onset calculation; not serialized, so `/api/problems`
    /// keys do not change (ADR-0020).
    #[serde(default, skip_serializing)]
    pub alert_run: u32,
}

impl ProblemPair {
    pub fn tone(&self) -> Option<Tone> {
        Tone::of_cell(self.state, self.level)
    }
}

fn rank(t: Tone) -> u8 {
    match t {
        Tone::Unreachable => 0,
        Tone::Red => 1,
        Tone::Yellow => 2,
        Tone::Stale => 3,
        Tone::Healthy => 4,
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// A bad Pair as a row of a Problem.
pub(crate) fn problem_pair(src: &str, c: &MatrixCell, t: &Thresholds) -> ProblemPair {
    let (loss_sent, loss_answered) = if c.loss_windows > 0 {
        (c.loss_sent, c.loss_answered)
    } else {
        (u64::from(c.sent), u64::from(c.answered))
    };
    let lost = loss_sent.saturating_sub(loss_answered) as f64;
    let loss_pct = (loss_sent > 0).then(|| round3(lost * 100.0 / loss_sent as f64));
    let drift_ms = c.p50_ms.zip(c.baseline_ms).map(|(p, b)| round3(p - b));
    // Red Pairs use the red limits and yellow Pairs the yellow limits
    // (ADR-0020), matching the level the state engine chose.
    let red = c.level == Some(Level::Red);
    let (lossy, latency_pct, latency_floor_ms) = if red {
        (c.loss_over_red, t.red_latency_pct, t.red_latency_floor_ms)
    } else {
        (
            c.loss_over_yellow,
            t.yellow_latency_pct,
            t.yellow_latency_floor_ms,
        )
    };
    let slow = match (c.p50_ms, c.baseline_ms) {
        (Some(p50), Some(base)) => {
            p50 > base + (base * latency_pct / 100.0).max(latency_floor_ms)
        }
        _ => false,
    };
    let cause = match c.state {
        CellState::Unreachable => Some(Cause::Unreachable),
        CellState::Degraded => Some(match (lossy, slow) {
            (true, true) => Cause::LossAndLatencyDrift,
            (true, false) => Cause::Loss,
            _ => Cause::LatencyDrift,
        }),
        _ => None,
    };
    ProblemPair {
        source: src.to_string(),
        destination: c.destination.clone(),
        state: c.state,
        level: c.level,
        p50_ms: c.p50_ms,
        baseline_ms: c.baseline_ms,
        drift_ms,
        loss_pct,
        sent: c.sent,
        answered: c.answered,
        cause,
        alert_run: 0,
    }
}

/// Worst first, then by drift, then as given.
pub(crate) fn sort_pairs(pairs: &mut [ProblemPair]) {
    pairs.sort_by(|a, b| {
        let key = |p: &ProblemPair| p.tone().map_or(u8::MAX, rank);
        key(a).cmp(&key(b)).then_with(|| {
            b.drift_ms
                .unwrap_or(f64::NEG_INFINITY)
                .total_cmp(&a.drift_ms.unwrap_or(f64::NEG_INFINITY))
        })
    });
}

fn worst(pairs: &[ProblemPair]) -> Tone {
    pairs
        .iter()
        .filter_map(ProblemPair::tone)
        .max()
        .unwrap_or(Tone::Healthy)
}

fn draft(id: String, kind: ProblemKind, mut pairs: Vec<ProblemPair>) -> Problem {
    sort_pairs(&mut pairs);
    Problem {
        id,
        kind,
        severity: worst(&pairs),
        probe: None,
        flow: None,
        counts: None,
        host_suspect: None,
        one_way: None,
        cause: None,
        unknown_pairs: 0,
        lasted_windows: 0,
        lasted_at_least: false,
        timeline: Vec::new(),
        pairs,
    }
}

/// Groups the bad Pairs of `matrix` into Problems, worst first. Timelines
/// are left empty.
fn group(matrix: &Matrix, thresholds: &Thresholds) -> Vec<Problem> {
    let n = matrix.probes.len();
    let grid: Vec<&[MatrixCell]> = matrix.rows.iter().map(|r| r.cells.as_slice()).collect();
    let is_pair = |i: usize, j: usize| i != j && grid[i][j].state != CellState::NotApplicable;
    let is_bad = |i: usize, j: usize| {
        is_pair(i, j) && Tone::of_cell(grid[i][j].state, grid[i][j].level).is_some_and(Tone::is_bad)
    };
    let pair_of = |i: usize, j: usize| problem_pair(&matrix.probes[i], &grid[i][j], thresholds);
    let counts: Vec<ProbeCounts> = (0..n)
        .map(|i| {
            let count = |f: &dyn Fn(usize) -> bool| (0..n).filter(|j| f(*j)).count() as u32;
            ProbeCounts {
                outbound: count(&|j| is_pair(i, j)),
                outbound_bad: count(&|j| is_bad(i, j)),
                inbound: count(&|j| is_pair(j, i)),
                inbound_bad: count(&|j| is_bad(j, i)),
            }
        })
        .collect();
    let steal = |i: usize| {
        matrix
            .host_suspect
            .iter()
            .find(|h| h.probe == matrix.probes[i])
            .map(|h| h.steal_pct)
    };
    let mut claimed: HashSet<(usize, usize)> = HashSet::new();
    let mut out: Vec<Problem> = Vec::new();

    // Probe Problems: the sickest Probe first, so that a Pair between two
    // sick Probes goes to the one it most explains.
    let bad_total = |i: usize| (counts[i].outbound_bad + counts[i].inbound_bad) as usize;
    let mut sick: Vec<usize> = (0..n)
        .filter(|i| {
            let c = &counts[*i];
            let total = (c.outbound + c.inbound) as usize;
            total > 0 && bad_total(*i) * 100 >= SICK_PERCENT * total
        })
        .collect();
    sick.sort_by_key(|i| (std::cmp::Reverse(bad_total(*i)), *i));
    for i in sick {
        let mut pairs = Vec::new();
        for j in 0..n {
            if is_bad(i, j) && claimed.insert((i, j)) {
                pairs.push(pair_of(i, j));
            }
        }
        for j in 0..n {
            if is_bad(j, i) && claimed.insert((j, i)) {
                pairs.push(pair_of(j, i));
            }
        }
        if pairs.is_empty() {
            continue;
        }
        let c = counts[i];
        let mut p = draft(
            format!("probe:{}", matrix.probes[i]),
            ProblemKind::Probe,
            pairs,
        );
        p.probe = Some(matrix.probes[i].clone());
        p.flow = Some(match (c.outbound_bad > 0, c.inbound_bad > 0) {
            (true, true) => Flow::Both,
            (true, false) => Flow::Outbound,
            _ => Flow::Inbound,
        });
        p.counts = Some(c);
        p.host_suspect = steal(i);
        out.push(p);
    }

    // Host-suspect Problems: what a Host-suspect Probe still sends badly.
    for h in &matrix.host_suspect {
        let Some(i) = matrix.probes.iter().position(|p| *p == h.probe) else {
            continue;
        };
        let mut pairs = Vec::new();
        for j in 0..n {
            if is_bad(i, j) && claimed.insert((i, j)) {
                pairs.push(pair_of(i, j));
            }
        }
        if pairs.is_empty() {
            continue;
        }
        let mut p = draft(
            format!("host_suspect:{}", h.probe),
            ProblemKind::HostSuspect,
            pairs,
        );
        p.probe = Some(h.probe.clone());
        p.host_suspect = Some(h.steal_pct);
        out.push(p);
    }

    // Pair Problems: every other bad Pair, with its reverse if that is bad.
    for i in 0..n {
        for j in 0..n {
            if !is_bad(i, j) || claimed.contains(&(i, j)) {
                continue;
            }
            claimed.insert((i, j));
            let reverse_bad = is_bad(j, i);
            let mut pairs = vec![pair_of(i, j)];
            if reverse_bad && !claimed.contains(&(j, i)) {
                claimed.insert((j, i));
                pairs.push(pair_of(j, i));
            }
            let mut p = draft(
                format!("pair:{}>{}", matrix.probes[i], matrix.probes[j]),
                ProblemKind::Pair,
                pairs,
            );
            p.one_way = Some(!reverse_bad);
            p.cause = p.pairs.first().and_then(|c| c.cause);
            out.push(p);
        }
    }

    // Stale Problems: a Probe whose row is unknown.
    for (i, row) in grid.iter().enumerate() {
        let unknown = (0..n)
            .filter(|j| is_pair(i, *j) && row[*j].state == CellState::Stale)
            .count() as u32;
        if unknown == 0 {
            continue;
        }
        let mut p = draft(
            format!("stale:{}", matrix.probes[i]),
            ProblemKind::Stale,
            Vec::new(),
        );
        p.severity = Tone::Stale;
        p.probe = Some(matrix.probes[i].clone());
        p.unknown_pairs = unknown;
        out.push(p);
    }

    // Worst first; a stable sort keeps the order above within a tie.
    out.sort_by_key(|p| (rank(p.severity), std::cmp::Reverse(p.pairs.len())));
    out
}

fn pair_counts(matrix: &Matrix) -> PairCounts {
    let mut c = PairCounts::default();
    for (i, row) in matrix.rows.iter().enumerate() {
        for (j, cell) in row.cells.iter().enumerate() {
            if i == j {
                continue;
            }
            let Some(tone) = Tone::of_cell(cell.state, cell.level) else {
                continue;
            };
            c.pairs += 1;
            match tone {
                Tone::Healthy => c.healthy += 1,
                Tone::Stale => c.stale += 1,
                Tone::Yellow => c.yellow += 1,
                Tone::Red => c.red += 1,
                Tone::Unreachable => c.unreachable += 1,
            }
        }
    }
    c.bad = c.yellow + c.red + c.unreachable;
    c
}

fn thumbnail(matrix: &Matrix) -> Thumbnail {
    Thumbnail {
        probes: matrix.probes.clone(),
        rows: matrix
            .rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                row.cells
                    .iter()
                    .enumerate()
                    .map(|(j, c)| (i != j).then(|| Tone::of_cell(c.state, c.level)).flatten())
                    .collect()
            })
            .collect(),
    }
}

fn boundary_for_probe(
    boundaries: Option<&BTreeMap<String, i64>>,
    metro: &str,
) -> Option<i64> {
    boundaries?.get(metro).copied()
}

fn boundary_for_pair(
    boundaries: Option<&BTreeMap<String, i64>>,
    source: &str,
    destination: &str,
) -> Option<i64> {
    let b = boundaries?;
    [b.get(source).copied(), b.get(destination).copied()]
        .into_iter()
        .flatten()
        .max()
}

impl Controller {
    /// The Problems of one Mesh and protocol in the Window at
    /// `window_start`, cached for the data epoch and coalesced (see
    /// [`crate::cache`]).
    pub async fn problems_at(
        &self,
        family: Family,
        protocol: Protocol,
        window_start: i64,
    ) -> anyhow::Result<Problems> {
        let key = crate::cache::ReadKey::Problems {
            family,
            protocol,
            window: window_start,
        };
        let cached = self
            .inner
            .read_cache
            .get_or_load(key, self.inner.clock.as_ref(), || async {
                Ok(crate::cache::Cached::Problems(std::sync::Arc::new(
                    self.problems_at_uncached(family, protocol, window_start)
                        .await?,
                )))
            })
            .await?;
        match cached {
            crate::cache::Cached::Problems(problems) => Ok((*problems).clone()),
            _ => unreachable!("a Problems key holds Problems"),
        }
    }

    /// Problems for alert evaluation with per-Metro automatic-Silence
    /// release boundaries: loss spans and alert runs count only Windows at
    /// or after each boundary for paths touching that Metro. Not cached,
    /// because the public Problems cache key has no boundaries.
    pub(crate) async fn problems_at_bounded(
        &self,
        family: Family,
        protocol: Protocol,
        window_start: i64,
        boundaries: &BTreeMap<String, i64>,
    ) -> anyhow::Result<Problems> {
        if boundaries.is_empty() {
            return self.problems_at(family, protocol, window_start).await;
        }
        self.problems_at_uncached_bounded(family, protocol, window_start, Some(boundaries))
            .await
    }

    async fn problems_at_uncached(
        &self,
        family: Family,
        protocol: Protocol,
        window_start: i64,
    ) -> anyhow::Result<Problems> {
        self.problems_at_uncached_bounded(family, protocol, window_start, None)
            .await
    }

    async fn problems_at_uncached_bounded(
        &self,
        family: Family,
        protocol: Protocol,
        window_start: i64,
        boundaries: Option<&BTreeMap<String, i64>>,
    ) -> anyhow::Result<Problems> {
        let matrix = match boundaries {
            Some(b) => {
                self.matrix_at_uncached_bounded(family, protocol, window_start, Some(b))
                    .await?
            }
            None => self.matrix_at(family, protocol, window_start).await?,
        };
        let mut problems = group(&matrix, &self.inner.config.thresholds);
        let timeline_start =
            window_start - (TIMELINE_WINDOWS as i64 - 1) * pingmesh_export::WINDOW_SECS;

        // One read for every Problem's timeline.
        let mut pairs: Vec<PairId> = Vec::new();
        let mut seen = HashSet::new();
        for pair in problems.iter().flat_map(|p| &p.pairs) {
            if seen.insert((&pair.source, &pair.destination)) {
                pairs.push((pair.source.clone(), pair.destination.clone()));
            }
        }
        let stale: Vec<String> = problems
            .iter()
            .filter(|p| p.kind == ProblemKind::Stale)
            .filter_map(|p| p.probe.clone())
            .collect();
        if !problems.is_empty() {
            let states = match boundaries {
                Some(b) => {
                    self.span_states_bounded(
                        family,
                        protocol,
                        window_start,
                        TIMELINE_WINDOWS,
                        &pairs,
                        &stale,
                        b,
                    )
                    .await?
                }
                None => {
                    self.span_states(
                        family,
                        protocol,
                        window_start,
                        TIMELINE_WINDOWS,
                        &pairs,
                        &stale,
                    )
                    .await?
                }
            };
            for p in &mut problems {
                let window_at = |k: usize| timeline_start + k as i64 * pingmesh_export::WINDOW_SECS;
                p.timeline = (0..TIMELINE_WINDOWS)
                    .map(|k| match p.kind {
                        ProblemKind::Stale => {
                            let probe_bound =
                                boundary_for_probe(boundaries, p.probe.as_deref().unwrap_or(""));
                            if probe_bound.is_some_and(|b| window_at(k) < b) {
                                return Some(Tone::Healthy);
                            }
                            let fresh = p
                                .probe
                                .as_ref()
                                .and_then(|m| states.fresh.get(m))
                                .is_some_and(|f| f[k]);
                            Some(if fresh { Tone::Healthy } else { Tone::Stale })
                        }
                        _ => {
                            let mut worst: Option<Tone> = None;
                            for pair in &p.pairs {
                                let bound = boundary_for_pair(
                                    boundaries,
                                    &pair.source,
                                    &pair.destination,
                                );
                                if bound.is_some_and(|b| window_at(k) < b) {
                                    continue;
                                }
                                let c = &states.cells
                                    [&(pair.source.clone(), pair.destination.clone())][k];
                                if let Some(t) = Tone::of_cell(c.state, c.level) {
                                    worst = Some(worst.map_or(t, |w| w.max(t)));
                                }
                            }
                            worst
                        }
                    })
                    .collect();
                let counts = |t: &Tone| match p.kind {
                    ProblemKind::Stale => *t == Tone::Stale,
                    _ => t.is_bad(),
                };
                let run = p
                    .timeline
                    .iter()
                    .rev()
                    .take_while(|t| t.as_ref().is_some_and(counts))
                    .count();
                p.lasted_windows = run as u32;
                p.lasted_at_least = run == TIMELINE_WINDOWS;
                // Data-derived per-Pair run for incident onset (ADR-0020):
                // trailing Windows of this Pair itself being red or
                // Unreachable, never the Problem's worst-Pair timeline.
                for pair in &mut p.pairs {
                    let key = (pair.source.clone(), pair.destination.clone());
                    let Some(cells) = states.cells.get(&key) else {
                        pair.alert_run = 0;
                        continue;
                    };
                    let bound = boundary_for_pair(boundaries, &pair.source, &pair.destination);
                    let mut red_run = 0usize;
                    for (k, c) in cells.iter().enumerate().rev() {
                        if bound.is_some_and(|b| window_at(k) < b) {
                            break;
                        }
                        if matches!(
                            Tone::of_cell(c.state, c.level),
                            Some(Tone::Red | Tone::Unreachable)
                        ) {
                            red_run += 1;
                        } else {
                            break;
                        }
                    }
                    pair.alert_run = red_run.min(TIMELINE_WINDOWS) as u32;
                }
            }
        }
        Ok(Problems {
            family,
            protocol,
            window_start,
            count: problems.len(),
            pair_counts: pair_counts(&matrix),
            thumbnail: thumbnail(&matrix),
            timeline_start,
            problems,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Thresholds;

    fn cell(
        state: CellState,
        level: Option<Level>,
        p50_ms: Option<f64>,
        baseline_ms: Option<f64>,
        loss_over_yellow: bool,
        loss_over_red: bool,
    ) -> MatrixCell {
        MatrixCell {
            destination: "dst".into(),
            state,
            level,
            p50_ms,
            baseline_ms,
            sent: 60,
            answered: 60,
            loss_windows: 1,
            loss_sent: 60,
            loss_answered: 60,
            loss_judged: true,
            loss_recent: true,
            loss_over_yellow,
            loss_over_red,
        }
    }

    #[test]
    fn red_pairs_use_red_limits_and_yellow_pairs_keep_yellow_limits() {
        let t = Thresholds {
            loss_windows: 1,
            red_loss_pct: 2.0,
            ..Default::default()
        };
        // Red latency p50 60 vs baseline 20 (red limit +15) with loss in
        // the yellow band only (over 0.5%, not over 2%): latency_drift.
        let c = cell(
            CellState::Degraded,
            Some(Level::Red),
            Some(60.0),
            Some(20.0),
            true,
            false,
        );
        assert_eq!(problem_pair("ams", &c, &t).cause, Some(Cause::LatencyDrift));

        // Red loss (over 2%) with only yellow-band latency (26 > 20 + 5,
        // not > 20 + 15): loss.
        let c = cell(
            CellState::Degraded,
            Some(Level::Red),
            Some(26.0),
            Some(20.0),
            true,
            true,
        );
        assert_eq!(problem_pair("ams", &c, &t).cause, Some(Cause::Loss));

        // Both over the red limits: loss_and_latency_drift.
        let c = cell(
            CellState::Degraded,
            Some(Level::Red),
            Some(60.0),
            Some(20.0),
            true,
            true,
        );
        assert_eq!(
            problem_pair("ams", &c, &t).cause,
            Some(Cause::LossAndLatencyDrift)
        );

        // Yellow pairs still classify with yellow limits: loss over yellow
        // with no latency drift is Loss.
        let c = cell(
            CellState::Degraded,
            Some(Level::Yellow),
            Some(20.0),
            Some(20.0),
            true,
            false,
        );
        assert_eq!(problem_pair("ams", &c, &t).cause, Some(Cause::Loss));

        // Yellow latency over yellow limit, no loss: LatencyDrift.
        let c = cell(
            CellState::Degraded,
            Some(Level::Yellow),
            Some(26.0),
            Some(20.0),
            false,
            false,
        );
        assert_eq!(problem_pair("ams", &c, &t).cause, Some(Cause::LatencyDrift));

        // Yellow both: LossAndLatencyDrift.
        let c = cell(
            CellState::Degraded,
            Some(Level::Yellow),
            Some(26.0),
            Some(20.0),
            true,
            false,
        );
        assert_eq!(
            problem_pair("ams", &c, &t).cause,
            Some(Cause::LossAndLatencyDrift)
        );

        // Unreachable is unreachable.
        let c = cell(
            CellState::Unreachable,
            None,
            None,
            None,
            false,
            false,
        );
        assert_eq!(
            problem_pair("ams", &c, &t).cause,
            Some(Cause::Unreachable)
        );
    }

    #[test]
    fn alert_run_is_internal_and_serialized_problems_keep_their_keys() {
        let t = Thresholds {
            loss_windows: 1,
            ..Default::default()
        };
        let c = cell(
            CellState::Degraded,
            Some(Level::Red),
            Some(60.0),
            Some(20.0),
            true,
            false,
        );
        let pair = problem_pair("ams", &c, &t);
        let json = serde_json::to_value(&pair).unwrap();
        assert!(json.get("alert_run").is_none(), "{json}");
        assert!(json.get("cause").is_some(), "{json}");
    }
}
