//! Seam 2: the page-latency diagnostics and default-view warming (GitHub
//! issue #38), observed over HTTP and ClickHouse's `system.query_log`.
//!
//! `http.server_timing = true` adds a `Server-Timing` breakdown (cache
//! outcome, model load, ClickHouse, render, serialise, response bytes) to
//! every response; off by default it adds nothing. Warming loads the small
//! default working set (IPv4/TCP current Matrix, Problems and narrowed 24h
//! Episodes) through the same cache, so interactive requests get hits and
//! other Mesh/protocol combinations stay cold until asked for.

mod support;

use std::time::Instant;

use pingmesh_export::{Family, PairWindow, Protocol, Window};
use support::*;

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

fn healthy_window_for(src: &str, start: i64, family: Family, protocol: Protocol) -> Window {
    window(
        src,
        start,
        pairs_for(src, |s, d| {
            answered(d, &times(60, base_ms(s, d))).with(family, protocol)
        }),
    )
}

fn healthy_window(src: &str, start: i64) -> Window {
    healthy_window_for(src, start, Family::Ipv4, Protocol::Tcp)
}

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

/// An IPv4/STAMP mesh with one old rolled-up hour and the current Window.
async fn stamp_mesh_with_history(w: i64) -> TestController {
    let c = TestController::start(&THREE, ManualClock::at(shown_from(w))).await;
    let old = hour_of(w) - 2 * HOUR + 5 * 60;
    for src in THREE {
        let windows = vec![
            healthy_window_for(src, old, Family::Ipv4, Protocol::Stamp),
            healthy_window_for(src, w, Family::Ipv4, Protocol::Stamp),
        ];
        c.transport.serve(src, export_stream(&windows, "x"));
    }
    c.collect().await;
    c
}

/// An IPv4 Mesh with TCP and STAMP Windows for one old rolled-up hour and
/// the current Window, so two Mesh/protocol day combinations have data.
async fn dual_protocol_mesh_with_history(w: i64) -> TestController {
    let c = TestController::start(&THREE, ManualClock::at(shown_from(w))).await;
    let old = hour_of(w) - 2 * HOUR + 5 * 60;
    for src in THREE {
        let windows = vec![
            healthy_window_for(src, old, Family::Ipv4, Protocol::Tcp),
            healthy_window_for(src, w, Family::Ipv4, Protocol::Tcp),
            healthy_window_for(src, old, Family::Ipv4, Protocol::Stamp),
            healthy_window_for(src, w, Family::Ipv4, Protocol::Stamp),
        ];
        c.transport.serve(src, export_stream(&windows, "x"));
    }
    c.collect().await;
    c
}

/// Re-delivers the current Window for every Probe and collects it, clearing
/// the cached models for that Window without moving the Clock.
async fn re_store_current(c: &TestController, w: i64, protocol: Protocol) {
    for src in THREE {
        c.transport.serve(
            src,
            export_stream(&[healthy_window_for(src, w, Family::Ipv4, protocol)], "x"),
        );
    }
    c.collect().await;
}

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

/// One timed HTTP GET with its `Server-Timing` header, body length and
/// elapsed time.
async fn timed_get(
    c: &TestController,
    path: &str,
) -> (String, Option<String>, usize, std::time::Duration) {
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let started = Instant::now();
    let resp = client
        .get(format!("{}{path}", c.base_url))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let timing = resp
        .headers()
        .get("server-timing")
        .map(|v| v.to_str().unwrap().to_string());
    let body = resp.text().await.unwrap();
    let elapsed = started.elapsed();
    let bytes = body.len();
    assert!(status.is_success(), "GET {path}: {status}: {body}");
    (body, timing, bytes, elapsed)
}

fn metric(header: &str, name: &str) -> Option<String> {
    header.split(", ").find_map(|part| {
        let mut fields = part.split(';');
        if fields.next()? != name {
            return None;
        }
        let rest: Vec<&str> = fields.collect();
        if let Some(dur) = rest.iter().find_map(|f| f.strip_prefix("dur=")) {
            return Some(dur.to_string());
        }
        rest.iter().find_map(|f| {
            f.strip_prefix("desc=")
                .map(|v| v.trim_matches('"').to_string())
        })
    })
}

