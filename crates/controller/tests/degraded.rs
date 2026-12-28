//! Seam 2: Degraded colouring by drift from each Pair's Baseline, and by
//! loss (ADR-0004), observed through the Matrix JSON and HTML.
//!
//! RTTs reach the Controller as 2%-wide histogram buckets, so every p50
//! below (current or Baseline) is the geometric midpoint of the bucket the
//! RTT falls in, as `p50_ms` reports it. Worked values used here:
//!
//! | RTT    | bucket | p50 reported |
//! |--------|--------|--------------|
//! | 1 ms   | 117    | 1.004 ms     |
//! | 4 ms   | 187    | 4.017 ms     |
//! | 7 ms   | 215    | 6.994 ms     |
//! | 20 ms  | 268    | 19.978 ms    |
//! | 30 ms  | 289    | 30.280 ms    |
//! | 40 ms  | 303    | 39.953 ms    |
//! | 50 ms  | 314    | 49.677 ms    |
//! | 200 ms | 384    | 198.685 ms   |
//! | 215 ms | 388    | 215.063 ms   |
//! | 225 ms | 390    | 223.752 ms   |
//! | 240 ms | 394    | 242.196 ms   |
//! | 260 ms | 398    | 262.161 ms   |
//!
//! (Bucket i >= 1 spans [100 µs * 1.02^(i-1), 100 µs * 1.02^i); e.g. 30 ms
//! is in bucket 289, [29.981, 30.581) ms, midpoint 29.981 * sqrt(1.02).)
//! Each bucket is a 2% step, so two p50s k buckets apart differ by 1.02^k:
//! four buckets (+8.2%) are never over the 10% yellow limit and five
//! (+10.4%) always are.

mod support;

use pingmesh_export::{Family, PairWindow, Protocol, Window};
use scraper::{Html, Selector};
use serde_json::Value;
use support::*;

const DAY: i64 = 86_400;

/// One Pair's story: its history (Windows before the current one) and the
/// current Window.
struct Story {
    dst: &'static str,
    history: Vec<(i64, PairWindow)>,
    now: PairWindow,
}

/// A Pair that has run at `base_ms` an hour ago and now runs at `now_ms`.
fn drift(dst: &'static str, base_ms: f64, now_ms: f64) -> Story {
    Story {
        dst,
        history: vec![(-3600, answered(dst, &times(10, base_ms)))],
        now: answered(dst, &times(10, now_ms)),
    }
}

/// Runs a mesh with `ams` as the only source: one Probe per Story as its
/// destinations. Every Window is delivered in one pull; the clock shows
/// Window `w`. Returns the Controller and `w`.
async fn ams_to(stories: Vec<Story>) -> (TestController, i64) {
    let w = recent_window_start();
    let mut metros = vec!["ams"];
    metros.extend(stories.iter().map(|s| s.dst));
    let mesh = TestController::start(&metros, ManualClock::at(shown_from(w))).await;

    let mut by_start: std::collections::BTreeMap<i64, Vec<PairWindow>> = Default::default();
    for s in stories {
        for (offset, p) in s.history {
            by_start.entry(w + offset).or_default().push(p);
        }
        by_start.entry(w).or_default().push(s.now);
    }
    let windows: Vec<Window> = by_start
        .into_iter()
        .map(|(start, pairs)| window("ams", start, pairs))
        .collect();
    mesh.transport.serve("ams", export_stream(&windows, "a1"));
    mesh.collect().await;
    (mesh, w)
}

/// (state, level) of a cell, e.g. ("degraded", "yellow") or ("healthy", "").
fn shown(c: &Value) -> (String, String) {
    (
        c["state"].as_str().unwrap().to_string(),
        c["level"].as_str().unwrap_or_default().to_string(),
    )
}

fn assert_shows(m: &Value, src: &str, dst: &str, state: &str, level: &str) {
    let c = cell(m, src, dst);
    assert_eq!(
        shown(c),
        (state.to_string(), level.to_string()),
        "{src}->{dst}: {c}"
    );
}

