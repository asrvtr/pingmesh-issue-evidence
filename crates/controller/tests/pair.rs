//! Seam 2: the Pair drill-down (`/pair` and `/api/pair`): history per
//! protocol against the Baseline, the reverse Pair, the same Pair in the
//! other Mesh, and recent lost Pings with their source ports. Observed over
//! HTTP only.
//!
//! p50s are bucket midpoints (see `degraded.rs` for the worked table):
//! 20 ms is reported as 19.978 ms, 30 ms as 30.280 ms, 50 ms as 49.677 ms.

mod support;

use pingmesh_export::{Family, LostPing, Protocol, Window};
use scraper::{Html, Selector};
use serde_json::{Value, json};
use support::*;

fn sel(css: &str) -> Selector {
    Selector::parse(css).unwrap()
}

/// A lost IPv4 Ping to `dst` sent `secs` (may be fractional) into Window `w`.
fn lost(dst: &str, protocol: Protocol, w: i64, ms_in: i64, port: Option<u16>) -> LostPing {
    LostPing {
        cause: None,
        at_ms: w * 1000 + ms_in,
        dst: dst.into(),
        family: Family::Ipv4,
        protocol,
        src_port: port,
        direction: None,
    }
}

fn with_lost_pings(mut w: Window, lost: Vec<LostPing>) -> Window {
    w.lost_pings = lost;
    w
}

fn text(e: scraper::ElementRef) -> String {
    e.text().collect::<Vec<_>>().join(" ")
}

#[tokio::test]
async fn recent_lost_pings_show_on_the_pair_page_with_their_source_ports() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    // ams → fra loses 3 TCP Pings, all from ports 33001-33005 (a flow
    // black-hole), and one ICMP Ping. Also lost: an IPv6 Ping (another
    // Mesh) and a Ping three hours ago (before the page's history).
    let mut v6_lost = lost("fra", Protocol::Tcp, w, 7_000, Some(44000));
    v6_lost.family = Family::Ipv6;
    let ams = vec![
        with_lost_pings(
            window(
                "ams",
                w - 3 * 3600,
                vec![with_lost(answered("fra", &times(9, 20.0)), 1)],
            ),
            vec![lost("fra", Protocol::Tcp, w - 3 * 3600, 1_000, Some(39999))],
        ),
        with_lost_pings(
            window(
                "ams",
                w,
                vec![
                    with_lost(answered("fra", &times(57, 20.0)), 3),
                    with_lost(answered("fra", &times(59, 20.0)), 1)
                        .with(Family::Ipv4, Protocol::Icmp),
                    with_lost(answered("fra", &times(59, 20.0)), 1)
                        .with(Family::Ipv6, Protocol::Tcp),
                ],
            ),
            vec![
                lost("fra", Protocol::Tcp, w, 5_000, Some(33001)),
                v6_lost,
                lost("fra", Protocol::Icmp, w, 10_250, Some(4242)),
                lost("fra", Protocol::Tcp, w, 25_000, Some(33003)),
                {
                    let mut l = lost("fra", Protocol::Tcp, w, 45_000, Some(33005));
                    l.cause = Some(pingmesh_export::LostCause::Refused);
                    l
                },
            ],
        ),
    ];
    // The reverse Pair lost one Ping a Window earlier, port unknown.
    let fra = vec![
        with_lost_pings(
            window(
                "fra",
                w - 60,
                vec![with_lost(answered("ams", &times(59, 20.0)), 1)],
            ),
            vec![lost("ams", Protocol::Tcp, w - 60, 30_000, None)],
        ),
        window("fra", w, vec![answered("ams", &times(60, 20.0))]),
    ];
    mesh.transport.serve("ams", export_stream(&ams, "a1"));
    mesh.transport.serve("fra", export_stream(&fra, "f1"));
    mesh.collect().await;

    let pair = mesh.get_json("/api/pair?src=ams&dst=fra").await;
    assert_eq!(pair["source"], "ams");
    assert_eq!(pair["destination"], "fra");
    assert_eq!(pair["family"], "ipv4");
    assert_eq!(pair["window_start"], w);
    // Newest first, every protocol of this Mesh, with ports.
    assert_eq!(
        pair["forward"]["lost_pings"],
        json!({
            "total": 4,
            "recent": [
                { "at_ms": w * 1000 + 45_000, "protocol": "tcp", "src_port": 33005, "cause": "refused", "direction": null },
                { "at_ms": w * 1000 + 25_000, "protocol": "tcp", "src_port": 33003, "cause": null, "direction": null },
                { "at_ms": w * 1000 + 10_250, "protocol": "icmp", "src_port": 4242, "cause": null, "direction": null },
                { "at_ms": w * 1000 + 5_000, "protocol": "tcp", "src_port": 33001, "cause": null, "direction": null },
            ],
            "summary": [
                { "protocol": "tcp", "lost": 3, "ports": 3 },
                { "protocol": "icmp", "lost": 1, "ports": 1 },
            ]
        })
    );
    assert_eq!(
        pair["reverse"]["lost_pings"],
        json!({
            "total": 1,
            "recent": [
                { "at_ms": (w - 60) * 1000 + 30_000, "protocol": "tcp", "src_port": null, "cause": null, "direction": null },
            ],
            "summary": [
                { "protocol": "tcp", "lost": 1, "ports": 0 },
            ]
        })
    );

    // The HTML side panel lists them too, port by port.
    let (html, _) = mesh.get_text("/pair?src=ams&dst=fra").await;
    let page = Html::parse_document(&html);
    let rows: Vec<String> = page
        .select(&sel(
            r#"aside [data-direction="forward"] table.lost tbody tr"#,
        ))
        .map(text)
        .collect();
    assert_eq!(rows.len(), 4, "{rows:?}");
    for (row, (port, protocol)) in rows.iter().zip([
        ("33005", "TCP"),
        ("33003", "TCP"),
        ("4242", "ICMP"),
        ("33001", "TCP"),
    ]) {
        assert!(row.contains(port) && row.contains(protocol), "{row}");
    }
    assert!(rows[0].contains("refused"), "{rows:?}");
    assert!(rows[1].contains("unknown"), "{rows:?}");
    let reverse: Vec<String> = page
        .select(&sel(
            r#"aside [data-direction="reverse"] table.lost tbody tr"#,
        ))
        .map(text)
        .collect();
    assert_eq!(reverse.len(), 1, "{reverse:?}");
    assert!(reverse[0].contains("unknown"), "{reverse:?}");
}