#[tokio::test]
async fn server_timing_reports_cache_model_db_render_serialise_and_bytes() {
    let w = recent_window_start();
    let c = TestController::start_over_with(
        &THREE,
        ManualClock::at(shown_from(w)),
        &FakeAgents::default(),
        |cfg| cfg.http.server_timing = true,
    )
    .await;
    for src in THREE {
        c.transport
            .serve(src, export_stream(&[healthy_window(src, w)], "x"));
    }
    c.collect().await;

    // Matrix JSON: cold (miss, serialise, bytes) then warm (hit, no model).
    let (body, timing, bytes, _) = timed_get(&c, "/api/matrix").await;
    let timing = timing.expect("Server-Timing header");
    assert_eq!(
        metric(&timing, "bytes").as_deref(),
        Some(bytes.to_string().as_str()),
        "bytes match the body: {timing}"
    );
    assert!(
        metric(&timing, "cache")
            .unwrap_or_default()
            .contains("matrix=miss"),
        "{timing}"
    );
    for name in ["total", "model", "db", "serialize"] {
        assert!(metric(&timing, name).is_some(), "{name} missing: {timing}");
    }
    assert!(!body.is_empty());

    let (_, warm, _, _) = timed_get(&c, "/api/matrix").await;
    let warm = warm.unwrap();
    assert!(
        metric(&warm, "cache")
            .unwrap_or_default()
            .contains("matrix=hit"),
        "{warm}"
    );
    assert!(metric(&warm, "serialize").is_some(), "{warm}");
    let (_, html, html_bytes, _) = timed_get(&c, "/").await;
    let html = html.unwrap();
    assert_eq!(
        metric(&html, "bytes").as_deref(),
        Some(html_bytes.to_string().as_str()),
        "{html}"
    );
    assert!(metric(&html, "render").is_some(), "{html}");

    // Problems JSON and Triage HTML.
    let (_, problems, _, _) = timed_get(&c, "/api/problems").await;
    let problems = problems.unwrap();
    assert!(
        metric(&problems, "cache")
            .unwrap_or_default()
            .contains("problems=miss"),
        "{problems}"
    );
    assert!(
        metric(&problems, "cache")
            .unwrap_or_default()
            .contains("matrix=hit")
    );
    let (_, triage, _, _) = timed_get(&c, "/triage").await;
    let triage = triage.unwrap();
    assert!(
        metric(&triage, "cache")
            .unwrap_or_default()
            .contains("problems=hit"),
        "{triage}"
    );
    assert!(metric(&triage, "render").is_some(), "{triage}");

    // 24h Triage: JSON and HTML share the Episodes model.
    let (_, episodes, _, _) = timed_get(&c, "/api/episodes").await;
    let episodes = episodes.unwrap();
    assert!(
        metric(&episodes, "cache")
            .unwrap_or_default()
            .contains("episodes=miss"),
        "{episodes}"
    );
    assert!(metric(&episodes, "serialize").is_some(), "{episodes}");
    let (_, day, _, _) = timed_get(&c, "/triage?range=24h").await;
    let day = day.unwrap();
    assert!(
        metric(&day, "cache")
            .unwrap_or_default()
            .contains("episodes=hit"),
        "{day}"
    );
    assert!(metric(&day, "render").is_some(), "{day}");
}

#[tokio::test]
async fn server_timing_is_off_by_default() {
    let w = recent_window_start();
    let c = mesh_with_history(w).await;
    let (_, timing, _, _) = timed_get(&c, "/api/matrix").await;
    assert_eq!(timing, None, "no Server-Timing unless configured");
}

#[tokio::test]
async fn warming_warms_only_the_default_matrix_and_problems_without_a_day_viewer() {
    let w = recent_window_start();
    let c = mesh_with_history(w).await;
    let before = mark(&c).await;
    c.controller.warm_current_views().await;
    let warm_queries = selects_since(&c, &before).await;
    assert!(
        warm_queries > 0,
        "warming a cold working set queries ClickHouse"
    );

    // The default current Matrix and Problems are cached through the same
    // read cache.
    for path in ["/api/matrix", "/api/problems"] {
        let before = mark(&c).await;
        c.get_json(path).await;
        assert_eq!(
            selects_since(&c, &before).await,
            0,
            "{path} was warmed and is served from cache"
        );
    }

    // No 24h view was warmed without a viewer: the day read is cold.
    let before = mark(&c).await;
    c.get_json("/api/episodes").await;
    assert!(
        selects_since(&c, &before).await > 0,
        "the 24h view is not warmed until a viewer asks for it"
    );

    // Other Mesh/protocol combinations are not eagerly warmed.
    let before = mark(&c).await;
    c.get_json("/api/matrix?family=ipv6&protocol=tcp").await;
    assert!(
        selects_since(&c, &before).await > 0,
        "IPv6 Matrix is not in the default warm working set"
    );

    // A second warm call finds the working set cached and does no queries.
    let before = mark(&c).await;
    c.controller.warm_current_views().await;
    assert_eq!(
        selects_since(&c, &before).await,
        0,
        "warming an already-warm working set is a no-op"
    );
    let stats = c.controller.cache_stats();
    assert!(stats.entries <= stats.max_entries, "{stats:?}");
    assert!(stats.bytes <= stats.max_bytes, "{stats:?}");
}

