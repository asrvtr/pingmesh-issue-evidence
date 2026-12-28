//! Silences (ticket 20): periods in which a Probe's Alerts are held back.
//! A silenced Probe still shows its state in every view.
//!
//! ```sql
//! CREATE TABLE silences (
//!     id            String,
//!     metro         String,
//!     source        LowCardinality(String),  -- manual, rebuild, upgrade
//!     reason        String,
//!     from_ts       Int64,                   -- Unix seconds
//!     until_ts      Int64,                   -- the hard end
//!     until_healthy UInt8,                   -- 1: ends early once healthy
//!     finished_at   Nullable(Int64),         -- legacy: the operation is over
//!     lifted_at     Nullable(Int64),         -- a manual Silence lifted early
//!     heartbeat_at  Nullable(Int64),         -- legacy: operation lease
//!     released_at   Nullable(Int64),         -- legacy: ended early
//!     updated_at    DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
//! ) ENGINE = ReplacingMergeTree(updated_at) ORDER BY id;
//!
//! CREATE TABLE silence_leases (
//!     id            String,
//!     heartbeat_at  Int64,
//!     updated_at    DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
//! ) ENGINE = ReplacingMergeTree(updated_at) ORDER BY id;
//!
//! CREATE TABLE silence_events (              -- append-only terminal outcomes
//!     id              String,
//!     kind            LowCardinality(String), -- finished, released, expired
//!     at              Int64,
//!     until_ts        Nullable(Int64),
//!     guard_heartbeat Nullable(Int64),        -- expired applies only if no newer lease
//!     inserted_at     DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
//! ) ENGINE = MergeTree ORDER BY (id, kind, at);
//! ```
//!
//! The `silences` row is the immutable start record of a Silence (apart
//! from a manual lift). Operation leases live in their own table, so a
//! heartbeat can never rewrite a terminal outcome; terminal outcomes
//! (`finished`, healthy `released`, operator `released`, `expired`) are
//! append-only events consulted on every read. This makes a terminal state
//! win over a concurrent heartbeat, and lets an expiry notice be ignored
//! when a newer lease renewal landed after it. The legacy columns on
//! `silences` are still read so rows written by older versions keep their
//! meaning.
//!
//! - **Manual:** `pingmesh controller silence --metro X --for 2h --reason
//!   ...` ([`Controller::silence`]): from now until the end of the span, or
//!   the Probes page's fixed-24-hour control ([`WEB_SILENCE_SECS`]). A
//!   manual Silence needs a non-blank reason of at most [`MAX_REASON_CHARS`]
//!   characters. Only one manual Silence may be in force for a Probe at a
//!   time; a second one is refused until the first is lifted or ends.
//!   Lifting early ([`Controller::lift_manual_silence`]) writes a new
//!   version of the same row with `lifted_at = now`, keeping the planned
//!   `until_ts` and reason as history. Only `manual` rows can be lifted, so
//!   an operation's automatic Silence is never cancelled by a lift.
//! - **Rebuild or upgrade by the Primary:** [`begin_op`] when it starts,
//!   [`finish_op`] when it ends. The Probe stays silenced from the start
//!   until the operation has **succeeded** and **two complete Windows
//!   starting at or after `finished_at`** have been collected for it, or
//!   until the release cap, whichever comes first: [`UPGRADE_RELEASE_CAP_SECS`]
//!   (300 s) after `finished_at` for an upgrade, and [`REBUILD_CAP_SECS`]
//!   (1 h) from Silence start for a Rebuild. Pair/network state (Alerts,
//!   red Pairs, incidents, Problems) is **never** an input to release. A
//!   failed operation ends its Silence at once, so a Probe it left sick
//!   alerts. Missing exports still release at the cap, so the lost-Probe
//!   Alert can fire.
//!   An operation renews its lease in `silence_leases` while it runs; if
//!   the process dies before finishing, [`expire_stale_ops`] ends the row
//!   once the lease is older than [`OPERATION_LEASE_SECS`], instead of
//!   leaving it active for the whole hour. Releases are appended as
//!   `released` events whose `at` is the Window-aligned release boundary,
//!   so every read path on this database agrees. An operator can clear one
//!   stored automatic operation Silence from the Probes page
//!   (`POST /silence/clear`) without touching a manual or sibling automatic
//!   Silence.
//! - **Noticed or recorded Rebuild:** derived from `probe_rebuilds` (no row
//!   here): the same two-post-finish-Window readiness, with the cap at
//!   [`REBUILD_CAP_SECS`] from the Rebuild mark.
//!
//! **Release boundary.** When ready, the boundary is the end of the second
//! qualifying Window (a Window start); at the cap, it is the Window
//! containing the cap time. Alert evaluation for that Metro counts only
//! Windows at or after the boundary for new firings, incident opening and
//! incident onset (including the 15-Window loss span and pooled incident
//! loss). A boundary is computed from Window data and clocks, never the
//! evaluator's wall clock, and is retained long enough for the old loss span
//! and timeline to fall out. Already open Alerts and incidents are judged
//! present on unrestarted data, so the restart does not resolve them.
//!
//! **MTR during Silences (Release A1).** Manual, upgrade and Rebuild
//! Silences suppress Alert notifications (and incident messages); they
//! never suppress fresh-loss/path-state trace triggers, queueing or manual
//! traces.
//!
//! A lifted manual Silence keeps holding back Windows that started before
//! its `lifted_at` (already-judged history stays silenced, and the Window in
//! progress at the lift); Alerts may fire again from the next Window.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use pingmesh_export::WINDOW_SECS;
use serde::{Deserialize, Serialize};

