//! Production-shaped Triage fixtures, measurements and golden helpers for
//! issue #69.
//!
//! The fixture is synthetic: 33 Probes (1,056 ordered Pairs), a seven-day
//! hourly history plus two days of one-minute Windows (the day range and
//! the same day seven days earlier, which the full-day oracle slides its
//! Baseline over), production thresholds (`loss_windows = 15`,
//! `loss_min_pings = 300`), and the production ClickHouse version
//! (26.11.25.11) and tuning limits from
//! `deploy/controller-clickhouse-tuning.sh`.
//!
//! It uses only public Controller behaviour and existing config fields so
//! the same file compiles and runs against unmodified `54d1aaf` and the
//! fixed tree. Fixture rows are written with SQL against the real
//! ClickHouse schema the Controller creates on start. Both anchors are
//! supported from one seeded database:
//!
//! - [`Anchor::Aligned`]: the shown Window is the last Window of the
//!   previous clock hour (`floor_to_hour_utc(now) - 60 s`), so the 24h
//!   range is 24 complete clock hours.
//! - [`Anchor::MidHour`]: the shown Window is minute 23 of the current
//!   clock hour, so the current hour is unrolled and the range spans 25
//!   clock hours (23 complete, plus the previous day's partial first hour
//!   and the current partial hour).
//!
//! Relative-time normalisation replaces every absolute timestamp and UTC
//! rendering in the model/page with an offset from `range_start`, so the
//! committed goldens do not depend on the wall-clock hour the test runs in.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pingmesh_controller::config::Thresholds;
use pingmesh_export::Protocol;
use serde::Deserialize;
use serde_json::Value;

use super::*;

/// 33 Metros in fixture order. `m00`..`m32` would work too; airport codes
/// keep the HTML and Episode ids easy to read.
pub const PRODUCTION_METROS: [&str; 33] = [
    "ams", "fra", "sjc", "nyc", "lhr", "sin", "syd", "gru", "hnd", "bom", "jnb", "yyz", "cdg",
    "waw", "mia", "sao", "mad", "bcn", "mil", "vie", "prg", "sto", "osl", "hel", "cph", "bru",
    "zrh", "lis", "dub", "ath", "ist", "dxb", "bkk",
];

pub const PRODUCTION_PAIRS: usize = 33 * 32;
pub const DAY_WINDOWS: i64 = 24 * 60;
pub const DAY_SECS: i64 = 86_400;

/// The six fixture shapes requested by the issue #69 plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FixtureKind {
    /// ~71% of Pairs (750/1,056) each have six latency-bad Windows in
    /// separate clock hours (4,500 Episodes, six candidate hours a Pair).
    Dense,
    /// Every Pair unreachable for three ten-Window events in separate
    /// hours: near-100% candidates and Mesh-wide Probe mass events.
    MassEvent,
    /// One Pair bad; almost everything else healthy.
    Sparse,
    /// One Probe rebuilt during the range, with one latency Episode.
    Rebuild,
    /// One Probe misses five Windows and their receipts.
    Stale,
    /// One Host-suspect Probe claims five bad outbound Pairs.
    HostSuspect,
}

impl FixtureKind {
    pub const ALL: [FixtureKind; 6] = [
        FixtureKind::Dense,
        FixtureKind::MassEvent,
        FixtureKind::Sparse,
        FixtureKind::Rebuild,
        FixtureKind::Stale,
        FixtureKind::HostSuspect,
    ];

    pub fn name(self) -> &'static str {
        match self {
            FixtureKind::Dense => "dense",
            FixtureKind::MassEvent => "mass_event",
            FixtureKind::Sparse => "sparse",
            FixtureKind::Rebuild => "rebuild",
            FixtureKind::Stale => "stale",
            FixtureKind::HostSuspect => "host_suspect",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Anchor {
    Aligned,
    MidHour,
}

impl Anchor {
    pub const ALL: [Anchor; 2] = [Anchor::Aligned, Anchor::MidHour];

    pub fn name(self) -> &'static str {
        match self {
            Anchor::Aligned => "aligned",
            Anchor::MidHour => "mid_hour",
        }
    }
}

/// Clock time and shown Window for one anchor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnchorTimes {
    /// The Controller's manual Clock.
    pub now: i64,
    /// Start of the shown Window (`current_window()`).
    pub shown: i64,
    /// Start of the 24h range (`shown - 1439 * 60`).
    pub range_start: i64,
}

