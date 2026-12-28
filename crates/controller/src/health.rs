//! Probe health and Host-suspect.
//!
//! Each Window an Agent exports carries its Probe's health: CPU steal, load
//! and clock offset (`pingmesh_export::ProbeHealth`). They are stored in
//! `probe_health`, one row per Probe and Window (90 days):
//!
//! ```sql
//! CREATE TABLE probe_health (
//!     source          LowCardinality(String),   -- the Probe's Metro
//!     window_start    DateTime('UTC'),
//!     steal_pct       Nullable(Float64),
//!     load1           Nullable(Float64),
//!     clock_offset_ms Nullable(Float64),
//!     inserted_at     DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
//! ) ENGINE = ReplacingMergeTree(inserted_at)
//! PARTITION BY toYYYYMM(window_start)
//! ORDER BY (source, window_start)
//! TTL window_start + INTERVAL 90 DAY;
//! ```
//!
//! A Window without health (an Agent that predates it, or one that could not
//! sample) has no row. A redelivered Window replaces its row (read with
//! `FINAL`).
//!
//! **Host-suspect** (spec, "State engine rules"): a Probe is Host-suspect in
//! a Window when its steal that Window is *over*
//! `thresholds.host_suspect_steal_pct` (10 by default). The Matrix lists
//! such Probes (`host_suspect`, see [`crate::matrix`]) and the page puts an
//! icon on their row and column. It is a flag on top of Pair states and
//! never changes one.
//!
//! **Clock-suspect** (ADR-0015): a Probe is Clock-suspect in a Window when
//! the magnitude of its reported `clock_offset_ms` is *over*
//! `thresholds.clock_suspect_offset_ms` (5 ms by default). Like Host-suspect
//! it is shown on the Probe's row and column and changes no Pair's state;
//! unlike it, it withholds only absolute one-way delay (see
//! [`crate::pair`]) and leaves round-trip time and loss fully in use. A
//! missing offset (unsynchronised clock, or an older Agent) is not a
//! Clock-suspect flag, but it cannot support a corrected one-way figure.

use std::collections::{HashMap, HashSet};

use pingmesh_export::{WINDOW_SECS, Window};
use serde::{Deserialize, Serialize};

use crate::Controller;
use crate::store::Store;

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS probe_health (
        source          LowCardinality(String),
        window_start    DateTime('UTC'),
        steal_pct       Nullable(Float64),
        load1           Nullable(Float64),
        clock_offset_ms Nullable(Float64),
        inserted_at     DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
    ) ENGINE = ReplacingMergeTree(inserted_at)
    PARTITION BY toYYYYMM(window_start)
    ORDER BY (source, window_start)
    TTL window_start + INTERVAL 90 DAY";

pub(crate) async fn prepare(store: &Store) -> anyhow::Result<()> {
    store.run_ddl(SCHEMA, &[], None, true).await?;
    store
        .partition_by_time("probe_health", SCHEMA, "toYYYYMM(window_start)")
        .await?;
    Ok(())
}

/// Stores the Windows' Probe health in one INSERT. Storing a Window again
/// replaces it. Collecting a round passes every Probe's Windows together,
/// so a round's one-row health writes become a single statement.
pub(crate) async fn store_health<'a>(
    store: &Store,
    windows: impl IntoIterator<Item = &'a Window>,
) -> anyhow::Result<()> {
    let mut body = String::new();
    for w in windows {
        let Some(h) = &w.health else { continue };
        let row = serde_json::json!({
            "source": w.metro,
            "window_start": w.start,
            "steal_pct": h.steal_pct,
            "load1": h.load1,
            "clock_offset_ms": h.clock_offset_ms,
        });
        body += &row.to_string();
        body.push('\n');
    }
    if !body.is_empty() {
        store
            .run_write(
                "INSERT INTO probe_health (source, window_start, steal_pct, load1, clock_offset_ms) FORMAT JSONEachRow",
                &[],
                Some(body),
                true,
            )
            .await?;
    }
    Ok(())
}

/// One Probe's readings in one Window. Each is `null` if the Agent could
/// not take it.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct Reading {
    pub steal_pct: Option<f64>,
    pub load1: Option<f64>,
    pub clock_offset_ms: Option<f64>,
}