#[tokio::test]
async fn a_requested_stamp_day_warms_then_expires_and_warmer_does_not_renew_it() {
    let w = recent_window_start();
    let c = stamp_mesh_with_history(w).await;
    let t0 = shown_from(w);

    // Without a viewer, the STAMP day view is not warmed.
    c.controller.warm_current_views().await;
    let before = mark(&c).await;
    c.get_json("/api/episodes?family=ipv4&protocol=stamp").await;
    assert!(
        selects_since(&c, &before).await > 0,
        "no STAMP viewer: the day view was not warmed"
    );

    // Move to the next Window: the viewer's combination is still recent, so
    // the warmer computes that Window's STAMP day read. The table is the
    // cache entry count: warming the new Window adds four entries (TCP
    // Matrix+Baselines+Problems, STAMP Episodes) on top of the four already
    // cached for the first Window (TCP Matrix+Baselines+Problems, STAMP
    // Episodes). The STAMP day read computes no Matrix of its own. No viewer
    // request is made here, so nothing except the warmer could renew the
    // recency timestamp.
    c.clock.set(t0 + 60);
    assert_eq!(c.controller.cache_stats().entries, 4);
    c.controller.warm_current_views().await;
    assert_eq!(
        c.controller.cache_stats().entries,
        8,
        "the recent STAMP combination warmed the next Window's day view"
    );

    // 620 s after the viewer's request the 10-minute recency has expired.
    // The warmer ran 60 s after that request but must not have renewed its
    // own reason to run (620 - 60 = 560 s would still be inside 10 minutes).
    // An expired combination adds only the three default TCP entries for the
    // new Window, not the STAMP day.
    let expired_w = w + 600;
    c.clock.set(t0 + 620);
    c.controller.warm_current_views().await;
    assert_eq!(
        c.controller.cache_stats().entries,
        11,
        "the expired STAMP combination did not warm: warming did not renew itself"
    );
    let before = mark(&c).await;
    c.get_json(&format!(
        "/api/episodes?family=ipv4&protocol=stamp&window={expired_w}"
    ))
    .await;
    assert!(
        selects_since(&c, &before).await > 0,
        "the expired STAMP day combination is cold again"
    );
}

#[tokio::test]
async fn day_warming_respects_its_duty_cycle_using_the_manual_clock() {
    let w = recent_window_start();
    let c = stamp_mesh_with_history(w).await;
    let t0 = shown_from(w);
    let day_path = format!("/api/episodes?family=ipv4&protocol=stamp&window={w}");

    // A viewer requests the STAMP day, caching only the day model (the day
    // read no longer computes the shown Window's Matrix and Baselines) and
    // marking the combination recent.
    c.get_json(&day_path).await;

    // Re-store the current Window at the same Clock instant. This clears
    // the Episodes for w; no Matrix/Baselines side entries exist.
    re_store_current(&c, w, Protocol::Stamp).await;
    assert_eq!(
        c.controller.cache_stats().entries,
        0,
        "the day-only read left no Matrix/Baselines entries, and re-storing w clears Episodes"
    );

    // The first day warm runs (recency still active) and records its
    // duration: the ManualClock is frozen, so the floor is 1 s and the next
    // day warm cannot start before t0 + 4. Entries: the default TCP
    // Matrix+Baselines+Problems, and the STAMP Episodes.
    c.clock.set(t0);
    c.controller.warm_current_views().await;
    assert_eq!(
        c.controller.cache_stats().entries,
        4,
        "Matrix, Problems and Episodes warmed for w, including STAMP"
    );

    // Re-store w again and warm immediately at t0: Matrix and Problems
    // warm, but the duty cycle holds the day warm back. The TCP Baselines
    // survive the Window at exactly w; default Matrix and Problems add two
    // entries, while the STAMP Episodes do not.
    re_store_current(&c, w, Protocol::Stamp).await;
    assert_eq!(c.controller.cache_stats().entries, 1);
    c.controller.warm_current_views().await;
    assert_eq!(
        c.controller.cache_stats().entries,
        3,
        "the STAMP day warm is held back by the duty cycle"
    );

    // Four seconds later (still the same Window) the day warm may start and
    // adds the STAMP Episodes.
    c.clock.set(t0 + 4);
    c.controller.warm_current_views().await;
    assert_eq!(
        c.controller.cache_stats().entries,
        4,
        "after 4x the 1 s load duration the day warm runs"
    );
    let before = mark(&c).await;
    c.get_json(&day_path).await;
    assert_eq!(
        selects_since(&c, &before).await,
        0,
        "the duty-cycle-delayed STAMP day is cached"
    );
}

