//! Regression test for Episode member hydration on the narrowed 24h read
//! (issue #38).
//!
//! A Probe or Host-suspect Episode can span two clock hours with different
//! bad Pairs in each. Its `worst` Window is in one of those hours, so a
//! member that was only bad in the other hour is Healthy at `worst`. Under
//! the narrowed day read that member's `worst` hour was not one of its
//! candidate hours, so its cell was synthesized (zero counts, no p50, no
//! Baseline) until the read hydrated it.
//!
//! Hydration must keep those member cells exact without building a
//! whole-day model for every affected Pair, reading the seven-day Baselines
//! again or re-reading the Mesh's day. This day scripts twelve Metros where
//! every Probe is bad on half its Pairs before a clock-hour boundary and on
//! the other half after it (close enough to be one Episode per Probe). Each
//! Probe Episode then lists every one of its 22 Pairs as a member, 11 of
//! which are Healthy at its `worst` Window. All 132 Pairs can have been bad,
//! so the narrowed read judges all of them; the hydration is the additional
//! 66 healthy-at-worst member cells (one direction of every Pair).
//!
//! The test measures:
//! - the whole day read's Controller-side allocation peak with a counting
//!   global allocator (the sparse hydration path must not transiently hold
//!   another day-model-sized map; a full-day cell vector per affected Pair
//!   would add many MiB, and in-flight chunks another day's worth);
//! - ClickHouse's own query count/rows/peak memory from `system.query_log`;
//! - that the hydrated member cells are exact and match
//!   `?read=every-pair`.

mod support;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use pingmesh_export::{PairWindow, Window};
use serde_json::Value;
use support::*;

// ---------------------------------------------------- allocation accounting

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

/// The two tests in this binary both measure the process-wide allocator
/// peak; serialising them keeps one test's live allocations out of the
/// other's ceiling.
static HYDRATION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(live, Ordering::Relaxed);
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn reset_peak() -> usize {
    let live = LIVE.load(Ordering::SeqCst);
    PEAK.store(live, Ordering::SeqCst);
    live
}

fn peak_delta_mib(base_live: usize) -> f64 {
    PEAK.load(Ordering::SeqCst).saturating_sub(base_live) as f64 / 1_048_576.0
}

// ------------------------------------------------------------------ fixture

/// Twelve Metros: 132 Pairs, every Probe bad on half its Pairs in one of
/// two adjacent clock hours.
const METROS: [&str; 12] = [
    "ams", "fra", "sjc", "nyc", "lhr", "sin", "syd", "gru", "hnd", "bom", "jnb", "yyz",
];
const DAY: i64 = 1440;
const BEFORE: i64 = 21;
/// Loss judged Window by Window, so a Down Window is Unreachable and
/// nothing else is bad.
const PER_WINDOW_LOSS: &str = "[thresholds]\nloss_windows = 1\nloss_min_pings = 10\n";
/// The most memory any one day-read query may hold. The 30-Pair ceiling in
/// `tests/triage_day_cost.rs` is 48 MiB and its 210-Pair wide ceiling is
/// 96 MiB; this 132-Pair Mesh's counts-only query already reaches
/// ~52 MiB on ClickHouse 26.11, so use the wide day-read ceiling: hydration
/// must not add a wide dense-histogram scan of its own beyond it.
const CH_CEILING_MIB: f64 = 96.0;
/// The Controller-side peak allocation of the whole cold day read. The
/// narrowed read's judged day models for 132 Pairs (the `states.cells` it
/// returns) are most of this; a full-day vector per hydrated Pair would add
/// ~66 × 1,440 cells and push the peak past this bound, as would reading a
/// chunk's full-day vectors for the 66 affected Pairs. Measured on the
/// sparse path: see the printed value.
const CONTROLLER_CEILING_MIB: f64 = 48.0;

fn base_ms(a: &str, b: &str) -> f64 {
    let pos = |m: &str| METROS.iter().position(|x| *x == m).unwrap() as i64;
    10.0 * (1 + (pos(a) - pos(b)).abs()) as f64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Ok,
    Down,
}

fn pair_window(src: &str, dst: &str, kind: Kind) -> PairWindow {
    match kind {
        Kind::Ok => answered(dst, &times(10, base_ms(src, dst))),
        Kind::Down => unanswered(dst, 10),
    }
}

struct Mesh {
    c: TestController,
    /// The current Window.
    w: i64,
    /// The Window before the clock-hour boundary compared with `w`'s
    /// boundary, and the Window after it; they are three quiet minutes
    /// apart, under the default gap of five, so each Probe's two bad runs
    /// form one Episode.
    early: i64,
    late: i64,
}

