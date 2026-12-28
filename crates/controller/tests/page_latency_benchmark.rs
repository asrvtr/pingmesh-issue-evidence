//! Reproducible local latency benchmark for issue #38 (ignored by default).
//!
//! Runs a synthetic Mesh over a full day on the real Controller, real
//! ClickHouse and real HTTP, and prints one JSON line per measured endpoint
//! plus the fixture identity. It uses only public Controller behaviour and
//! ClickHouse's `system.query_log`, so the same file measures the pre-change
//! baseline and the current tree.
//!
//! Run it with:
//!
//! ```text
//! cargo test -p pingmesh-controller --test page_latency_benchmark -- --ignored --nocapture
//! ```
//!
//! Optional environment:
//! - `PINGMESH_BENCH_METROS` (default 15, minimum 6): first M metros of the
//!   fixture list below.
//! - `PINGMESH_BENCH_SAMPLES` (default 5): cold samples per endpoint.
//! - `PINGMESH_TEST_CLICKHOUSE_URL`: point at a specific ClickHouse (for
//!   example the 26.11 image) instead of starting the default test one.
//!
//! This is a local synthetic fixture, not the production fleet: its Pairs,
//! rows and timings are reported alongside the results so a small Mesh is
//! not mistaken for production.

mod support;

use std::collections::BTreeMap;
use std::time::Instant;

use pingmesh_controller::query_log;
use pingmesh_export::{PairWindow, Protocol, Window};
use support::triage_production::{self as prod, Anchor, FixtureKind, ProductionFixture, wall_hour};
use support::*;

const DAY: i64 = 1440;
const BEFORE: i64 = 21;
const METROS: [&str; 15] = [
    "ams", "fra", "sjc", "nyc", "lhr", "sin", "syd", "gru", "hnd", "bom", "jnb", "yyz", "cdg",
    "waw", "mia",
];

fn base_ms(a: &str, b: &str) -> f64 {
    let pos = |m: &str| METROS.iter().position(|x| *x == m).unwrap() as i64;
    10.0 * (1 + (pos(a) - pos(b)).abs()) as f64
}

fn window_for(metros: &[&str], src: &str, start: i64, k: i64) -> Window {
    let pairs: Vec<PairWindow> = metros
        .iter()
        .filter(|d| **d != src)
        .map(|d| {
            if (src, *d) == ("sjc", "ams") && ((-10..=-6).contains(&k) || k == 0) {
                unanswered(d, 10)
            } else {
                answered(d, &times(10, base_ms(src, d)))
            }
        })
        .collect();
    window(src, start, pairs)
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

async fn log_marker(c: &TestController) -> String {
    ch_query(c, "SYSTEM FLUSH LOGS").await;
    ch_query(c, "SELECT toString(now64(6))")
        .await
        .trim()
        .to_string()
}

#[derive(Debug, Clone, Copy)]
struct ChCost {
    queries: u64,
    query_ms: f64,
    max_mem_mib: f64,
}

async fn ch_cost_since(c: &TestController, before: &str) -> ChCost {
    ch_query(c, "SYSTEM FLUSH LOGS").await;
    let db = &c.config.clickhouse.database;
    let out = ch_query(
        c,
        &format!(
            "SELECT count(), sum(query_duration_ms), max(memory_usage)
             FROM system.query_log
             WHERE type = 'QueryFinish' AND query_kind = 'Select'
               AND has(databases, '{db}')
               AND notEmpty(tables)
               AND event_time_microseconds > toDateTime64('{before}', 6)
             FORMAT TSV"
        ),
    )
    .await;
    let mut fields = out.trim().split('\t');
    let queries = fields.next().unwrap_or("0").parse().unwrap_or(0);
    let query_ms = fields.next().unwrap_or("0").parse().unwrap_or(0.0);
    let max_mem = fields.next().unwrap_or("0").parse().unwrap_or(0.0);
    ChCost {
        queries,
        query_ms,
        max_mem_mib: max_mem / 1024.0 / 1024.0,
    }
}

async fn timed_get(c: &TestController, path: &str) -> (u128, usize, ChCost) {
    let before = log_marker(c).await;
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let started = Instant::now();
    let resp = http
        .get(format!("{}{path}", c.base_url))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body = resp.text().await.unwrap();
    let elapsed_us = started.elapsed().as_micros();
    assert!(status.is_success(), "GET {path}: {status}: {body}");
    let cost = ch_cost_since(c, &before).await;
    (elapsed_us, body.len(), cost)
}

fn pct(samples: &mut [f64], p: f64) -> f64 {
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let idx = ((samples.len() - 1) as f64 * p).ceil() as usize;
    samples[idx.min(samples.len() - 1)]
}

async fn re_store_current(c: &TestController, metros: &[&str], w: i64) {
    for src in metros {
        c.transport.serve(
            src,
            export_stream(&[window_for(metros, src, w, 0)], "bench"),
        );
    }
    c.collect().await;
}

fn rss_hwm_mib() -> Option<f64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            let kib: f64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kib / 1024.0);
        }
    }
    None
}

