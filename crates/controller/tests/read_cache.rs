//! Seam 2: the Controller's short-lived read-model cache and single-flight
//! coalescing (GitHub issue #31, stage 2), observed over HTTP and
//! ClickHouse's own `system.query_log`. Fake Agents, a manual clock and real
//! ClickHouse.
//!
//! Repeated UI/read-model requests for the same table and span are served
//! from memory until the stored data changes (issue #38: Matrix, Problems,
//! Pair and Baselines use the data epoch; narrowed 24h Episodes use their day
//! cache; Coincidence keeps the short TTL); concurrent cold requests for the
//! same aggregation share one database read; new data clears the cache at
//! once, including the companion `received_windows`/`probe_health` writes;
//! and the cache stays bounded when many past Windows are asked for. The
//! measurement at the end prints the cold and warm query counts and checks
//! that a 7-day Baseline is read through `windows_hourly` and reused by the
//! Pair page rather than merged a second time.

mod support;

use std::sync::Arc;
use std::time::Instant;

use pingmesh_controller::episodes::DayRead;
use pingmesh_export::{Family, PairWindow, Protocol, Window};
use support::*;
use tokio::sync::Notify;

const THREE: [&str; 3] = ["ams", "fra", "sjc"];
const HOUR: i64 = 3600;

fn base_ms(a: &str, b: &str) -> f64 {
    let pos = |m: &str| THREE.iter().position(|x| *x == m).unwrap() as i64;
    10.0 * (1 + (pos(a) - pos(b)).abs()) as f64
}

fn pairs_for(src: &str, make: impl Fn(&str, &str) -> PairWindow) -> Vec<PairWindow> {
    THREE
        .iter()
        .filter(|d| **d != src)
        .map(|d| make(src, d))
        .collect()
}

fn healthy_window(src: &str, start: i64) -> Window {
    window(
        src,
        start,
        pairs_for(src, |s, d| answered(d, &times(60, base_ms(s, d)))),
    )
}

/// Scripts every Probe with one old Window (so the hour rolls up into
/// `windows_hourly`) and the current Window `w`, then collects.
async fn mesh_with_history(w: i64) -> TestController {
    let c = TestController::start(&THREE, ManualClock::at(shown_from(w))).await;
    let old = hour_of(w) - 2 * HOUR + 5 * 60;
    for src in THREE {
        let windows = vec![healthy_window(src, old), healthy_window(src, w)];
        c.transport.serve(src, export_stream(&windows, "x"));
    }
    c.collect().await;
    c
}

// ------------------------------------------------------------ query log helpers

async fn ch_query(c: &TestController, sql: &str) -> String {
    let ch = &c.config.clickhouse;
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
    assert!(status.is_success(), "{sql}: {status}: {text}");
    text
}

/// Flush the query log and return a marker after it, so selects since the
/// marker can be counted.
async fn mark(c: &TestController) -> String {
    ch_query(c, "SYSTEM FLUSH LOGS").await;
    ch_query(c, "SELECT toString(now64(6))")
        .await
        .trim()
        .to_string()
}

async fn selects_since(c: &TestController, before: &str) -> usize {
    ch_query(c, "SYSTEM FLUSH LOGS").await;
    let db = &c.config.clickhouse.database;
    let out = ch_query(
        c,
        &format!(
            "SELECT count() FROM system.query_log
             WHERE type = 'QueryFinish' AND query_kind = 'Select'
               AND has(databases, '{db}')
               AND event_time_microseconds > toDateTime64('{before}', 6)"
        ),
    )
    .await;
    out.trim().parse().unwrap()
}

/// The `tables` list of every SELECT in this database since the marker.
async fn tables_since(c: &TestController, before: &str) -> Vec<String> {
    ch_query(c, "SYSTEM FLUSH LOGS").await;
    let db = &c.config.clickhouse.database;
    let out = ch_query(
        c,
        &format!(
            "SELECT arrayStringConcat(tables, ',') FROM system.query_log
             WHERE type = 'QueryFinish' AND query_kind = 'Select'
               AND has(databases, '{db}')
               AND event_time_microseconds > toDateTime64('{before}', 6)
               AND notEmpty(tables)"
        ),
    )
    .await;
    out.lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_string)
        .collect()
}

/// How many SELECTs since the marker merged histograms out of
/// `windows_hourly` (the check of what the table holds is not one).
async fn hourly_merges_since(c: &TestController, before: &str) -> usize {
    ch_query(c, "SYSTEM FLUSH LOGS").await;
    let db = &c.config.clickhouse.database;
    let out = ch_query(
        c,
        &format!(
            "SELECT count() FROM system.query_log
             WHERE type = 'QueryFinish' AND query_kind = 'Select'
               AND has(tables, '{db}.windows_hourly')
               AND position(query, 'sumForEach(histogram)') > 0
               AND event_time_microseconds > toDateTime64('{before}', 6)"
        ),
    )
    .await;
    out.trim().parse().unwrap()
}

