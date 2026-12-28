//! Seam 2: Clock-suspect and absolute one-way delay (ticket 30, ADR-0015).
//!
//! The Agent exports each Probe's clock offset per Window; the Controller
//! corrects a STAMP Pair's forward and reverse delays by the difference of
//! the two Probes' offsets, flags a Probe over the configured offset
//! threshold as Clock-suspect on its row and column, and withholds the
//! absolute figures (with the reason) wherever the clocks cannot justify
//! them. Observed over HTTP and JSON only.

mod support;

use pingmesh_export::{
    Family, LossDirection, LostCause, LostPing, PairWindow, ProbeHealth, Protocol, Window,
};
use scraper::{Html, Selector};
use serde_json::{Value, json};
use support::*;

fn sel(css: &str) -> Selector {
    Selector::parse(css).unwrap()
}

fn text(e: scraper::ElementRef) -> String {
    e.text()
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The Window with health readings: CPU steal, a quiet load, and the given
/// clock offset (`None`: not synchronised).
fn with_health(w: Window, steal_pct: f64, clock_offset_ms: Option<f64>) -> Window {
    let mut w = w;
    w.health = Some(ProbeHealth {
        steal_pct: Some(steal_pct),
        load1: Some(0.2),
        clock_offset_ms,
    });
    w
}

fn stamp(p: PairWindow) -> PairWindow {
    p.with(Family::Ipv4, Protocol::Stamp)
}

fn delays(ms: &[f64]) -> Vec<(u32, u32)> {
    pingmesh_export::sparse_from_rtts(ms.iter().map(|ms| (ms * 1000.0).round() as u64))
}

/// STAMP Pings to `dst` read as `forward_ms` and `reverse_ms` one way (the
/// round trip is their sum). The values are the raw readings stored by the
/// source Probe, before the Controller corrects for the clocks.
fn stamp_pair(dst: &str, n: usize, forward_ms: f64, reverse_ms: f64) -> PairWindow {
    let mut pair = stamp(answered(dst, &times(n, forward_ms + reverse_ms)));
    pair.forward_histogram = delays(&times(n, forward_ms));
    pair.reverse_histogram = delays(&times(n, reverse_ms));
    pair
}

fn p50_of(ms: f64) -> f64 {
    pingmesh_controller::matrix::p50_ms(&pingmesh_export::dense_from_sparse(&delays(&[ms])))
        .unwrap()
}

fn round_us(ms: f64) -> f64 {
    (ms * 1000.0).round() / 1000.0
}

/// What the Controller's correction should produce from raw bucket medians
/// and the two Probes' reported offsets (ADR-0015): D = far - near.
fn corrected(raw_forward: f64, raw_reverse: f64, src: f64, dst: f64) -> (f64, f64) {
    let drift = dst - src;
    (
        round_us(p50_of(raw_forward) - drift),
        round_us(p50_of(raw_reverse) + drift),
    )
}

fn number(v: &Value) -> f64 {
    v.as_f64()
        .unwrap_or_else(|| panic!("expected a number, got {v}"))
}

fn assert_ms_close(actual: &Value, expected: f64, what: &str) {
    let got = number(actual);
    assert!(
        (got - expected).abs() < 0.002,
        "{what}: got {got} ms, expected {expected} ms"
    );
}

fn clock_flagged(matrix: &Value) -> Vec<String> {
    matrix["clock_suspect"]
        .as_array()
        .unwrap_or_else(|| panic!("no clock_suspect list in {matrix}"))
        .iter()
        .map(|f| f["probe"].as_str().unwrap().to_string())
        .collect()
}

fn stamp_windows<'a>(pair: &'a Value, direction: &str) -> &'a [Value] {
    let stamp = pair[direction]["protocols"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["protocol"] == "stamp")
        .unwrap_or_else(|| panic!("no STAMP history for {direction}"));
    stamp["windows"].as_array().unwrap()
}

/// The last (shown) Window's absolute one-way reading in `direction`.
fn absolute_last<'a>(pair: &'a Value, direction: &str) -> &'a Value {
    &stamp_windows(pair, direction).last().unwrap()["one_way_absolute"]
}

fn assert_withheld(abs: &Value, reason: &str, context: &str) {
    assert_eq!(abs["withheld"], reason, "{context}: {abs}");
    assert!(
        abs.get("forward_ms").is_none() && abs.get("reverse_ms").is_none(),
        "{context}: absolute values leaked: {abs}"
    );
}

fn assert_published(abs: &Value, src: f64, dst: f64, raw_f: f64, raw_r: f64, context: &str) {
    assert!(abs.get("withheld").is_none(), "{context}: {abs}");
    let (want_f, want_r) = corrected(raw_f, raw_r, src, dst);
    assert_ms_close(&abs["forward_ms"], want_f, &format!("{context} forward"));
    assert_ms_close(&abs["reverse_ms"], want_r, &format!("{context} reverse"));
    let sum = number(&abs["forward_ms"]) + number(&abs["reverse_ms"]);
    assert!(
        (sum - (p50_of(raw_f) + p50_of(raw_r))).abs() < 0.01,
        "{context}: corrected directions must sum to the raw corrected RTT sum {sum} vs {}",
        p50_of(raw_f) + p50_of(raw_r)
    );
}