pub fn wall_hour() -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    now - now.rem_euclid(3600)
}

pub fn anchor_times(anchor: Anchor, hour0: i64) -> AnchorTimes {
    match anchor {
        Anchor::Aligned => {
            let shown = hour0 - 60;
            AnchorTimes {
                // current_window() = floor((now - 30)/60)*60 - 60.
                now: hour0 + 30,
                shown,
                range_start: shown - (DAY_WINDOWS - 1) * 60,
            }
        }
        Anchor::MidHour => {
            let shown = hour0 + 23 * 60;
            AnchorTimes {
                now: shown + 90,
                shown,
                range_start: shown - (DAY_WINDOWS - 1) * 60,
            }
        }
    }
}

/// A seeded production-shaped database, with a Controller positioned at
/// one anchor. Cheap to re-position at the other anchor with
/// [`ProductionFixture::restart_at`] without re-seeding.
pub struct ProductionFixture {
    pub controller: TestController,
    pub kind: FixtureKind,
    pub protocol: Protocol,
    pub anchor: Anchor,
    pub hour0: i64,
    pub times: AnchorTimes,
    /// A Window offset used by the fixture to place abnormalities inside
    /// both anchors' ranges.
    pub aligned_first: i64,
}

impl ProductionFixture {
    pub async fn seed(kind: FixtureKind, anchor: Anchor) -> Self {
        Self::seed_at(kind, anchor, wall_hour()).await
    }

    pub async fn seed_at(kind: FixtureKind, anchor: Anchor, hour0: i64) -> Self {
        Self::seed_at_protocol(kind, anchor, hour0, Protocol::Tcp).await
    }

    /// Like [`Self::seed_at`], with the seeded IPv4 rows carrying
    /// `protocol` (TCP/STAMP/ICMP/Payload) for the protocol matrix.
    pub async fn seed_at_protocol(
        kind: FixtureKind,
        anchor: Anchor,
        hour0: i64,
        protocol: Protocol,
    ) -> Self {
        let times = anchor_times(anchor, hour0);
        let clock = ManualClock::at(times.now);
        let agents = FakeAgents::default();
        let controller = TestController::start_over_with(&PRODUCTION_METROS, clock, &agents, |c| {
            c.thresholds = Thresholds::default();
            if std::env::var_os("PINGMESH_FIXTURE_TIMING").is_some() {
                c.http.server_timing = true;
            }
        })
        .await;
        let fixture = Self {
            controller,
            kind,
            protocol,
            anchor,
            hour0,
            times,
            aligned_first: hour0 - DAY_SECS,
        };
        fixture.seed_rows().await;
        fixture
    }

    /// Stop the Controller and start a fresh one on the same database and
    /// Clock at `anchor`, so the read cache is cold. Does not re-seed.
    pub async fn restart_at(self, anchor: Anchor) -> Self {
        self.restart_at_with(anchor, |_| {}).await
    }

    /// Like [`Self::restart_at`], with the Controller config edited before
    /// starting (e.g. a raised `[triage] day_timeout_ms`).
    pub async fn restart_at_with(
        mut self,
        anchor: Anchor,
        edit: impl FnOnce(&mut pingmesh_controller::config::ControllerConfig),
    ) -> Self {
        let times = anchor_times(anchor, self.hour0);
        self.controller.clock.set(times.now);
        let agents = FakeAgents::default();
        self.controller = self.controller.restart_over_with(&agents, edit).await;
        self.anchor = anchor;
        self.times = times;
        self
    }