// ------------------------------------------------------------ freshness / invalidation

#[tokio::test]
async fn repeated_views_are_cached_until_the_data_epoch_changes() {
    let w = recent_window_start();
    let c = mesh_with_history(w).await;
    let paths = ["/api/matrix", "/api/problems", "/api/pair?src=ams&dst=fra"];
    for path in paths {
        c.clock.advance(3);
        let before = mark(&c).await;
        let started = Instant::now();
        c.get_json(path).await;
        let cold = selects_since(&c, &before).await;
        let cold_time = started.elapsed();
        // On an all-healthy mesh Problems has no timeline Pairs to read and
        // reuses the cached Matrix, so its cold count can be zero; Matrix and
        // Pair always query on a cold cache.
        assert!(
            cold > 0 || path == "/api/problems",
            "{path}: the cold request queries ClickHouse"
        );

        let before = mark(&c).await;
        let started = Instant::now();
        c.get_json(path).await;
        let warm = selects_since(&c, &before).await;
        let warm_time = started.elapsed();
        assert_eq!(warm, 0, "{path}: the second request is cached");

        // Well past the old two-second TTL, with no data change, a
        // data-epoch model stays cached: a quiet minute does not force a
        // recompute on the next viewer.
        c.clock.advance(10);
        let before = mark(&c).await;
        c.get_json(path).await;
        assert_eq!(
            selects_since(&c, &before).await,
            0,
            "{path}: stays cached past the old two-second TTL until data changes"
        );
        println!("{path}: cold {cold} selects in {cold_time:?}, warm 0 in {warm_time:?}");
    }

    // A collection round stores a Window again and must invalidate every
    // data-epoch model at once, so the next read sees the replacement data.
    for src in THREE {
        c.transport
            .serve(src, export_stream(&[healthy_window(src, w)], "x"));
    }
    c.collect().await;
    for path in paths {
        let misses_before = c.controller.cache_stats().misses;
        let before = mark(&c).await;
        c.get_json(path).await;
        let queries = selects_since(&c, &before).await;
        let misses_after = c.controller.cache_stats().misses;
        // Problems on an all-healthy Mesh reuses the Matrix that was just
        // reloaded, so it may run no SELECT of its own; its own cache miss
        // still proves the collection cleared its entry.
        assert!(
            queries > 0 || misses_after > misses_before,
            "{path}: a new Window clears the cached answer (queries {queries}, misses {misses_before}->{misses_after})"
        );
    }
    let stats = c.controller.cache_stats();
    assert!(stats.hits >= paths.len() as u64, "{stats:?}");
    assert!(stats.misses >= paths.len() as u64, "{stats:?}");
    assert!(stats.entries <= stats.max_entries, "{stats:?}");
    assert!(stats.bytes <= stats.max_bytes, "{stats:?}");
}

#[tokio::test]
async fn coincidence_keeps_its_short_ttl_and_expires_without_a_data_change() {
    let w = recent_window_start();
    let c = mesh_with_history(w).await;
    let path = "/api/coincidence?since=1h&min_peers=3";
    c.clock.advance(3);
    let before = mark(&c).await;
    c.get_json(path).await;
    assert!(selects_since(&c, &before).await > 0);

    let before = mark(&c).await;
    c.get_json(path).await;
    assert_eq!(selects_since(&c, &before).await, 0, "cached within the TTL");

    // Coincidence depends on request time (`since = now - span`) and its key
    // has no time in it, so it still expires on the short TTL.
    c.clock.advance(3);
    let before = mark(&c).await;
    c.get_json(path).await;
    assert!(
        selects_since(&c, &before).await > 0,
        "the request after the short TTL re-reads ClickHouse"
    );
}

#[tokio::test]
async fn the_day_view_keeps_its_day_cache_lifetime_past_the_short_ttl() {
    let w = recent_window_start();
    let c = mesh_with_history(w).await;
    c.clock.advance(3);
    let before = mark(&c).await;
    c.get_json("/api/episodes").await;
    assert!(
        selects_since(&c, &before).await > 0,
        "the cold day read queries ClickHouse"
    );
    // Ten seconds is well past the two-second short TTL, but no Window in
    // the day's range changed, so the cached day answer is still valid.
    c.clock.advance(10);
    let before = mark(&c).await;
    c.get_json("/api/episodes").await;
    assert_eq!(
        selects_since(&c, &before).await,
        0,
        "the day answer keeps the day-cache lifetime, not the two-second TTL"
    );
}