/// Scripts and collects the day, then restarts the Controller on
/// [`PER_WINDOW_LOSS`].
///
/// Before the boundary, Pairs whose source is in the first half of the
/// Metros are Unreachable; after it, their Pairs whose destination is in
/// that half are Unreachable. Every Probe therefore has 11 bad Pairs
/// (half its 22 Pairs, which is at least the sick-Probe threshold) in each
/// of the two hours, with a different half each hour: one Probe Episode
/// spanning both hours, whose `worst` is the first (earlier) hour and
/// whose members include the 11 Pairs that were only bad in the later
/// hour.
async fn scripted_day() -> Mesh {
    let w = recent_window_start();
    let boundary_hour = (w.div_euclid(3600) - 6) * 3600;
    let boundary_k = (boundary_hour - w) / 60;
    assert!((-1439..=-6).contains(&(boundary_k + 1)));
    let early = boundary_k - 3;
    let late = boundary_k + 1;
    let half = METROS.len() / 2;
    let in_first = |m: &str| METROS.iter().position(|x| *x == m).unwrap() < half;

    let c = TestController::start(&METROS, ManualClock::at(shown_from(w))).await;
    for src in METROS {
        let mut windows: Vec<Window> = Vec::new();
        for k in -(DAY - 1 + BEFORE)..=0 {
            let pairs: Vec<PairWindow> = METROS
                .iter()
                .filter(|d| **d != src)
                .map(|d| {
                    let kind = if k == early && in_first(src) {
                        Kind::Down
                    } else if k == late && in_first(d) {
                        Kind::Down
                    } else {
                        Kind::Ok
                    };
                    pair_window(src, d, kind)
                })
                .collect();
            windows.push(window(src, w + 60 * k, pairs));
        }
        c.transport.serve(src, export_stream(&windows, "x"));
    }
    c.collect().await;
    let c = c.restart_with_toml(PER_WINDOW_LOSS).await;
    Mesh {
        c,
        w,
        early,
        late,
    }
}

fn n(v: &Value) -> i64 {
    v.as_i64().unwrap_or_else(|| panic!("not a number: {v}"))
}

/// Re-stores the current Window for every Probe, which invalidates the
/// read caches, so the next request is cold again.
async fn re_store_current(c: &TestController, w: i64) {
    for src in METROS {
        let pairs: Vec<PairWindow> = METROS
            .iter()
            .filter(|d| **d != src)
            .map(|d| pair_window(src, d, Kind::Ok))
            .collect();
        c.transport
            .serve(src, export_stream(&[window(src, w, pairs)], "again"));
    }
    c.collect().await;
}

/// ClickHouse's SELECTs over this test's Pair Windows during `GET path`:
/// count, the most rows one read, and the most memory one of the day's own
/// queries held. Those run on one thread; the current Window's Matrix, which
/// the day read also needs, keeps the default threads, so its memory grows
/// with the test machine's cores and says nothing about the day.
async fn ch_cost_for(c: &TestController, path: &str) -> (usize, u64, f64) {
    let ch = &c.config.clickhouse;
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let run = |sql: String| {
        let http = http.clone();
        let (url, db) = (ch.url.clone(), ch.database.clone());
        let (user, pass) = (ch.user.clone().unwrap(), ch.password.clone().unwrap());
        async move {
            let r = http
                .post(url)
                .query(&[("database", db)])
                .header("X-ClickHouse-User", user)
                .header("X-ClickHouse-Key", pass)
                .body(sql)
                .send()
                .await
                .unwrap();
            assert!(r.status().is_success());
            r.text().await.unwrap()
        }
    };
    run("SYSTEM FLUSH LOGS".into()).await;
    let before = run("SELECT toString(now64(6))".into())
        .await
        .trim()
        .to_string();
    c.get_json(path).await;
    run("SYSTEM FLUSH LOGS".into()).await;
    let out = run(format!(
        "SELECT count(), max(read_rows), maxIf(memory_usage, Settings['max_threads'] = '1')
         FROM system.query_log
         WHERE type = 'QueryFinish' AND query_kind = 'Select'
           AND has(databases, '{}')
           AND event_time_microseconds > toDateTime64('{before}', 6)
           AND arrayExists(t -> endsWith(t, '.windows') OR endsWith(t, '.windows_hourly'), tables)
         FORMAT TSV",
        ch.database
    ))
    .await;
    let mut fields = out.trim().split('\t');
    let queries: usize = fields.next().unwrap().parse().unwrap();
    let max_rows: u64 = fields.next().unwrap().parse().unwrap();
    let max_mem: f64 = fields.next().unwrap().parse::<f64>().unwrap() / 1_048_576.0;
    let bad = run(format!(
        "SELECT count() FROM system.query_log
         WHERE type = 'QueryFinish' AND query_kind = 'Select'
           AND has(databases, '{}')
           AND event_time_microseconds > toDateTime64('{before}', 6)
           AND (position(query, 'arrayCumSum') > 0 OR position(query, 'arrayFirstIndex') > 0)
         FORMAT TSV",
        ch.database
    ))
    .await;
    assert_eq!(
        bad.trim(),
        "0",
        "the day read ran the all-day per-row histogram cumsum query again"
    );
    assert!(queries > 0, "no SELECT over the Pair Windows for {path}");
    (queries, max_rows, max_mem)
}