async fn long_mesh(offsets: [(&str, Option<f64>); 3], w: i64) -> TestController {
    let mesh = TestController::start(&["ams", "fra", "sjc"], ManualClock::at(shown_from(w))).await;
    let metros = ["ams", "fra", "sjc"];
    for (metro, offset) in offsets {
        let mut pairs = Vec::new();
        for dst in metros.iter().filter(|dst| **dst != metro) {
            pairs.push(answered(dst, &times(4, 20.0)));
            pairs.push(stamp_pair(dst, 10, 230.0, 230.0));
        }
        let window = with_health(window(metro, w, pairs), 0.0, offset);
        mesh.transport.serve(metro, export_stream(&[window], "c1"));
    }
    mesh.collect().await;
    mesh
}

#[tokio::test]
async fn a_clock_suspect_probe_is_flagged_on_its_row_and_column_and_its_pairs_withhold_absolute_delay()
 {
    let w = recent_window_start();
    // ams is 12 ms off its time source (over the default 5 ms threshold);
    // fra (1 ms) and sjc (2 ms) are well inside it.
    let mesh = long_mesh(
        [("ams", Some(12.0)), ("fra", Some(1.0)), ("sjc", Some(2.0))],
        w,
    )
    .await;

    let m = mesh.get_json("/api/matrix?protocol=stamp").await;
    assert_eq!(
        m["clock_suspect"],
        json!([{ "probe": "ams", "clock_offset_ms": 12.0 }])
    );
    assert_eq!(clock_flagged(&m), ["ams"]);
    // It is a Probe property, shown on every protocol's Matrix, not a STAMP
    // cell state.
    assert_eq!(
        mesh.get_json("/api/matrix").await["clock_suspect"],
        m["clock_suspect"]
    );

    // Both Pairs touching ams withhold both directions with the reason.
    for (src, dst) in [("ams", "fra"), ("fra", "ams")] {
        let pair = mesh
            .get_json(&format!("/api/pair?src={src}&dst={dst}&protocol=stamp"))
            .await;
        for direction in ["forward", "reverse"] {
            assert_withheld(
                absolute_last(&pair, direction),
                "clock_suspect",
                &format!("{src}->{dst} {direction}"),
            );
        }
    }
    let pair = mesh
        .get_json("/api/pair?src=ams&dst=fra&protocol=stamp")
        .await;
    // Pair health says which end is Clock-suspect, and the threshold in force.
    assert_eq!(pair["health"]["source"]["clock_suspect"], true);
    assert_eq!(pair["health"]["source"]["clock_threshold_ms"], 5.0);
    assert_eq!(pair["health"]["destination"]["clock_suspect"], false);

    // A Pair between the two Probes inside the threshold publishes both
    // corrected directions and no withholding reason: fra 1 ms, sjc 2 ms,
    // so D = +1 ms, raw 230/230 -> forward 228-ish, reverse 230-ish. The
    // reverse side of the page is the other Pair, with the offsets swapped.
    let clean = mesh
        .get_json("/api/pair?src=fra&dst=sjc&protocol=stamp")
        .await;
    assert_published(
        absolute_last(&clean, "forward"),
        1.0,
        2.0,
        230.0,
        230.0,
        "fra->sjc forward",
    );
    assert_published(
        absolute_last(&clean, "reverse"),
        2.0,
        1.0,
        230.0,
        230.0,
        "fra->sjc reverse (sjc->fra)",
    );
    // The reverse Pair page uses its own source Probe's offsets (2 and 1)
    // and its own Window histograms: the sign of D flips.
    let reverse = mesh
        .get_json("/api/pair?src=sjc&dst=fra&protocol=stamp")
        .await;
    assert_published(
        absolute_last(&reverse, "forward"),
        2.0,
        1.0,
        230.0,
        230.0,
        "sjc->fra forward",
    );
    assert_published(
        absolute_last(&reverse, "reverse"),
        1.0,
        2.0,
        230.0,
        230.0,
        "sjc->fra reverse (fra->sjc)",
    );
    // TCP points stay exactly as they were: no one_way_absolute key at all.
    let tcp = clean["forward"]["protocols"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["protocol"] == "tcp")
        .expect("a TCP history");
    assert!(
        tcp["windows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p.get("one_way_absolute").is_none()),
        "TCP points gained a one-way key: {tcp}"
    );
    // STAMP Windows without direction readings (all the earlier ones) also
    // leave the key out.
    let stamp_before = stamp_windows(&clean, "forward");
    assert!(stamp_before[0].get("one_way_absolute").is_none());

    // Matrix HTML: icon and words on ams's row and column only, plus legend.
    let (html, _) = mesh.get_text("/?protocol=stamp").await;
    let page = Html::parse_document(&html);
    for header in [
        r#"th[scope="row"][data-src="ams"]"#.to_string(),
        r#"th[scope="col"][data-dst="ams"]"#.to_string(),
    ] {
        let th = page
            .select(&sel(&header))
            .next()
            .unwrap_or_else(|| panic!("no {header}"));
        let flag = th
            .select(&sel(".clock-suspect"))
            .next()
            .unwrap_or_else(|| panic!("{header} has no Clock-suspect flag"));
        assert!(text(flag).contains("Clock-suspect"), "{}", text(flag));
        assert!(
            flag.value().attr("title").unwrap().contains("clock offset"),
            "{:?}",
            flag.value().attr("title")
        );
    }
    for probe in ["fra", "sjc"] {
        for header in [
            format!(r#"th[scope="row"][data-src="{probe}"]"#),
            format!(r#"th[scope="col"][data-dst="{probe}"]"#),
        ] {
            let th = page.select(&sel(&header)).next().unwrap();
            assert!(
                th.select(&sel(".clock-suspect")).next().is_none(),
                "{header} is not Clock-suspect"
            );
        }
    }
    assert_eq!(
        page.select(&sel(".clock-suspect-legend")).count(),
        1,
        "one legend entry explaining Clock-suspect"
    );

    // Pair HTML: the health heading flags ams, and the withheld figure says
    // why in words and still shows the change chart and note.
    let (html, _) = mesh.get_text("/pair?src=ams&dst=fra&protocol=stamp").await;
    let page = Html::parse_document(&html);
    let source = page
        .select(&sel(r#"aside section.health[data-role="source"]"#))
        .next()
        .unwrap();
    assert!(source.select(&sel(".clock-suspect")).next().is_some());
    let destination = page
        .select(&sel(r#"aside section.health[data-role="destination"]"#))
        .next()
        .unwrap();
    assert!(destination.select(&sel(".clock-suspect")).next().is_none());
    let figure = page
        .select(&sel(
            r#"section.dir[data-direction="forward"] figure.one-way"#,
        ))
        .next()
        .expect("one-way figure for the forward direction");
    let withheld = figure
        .select(&sel(".one-way-withheld"))
        .next()
        .expect("withheld explanation");
    assert_eq!(
        withheld.value().attr("data-withheld"),
        Some("clock_suspect")
    );
    let why = text(withheld);
    assert!(why.contains("withheld"), "{why}");
    assert!(why.contains("Clock-suspect"), "{why}");
    let lower = why.to_lowercase();
    assert!(
        lower.contains("round-trip") && lower.contains("loss"),
        "{why}"
    );
    assert!(figure.select(&sel(".one-way-note")).next().is_some());
    assert_eq!(
        figure
            .select(&sel(r#"[data-reading="one-way-forward"]"#))
            .count(),
        0
    );
    assert_eq!(
        figure
            .select(&sel(r#"[data-reading="one-way-reverse"]"#))
            .count(),
        0
    );

    // A clean Pair's HTML prints the corrected figures in the figure.
    let (html, _) = mesh.get_text("/pair?src=fra&dst=sjc&protocol=stamp").await;
    let page = Html::parse_document(&html);
    let figure = page
        .select(&sel(
            r#"section.dir[data-direction="forward"] figure.one-way"#,
        ))
        .next()
        .expect("one-way figure for the clean forward direction");
    let forward_text = text(
        figure
            .select(&sel(r#"[data-reading="one-way-forward"]"#))
            .next()
            .expect("published forward figure"),
    );
    assert!(forward_text.ends_with(" ms"), "{forward_text}");
    let reverse_text = text(
        figure
            .select(&sel(r#"[data-reading="one-way-reverse"]"#))
            .next()
            .expect("published reverse figure"),
    );
    assert!(reverse_text.ends_with(" ms"), "{reverse_text}");
    assert_eq!(figure.select(&sel(".one-way-withheld")).count(), 0);
}

#[tokio::test]
async fn the_clock_threshold_is_configurable_and_boundaries_are_inclusive() {
    let w = recent_window_start();
    // ams 12 (over), fra exactly 5.0 (not over), sjc 0 (inside).
    let mesh = long_mesh(
        [("ams", Some(12.0)), ("fra", Some(5.0)), ("sjc", Some(0.0))],
        w,
    )
    .await;
    assert_eq!(clock_flagged(&mesh.matrix().await), ["ams"]);
    let fra_sjc = mesh
        .get_json("/api/pair?src=fra&dst=sjc&protocol=stamp")
        .await;
    assert_published(
        absolute_last(&fra_sjc, "forward"),
        5.0,
        0.0,
        230.0,
        230.0,
        "default threshold fra->sjc forward",
    );
    assert_published(
        absolute_last(&fra_sjc, "reverse"),
        0.0,
        5.0,
        230.0,
        230.0,
        "default threshold fra->sjc reverse",
    );

    // Loosened above ams's offset: it is no longer suspect, its Pairs
    // publish, and the stored data is unchanged.
    let mesh = mesh
        .restart_with_toml("[thresholds]\nclock_suspect_offset_ms = 20.0\nclock_error_ms = 0.0\n")
        .await;
    assert_eq!(clock_flagged(&mesh.matrix().await), Vec::<String>::new());
    let ams_fra = mesh
        .get_json("/api/pair?src=ams&dst=fra&protocol=stamp")
        .await;
    assert_published(
        absolute_last(&ams_fra, "forward"),
        12.0,
        5.0,
        230.0,
        230.0,
        "loosened ams->fra forward",
    );
    assert_published(
        absolute_last(&ams_fra, "reverse"),
        5.0,
        12.0,
        230.0,
        230.0,
        "loosened ams->fra reverse",
    );

    // Loosened far enough and with no residual doubt: publish everywhere.
    let mesh = mesh
        .restart_with_toml(
            "[thresholds]\nclock_suspect_offset_ms = 1000000000.0\nclock_error_ms = 0.0\n",
        )
        .await;
    assert_eq!(clock_flagged(&mesh.matrix().await), Vec::<String>::new());
    let ams_fra = mesh
        .get_json("/api/pair?src=ams&dst=fra&protocol=stamp")
        .await;
    assert!(absolute_last(&ams_fra, "forward").get("withheld").is_none());

    // A zero threshold flags every nonzero offset, so in a deployed Mesh
    // every Pair touching a drifting clock withholds.
    let mesh = mesh
        .restart_with_toml("[thresholds]\nclock_suspect_offset_ms = 0.0\n")
        .await;
    assert_eq!(clock_flagged(&mesh.matrix().await), ["ams", "fra"]);
    let fra_sjc = mesh
        .get_json("/api/pair?src=fra&dst=sjc&protocol=stamp")
        .await;
    for direction in ["forward", "reverse"] {
        assert_withheld(
            absolute_last(&fra_sjc, direction),
            "clock_suspect",
            &format!("zero threshold fra->sjc {direction}"),
        );
    }
}

#[tokio::test]
async fn clock_suspect_and_the_clock_offsets_are_per_window() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    // The earlier Window has ams 12 ms off; the shown Window is clean (2 ms),
    // with fra 1 ms in both. Raw readings are the same in both Windows.
    let ams_windows = vec![
        with_health(
            window("ams", w - 60, vec![stamp_pair("fra", 10, 230.0, 230.0)]),
            0.0,
            Some(12.0),
        ),
        with_health(
            window("ams", w, vec![stamp_pair("fra", 10, 230.0, 230.0)]),
            0.0,
            Some(2.0),
        ),
    ];
    let fra_windows = vec![
        with_health(
            window("fra", w - 60, vec![stamp_pair("ams", 10, 230.0, 230.0)]),
            0.0,
            Some(1.0),
        ),
        with_health(
            window("fra", w, vec![stamp_pair("ams", 10, 230.0, 230.0)]),
            0.0,
            Some(1.0),
        ),
    ];
    mesh.transport
        .serve("ams", export_stream(&ams_windows, "a1"));
    mesh.transport
        .serve("fra", export_stream(&fra_windows, "f1"));
    mesh.collect().await;

    let pair = mesh
        .get_json("/api/pair?src=ams&dst=fra&protocol=stamp")
        .await;
    let windows = stamp_windows(&pair, "forward");
    let shown = windows.last().unwrap();
    let earlier = &windows[windows.len() - 2];
    assert_eq!(earlier["window_start"], w - 60);
    assert_withheld(
        &earlier["one_way_absolute"],
        "clock_suspect",
        "earlier suspect Window",
    );
    assert_published(
        &shown["one_way_absolute"],
        2.0,
        1.0,
        230.0,
        230.0,
        "shown clean Window",
    );

    // The Matrix flags it only in the Window where the offset was over.
    assert_eq!(clock_flagged(&mesh.matrix().await), Vec::<String>::new());
    let past = mesh
        .get_json(&format!("/api/matrix?window={}&protocol=stamp", w - 60))
        .await;
    assert_eq!(
        past["clock_suspect"],
        json!([{ "probe": "ams", "clock_offset_ms": 12.0 }])
    );
    // The Pair page for the past Window says why that Window is withheld.
    let (html, _) = mesh
        .get_text(&format!(
            "/pair?src=ams&dst=fra&protocol=stamp&window={}",
            w - 60
        ))
        .await;
    let page = Html::parse_document(&html);
    let withheld = page
        .select(&sel(
            r#"section.dir[data-direction="forward"] figure.one-way .one-way-withheld"#,
        ))
        .next()
        .expect("withheld explanation in the past Window");
    assert_eq!(
        withheld.value().attr("data-withheld"),
        Some("clock_suspect")
    );
}

#[tokio::test]
async fn a_missing_clock_offset_withholds_as_unknown_without_flagging_the_probe() {
    let w = recent_window_start();
    let metros = ["ams", "fra", "sjc"];
    let mesh = TestController::start(&metros, ManualClock::at(shown_from(w))).await;
    for metro in metros {
        let pairs: Vec<PairWindow> = metros
            .iter()
            .filter(|dst| **dst != metro)
            .map(|dst| stamp_pair(dst, 10, 230.0, 230.0))
            .collect();
        let window = match metro {
            "ams" => with_health(window(metro, w, pairs), 0.0, Some(0.0)),
            // fra was not synchronised: a health row with a null offset.
            "fra" => with_health(window(metro, w, pairs), 0.0, None),
            // sjc sent no health at all (an older Agent).
            _ => window(metro, w, pairs),
        };
        mesh.transport.serve(metro, export_stream(&[window], "c1"));
    }
    mesh.collect().await;

    assert_eq!(clock_flagged(&mesh.matrix().await), Vec::<String>::new());
    for (src, dst) in [("ams", "fra"), ("ams", "sjc")] {
        let pair = mesh
            .get_json(&format!("/api/pair?src={src}&dst={dst}&protocol=stamp"))
            .await;
        for direction in ["forward", "reverse"] {
            assert_withheld(
                absolute_last(&pair, direction),
                "clock_offset_unknown",
                &format!("{src}->{dst} {direction}"),
            );
        }
        assert_eq!(pair["health"]["destination"]["clock_suspect"], false);
    }
    let pair = mesh
        .get_json("/api/pair?src=ams&dst=fra&protocol=stamp")
        .await;
    assert_eq!(
        pair["health"]["destination"]["now"]["clock_offset_ms"],
        Value::Null
    );

    let (html, _) = mesh.get_text("/pair?src=ams&dst=fra&protocol=stamp").await;
    let page = Html::parse_document(&html);
    let withheld = page
        .select(&sel(
            r#"section.dir[data-direction="forward"] figure.one-way .one-way-withheld"#,
        ))
        .next()
        .expect("withheld explanation");
    assert_eq!(
        withheld.value().attr("data-withheld"),
        Some("clock_offset_unknown")
    );
    let why = text(withheld);
    assert!(why.contains("clock offset"), "{why}");
    assert!(why.to_lowercase().contains("synchronised"), "{why}");
    assert!(
        page.select(&sel(r#"[data-reading="one-way-forward"]"#))
            .next()
            .is_none()
    );
}

#[tokio::test]
async fn a_short_path_is_withheld_when_clock_error_swamps_it_and_the_config_can_override_the_gate()
{
    let w = recent_window_start();
    let metros = ["ams", "fra", "sjc"];
    let mesh = TestController::start(&metros, ManualClock::at(shown_from(w))).await;
    for metro in metros {
        let pairs = match metro {
            // ams -> fra is a 2 ms each-way path; ams -> sjc is 230 ms.
            "ams" => vec![
                stamp_pair("fra", 10, 2.0, 2.0),
                stamp_pair("sjc", 10, 230.0, 230.0),
            ],
            "fra" => vec![stamp_pair("ams", 10, 2.0, 2.0)],
            _ => vec![stamp_pair("ams", 10, 230.0, 230.0)],
        };
        let window = with_health(window(metro, w, pairs), 0.0, Some(0.0));
        mesh.transport.serve(metro, export_stream(&[window], "c1"));
    }
    mesh.collect().await;

    // Both Probes are well inside the offset threshold; the 2 ms path is
    // nevertheless swamped by the default 2 ms combined error (over 10%).
    let short = mesh
        .get_json("/api/pair?src=ams&dst=fra&protocol=stamp")
        .await;
    for direction in ["forward", "reverse"] {
        assert_withheld(
            absolute_last(&short, direction),
            "clock_error_too_large",
            &format!("short {direction}"),
        );
    }
    // RTT and state are untouched by withholding the absolute figure.
    assert_eq!(short["forward"]["cell"]["state"], "healthy");
    assert_close(&short["forward"]["cell"]["p50_ms"], 4.0, 3.0);

    // The 230 ms path publishes both directions.
    let long = mesh
        .get_json("/api/pair?src=ams&dst=sjc&protocol=stamp")
        .await;
    for direction in ["forward", "reverse"] {
        assert_published(
            absolute_last(&long, direction),
            0.0,
            0.0,
            230.0,
            230.0,
            &format!("long {direction}"),
        );
    }

    let (html, _) = mesh.get_text("/pair?src=ams&dst=fra&protocol=stamp").await;
    let page = Html::parse_document(&html);
    let withheld = page
        .select(&sel(
            r#"section.dir[data-direction="forward"] figure.one-way .one-way-withheld"#,
        ))
        .next()
        .expect("withheld explanation for the short path");
    assert_eq!(
        withheld.value().attr("data-withheld"),
        Some("clock_error_too_large")
    );
    let why = text(withheld);
    assert!(why.contains("clock error"), "{why}");
    assert!(why.contains("Round-trip"), "{why}");
    assert!(
        page.select(&sel(r#"[data-reading="one-way-forward"]"#))
            .next()
            .is_none()
    );
    // The long Pair on the same Controller does show its corrected figures.
    let (html, _) = mesh.get_text("/pair?src=ams&dst=sjc&protocol=stamp").await;
    let page = Html::parse_document(&html);
    assert!(
        page.select(&sel(r#"[data-reading="one-way-forward"]"#))
            .next()
            .is_some()
    );

    // Publish everywhere: no residual error means even the 2 ms path
    // publishes (its offsets are zero and its corrected delays positive).
    let mesh = mesh
        .restart_with_toml("[thresholds]\nclock_error_ms = 0.0\n")
        .await;
    let short = mesh
        .get_json("/api/pair?src=ams&dst=fra&protocol=stamp")
        .await;
    for direction in ["forward", "reverse"] {
        assert_published(
            absolute_last(&short, direction),
            0.0,
            0.0,
            2.0,
            2.0,
            &format!("loosened short {direction}"),
        );
    }

    // Publish nothing: fraction zero with a positive error withholds even
    // the 230 ms path.
    let mesh = mesh
        .restart_with_toml("[thresholds]\nclock_error_ms = 0.001\nclock_error_fraction = 0.0\n")
        .await;
    let long = mesh
        .get_json("/api/pair?src=ams&dst=sjc&protocol=stamp")
        .await;
    for direction in ["forward", "reverse"] {
        assert_withheld(
            absolute_last(&long, direction),
            "clock_error_too_large",
            &format!("strict long {direction}"),
        );
    }
}

#[tokio::test]
async fn delay_variation_and_loss_direction_stay_visible_when_absolute_delay_is_withheld() {
    let w = recent_window_start();
    let agents = FakeAgents::default();
    let mesh =
        TestController::start_over(&["ams", "fra"], ManualClock::at(shown_from(w)), &agents).await;
    // Three earlier Windows at 230/230 give a one-way Baseline; the shown
    // Window steps forward to 250/230 and loses two Pings (one each way).
    // ams's clock is 12 ms off throughout, so the absolute figure is
    // withheld as Clock-suspect in every Window.
    for k in (0..4).rev() {
        let start = w - k * 60;
        let last = k == 0;
        let (pair, lost_pings) = if last {
            let mut p = with_lost(stamp_pair("fra", 10, 250.0, 230.0), 2);
            p.reflected = Some(11);
            let lost = vec![
                LostPing {
                    at_ms: (start + 5) * 1000,
                    dst: "fra".into(),
                    family: Family::Ipv4,
                    protocol: Protocol::Stamp,
                    src_port: Some(41000),
                    cause: Some(LostCause::Timeout),
                    direction: Some(LossDirection::Forward),
                },
                LostPing {
                    at_ms: (start + 10) * 1000,
                    dst: "fra".into(),
                    family: Family::Ipv4,
                    protocol: Protocol::Stamp,
                    src_port: Some(41000),
                    cause: Some(LostCause::Timeout),
                    direction: Some(LossDirection::Reverse),
                },
            ];
            (p, lost)
        } else {
            let mut p = stamp_pair("fra", 10, 230.0, 230.0);
            p.reflected = Some(10);
            (p, Vec::new())
        };
        let mut ams = window("ams", start, vec![pair]);
        ams.lost_pings = lost_pings;
        agents.finish(with_health(ams, 0.0, Some(12.0)));
        agents.finish(with_health(
            window("fra", start, vec![stamp_pair("ams", 10, 230.0, 230.0)]),
            0.0,
            Some(1.0),
        ));
    }
    mesh.collect().await;

    let pair = mesh
        .get_json("/api/pair?src=ams&dst=fra&protocol=stamp")
        .await;
    let now = stamp_windows(&pair, "forward").last().unwrap();
    assert_withheld(&now["one_way_absolute"], "clock_suspect", "last point");
    // Variation is still there: Forward stepped up, Reverse stayed flat.
    let forward_change = number(&now["one_way"]["forward_change_ms"]);
    let reverse_change = number(&now["one_way"]["reverse_change_ms"]);
    assert!(
        (forward_change - (p50_of(250.0) - p50_of(230.0))).abs() < 0.01,
        "forward change {forward_change}"
    );
    assert!(
        reverse_change.abs() < 0.01,
        "reverse change {reverse_change}"
    );
    // Loss direction survives in the JSON too.
    let directions: Vec<&str> = pair["forward"]["lost_pings"]["recent"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["direction"].as_str().unwrap())
        .collect();
    assert!(directions.contains(&"forward") && directions.contains(&"reverse"));
    // The Pair's own state still comes from the same RTT and loss data:
    // the two lost Pings of 12 make it Degraded red, whatever the clock.
    assert_eq!(pair["forward"]["cell"]["state"], "degraded");
    assert_eq!(pair["forward"]["cell"]["level"], "red");

    let (html, _) = mesh.get_text("/pair?src=ams&dst=fra&protocol=stamp").await;
    let page = Html::parse_document(&html);
    let figure = page
        .select(&sel(
            r#"section.dir[data-direction="forward"] figure.one-way"#,
        ))
        .next()
        .expect("one-way figure");
    let withheld = figure
        .select(&sel(".one-way-withheld"))
        .next()
        .expect("withheld explanation");
    assert_eq!(
        withheld.value().attr("data-withheld"),
        Some("clock_suspect")
    );
    assert!(figure.select(&sel(".one-way-note")).next().is_some());
    // Both change lines are still drawn, despite the withheld absolute.
    assert_eq!(figure.select(&sel("svg path.one-way-forward")).count(), 1);
    assert_eq!(figure.select(&sel("svg path.one-way-reverse")).count(), 1);
    let table = page
        .select(&sel("table.lost"))
        .next()
        .expect("lost-Ping table");
    let table_text = text(table);
    assert!(table_text.contains("Forward"), "{table_text}");
    assert!(table_text.contains("Reverse"), "{table_text}");
}

#[tokio::test]
async fn clock_suspect_changes_no_pair_state_colour_or_transition() {
    let w0 = recent_window_start();
    let metros = ["ams", "fra"];
    // Two Primary Controllers see the same STAMP round trips and loss; one
    // has ams's reported clock offset toggling over/under the threshold
    // every Window, the other keeps it calm. Their states, colours and
    // Transitions must agree exactly.
    let mut controllers = Vec::new();
    for suspect in [true, false] {
        let agents = FakeAgents::default();
        let mesh = TestController::start_over_with(
            &metros,
            ManualClock::at(shown_from(w0)),
            &agents,
            |c| c.primary = true,
        )
        .await;
        for k in 0..5i64 {
            let start = w0 + 60 * k;
            let rtt_readings: Vec<f64> = match k {
                0 => vec![200.0; 60], // healthy, no Baseline yet
                1 => vec![230.0; 60], // yellow against ~200 (over 10%, under 25%)
                2 => vec![300.0; 60], // red against the Baseline
                3 => Vec::new(),      // unreachable: 60 sent, none answered
                _ => vec![200.0; 60], // recovered: healthy
            };
            let mut ams_pair = if k == 3 {
                stamp(unanswered("fra", 60))
            } else {
                let half = rtt_readings[0] / 2.0;
                let mut p = stamp(answered("fra", &rtt_readings));
                p.forward_histogram = delays(&times(60, half));
                p.reverse_histogram = delays(&times(60, half));
                p
            };
            if k == 3 {
                ams_pair.forward_histogram.clear();
                ams_pair.reverse_histogram.clear();
            }
            let ams_offset = if suspect && k % 2 == 0 { 12.0 } else { 1.0 };
            agents.finish(with_health(
                window("ams", start, vec![ams_pair]),
                0.0,
                Some(ams_offset),
            ));
            agents.finish(with_health(
                window("fra", start, vec![stamp_pair("ams", 60, 100.0, 100.0)]),
                0.0,
                Some(1.0),
            ));
            mesh.clock.set(shown_from(start));
            mesh.collect().await;
        }
        controllers.push(mesh);
    }
    let (with, without) = (&controllers[0], &controllers[1]);
    let mut seen = Vec::new();
    for k in 0..5i64 {
        let start = w0 + 60 * k;
        with.clock.set(shown_from(start));
        without.clock.set(shown_from(start));
        let a = with.get_json("/api/matrix?protocol=stamp").await;
        let b = without.get_json("/api/matrix?protocol=stamp").await;
        assert_eq!(
            a["rows"], b["rows"],
            "Window {k}: Clock-suspect changed a Matrix cell or its readings"
        );
        assert_eq!(clock_flagged(&b), Vec::<String>::new());
        let expected_flag = if k % 2 == 0 {
            json!([{ "probe": "ams", "clock_offset_ms": 12.0 }])
        } else {
            json!([])
        };
        assert_eq!(a["clock_suspect"], expected_flag, "Window {k}");
        let cell = cell(&a, "ams", "fra");
        // The flagged Probe's RTT and loss readings are still in use.
        assert!(cell["p50_ms"].is_number() || k == 3);
        assert_eq!(cell["sent"], 60);
        assert_eq!(cell["answered"], if k == 3 { 0 } else { 60 });
        let expected = match k {
            0 | 4 => ("healthy", Value::Null),
            1 => ("degraded", json!("yellow")),
            2 => ("degraded", json!("red")),
            _ => ("unreachable", Value::Null),
        };
        assert_eq!(
            (&cell["state"], &cell["level"]),
            (&json!(expected.0), &expected.1),
            "Window {k}: {cell}"
        );
        seen.push(format!("{} {}", cell["state"], cell["level"]));
    }

    // At the end (a suspect Window) the Pair pages agree on everything but
    // the absolute one-way figure, which the suspect Controller withholds.
    with.clock.set(shown_from(w0 + 240));
    without.clock.set(shown_from(w0 + 240));
    let with_pair = with
        .get_json("/api/pair?src=ams&dst=fra&protocol=stamp")
        .await;
    let without_pair = without
        .get_json("/api/pair?src=ams&dst=fra&protocol=stamp")
        .await;
    assert_eq!(
        with_pair["forward"]["cell"],
        without_pair["forward"]["cell"]
    );
    assert_eq!(with_pair["health"]["source"]["clock_suspect"], true);
    assert_eq!(without_pair["health"]["source"]["clock_suspect"], false);
    assert_withheld(
        absolute_last(&with_pair, "forward"),
        "clock_suspect",
        "suspect Controller absolute",
    );
    assert!(
        absolute_last(&without_pair, "forward")
            .get("withheld")
            .is_none(),
        "control Controller publishes: {}",
        absolute_last(&without_pair, "forward")
    );
    let w_windows = stamp_windows(&with_pair, "forward");
    let c_windows = stamp_windows(&without_pair, "forward");
    for (a, b) in w_windows.iter().zip(c_windows.iter()) {
        for key in [
            "sent",
            "answered",
            "loss_pct",
            "p50_ms",
            "reflected",
            "one_way",
        ] {
            assert_eq!(a.get(key), b.get(key), "Pair point field {key} differs");
        }
    }

    let a: Vec<_> = with
        .transitions()
        .await
        .into_iter()
        .filter(|t| t.protocol == "stamp")
        .collect();
    let b: Vec<_> = without
        .transitions()
        .await
        .into_iter()
        .filter(|t| t.protocol == "stamp")
        .collect();
    assert!(
        a.len() >= 3,
        "the data must move the Pair through states to prove anything: {a:?}"
    );
    assert_eq!(a, b, "Clock-suspect changed a Transition");
    assert!(
        seen.iter().any(|s| s.contains("yellow"))
            && seen.iter().any(|s| s.contains("red"))
            && seen.iter().any(|s| s.contains("unreachable")),
        "the data did not drive all states: {seen:?}"
    );
}

/// Defect reproduction: an Agent clamps a negative raw direction to zero, so
/// its median lands in the lowest histogram bucket (p50 0.05 ms). Correcting
/// that midpoint by a negative D used to publish a fabricated positive figure
/// (0.05 - (-50) = 50.05 ms instead of the true 5 ms) because the
/// non-positive gate never saw the true negative value.
#[tokio::test]
async fn a_raw_median_in_the_lowest_histogram_bucket_withholds_instead_of_publishing_a_fabricated_delay()
 {
    let w = recent_window_start();
    // Case A: offsets +25 / -25 (both under a 30 ms suspicion threshold),
    // D = -50; true path 5 ms forward / 100 ms reverse, but Forward was
    // negative (-45 ms) and clamped to bucket 0. The error gate alone
    // (2 ms <= 10% of 50.05 ms) would have published 50.05 / 100.58 ms.
    let agents = FakeAgents::default();
    let mesh = TestController::start_over_with(
        &["ams", "fra"],
        ManualClock::at(shown_from(w)),
        &agents,
        |c| c.thresholds.clock_suspect_offset_ms = 30.0,
    )
    .await;
    agents.finish(with_health(
        window("ams", w, vec![stamp_pair("fra", 10, 0.0, 150.0)]),
        0.0,
        Some(25.0),
    ));
    agents.finish(with_health(
        window("fra", w, vec![stamp_pair("ams", 10, 150.0, 0.0)]),
        0.0,
        Some(-25.0),
    ));
    mesh.collect().await;
    let pair = mesh
        .get_json("/api/pair?src=ams&dst=fra&protocol=stamp")
        .await;
    for direction in ["forward", "reverse"] {
        assert_withheld(
            absolute_last(&pair, direction),
            "clock_error_too_large",
            &format!("clamped offset gate {direction}"),
        );
    }
    let (html, _) = mesh.get_text("/pair?src=ams&dst=fra&protocol=stamp").await;
    let page = Html::parse_document(&html);
    let withheld = page
        .select(&sel(
            r#"section.dir[data-direction="forward"] figure.one-way .one-way-withheld"#,
        ))
        .next()
        .expect("a withheld explanation for the clamped raw direction");
    assert_eq!(
        withheld.value().attr("data-withheld"),
        Some("clock_error_too_large")
    );
    assert!(
        page.select(&sel(r#"[data-reading="one-way-forward"]"#))
            .next()
            .is_none()
    );

    // Case B: the documented "publish everywhere" config (offset threshold
    // default 5 ms, clock_error_ms = 0.0) with offsets +4 / -4 (D = -8) and
    // true path 1 ms / 30 ms; raw Forward was -7 ms and clamped to bucket 0.
    // It used to publish 8.05 / 29.65 ms; it must withhold.
    let agents = FakeAgents::default();
    let mesh = TestController::start_over_with(
        &["ams", "fra"],
        ManualClock::at(shown_from(w)),
        &agents,
        |c| c.thresholds.clock_error_ms = 0.0,
    )
    .await;
    agents.finish(with_health(
        window("ams", w, vec![stamp_pair("fra", 10, 0.0, 38.0)]),
        0.0,
        Some(4.0),
    ));
    agents.finish(with_health(
        window("fra", w, vec![stamp_pair("ams", 10, 38.0, 0.0)]),
        0.0,
        Some(-4.0),
    ));
    mesh.collect().await;
    let pair = mesh
        .get_json("/api/pair?src=ams&dst=fra&protocol=stamp")
        .await;
    for direction in ["forward", "reverse"] {
        assert_withheld(
            absolute_last(&pair, direction),
            "clock_error_too_large",
            &format!("publish-everywhere clamped {direction}"),
        );
    }
}

/// A nonzero `clock_error_fraction` renders cleanly in the Pair HTML, not
/// with IEEE multiplication artifacts such as 7.000000000000001%.
#[tokio::test]
async fn pair_html_renders_clock_error_fraction_as_a_clean_percentage() {
    let w = recent_window_start();
    let agents = FakeAgents::default();
    let mesh = TestController::start_over_with(
        &["ams", "fra", "sjc"],
        ManualClock::at(shown_from(w)),
        &agents,
        |c| c.thresholds.clock_error_fraction = 0.07,
    )
    .await;
    for (metro, pairs) in [
        (
            "ams",
            vec![
                stamp_pair("fra", 10, 230.0, 230.0),
                stamp_pair("sjc", 10, 2.0, 2.0),
            ],
        ),
        ("fra", vec![stamp_pair("ams", 10, 230.0, 230.0)]),
        ("sjc", vec![stamp_pair("ams", 10, 2.0, 2.0)]),
    ] {
        agents.finish(with_health(window(metro, w, pairs), 0.0, Some(0.0)));
    }
    mesh.collect().await;

    let (html, _) = mesh.get_text("/pair?src=ams&dst=fra&protocol=stamp").await;
    assert!(html.contains("under 7%"), "{html}");
    assert!(!html.contains("7.000000"), "float artifact in HTML: {html}");

    let (html, _) = mesh.get_text("/pair?src=ams&dst=sjc&protocol=stamp").await;
    assert!(html.contains("over 7%"), "{html}");
    assert!(!html.contains("7.000000"), "float artifact in HTML: {html}");
}