#[tokio::test]
async fn day_warming_rotates_between_recent_combinations_instead_of_starving_one() {
    let w = recent_window_start();
    let c = dual_protocol_mesh_with_history(w).await;
    let t0 = shown_from(w);

    // Both combinations have a recent viewer request (their w day views are
    // cached interactively). Warming does not renew recency, but the viewer
    // check below re-requests both each Window, keeping both recent.
    for protocol in ["tcp", "stamp"] {
        let path = format!("/api/episodes?family=ipv4&protocol={protocol}&window={w}");
        c.get_json(&path).await;
    }

    let mut warmed = std::collections::HashMap::new();
    for k in 1..=8 {
        c.clock.set(t0 + 60 * k);
        let window = c.controller.current_window();
        c.controller.warm_current_views().await;
        for protocol in ["tcp", "stamp"] {
            let path = format!("/api/episodes?family=ipv4&protocol={protocol}&window={window}");
            let before = mark(&c).await;
            c.get_json(&path).await;
            let selects = selects_since(&c, &before).await;
            if selects == 0 {
                *warmed.entry(protocol).or_insert(0usize) += 1;
            }
        }
    }
    assert_eq!(
        warmed.get("tcp"),
        warmed.get("stamp"),
        "the two recent day combinations should rotate fairly: {warmed:?}"
    );
    assert_eq!(
        warmed.get("tcp").copied().unwrap_or(0),
        4,
        "one day warm per Window across eight Windows: {warmed:?}"
    );
}

#[tokio::test]
async fn the_urgent_ipv4_stamp_now_triage_view_is_measurable_cold_and_warm() {
    let w = recent_window_start();
    let c = stamp_mesh_with_history(w).await;
    let path = "/triage?family=ipv4&protocol=stamp";

    // The urgent URL is the Now view (no range), not the 24h read: it
    // serves the STAMP Problems model for the shown Window. It is cold once,
    // then cached; warming a Now view does not mark the combination recent
    // for day warming (only /api/episodes does).
    let before = mark(&c).await;
    let (body, _, bytes, cold) = timed_get(&c, path).await;
    let cold_selects = selects_since(&c, &before).await;
    assert!(
        cold_selects > 0,
        "the first Now Triage request computes Problems from ClickHouse"
    );
    assert!(
        body.contains("STAMP"),
        "the STAMP Triage page rendered: {} bytes",
        body.len()
    );

    let before = mark(&c).await;
    let (_, _, _, warm) = timed_get(&c, path).await;
    let warm_selects = selects_since(&c, &before).await;
    assert_eq!(
        warm_selects, 0,
        "the repeated STAMP Now Triage request is served from the cache"
    );
    println!(
        "measurement: {path}: cold {cold_selects} SELECTs / {:.1} ms / {bytes} bytes; warm {warm_selects} SELECTs / {:.1} ms",
        cold.as_secs_f64() * 1000.0,
        warm.as_secs_f64() * 1000.0
    );
}

// ------------------------------ warm cache with hidden ongoing extras

const WIDE_SICK: [&str; 13] = [
    "ams", "bom", "cdg", "fra", "gru", "hnd", "jnb", "lhr", "nyc", "sin", "sjc", "syd", "yyz",
];
const WIDE_METROS: [&str; 16] = [
    "ams", "bom", "cdg", "fra", "gru", "hnd", "jnb", "lhr", "nyc", "sin", "sjc", "syd", "xx",
    "yy", "yyz", "zz",
];

#[derive(Clone, Copy)]
enum WideKind {
    Ok,
    Yellow,
    Red,
}

fn wide_base_ms(src: &str, dst: &str) -> f64 {
    let pos = |m: &str| WIDE_METROS.iter().position(|x| *x == m).unwrap() as i64;
    10.0 * (1 + (pos(src) - pos(dst)).abs()) as f64
}

fn wide_kind(src: &str, dst: &str, k: i64) -> WideKind {
    let sick = |m: &str| WIDE_SICK.contains(&m);
    if k == -200 && src == "yyz" {
        let peers: Vec<&str> = WIDE_METROS
            .iter()
            .copied()
            .filter(|m| *m != "yyz")
            .take(10)
            .collect();
        if peers.contains(&dst) {
            return WideKind::Yellow;
        }
    }
    if (-4..=0).contains(&k) {
        if sick(src) && sick(dst) {
            return WideKind::Red;
        }
        if (src, dst) == ("xx", "yy") {
            return WideKind::Red;
        }
    }
    WideKind::Ok
}