#[tokio::test]
async fn many_members_are_hydrated_without_holding_a_day_model_each() {
    let _guard = HYDRATION_LOCK.lock().await;
    let mesh = scripted_day().await;
    let w = mesh.w;
    let early_at = w + mesh.early * 60;
    let late_at = w + mesh.late * 60;

    // Cold day read: Controller allocation peak and ClickHouse cost.
    let base_live = reset_peak();
    let narrowed = mesh.c.get_json("/api/episodes").await;
    let controller_peak_mib = peak_delta_mib(base_live);

    // Invalidate the read caches, then measure the same cold read from
    // ClickHouse's own query log.
    re_store_current(&mesh.c, w).await;
    let (queries, max_rows, max_mem_mib) = ch_cost_for(&mesh.c, "/api/episodes").await;
    println!(
        "episode hydration: {} Pairs, {} read, {} Episodes; controller peak {controller_peak_mib:.1} MiB; \
         ClickHouse {queries} SELECTs, max {max_rows} rows, max {max_mem_mib:.1} MiB",
        n(&narrowed["pairs"]),
        n(&narrowed["pairs_read"]),
        n(&narrowed["count"]),
    );

    assert_eq!(n(&narrowed["pairs"]), 132, "twelve Metros are 132 Pairs");
    assert_eq!(
        n(&narrowed["pairs_read"]),
        102,
        "every Pair touching one of the six first-half Probes could have been bad"
    );
    assert_eq!(
        n(&narrowed["count"]),
        6,
        "each first-half Probe has one Episode: {narrowed:#}"
    );
    assert!(
        controller_peak_mib < CONTROLLER_CEILING_MIB,
        "the cold day read's Controller allocation peaked at {controller_peak_mib:.1} MiB, over \
         the {CONTROLLER_CEILING_MIB:.0} MiB ceiling: hydration is holding a whole-day model (or \
         chunk of them) per affected Pair again"
    );
    assert!(
        max_mem_mib < CH_CEILING_MIB,
        "a day-read query held {max_mem_mib:.1} MiB, over the {CH_CEILING_MIB:.0} MiB ceiling"
    );
    assert!(
        max_rows <= 4_000 * 132,
        "a day-read query read {max_rows} rows, over the 4,000-a-Pair sanity bound"
    );
    assert!(
        (queries as i64) < DAY / 10,
        "{queries} SELECTs for a {DAY}-Window day"
    );

    // Every first-half Probe's Episode spans both hours, is worst in the
    // earlier one, lists all 22 of its Pairs as members, and renders the 6
    // Pairs that were only bad in the later hour as Healthy members with
    // exact figures (not synthesized zeros).
    let mut hydrated_members = 0usize;
    let mut episodes = 0usize;
    for e in narrowed["episodes"].as_array().expect("episodes") {
        assert_eq!(e["kind"], "probe", "{e:#}");
        episodes += 1;
        assert_eq!(n(&e["worst"]), early_at, "{e:#}");
        assert!(
            n(&e["end"]) >= late_at,
            "the Episode spans the later hour: {e:#}"
        );
        for m in e["members"].as_array().unwrap() {
            if m["state"] == "healthy" {
                hydrated_members += 1;
                assert_eq!(n(&m["sent"]), 10, "{m:#}");
                assert_eq!(n(&m["answered"]), 10, "{m:#}");
                assert!(m["p50_ms"].is_number(), "hydrated member has no p50: {m:#}");
                assert!(
                    m["baseline_ms"].is_number(),
                    "hydrated member has no Baseline: {m:#}"
                );
            }
        }
    }
    println!(
        "episode hydration members: {hydrated_members} healthy-at-worst entries across {episodes} Episodes"
    );
    assert_eq!(episodes, 6, "one Episode per first-half Probe");
    assert!(
        hydrated_members >= 20,
        "too few healthy-at-worst members to exercise hydration: {hydrated_members}"
    );

    // Correctness against the slow read that judges every Pair and Window.
    let every = mesh.c.get_json("/api/episodes?read=every-pair").await;
    assert_eq!(
        narrowed["episodes"], every["episodes"],
        "the narrowed read with hydration disagrees with the every-pair oracle"
    );
    assert_eq!(narrowed["count"], every["count"]);
    assert_eq!(narrowed["listed"], every["listed"]);
    assert_eq!(narrowed["more"], every["more"]);
}