#[tokio::test]
async fn the_baseline_is_the_p50_of_the_merged_7_day_histogram() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let v6 = |p: PairWindow| p.with(Family::Ipv6, Protocol::Tcp);
    let windows = [
        // Just over 7 days old: outside the Baseline.
        window(
            "ams",
            w - 7 * DAY - 60,
            vec![answered("fra", &times(100, 100.0))],
        ),
        // The oldest Window inside the trailing 7 days.
        window("ams", w - 7 * DAY, vec![answered("fra", &times(10, 20.0))]),
        window("ams", w - 3 * DAY, vec![answered("fra", &[50.0])]),
        // The IPv6 Mesh has its own Baseline.
        window(
            "ams",
            w - 60,
            vec![
                answered("fra", &[50.0]),
                v6(answered("fra", &times(100, 100.0))),
            ],
        ),
        // The current Window is not part of its own Baseline.
        window("ams", w, vec![answered("fra", &times(10, 30.0))]),
    ];
    mesh.transport.serve("ams", export_stream(&windows, "a1"));
    mesh.transport.serve(
        "fra",
        export_stream(
            &[window("fra", w, vec![answered("ams", &times(10, 500.0))])],
            "f1",
        ),
    );
    mesh.collect().await;
    let m = mesh.matrix().await;

    // Merged: 10 Pings at 20 ms and 2 at 50 ms. The 6th fastest of 12 is
    // 20 ms, reported as 19.978. (The mean of the three Windows' p50s would
    // be 40.9 ms, their median 49.677 ms.)
    let c = cell(&m, "ams", "fra");
    assert_eq!(c["baseline_ms"], 19.978, "{c}");
    // 30.280 > 19.978 + max(10%, 5 ms) = 24.978, but not > 19.978 + 15.
    assert_eq!(c["p50_ms"], 30.28, "{c}");
    assert_shows(&m, "ams", "fra", "degraded", "yellow");

    // fra -> ams has no history: no Baseline, and 500 ms alone is Healthy.
    let c = cell(&m, "fra", "ams");
    assert!(c["baseline_ms"].is_null(), "{c}");
    assert_shows(&m, "fra", "ams", "healthy", "");
}

#[tokio::test]
async fn latency_drift_turns_yellow_then_red_past_the_percentage_or_the_fixed_floor() {
    let (mesh, _) = ams_to(vec![
        // Short Pairs: the fixed floors (5 ms, 15 ms) are larger than 10%/25%.
        drift("short_1_to_4", 1.0, 4.0), // +3.01 ms: under the 5 ms floor
        drift("short_1_to_7", 1.0, 7.0), // +5.99 ms
        drift("short_1_to_20", 1.0, 20.0), // +18.97 ms
        // 30 ms Pairs: the 25% red limit (7.3 ms) is under the 15 ms floor.
        drift("mid_30_to_40", 30.0, 40.0), // +9.67 ms: yellow, not red
        drift("mid_30_to_50", 30.0, 50.0), // +19.40 ms
        // Long Pairs: the percentages (19.5 ms, 48.8 ms) are over the floors.
        drift("long_steady", 200.0, 200.0),
        // Four buckets up (+8.2%, 215.063 against a limit of 218.554): under
        // 10%. Six buckets up (+12.6%, 223.752 > 218.554): clearly over.
        drift("long_200_to_215", 200.0, 215.0),
        drift("long_200_to_225", 200.0, 225.0),
        drift("long_200_to_240", 200.0, 240.0), // +21%: yellow, not red
        drift("long_200_to_260", 200.0, 260.0), // +33%
    ])
    .await;
    let m = mesh.matrix().await;

    assert_shows(&m, "ams", "short_1_to_4", "healthy", "");
    assert_shows(&m, "ams", "short_1_to_7", "degraded", "yellow");
    assert_shows(&m, "ams", "short_1_to_20", "degraded", "red");
    assert_shows(&m, "ams", "mid_30_to_40", "degraded", "yellow");
    assert_shows(&m, "ams", "mid_30_to_50", "degraded", "red");
    assert_shows(&m, "ams", "long_steady", "healthy", "");
    assert_shows(&m, "ams", "long_200_to_215", "healthy", "");
    assert_shows(&m, "ams", "long_200_to_225", "degraded", "yellow");
    assert_shows(&m, "ams", "long_200_to_240", "degraded", "yellow");
    assert_shows(&m, "ams", "long_200_to_260", "degraded", "red");

    // The raw p50 is still reported, next to the Baseline.
    let c = cell(&m, "ams", "short_1_to_4");
    assert_eq!(
        (c["p50_ms"].as_f64(), c["baseline_ms"].as_f64()),
        (Some(4.017), Some(1.004))
    );
    let c = cell(&m, "ams", "long_200_to_260");
    assert_eq!(
        (c["p50_ms"].as_f64(), c["baseline_ms"].as_f64()),
        (Some(262.161), Some(198.685))
    );
}