    pub async fn get_json(&self, path_and_query: &str) -> Value {
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(180))
            .build()
            .unwrap();
        let resp = http
            .get(format!("{}{path_and_query}", self.controller.base_url))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        assert!(
            status.is_success(),
            "GET {path_and_query}: {status}: {text}"
        );
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path_and_query}: {e}"))
    }

    pub async fn get_html(&self, path_and_query: &str) -> String {
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(180))
            .build()
            .unwrap();
        let resp = http
            .get(format!("{}{path_and_query}", self.controller.base_url))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        assert!(
            status.is_success(),
            "GET {path_and_query}: {status}: {text}"
        );
        text
    }

    pub fn normalize_json(&self, value: &Value) -> Value {
        normalize_json_value(value, self.times.range_start, self.times.shown)
    }

    pub fn normalize_html(&self, html: &str) -> String {
        normalize_html_text(html, self.times.range_start, self.times.shown)
    }

    pub async fn optimize_final(&self) {
        for table in [
            "windows",
            "windows_hourly",
            "received_windows",
            "probe_health",
            "probe_rebuilds",
            "rollup_progress",
        ] {
            let exists: Vec<Value> = self
                .controller
                .sql(&format!(
                    "SELECT count() AS n FROM system.tables WHERE database = currentDatabase() AND name = '{table}'"
                ))
                .await;
            if exists[0]["n"].as_u64().unwrap_or(0) > 0 {
                self.controller
                    .exec_sql(&format!("OPTIMIZE TABLE {table} FINAL"))
                    .await;
            }
        }
    }

    async fn exec(&self, sql: &str) {
        self.controller.exec_sql(sql).await;
    }

    async fn seed_rows(&self) {
        let kind = self.kind;
        let proto = self.protocol.as_str();
        let hour0 = self.hour0;
        let aligned_first = self.aligned_first;
        let t0 = hour0 - 7200; // well before the hourly rollups' rolled_at
        let t1 = t0 + 1;
        // Union current-day minute range: from 14 minutes before the aligned
        // range start (loss lookback) through the mid-hour shown Window.
        let cur_start = aligned_first - 14 * 60;
        let union_minutes: usize = 1478;
        let old_start = cur_start - 7 * DAY_SECS;
        // Stale fixture: Probe index 2 misses five Windows at +6h.
        let stale_probe = 2i64;
        let stale_start_idx = (14 * 60 + 6 * 3600) / 60; // from cur_start

        // Helper tables for deterministic fixture generation. Memory tables
        // are dropped at the end of seeding.
        self.exec("DROP TABLE IF EXISTS fixture_metros").await;
        self.exec("DROP TABLE IF EXISTS fixture_pairs").await;
        self.exec("DROP TABLE IF EXISTS fixture_hist").await;

        let mut metros_sql = String::from(
            "CREATE TABLE fixture_metros (i UInt32, name String) ENGINE = Memory AS SELECT * FROM values('i UInt32, name String'",
        );
        for (i, m) in PRODUCTION_METROS.iter().enumerate() {
            metros_sql += &format!(", ({i}, '{m}')");
        }
        metros_sql += ")";
        self.exec(&metros_sql).await;

        self.exec(
            "CREATE TABLE fixture_pairs (s UInt32, d UInt32, source String, destination String, base_bucket UInt32, ordinal UInt32)
             ENGINE = Memory AS
             SELECT s.i AS s, d.i AS d, s.name AS source, d.name AS destination,
                    toUInt32(40 + ((s.i * 7 + d.i * 13) % 61)) AS base_bucket,
                    toUInt32(s.i * 32 + if(d.i > s.i, d.i - 1, d.i)) AS ordinal
             FROM fixture_metros AS s, fixture_metros AS d
             WHERE s.i != d.i",
        )
        .await;
        self.exec(
            "CREATE TABLE fixture_hist (b UInt32, hist_min Array(UInt32), hist_hour Array(UInt64))
             ENGINE = Memory AS
             SELECT number AS b,
                    arrayMap(x -> if(x = toUInt32(number), toUInt32(8),
                                  if(x = toUInt32(number + 1), toUInt32(7),
                                  if(x = toUInt32(number + 2), toUInt32(5), toUInt32(0)))),
                             range(468)) AS hist_min,
                    arrayMap(x -> if(x >= toUInt32(number) AND x < toUInt32(number + 6),
                                     toUInt64(200), toUInt64(0)),
                             range(468)) AS hist_hour
             FROM numbers(350)",
        )
        .await;

        // Healthy base Window rows for all Pairs: current union and the
        // same window set seven days earlier (the oracle's old-day slide).
        let stale_skip = if kind == FixtureKind::Stale {
            format!(
                "AND NOT (p.s = {stale_probe} AND n.number >= {stale_start_idx} AND n.number < {})",
                stale_start_idx + 5
            )
        } else {
            String::new()
        };
        for (label, start) in [("current", cur_start), ("old", old_start)] {
            let skip = if label == "current" { &stale_skip } else { "" };
            let skip = if skip.is_empty() {
                String::new()
            } else {
                skip.to_string()
            };
            self.exec(&format!(
                "INSERT INTO windows
                   (source, destination, family, protocol, window_start, sent, answered,
                    histogram, reflected, forward_histogram, reverse_histogram, inserted_at)
                 SELECT p.source, p.destination, 'ipv4', '{proto}',
                        toDateTime({start} + n.number * 60, 'UTC'),
                        20, 20, h.hist_min, NULL, [], [],
                        toDateTime64({t0}, 9, 'UTC')
                 FROM numbers({union_minutes}) AS n, fixture_pairs AS p, fixture_hist AS h
                 WHERE h.b = p.base_bucket {skip}
                 SETTINGS max_block_size = 65536, max_insert_block_size = 65536, max_threads = 4"
            ))
            .await;
        }

        // Fixture-specific bad rows (later inserted_at replaces the base
        // row through ReplacingMergeTree FINAL).
        let drift_bucket = 230u32; // yellow latency without reaching red
        let _ = drift_bucket;
        match kind {
            FixtureKind::Dense => {
                // 750 of 1,056 Pairs each have six latency-bad Windows, spread
                // across six separate clock hours so a Pair yields six
                // Episodes and six candidate hours (a production-shaped
                // candidate/hydration load, not one bad Window a Pair).
                self.exec(&format!(
                    "INSERT INTO windows
                       (source, destination, family, protocol, window_start, sent, answered,
                        histogram, reflected, forward_histogram, reverse_histogram, inserted_at)
                     SELECT p.source, p.destination, 'ipv4', '{proto}',
                            toDateTime({aligned_first} + ((1 + n.number * 4) * 60
                                       + ((p.ordinal * 37 + n.number * 11) % 60)) * 60, 'UTC'),
                            20, 20, h.hist_min, NULL, [], [],
                            toDateTime64({t1}, 9, 'UTC')
                     FROM fixture_pairs AS p, fixture_hist AS h, numbers(6) AS n
                     WHERE p.ordinal < 750 AND h.b = 230
                     SETTINGS max_block_size = 65536, max_insert_block_size = 65536"
                ))
                .await;
            }
            FixtureKind::MassEvent => {
                // Near-100% candidate Pairs: three ten-minute Mesh-wide
                // Unreachable events (every Pair is bad in three hours).
                self.exec(&format!(
                    "INSERT INTO windows
                       (source, destination, family, protocol, window_start, sent, answered,
                        histogram, reflected, forward_histogram, reverse_histogram, inserted_at)
                     SELECT p.source, p.destination, 'ipv4', '{proto}',
                            toDateTime({aligned_first} + ((1 + e.number * 4) * 60 + n.number) * 60, 'UTC'),
                            20, 0, emptyArrayUInt32(), NULL, [], [],
                            toDateTime64({t1}, 9, 'UTC')
                     FROM numbers(3) AS e, numbers(10) AS n, fixture_pairs AS p
                     SETTINGS max_block_size = 65536, max_insert_block_size = 65536"
                ))
                .await;
            }
            FixtureKind::Sparse => {
                self.exec(&format!(
                    "INSERT INTO windows
                       (source, destination, family, protocol, window_start, sent, answered,
                        histogram, reflected, forward_histogram, reverse_histogram, inserted_at)
                     SELECT p.source, p.destination, 'ipv4', '{proto}',
                            toDateTime({aligned_first} + (600 + n.number) * 60, 'UTC'),
                            20, 0, emptyArrayUInt32(), NULL, [], [],
                            toDateTime64({t1}, 9, 'UTC')
                     FROM numbers(5) AS n, fixture_pairs AS p
                     WHERE p.s = 0 AND p.d = 1
                     SETTINGS max_block_size = 65536, max_insert_block_size = 65536"
                ))
                .await;
            }
            FixtureKind::Rebuild => {
                self.exec(&format!(
                    "INSERT INTO windows
                       (source, destination, family, protocol, window_start, sent, answered,
                        histogram, reflected, forward_histogram, reverse_histogram, inserted_at)
                     SELECT p.source, p.destination, 'ipv4', '{proto}',
                            toDateTime({aligned_first} + 200 * 60, 'UTC'),
                            20, 20, h.hist_min, NULL, [], [],
                            toDateTime64({t1}, 9, 'UTC')
                     FROM fixture_pairs AS p, fixture_hist AS h
                     WHERE p.s = 5 AND p.d = 2 AND h.b = 230"
                ))
                .await;
            }
            FixtureKind::Stale => {
                // Only the stale gap: no other bad Pairs.
            }
            FixtureKind::HostSuspect => {
                self.exec(&format!(
                    "INSERT INTO windows
                       (source, destination, family, protocol, window_start, sent, answered,
                        histogram, reflected, forward_histogram, reverse_histogram, inserted_at)
                     SELECT p.source, p.destination, 'ipv4', '{proto}',
                            toDateTime({aligned_first} + (360 + n.number) * 60, 'UTC'),
                            20, 20, h.hist_min, NULL, [], [],
                            toDateTime64({t1}, 9, 'UTC')
                     FROM numbers(10) AS n, fixture_pairs AS p, fixture_hist AS h
                     WHERE p.s = 1 AND p.d IN (0, 2, 3, 4, 5) AND h.b = 230
                     SETTINGS max_block_size = 65536, max_insert_block_size = 65536"
                ))
                .await;
                self.exec(&format!(
                    "INSERT INTO probe_health
                       (source, window_start, steal_pct, load1, clock_offset_ms)
                     SELECT m.name, toDateTime({aligned_first} + (360 + n.number) * 60, 'UTC'),
                            20.0, 0.2, 1.5
                     FROM fixture_metros AS m, numbers(30) AS n
                     WHERE m.i = 1"
                ))
                .await;
            }
        }

        if kind == FixtureKind::Rebuild {
            self.exec(&format!(
                "INSERT INTO probe_rebuilds
                   (metro, rebuilt_at, old_instance_id, new_instance_id, plan, observed)
                 VALUES ('{}', toDateTime({}, 'UTC'), 'old-instance', 'new-instance', 'fixture rebuild', 1)",
                PRODUCTION_METROS[5],
                aligned_first + 8 * 3600
            ))
            .await;
        }

        // Delivery receipts: every Probe delivered every Window from one
        // day before the aligned range through the mid-hour shown Window,
        // except the Stale fixture's five missing Windows.
        let receipt_count: usize = 2904;
        let stale_receipt_idx = (DAY_SECS + 6 * 3600) / 60;
        let receipt_skip = if kind == FixtureKind::Stale {
            format!(
                "WHERE NOT (m.i = {stale_probe} AND n.number >= {stale_receipt_idx} AND n.number < {})",
                stale_receipt_idx + 5
            )
        } else {
            String::new()
        };
        self.exec(&format!(
            "INSERT INTO received_windows (source, window_start, inserted_at)
             SELECT m.name, toDateTime({} + n.number * 60, 'UTC'), toDateTime64({t0}, 9, 'UTC')
             FROM numbers({receipt_count}) AS n, fixture_metros AS m
             {receipt_skip}",
            aligned_first - DAY_SECS
        ))
        .await;

        // Synthetic healthy hourly history for the 8-day span (including
        // the 6 days between the old-day sample and the current range),
        // then the exact hourly aggregate of every seeded hour so metadata
        // and histograms agree with the one-minute rows (screening,
        // consistency checks and the late-Window fallbacks all exercise
        // the real path).
        let hourly_start = hour0 - DAY_SECS - 7 * DAY_SECS;
        self.exec(&format!(
            "INSERT INTO windows_hourly
               (source, destination, family, protocol, hour_start, windows, sent, answered,
                histogram, forward_histogram, reverse_histogram, rolled_at)
             SELECT p.source, p.destination, 'ipv4', '{proto}',
                    toDateTime({hourly_start} + n.number * 3600, 'UTC'),
                    60, 1200, 1200, h.hist_hour, [], [],
                    now64(9) - INTERVAL 5 SECOND
             FROM numbers(192) AS n, fixture_pairs AS p, fixture_hist AS h
             WHERE h.b = p.base_bucket
             SETTINGS max_block_size = 32768, max_insert_block_size = 32768, max_threads = 4"
        ))
        .await;
        self.exec(&format!(
            "INSERT INTO windows_hourly
               (source, destination, family, protocol, hour_start, windows, sent, answered,
                histogram, forward_histogram, reverse_histogram, rolled_at)
             SELECT source, destination, family, protocol, toStartOfHour(window_start) AS hour_start,
                    count(), sum(sent), sum(answered),
                    arrayMap(x -> toUInt64(x), sumForEach(histogram)), [], [], now64(9)
             FROM windows FINAL
             WHERE window_start >= toDateTime({hourly_start}, 'UTC')
               AND window_start < toDateTime({hour0}, 'UTC')
             GROUP BY source, destination, family, protocol, hour_start
             SETTINGS max_block_size = 8192, max_insert_block_size = 8192, max_threads = 4"
        ))
        .await;

        // Both anchors end at the start of the current clock hour; the
        // current hour itself is unrolled (as production's collector has
        // not finished it yet).
        self.exec(&format!(
            "INSERT INTO rollup_progress (rolled_through) VALUES ({hour0})"
        ))
        .await;

        for table in ["fixture_metros", "fixture_pairs", "fixture_hist"] {
            self.exec(&format!("DROP TABLE IF EXISTS {table}")).await;
        }
    }
}