#[tokio::test]
async fn the_pair_page_shows_history_for_every_protocol_against_its_baseline() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let icmp = |rtts: &[f64]| answered("fra", rtts).with(Family::Ipv4, Protocol::Icmp);
    // ams → fra: TCP at 20 ms an hour ago, 30 ms with one loss in 10 two
    // Windows ago, nothing from ams one Window ago (Stale), 20 ms now. ICMP
    // at 50 ms an hour ago and now. No Payload Pings.
    let ams = vec![
        window(
            "ams",
            w - 3600,
            vec![answered("fra", &times(10, 20.0)), icmp(&times(10, 50.0))],
        ),
        window(
            "ams",
            w - 120,
            vec![with_lost(answered("fra", &times(9, 30.0)), 1)],
        ),
        window(
            "ams",
            w,
            vec![answered("fra", &times(10, 20.0)), icmp(&times(10, 50.0))],
        ),
    ];
    let fra = vec![window("fra", w, vec![answered("ams", &times(10, 20.0))])];
    mesh.transport.serve("ams", export_stream(&ams, "a1"));
    mesh.transport.serve("fra", export_stream(&fra, "f1"));
    mesh.collect().await;

    let pair = mesh.get_json("/api/pair?src=ams&dst=fra").await;
    assert_eq!(
        pair["history"],
        json!({ "from": w - 119 * 60, "to": w, "windows": 120 })
    );
    let forward = &pair["forward"]["protocols"];
    let names: Vec<&str> = forward
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["protocol"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["tcp", "icmp"], "every protocol present, no Payload");
    // TCP Baseline: 10 Pings at 20 ms and 9 at 30 ms merged; the 10th
    // fastest is 20 ms. ICMP: 50 ms.
    assert_eq!(forward[0]["baseline_ms"], 19.978);
    assert_eq!(forward[1]["baseline_ms"], 49.677);
    let tcp = forward[0]["windows"].as_array().unwrap();
    assert_eq!(tcp.len(), 120);
    assert_eq!(
        tcp[59],
        json!({ "window_start": w - 3600, "stale": false, "sent": 10, "answered": 10, "loss_pct": 0.0, "p50_ms": 19.978, "reflected": null })
    );
    assert_eq!(
        tcp[117],
        json!({ "window_start": w - 120, "stale": false, "sent": 10, "answered": 9, "loss_pct": 10.0, "p50_ms": 30.28, "reflected": null })
    );
    assert_eq!(
        tcp[118],
        json!({ "window_start": w - 60, "stale": true, "sent": 0, "answered": 0, "loss_pct": null, "p50_ms": null, "reflected": null })
    );
    assert_eq!(tcp[119]["window_start"], w);
    assert_eq!(tcp[119]["p50_ms"], 19.978);
    assert_eq!(forward[1]["windows"][119]["p50_ms"], 49.677);
    // The reverse Pair has TCP only, with no history before now: no Baseline.
    let reverse = &pair["reverse"]["protocols"];
    assert_eq!(reverse.as_array().unwrap().len(), 1, "{reverse}");
    assert_eq!(reverse[0]["protocol"], "tcp");
    assert_eq!(reverse[0]["baseline_ms"], Value::Null);

    // A past Window: the history ends there, with the Baseline as it was.
    let past = mesh
        .get_json(&format!("/api/pair?src=ams&dst=fra&window={}", w - 120))
        .await;
    assert_eq!(past["window_start"], w - 120);
    assert_eq!(past["history"]["to"], w - 120);
    let tcp = &past["forward"]["protocols"][0];
    assert_eq!(tcp["baseline_ms"], 19.978);
    assert_eq!(tcp["windows"][119]["p50_ms"], 30.28);
    assert_eq!(past["forward"]["cell"]["p50_ms"], 30.28);

    // HTML: one chart per protocol, each with its Baseline drawn and stated.
    let (html, _) = mesh.get_text("/pair?src=ams&dst=fra").await;
    let page = Html::parse_document(&html);
    let charts = |dir: &str| -> Vec<(String, bool, String)> {
        page.select(&sel(&format!(
            r#"aside [data-direction="{dir}"] figure.chart"#
        )))
        .map(|f| {
            (
                f.value().attr("data-protocol").unwrap().to_string(),
                f.select(&sel("svg line.baseline")).next().is_some(),
                text(f.select(&sel("figcaption")).next().unwrap()),
            )
        })
        .collect()
    };
    let fwd = charts("forward");
    assert_eq!(fwd.len(), 2, "{fwd:?}");
    assert_eq!((fwd[0].0.as_str(), fwd[0].1), ("tcp", true));
    assert!(fwd[0].2.contains("Baseline 20.0 ms"), "{}", fwd[0].2);
    assert_eq!((fwd[1].0.as_str(), fwd[1].1), ("icmp", true));
    assert!(fwd[1].2.contains("Baseline 49.7 ms"), "{}", fwd[1].2);
    let rev = charts("reverse");
    assert_eq!(rev.len(), 1, "{rev:?}");
    assert_eq!((rev[0].0.as_str(), rev[0].1), ("tcp", false));
}