/// A Probe the Matrix flags in its Window.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct HostSuspect {
    pub probe: String,
    /// Its CPU steal in the Window, over the threshold.
    pub steal_pct: f64,
}

/// A Probe the Matrix flags as Clock-suspect in its Window.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ClockSuspect {
    pub probe: String,
    /// Its reported clock offset in the Window, in ms, over the threshold
    /// in magnitude (signed as the Agent reported it: positive is ahead).
    pub clock_offset_ms: f64,
}

#[derive(Deserialize)]
struct Row {
    source: String,
    window_start: i64,
    steal_pct: Option<f64>,
    load1: Option<f64>,
    clock_offset_ms: Option<f64>,
}

impl Row {
    fn reading(&self) -> Reading {
        Reading {
            steal_pct: self.steal_pct,
            load1: self.load1,
            clock_offset_ms: self.clock_offset_ms,
        }
    }
}

/// Every reading of `probes` in the Windows `from..=to`, by (Probe, Window).
async fn readings(
    store: &Store,
    probes: &[&str],
    from: i64,
    to: i64,
) -> anyhow::Result<HashMap<(String, i64), Reading>> {
    let rows: Vec<Row> = store
        .select(
            "SELECT source, toInt64(toUnixTimestamp(window_start)) AS window_start,
                    steal_pct, load1, clock_offset_ms
             FROM probe_health FINAL
             WHERE source IN {probes:Array(String)}
               AND window_start >= toDateTime({from:Int64}, 'UTC')
               AND window_start <= toDateTime({to:Int64}, 'UTC')
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[
                (
                    "probes",
                    format!(
                        "[{}]",
                        probes
                            .iter()
                            .map(|p| format!("'{}'", p.replace('\\', "\\\\").replace('\'', "\\'")))
                            .collect::<Vec<_>>()
                            .join(",")
                    ),
                ),
                ("from", from.to_string()),
                ("to", to.to_string()),
            ],
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| ((r.source.clone(), r.window_start), r.reading()))
        .collect())
}

/// One Probe's health for the Pair page.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ProbeHealthView {
    pub probe: String,
    /// Over the threshold in the Window shown.
    pub host_suspect: bool,
    /// The steal threshold in force, percent.
    pub threshold_pct: f64,
    /// Over the clock-offset threshold in the Window shown.
    #[serde(default)]
    pub clock_suspect: bool,
    /// The clock-offset threshold in force, ms.
    #[serde(default)]
    pub clock_threshold_ms: f64,
    /// The readings in the Window shown; `null` if the Probe sent none.
    pub now: Option<Reading>,
    /// Windows with readings in the page's history, oldest first.
    pub history: Vec<HealthPoint>,
    /// Windows of the history in which steal was over the threshold.
    pub windows_over_threshold: u32,
    /// The highest steal in the history, `null` with no readings.
    pub max_steal_pct: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct HealthPoint {
    pub window_start: i64,
    #[serde(flatten)]
    pub reading: Reading,
}

impl Controller {
    /// The Probes that are Host-suspect and Clock-suspect in the Window at
    /// `window_start`, in config order. One probe_health read answers both
    /// flags, so a Matrix does not query the same table and Window twice.
    pub(crate) async fn suspects_at(
        &self,
        window_start: i64,
    ) -> anyhow::Result<(Vec<HostSuspect>, Vec<ClockSuspect>)> {
        let probes: Vec<String> = self.probes().into_iter().map(|p| p.metro).collect();
        let refs: Vec<&str> = probes.iter().map(String::as_str).collect();
        let found = readings(&self.inner.store, &refs, window_start, window_start).await?;
        let steal_threshold = self.inner.config.thresholds.host_suspect_steal_pct;
        let clock_threshold = self.inner.config.thresholds.clock_suspect_offset_ms;
        let mut host = Vec::new();
        let mut clock = Vec::new();
        for probe in probes {
            let Some(reading) = found.get(&(probe.clone(), window_start)) else {
                continue;
            };
            if let Some(steal) = reading.steal_pct
                && steal > steal_threshold
            {
                host.push(HostSuspect {
                    probe: probe.clone(),
                    steal_pct: steal,
                });
            }
            if let Some(offset) = reading.clock_offset_ms
                && offset.abs() > clock_threshold
            {
                clock.push(ClockSuspect {
                    probe,
                    clock_offset_ms: offset,
                });
            }
        }
        Ok((host, clock))
    }