/// `answered` Pings at 20 ms and `lost` unanswered, after an hour at 20 ms.
fn lossy(dst: &'static str, answered_n: usize, lost: u32) -> Story {
    Story {
        dst,
        history: vec![(-3600, answered(dst, &times(10, 20.0)))],
        now: with_lost(answered(dst, &times(answered_n, 20.0)), lost),
    }
}

#[tokio::test]
async fn loss_over_half_a_percent_is_yellow_and_over_two_percent_is_red() {
    let (mesh, _) = ams_to(vec![
        lossy("lost_5_of_1000", 995, 5),   // 0.5%: not over 0.5%
        lossy("lost_6_of_1000", 994, 6),   // 0.6%
        lossy("lost_20_of_1000", 980, 20), // 2.0%: not over 2%
        lossy("lost_21_of_1000", 979, 21), // 2.1%
    ])
    .await;
    let m = mesh.matrix().await;

    assert_shows(&m, "ams", "lost_5_of_1000", "healthy", "");
    assert_shows(&m, "ams", "lost_6_of_1000", "degraded", "yellow");
    assert_shows(&m, "ams", "lost_20_of_1000", "degraded", "yellow");
    assert_shows(&m, "ams", "lost_21_of_1000", "degraded", "red");
    let c = cell(&m, "ams", "lost_21_of_1000");
    assert_eq!(
        (c["sent"].as_u64(), c["answered"].as_u64()),
        (Some(1000), Some(979))
    );
    assert_eq!(c["p50_ms"], 19.978, "latency unchanged: {c}");
}

#[tokio::test]
async fn a_pair_with_no_history_is_made_degraded_only_by_loss() {
    let new = |dst: &'static str, ms: f64, answered_n: usize, lost: u32| Story {
        dst,
        history: vec![],
        now: with_lost(answered(dst, &times(answered_n, ms)), lost),
    };
    let (mesh, _) = ams_to(vec![
        new("new_fast", 1.0, 100, 0),
        new("new_slow", 500.0, 100, 0),
        new("new_slow_lossy", 500.0, 99, 1), // 1%
        new("new_very_lossy", 1.0, 97, 3),   // 3%
    ])
    .await;
    let m = mesh.matrix().await;

    for dst in ["new_fast", "new_slow", "new_slow_lossy", "new_very_lossy"] {
        assert!(cell(&m, "ams", dst)["baseline_ms"].is_null(), "ams->{dst}");
    }
    assert_shows(&m, "ams", "new_fast", "healthy", "");
    assert_shows(&m, "ams", "new_slow", "healthy", "");
    assert_shows(&m, "ams", "new_slow_lossy", "degraded", "yellow");
    assert_shows(&m, "ams", "new_very_lossy", "degraded", "red");
}

#[tokio::test]
async fn thresholds_come_from_the_config_file() {
    let (mesh, _) = ams_to(vec![
        drift("short_1_to_4", 1.0, 4.0),
        drift("long_200_to_240", 200.0, 240.0),
        lossy("lost_10_of_1000", 990, 10),
        Story {
            dst: "drift_since_3_days",
            history: vec![(-3 * DAY, answered("drift_since_3_days", &times(10, 20.0)))],
            now: answered("drift_since_3_days", &times(10, 40.0)),
        },
    ])
    .await;
    let m = mesh.matrix().await;
    assert_shows(&m, "ams", "short_1_to_4", "healthy", "");
    assert_shows(&m, "ams", "long_200_to_240", "degraded", "yellow");
    assert_shows(&m, "ams", "lost_10_of_1000", "degraded", "yellow");
    // 39.953 > 19.978 + 15.
    assert_shows(&m, "ams", "drift_since_3_days", "degraded", "red");

    // Same data, edited config, same build.
    let mesh = mesh
        .restart_with_toml(
            "[thresholds]\n\
             baseline_days = 2\n\
             yellow_latency_pct = 23.0\n\
             yellow_latency_floor_ms = 2.0\n\
             red_loss_pct = 0.9\n",
        )
        .await;
    let m = mesh.matrix().await;
    // 4.017 > 1.004 + 2; not > 1.004 + 15 (red floor unchanged).
    assert_shows(&m, "ams", "short_1_to_4", "degraded", "yellow");
    // 242.196 is not > 198.685 * 1.23 = 244.383.
    assert_shows(&m, "ams", "long_200_to_240", "healthy", "");
    // 1% > 0.9%.
    assert_shows(&m, "ams", "lost_10_of_1000", "degraded", "red");
    // Its only history is 3 days old, outside a 2-day Baseline: loss only.
    assert!(cell(&m, "ams", "drift_since_3_days")["baseline_ms"].is_null());
    assert_shows(&m, "ams", "drift_since_3_days", "healthy", "");
}