#[tokio::test]
async fn the_pair_history_can_cover_a_full_day_without_changing_its_default() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let outside = w - 25 * 3600;
    let earlier = w - 3 * 3600;
    let measurement = |at: i64, ms: f64| {
        with_lost_pings(
            with_steal(
                window(
                    "ams",
                    at,
                    vec![with_lost(answered("fra", &times(9, ms)), 1)],
                ),
                12.0,
            ),
            vec![lost("fra", Protocol::Tcp, at, 1_000, Some(33001))],
        )
    };
    mesh.transport.serve(
        "ams",
        export_stream(
            &[
                measurement(outside, 80.0),
                measurement(earlier, 30.0),
                with_steal(
                    window("ams", w, vec![answered("fra", &times(10, 20.0))]),
                    2.0,
                ),
            ],
            "a1",
        ),
    );
    mesh.transport.serve(
        "fra",
        export_stream(
            &[window("fra", w, vec![answered("ams", &times(10, 20.0))])],
            "f1",
        ),
    );
    mesh.collect().await;

    let default_view = mesh.get_json("/api/pair?src=ams&dst=fra").await;
    assert_eq!(
        default_view["history"],
        json!({ "from": w - 119 * 60, "to": w, "windows": 120 })
    );
    assert_eq!(default_view["forward"]["lost_pings"]["total"], 0);
    assert_eq!(
        default_view["health"]["source"]["history"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let day = mesh.get_json("/api/pair?src=ams&dst=fra&range=24h").await;
    assert_eq!(
        day["history"],
        json!({ "from": w - 1439 * 60, "to": w, "windows": 1440 })
    );
    let windows = day["forward"]["protocols"][0]["windows"]
        .as_array()
        .unwrap();
    assert_eq!(windows.len(), 1440);
    assert_eq!(windows[1259]["window_start"], earlier);
    assert_eq!(windows[1259]["p50_ms"], 30.28);
    assert_eq!(windows[1259]["loss_pct"], 10.0);
    assert_eq!(windows[1439]["window_start"], w);
    assert!(!windows.iter().any(|point| point["window_start"] == outside));
    assert_eq!(day["forward"]["lost_pings"]["total"], 1);
    assert_eq!(
        day["forward"]["lost_pings"]["recent"][0]["at_ms"],
        earlier * 1000 + 1_000
    );
    let health = day["health"]["source"]["history"].as_array().unwrap();
    assert_eq!(health.len(), 2);
    assert_eq!(health[0]["window_start"], earlier);
    assert_eq!(health[1]["window_start"], w);

    let (html, _) = mesh.get_text("/pair?src=ams&dst=fra&range=24h").await;
    let page = Html::parse_document(&html);
    let control = page
        .select(&sel(r#"nav.seg[aria-label="Pair history range"]"#))
        .next()
        .expect("history range control");
    let links: Vec<(String, String, bool)> = control
        .select(&sel("a"))
        .map(|a| {
            (
                text(a),
                a.value().attr("href").unwrap().to_string(),
                a.value().attr("aria-current").is_some(),
            )
        })
        .collect();
    assert_eq!(links.len(), 2);
    assert_eq!(links[0].0, "2h");
    assert_eq!(
        links[0].1,
        "/pair?src=ams&dst=fra&family=ipv4&protocol=tcp&range=2h"
    );
    assert!(!links[0].2);
    assert_eq!(links[1].0, "24h");
    assert_eq!(
        links[1].1,
        "/pair?src=ams&dst=fra&family=ipv4&protocol=tcp&range=24h"
    );
    assert!(links[1].2);
    let href = |css: &str| {
        page.select(&sel(css))
            .next()
            .and_then(|a| a.value().attr("href"))
            .map(str::to_string)
            .unwrap()
    };
    assert_eq!(
        href("aside a.swap"),
        "/pair?src=fra&dst=ams&family=ipv4&protocol=tcp&range=24h"
    );
    assert_eq!(
        href("aside a.other-mesh"),
        "/pair?src=ams&dst=fra&family=ipv6&protocol=tcp&range=24h"
    );
    assert_eq!(
        href("aside a.close"),
        "/?family=ipv4&protocol=tcp&range=24h"
    );
    for a in page.select(&sel(r#"header .seg[aria-label="Mesh"] a, header .seg[aria-label="Protocol"] a, nav.when a.step"#)) {
        assert!(
            a.value().attr("href").unwrap().contains("range=24h"),
            "range dropped by {}",
            a.inner_html()
        );
    }
    assert_eq!(
        page.select(&sel(r#"nav.when input[name="range"]"#))
            .next()
            .unwrap()
            .value()
            .attr("value"),
        Some("24h"),
    );
    let (matrix_html, _) = mesh.get_text("/?family=ipv4&protocol=tcp&range=24h").await;
    let matrix_page = Html::parse_document(&matrix_html);
    let cell = matrix_page
        .select(&sel(r#"td[data-src="ams"][data-dst="fra"] a.open"#))
        .next()
        .unwrap();
    assert_eq!(
        cell.value().attr("href"),
        Some("/pair?src=ams&dst=fra&family=ipv4&protocol=tcp&range=24h")
    );
    for a in matrix_page.select(&sel("nav.when a.step")) {
        assert!(
            a.value().attr("href").unwrap().contains("range=24h"),
            "Matrix navigation dropped range"
        );
    }

    let chart = page
        .select(&sel(r#"aside figure.chart[data-protocol="tcp"]"#))
        .next()
        .unwrap();
    assert!(text(chart.select(&sel("figcaption")).next().unwrap()).contains("lost in 24 h"));
    assert!(
        chart
            .select(&sel("svg"))
            .next()
            .unwrap()
            .value()
            .attr("aria-label")
            .unwrap()
            .contains("last 24 hours")
    );
    let time_labels: Vec<String> = chart.select(&sel("svg text.time")).map(text).collect();
    assert_eq!(
        time_labels.len(),
        3,
        "24h needs start, midpoint and end labels"
    );
    assert!(
        time_labels
            .iter()
            .all(|t| t.contains(" UTC") && t.contains('-') && t.contains(':')),
        "24h labels need full UTC dates and times: {time_labels:?}"
    );

    // Issue #50: the enlarged view is server-rendered with its own wide
    // geometry and adaptive ticks; the compact side-panel chart above is
    // unchanged.
    let large = page
        .select(&sel(
            r#"#graph-forward-tcp .graph-viewer-body .chart-large svg"#,
        ))
        .next()
        .expect("enlarged SVG is rendered server-side");
    assert_eq!(large.value().attr("data-chart-kind"), Some("rtt"));
    assert_eq!(large.value().attr("data-protocol"), Some("tcp"));
    assert_eq!(large.value().attr("data-direction"), Some("forward"));
    assert_eq!(large.value().attr("data-source"), Some("ams"));
    assert_eq!(large.value().attr("data-destination"), Some("fra"));
    assert_eq!(
        large.value().attr("data-windows"),
        Some("1440"),
        "one slot per Window"
    );
    assert_eq!(
        large.value().attr("data-from"),
        Some((w - 1439 * 60).to_string().as_str())
    );
    assert_eq!(
        large.value().attr("data-to"),
        Some((w + 60).to_string().as_str())
    );
    assert_eq!(large.value().attr("data-window-secs"), Some("60"));
    let plot_num = |name: &str| -> f64 {
        large
            .value()
            .attr(name)
            .unwrap_or_else(|| panic!("enlarged SVG is missing {name}"))
            .parse()
            .unwrap()
    };
    let plot_left = plot_num("data-plot-left");
    let plot_right = plot_num("data-plot-right");
    let plot_top = plot_num("data-plot-top");
    let plot_bottom = plot_num("data-plot-bottom");
    let plot_width = plot_num("data-plot-width");
    let plot_height = plot_num("data-plot-height");
    assert!(
        plot_left > 0.0 && plot_right > plot_left && plot_top > 0.0 && plot_bottom > plot_top,
        "enlarged plot bounds: {plot_left},{plot_right},{plot_top},{plot_bottom}"
    );
    assert!((plot_width - (plot_right - plot_left)).abs() < 0.01);
    assert!((plot_height - (plot_bottom - plot_top)).abs() < 0.01);
    let axis_max: f64 = large
        .value()
        .attr("data-axis-max")
        .unwrap()
        .parse()
        .unwrap();
    assert!(axis_max > 0.0);
    let large_times: Vec<String> = large.select(&sel("text.time")).map(text).collect();
    assert!(
        (6..=10).contains(&large_times.len()),
        "enlarged 24h chart needs 6-10 intermediate UTC ticks: {large_times:?}"
    );
    assert!(
        large_times
            .iter()
            .all(|t| t.contains(" UTC") && t.contains('-') && t.contains(':')),
        "24h ticks include dates: {large_times:?}"
    );
    let mut unique_times = large_times.clone();
    unique_times.sort();
    unique_times.dedup();
    assert_eq!(unique_times.len(), large_times.len(), "unique ticks");
    let ys: Vec<String> = large.select(&sel("text.y")).map(text).collect();
    assert!(
        (5..=7).contains(&ys.len()),
        "enlarged Y axis has 5-7 ticks: {ys:?}"
    );
    assert_eq!(ys.first().map(String::as_str), Some("0"));
    let mut unique_y = ys.clone();
    unique_y.sort();
    unique_y.dedup();
    assert_eq!(unique_y.len(), ys.len(), "distinct Y labels: {ys:?}");
    assert!(
        large.select(&sel("line.baseline")).next().is_some(),
        "Baseline preserved in the enlarged chart"
    );
    let stale = large
        .select(&sel("rect.stale"))
        .next()
        .expect("Stale Windows are hatched in the enlarged chart");
    assert_eq!(
        stale.value().attr("fill"),
        Some("url(#stale-hatch-forward-tcp-large)"),
        "a real SVG hatch pattern, unique to this enlarged SVG"
    );
    // The unit is stated in the HTML legend (not scaled SVG text, where it
    // could collide with the top tick at phone widths).
    assert!(large.select(&sel("text.unit")).next().is_none());
    let large_legend = page
        .select(&sel("#graph-forward-tcp .chart-large .chart-legend"))
        .next()
        .expect("enlarged chart legend");
    assert!(
        text(large_legend).contains("Y axis in ms"),
        "enlarged legend states the Y axis unit"
    );
    // A dense 24h loss bar keeps a visible minimum width in SVG user units.
    let loss_w: f64 = large
        .select(&sel("rect.loss"))
        .next()
        .expect("loss bar in enlarged chart")
        .value()
        .attr("width")
        .unwrap()
        .parse()
        .unwrap();
    assert!(loss_w >= 1.5, "24h loss bar stays visible: {loss_w}");
    let p50 = large.select(&sel("path.p50")).next().unwrap();
    let d = p50.value().attr("d").unwrap();
    assert_eq!(
        d.matches('M').count(),
        2,
        "missing-data gaps break the p50 path into separate subpaths: {d}"
    );

    // Pinned hover source matches the charted Window and range.
    let api_url = page
        .select(&sel("aside.pair-dialog"))
        .next()
        .unwrap()
        .value()
        .attr("data-api-url")
        .unwrap();
    assert_eq!(
        api_url,
        format!("/api/pair?src=ams&dst=fra&family=ipv4&protocol=tcp&window={w}&range=24h")
    );

    // 2h enlarged ticks are adaptive too.
    let (html2, _) = mesh.get_text("/pair?src=ams&dst=fra&range=2h").await;
    let page2 = Html::parse_document(&html2);
    let large2 = page2
        .select(&sel(r#"#graph-forward-tcp .chart-large svg"#))
        .next()
        .expect("enlarged 2h SVG");
    let times2: Vec<String> = large2.select(&sel("text.time")).map(text).collect();
    assert!(
        (6..=10).contains(&times2.len()),
        "enlarged 2h chart needs 6-10 ticks: {times2:?}"
    );
    assert!(times2.iter().all(|t| t.ends_with(" UTC")));
    let ys2: Vec<String> = large2.select(&sel("text.y")).map(text).collect();
    assert!((5..=7).contains(&ys2.len()), "{ys2:?}");
    assert_eq!(large2.value().attr("data-windows"), Some("120"));

    // Live Pair pages use a script-managed refresh (no direct meta reload
    // that would close an open enlarged graph), with a <noscript> meta
    // fallback for browsers running without script; archived pages do not
    // refresh at all.
    assert!(
        page.select(&sel(r#"head > meta[http-equiv="refresh"]"#))
            .next()
            .is_none(),
        "Pair page must not carry a direct meta refresh"
    );
    let refresh = page
        .select(&sel(r#"meta[name="pingmesh-refresh"]"#))
        .next()
        .expect("live Pair page carries the script refresh delay");
    let refresh_secs = refresh
        .value()
        .attr("content")
        .unwrap()
        .parse::<i64>()
        .unwrap();
    assert!(refresh_secs > 0);
    let fallback = page
        .select(&sel(r#"noscript meta[http-equiv="refresh"]"#))
        .next()
        .expect("live Pair page carries a no-script refresh fallback");
    assert_eq!(
        fallback.value().attr("content").unwrap(),
        refresh_secs.to_string()
    );

    // The behaviour scripts (hover, archive navigation, refresh control) are
    // present in the server-rendered page; browser tests execute them.
    for needle in ["PMChartHover", "pointermove", "ArrowLeft", "chart-tip"] {
        assert!(
            html.contains(needle),
            "Pair page script is missing {needle}"
        );
    }

    assert!(
        text(
            page.select(&sel(r#"p[data-reading="steal-history"]"#))
                .next()
                .unwrap()
        )
        .contains("Last 24 hours")
    );

    let past = mesh
        .get_json(&format!(
            "/api/pair?src=ams&dst=fra&range=24h&window={}",
            w - 120
        ))
        .await;
    assert_eq!(past["history"]["to"], w - 120);
    assert_eq!(past["history"]["from"], w - 120 - 1439 * 60);

    for path in [
        "/api/pair?src=ams&dst=fra&range=1h",
        "/pair?src=ams&dst=fra&range=1h",
        "/?range=1h",
    ] {
        assert_eq!(mesh.get_status(path).await.0, 400, "invalid range: {path}");
    }
}

#[tokio::test]
async fn the_pair_page_shows_the_reverse_pair_and_links_to_the_other_mesh() {
    let w = recent_window_start();
    // sjc has no IPv6 address: it is in the IPv4 Mesh only.
    let mesh = TestController::start_without_ipv6(
        &["ams", "fra", "sjc"],
        &["sjc"],
        ManualClock::at(shown_from(w)),
    )
    .await;
    // ams → fra is Healthy over IPv4, its reverse is Unreachable (one-way),
    // and over IPv6 ams → fra is Unreachable.
    let ams = window(
        "ams",
        w,
        vec![
            answered("fra", &times(10, 20.0)),
            unanswered("fra", 10).with(Family::Ipv6, Protocol::Tcp),
            answered("sjc", &times(10, 80.0)),
        ],
    );
    let fra = window("fra", w, vec![unanswered("ams", 10)]);
    mesh.transport.serve("ams", export_stream(&[ams], "a1"));
    mesh.transport.serve("fra", export_stream(&[fra], "f1"));
    mesh.collect().await;

    let pair = mesh.get_json("/api/pair?src=ams&dst=fra").await;
    assert_eq!(pair["forward"]["cell"]["state"], "healthy");
    assert_eq!(pair["reverse"]["source"], "fra");
    assert_eq!(pair["reverse"]["destination"], "ams");
    assert_eq!(pair["reverse"]["cell"]["state"], "unreachable");
    assert_eq!(
        pair["other_mesh"],
        json!({
            "family": "ipv6", "applicable": true, "state": "unreachable", "level": null,
            "p50_ms": null, "url": "/pair?src=ams&dst=fra&family=ipv6&protocol=tcp"
        })
    );
    // From the IPv6 side, the link leads back to IPv4.
    let v6 = mesh.get_json("/api/pair?src=ams&dst=fra&family=ipv6").await;
    assert_eq!(v6["forward"]["cell"]["state"], "unreachable");
    assert_eq!(v6["other_mesh"]["state"], "healthy");
    assert_eq!(
        v6["other_mesh"]["url"],
        "/pair?src=ams&dst=fra&family=ipv4&protocol=tcp"
    );
    // sjc has no IPv6: the other Mesh does not apply.
    let sjc = mesh.get_json("/api/pair?src=ams&dst=sjc").await;
    assert_eq!(sjc["other_mesh"]["applicable"], false);
    assert_eq!(sjc["other_mesh"]["state"], "not_applicable");

    // Every Pair's cell in the Matrix opens its panel.
    let (html, _) = mesh.get_text("/").await;
    let page = Html::parse_document(&html);
    let link = page
        .select(&sel(r#"td[data-src="ams"][data-dst="fra"] a.open"#))
        .next()
        .expect("the cell links to its Pair");
    assert_eq!(
        link.value().attr("href"),
        Some("/pair?src=ams&dst=fra&family=ipv4&protocol=tcp")
    );
    assert!(
        page.select(&sel(r#"td[data-src="ams"][data-dst="ams"] a"#))
            .next()
            .is_none(),
        "a Probe's own cell is not a Pair"
    );

    // The panel: the selected cell, the reverse Pair spelled out, and links.
    let (html, _) = mesh.get_text("/pair?src=ams&dst=fra").await;
    let page = Html::parse_document(&html);
    let selected: Vec<_> = page.select(&sel("td.sel")).collect();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].value().attr("data-src"), Some("ams"));
    assert_eq!(selected[0].value().attr("data-dst"), Some("fra"));
    let reverse = page
        .select(&sel(r#"aside [data-direction="reverse"] h3"#))
        .next()
        .map(text)
        .expect("reverse Pair section");
    assert!(
        reverse.contains("fra") && reverse.contains("ams") && reverse.contains("Unreachable"),
        "{reverse}"
    );
    let href = |css: &str| {
        page.select(&sel(css))
            .next()
            .and_then(|a| a.value().attr("href"))
            .map(str::to_string)
    };
    assert_eq!(
        href("aside a.other-mesh").as_deref(),
        Some("/pair?src=ams&dst=fra&family=ipv6&protocol=tcp")
    );
    let other = page
        .select(&sel("aside a.other-mesh"))
        .next()
        .map(text)
        .unwrap();
    assert!(
        other.contains("IPv6") && other.contains("Unreachable"),
        "{other}"
    );
    assert_eq!(
        href("aside a.swap").as_deref(),
        Some("/pair?src=fra&dst=ams&family=ipv4&protocol=tcp")
    );

    // Moving through Windows keeps the panel open.
    let steps: Vec<String> = page
        .select(&sel("nav.when a.step"))
        .filter_map(|a| a.value().attr("href").map(str::to_string))
        .collect();
    assert!(!steps.is_empty());
    assert!(
        steps
            .iter()
            .all(|h| h.starts_with("/pair?src=ams&dst=fra&family=ipv4&protocol=tcp&window=")),
        "{steps:?}"
    );
    let form = page.select(&sel("nav.when form")).next().unwrap();
    assert_eq!(form.value().attr("action"), Some("/pair"));
    assert_eq!(
        form.select(&sel(r#"input[name="src"]"#))
            .next()
            .and_then(|i| i.value().attr("value")),
        Some("ams")
    );

    // Not a Pair of configured Probes.
    assert_eq!(mesh.get_status("/api/pair?src=ams&dst=xyz").await.0, 404);
    assert_eq!(mesh.get_status("/pair?src=ams&dst=ams").await.0, 404);
}

#[tokio::test]
async fn the_pair_drilldown_is_a_constrained_tabbed_dialog_with_every_category_direct() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let ams = vec![with_lost_pings(
        window(
            "ams",
            w,
            vec![with_lost(answered("fra", &times(10, 20.0)), 1)],
        ),
        vec![lost("fra", Protocol::Tcp, w, 5_000, Some(33001))],
    )];
    let fra = vec![window("fra", w, vec![answered("ams", &times(10, 20.0))])];
    mesh.transport.serve("ams", export_stream(&ams, "a1"));
    mesh.transport.serve("fra", export_stream(&fra, "f1"));
    mesh.collect().await;

    let (html, _) = mesh.get_text("/pair?src=ams&dst=fra").await;
    let page = Html::parse_document(&html);
    let dialog = page
        .select(&sel("aside.pair-dialog"))
        .next()
        .expect("the drill-down is a dialog");
    assert_eq!(dialog.value().attr("role"), Some("dialog"));
    assert_eq!(dialog.value().attr("aria-modal"), Some("true"));
    let title_id = dialog.value().attr("aria-labelledby").unwrap();
    assert!(
        page.select(&sel(&format!("#{title_id}")))
            .next()
            .is_some_and(|h| text(h).contains("ams") && text(h).contains("fra")),
        "the dialog is labelled by the Pair title"
    );

    let tabs: Vec<(String, String, String, String)> = page
        .select(&sel(".pair-tabs [role=tab]"))
        .map(|t| {
            (
                t.value().attr("data-tab").unwrap().to_string(),
                text(t),
                t.value().attr("aria-controls").unwrap().to_string(),
                format!(
                    "{}|{}",
                    t.value().attr("aria-selected").unwrap_or(""),
                    t.value().attr("tabindex").unwrap_or("")
                ),
            )
        })
        .collect();
    assert_eq!(
        tabs.iter().map(|t| t.1.as_str()).collect::<Vec<_>>(),
        [
            "Summary Health",
            "Graphs",
            "History",
            "Reverse Pair",
            "Traces"
        ],
        "all five categories are tabs in one switcher"
    );
    assert_eq!(
        tabs.iter().map(|t| t.0.as_str()).collect::<Vec<_>>(),
        ["summary", "graphs", "history", "reverse", "traces"]
    );
    for (name, _, panel_id, state) in &tabs {
        let panel = page
            .select(&sel(&format!("#{panel_id}")))
            .next()
            .unwrap_or_else(|| panic!("no panel {panel_id} for {name}"));
        assert_eq!(panel.value().attr("role"), Some("tabpanel"));
        assert_eq!(
            panel.value().attr("aria-labelledby"),
            Some(format!("tab-{name}").as_str())
        );
        if name == "summary" {
            assert_eq!(state, "true|0", "Summary Health is selected first");
            assert!(panel.value().attr("hidden").is_none());
        } else {
            assert_eq!(state, "false|-1");
            assert_eq!(
                panel.value().attr("hidden"),
                Some(""),
                "{name} starts hidden, behind its tab"
            );
        }
    }

    // Close and the backdrop return to the Matrix; Swap and other Mesh stay in the dialog.
    let href = |css: &str| {
        page.select(&sel(css))
            .next()
            .and_then(|a| a.value().attr("href"))
            .map(str::to_string)
            .unwrap_or_else(|| panic!("no link {css}"))
    };
    let close = href("aside.pair-dialog a.close");
    assert_eq!(close, "/?family=ipv4&protocol=tcp");
    assert_eq!(href("aside.pair-dialog a.pair-backdrop"), close);
    assert!(href("aside.pair-dialog a.swap").starts_with("/pair?src=fra&dst=ams"));
    assert!(
        href("aside.pair-dialog a.other-mesh").starts_with("/pair?src=ams&dst=fra&family=ipv6")
    );

    // Summary Health answers is it bad/which direction/why without another category.
    let summary = page.select(&sel("#panel-summary")).next().unwrap();
    let s = text(summary);
    assert!(s.contains("This Pair") && s.contains("Reverse Pair"), "{s}");
    assert!(s.contains("ams") && s.contains("fra"), "{s}");
    assert_eq!(
        summary
            .select(&sel(r#"section.health[data-role="source"]"#))
            .count(),
        1
    );
    assert_eq!(
        summary
            .select(&sel(r#"section.health[data-role="destination"]"#))
            .count(),
        1
    );
    assert!(s.contains("Stale"), "{s}");
    assert!(
        s.contains("Host-suspect") && s.contains("Clock-suspect"),
        "{s}"
    );

    // Forward graphs stay in Graphs, forward lost Pings in History, reverse in Reverse Pair.
    let graphs = page.select(&sel("#panel-graphs")).next().unwrap();
    assert_eq!(
        graphs
            .select(&sel(
                r#"section.dir[data-direction="forward"] figure.chart"#
            ))
            .count(),
        1
    );
    assert_eq!(
        graphs
            .select(&sel(r#"section.dir[data-direction="reverse"]"#))
            .count(),
        0
    );
    let history = page.select(&sel("#panel-history")).next().unwrap();
    assert_eq!(
        history
            .select(&sel(
                r#"section.dir[data-direction="forward"] table.lost tbody tr"#
            ))
            .count(),
        1
    );
    assert_eq!(
        history.select(&sel("figure.chart, .trace-list")).count(),
        0,
        "History does not repeat charts or traces"
    );
    let reverse = page.select(&sel("#panel-reverse")).next().unwrap();
    assert_eq!(
        reverse
            .select(&sel(
                r#"section.dir[data-direction="reverse"] figure.chart"#
            ))
            .count(),
        1
    );
    assert_eq!(
        reverse
            .select(&sel(
                r#"section.dir[data-direction="reverse"] table.lost tbody tr"#
            ))
            .count(),
        0
    );
    // Enlarged reverse charts are owned by Reverse Pair: a #graph-reverse-*
    // zoom or deep link must not select Graphs and hide the viewer.
    assert_eq!(
        graphs
            .select(&sel(r#"#graph-forward-tcp"#))
            .next()
            .and_then(|v| v.value().attr("role")),
        Some("dialog"),
        "the forward graph viewer stays in Graphs"
    );
    assert_eq!(
        reverse
            .select(&sel(r#"#graph-reverse-tcp"#))
            .next()
            .and_then(|v| v.value().attr("role")),
        Some("dialog"),
        "the reverse graph viewer stays in Reverse Pair"
    );
    assert_eq!(
        reverse
            .select(&sel(r##"a.chart-zoom[href="#graph-reverse-tcp"]"##))
            .count(),
        1,
        "the reverse chart's zoom control targets its viewer in Reverse Pair"
    );
    assert_eq!(
        graphs.select(&sel("#graph-reverse-tcp")).count(),
        0,
        "Reverse Pair's graph viewer is not in the Graphs panel"
    );

    let traces = page.select(&sel("#panel-traces")).next().unwrap();
    assert!(
        traces
            .select(&sel("section.traces#traces"))
            .next()
            .is_some()
    );
    assert!(text(traces).contains("Traces"));

    // The shared range control is in the header and kept in links (issue 32).
    assert_eq!(
        page.select(&sel(
            "aside.pair-dialog nav.seg[aria-label=\"Pair history range\"]"
        ))
        .count(),
        1
    );
}

/// Issue #50: archived enlarged viewers step through Windows with all graph
/// context preserved, and the newest archived Window never silently becomes
/// Live.
#[tokio::test]
async fn archived_pair_viewer_steps_windows_without_losing_graph_context() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let w = now - now.rem_euclid(60);
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let mut ams_windows = Vec::new();
    let mut fra_windows = Vec::new();
    for start in [w - 120, w - 60, w] {
        ams_windows.push(window(
            "ams",
            start,
            vec![answered("fra", &times(10, 20.0))],
        ));
        fra_windows.push(window(
            "fra",
            start,
            vec![answered("ams", &times(10, 20.0))],
        ));
    }
    mesh.transport
        .serve("ams", export_stream(&ams_windows, "a2"));
    mesh.transport
        .serve("fra", export_stream(&fra_windows, "f2"));
    mesh.collect().await;

    let middle = w - 60;
    let (html, _) = mesh
        .get_text(&format!("/pair?src=ams&dst=fra&range=24h&window={middle}"))
        .await;
    let page = Html::parse_document(&html);
    assert!(
        page.select(&sel(r#"meta[http-equiv="refresh"]"#))
            .next()
            .is_none()
    );
    assert!(
        page.select(&sel(r#"meta[name="pingmesh-refresh"]"#))
            .next()
            .is_none(),
        "archived pages do not refresh"
    );
    let fwd = page.select(&sel("#graph-forward-tcp")).next().unwrap();
    assert_eq!(fwd.value().attr("data-archived"), Some("true"));
    assert_eq!(
        fwd.value().attr("data-window-start"),
        Some(middle.to_string().as_str())
    );
    let older = fwd.select(&sel("a.graph-step.older")).next().unwrap();
    assert_eq!(
        older.value().attr("href"),
        Some(
            format!(
                "/pair?src=ams&dst=fra&family=ipv4&protocol=tcp&window={}&range=24h#graph-forward-tcp",
                w - 120
            )
            .as_str()
        )
    );
    let newer = fwd.select(&sel("a.graph-step.newer")).next().unwrap();
    assert_eq!(
        newer.value().attr("href"),
        Some(
            format!(
                "/pair?src=ams&dst=fra&family=ipv4&protocol=tcp&window={w}&range=24h#graph-forward-tcp"
            )
            .as_str()
        )
    );
    // Reverse Pair's viewer stays in Reverse Pair and keeps its own hash.
    let rev = page.select(&sel("#graph-reverse-tcp")).next().unwrap();
    assert_eq!(
        rev.select(&sel("a.graph-step.older"))
            .next()
            .unwrap()
            .value()
            .attr("href"),
        Some(
            format!(
                "/pair?src=ams&dst=fra&family=ipv4&protocol=tcp&window={}&range=24h#graph-reverse-tcp",
                w - 120
            )
            .as_str()
        )
    );
    // Every generated archive/range link keeps exactly one window=.
    for a in page.select(&sel(".graph-viewer a.graph-step[href]")) {
        let href = a.value().attr("href").unwrap();
        assert!(href.contains("window="), "{href}");
        assert_eq!(href.matches("window=").count(), 1, "{href}");
        assert!(!href.contains("&&"), "{href}");
    }
    for a in fwd.select(&sel(r#"nav[aria-label="Enlarged graph history range"] a"#)) {
        let href = a.value().attr("href").unwrap();
        assert!(href.contains(&format!("window={middle}")), "{href}");
        assert!(href.ends_with("#graph-forward-tcp"), "{href}");
    }

    // At the newest archived Window the newer control is a disabled
    // boundary, never a link that drops window= and switches to Live.
    let (html_new, _) = mesh
        .get_text(&format!("/pair?src=ams&dst=fra&range=24h&window={w}"))
        .await;
    let page_new = Html::parse_document(&html_new);
    let newest = page_new.select(&sel("#graph-forward-tcp")).next().unwrap();
    assert_eq!(newest.select(&sel("a.graph-step.newer[href]")).count(), 0);
    let boundary = newest.select(&sel(".graph-step.newer")).next().unwrap();
    assert_eq!(boundary.value().attr("aria-disabled"), Some("true"));
    assert!(
        boundary
            .text()
            .collect::<String>()
            .contains("Newest archived Window"),
        "{}",
        boundary.text().collect::<String>()
    );
    for a in page_new.select(&sel(".graph-viewer a.graph-step[href]")) {
        let href = a.value().attr("href").unwrap();
        assert!(
            href.contains("window="),
            "archive controls never drop the Window: {href}"
        );
    }

    // Stepping into an archived Window whose selected range has no rows for
    // the selected protocol still keeps the selected enlarged graph open
    // (an honest empty/stale chart) and its navigation controls.
    let (html_gap, _) = mesh
        .get_text(&format!(
            "/pair?src=ams&dst=fra&range=24h&window={}",
            w - 180
        ))
        .await;
    let page_gap = Html::parse_document(&html_gap);
    let gap_viewer = page_gap
        .select(&sel("#graph-forward-tcp"))
        .next()
        .expect("no-data archived Window keeps the selected chart");
    let gap_large = gap_viewer
        .select(&sel(".chart-large svg"))
        .next()
        .expect("server-rendered enlarged SVG is present for the placeholder chart");
    assert_eq!(gap_large.value().attr("data-placeholder"), Some("true"));
    assert_eq!(
        gap_large
            .value()
            .attr("data-received-windows")
            .map(str::len),
        Some(1440),
        "hover gets per-Window Stale/no-data flags"
    );
    assert!(
        gap_large.select(&sel("path.p50")).next().is_none(),
        "placeholder invents no p50 path"
    );
    assert!(
        gap_large.select(&sel("rect.loss")).next().is_none(),
        "placeholder invents no loss bars"
    );
    assert!(
        gap_large.select(&sel("line.baseline")).next().is_none(),
        "placeholder invents no Baseline"
    );
    assert!(
        gap_large.select(&sel("rect.stale")).next().is_some(),
        "no rows and no received Windows show Stale hatching"
    );
    assert!(
        gap_large
            .value()
            .attr("aria-label")
            .unwrap()
            .contains("no Pings measured"),
        "placeholder accessible name says nothing was measured"
    );
    let gap_caption = gap_viewer
        .select(&sel(".chart-large .graph-caption"))
        .next()
        .unwrap();
    assert!(
        text(gap_caption).contains("no Pings measured") && !text(gap_caption).contains("0 lost"),
        "placeholder caption reports no measurements, not zero loss: {}",
        text(gap_caption)
    );
    let gap_newer = gap_viewer
        .select(&sel("a.graph-step.newer[href]"))
        .next()
        .expect("newer Window remains reachable from a no-data Window");
    assert!(
        gap_newer
            .value()
            .attr("href")
            .unwrap()
            .contains(&format!("window={}", w - 120)),
        "newer step returns to the populated Window"
    );

    // A selected protocol with no rows while another protocol delivered in
    // the range still gets an honest no-data placeholder (not Stale), and
    // its STAMP delay viewer exists too so archived stepping never dead-ends.
    let (html_stamp, _) = mesh
        .get_text(&format!(
            "/pair?src=ams&dst=fra&range=24h&window={middle}&protocol=stamp"
        ))
        .await;
    let page_stamp = Html::parse_document(&html_stamp);
    let stamp_gap = page_stamp
        .select(&sel("#graph-forward-stamp .chart-large svg"))
        .next()
        .expect("selected protocol placeholder chart");
    assert_eq!(stamp_gap.value().attr("data-placeholder"), Some("true"));
    let bits = stamp_gap.value().attr("data-received-windows").unwrap();
    assert_eq!(bits.len(), 1440);
    assert!(
        bits.contains('1') && bits.contains('0'),
        "placeholder distinguishes received no-data Windows from Stale ones"
    );
    assert!(
        page_stamp
            .select(&sel("#graph-forward-stamp-delay .chart-large svg"))
            .next()
            .is_some(),
        "selected STAMP delay viewer stays rendered for archived navigation"
    );
    let stamp_gap_caption = page_stamp
        .select(&sel("#graph-forward-stamp .chart-large .graph-caption"))
        .next()
        .unwrap();
    assert!(
        text(stamp_gap_caption).contains("no Pings measured"),
        "{}",
        text(stamp_gap_caption)
    );
}

/// Issue #50: Left Arrow at the oldest retention boundary stops rather than
/// wrapping; the boundary control is a disabled marker, not a dead link.
#[tokio::test]
async fn archived_viewer_stops_at_the_oldest_history_boundary() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let cur = now - now.rem_euclid(60);
    // Keep the fixture inside ClickHouse's real-time 90-day TTL.
    let oldest = cur - (90 * 24 * 60 - 4) * 60;
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(cur))).await;
    mesh.transport.serve(
        "ams",
        export_stream(
            &[window(
                "ams",
                oldest,
                vec![answered("fra", &times(10, 20.0))],
            )],
            "a1",
        ),
    );
    mesh.transport.serve(
        "fra",
        export_stream(
            &[window(
                "fra",
                oldest,
                vec![answered("ams", &times(10, 20.0))],
            )],
            "f1",
        ),
    );
    mesh.collect().await;
    let (html, _) = mesh
        .get_text(&format!("/pair?src=ams&dst=fra&range=2h&window={oldest}"))
        .await;
    let page = Html::parse_document(&html);
    let viewer = page
        .select(&sel("#graph-forward-tcp"))
        .next()
        .expect("the old Window still has a chart");
    assert_eq!(viewer.select(&sel("a.graph-step.older[href]")).count(), 0);
    let boundary = viewer.select(&sel(".graph-step.older")).next().unwrap();
    assert_eq!(boundary.value().attr("aria-disabled"), Some("true"));
    assert!(
        boundary
            .text()
            .collect::<String>()
            .contains("Oldest archived Window")
    );
    let newer = viewer.select(&sel("a.graph-step.newer")).next().unwrap();
    assert!(
        newer
            .value()
            .attr("href")
            .unwrap()
            .contains(&format!("window={}", oldest + 60))
    );
}