use crate::Controller;
use crate::primary::PrimaryRole;
use crate::store::Store;

/// The longest an Agent upgrade or Rebuild by the Primary silences a
/// Probe, if the process dies without finishing.
pub const OPERATION_CAP_SECS: i64 = 3600;

/// How long after a successful upgrade finishes its Silence may last at
/// most when exports are missing (the release cap).
pub const UPGRADE_RELEASE_CAP_SECS: i64 = 300;

/// How many complete Windows starting at or after `finished_at` must have
/// been collected before an upgrade or Rebuild Silence is Ready.
pub const RELEASE_READY_WINDOWS: usize = 2;

/// How long an operation's lease may go unrenewed before its automatic
/// Silence is considered orphaned and ended early.
pub const OPERATION_LEASE_SECS: i64 = 300;

/// How often a live operation renews its Silence lease.
pub const OPERATION_HEARTBEAT_SECS: u64 = 60;

/// The longest a noticed or recorded Rebuild silences its Probe.
pub const REBUILD_CAP_SECS: i64 = 3600;

/// The fixed span of the Probes page's manual Silence control: 24 hours.
pub const WEB_SILENCE_SECS: i64 = 24 * 3600;

/// The longest reason a Silence may carry, in characters.
pub const MAX_REASON_CHARS: usize = 200;

/// The start of the 60-second Window containing `ts`, Unix seconds.
pub fn window_containing(ts: i64) -> i64 {
    ts.div_euclid(WINDOW_SECS) * WINDOW_SECS
}

const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS silences (
        id            String,
        metro         String,
        source        LowCardinality(String),
        reason        String,
        from_ts       Int64,
        until_ts      Int64,
        until_healthy UInt8,
        finished_at   Nullable(Int64),
        lifted_at     Nullable(Int64),
        heartbeat_at  Nullable(Int64),
        released_at   Nullable(Int64),
        updated_at    DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
    ) ENGINE = ReplacingMergeTree(updated_at)
    ORDER BY id",
    "ALTER TABLE silences ADD COLUMN IF NOT EXISTS lifted_at Nullable(Int64)",
    "ALTER TABLE silences ADD COLUMN IF NOT EXISTS heartbeat_at Nullable(Int64)",
    "ALTER TABLE silences ADD COLUMN IF NOT EXISTS released_at Nullable(Int64)",
    "CREATE TABLE IF NOT EXISTS silence_leases (
        id            String,
        heartbeat_at  Int64,
        updated_at    DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
    ) ENGINE = ReplacingMergeTree(updated_at)
    ORDER BY id",
    "CREATE TABLE IF NOT EXISTS silence_events (
        id              String,
        kind            LowCardinality(String),
        at              Int64,
        until_ts        Nullable(Int64),
        guard_heartbeat Nullable(Int64),
        inserted_at     DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
    ) ENGINE = MergeTree
    ORDER BY (id, kind, at)",
];

pub(crate) async fn prepare(store: &Store) -> anyhow::Result<()> {
    for ddl in SCHEMA {
        store.run_ddl(ddl, &[], None, true).await?;
    }
    Ok(())
}

/// One Silence, as the evaluator and the UI see it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Silence {
    pub id: String,
    pub metro: String,
    /// `manual`, `rebuild` or `upgrade`.
    pub source: String,
    pub reason: String,
    pub from: i64,
    pub until: i64,
    /// Automatic operation Silence: ends at its data-derived release
    /// boundary or cap rather than the planned `until`.
    pub until_healthy: bool,
    pub finished_at: Option<i64>,
    /// When an operator lifted a manual Silence early. The planned `until`
    /// and reason are kept as history.
    pub lifted_at: Option<i64>,
    /// Last lease renewal while an automatic operation is still running.
    pub heartbeat_at: Option<i64>,
    /// When a Silence was released early: a healthy Window after an
    /// operation, or an operator clearing a stale automatic Silence. The
    /// planned `until` and reason are kept as history.
    pub released_at: Option<i64>,
}

impl Silence {
    /// Whether this Silence was lifted early by an operator.
    pub fn is_lifted(&self) -> bool {
        self.lifted_at.is_some()
    }

    /// Whether this Silence holds back an Alert about its Probe in Window
    /// `w`. A lifted manual Silence still covers Windows that started
    /// before `lifted_at`, so past Windows and the Window in progress at
    /// the lift stay silenced.
    pub fn is_silencing_window(&self, w: i64) -> bool {
        self.from <= w + WINDOW_SECS
            && w < self.until
            && self.lifted_at.is_none_or(|lifted| w < lifted)
            && self.released_at.is_none_or(|released| w < released)
    }

    /// Whether this Silence is in force at `now` (for the API and the UI).
    pub fn is_active_at(&self, now: i64) -> bool {
        self.until > now
            && self.lifted_at.is_none_or(|lifted| now < lifted)
            && self.released_at.is_none_or(|released| now < released)
    }

    /// Whether this automatic Silence is one whose release is governed by
    /// the operation/Windowing lifecycle (manual Silences are never released
    /// this way).
    pub fn is_automatic_release(&self) -> bool {
        self.until_healthy && matches!(self.source.as_str(), "upgrade" | "rebuild")
    }