#[tokio::test]
async fn states_are_checked_in_order_stale_unreachable_degraded_healthy() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra", "sjc"], ManualClock::at(shown_from(w))).await;
    // An hour ago every Pair ran at 20 ms.
    let past = |src: &str, dsts: [&str; 2]| {
        window(
            src,
            w - 3600,
            dsts.iter().map(|d| answered(d, &times(10, 20.0))).collect(),
        )
    };
    mesh.transport.serve(
        "ams",
        export_stream(
            &[
                past("ams", ["fra", "sjc"]),
                // fra: nothing answered, which is also 100% loss and no p50.
                // sjc: 50 ms and 3% loss.
                window(
                    "ams",
                    w,
                    vec![
                        unanswered("fra", 60),
                        with_lost(answered("sjc", &times(97, 50.0)), 3),
                    ],
                ),
            ],
            "a1",
        ),
    );
    // sjc delivered its history, but not the current Window.
    mesh.transport
        .serve("sjc", export_stream(&[past("sjc", ["ams", "fra"])], "s1"));
    mesh.transport.serve(
        "fra",
        export_stream(
            &[
                past("fra", ["ams", "sjc"]),
                window(
                    "fra",
                    w,
                    vec![
                        answered("ams", &times(10, 20.0)),
                        answered("sjc", &times(10, 20.0)),
                    ],
                ),
            ],
            "f1",
        ),
    );
    mesh.collect().await;
    let m = mesh.matrix().await;

    assert_shows(&m, "sjc", "ams", "stale", "");
    assert_shows(&m, "sjc", "fra", "stale", "");
    assert_shows(&m, "ams", "fra", "unreachable", "");
    assert_shows(&m, "ams", "sjc", "degraded", "red");
    assert_shows(&m, "fra", "ams", "healthy", "");
    assert_shows(&m, "fra", "sjc", "healthy", "");
}