#[tokio::test]
async fn a_new_window_clears_the_cache_before_the_ttl_and_the_view_shows_the_change() {
    let w = recent_window_start();
    let c = TestController::start(&THREE, ManualClock::at(shown_from(w))).await;
    let serve = |down: bool| {
        for src in THREE {
            let ws = window(
                src,
                w,
                pairs_for(src, |s, d| {
                    if down && (s, d) == ("ams", "fra") {
                        unanswered(d, 60)
                    } else {
                        answered(d, &times(60, base_ms(s, d)))
                    }
                }),
            );
            c.transport.serve(src, export_stream(&[ws], "x"));
        }
    };

    serve(false);
    c.collect().await;
    let first = c.get_json("/api/matrix").await;
    assert_eq!(cell(&first, "ams", "fra")["state"], "healthy");
    // Warm the cache: no query now.
    let before = mark(&c).await;
    c.get_json("/api/matrix").await;
    assert_eq!(selects_since(&c, &before).await, 0);

    // A replacement Window arrives for the same (current) minute, less
    // than the TTL later. Collection clears the cache at once.
    c.clock.advance(1);
    serve(true);
    c.collect().await;
    let before = mark(&c).await;
    let second = c.get_json("/api/matrix").await;
    assert!(
        selects_since(&c, &before).await > 0,
        "collection invalidates the cached Matrix even before the TTL"
    );
    assert_eq!(
        cell(&second, "ams", "fra")["state"],
        "unreachable",
        "the view reflects the new data: {second:#}"
    );
    assert!(c.controller.cache_stats().invalidations >= 1);
}

#[tokio::test]
async fn concurrent_cold_requests_share_one_database_read() {
    let w = recent_window_start();
    let c = mesh_with_history(w).await;

    // One cold Matrix: the reference cost.
    c.clock.advance(3);
    let before = mark(&c).await;
    c.get_json("/api/matrix").await;
    let first_cold = selects_since(&c, &before).await;
    assert!(first_cold > 0);

    // Re-storing the current Window clears Matrix w but keeps Baselines w
    // (which read strictly before w). Measure one cold Matrix in this state:
    // that is the exact work the concurrent burst should coalesce to.
    for src in THREE {
        c.transport
            .serve(src, export_stream(&[healthy_window(src, w)], "x"));
    }
    c.collect().await;
    let before = mark(&c).await;
    c.get_json("/api/matrix").await;
    let cold = selects_since(&c, &before).await;
    assert!(
        cold > 0 && cold < first_cold,
        "Baselines w survived the newer Window"
    );

    // Invalidate Matrix w again with a replacement collection round, then
    // fire sixteen identical requests at once while it is cold.
    for src in THREE {
        c.transport
            .serve(src, export_stream(&[healthy_window(src, w)], "x"));
    }
    c.collect().await;
    let before = mark(&c).await;
    let requests = (0..16).map(|_| async { c.get_json("/api/matrix").await });
    let answers = futures_util::future::join_all(requests).await;
    for answer in &answers {
        assert_eq!(answer["window_start"], w);
    }
    let together = selects_since(&c, &before).await;
    println!("stampede: one cold Matrix {cold} selects; 16 concurrent {together} selects");
    assert_eq!(
        together, cold,
        "sixteen concurrent cold Matrix reads should run one Matrix's queries"
    );
    assert!(c.controller.cache_stats().coalesced >= 1);
}

// ------------------------------------------------------------ memory bound

#[tokio::test]
async fn many_past_windows_keep_the_cache_within_its_bounds() {
    let w = recent_window_start();
    let c = mesh_with_history(w).await;
    // Forty distinct Matrix keys (each also caches a Baselines answer) in
    // one collection epoch is more entries than the cache holds.
    for k in 0..40 {
        let at = w - k * 60;
        let m = c.get_json(&format!("/api/matrix?window={at}")).await;
        assert_eq!(m["window_start"], at);
    }
    let stats = c.controller.cache_stats();
    println!(
        "memory bound: {} entries / {} bytes (limits {} / {})",
        stats.entries, stats.bytes, stats.max_entries, stats.max_bytes
    );
    assert!(stats.entries <= stats.max_entries, "{stats:?}");
    assert!(stats.bytes <= stats.max_bytes, "{stats:?}");
    assert!(stats.evictions > 0, "old entries were evicted: {stats:?}");

    // The least recently used Window (the first one asked for) was
    // evicted, so it is read again.
    let before = mark(&c).await;
    c.get_json(&format!("/api/matrix?window={w}")).await;
    assert!(
        selects_since(&c, &before).await > 0,
        "an evicted Window is recomputed rather than kept forever"
    );
}

