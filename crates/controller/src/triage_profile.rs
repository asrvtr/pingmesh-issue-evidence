//! Controller-side stage attribution for the 24h Triage day read.
//!
//! The ClickHouse `system.query_log` stage split (`stage_costs` in the
//! production-shaped benchmark) measures SQL duration and wire bytes; it
//! cannot measure how long the Controller itself spent streaming/decoding
//! rows, judging cells on the CPU, or waiting with idle chunk slots. This
//! module records those Controller stages around the real read path and
//! emits one safe structured `triage_profile` event per interactive day
//! request (the middleware flushes it), with:
//!
//! - `pre_chunk_ms`: request start to the first chunk read starting
//!   (Matrix, screening, receipts/rebuilds/Baseline, old-day counts);
//! - `chunk_ms`: sum of chunk-read sessions in `read_pair_chunks`;
//! - `post_chunk_ms`: everything after the chunks (Episode claims/model,
//!   hydration gaps between chunk sessions, render/serialise);
//! - `stages`: per-stage sums/maxima for
//!   `chunks.hourly_count_select`, `chunks.minutes_select`,
//!   `chunks.span_select`, `chunks.transfer_decode`, `chunks.judge_cpu`
//!   and `chunks.slot_idle`.
//!
//! The profile hangs off the request's [`crate::query::QueryScope`], so
//! spawned chunk tasks and sibling queries report into the same request
//! without global state. The event carries only request id, origin, route,
//! allowlisted params, timings and fixed stage names; never SQL, bodies,
//! row data, URLs or credentials.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::query::QueryScope;

#[derive(Default)]
struct Stat {
    count: u64,
    total_ns: u128,
    max_ns: u128,
}

impl Stat {
    fn add(&mut self, elapsed: Duration) {
        let ns = elapsed.as_nanos();
        self.count += 1;
        self.total_ns += ns;
        self.max_ns = self.max_ns.max(ns);
    }
}

#[derive(Default)]
struct Inner {
    started: Option<Instant>,
    first_chunk_start: Option<Instant>,
    last_chunk_end: Option<Instant>,
    chunk_wall_ns: u128,
    stages: BTreeMap<&'static str, Stat>,
}

/// One request's Controller-side Triage stage profile (cheap to share via
/// clones of the [`QueryScope`] it belongs to).
pub(crate) struct Profile {
    inner: Mutex<Inner>,
}

/// A serialisable snapshot of a started profile.
pub(crate) struct Snapshot {
    pub total_ms: f64,
    pub pre_chunk_ms: f64,
    pub chunk_ms: f64,
    pub post_chunk_ms: f64,
    pub stages: Vec<StageSnapshot>,
}

pub(crate) struct StageSnapshot {
    pub stage: &'static str,
    pub count: u64,
    pub total_ms: f64,
    pub max_ms: f64,
}