// --------------------------------------------------------------- query_log

#[derive(Clone, Debug, Deserialize)]
pub struct QueryLogRow {
    pub query: String,
    pub query_duration_ms: f64,
    pub read_rows: u64,
    pub read_bytes: u64,
    pub result_rows: u64,
    pub result_bytes: u64,
    pub network_send_bytes: u64,
    pub memory_usage: u64,
    pub tables: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct QueryCost {
    pub queries: usize,
    pub duration_ms: f64,
    pub read_rows: u64,
    pub read_bytes: u64,
    pub result_bytes: u64,
    pub network_send_bytes: u64,
    pub max_memory: u64,
}

impl QueryCost {
    pub fn from_rows(rows: &[QueryLogRow]) -> Self {
        let mut c = QueryCost::default();
        for r in rows {
            c.queries += 1;
            c.duration_ms += r.query_duration_ms;
            c.read_rows += r.read_rows;
            c.read_bytes += r.read_bytes;
            c.result_bytes += r.result_bytes;
            c.network_send_bytes += r.network_send_bytes;
            c.max_memory = c.max_memory.max(r.memory_usage);
        }
        c
    }
}

/// ClickHouse query cost attributed to the Triage day-read stages, from
/// `system.query_log` SQL shape classification.
#[derive(Clone, Copy, Debug, Default)]
pub struct StageCost {
    pub queries: usize,
    pub duration_ms: f64,
    pub net_bytes: u64,
    pub read_rows: u64,
    pub result_rows: u64,
    pub result_bytes: u64,
    pub max_memory: u64,
}

impl StageCost {
    fn add(&mut self, r: &QueryLogRow) {
        self.queries += 1;
        self.duration_ms += r.query_duration_ms;
        self.net_bytes += r.network_send_bytes;
        self.read_rows += r.read_rows;
        self.result_rows += r.result_rows;
        self.result_bytes += r.result_bytes;
        self.max_memory = self.max_memory.max(r.memory_usage);
    }