    /// The Probes that are Host-suspect in the Window at `window_start`,
    /// in config order.
    pub(crate) async fn host_suspects(
        &self,
        window_start: i64,
    ) -> anyhow::Result<Vec<HostSuspect>> {
        Ok(self.suspects_at(window_start).await?.0)
    }

    /// Which Windows of `from..=to` each Probe was Host-suspect in: its
    /// CPU steal was over `thresholds.host_suspect_steal_pct`. One query
    /// for the whole span, so the Triage view's day range can apply the
    /// Now range's Host-suspect rule Window by Window.
    pub(crate) async fn host_suspects_over(
        &self,
        from: i64,
        to: i64,
    ) -> anyhow::Result<HashMap<String, HashSet<i64>>> {
        let probes: Vec<String> = self.probes().into_iter().map(|p| p.metro).collect();
        #[derive(Deserialize)]
        struct SuspectRow {
            source: String,
            window_start: i64,
        }
        let threshold = self.inner.config.thresholds.host_suspect_steal_pct;
        let rows: Vec<SuspectRow> = self
            .inner
            .store
            .select(
                "SELECT source, toInt64(toUnixTimestamp(window_start)) AS window_start
                 FROM probe_health FINAL
                 WHERE source IN {probes:Array(String)}
                   AND window_start >= toDateTime({from:Int64}, 'UTC')
                   AND window_start <= toDateTime({to:Int64}, 'UTC')
                   AND steal_pct > {threshold:Float64}
                 SETTINGS output_format_json_quote_64bit_integers = 0",
                &[
                    (
                        "probes",
                        format!(
                            "[{}]",
                            probes
                                .iter()
                                .map(|p| crate::timeline::quote(p))
                                .collect::<Vec<_>>()
                                .join(",")
                        ),
                    ),
                    ("from", from.to_string()),
                    ("to", to.to_string()),
                    ("threshold", threshold.to_string()),
                ],
            )
            .await?;
        let mut out: HashMap<String, HashSet<i64>> = HashMap::new();
        for r in rows {
            out.entry(r.source).or_default().insert(r.window_start);
        }
        Ok(out)
    }

    /// The health of `probe` for a Pair page of `history` Windows ending at
    /// `window_start`.
    pub(crate) async fn health_views(
        &self,
        probes: [&str; 2],
        from: i64,
        window_start: i64,
    ) -> anyhow::Result<[ProbeHealthView; 2]> {
        debug_assert!(from <= window_start && (window_start - from) % WINDOW_SECS == 0);
        let found = readings(&self.inner.store, &probes, from, window_start).await?;
        let threshold = self.inner.config.thresholds.host_suspect_steal_pct;
        let clock_threshold = self.inner.config.thresholds.clock_suspect_offset_ms;
        Ok(probes.map(|probe| {
            let mut history: Vec<HealthPoint> = found
                .iter()
                .filter(|((p, _), _)| p == probe)
                .map(|((_, w), r)| HealthPoint {
                    window_start: *w,
                    reading: *r,
                })
                .collect();
            history.sort_by_key(|p| p.window_start);
            let steals = || history.iter().filter_map(|p| p.reading.steal_pct);
            let now = found.get(&(probe.to_string(), window_start)).copied();
            ProbeHealthView {
                probe: probe.to_string(),
                host_suspect: now
                    .and_then(|r| r.steal_pct)
                    .is_some_and(|steal| steal > threshold),
                threshold_pct: threshold,
                clock_suspect: now
                    .and_then(|r| r.clock_offset_ms)
                    .is_some_and(|offset| offset.abs() > clock_threshold),
                clock_threshold_ms: clock_threshold,
                now,
                windows_over_threshold: steals().filter(|s| *s > threshold).count() as u32,
                max_steal_pct: steals().reduce(f64::max),
                history,
            }
        }))
    }
}