// ------------------------------------------------------------ late changes and equivalence

#[tokio::test]
async fn a_late_window_invalidates_the_views_and_they_match_a_fresh_controller() {
    let w = recent_window_start();
    let c = mesh_with_history(w).await;
    let episodes_path = format!("/api/episodes?window={w}");

    // Populate and verify cached Matrix, Problems and Episodes at w.
    c.get_json("/api/matrix").await;
    c.get_json("/api/problems").await;
    c.get_json(&episodes_path).await;
    for path in ["/api/matrix", "/api/problems", episodes_path.as_str()] {
        let before = mark(&c).await;
        c.get_json(path).await;
        assert_eq!(
            selects_since(&c, &before).await,
            0,
            "{path} is cached before the late Window"
        );
    }

    // A late Window 3 minutes before w can change Matrix w's loss span,
    // Problems w's timeline and Episodes w's day range, so all three must be
    // invalidated before the next read.
    let late = w - 180;
    for src in THREE {
        let pairs = pairs_for(src, |s, d| {
            if (s, d) == ("ams", "fra") {
                unanswered(d, 10)
            } else {
                answered(d, &times(10, base_ms(s, d)))
            }
        });
        c.transport
            .serve(src, export_stream(&[window(src, late, pairs)], "late"));
    }
    c.collect().await;

    let before = mark(&c).await;
    let matrix = c.get_json("/api/matrix").await;
    let matrix_selects = selects_since(&c, &before).await;
    assert!(
        matrix_selects > 0,
        "the cached Matrix was cleared by the late Window"
    );
    let misses = c.controller.cache_stats().misses;
    c.get_json("/api/problems").await;
    assert!(
        c.controller.cache_stats().misses > misses,
        "Problems was recomputed after the late Window (its fresh Matrix may supply the SELECTs)"
    );
    let before = mark(&c).await;
    let episodes = c.get_json(&episodes_path).await;
    assert!(
        selects_since(&c, &before).await > 0,
        "the cached day answer was cleared by the late Window"
    );
    let problems = c.get_json("/api/problems").await;

    // A fresh Controller over the same database and Clock has no cache to
    // hide an under-invalidation: its answers must be identical.
    let fresh = c.restart().await;
    assert_eq!(matrix, fresh.get_json("/api/matrix").await);
    assert_eq!(problems, fresh.get_json("/api/problems").await);
    assert_eq!(episodes, fresh.get_json(&episodes_path).await);
}

#[tokio::test]
async fn a_late_window_rerolling_its_hour_invalidates_baselines_and_matches_fresh() {
    let w = recent_window_start();
    let c = mesh_with_history(w).await;
    let episodes_path = format!("/api/episodes?window={w}");

    // The old hour was rolled up during the first collect.
    let old = hour_of(w) - 2 * HOUR + 5 * 60;
    let rolled = c
        .sql(&format!(
            "SELECT count() AS n FROM windows_hourly FINAL
             WHERE hour_start = toDateTime({}, 'UTC')",
            hour_of(old)
        ))
        .await;
    assert!(
        rolled[0]["n"].as_u64().unwrap() > 0,
        "the fixture's old hour is rolled up in windows_hourly: {rolled:?}"
    );

    let before_late = c.get_json("/api/matrix").await;
    c.get_json("/api/problems").await;
    c.get_json(&episodes_path).await;
    let baseline_before = cell(&before_late, "ams", "fra")["baseline_ms"].clone();

    // A late Window in the already-rolled old hour re-rolls that hour and
    // changes the Baseline of the later current Window w. Its slow Pings
    // dominate the hour's merged p50.
    let late = old + 60;
    for src in THREE {
        let pairs = pairs_for(src, |s, d| answered(d, &times(600, base_ms(s, d) + 100.0)));
        c.transport
            .serve(src, export_stream(&[window(src, late, pairs)], "late"));
    }
    c.collect().await;

    // Cached Baselines/Matrix for w were invalidated because the late Window
    // is before w, so the next read reflects the re-rolled hour.
    let before = mark(&c).await;
    let matrix = c.get_json("/api/matrix").await;
    assert!(
        selects_since(&c, &before).await > 0,
        "the late rollup cleared the cached Matrix/Baselines"
    );
    let baseline_after = cell(&matrix, "ams", "fra")["baseline_ms"].clone();
    assert_ne!(
        baseline_before, baseline_after,
        "the re-rolled hour changed the current Window's Baseline"
    );
    let problems = c.get_json("/api/problems").await;
    let episodes = c.get_json(&episodes_path).await;

    let fresh = c.restart().await;
    assert_eq!(matrix, fresh.get_json("/api/matrix").await);
    assert_eq!(problems, fresh.get_json("/api/problems").await);
    assert_eq!(episodes, fresh.get_json(&episodes_path).await);
}

