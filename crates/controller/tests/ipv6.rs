//! Seam 2: the IPv4 and IPv6 Meshes, each with its own Matrix.

mod support;

use pingmesh_export::{Family, PairWindow};
use scraper::{Html, Selector};
use support::*;

fn v6(p: PairWindow) -> PairWindow {
    let protocol = p.protocol;
    p.with(Family::Ipv6, protocol)
}

/// The `data-state` and the visible text of one HTML Matrix cell.
fn html_cell(html: &str, src: &str, dst: &str) -> (String, String) {
    let page = Html::parse_document(html);
    let sel = Selector::parse(&format!(r#"td[data-src="{src}"][data-dst="{dst}"]"#)).unwrap();
    let td = page
        .select(&sel)
        .next()
        .unwrap_or_else(|| panic!("no HTML cell {src}->{dst}"));
    (
        td.value().attr("data-state").unwrap().to_string(),
        td.text().collect(),
    )
}

#[tokio::test]
async fn blocking_ipv6_makes_only_the_ipv6_matrix_unreachable() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    // ams → fra: every IPv6 Ping lost, IPv4 fine. fra → ams fine in both.
    mesh.transport.serve(
        "ams",
        export_stream(
            &[window(
                "ams",
                w,
                vec![answered("fra", &[20.0]), v6(unanswered("fra", 60))],
            )],
            "a1",
        ),
    );
    mesh.transport.serve(
        "fra",
        export_stream(
            &[window(
                "fra",
                w,
                vec![answered("ams", &[21.0]), v6(answered("ams", &[24.0]))],
            )],
            "f1",
        ),
    );
    mesh.collect().await;

    let v4 = mesh.get_json("/api/matrix?family=ipv4").await;
    assert_eq!(cell(&v4, "ams", "fra")["state"], "healthy");
    assert_eq!(cell(&v4, "fra", "ams")["state"], "healthy");
    let v6m = mesh.get_json("/api/matrix?family=ipv6").await;
    assert_eq!(v6m["family"], "ipv6");
    assert_eq!(cell(&v6m, "ams", "fra")["state"], "unreachable");
    assert_eq!(cell(&v6m, "ams", "fra")["sent"], 60);
    // Each Mesh's p50 comes from its own Pings.
    assert_eq!(cell(&v6m, "fra", "ams")["state"], "healthy");
    assert_close(&cell(&v6m, "fra", "ams")["p50_ms"], 24.0, 5.0);
    assert_close(&cell(&v4, "fra", "ams")["p50_ms"], 21.0, 5.0);

    let (v4_html, _) = mesh.get_text("/?family=ipv4").await;
    let (v6_html, _) = mesh.get_text("/?family=ipv6").await;
    assert_eq!(html_cell(&v4_html, "ams", "fra").0, "healthy");
    let (state, text) = html_cell(&v6_html, "ams", "fra");
    assert_eq!(state, "unreachable");
    assert!(text.contains("Unreachable"), "{text}");
}

#[tokio::test]
async fn a_probe_without_ipv6_is_not_applicable_in_the_ipv6_matrix_never_unreachable() {
    let w = recent_window_start();
    let mesh = TestController::start_without_ipv6(
        &["ams", "fra", "sjc", "lhr"],
        &["sjc", "lhr"],
        ManualClock::at(shown_from(w)),
    )
    .await;
    // ams even reports lost IPv6 Pings to sjc (say, to a stale address):
    // sjc has no IPv6, so they are not a Pair of the IPv6 Mesh.
    mesh.transport.serve(
        "ams",
        export_stream(
            &[window(
                "ams",
                w,
                vec![
                    answered("fra", &[20.0]),
                    v6(answered("fra", &[22.0])),
                    answered("sjc", &[90.0]),
                    v6(unanswered("sjc", 60)),
                ],
            )],
            "a1",
        ),
    );
    mesh.transport.serve(
        "sjc",
        export_stream(&[window("sjc", w, vec![answered("ams", &[91.0])])], "s1"),
    );
    // fra and lhr export nothing: their rows are Stale.
    mesh.collect().await;

    let v6m = mesh.get_json("/api/matrix?family=ipv6").await;
    assert_eq!(cell(&v6m, "ams", "fra")["state"], "healthy");
    for (src, dst) in [
        ("ams", "sjc"),
        ("sjc", "ams"),
        ("fra", "sjc"),
        ("sjc", "lhr"),
        // A Probe without IPv6 is not Stale in the IPv6 Mesh: it has no Pairs there.
        ("lhr", "ams"),
    ] {
        let c = cell(&v6m, src, dst);
        assert_eq!(c["state"], "not_applicable", "{src}->{dst}: {c}");
        assert_eq!(
            (c["sent"].as_u64(), c["answered"].as_u64()),
            (Some(0), Some(0))
        );
        assert!(c["p50_ms"].is_null(), "{c}");
    }
    assert_eq!(cell(&v6m, "fra", "ams")["state"], "stale");
    assert_eq!(cell(&v6m, "sjc", "sjc")["state"], "no_data");

    // The IPv4 Mesh is untouched.
    let v4 = mesh.get_json("/api/matrix?family=ipv4").await;
    assert_eq!(cell(&v4, "ams", "sjc")["state"], "healthy");
    assert_eq!(cell(&v4, "sjc", "ams")["state"], "healthy");
    assert_eq!(cell(&v4, "lhr", "ams")["state"], "stale");

    // The HTML says so in words, and the legend explains it.
    let (html, _) = mesh.get_text("/?family=ipv6").await;
    let (state, text) = html_cell(&html, "ams", "sjc");
    assert_eq!(state, "not_applicable");
    assert!(text.contains("N/A"), "{text}");
    assert!(!text.contains("Unreachable"), "{text}");
    let page = Html::parse_document(&html);
    let legend: String = page
        .select(&Selector::parse(".legend .chip.not_applicable").unwrap())
        .next()
        .expect("legend entry for not applicable")
        .text()
        .collect();
    assert!(legend.contains("no address in this Mesh"), "{legend}");
}

#[tokio::test]
async fn each_mesh_is_judged_against_its_own_baseline() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    // The same Pair has a 20 ms normal over IPv4 and a 100 ms normal over
    // IPv6. Now both Meshes measure 60 ms.
    let windows = [
        window(
            "ams",
            w - 3600,
            vec![
                answered("fra", &times(10, 20.0)),
                v6(answered("fra", &times(10, 100.0))),
            ],
        ),
        window(
            "ams",
            w,
            vec![
                answered("fra", &times(10, 60.0)),
                v6(answered("fra", &times(10, 60.0))),
            ],
        ),
    ];
    mesh.transport.serve("ams", export_stream(&windows, "a1"));
    mesh.collect().await;

    // IPv4: 60 ms is over 20 ms + max(25%, 15 ms), so red Degraded.
    let v4 = mesh.get_json("/api/matrix?family=ipv4").await;
    let c = cell(&v4, "ams", "fra");
    assert_close(&c["baseline_ms"], 20.0, 5.0);
    assert_eq!(
        (c["state"].as_str(), c["level"].as_str()),
        (Some("degraded"), Some("red")),
        "{c}"
    );
    // IPv6: 60 ms is faster than its 100 ms Baseline, so Healthy. A Baseline
    // shared between the Meshes (p50 of 10 at 20 ms and 10 at 100 ms: 20 ms)
    // would make it red too.
    let v6m = mesh.get_json("/api/matrix?family=ipv6").await;
    let c = cell(&v6m, "ams", "fra");
    assert_close(&c["baseline_ms"], 100.0, 5.0);
    assert_eq!(c["state"], "healthy", "{c}");
}