impl Profile {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
        }
    }

    /// Marks the start of an interactive day request (idempotent: the first
    /// call wins, so later nested reads keep the request's start).
    pub fn begin(&self) {
        let mut inner = self.inner.lock().unwrap();
        if inner.started.is_none() {
            inner.started = Some(Instant::now());
        }
    }

    /// Records one occurrence of a fixed stage name; ignored before begin
    /// (background warm scopes) so they pay almost nothing.
    pub fn record_stage(&self, stage: &'static str, elapsed: Duration) {
        let mut inner = self.inner.lock().unwrap();
        if inner.started.is_none() {
            return;
        }
        inner.stages.entry(stage).or_default().add(elapsed);
    }

    /// Records one `read_pair_chunks` session's wall time.
    pub fn record_chunk_session(&self, started: Instant, ended: Instant) {
        let mut inner = self.inner.lock().unwrap();
        if inner.started.is_none() {
            return;
        }
        inner
            .first_chunk_start
            .get_or_insert(started);
        inner.last_chunk_end = Some(
            inner
                .last_chunk_end
                .map_or(ended, |last| last.max(ended)),
        );
        inner.chunk_wall_ns += ended.saturating_duration_since(started).as_nanos();
    }

    /// Snapshots the profile at `end`, or `None` if no day request began.
    pub fn snapshot(&self, end: Instant) -> Option<Snapshot> {
        let inner = self.inner.lock().unwrap();
        let started = inner.started?;
        let total_ns = end.saturating_duration_since(started).as_nanos();
        let total_ms = ns_to_ms(total_ns);
        let (pre_chunk_ms, chunk_ms, post_chunk_ms) =
            match (inner.first_chunk_start, inner.last_chunk_end) {
                (Some(first), Some(_last)) => {
                    let pre = first.saturating_duration_since(started).as_nanos();
                    let chunk = inner.chunk_wall_ns.min(total_ns);
                    let consumed = pre.saturating_add(chunk).min(total_ns);
                    let post = total_ns - consumed;
                    (ns_to_ms(pre), ns_to_ms(chunk), ns_to_ms(post))
                }
                _ => (total_ms, 0.0, 0.0),
            };
        let stages = inner
            .stages
            .iter()
            .map(|(stage, stat)| StageSnapshot {
                stage,
                count: stat.count,
                total_ms: ns_to_ms(stat.total_ns),
                max_ms: ns_to_ms(stat.max_ns),
            })
            .collect();
        Some(Snapshot {
            total_ms,
            pre_chunk_ms,
            chunk_ms,
            post_chunk_ms,
            stages,
        })
    }
}

fn ns_to_ms(ns: u128) -> f64 {
    ((ns as f64) / 1_000_000.0 * 1000.0).round() / 1000.0
}

/// Starts the current request's profile (request handler entry).
pub(crate) fn begin_current() {
    if let Some(scope) = QueryScope::current() {
        scope.profile().begin();
    }
}

/// Records one fixed stage occurrence in the current request's profile.
pub(crate) fn record_stage(stage: &'static str, elapsed: Duration) {
    if let Some(scope) = QueryScope::current() {
        scope.profile().record_stage(stage, elapsed);
    }
}

/// Records a stage occurrence directly on a captured profile handle (used
/// inside spawned chunk tasks that already captured the request scope).
pub(crate) fn record_stage_on(profile: &Arc<Profile>, stage: &'static str, elapsed: Duration) {
    profile.record_stage(stage, elapsed);
}

/// Records the elapsed wall time of its scope under a fixed stage name on
/// drop, including early error returns.
pub(crate) struct ScopedStage {
    stage: &'static str,
    started: Instant,
}

impl ScopedStage {
    pub fn new(stage: &'static str) -> Self {
        Self {
            stage,
            started: Instant::now(),
        }
    }
}

impl Drop for ScopedStage {
    fn drop(&mut self) {
        record_stage(self.stage, self.started.elapsed());
    }
}

/// A timer around a chunk's CPU judging phase: select/transfer time is
/// recorded separately and subtracted, and whatever remains of the task's
/// wall time is recorded as `chunks.judge_cpu` on drop (including early
/// error returns).
pub(crate) struct JudgeTimer {
    started: Instant,
    select_time: Duration,
    profile: Option<Arc<Profile>>,
}

impl JudgeTimer {
    pub fn start() -> Self {
        Self {
            started: Instant::now(),
            select_time: Duration::ZERO,
            profile: QueryScope::current().map(|scope| scope.profile()),
        }
    }

    /// Accounts one chunk SELECT (and records it under `stage`).
    pub fn record_select(&mut self, stage: &'static str, elapsed: Duration) {
        self.select_time += elapsed;
        if let Some(profile) = &self.profile {
            record_stage_on(profile, stage, elapsed);
        }
    }
}

impl Drop for JudgeTimer {
    fn drop(&mut self) {
        let elapsed = self.started.elapsed();
        let judge = elapsed.saturating_sub(self.select_time);
        if let Some(profile) = &self.profile {
            record_stage_on(profile, "chunks.judge_cpu", judge);
        }
    }
}