// ------------------------------------------- ongoing sparse hydration fixture

/// The ongoing fixture's scripted Pair state at offset `k`: before the
/// clock-hour boundary `early`, every first-half-source Pair is Down;
/// from `late` through `0` every first-half-destination Pair is Down. The
/// three quiet Windows between them are under the default five-Window gap,
/// so each first-half Probe forms one ongoing Probe Episode spanning
/// `early..=0`, worst at `early`.
fn ongoing_kind(src: &str, dst: &str, k: i64, early: i64, late: i64) -> Kind {
    let first = |m: &str| METROS.iter().position(|x| *x == m).unwrap() < METROS.len() / 2;
    if k == early && first(src) {
        Kind::Down
    } else if (late..=0).contains(&k) && first(dst) {
        Kind::Down
    } else {
        Kind::Ok
    }
}

/// Re-stores the identical scripted current k=0 Window for every Probe,
/// invalidating read caches without changing the data.
async fn re_store_current_ongoing(c: &TestController, w: i64, early: i64, late: i64) {
    for src in METROS {
        let pairs: Vec<PairWindow> = METROS
            .iter()
            .filter(|d| **d != src)
            .map(|d| pair_window(src, d, ongoing_kind(src, d, 0, early, late)))
            .collect();
        c.transport
            .serve(src, export_stream(&[window(src, w, pairs)], "again"));
    }
    c.collect().await;
}