    /// Whether a failed operation ended this Silence immediately (its
    /// terminal `finished` event set `until` at the finish time).
    pub fn operation_failed(&self) -> bool {
        self.is_automatic_release() && self.finished_at.is_some_and(|f| self.until <= f)
    }

    /// The cap timestamp for an automatic Silence, if it has a successful
    /// finish marker.
    pub fn release_cap_at(&self) -> Option<i64> {
        if !self.is_automatic_release() {
            return None;
        }
        let finished = self.finished_at?;
        match self.source.as_str() {
            "upgrade" => Some(finished + UPGRADE_RELEASE_CAP_SECS),
            "rebuild" => Some(self.from + REBUILD_CAP_SECS),
            _ => None,
        }
    }

    /// Whether this is a stored automatic operation row (rebuild or
    /// upgrade begun by the Primary), as opposed to a manual Silence or a
    /// Rebuild-derived Silence that has no stored row.
    pub fn is_stored_operation(&self) -> bool {
        matches!(self.source.as_str(), "rebuild" | "upgrade")
            && self
                .id
                .starts_with(&format!("{}:{}:", self.source, self.metro))
    }

    /// The last time this operation's lease was renewed (falling back to
    /// its start for legacy rows written before leases existed).
    pub fn lease_last_seen(&self) -> Option<i64> {
        if self.is_stored_operation() {
            self.heartbeat_at.or(Some(self.from))
        } else {
            None
        }
    }

    /// Whether this stored operation is still running with a fresh lease
    /// at `now`.
    pub fn has_live_lease_at(&self, now: i64) -> bool {
        self.is_stored_operation()
            && self.finished_at.is_none()
            && self.released_at.is_none()
            && now.saturating_sub(self.lease_last_seen().unwrap_or(self.from))
                <= OPERATION_LEASE_SECS
    }
}

/// A manual Silence was refused because another is already in force for the
/// same Probe. The caller can turn this into `409 Conflict`.
#[derive(Debug)]
pub struct AlreadySilenced {
    pub silence: Silence,
}

impl fmt::Display for AlreadySilenced {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Probe {} is already silenced until {} ({}); lift that Silence first",
            self.silence.metro,
            crate::html::format_utc(self.silence.until),
            self.silence.reason
        )
    }
}

impl std::error::Error for AlreadySilenced {}

/// A requested automatic Silence clear was refused or found nothing stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClearSilenceError {
    NotFound { metro: String, id: String },
    NotAutomatic { id: String, source: String },
}

impl fmt::Display for ClearSilenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound { metro, id } => {
                write!(f, "no active Silence {id} for Probe {metro}")
            }
            Self::NotAutomatic { id, source } => write!(
                f,
                "Silence {id} is a {source} Silence; only automatic rebuild/upgrade operation Silences can be cleared this way"
            ),
        }
    }
}

impl std::error::Error for ClearSilenceError {}

#[derive(Deserialize)]
struct Row {
    id: String,
    metro: String,
    source: String,
    reason: String,
    from_ts: i64,
    until_ts: i64,
    until_healthy: u8,
    finished_at: Option<i64>,
    lifted_at: Option<i64>,
    heartbeat_at: Option<i64>,
    released_at: Option<i64>,
}

#[derive(Deserialize)]
struct IdRow {
    id: String,
}

#[derive(Deserialize)]
struct LeaseRow {
    id: String,
    heartbeat_at: i64,
}

#[derive(Deserialize)]
struct EventRow {
    id: String,
    kind: String,
    at: i64,
    until_ts: Option<i64>,
    guard_heartbeat: Option<i64>,
}

const COLUMNS: &str = "id, metro, source, reason, from_ts, until_ts, until_healthy, finished_at, lifted_at, heartbeat_at, released_at";

fn from_row(r: Row) -> Silence {
    Silence {
        id: r.id,
        metro: r.metro,
        source: r.source,
        reason: r.reason,
        from: r.from_ts,
        until: r.until_ts,
        until_healthy: r.until_healthy != 0,
        finished_at: r.finished_at,
        lifted_at: r.lifted_at,
        heartbeat_at: r.heartbeat_at,
        released_at: r.released_at,
    }
}

async fn write(store: &Store, s: &Silence) -> anyhow::Result<()> {
    let body = serde_json::json!({
        "id": s.id, "metro": s.metro, "source": s.source, "reason": s.reason,
        "from_ts": s.from, "until_ts": s.until,
        "until_healthy": u8::from(s.until_healthy), "finished_at": s.finished_at,
        "lifted_at": s.lifted_at, "heartbeat_at": s.heartbeat_at,
        "released_at": s.released_at,
    })
    .to_string();
    store
        .run_write(
            "INSERT INTO silences (id, metro, source, reason, from_ts, until_ts, until_healthy, finished_at, lifted_at, heartbeat_at, released_at) FORMAT JSONEachRow",
            &[],
            Some(body),
            true,
        )
        .await?;
    Ok(())
}

async fn write_lease(store: &Store, id: &str, heartbeat_at: i64) -> anyhow::Result<()> {
    let body = serde_json::json!({"id": id, "heartbeat_at": heartbeat_at}).to_string();
    store
        .run_write(
            "INSERT INTO silence_leases (id, heartbeat_at) FORMAT JSONEachRow",
            &[],
            Some(body),
            true,
        )
        .await?;
    Ok(())
}