// ------------------------------------------------------------ day-load livelock regression

/// A day load in flight when an ordinary new Window W+1 is collected must
/// survive (W+1 cannot change the day ending at W), finish, and be cached:
/// the next request for that day issues zero SELECTs instead of restarting
/// cold after every collection.
const DAY_METROS: [&str; 8] = ["ams", "fra", "sjc", "nyc", "lhr", "sin", "syd", "gru"];

/// The SQL fragment unique to the narrowed day read's first pass. Tests
/// gate this exact request in the ClickHouse proxy so the day load is held
/// deterministically regardless of how quickly ClickHouse runs it.
const DAY_READ_GATE_SQL: &str = "sum(sent) OVER span AS sent_span";

/// An 8-Metro Mesh with a full day of history, behind a gated ClickHouse
/// proxy so a test can hold the cold day read in flight while other work
/// runs.
async fn day_mesh(w: i64) -> (TestController, ClickHouseGate) {
    const DAY: i64 = 1440;
    let clickhouse_url = clickhouse::clickhouse().url;
    let gate = ClickHouseGate::start(&clickhouse_url).await;
    let c = TestController::start_with_clickhouse_url(
        &DAY_METROS,
        ManualClock::at(shown_from(w)),
        gate.url(),
    )
    .await;
    for src in DAY_METROS {
        let windows: Vec<Window> = (-(DAY - 1)..=0)
            .map(|k| {
                let pairs: Vec<PairWindow> = DAY_METROS
                    .iter()
                    .filter(|d| **d != src)
                    .map(|d| answered(d, &times(10, 10.0)))
                    .collect();
                window(src, w + 60 * k, pairs)
            })
            .collect();
        c.transport.serve(src, export_stream(&windows, "day"));
    }
    c.collect().await;
    (c, gate)
}

#[tokio::test]
async fn an_inflight_day_load_survives_a_newer_window_collection_and_is_cached() {
    let w = recent_window_start();
    let (c, gate) = day_mesh(w).await;
    let (day_started, day_release) = gate.hold_next_containing(DAY_READ_GATE_SQL);

    // Start a cold day load for W and hold it at its first-pass query.
    let day_task = {
        let controller = c.controller.clone();
        tokio::spawn(async move {
            controller
                .episodes_over_day(Family::Ipv4, Protocol::Tcp, w, DayRead::Narrowed)
                .await
        })
    };
    tokio::time::timeout(std::time::Duration::from_secs(20), day_started.notified())
        .await
        .expect("the day load reached its gated query");
    // The day read is still in flight and no longer computes or caches the
    // shown Window's Matrix/Baselines as a side effect.
    assert!(!day_task.is_finished(), "the day load is still running");
    assert_eq!(
        c.controller.cache_stats().entries,
        0,
        "a cold day read no longer populates shown-window Matrix/Baselines cache entries"
    );
    let coalesced_before = c.controller.cache_stats().coalesced;
    c.controller.warm_current_views().await;
    assert!(
        !day_task.is_finished(),
        "the day load was still in flight during the warm check"
    );
    assert_eq!(
        c.controller.cache_stats().coalesced,
        coalesced_before,
        "the warmer skipped the in-flight interactive day load instead of starting or coalescing onto it"
    );

    // A no-op fleet reconcile round (the default missing CSV keeps the
    // last good Inventory) must not clear the cache or unregister the
    // in-flight day load.
    let entries_before = c.controller.cache_stats().entries;
    let invalidations_before = c.controller.cache_stats().invalidations;
    c.controller.reconcile_fleet().await;
    assert_eq!(
        c.controller.cache_stats().entries,
        entries_before,
        "a no-op fleet reconcile kept cached entries"
    );
    assert_eq!(
        c.controller.cache_stats().invalidations,
        invalidations_before,
        "a no-op fleet reconcile did not invalidate the cache"
    );
    assert!(
        !day_task.is_finished(),
        "the day load survived the no-op fleet reconcile in flight"
    );

    // While the day load for W is in flight, an ordinary collection stores
    // the newer Window W+1.
    let next_w = w + 60;
    c.clock.advance(60);
    for src in DAY_METROS {
        let pairs: Vec<PairWindow> = DAY_METROS
            .iter()
            .filter(|d| **d != src)
            .map(|d| answered(d, &times(10, 10.0)))
            .collect();
        c.transport
            .serve(src, export_stream(&[window(src, next_w, pairs)], "next"));
    }
    c.collect().await;
    assert!(
        !day_task.is_finished(),
        "the collection finished while the day load was still in flight"
    );

    day_release.notify_one();
    let result = tokio::time::timeout(std::time::Duration::from_secs(60), day_task)
        .await
        .expect("the day load finishes")
        .unwrap()
        .expect("the day load succeeds");
    assert_eq!(result.window_start, w);

    // The completed day load across the collection was stored: a repeat for
    // W costs no ClickHouse SELECTs.
    let before = mark(&c).await;
    let day = c
        .get_json(&format!(
            "/api/episodes?family=ipv4&protocol=tcp&window={w}"
        ))
        .await;
    assert_eq!(day["window_start"], w);
    assert_eq!(
        selects_since(&c, &before).await,
        0,
        "the day load that survived the W+1 collection was cached"
    );
}