    pub fn to_json(self) -> Value {
        serde_json::json!({
            "queries": self.queries,
            "duration_ms": self.duration_ms,
            "net_mb": self.net_bytes as f64 / 1e6,
            "read_rows": self.read_rows,
            "result_rows": self.result_rows,
            "result_mb": self.result_bytes as f64 / 1e6,
            "max_memory_mib": self.max_memory as f64 / 1024.0 / 1024.0,
        })
    }
}

/// Attribute a day read's finished SELECTs to stages by SQL shape.
pub fn stage_costs(rows: &[QueryLogRow]) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    let names = [
        "screening",
        "chunk_hourly",
        "chunk_span",
        "chunk_minute",
        "baseline_merge",
        "old_counts",
        "other",
    ];
    let mut stages: BTreeMap<&str, StageCost> = names.iter().map(|n| (*n, StageCost::default())).collect();
    for r in rows {
        let q = &r.query;
        let stage = if q.contains("arraySum(arraySlice") {
            "screening"
        } else if q.contains("AS nonzero") && q.contains("FROM windows_hourly") {
            "chunk_hourly"
        } else if q.contains("AS nonzero")
            && q.contains("FROM windows FINAL")
            && !q.contains("toUnixTimestamp(toStartOfHour(window_start))")
        {
            "chunk_span"
        } else if q.contains("AS nonzero") && q.contains("FROM windows FINAL") {
            "chunk_minute"
        } else if q.contains("sumForEach(histogram) AS histogram")
            && (q.contains("GROUP BY source, destination") || q.contains("UNION ALL"))
        {
            "baseline_merge"
        } else if q.contains("sumForEach(CAST(histogram AS Array(UInt64)))") {
            "baseline_merge"
        } else if q.contains("max_inserted_us")
            && q.contains("AND (source, destination) IN")
            && q.contains("toStartOfHour")
        {
            "old_counts"
        } else {
            "other"
        };
        stages.get_mut(stage).unwrap().add(r);
    }
    for (name, cost) in stages {
        out.insert(name.to_string(), cost.to_json());
    }
    out
}