async fn append_event(
    store: &Store,
    id: &str,
    kind: &str,
    at: i64,
    until_ts: Option<i64>,
    guard_heartbeat: Option<i64>,
) -> anyhow::Result<()> {
    let body = serde_json::json!({
        "id": id, "kind": kind, "at": at,
        "until_ts": until_ts, "guard_heartbeat": guard_heartbeat,
    })
    .to_string();
    store
        .run_write(
            "INSERT INTO silence_events (id, kind, at, until_ts, guard_heartbeat) FORMAT JSONEachRow",
            &[],
            Some(body),
            true,
        )
        .await?;
    Ok(())
}

/// Combines the immutable start row with its lease renewals and terminal
/// events. Terminal outcomes always win over a heartbeat; an `expired`
/// event applies only while no lease newer than its guard existed, and is
/// pre-empted by a `finished`/`released` event at or before its time.
fn effective(base: Silence, lease: Option<i64>, events: &[EventRow]) -> Silence {
    let raw_heartbeat = match (base.heartbeat_at, lease) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let mut finished = base.finished_at;
    let mut released = base.released_at;
    let mut until = base.until;
    let finish_times: Vec<i64> = events
        .iter()
        .filter(|e| e.kind == "finished")
        .map(|e| e.at)
        .collect();
    let release_times: Vec<i64> = events
        .iter()
        .filter(|e| e.kind == "released")
        .map(|e| e.at)
        .collect();
    for e in events {
        match e.kind.as_str() {
            "finished" => {
                finished = Some(finished.map_or(e.at, |f| f.min(e.at)));
                if let Some(u) = e.until_ts {
                    until = until.min(u);
                }
            }
            "released" => {
                released = Some(released.map_or(e.at, |r| r.min(e.at)));
            }
            "expired" => {
                let last_seen = raw_heartbeat.unwrap_or(base.from);
                let guard_ok = e.guard_heartbeat.is_none_or(|g| last_seen <= g);
                let preempted = finish_times.iter().any(|&a| a <= e.at)
                    || release_times.iter().any(|&a| a <= e.at);
                if guard_ok && !preempted {
                    finished = Some(finished.map_or(e.at, |f| f.min(e.at)));
                    if let Some(u) = e.until_ts {
                        until = until.min(u);
                    }
                }
            }
            _ => {}
        }
    }
    let terminal = finished.is_some() || released.is_some();
    Silence {
        finished_at: finished,
        released_at: released,
        until,
        heartbeat_at: if terminal { None } else { raw_heartbeat },
        ..base
    }
}

/// Every stored Silence whose hard end is after `since`, oldest first.
pub(crate) async fn load(store: &Store, since: i64) -> anyhow::Result<Vec<Silence>> {
    let rows: Vec<Row> = store
        .select(
            &format!(
                "SELECT {COLUMNS} FROM silences FINAL WHERE until_ts > {{since:Int64}} ORDER BY from_ts, id
                 SETTINGS output_format_json_quote_64bit_integers = 0"
            ),
            &[("since", since.to_string())],
        )
        .await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let events: Vec<EventRow> = store
        .select(
            "SELECT id, kind, at, until_ts, guard_heartbeat FROM silence_events
             WHERE id IN (SELECT id FROM silences FINAL WHERE until_ts > {since:Int64})
             ORDER BY id, at, kind
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[("since", since.to_string())],
        )
        .await?;
    let leases: Vec<LeaseRow> = store
        .select(
            "SELECT id, max(heartbeat_at) AS heartbeat_at FROM silence_leases
             WHERE id IN (SELECT id FROM silences FINAL WHERE until_ts > {since:Int64})
             GROUP BY id
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[("since", since.to_string())],
        )
        .await?;
    let mut by_id_events: HashMap<String, Vec<EventRow>> = HashMap::new();
    for e in events {
        by_id_events.entry(e.id.clone()).or_default().push(e);
    }
    let lease_by_id: HashMap<String, i64> =
        leases.into_iter().map(|l| (l.id, l.heartbeat_at)).collect();
    Ok(rows
        .into_iter()
        .map(|r| {
            let base = from_row(r);
            let lease = lease_by_id.get(&base.id).copied();
            let events = by_id_events.get(&base.id).map(Vec::as_slice).unwrap_or(&[]);
            effective(base, lease, events)
        })
        .collect())
}

/// One stored Silence by its exact id, whether or not it is still active.
async fn load_one(store: &Store, id: &str) -> anyhow::Result<Option<Silence>> {
    let rows: Vec<Row> = store
        .select(
            &format!(
                "SELECT {COLUMNS} FROM silences FINAL WHERE id = {{id:String}} LIMIT 1
                 SETTINGS output_format_json_quote_64bit_integers = 0"
            ),
            &[("id", id.to_string())],
        )
        .await?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(None);
    };
    let events: Vec<EventRow> = store
        .select(
            "SELECT id, kind, at, until_ts, guard_heartbeat FROM silence_events
             WHERE id = {id:String} ORDER BY at, kind
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[("id", id.to_string())],
        )
        .await?;
    let leases: Vec<LeaseRow> = store
        .select(
            "SELECT id, max(heartbeat_at) AS heartbeat_at FROM silence_leases
             WHERE id = {id:String} GROUP BY id
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[("id", id.to_string())],
        )
        .await?;
    let lease = leases.into_iter().next().map(|l| l.heartbeat_at);
    Ok(Some(effective(from_row(row), lease, &events)))
}