/// A deterministic ongoing extras-producing day on the same 12 Metros:
/// limit 3 puts `probe:ams`, `probe:fra` and `probe:lhr` in the top list
/// and `probe:nyc`, `probe:sin`, `probe:sjc` in `ongoing_probes`, all
/// hydrated with exact healthy-at-worst member figures and measured for
/// controller allocation and ClickHouse cost.
#[tokio::test]
async fn ongoing_extras_are_hydrated_within_budget_and_match_every_pair() {
    let _guard = HYDRATION_LOCK.lock().await;
    let w = recent_window_start();
    let boundary_hour = ((w - 4 * 60).div_euclid(3600)) * 3600;
    let boundary_k = (boundary_hour - w) / 60;
    let early = boundary_k - 3;
    let late = boundary_k + 1;
    assert!(late <= 0);
    assert_eq!(hour_of(w + early * 60), boundary_hour - 3600);
    assert!(hour_of(w + late * 60) >= boundary_hour);

    let c = TestController::start(&METROS, ManualClock::at(shown_from(w))).await;
    for src in METROS {
        let mut windows: Vec<Window> = Vec::new();
        for k in -(DAY - 1 + BEFORE)..=0 {
            let pairs: Vec<PairWindow> = METROS
                .iter()
                .filter(|d| **d != src)
                .map(|d| pair_window(src, d, ongoing_kind(src, d, k, early, late)))
                .collect();
            windows.push(window(src, w + 60 * k, pairs));
        }
        c.transport.serve(src, export_stream(&windows, "x"));
    }
    c.collect().await;
    let c = c
        .restart_with_toml(&format!(
            "{PER_WINDOW_LOSS}[triage]\nepisode_limit = 3\n"
        ))
        .await;

    // Cold extras-producing read: controller allocation peak.
    let base_live = reset_peak();
    let v = c.get_json("/api/episodes").await;
    let controller_peak_mib = peak_delta_mib(base_live);

    assert_eq!(n(&v["pairs"]), 132);
    assert_eq!(n(&v["pairs_read"]), 102);
    assert_eq!(n(&v["count"]), 6, "{v:#}");
    assert_eq!(n(&v["listed"]), 3, "{v:#}");
    assert_eq!(n(&v["more"]), 3, "{v:#}");
    assert_eq!(n(&v["ongoing_probes_total"]), 3, "{v:#}");
    assert!(
        controller_peak_mib < CONTROLLER_CEILING_MIB,
        "cold ongoing day read peaked at {controller_peak_mib:.1} MiB, over the {CONTROLLER_CEILING_MIB:.0} MiB ceiling"
    );

    let ids = |key: &str| -> Vec<String> {
        v[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap().to_string())
            .collect()
    };
    let at = w + early * 60;
    let want_ids: Vec<String> = ["ams", "fra", "lhr", "nyc", "sin", "sjc"]
        .iter()
        .map(|p| format!("probe:{p}@{at}"))
        .collect();
    let top_ids = ids("episodes");
    let extra_ids = ids("ongoing_probes");
    assert_eq!(
        top_ids,
        want_ids[..3].to_vec(),
        "top three in Matrix order"
    );
    assert_eq!(
        extra_ids,
        want_ids[3..].to_vec(),
        "hidden ongoing extras in Matrix order"
    );
    assert!(v["ongoing_probes_more"].as_array().unwrap().is_empty());

    let want_pairs = [22i64, 20, 18, 16, 14, 12];
    let mut total_healthy = 0usize;
    let mut all = Vec::new();
    for (e, want_pairs) in v["episodes"]
        .as_array()
        .unwrap()
        .iter()
        .chain(v["ongoing_probes"].as_array().unwrap())
        .zip(want_pairs)
    {
        assert_eq!(e["kind"], "probe", "{e:#}");
        assert_eq!(e["ongoing"], true, "{e:#}");
        assert_eq!(n(&e["start"]), at, "{e:#}");
        assert_eq!(e["end"], Value::Null, "{e:#}");
        assert_eq!(n(&e["worst"]), at, "{e:#}");
        assert_eq!(n(&e["pairs"]), want_pairs, "{e:#}");
        let members = e["members"].as_array().unwrap();
        assert_eq!(members.len() as i64, want_pairs, "{e:#}");
        let mut healthy = 0usize;
        for m in members {
            if m["state"] == "healthy" {
                healthy += 1;
                assert_eq!(n(&m["sent"]), 10, "{m:#}");
                assert_eq!(n(&m["answered"]), 10, "{m:#}");
                assert!(m["p50_ms"].is_number(), "hydrated member has no p50: {m:#}");
                assert!(
                    m["baseline_ms"].is_number(),
                    "hydrated member has no Baseline: {m:#}"
                );
                assert!(m["p50_ms"].as_f64().unwrap() > 0.0, "{m:#}");
                assert!(m["baseline_ms"].as_f64().unwrap() > 0.0, "{m:#}");
            }
        }
        assert_eq!(healthy, 6, "six late-only healthy-at-worst members: {e:#}");
        total_healthy += healthy;
        all.push(e.clone());
    }
    assert_eq!(total_healthy, 36);

    // Invalidate caches without changing data, then measure ClickHouse cost
    // on the same cold extras-producing read.
    re_store_current_ongoing(&c, w, early, late).await;
    let (queries, max_rows, max_mem_mib) = ch_cost_for(&c, "/api/episodes").await;
    println!(
        "ongoing hydration: controller peak {controller_peak_mib:.1} MiB; ClickHouse {queries} SELECTs, max {max_rows} rows, max {max_mem_mib:.1} MiB"
    );
    assert!(
        max_mem_mib < CH_CEILING_MIB,
        "a day-read query held {max_mem_mib:.1} MiB, over the {CH_CEILING_MIB:.0} MiB ceiling"
    );
    assert!(max_rows <= 4_000 * 132, "a day-read query read {max_rows} rows");
    assert!((queries as i64) < DAY / 10, "{queries} SELECTs for a {DAY}-Window day");

    // Both the top list and the ongoing extras agree with the every-pair
    // oracle, strip and members included.
    let narrowed = c.get_json("/api/episodes").await;
    let every = c.get_json("/api/episodes?read=every-pair").await;
    assert_eq!(
        narrowed["episodes"], every["episodes"],
        "narrowed top list disagrees with every-pair"
    );
    assert_eq!(
        narrowed["ongoing_probes"], every["ongoing_probes"],
        "narrowed ongoing extras disagree with every-pair"
    );
    assert_eq!(narrowed["ongoing_probes_more"], every["ongoing_probes_more"]);
    assert_eq!(narrowed["ongoing_probes_total"], every["ongoing_probes_total"]);
    assert_eq!(narrowed["count"], every["count"]);
    assert_eq!(narrowed["listed"], every["listed"]);
    assert_eq!(narrowed["more"], every["more"]);
    assert_eq!(n(&every["pairs_read"]), 132);
    assert_eq!(all.len(), 6);
}