/// Sixteen Metros with twelve hidden ongoing Probe Episodes, limit 1, and
/// two omitted summaries: enough to exercise the presentation disclosure on
/// a warm cached day model.
async fn wide_hidden_ongoing_mesh(w: i64) -> TestController {
    let c = TestController::start(&WIDE_METROS, ManualClock::at(shown_from(w))).await;
    for src in WIDE_METROS {
        let last_k = if src == "zz" { -4 } else { 0 };
        let mut windows: Vec<Window> = Vec::new();
        for k in -(1440 - 1 + 21)..=last_k {
            let pairs: Vec<PairWindow> = WIDE_METROS
                .iter()
                .copied()
                .filter(|d| *d != src)
                .map(|dst| {
                    let base = wide_base_ms(src, dst);
                    match wide_kind(src, dst, k) {
                        WideKind::Ok => answered(dst, &times(10, base)),
                        WideKind::Yellow => {
                            answered(dst, &times(10, base + (base * 0.15).max(6.0)))
                        }
                        WideKind::Red => with_lost(answered(dst, &times(5, base)), 5),
                    }
                })
                .collect();
            windows.push(window(src, w + 60 * k, pairs));
        }
        c.transport.serve(src, export_stream(&windows, "x"));
    }
    c.collect().await;
    c.restart_with_toml(
        "[thresholds]\nloss_windows = 1\nloss_min_pings = 10\n[triage]\nepisode_limit = 1\n",
    )
    .await
}

#[tokio::test]
async fn warm_cache_serves_ongoing_extras_and_omitted_summaries_without_selects() {
    let w = recent_window_start();
    let c = wide_hidden_ongoing_mesh(w).await;
    let day_path = format!("/triage?range=24h&family=ipv4&protocol=tcp&window={w}");
    let all_path = format!("{day_path}&ongoing=all");

    // Cold first day read computes the model from ClickHouse.
    let before = mark(&c).await;
    let first = c.get_json("/api/episodes").await;
    assert!(
        selects_since(&c, &before).await > 0,
        "the first cold day read queries ClickHouse"
    );
    let ongoing_id = first["ongoing_probes"][0]["id"].as_str().unwrap().to_string();
    let summary_id = first["ongoing_probes_more"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(first["ongoing_probes_total"], 12, "{first:#}");
    assert_eq!(first["ongoing_probes_more"].as_array().unwrap().len(), 2);

    // Warm JSON reuses the cached model.
    let before = mark(&c).await;
    let second = c.get_json("/api/episodes").await;
    assert_eq!(
        selects_since(&c, &before).await,
        0,
        "warm /api/episodes is served from cache"
    );
    assert_eq!(second["ongoing_probes"][0]["id"], ongoing_id);
    assert_eq!(second["ongoing_probes_total"], 12);
    assert_eq!(second["ongoing_probes_more"][0]["id"], summary_id);

    // Warm 24h HTML reuses the same day model key, including the default
    // disclosure (ongoing=all is presentation only, never a ReadKey).
    let before = mark(&c).await;
    let (day_html, _, _, _) = timed_get(&c, &day_path).await;
    assert_eq!(
        selects_since(&c, &before).await,
        0,
        "warm /triage?range=24h is served from cache"
    );
    assert!(day_html.contains("Showing 10 of 12"), "{day_html:.2000}");
    assert!(day_html.contains(&format!("data-id=\"{ongoing_id}\"")));
    assert!(day_html.contains("2 more"));
    assert!(day_html.contains("id=\"ongoing-probes\""));

    // Warm ongoing=all HTML still issues zero SELECTs and renders the full
    // omitted summary list from the same cached model.
    let before = mark(&c).await;
    let (all_html, _, _, _) = timed_get(&c, &all_path).await;
    assert_eq!(
        selects_since(&c, &before).await,
        0,
        "warm ?ongoing=all is served from the same cached model"
    );
    assert!(all_html.contains("id=\"ongoing-probes-omitted\""));
    assert!(all_html.contains(&format!("data-id=\"{ongoing_id}\"")));
    assert!(all_html.contains(&format!("data-id=\"{summary_id}\"")), "{all_html:.2000}");
    assert!(all_html.contains("More hidden ongoing Probe Episodes"));

    let stats = c.controller.cache_stats();
    assert!(stats.entries <= stats.max_entries, "{stats:?}");
    assert!(stats.bytes <= stats.max_bytes, "{stats:?}");
}
