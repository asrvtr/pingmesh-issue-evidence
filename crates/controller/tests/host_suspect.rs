//! Seam 2: Probe health and Host-suspect. The Agent exports each Probe's
//! CPU steal, load and clock offset per Window (scripted here: this seam
//! cannot make a VM lose CPU); the Controller stores them, flags a Probe
//! whose steal is over the threshold on its row and column, and shows both
//! Probes' readings on the Pair page. Observed over HTTP only.

mod support;

use scraper::{Html, Selector};
use serde_json::{Value, json};
use support::*;

fn sel(css: &str) -> Selector {
    Selector::parse(css).unwrap()
}

fn text(e: scraper::ElementRef) -> String {
    e.text().collect::<Vec<_>>().join(" ")
}

/// Every Probe pings the other three: ams→fra and sjc→nrt are fine,
/// ams→sjc loses everything, fra→nrt is slow. One Window each, with the
/// CPU steal given (None: the Agent sent no health at all).
fn exports(w: i64, steal: [(&str, Option<f64>); 4]) -> Vec<(String, String)> {
    steal
        .into_iter()
        .map(|(metro, steal)| {
            let peers: Vec<_> = ["ams", "fra", "sjc", "nrt"]
                .into_iter()
                .filter(|p| *p != metro)
                .collect();
            let pairs = peers
                .iter()
                .map(|dst| match (metro, *dst) {
                    ("ams", "sjc") => unanswered(dst, 60),
                    ("fra", "nrt") => answered(dst, &times(60, 400.0)),
                    _ => answered(dst, &times(60, 20.0)),
                })
                .collect();
            let w = window(metro, w, pairs);
            let w = match steal {
                Some(pct) => with_steal(w, pct),
                None => w,
            };
            (metro.to_string(), export_stream(&[w], "c1"))
        })
        .collect()
}

async fn mesh_with(steal: [(&str, Option<f64>); 4], w: i64) -> TestController {
    let mesh = TestController::start(
        &["ams", "fra", "sjc", "nrt"],
        ManualClock::at(shown_from(w)),
    )
    .await;
    for (metro, stream) in exports(w, steal) {
        mesh.transport.serve(&metro, stream);
    }
    mesh.collect().await;
    mesh
}