/// `base`, or `base:<n>` when a Silence with that id already exists, so a
/// same-second retry (a lift/re-silence or retried operation) cannot
/// replace an earlier row and its terminal state.
async fn next_id(store: &Store, base: String) -> anyhow::Result<String> {
    let rows: Vec<IdRow> = store
        .select(
            "SELECT id FROM silences FINAL WHERE startsWith(id, {prefix:String})",
            &[("prefix", base.clone())],
        )
        .await?;
    let taken: HashSet<String> = rows.into_iter().map(|r| r.id).collect();
    if !taken.contains(&base) {
        return Ok(base);
    }
    let mut n = 2u64;
    loop {
        let id = format!("{base}:{n}");
        if !taken.contains(&id) {
            return Ok(id);
        }
        n += 1;
    }
}

/// Silences `metro` for an operation the Primary starts now. Returns the
/// Silence, to hand to [`finish_op`].
pub(crate) async fn begin_op(
    store: &Store,
    source: &str,
    metro: &str,
    now: i64,
) -> anyhow::Result<Silence> {
    let base = format!("{source}:{metro}:{now}");
    let s = Silence {
        id: next_id(store, base).await?,
        metro: metro.to_string(),
        source: source.to_string(),
        reason: format!(
            "Probe {metro} is being {} by the Primary",
            if source == "rebuild" {
                "rebuilt"
            } else {
                "upgraded"
            }
        ),
        from: now,
        until: now + OPERATION_CAP_SECS,
        until_healthy: true,
        finished_at: None,
        lifted_at: None,
        heartbeat_at: None,
        released_at: None,
    };
    write(store, &s).await?;
    Ok(s)
}

/// Renews an operation's lease in `silence_leases`. Returns `false` when
/// the Silence was already released (cleared by an operator) or finished,
/// so the renewer stops.
pub(crate) async fn renew_op(store: &Store, s: &Silence, now: i64) -> anyhow::Result<bool> {
    let Some(current) = load_one(store, &s.id).await? else {
        return Ok(false);
    };
    if current.released_at.is_some() || current.finished_at.is_some() {
        return Ok(false);
    }
    write_lease(store, &s.id, now).await?;
    Ok(true)
}

/// The operation is over: append its terminal event. The Silence now lasts
/// until the Probe is healthy, or ends at once when the operation failed.
/// Appending a terminal event cannot undo a concurrent release or
/// operator clear, nor be undone by a heartbeat.
pub(crate) async fn finish_op(store: &Store, s: Silence, ok: bool, now: i64) -> anyhow::Result<()> {
    append_event(
        store,
        &s.id,
        "finished",
        now,
        if ok { None } else { Some(now) },
        None,
    )
    .await
}