#[tokio::test]
async fn the_html_matrix_spells_out_degraded_and_its_level_with_the_p50() {
    let (mesh, _) = ams_to(vec![
        drift("steady", 20.0, 20.0),
        drift("yellow", 30.0, 40.0),
        drift("red", 30.0, 50.0),
    ])
    .await;
    let json = mesh.matrix().await;
    let (html, _) = mesh.get_text("/").await;
    let page = Html::parse_document(&html);
    let sel = |css: &str| Selector::parse(css).unwrap();

    for (dst, state, level, label) in [
        ("steady", "healthy", None, "Healthy"),
        ("yellow", "degraded", Some("yellow"), "Degraded (yellow)"),
        ("red", "degraded", Some("red"), "Degraded (red)"),
    ] {
        let td = page
            .select(&sel(&format!(r#"td[data-src="ams"][data-dst="{dst}"]"#)))
            .next()
            .unwrap_or_else(|| panic!("no HTML cell ams->{dst}"));
        assert_eq!(td.value().attr("data-state"), Some(state), "ams->{dst}");
        assert_eq!(td.value().attr("data-level"), level, "ams->{dst}");
        let text = |css: &str| {
            td.select(&sel(css))
                .next()
                .map(|e| e.text().collect::<String>())
                .unwrap_or_default()
        };
        // The level is spelled out, not only coloured.
        assert_eq!(text(".state"), label, "ams->{dst}");
        let p50: f64 = text(".p50").parse().unwrap();
        let want = cell(&json, "ams", dst)["p50_ms"].as_f64().unwrap();
        assert!((p50 - want).abs() <= 0.05, "ams->{dst}: {p50} vs {want}");
    }
    // The legend explains both levels.
    let legend: String = page
        .select(&sel(".legend"))
        .next()
        .unwrap()
        .text()
        .collect();
    assert!(
        legend.contains("Degraded (yellow)") && legend.contains("Degraded (red)"),
        "{legend}"
    );
}

/// Baselines are kept per Pair, family and protocol: ICMP's history does not
/// colour the TCP view and vice versa.
#[tokio::test]
async fn tcp_and_icmp_have_independent_baselines() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let icmp = |p: PairWindow| p.with(Family::Ipv4, Protocol::Icmp);
    let windows = [
        // An hour ago: ICMP ran at 50 ms, TCP at 20 ms.
        window(
            "ams",
            w - 3600,
            vec![
                icmp(answered("fra", &times(10, 50.0))),
                answered("fra", &times(10, 20.0)),
            ],
        ),
        // Now: TCP 27 ms (+7 ms on its own Baseline), ICMP 52 ms (+2 ms).
        window(
            "ams",
            w,
            vec![
                icmp(answered("fra", &times(10, 52.0))),
                answered("fra", &times(10, 27.0)),
            ],
        ),
    ];
    mesh.transport.serve("ams", export_stream(&windows, "a1"));
    mesh.collect().await;

    let tcp = mesh.get_json("/api/matrix?protocol=tcp").await;
    let icmp = mesh.get_json("/api/matrix?protocol=icmp").await;
    // Hand-worked: 20 ms -> 19.978, 27 ms -> 26.887, 50 ms -> 49.677,
    // 52 ms -> 51.684. TCP: 26.887 > 19.978 + max(10%, 5 ms) = 24.978, so
    // yellow. ICMP: 51.684 is not > 49.677 + 5 = 54.677, so Healthy. Judged
    // against the other protocol's Baseline both would come out otherwise
    // (ICMP 51.684 vs 19.978 is red; TCP 26.887 vs 49.677 is Healthy).
    let t = cell(&tcp, "ams", "fra");
    let i = cell(&icmp, "ams", "fra");
    assert_eq!(t["baseline_ms"], 19.978);
    assert_eq!(i["baseline_ms"], 49.677);
    assert_eq!(t["p50_ms"], 26.887);
    assert_eq!(i["p50_ms"], 51.684);
    assert_eq!(shown(t), ("degraded".into(), "yellow".into()), "{t}");
    assert_eq!(shown(i), ("healthy".into(), "".into()), "{i}");
}

/// Issue #68 (ADR-0020): Problems classify a red Pair with the red loss and
/// latency limits and a yellow Pair with the yellow limits, so red latency
/// with only yellow-band loss is latency_drift, red loss with only
/// yellow-band latency is loss, and both red is loss_and_latency_drift.
#[tokio::test]
async fn problems_classify_red_pairs_with_red_limits_and_yellow_with_yellow() {
    let story = |dst: &'static str, answered_n: usize, ms: f64, lost: u32| Story {
        dst,
        history: vec![(-3600, answered(dst, &times(10, 20.0)))],
        now: with_lost(answered(dst, &times(answered_n, ms)), lost),
    };
    let (mesh, _) = ams_to(vec![
        // 60 ms is red latency; 1 of 60 = 1.67% is yellow-band loss.
        story("latency_with_yellow_loss", 59, 60.0, 1),
        // 26 ms is yellow-band latency (limit 24.978, red limit 34.978);
        // 2 of 60 = 3.33% is red loss.
        story("loss_with_yellow_latency", 58, 26.0, 2),
        // Both over red.
        story("both_red", 58, 60.0, 2),
        // Yellow latency only.
        story("yellow_latency", 60, 26.0, 0),
        // Yellow loss only (1 of 61 = 1.64%).
        story("yellow_loss", 60, 20.0, 1),
    ])
    .await;
    let problems = mesh
        .get_json("/api/problems?family=ipv4&protocol=tcp")
        .await;
    let cause = |dst: &str| -> String {
        problems["problems"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|p| p["pairs"].as_array().unwrap())
            .find(|q| q["source"] == "ams" && q["destination"] == dst)
            .unwrap_or_else(|| panic!("no ams>{dst} in {problems:#?}"))["cause"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(cause("latency_with_yellow_loss"), "latency_drift");
    assert_eq!(cause("loss_with_yellow_latency"), "loss");
    assert_eq!(cause("both_red"), "loss_and_latency_drift");
    assert_eq!(cause("yellow_latency"), "latency_drift");
    assert_eq!(cause("yellow_loss"), "loss");
}