impl TestController {
    /// One ClickHouse SQL query as text.
    pub async fn fixture_ch_query(&self, sql: &str) -> String {
        let ch = &self.config.clickhouse;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = http
            .post(&ch.url)
            .query(&[("database", ch.database.as_str())])
            .header("X-ClickHouse-User", ch.user.as_deref().unwrap_or_default())
            .header(
                "X-ClickHouse-Key",
                ch.password.as_deref().unwrap_or_default(),
            )
            .body(sql.to_string())
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        assert!(
            status.is_success(),
            "ClickHouse query failed: {sql}\n{status}: {text}"
        );
        text
    }

    pub async fn fixture_log_marker(&self) -> String {
        self.fixture_ch_query("SYSTEM FLUSH LOGS").await;
        self.fixture_ch_query("SELECT toString(now64(6))")
            .await
            .trim()
            .to_string()
    }

    /// All finished controller queries in this test database after `marker`.
    pub async fn fixture_query_log(&self, marker: &str) -> Vec<QueryLogRow> {
        self.fixture_ch_query("SYSTEM FLUSH LOGS").await;
        let db = &self.config.clickhouse.database;
        let sql = format!(
            "SELECT query, query_duration_ms, read_rows, read_bytes, result_rows, result_bytes,
                    ProfileEvents['NetworkSendBytes'] AS network_send_bytes,
                    memory_usage, tables
             FROM system.query_log
             WHERE type = 'QueryFinish' AND query_kind = 'Select'
               AND has(databases, '{db}')
               AND event_time_microseconds > toDateTime64('{marker}', 6)
             ORDER BY event_time_microseconds
             FORMAT JSONEachRow"
        );
        let text = self.fixture_ch_query(&sql).await;
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
            .collect()
    }
}