#[tokio::test]
async fn a_long_day_warm_does_not_block_warming_the_next_windows_current_views() {
    let w = recent_window_start();
    let (c, gate) = day_mesh(w).await;

    // A viewer asks for the TCP day at w (marking the combination recent and
    // caching its day model), then w is re-stored: Matrix, Problems and
    // Episodes at w are cleared while the viewer's day recency remains, so
    // the next warm has a cold day read to run.
    let day_path = format!("/api/episodes?family=ipv4&protocol=tcp&window={w}");
    c.get_json(&day_path).await;
    let pairs = |src: &str| -> Vec<PairWindow> {
        DAY_METROS
            .iter()
            .filter(|d| **d != src)
            .map(|d| answered(d, &times(10, 10.0)))
            .collect()
    };
    for src in DAY_METROS {
        c.transport
            .serve(src, export_stream(&[window(src, w, pairs(src))], "re"));
    }
    c.collect().await;

    // Start the background warmer: it warms the current Matrix and Problems
    // quickly, then begins the cold day warm for w, held at its first-pass
    // query until this test releases it.
    let (day_started, day_release) = gate.hold_next_containing(DAY_READ_GATE_SQL);
    let warm_task = {
        let controller = c.controller.clone();
        tokio::spawn(async move { controller.warm_current_views().await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(20), day_started.notified())
        .await
        .expect("the background day warm reached its gated query");
    assert!(
        !warm_task.is_finished(),
        "the background day warm is still running"
    );
    assert_eq!(
        c.controller.cache_stats().entries,
        3,
        "the current Matrix and Problems were warmed before the day warm, which has not cached a Matrix side effect"
    );

    // Advance to W+1 and collect it while the day warm for w continues.
    let next_w = w + 60;
    c.clock.advance(60);
    for src in DAY_METROS {
        c.transport.serve(
            src,
            export_stream(&[window(src, next_w, pairs(src))], "next"),
        );
    }
    c.collect().await;
    assert!(
        !warm_task.is_finished(),
        "the day warm for w survived the W+1 collection"
    );

    // A second warm call for W+1 must still warm its default Matrix and
    // Problems although the day warm's separate guard is still held.
    c.controller.warm_current_views().await;
    assert!(
        !warm_task.is_finished(),
        "the day warm for w was still running after the second warm call"
    );
    // Cache misses are this process's own reads: the old day warm's
    // queries are still finishing in ClickHouse's query_log, so a
    // process-wide SELECT count would include them.
    let misses = c.controller.cache_stats().misses;
    c.get_json("/api/matrix").await;
    c.get_json("/api/problems").await;
    assert_eq!(
        c.controller.cache_stats().misses,
        misses,
        "the new Window's Matrix and Problems were warmed while the old day warm was still in flight"
    );

    // Let the long day warm finish and clean up its task.
    day_release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(60), warm_task)
        .await
        .expect("the day warm finishes")
        .unwrap();
}

// ------------------------------------------------------------ companion-write invalidation

/// Starts a round where `ams` and `fra` have stored their Windows (and run
/// their own invalidations), while `sjc` is held in a gated empty export.
/// Releasing `sjc` stores nothing and runs no pull-side invalidation, so the
/// only invalidation after a reader in this gap is `finish_pulled_batch`'s
/// companion-write invalidation.
async fn start_round_with_companion_gap(
    w: i64,
) -> (
    TestController,
    tokio::task::JoinHandle<Vec<pingmesh_controller::ProbeCollection>>,
    Arc<Notify>,
) {
    let c = TestController::start(&THREE, ManualClock::at(shown_from(w))).await;
    // ams answers all its Pings to fra but its host steal is high; its
    // Window is stored before received_windows/probe_health are batched.
    let ams = with_steal(
        window(
            "ams",
            w,
            vec![answered("fra", &times(10, base_ms("ams", "fra")))],
        ),
        35.0,
    );
    let fra = window(
        "fra",
        w,
        vec![answered("ams", &times(10, base_ms("fra", "ams")))],
    );
    c.transport.serve("ams", export_stream(&[ams], "a1"));
    c.transport.serve("fra", export_stream(&[fra], "f1"));
    c.transport.serve("sjc", export_stream(&[], "s1"));
    let (sjc_started, sjc_release) = c.transport.gate_export("sjc");

    let controller = c.controller.clone();
    let collect = tokio::spawn(async move { controller.collect_once().await });
    tokio::time::timeout(std::time::Duration::from_secs(10), sjc_started.notified())
        .await
        .expect("sjc's export should have started");

    // Wait (bounded) for ams and fra to have stored their Windows and run
    // both of their pull_probe invalidations; the round is then between the
    // last pull_probe and finish_pulled_batch.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let ams_rows = c
            .sql("SELECT count() AS n FROM windows WHERE source = 'ams'")
            .await;
        let fra_rows = c
            .sql("SELECT count() AS n FROM windows WHERE source = 'fra'")
            .await;
        if ams_rows[0]["n"].as_u64().unwrap() > 0
            && fra_rows[0]["n"].as_u64().unwrap() > 0
            && c.controller.cache_stats().invalidations >= 4
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the pulls did not reach the between-phases gap"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    (c, collect, sjc_release)
}

#[tokio::test]
async fn a_reader_between_window_and_companion_writes_cannot_leave_a_stale_model() {
    let w = recent_window_start();
    let (c, collect, sjc_release) = start_round_with_companion_gap(w).await;

    // A reader in the gap sees the Window data but not the companion
    // received_windows/probe_health rows: ams's source row is Stale and no
    // host-suspect flag is present. That answer gets cached.
    let between = c.get_json("/api/matrix").await;
    assert_eq!(
        cell(&between, "ams", "fra")["state"],
        "stale",
        "without received_windows the source is Stale: {between:#}"
    );
    assert!(
        between["host_suspect"].as_array().unwrap().is_empty(),
        "without probe_health there is no Host-suspect flag: {between:#}"
    );

    sjc_release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(10), collect)
        .await
        .expect("collection should finish")
        .unwrap();

    // finish_pulled_batch invalidated again after the companion writes, so
    // the reader's cached Stale model is gone and the fresh one is used.
    let before = mark(&c).await;
    let after = c.get_json("/api/matrix").await;
    assert!(
        selects_since(&c, &before).await > 0,
        "the companion-write invalidation cleared the between-phases model"
    );
    assert_eq!(
        cell(&after, "ams", "fra")["state"],
        "healthy",
        "received_windows makes ams fresh: {after:#}"
    );
    let suspects: Vec<&str> = after["host_suspect"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["probe"].as_str().unwrap())
        .collect();
    assert_eq!(suspects, ["ams"], "probe_health now marks ams: {after:#}");
}