async fn retry_write<T, F, Fut>(mut op: F) -> Result<T, anyhow::Error>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    let mut last = None;
    for attempt in 1..=3u8 {
        match op().await {
            Ok(v) => return Ok(v),
            Err(e) => {
                last = Some(e);
                if attempt < 3 {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
        }
    }
    Err(last.expect("at least one attempt"))
}

/// Writes the terminal version of a finished operation, retrying a
/// transient ClickHouse error a couple of times and logging the outcome.
pub(crate) async fn finish_op_reliably(store: &Store, s: Silence, ok: bool, now: i64, what: &str) {
    if let Err(e) = retry_write(|| finish_op(store, s.clone(), ok, now)).await {
        eprintln!(
            "pingmesh controller: ending the Silence {} after {what}: {e:#}",
            s.id
        );
    }
}

/// Ends stored automatic operation Silences whose process stopped renewing
/// its lease (or whose `from_ts` is old for a row written before leases)
/// longer than [`OPERATION_LEASE_SECS`] ago. Returns how many expiry events
/// were appended. Manual Silences, Rebuild-derived Silences and live
/// operations with a fresh lease are untouched. The appended event records
/// the lease it observed as a guard, so a renewal that lands concurrently
/// after this read still keeps the operation live.
pub(crate) async fn expire_stale_ops(store: &Store, now: i64) -> anyhow::Result<usize> {
    let mut expired = 0;
    for s in load(store, now).await? {
        if !s.is_stored_operation()
            || !s.until_healthy
            || s.finished_at.is_some()
            || s.released_at.is_some()
        {
            continue;
        }
        let last_seen = s.heartbeat_at.unwrap_or(s.from);
        if now.saturating_sub(last_seen) <= OPERATION_LEASE_SECS {
            continue;
        }
        append_event(store, &s.id, "expired", now, Some(now), Some(last_seen)).await?;
        eprintln!(
            "pingmesh controller: expired stale {} Silence {} for {} (last heartbeat {})",
            s.source, s.id, s.metro, last_seen
        );
        expired += 1;
    }
    Ok(expired)
}

/// Holds an operation's Silence lease while the operation runs. Dropping
/// it without [`OperationLease::stop`] (e.g. a panicked/cancelled future)
/// stops renewing; the lease then expires and [`expire_stale_ops`] ends the
/// row.
pub(crate) struct OperationLease {
    stop: tokio::sync::watch::Sender<bool>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

async fn run_lease_loop<F, Fut>(
    interval_duration: Duration,
    mut stop: tokio::sync::watch::Receiver<bool>,
    mut renew: F,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<bool>>,
{
    let mut interval = tokio::time::interval(interval_duration);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval.tick().await;
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            _ = interval.tick() => {
                match renew().await {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(e) => eprintln!(
                        "pingmesh controller: renewing the Silence lease: {e:#}"
                    ),
                }
            }
        }
    }
}

impl OperationLease {
    pub(crate) async fn start(
        store: Store,
        silence: Silence,
        clock: Arc<dyn crate::Clock>,
    ) -> Self {
        Self::start_with_interval(
            store,
            silence,
            clock,
            Duration::from_secs(OPERATION_HEARTBEAT_SECS),
        )
        .await
    }

    pub(crate) async fn start_with_interval(
        store: Store,
        silence: Silence,
        clock: Arc<dyn crate::Clock>,
        interval: Duration,
    ) -> Self {
        let (stop, rx) = tokio::sync::watch::channel(false);
        let now = clock.now();
        let already_over = match renew_op(&store, &silence, now).await {
            Ok(true) => false,
            Ok(false) => true,
            Err(e) => {
                eprintln!(
                    "pingmesh controller: renewing the Silence lease {}: {e:#}",
                    silence.id
                );
                false
            }
        };
        let handle = if already_over {
            None
        } else {
            Some(tokio::spawn(async move {
                let scope =
                    crate::query::QueryScope::background(crate::query::QueryOrigin::Alert, None);
                crate::query::in_scope(
                    scope,
                    run_lease_loop(interval, rx, move || {
                        let store = store.clone();
                        let silence = silence.clone();
                        let clock = clock.clone();
                        async move { renew_op(&store, &silence, clock.now()).await }
                    }),
                )
                .await
            }))
        };
        Self { stop, handle }
    }

    /// Stops renewing and waits briefly for the background task to exit.
    /// A renewal still in flight can only write `silence_leases`, which a
    /// terminal event wins over, so it cannot resurrect the Silence.
    pub(crate) async fn stop(mut self) {
        let _ = self.stop.send(true);
        if let Some(mut handle) = self.handle.take() {
            if tokio::time::timeout(Duration::from_secs(5), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
                let _ = handle.await;
            }
        }
    }
}

/// The Silences derived from Rebuilds noticed or recorded since `since`.
pub(crate) fn from_rebuilds(marks: &[crate::rebuild::RebuildMark]) -> Vec<Silence> {
    marks
        .iter()
        .map(|m| Silence {
            id: format!("rebuilt:{}:{}", m.metro, m.new_instance_id),
            metro: m.metro.clone(),
            source: "rebuild".into(),
            reason: if m.observed {
                format!("a Rebuild of Probe {} was noticed", m.metro)
            } else {
                format!("Probe {} was rebuilt", m.metro)
            },
            from: m.at,
            until: m.at + REBUILD_CAP_SECS,
            until_healthy: true,
            finished_at: Some(m.at),
            lifted_at: None,
            heartbeat_at: None,
            released_at: None,
        })
        .collect()
}

impl Controller {
    /// `silence --metro X --for 2h --reason ...`: holds back the Alerts of
    /// the Probe in `metro` from now for `secs` seconds. Primary only (only
    /// the Primary alerts, and this goes in its ClickHouse).
    ///
    /// The reason must be non-blank and at most [`MAX_REASON_CHARS`]
    /// characters. A Probe that already has a manual Silence in force is
    /// refused with [`AlreadySilenced`] rather than silently extended.
    pub async fn silence(
        &self,
        _role: &PrimaryRole,
        metro: &str,
        secs: i64,
        reason: &str,
    ) -> anyhow::Result<Silence> {
        anyhow::ensure!(self.has_probe(metro), "no Probe in {metro}");
        anyhow::ensure!(secs > 0, "a Silence must last more than 0 seconds");
        let reason = reason.trim();
        anyhow::ensure!(!reason.is_empty(), "a Silence needs a reason");
        anyhow::ensure!(
            reason.chars().count() <= MAX_REASON_CHARS,
            "a Silence reason is at most {MAX_REASON_CHARS} characters"
        );
        let _guard = self.inner.silence_lock.lock().await;
        let now = self.inner.clock.now();
        let active = load(&self.inner.store, now).await?;
        if let Some(silence) = active.into_iter().find(|s| {
            s.metro == metro && s.source == "manual" && s.from <= now && s.is_active_at(now)
        }) {
            return Err(AlreadySilenced { silence }.into());
        }
        let base = format!("manual:{metro}:{now}");
        let s = Silence {
            id: next_id(&self.inner.store, base).await?,
            metro: metro.to_string(),
            source: "manual".into(),
            reason: reason.to_string(),
            from: now,
            until: now + secs,
            until_healthy: false,
            finished_at: None,
            lifted_at: None,
            heartbeat_at: None,
            released_at: None,
        };
        write(&self.inner.store, &s).await?;
        Ok(s)
    }

    /// Lifts every manual Silence in force for `metro` early. Primary only.
    ///
    /// Writes a new version of each lifted row with `lifted_at = now`; its
    /// planned `until`, `from` and reason are preserved as history.
    /// Automatic (`rebuild`/`upgrade`) Silences are never touched. Returns
    /// how many manual Silences were lifted (0 is an idempotent no-op).
    pub async fn lift_manual_silence(
        &self,
        _role: &PrimaryRole,
        metro: &str,
    ) -> anyhow::Result<usize> {
        anyhow::ensure!(self.has_probe(metro), "no Probe in {metro}");
        let _guard = self.inner.silence_lock.lock().await;
        let now = self.inner.clock.now();
        let mut silences = load(&self.inner.store, now).await?;
        let mut lifted = 0;
        for s in &mut silences {
            if s.metro == metro && s.source == "manual" && s.from <= now && s.is_active_at(now) {
                s.lifted_at = Some(now);
                write(&self.inner.store, s).await?;
                lifted += 1;
            }
        }
        Ok(lifted)
    }

    /// Clears one stored automatic operation Silence (rebuild or upgrade)
    /// early, by its exact id, leaving its planned span as history in the
    /// appended `released` event. Primary only. Manual Silences are
    /// refused, and no other automatic Silence is touched.
    pub async fn clear_automatic_silence(
        &self,
        _role: &PrimaryRole,
        metro: &str,
        id: &str,
    ) -> anyhow::Result<Silence> {
        anyhow::ensure!(self.has_probe(metro), "no Probe in {metro}");
        let id = id.trim();
        anyhow::ensure!(!id.is_empty(), "an automatic Silence needs its id");
        let _guard = self.inner.silence_lock.lock().await;
        let now = self.inner.clock.now();
        let Some(mut s) = load_one(&self.inner.store, id).await? else {
            return Err(ClearSilenceError::NotFound {
                metro: metro.to_string(),
                id: id.to_string(),
            }
            .into());
        };
        if s.metro != metro {
            return Err(ClearSilenceError::NotFound {
                metro: metro.to_string(),
                id: id.to_string(),
            }
            .into());
        }
        if s.source == "manual" || !s.is_stored_operation() {
            return Err(ClearSilenceError::NotAutomatic {
                id: s.id.clone(),
                source: s.source.clone(),
            }
            .into());
        }
        if s.released_at.is_some() || !s.is_active_at(now) {
            return Ok(s);
        }
        append_event(&self.inner.store, &s.id, "released", now, None, None).await?;
        s.released_at = Some(now);
        s.heartbeat_at = None;
        Ok(s)
    }

    /// Ends stored automatic operation Silences whose lease expired; called
    /// at startup and from the Primary's alert/read paths.
    pub(crate) async fn expire_stale_operation_silences(&self) -> anyhow::Result<usize> {
        expire_stale_ops(&self.inner.store, self.inner.clock.now()).await
    }

    /// Persists an evaluator release boundary on the stored Silence's
    /// event history.
    pub(crate) async fn release_silence_persistently(
        &self,
        id: &str,
        window: i64,
    ) -> anyhow::Result<()> {
        let store = &self.inner.store;
        let Some(s) = load_one(store, id).await? else {
            return Ok(());
        };
        if s.released_at.is_some() || s.source == "manual" || !s.is_stored_operation() {
            return Ok(());
        }
        append_event(store, id, "released", window, None, None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct MockClock(AtomicI64);
    impl crate::Clock for MockClock {
        fn now(&self) -> i64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    fn test_store(addr: std::net::SocketAddr) -> Store {
        Store::for_test(&format!("http://{addr}"), "pingmesh")
    }

    /// Reads an HTTP/1.1 request: returns (first line, body).
    async fn read_request(sock: &mut tokio::net::TcpStream) -> Option<(String, String)> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let first = head.lines().next().unwrap_or_default().to_string();
        let content_len = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                if k.eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let body = String::from_utf8_lossy(&buf[header_end..]).to_string();
        Some((first, body))
    }

    async fn mock_reply(sock: &mut tokio::net::TcpStream, status: &str, body: &str) {
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = sock.write_all(resp.as_bytes()).await;
    }

    /// A realistic operator clear-vs-renew race at the model level:
    /// a terminal clear event must win over a lease that lands after it.
    #[test]
    fn terminal_events_win_over_a_later_heartbeat_and_guarded_expiry() {
        let base = Silence {
            id: "upgrade:fra:100".into(),
            metro: "fra".into(),
            source: "upgrade".into(),
            reason: "op".into(),
            from: 100,
            until: 3700,
            until_healthy: true,
            finished_at: None,
            lifted_at: None,
            heartbeat_at: None,
            released_at: None,
        };
        let cleared = vec![EventRow {
            id: base.id.clone(),
            kind: "released".into(),
            at: 200,
            until_ts: None,
            guard_heartbeat: None,
        }];
        let s = effective(base.clone(), Some(250), &cleared);
        assert_eq!(s.released_at, Some(200));
        assert_eq!(s.heartbeat_at, None, "a later heartbeat cannot resurrect");
        assert!(!s.is_active_at(250));

        // A concurrent expiry guarded on heartbeat 120 is ignored when a
        // later renewal to 400 landed.
        let expired = vec![EventRow {
            id: base.id.clone(),
            kind: "expired".into(),
            at: 500,
            until_ts: Some(500),
            guard_heartbeat: Some(120),
        }];
        let revived = effective(base.clone(), Some(400), &expired);
        assert_eq!(revived.finished_at, None);
        assert!(revived.is_active_at(500));
        assert_eq!(revived.heartbeat_at, Some(400));

        let stale = effective(base, Some(120), &expired);
        assert_eq!(stale.finished_at, Some(500));
        assert_eq!(stale.until, 500);
        assert!(!stale.is_active_at(500));
    }

    #[tokio::test]
    async fn lease_loop_renews_periodically_stops_on_terminal_and_drop() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (stop, rx) = tokio::sync::watch::channel(false);
        let c = calls.clone();
        let handle = tokio::spawn(run_lease_loop(Duration::from_millis(10), rx, move || {
            let c = c.clone();
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            }
        }));
        tokio::time::timeout(Duration::from_secs(2), async {
            while calls.load(Ordering::SeqCst) < 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the lease loop renews while the operation runs");
        let _ = stop.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("stop ends the loop")
            .unwrap();
        let after_stop = calls.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(calls.load(Ordering::SeqCst), after_stop);

        // A terminal renewal result (`Ok(false)`) stops the loop, and
        // dropping the sender (cancelled operation) does too.
        let calls = Arc::new(AtomicUsize::new(0));
        let (stop, rx) = tokio::sync::watch::channel(false);
        let c = calls.clone();
        let handle = tokio::spawn(run_lease_loop(Duration::from_millis(5), rx, move || {
            let c = c.clone();
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                Ok(false)
            }
        }));
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("Ok(false) ends the loop")
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        drop(stop);

        let calls = Arc::new(AtomicUsize::new(0));
        let (stop, rx) = tokio::sync::watch::channel(false);
        let c = calls.clone();
        let handle = tokio::spawn(run_lease_loop(Duration::from_millis(10), rx, move || {
            let c = c.clone();
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            }
        }));
        tokio::time::sleep(Duration::from_millis(25)).await;
        drop(stop);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("dropping the stop sender ends the loop")
            .unwrap();
    }

    /// Drives the real `OperationLease::start_with_interval`/`renew_op`
    /// against a small HTTP mock of ClickHouse: initial renewal, periodic
    /// renewals, and stop all write `silence_leases` rows for the right id.
    #[tokio::test]
    async fn operation_lease_start_writes_initial_and_periodic_renewals_then_stops() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let inserts = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let log = inserts.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let log = log.clone();
                tokio::spawn(async move {
                    let Some((first, body)) = read_request(&mut sock).await else {
                        return;
                    };
                    let sql = if first.contains("INSERT") {
                        first.clone()
                    } else {
                        body.clone()
                    };
                    if first.contains("silence_leases") && !body.contains("FROM silence_leases") {
                        // The INSERT statement is in the URL; the row is in the body.
                        log.lock().await.push(body);
                        mock_reply(&mut sock, "200 OK", "").await;
                    } else if sql.contains("FROM silence_events") {
                        mock_reply(&mut sock, "200 OK", "").await;
                    } else if sql.contains("FROM silence_leases") {
                        mock_reply(&mut sock, "200 OK", "").await;
                    } else if sql.contains("FROM silences") {
                        let row = r#"{"id":"upgrade:fra:100","metro":"fra","source":"upgrade","reason":"op","from_ts":100,"until_ts":3700,"until_healthy":1,"finished_at":null,"lifted_at":null,"heartbeat_at":null,"released_at":null}"#;
                        mock_reply(&mut sock, "200 OK", &format!("{row}\n")).await;
                    } else {
                        mock_reply(&mut sock, "200 OK", "").await;
                    }
                });
            }
        });
        let store = test_store(addr);
        let silence = Silence {
            id: "upgrade:fra:100".into(),
            metro: "fra".into(),
            source: "upgrade".into(),
            reason: "op".into(),
            from: 100,
            until: 3700,
            until_healthy: true,
            finished_at: None,
            lifted_at: None,
            heartbeat_at: None,
            released_at: None,
        };
        let clock = Arc::new(MockClock(AtomicI64::new(100)));
        let lease =
            OperationLease::start_with_interval(store, silence, clock, Duration::from_millis(10))
                .await;
        {
            let rows = inserts.lock().await;
            assert!(
                rows.iter().any(|r| r.contains("upgrade:fra:100")),
                "{rows:?}"
            );
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let n = inserts.lock().await.len();
                if n >= 3 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the lease renews while the operation runs");
        lease.stop().await;
        let after = inserts.lock().await.len();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(inserts.lock().await.len(), after);
        server.abort();
    }

    /// `finish_op_reliably` retries a transient ClickHouse failure and
    /// still appends the terminal event.
    #[tokio::test]
    async fn finish_op_reliably_retries_a_transient_failure() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let attempts_server = attempts.clone();
        let seen_server = seen.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let attempts = attempts_server.clone();
                let seen = seen_server.clone();
                tokio::spawn(async move {
                    let Some((_, body)) = read_request(&mut sock).await else {
                        return;
                    };
                    let n = attempts.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        mock_reply(
                            &mut sock,
                            "500 Internal Server Error",
                            "Code: 241 transient",
                        )
                        .await;
                    } else {
                        seen.lock().await.push(body);
                        mock_reply(&mut sock, "200 OK", "").await;
                    }
                });
            }
        });
        let store = test_store(addr);
        let silence = Silence {
            id: "upgrade:fra:100".into(),
            metro: "fra".into(),
            source: "upgrade".into(),
            reason: "op".into(),
            from: 100,
            until: 3700,
            until_healthy: true,
            finished_at: None,
            lifted_at: None,
            heartbeat_at: None,
            released_at: None,
        };
        finish_op_reliably(&store, silence, true, 200, "upgrading fra").await;
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            2,
            "one retry after the transient 500"
        );
        let rows = seen.lock().await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(rows[0].contains("upgrade:fra:100"));
        assert!(rows[0].contains("\"kind\":\"finished\""));
        server.abort();
    }
}