// --------------------------------------------------------------- goldens

/// Normalise a model JSON value so absolute timestamps become offsets from
/// `range_start`. Only time fields and Episode ids carry absolute times;
/// every other number is left untouched.
pub fn normalize_json_value(value: &Value, range_start: i64, shown: i64) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                let nv = match k.as_str() {
                    "window_start" | "range_start" | "start" | "end" | "worst" | "at"
                    | "updated_at" | "inserted_at" => match v {
                        Value::Number(n) => n
                            .as_i64()
                            .map(|t| Value::from(t - range_start))
                            .unwrap_or_else(|| v.clone()),
                        _ => normalize_json_value(v, range_start, shown),
                    },
                    _ => normalize_json_value(v, range_start, shown),
                };
                out.insert(k.clone(), nv);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| normalize_json_value(v, range_start, shown))
                .collect(),
        ),
        Value::String(s) => Value::String(normalize_string_times(s, range_start, shown)),
        other => other.clone(),
    }
}

fn normalize_string_times(s: &str, range_start: i64, _shown: i64) -> String {
    // Episode ids look like `pair:ams>fra@1766102400`; replace the
    // timestamp after `@` with a relative offset.
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            let start = i + 1;
            let mut j = start;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if let Ok(t) = s[start..j].parse::<i64>() {
                out.push('@');
                out.push_str(&format!("R{}", t - range_start));
                i = j;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn utc_text(unix: i64, with_utc: bool) -> String {
    let days = unix.div_euclid(86_400);
    let secs = unix.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    if with_utc {
        format!(
            "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
            secs / 3600,
            secs % 3600 / 60
        )
    } else {
        format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}",
            secs / 3600,
            secs % 3600 / 60
        )
    }
}