#[tokio::test]
async fn a_failed_health_write_still_invalidates_after_received_windows_succeed() {
    let w = recent_window_start();
    let (c, collect, sjc_release) = start_round_with_companion_gap(w).await;

    // Cache a model in the gap without the companion rows.
    let between = c.get_json("/api/matrix").await;
    assert_eq!(
        cell(&between, "ams", "fra")["state"],
        "stale",
        "without received_windows the source is Stale: {between:#}"
    );

    // Make the second companion write fail: received_windows will succeed,
    // then probe_health INSERT fails because its table is temporarily gone.
    c.exec_sql("RENAME TABLE probe_health TO probe_health_offline")
        .await;
    sjc_release.notify_one();
    let outcomes = tokio::time::timeout(std::time::Duration::from_secs(10), collect)
        .await
        .expect("collection should finish")
        .unwrap();
    assert!(
        outcomes.iter().all(|o| o.result.is_err()),
        "the batch reports the health-write error: {outcomes:?}"
    );
    c.exec_sql("RENAME TABLE probe_health_offline TO probe_health")
        .await;

    // Even though the batch returned an error, received_windows changed, so
    // the gap model was invalidated and the next read is fresh.
    let before = mark(&c).await;
    let after = c.get_json("/api/matrix").await;
    assert!(
        selects_since(&c, &before).await > 0,
        "received_windows success invalidated the between-phases model despite the health failure"
    );
    assert_eq!(
        cell(&after, "ams", "fra")["state"],
        "healthy",
        "received_windows makes ams fresh: {after:#}"
    );
    assert!(
        after["host_suspect"].as_array().unwrap().is_empty(),
        "the failed health write left no Host-suspect rows: {after:#}"
    );
}