fn flagged(matrix: &Value) -> Vec<String> {
    matrix["host_suspect"]
        .as_array()
        .unwrap_or_else(|| panic!("no host_suspect list in {matrix}"))
        .iter()
        .map(|f| f["probe"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn steal_over_the_threshold_flags_the_probe_and_leaves_every_pair_state_alone() {
    let w = recent_window_start();
    // ams steals 35%, fra 3%, sjc exactly the threshold (10%: not over),
    // nrt just over it (10.1%).
    let with_flags = mesh_with(
        [
            ("ams", Some(35.0)),
            ("fra", Some(3.0)),
            ("sjc", Some(10.0)),
            ("nrt", Some(10.1)),
        ],
        w,
    )
    .await;
    // The same Pings from Probes with no steal at all.
    let without = mesh_with(
        [
            ("ams", Some(0.0)),
            ("fra", Some(0.0)),
            ("sjc", Some(0.0)),
            ("nrt", Some(0.0)),
        ],
        w,
    )
    .await;

    let m = with_flags.matrix().await;
    assert_eq!(flagged(&m), ["ams", "nrt"]);
    assert_eq!(
        m["host_suspect"][0],
        json!({ "probe": "ams", "steal_pct": 35.0 })
    );
    assert_eq!(m["host_suspect"][1]["steal_pct"], 10.1);
    // Below the threshold there is no flag.
    let quiet = without.matrix().await;
    assert_eq!(flagged(&quiet), Vec::<String>::new());

    // The Pairs are what they are without the flag: Unreachable stays
    // Unreachable, Healthy stays Healthy, and a Pair from a flagged Probe
    // is not Degraded or Healthy because of it.
    assert_eq!(m["rows"], quiet["rows"]);
    assert_eq!(cell(&m, "ams", "sjc")["state"], "unreachable");
    assert_eq!(cell(&m, "ams", "fra")["state"], "healthy");
    assert_eq!(cell(&m, "fra", "nrt")["state"], "healthy"); // no Baseline yet

    // The HTML puts an icon and the words on the Probe's row and column.
    let (html, _) = with_flags.get_text("/").await;
    let page = Html::parse_document(&html);
    for probe in ["ams", "nrt"] {
        for header in [
            format!(r#"th[scope="row"][data-src="{probe}"]"#),
            format!(r#"th[scope="col"][data-dst="{probe}"]"#),
        ] {
            let th = page
                .select(&sel(&header))
                .next()
                .unwrap_or_else(|| panic!("no {header}"));
            let flag = th
                .select(&sel(".host-suspect"))
                .next()
                .unwrap_or_else(|| panic!("{header} has no Host-suspect icon"));
            assert!(text(flag).contains("Host-suspect"), "{}", text(flag));
            assert!(
                flag.value().attr("title").unwrap().contains("steal"),
                "{:?}",
                flag.value().attr("title")
            );
        }
    }
    for probe in ["fra", "sjc"] {
        let th = page
            .select(&sel(&format!(r#"th[scope="row"][data-src="{probe}"]"#)))
            .next()
            .unwrap();
        assert!(th.select(&sel(".host-suspect")).next().is_none());
    }
    assert_eq!(
        page.select(&sel(".host-suspect")).count(),
        4 + 1,
        "two Probes, each on its row and its column, plus the legend entry"
    );
    // The Pair cells themselves carry no flag: their state is unchanged.
    let td = page
        .select(&sel(r#"td[data-src="ams"][data-dst="sjc"]"#))
        .next()
        .unwrap();
    assert_eq!(td.value().attr("data-state"), Some("unreachable"));
    assert!(td.select(&sel(".host-suspect")).next().is_none());
}

#[tokio::test]
async fn a_probe_is_host_suspect_in_the_windows_where_its_steal_is_high() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let ams: Vec<_> = [(w - 60, 40.0), (w, 2.0)]
        .into_iter()
        .map(|(start, steal)| {
            with_steal(
                window("ams", start, vec![answered("fra", &times(60, 20.0))]),
                steal,
            )
        })
        .collect();
    // fra's Windows have no health: no reading, no flag.
    let fra: Vec<_> = [w - 60, w]
        .into_iter()
        .map(|start| window("fra", start, vec![answered("ams", &times(60, 20.0))]))
        .collect();
    mesh.transport.serve("ams", export_stream(&ams, "a1"));
    mesh.transport.serve("fra", export_stream(&fra, "f1"));
    mesh.collect().await;

    assert_eq!(flagged(&mesh.matrix().await), Vec::<String>::new());
    let earlier = mesh
        .get_json(&format!("/api/matrix?window={}", w - 60))
        .await;
    assert_eq!(flagged(&earlier), ["ams"]);
    // Neither is flagged in a Window nobody exported.
    let none = mesh
        .get_json(&format!("/api/matrix?window={}", w - 120))
        .await;
    assert_eq!(flagged(&none), Vec::<String>::new());
}

#[tokio::test]
async fn the_threshold_is_10_percent_unless_the_config_says_otherwise() {
    let w = recent_window_start();
    let mesh = mesh_with(
        [
            ("ams", Some(35.0)),
            ("fra", Some(7.5)),
            ("sjc", Some(12.0)),
            ("nrt", None),
        ],
        w,
    )
    .await;
    assert_eq!(mesh.config.thresholds.host_suspect_steal_pct, 10.0);
    assert_eq!(flagged(&mesh.matrix().await), ["ams", "sjc"]);

    // The same stored readings against a lower, then a higher threshold.
    let mesh = mesh
        .restart_with_toml("[thresholds]\nhost_suspect_steal_pct = 5.0\n")
        .await;
    assert_eq!(flagged(&mesh.matrix().await), ["ams", "fra", "sjc"]);
    let mesh = mesh
        .restart_with_toml("[thresholds]\nhost_suspect_steal_pct = 30\n")
        .await;
    assert_eq!(flagged(&mesh.matrix().await), ["ams"]);
}

#[tokio::test]
async fn probe_health_is_stored_once_per_window_even_when_redelivered() {
    let w = recent_window_start();
    let mesh = mesh_with(
        [
            ("ams", Some(35.0)),
            ("fra", Some(1.0)),
            ("sjc", None),
            ("nrt", Some(1.0)),
        ],
        w,
    )
    .await;
    // The Agent's export is retried: the same Window arrives again.
    mesh.transport.serve(
        "ams",
        export_stream(
            &[with_steal(
                window("ams", w, vec![answered("fra", &times(60, 20.0))]),
                35.0,
            )],
            "c1",
        ),
    );
    mesh.collect().await;
    let rows = mesh
        .sql("SELECT source, steal_pct, load1, clock_offset_ms FROM probe_health FINAL ORDER BY source")
        .await;
    let read: Vec<(String, f64, f64, f64)> = rows
        .iter()
        .map(|r| {
            (
                r["source"].as_str().unwrap().to_string(),
                r["steal_pct"].as_f64().unwrap(),
                r["load1"].as_f64().unwrap(),
                r["clock_offset_ms"].as_f64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        read,
        [
            ("ams".to_string(), 35.0, 0.2, 1.5),
            ("fra".to_string(), 1.0, 0.2, 1.5),
            ("nrt".to_string(), 1.0, 0.2, 1.5),
        ],
        "one row each; sjc sent no health, so it has no row"
    );
}

#[tokio::test]
async fn the_pair_page_shows_steal_load_and_clock_offset_for_both_ends() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let health = |steal, load1, offset| pingmesh_export::ProbeHealth {
        steal_pct: Some(steal),
        load1: Some(load1),
        clock_offset_ms: offset,
    };
    let mut ams_now = window("ams", w, vec![answered("fra", &times(60, 20.0))]);
    ams_now.health = Some(health(35.0, 2.25, Some(-0.75)));
    let mut ams_before = window("ams", w - 600, vec![answered("fra", &times(60, 20.0))]);
    ams_before.health = Some(health(12.5, 0.5, Some(0.1)));
    // fra is calm and its clock is not synchronised (no offset).
    let mut fra_now = window("fra", w, vec![answered("ams", &times(60, 20.0))]);
    fra_now.health = Some(health(0.5, 0.5, None));
    mesh.transport
        .serve("ams", export_stream(&[ams_before, ams_now], "a1"));
    mesh.transport.serve("fra", export_stream(&[fra_now], "f1"));
    mesh.collect().await;

    let pair = mesh.get_json("/api/pair?src=ams&dst=fra").await;
    assert_eq!(
        pair["health"]["source"]["now"],
        json!({ "steal_pct": 35.0, "load1": 2.25, "clock_offset_ms": -0.75 })
    );
    assert_eq!(pair["health"]["source"]["probe"], "ams");
    assert_eq!(pair["health"]["source"]["host_suspect"], true);
    assert_eq!(pair["health"]["source"]["threshold_pct"], 10.0);
    // Over the page's two hours, ams was over the threshold in two Windows
    // and at worst at 35%.
    assert_eq!(pair["health"]["source"]["windows_over_threshold"], 2);
    assert_eq!(pair["health"]["source"]["max_steal_pct"], 35.0);
    assert_eq!(
        pair["health"]["source"]["history"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        pair["health"]["destination"]["now"],
        json!({ "steal_pct": 0.5, "load1": 0.5, "clock_offset_ms": null })
    );
    assert_eq!(pair["health"]["destination"]["host_suspect"], false);
    assert_eq!(pair["health"]["destination"]["windows_over_threshold"], 0);
    // The Pair's own cell is as without health.
    assert_eq!(pair["forward"]["cell"]["state"], "healthy");

    // The reverse page puts the same two Probes the other way round.
    let reverse = mesh.get_json("/api/pair?src=fra&dst=ams").await;
    assert_eq!(reverse["health"]["source"]["probe"], "fra");
    assert_eq!(reverse["health"]["destination"]["now"]["steal_pct"], 35.0);

    // HTML: one block per Probe with the three readings in words.
    let (html, _) = mesh.get_text("/pair?src=ams&dst=fra").await;
    let page = Html::parse_document(&html);
    let block = |role: &str| {
        page.select(&sel(&format!(
            r#"aside section.health[data-role="{role}"]"#
        )))
        .next()
        .unwrap_or_else(|| panic!("no health block for the {role}"))
    };
    let reading = |b: scraper::ElementRef, what: &str| {
        text(
            b.select(&sel(&format!(r#"[data-reading="{what}"]"#)))
                .next()
                .unwrap_or_else(|| panic!("no {what}")),
        )
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
    };
    let src = block("source");
    assert!(text(src).contains("ams"));
    assert_eq!(reading(src, "steal"), "35.0 %");
    assert_eq!(reading(src, "load"), "2.25");
    assert_eq!(reading(src, "clock-offset"), "-0.75 ms");
    let flag = src.select(&sel(".host-suspect")).next().expect("flagged");
    assert!(text(flag).contains("Host-suspect"));
    let dst = block("destination");
    assert_eq!(reading(dst, "steal"), "0.5 %");
    assert_eq!(reading(dst, "load"), "0.50");
    assert!(reading(dst, "clock-offset").contains("not synchronised"));
    assert!(dst.select(&sel(".host-suspect")).next().is_none());
}