/// Normalise an HTML page: replace every rendered UTC time, datetime-local
/// input, and raw Unix timestamp within the fixture span by a relative
/// token. The rest of the page is deterministic.
pub fn normalize_html_text(html: &str, range_start: i64, _shown: i64) -> String {
    // Every minute in a generous span around the fixture (the page's
    // navigation includes +/-1h steps and one day of lookback/current).
    let from = range_start - DAY_SECS - 2 * 3600;
    let to = range_start + DAY_SECS + 2 * 3600;
    let mut replacements: Vec<(String, String)> = Vec::new();
    let mut t = from;
    while t <= to {
        let rel = t - range_start;
        let raw = t.to_string();
        replacements.push((raw, format!("R{rel}")));
        replacements.push((utc_text(t, true), format!("R{rel} UTC")));
        replacements.push((utc_text(t, false), format!("R{rel}")));
        t += 60;
    }
    // Longest first so a UTC text is not partially replaced by a raw
    // number (they do not overlap anyway; this is belt and braces).
    replacements.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
    let mut out = html.to_string();
    for (needle, repl) in replacements {
        if out.contains(&needle) {
            out = out.replace(&needle, &repl);
        }
    }
    out
}

// --------------------------------------------------------------- measurement helpers

pub fn pct(samples: &mut [f64], p: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let idx = ((samples.len() - 1) as f64 * p).ceil() as usize;
    samples[idx.min(samples.len() - 1)]
}

/// Measure one GET: wall time (microseconds), status, body length, body.
pub async fn timed_get(c: &TestController, path: &str) -> (u128, u16, usize, String) {
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(180))
        .build()
        .unwrap();
    let started = Instant::now();
    let resp = http
        .get(format!("{}{path}", c.base_url))
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap();
    let elapsed_us = started.elapsed().as_micros();
    (elapsed_us, status, body.len(), body)
}

/// Count all SELECT rows and result bytes from `rows` matching a predicate
/// on the SQL text.
pub fn filter_queries<'a>(
    rows: &'a [QueryLogRow],
    pred: impl Fn(&QueryLogRow) -> bool,
) -> Vec<&'a QueryLogRow> {
    rows.iter().filter(|r| pred(r)).collect()
}

pub fn cost_of(rows: &[&QueryLogRow]) -> QueryCost {
    let owned: Vec<QueryLogRow> = rows.iter().map(|r| (*r).clone()).collect();
    QueryCost::from_rows(&owned)
}

// --------------------------------------------------------------- v0.16.2 rollup SQL

/// The verbatim v0.16.2 `roll_up` INSERT...SELECT over `[from, to)`, for
/// one source or all sources. Kept here for rollback-depth measurements
/// and the v0.16.2 oracle; it is the statement that fails code 241 above
/// `SAFE_DEPTH_HOURS` at the production width and 2 GiB/query limit.
pub fn v0_16_2_rollup_sql(from: i64, to: i64, source: Option<&str>) -> String {
    let only_source = if source.is_some() {
        "AND source = 'source'"
    } else {
        ""
    };
    let _ = only_source;
    let source_clause = match source {
        Some(s) => format!(
            "AND source = '{}'",
            s.replace('\\', "\\\\").replace('\'', "\\'")
        ),
        None => String::new(),
    };
    format!(
        "INSERT INTO windows_hourly
             (source, destination, family, protocol, hour_start, windows, sent, answered, histogram,
              forward_histogram, reverse_histogram)
         SELECT source, destination, family, protocol, toStartOfHour(window_start) AS hour,
                count(), sum(sent), sum(answered), sumForEach(histogram),
                sumForEach(forward_histogram), sumForEach(reverse_histogram)
         FROM windows FINAL
         WHERE window_start >= toDateTime({from}, 'UTC')
           AND window_start < toDateTime({to}, 'UTC') {source_clause}
         GROUP BY source, destination, family, protocol, hour
         SETTINGS max_block_size = 512"
    )
}

/// A compact map useful in golden diffs/measurement summaries.
pub fn count_by_key(rows: &[QueryLogRow]) -> BTreeMap<String, usize> {
    let mut out = BTreeMap::new();
    for r in rows {
        for t in &r.tables {
            if let Some(name) = t.split('.').next_back() {
                *out.entry(name.to_string()).or_insert(0) += 1;
            }
        }
    }
    out
}