// ------------------------------------------------------------ focused measurement

#[tokio::test]
async fn a_warm_view_serves_no_queries_and_the_pair_page_reuses_its_baseline() {
    let w = recent_window_start();
    let c = mesh_with_history(w).await;

    // Cold Matrix: the Baseline comes from the rolled-up old hour, so at
    // least one SELECT touches windows_hourly.
    c.clock.advance(3);
    let before = mark(&c).await;
    let matrix = c.get_json("/api/matrix").await;
    let matrix_cold = selects_since(&c, &before).await;
    assert_eq!(cell(&matrix, "ams", "fra")["state"], "healthy");
    let tables = tables_since(&c, &before).await;
    assert!(
        tables.iter().any(|t| t.contains("windows_hourly")),
        "the long Baseline is read through windows_hourly: {tables:?}"
    );

    // Immediately after the Matrix, the Pair page reuses the cached Matrix
    // and the selected protocol's derived Baseline. It computes the other
    // Mesh's Matrix, which is one more windows_hourly Baseline merge; the
    // selected protocol is not merged a second time.
    let before = mark(&c).await;
    let pair = c.get_json("/api/pair?src=ams&dst=fra&protocol=tcp").await;
    let pair_cold = selects_since(&c, &before).await;
    assert_eq!(
        pair["forward"]["protocols"][0]["baseline_ms"],
        cell(&matrix, "ams", "fra")["baseline_ms"]
    );
    let pair_tables = tables_since(&c, &before).await;
    let hourly = hourly_merges_since(&c, &before).await;
    assert_eq!(
        hourly, 1,
        "the Pair page only merges the other Mesh's Baseline, not the selected protocol's again: {pair_tables:?}"
    );

    // Cold Problems and Episodes once, then a repeated request of every
    // view costs the database nothing.
    let mut cold_counts = vec![("matrix", matrix_cold), ("pair", pair_cold)];
    for (name, path) in [("problems", "/api/problems"), ("episodes", "/api/episodes")] {
        let before = mark(&c).await;
        c.get_json(path).await;
        cold_counts.push((name, selects_since(&c, &before).await));
    }
    let mut warm_counts = Vec::new();
    for path in [
        "/api/matrix",
        "/api/problems",
        "/api/pair?src=ams&dst=fra&protocol=tcp",
        "/api/episodes",
    ] {
        let before = mark(&c).await;
        c.get_json(path).await;
        warm_counts.push((path, selects_since(&c, &before).await));
    }
    for (path, count) in &warm_counts {
        assert_eq!(*count, 0, "{path} is served from the cache");
    }
    println!("measurement: cold {cold_counts:?} selects; warm {warm_counts:?}");
}

/// The rolled-up part of a seven-day Baseline is merged once an hour, not
/// once a minute (issue #38), and a late Window in it still counts at once.
#[tokio::test]
async fn the_next_window_reuses_the_rolled_up_hours_until_one_is_rolled_up_again() {
    // Minutes of one clock hour, so the same hours are rolled up throughout.
    let w = hour_of(recent_window_start()) - HOUR + 10 * 60;
    let c = mesh_with_history(w).await;
    let baseline = |m: &serde_json::Value| cell(m, "ams", "fra")["baseline_ms"].as_f64().unwrap();
    let before = mark(&c).await;
    let first = baseline(&c.get_json("/api/matrix").await);
    assert_eq!(hourly_merges_since(&c, &before).await, 1);

    c.clock.advance(60);
    for src in THREE {
        c.transport
            .serve(src, export_stream(&[healthy_window(src, w + 60)], "y"));
    }
    c.collect().await;
    let before = mark(&c).await;
    let next = c.get_json("/api/matrix").await;
    assert_eq!(next["window_start"], w + 60);
    assert_eq!(baseline(&next), first);
    assert!(selects_since(&c, &before).await > 0, "a new Window is read");
    assert_eq!(
        hourly_merges_since(&c, &before).await,
        0,
        "the rolled-up hours are the last Window's"
    );

    // Pings at 100 ms that outnumber the rest arrive late, in a rolled hour.
    let old = hour_of(w) - 2 * HOUR + 7 * 60;
    let late = window("ams", old, vec![answered("fra", &times(1000, 100.0))]);
    c.transport.serve("ams", export_stream(&[late], "z"));
    c.collect().await;
    let after = baseline(&c.get_json(&format!("/api/matrix?window={}", w + 60)).await);
    assert!(after > 95.0, "the late Pings count: {after}");
}