#[tokio::test]
#[ignore = "benchmark over a synthetic full day; run explicitly with --ignored --nocapture"]
async fn measure_cold_warm_and_concurrent_page_loads() {
    let n_metros: usize = std::env::var("PINGMESH_BENCH_METROS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(15)
        .clamp(6, METROS.len());
    let metros = &METROS[..n_metros];
    let samples: usize = std::env::var("PINGMESH_BENCH_SAMPLES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5)
        .max(1);

    let w = recent_window_start();
    let c = TestController::start(metros, ManualClock::at(shown_from(w))).await;
    for src in metros {
        let windows: Vec<Window> = (-(DAY - 1 + BEFORE)..=0)
            .map(|k| window_for(metros, src, w + 60 * k, k))
            .collect();
        c.transport.serve(src, export_stream(&windows, "bench"));
    }
    c.collect().await;

    let episodes = c.get_json("/api/episodes").await;
    let ch_version = ch_query(&c, "SELECT version()").await.trim().to_string();
    let fixture = serde_json::json!({
        "event": "fixture",
        "metros": n_metros,
        "pairs": episodes["pairs"],
        "pairs_read": episodes["pairs_read"],
        "episodes": episodes["count"],
        "protocol": "tcp",
        "family": "ipv4",
        "window_start": w,
        "windows": DAY + BEFORE,
        "clickhouse_version": ch_version,
        "fixture_kind": "local synthetic full-day Mesh",
    });
    println!("BENCH {}", fixture);

    let endpoints = [
        ("/", "matrix_html"),
        ("/api/matrix", "matrix_json"),
        ("/triage", "triage_html"),
        ("/api/problems", "problems_json"),
        ("/triage?range=24h", "episodes_html"),
        ("/api/episodes", "episodes_json"),
    ];
    for (path, label) in endpoints {
        // Cold after a collection invalidation: paired samples of end-to-end
        // time, response bytes, ClickHouse queries/time/memory.
        let mut cold_us = Vec::new();
        let mut cold_bytes = 0usize;
        let mut cold_cost = ChCost {
            queries: 0,
            query_ms: 0.0,
            max_mem_mib: 0.0,
        };
        for _ in 0..samples {
            re_store_current(&c, metros, w).await;
            c.clock.set(shown_from(w));
            let (us, bytes, cost) = timed_get(&c, path).await;
            cold_us.push(us as f64);
            cold_bytes = bytes;
            cold_cost = cost;
            assert!(us > 0);
        }

        // Immediate warm repeat: served from the read cache.
        c.clock.set(shown_from(w));
        let (warm_us, _, warm_cost) = timed_get(&c, path).await;

        // Warm after 10 quiet seconds with no new data: the issue #38
        // data-epoch models stay cached; the old two-second TTL did not.
        c.clock.set(shown_from(w));
        c.clock.advance(10);
        let (quiet_us, _, quiet_cost) = timed_get(&c, path).await;

        // Eight concurrent identical requests after invalidation: coalesced
        // onto one model load.
        re_store_current(&c, metros, w).await;
        c.clock.set(shown_from(w));
        let before = log_marker(&c).await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let started = Instant::now();
        let requests: Vec<_> = (0..8)
            .map(|_| {
                let http = http.clone();
                let url = format!("{}{path}", c.base_url);
                async move {
                    let r = http.get(url).send().await.unwrap();
                    assert!(r.status().is_success());
                    let body = r.text().await.unwrap();
                    body.len()
                }
            })
            .collect();
        let sizes = futures_util::future::join_all(requests).await;
        let concurrent_ms = started.elapsed().as_micros() as f64 / 1000.0;
        let concurrent_cost = ch_cost_since(&c, &before).await;
        assert!(sizes.iter().all(|n| *n == cold_bytes));

        let row = serde_json::json!({
            "event": "endpoint",
            "endpoint": label,
            "path": path,
            "cold_samples": samples,
            "cold_p50_ms": pct(&mut cold_us.clone(), 0.5) / 1000.0,
            "cold_p95_ms": pct(&mut cold_us.clone(), 0.95) / 1000.0,
            "bytes": cold_bytes,
            "cold_ch_queries": cold_cost.queries,
            "cold_ch_query_ms": cold_cost.query_ms,
            "cold_ch_max_query_mib": cold_cost.max_mem_mib,
            "warm_ms": warm_us as f64 / 1000.0,
            "warm_ch_queries": warm_cost.queries,
            "warm_after_10s_ms": quiet_us as f64 / 1000.0,
            "warm_after_10s_ch_queries": quiet_cost.queries,
            "concurrent_8_ms": concurrent_ms,
            "concurrent_8_ch_queries": concurrent_cost.queries,
        });
        println!("BENCH {}", row);
    }
    let rss = rss_hwm_mib();
    println!(
        "BENCH {}",
        serde_json::json!({
            "event": "process",
            "peak_rss_mib": rss,
            "note": "test process VmHWM, includes fixture construction",
        })
    );
    let stats = format!("{:?}", c.controller.cache_stats());
    println!(
        "BENCH {}",
        serde_json::json!({"event": "cache_stats", "stats": stats})
    );
}


/// Production-shaped benchmark for issue #69: 33 Probes / 1,056 Pairs, an
/// eight-day hourly history plus minuted day ranges, production thresholds,
/// both anchors, cold after a Controller restart (same seeded database),
/// idle and under scripted EWR-like background Baseline merge load
/// (~24 dominant 7-day hourly merge queries a minute across three shapes).
///
/// Run on the pinned 4-vCPU runner:
/// ```text
/// PINGMESH_BENCH_SAMPLES=10 \
///   cargo test --release -p pingmesh-controller --test page_latency_benchmark \
///   production_triage_idle_and_loaded -- --ignored --nocapture
/// ```
#[tokio::test]
#[ignore = "production-shaped benchmark; run explicitly on the pinned runner"]
async fn production_triage_idle_and_loaded() {
    let samples: usize = std::env::var("PINGMESH_BENCH_SAMPLES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5)
        .max(1);
    let protocols: Vec<Protocol> = match std::env::var("PINGMESH_BENCH_PROTOCOLS") {
        Ok(v) => v
            .split(',')
            .map(|name| match name.trim() {
                "tcp" => Protocol::Tcp,
                "stamp" => Protocol::Stamp,
                "icmp" => Protocol::Icmp,
                "payload" => Protocol::Payload,
                other => panic!("unknown benchmark protocol {other:?}"),
            })
            .collect(),
        Err(_) => vec![Protocol::Tcp, Protocol::Stamp, Protocol::Icmp],
    };
    let kinds: Vec<FixtureKind> = match std::env::var("PINGMESH_BENCH_KINDS") {
        Ok(v) => v
            .split(',')
            .map(|name| match name.trim() {
                "dense" => FixtureKind::Dense,
                "sparse" => FixtureKind::Sparse,
                "rebuild" => FixtureKind::Rebuild,
                other => panic!("unknown benchmark fixture kind {other:?}"),
            })
            .collect(),
        Err(_) => vec![FixtureKind::Dense, FixtureKind::Sparse],
    };
    let hour0 = wall_hour();
    let canonical = |mut value: serde_json::Value| -> serde_json::Value {
        if let Some(obj) = value.as_object_mut() {
            obj.remove("pairs_read");
        }
        value
    };

    for protocol in protocols {
        let proto = protocol.as_str();
        for &kind in &kinds {
            let mut fixture = ProductionFixture::seed_at_protocol(
                kind,
                Anchor::MidHour,
                hour0,
                protocol,
            )
            .await;
            fixture.optimize_final().await;
            // The measured samples below run with the release default hard
            // deadline (25 s), so each HTTP 200 proves the default config
            // does not 504.
            assert_eq!(
                fixture.controller.config.triage.day_timeout_ms, 25_000,
                "benchmark samples must prove the default 25 s day deadline returns 200"
            );
            let ch = fixture.controller.config.clickhouse.clone();

            // Independent exact expected output for this protocol/fixture:
            // the every-pair oracle (and for IPv4/TCP also the committed
            // golden captured from unmodified 54d1aaf).
            let mut expected: Vec<(Anchor, serde_json::Value)> = Vec::new();
            for anchor in [Anchor::Aligned, Anchor::MidHour] {
                let oracle = fixture.restart_at(anchor).await;
                let (us, status, bytes, body) = prod::timed_get(
                    &oracle.controller,
                    &format!("/api/episodes?family=ipv4&protocol={proto}&read=every-pair"),
                )
                .await;
                assert_eq!(
                    status, 200,
                    "{proto}/{}/{} every-pair oracle failed: {body}",
                    kind.name(),
                    anchor.name()
                );
                let value: serde_json::Value = serde_json::from_str(&body)
                    .unwrap_or_else(|e| panic!("incomplete/corrupt oracle JSON: {e}"));
                let normalized = canonical(oracle.normalize_json(&value));
                if protocol == Protocol::Tcp {
                    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                        .join("tests/goldens")
                        .join(format!(
                            "{}_{}_every_pair.json",
                            kind.name(),
                            anchor.name()
                        ));
                    let golden: serde_json::Value =
                        serde_json::from_str(&std::fs::read_to_string(&path).unwrap())
                            .unwrap();
                    assert_eq!(
                        canonical(golden),
                        normalized,
                        "{proto}/{}/{} oracle differs from committed golden",
                        kind.name(),
                        anchor.name()
                    );
                }
                println!(
                    "BENCH {}",
                    serde_json::json!({
                        "event": "expected_oracle",
                        "protocol": proto,
                        "fixture_kind": kind.name(),
                        "anchor": anchor.name(),
                        "status": status,
                        "ms": us as f64 / 1000.0,
                        "bytes": bytes,
                        "count": normalized["count"],
                        "pairs_read": value["pairs_read"],
                    })
                );
                expected.push((anchor, normalized));
                fixture = oracle;
            }

            let (run_tx, run_rx) = tokio::sync::watch::channel(false);
            let load_queries = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            let shapes: Vec<String> = [
                ("7-day", hour0 - 7 * 86400),
                ("8-day", hour0 - 8 * 86400),
                ("6-day", hour0 - 6 * 86400),
            ]
            .into_iter()
            .map(|(_, from)| {
                format!(
                    "SELECT source, destination, sumForEach(histogram) AS histogram
                     FROM windows_hourly FINAL
                     WHERE family = 'ipv4' AND protocol = '{proto}'
                       AND hour_start >= toDateTime({from}, 'UTC')
                       AND hour_start < toDateTime({hour0}, 'UTC')
                     GROUP BY source, destination
                     SETTINGS max_block_size = 512 FORMAT Null"
                )
            })
            .collect();
            let load_handle = {
                let count = load_queries.clone();
                let sqls = shapes.clone();
                tokio::spawn(async move {
                    let http = reqwest::Client::builder().no_proxy().build().unwrap();
                    let mut workers = Vec::new();
                    for sql in sqls {
                        let mut run = run_rx.clone();
                        let count = count.clone();
                        let sql = sql.clone();
                        let http = http.clone();
                        let url = ch.url.clone();
                        let db = ch.database.clone();
                        let user = ch.user.clone().unwrap_or_default();
                        let pass = ch.password.clone().unwrap_or_default();
                        workers.push(tokio::spawn(async move {
                            while !*run.borrow() {
                                if run.changed().await.is_err() {
                                    return;
                                }
                            }
                            // Three workers, 7.5 s apart each: 8 queries/min
                            // per shape, 24/min total, the EWR-measured
                            // dominant shape rate.
                            let mut tick = tokio::time::interval(
                                std::time::Duration::from_millis(7500),
                            );
                            tick.set_missed_tick_behavior(
                                tokio::time::MissedTickBehavior::Skip,
                            );
                            loop {
                                tokio::select! {
                                    changed = run.changed() => {
                                        if changed.is_err() || !*run.borrow() {
                                            break;
                                        }
                                    }
                                    _ = tick.tick() => {
                                        let r = http
                                            .post(&url)
                                            .query(&[("database", db.as_str())])
                                            .header("X-ClickHouse-User", user.as_str())
                                            .header("X-ClickHouse-Key", pass.as_str())
                                            .body(sql.clone())
                                            .send()
                                            .await;
                                        if let Ok(r) = r {
                                            let _ = r.text().await;
                                            count.fetch_add(
                                                1,
                                                std::sync::atomic::Ordering::Relaxed,
                                            );
                                        }
                                    }
                                }
                            }
                        }));
                    }
                    for w in workers {
                        let _ = w.await;
                    }
                })
            };
            let version = fixture
                .controller
                .fixture_ch_query("SELECT version()")
                .await;
            println!(
                "BENCH {}",
                serde_json::json!({
                    "event": "fixture",
                    "fixture_kind": kind.name(),
                    "protocol": proto,
                    "family": "ipv4",
                    "probes": 33,
                    "pairs": 1056,
                    "windows": 1440,
                    "thresholds": "production loss_windows=15 loss_min_pings=300",
                    "clickhouse_version": version.trim(),
                    "utc_hour0": hour0,
                    "samples": samples,
                })
            );

            for loaded in [false, true] {
                if loaded {
                    let _ = run_tx.send(true);
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
                for anchor in [Anchor::Aligned, Anchor::MidHour] {
                    let expected_value = expected
                        .iter()
                        .find(|(a, _)| *a == anchor)
                        .map(|(_, v)| v.clone())
                        .expect("oracle expected value");
                    let expected_count = expected_value["count"].as_u64().unwrap();
                    let mut times = Vec::new();
                    let mut nets = Vec::new();
                    let mut bytes = Vec::new();
                    let mut queries = Vec::new();
                    let mut durations = Vec::new();
                    let mut memory = Vec::new();
                    let mut stage_totals: BTreeMap<String, Vec<f64>> = BTreeMap::new();
                    let mut controller_stages: Vec<serde_json::Value> = Vec::new();
                    for _ in 0..samples {
                        let f = fixture.restart_at(anchor).await;
                        let marker = f.controller.fixture_log_marker().await;
                        query_log::clear_captured_events();
                        let path =
                            format!("/api/episodes?family=ipv4&protocol={proto}");
                        let (us, status, nbytes, body) =
                            prod::timed_get(&f.controller, &path).await;
                        assert_eq!(status, 200, "cold sample failed: {body}");
                        let value: serde_json::Value = serde_json::from_str(&body)
                            .unwrap_or_else(|e| panic!("incomplete/corrupt JSON body: {e}"));
                        assert_eq!(
                            value["count"].as_u64(),
                            Some(expected_count),
                            "incomplete model: count={} listed={}",
                            value["count"],
                            value["listed"]
                        );
                        assert_eq!(
                            value["listed"], expected_value["listed"],
                            "listed count differs from oracle"
                        );
                        let normalized = canonical(f.normalize_json(&value));
                        assert_eq!(
                            normalized, expected_value,
                            "cold narrowed output differs from every-pair oracle                              ({proto}/{} / {})",
                            kind.name(),
                            anchor.name()
                        );
                        let events = query_log::captured_events();
                        let profile = events
                            .iter()
                            .find(|e| {
                                e["event"] == "triage_profile"
                                    && e["route"] == "/api/episodes"
                                    && e["params"]["protocol"] == proto
                            })
                            .unwrap_or_else(|| {
                                panic!(
                                    "missing Controller triage_profile event for {proto}/{} / {}",
                                    kind.name(),
                                    anchor.name()
                                )
                            });
                        let mut required = vec![
                            "chunks.transfer_decode",
                            "chunks.judge_cpu",
                        ];
                        if kind == FixtureKind::Rebuild {
                            required.push("chunks.span_select");
                        } else {
                            required.extend([
                                "chunks.hourly_count_select",
                                "chunks.minutes_select",
                            ]);
                        }
                        for required in required {
                            assert!(
                                profile["stages"][required]["count"]
                                    .as_u64()
                                    .unwrap_or(0)
                                    > 0,
                                "missing Controller stage {required} in {profile}"
                            );
                        }
                        assert!(
                            profile["stages"].get("chunks.slot_idle").is_some(),
                            "missing Controller stage chunks.slot_idle in {profile}"
                        );
                        assert!(profile["pre_chunk_ms"].as_f64().is_some());
                        assert!(profile["chunk_ms"].as_f64().is_some());
                        assert!(profile["post_chunk_ms"].as_f64().is_some());
                        if loaded {
                            assert!(
                                profile["pre_chunk_ms"].as_f64().unwrap() <= 1500.0,
                                "loaded pre-chunk stage budget exceeded: {profile}"
                            );
                            assert!(
                                profile["chunk_ms"].as_f64().unwrap() <= 5000.0,
                                "loaded chunk stage budget exceeded: {profile}"
                            );
                            assert!(
                                profile["post_chunk_ms"].as_f64().unwrap() <= 1500.0,
                                "loaded post-chunk stage budget exceeded: {profile}"
                            );
                        }
                        let rows = f.controller.fixture_query_log(&marker).await;
                        let cost = prod::QueryCost::from_rows(&rows);
                        let stages = prod::stage_costs(&rows);
                        for (name, v) in &stages {
                            let entry = stage_totals.entry(name.clone()).or_default();
                            let q = v["queries"].as_f64().unwrap_or(0.0);
                            let dur = v["duration_ms"].as_f64().unwrap_or(0.0);
                            let net = v["net_mb"].as_f64().unwrap_or(0.0);
                            if entry.is_empty() {
                                entry.extend([0.0, 0.0, 0.0]);
                            }
                            entry[0] += q;
                            entry[1] += dur;
                            entry[2] += net;
                        }
                        controller_stages.push(profile.clone());
                        times.push(us as f64 / 1000.0);
                        bytes.push(nbytes as f64);
                        nets.push(cost.network_send_bytes as f64 / 1e6);
                        queries.push(cost.queries as f64);
                        durations.push(cost.duration_ms);
                        memory.push(cost.max_memory as f64 / 1024.0 / 1024.0);
                        fixture = f;
                    }
                    // Immediate and quiet warm on a fresh Controller at this
                    // anchor; every response must still be complete and exact.
                    let warm_f = fixture.restart_at(anchor).await;
                    let path = format!("/api/episodes?family=ipv4&protocol={proto}");
                    let _ = prod::timed_get(&warm_f.controller, &path).await;
                    let (warm_us, warm_status, _, warm_body) =
                        prod::timed_get(&warm_f.controller, &path).await;
                    assert_eq!(warm_status, 200, "warm request failed");
                    let warm_json: serde_json::Value =
                        serde_json::from_str(&warm_body).unwrap();
                    assert_eq!(warm_json["count"].as_u64(), Some(expected_count));
                    warm_f.controller.clock.advance(10);
                    let (quiet_us, quiet_status, _, quiet_body) =
                        prod::timed_get(&warm_f.controller, &path).await;
                    assert_eq!(quiet_status, 200, "quiet warm request failed");
                    let quiet_json: serde_json::Value =
                        serde_json::from_str(&quiet_body).unwrap();
                    assert_eq!(quiet_json["count"].as_u64(), Some(expected_count));
                    fixture = warm_f;
                    // Eight concurrent identical cold requests coalesce on
                    // one load; each returns complete exact output.
                    let conc_f = fixture.restart_at(anchor).await;
                    let before = conc_f.controller.fixture_log_marker().await;
                    let http = reqwest::Client::builder()
                        .no_proxy()
                        .timeout(std::time::Duration::from_secs(120))
                        .build()
                        .unwrap();
                    let started = Instant::now();
                    let requests: Vec<_> = (0..8)
                        .map(|_| {
                            let http = http.clone();
                            let url = conc_f.controller.base_url.clone();
                            let path = path.clone();
                            async move {
                                let r = http
                                    .get(format!("{url}{path}"))
                                    .send()
                                    .await
                                    .unwrap();
                                assert_eq!(r.status().as_u16(), 200);
                                let body = r.text().await.unwrap();
                                let value: serde_json::Value =
                                    serde_json::from_str(&body).unwrap();
                                value["count"].as_u64().unwrap_or(0)
                            }
                        })
                        .collect();
                    let counts = futures_util::future::join_all(requests).await;
                    let concurrent_ms =
                        started.elapsed().as_micros() as f64 / 1000.0;
                    assert!(counts.iter().all(|c| *c == expected_count));
                    let conc_rows = conc_f.controller.fixture_query_log(&before).await;
                    let conc_queries = conc_rows.len();
                    fixture = conc_f;
                    let p50 = prod::pct(&mut times.clone(), 0.5);
                    let p95 = prod::pct(&mut times.clone(), 0.95);
                    let controller_summary =
                        stage_summary(&controller_stages);
                    if loaded {
                        assert!(
                            p95 <= 10_000.0,
                            "{proto}/{} /{} loaded cold p95 {p95} ms exceeds 10 s",
                            kind.name(),
                            anchor.name()
                        );
                    }
                    let record = serde_json::json!({
                        "event": "production_sample",
                        "protocol": proto,
                        "fixture_kind": kind.name(),
                        "load": if loaded { "ewr_like_24_merges_per_min" } else { "idle" },
                        "anchor": anchor.name(),
                        "samples": samples,
                        "expected_episodes": expected_count,
                        "golden_exact": true,
                        "cold_ms_p50": p50,
                        "cold_ms_p95": p95,
                        "cold_ms_max": times.iter().copied().fold(0.0_f64, f64::max),
                        "cold_ms_samples": times,
                        "within_10s_criterion": p95 <= 10_000.0,
                        "within_8s_aim": p95 <= 8_000.0,
                        "bytes": bytes.iter().copied().fold(0.0_f64, f64::max),
                        "net_mb_p50": prod::pct(&mut nets.clone(), 0.5),
                        "net_mb_p95": prod::pct(&mut nets.clone(), 0.95),
                        "ch_queries_p50": prod::pct(&mut queries.clone(), 0.5),
                        "ch_query_ms_p50": prod::pct(&mut durations.clone(), 0.5),
                        "ch_max_query_mib_p50": prod::pct(&mut memory.clone(), 0.5),
                        "stage_split_sql": stage_totals,
                        "controller_stage_totals": controller_summary,
                        "controller_profile_last": controller_stages.last(),
                        "warm_ms": warm_us as f64 / 1000.0,
                        "warm_after_10s_ms": quiet_us as f64 / 1000.0,
                        "concurrent_8_ms": concurrent_ms,
                        "concurrent_8_queries": conc_queries,
                    });
                    println!("BENCH {}", record);
                }
                if loaded {
                    let _ = run_tx.send(false);
                }
            }
            let _ = run_tx.send(false);
            let _ = load_handle.await;
            let load_total =
                load_queries.load(std::sync::atomic::Ordering::Relaxed);
            // True completion time with an explicitly raised 120 s benchmark
            // day deadline (HTTP client timeout 180 s), for every protocol
            // and fixture shape.
            let raised = fixture
                .restart_at_with(Anchor::MidHour, |cfg| {
                    cfg.triage.day_timeout_ms = 120_000;
                })
                .await;
            assert_eq!(raised.controller.config.triage.day_timeout_ms, 120_000);
            let path = format!("/api/episodes?family=ipv4&protocol={proto}");
            let (raised_us, raised_status, raised_bytes, raised_body) =
                prod::timed_get(&raised.controller, &path).await;
            assert_eq!(
                raised_status, 200,
                "raised-deadline completion request failed ({proto}/{}): {raised_body}",
                kind.name()
            );
            let raised_json: serde_json::Value = serde_json::from_str(&raised_body)
                .unwrap_or_else(|e| panic!("raised-deadline body is not JSON: {e}"));
            let expected_mid = expected
                .iter()
                .find(|(a, _)| *a == Anchor::MidHour)
                .map(|(_, v)| v.clone())
                .unwrap();
            assert_eq!(raised_json["count"].as_u64(), expected_mid["count"].as_u64());
            assert_eq!(
                canonical(raised.normalize_json(&raised_json)),
                expected_mid,
                "raised-deadline output differs from oracle ({proto}/{})",
                kind.name()
            );
            println!(
                "BENCH {}",
                serde_json::json!({
                    "event": "true_completion",
                    "protocol": proto,
                    "fixture_kind": kind.name(),
                    "day_timeout_ms": 120_000,
                    "http_timeout_ms": 180_000,
                    "status": raised_status,
                    "ms": raised_us as f64 / 1000.0,
                    "bytes": raised_bytes,
                    "episodes": raised_json["count"],
                })
            );
            println!(
                "BENCH {}",
                serde_json::json!({
                    "event": "load_end",
                    "protocol": proto,
                    "fixture_kind": kind.name(),
                    "merge_queries_issued": load_total,
                })
            );
        }
    }
    println!(
        "BENCH {}",
        serde_json::json!({
            "event": "process",
            "peak_rss_mib": rss_hwm_mib(),
            "note": "test process VmHWM, includes fixture construction",
        })
    );
}

/// Sum per-stage Controller profile totals across samples (count, ms, max).
fn stage_summary(samples: &[serde_json::Value]) -> serde_json::Value {
    let mut out: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for sample in samples {
        let Some(stages) = sample["stages"].as_object() else {
            continue;
        };
        for (name, v) in stages {
            let entry = out.entry(name.clone()).or_default();
            if entry.is_empty() {
                entry.extend([0.0, 0.0, 0.0, 0.0]); // count, total_ms, max_ms, occurrences
            }
            entry[0] += v["count"].as_f64().unwrap_or(0.0);
            entry[1] += v["total_ms"].as_f64().unwrap_or(0.0);
            entry[2] = entry[2].max(v["max_ms"].as_f64().unwrap_or(0.0));
            entry[3] += 1.0;
        }
    }
    let mut map = serde_json::Map::new();
    for (name, v) in out {
        map.insert(
            name,
            serde_json::json!({
                "count": v[0],
                "total_ms": v[1],
                "max_ms": v[2],
                "samples": v[3],
            }),
        );
    }
    serde_json::Value::Object(map)
}
