//! Seam 2: Matrix navigation. Past Windows, auto-refresh for wall screens,
//! and Metro order grouped by continent, observed through the Matrix JSON
//! and HTML.

mod support;

use scraper::{Html, Selector};
use serde_json::{Value, json};
use support::*;

fn sel(css: &str) -> Selector {
    Selector::parse(css).unwrap()
}

fn state(m: &Value, src: &str, dst: &str) -> (String, String) {
    let c = cell(m, src, dst);
    (
        c["state"].as_str().unwrap().to_string(),
        c["level"].as_str().unwrap_or_default().to_string(),
    )
}

fn st(state: &str, level: &str) -> (String, String) {
    (state.to_string(), level.to_string())
}

/// The `<meta http-equiv="refresh">` delay of a page, if it has one.
fn refresh_secs(page: &Html) -> Option<String> {
    page.select(&sel(r#"meta[http-equiv="refresh"]"#))
        .next()
        .map(|m| m.value().attr("content").unwrap().to_string())
}

fn link_with_text(page: &Html, text: &str) -> Option<String> {
    page.select(&sel("a"))
        .find(|a| a.text().collect::<String>().contains(text))
        .map(|a| a.value().attr("href").unwrap().to_string())
}

#[tokio::test]
async fn a_past_window_shows_the_states_as_they_were_then() {
    let w = recent_window_start();
    let agents = FakeAgents::default();
    let mesh = TestController::start_over(
        &["ams", "fra", "lhr"],
        ManualClock::at(shown_from(w)),
        &agents,
    )
    .await;
    // ams -> fra: 20 ms; then unreachable; then 50 ms with 1 of 31 lost
    // (red: loss over 2%, and p50 far over the 20 ms Baseline); then 50 ms
    // again, Healthy against a Baseline that now includes those 30 Pings.
    // fra is silent in Window w - 120 only.
    agents.finish(window(
        "ams",
        w - 180,
        vec![answered("fra", &times(10, 20.0))],
    ));
    agents.finish(window("ams", w - 120, vec![unanswered("fra", 10)]));
    agents.finish(window(
        "ams",
        w - 60,
        vec![with_lost(answered("fra", &times(30, 50.0)), 1)],
    ));
    agents.finish(window("ams", w, vec![answered("fra", &times(10, 50.0))]));
    for t in [w - 180, w - 60, w] {
        agents.finish(window("fra", t, vec![answered("ams", &[10.0])]));
    }
    for t in [w - 180, w - 120, w - 60, w] {
        agents.finish(window("lhr", t, vec![]));
    }
    mesh.collect().await;

    let latest = mesh.matrix().await;
    assert_eq!(latest["window_start"], w);
    assert_eq!(state(&latest, "ams", "fra"), st("healthy", ""));
    assert_eq!(cell(&latest, "ams", "fra")["baseline_ms"], 49.677);

    let then = mesh
        .get_json(&format!("/api/matrix?window={}", w - 60))
        .await;
    assert_eq!(then["window_start"], w - 60);
    assert_eq!(state(&then, "ams", "fra"), st("degraded", "red"));
    assert_eq!(cell(&then, "ams", "fra")["baseline_ms"], 19.978);
    assert_eq!(cell(&then, "ams", "fra")["sent"], 31);

    let outage = mesh
        .get_json(&format!("/api/matrix?window={}", w - 120))
        .await;
    assert_eq!(outage["window_start"], w - 120);
    assert_eq!(state(&outage, "ams", "fra"), st("unreachable", ""));
    assert_eq!(state(&outage, "fra", "ams"), st("stale", ""));
    assert_eq!(state(&outage, "fra", "lhr"), st("stale", ""));
    assert_eq!(state(&outage, "lhr", "fra"), st("no_data", ""));

    let first = mesh
        .get_json(&format!("/api/matrix?window={}", w - 180))
        .await;
    assert_eq!(state(&first, "ams", "fra"), st("healthy", ""));
    assert_eq!(cell(&first, "ams", "fra")["baseline_ms"], Value::Null);

    // The other Meshes and protocols take the Window too.
    let icmp = mesh
        .get_json(&format!("/api/matrix?protocol=icmp&window={}", w - 120))
        .await;
    assert_eq!(icmp["window_start"], w - 120);
    assert_eq!(state(&icmp, "fra", "ams"), st("stale", ""));

    // The HTML page shows the same past Window.
    let (html, _) = mesh
        .get_text(&format!("/?family=ipv4&protocol=tcp&window={}", w - 120))
        .await;
    let page = Html::parse_document(&html);
    let td = |src: &str, dst: &str| {
        page.select(&sel(&format!(r#"td[data-src="{src}"][data-dst="{dst}"]"#)))
            .next()
            .unwrap()
            .value()
            .attr("data-state")
            .unwrap()
            .to_string()
    };
    assert_eq!(td("ams", "fra"), "unreachable");
    assert_eq!(td("fra", "ams"), "stale");
    let time = page.select(&sel("p.window time")).next().unwrap();
    assert_eq!(time.value().attr("datetime"), Some(&*(w - 120).to_string()));
    // It says it is a past Window, steps a Window either way, and goes back
    // to the latest one.
    assert!(html.contains("Past Window"), "{html}");
    let earlier = link_with_text(&page, "Earlier").expect("an Earlier link");
    assert!(
        earlier.contains(&format!("window={}", w - 180)),
        "{earlier}"
    );
    let later = link_with_text(&page, "Later").expect("a Later link");
    assert!(later.contains(&format!("window={}", w - 60)), "{later}");
    let back = link_with_text(&page, "Latest").expect("a Latest link");
    assert!(!back.contains("window="), "{back}");
    // Switching Mesh or protocol stays on this Window.
    let icmp_link = link_with_text(&page, "ICMP").unwrap();
    assert!(
        icmp_link.contains(&format!("window={}", w - 120)),
        "{icmp_link}"
    );

    // The latest Window's page has no Later link.
    let (html, _) = mesh.get_text("/").await;
    let page = Html::parse_document(&html);
    assert!(link_with_text(&page, "Later").is_none());
    let earlier = link_with_text(&page, "Earlier").unwrap();
    assert!(earlier.contains(&format!("window={}", w - 60)), "{earlier}");
}

#[tokio::test]
async fn any_window_can_be_picked_by_its_utc_time() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;

    // 2026-12-19 10:05 UTC is Unix 1797674700 (date -u -d ... +%s). Any
    // second inside the minute picks that Window.
    for at in [
        "2026-12-19T10:05",
        "2026-12-19T10:05:00",
        "2026-12-19T10:05:59",
    ] {
        let m = mesh.get_json(&format!("/api/matrix?at={at}")).await;
        assert_eq!(m["window_start"], 1_797_674_700i64, "{at}");
    }

    // The HTML page has a form to pick a Window by UTC time, showing the
    // current one; submitting its value comes back to the same Window.
    let (html, _) = mesh.get_text("/?family=ipv6&protocol=icmp").await;
    let page = Html::parse_document(&html);
    let form = page.select(&sel("form")).next().expect("a Window form");
    assert_eq!(form.value().attr("method"), Some("get"));
    let input = form
        .select(&sel(r#"input[name="at"]"#))
        .next()
        .expect("an at input");
    let value = input.value().attr("value").unwrap();
    let hidden: Vec<(String, String)> = form
        .select(&sel(r#"input[type="hidden"]"#))
        .map(|i| {
            (
                i.value().attr("name").unwrap().to_string(),
                i.value().attr("value").unwrap().to_string(),
            )
        })
        .collect();
    assert!(hidden.contains(&("family".into(), "ipv6".into())));
    assert!(hidden.contains(&("protocol".into(), "icmp".into())));
    let m = mesh
        .get_json(&format!("/api/matrix?family=ipv6&protocol=icmp&at={value}"))
        .await;
    assert_eq!(m["window_start"], w);
    assert_eq!(m["family"], "ipv6");
}

#[tokio::test]
async fn windows_that_are_not_complete_or_not_windows_are_refused() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    for bad in [
        format!("window={}", w + 60),
        format!("window={}", w + 1),
        "window=soon".to_string(),
        "at=yesterday".to_string(),
        "at=2026-13-01T00:00".to_string(),
    ] {
        for path in ["/api/matrix", "/"] {
            let (status, body) = mesh.get_status(&format!("{path}?{bad}")).await;
            assert_eq!(status, 400, "{path}?{bad}: {body}");
        }
    }
    let (status, _) = mesh.get_status(&format!("/api/matrix?window={w}")).await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn the_live_page_refreshes_itself_every_window() {
    let w = recent_window_start();
    let clock = ManualClock::at(shown_from(w));
    let mesh = TestController::start(&["ams", "fra"], clock.clone()).await;

    // The next Window is shown 60 s after this one, so the page reloads
    // then: 60 s from the moment a Window is first shown, 50 s ten seconds
    // later, and 1 s in the last second.
    for (after, secs) in [(0, "60"), (10, "50"), (59, "1")] {
        clock.set(shown_from(w) + after);
        let (html, _) = mesh.get_text("/?family=ipv6").await;
        let page = Html::parse_document(&html);
        assert_eq!(refresh_secs(&page).as_deref(), Some(secs), "{after}s in");
        assert!(html.contains("Live"), "{html}");
    }
    // A past Window stays put.
    let (html, _) = mesh.get_text(&format!("/?window={}", w - 60)).await;
    assert_eq!(refresh_secs(&Html::parse_document(&html)), None);
    // Asking for the current Window by its start is a past-Window view too:
    // the link stays on that Window.
    let (html, _) = mesh.get_text(&format!("/?window={w}")).await;
    assert_eq!(refresh_secs(&Html::parse_document(&html)), None);
}

/// A mesh whose Probes have the given continents, in the given config order.
async fn grouped_mesh(
    continents: &[(&str, Option<&str>)],
    clock: ManualClock,
    agents: &FakeAgents,
) -> TestController {
    let metros: Vec<&str> = continents.iter().map(|(m, _)| *m).collect();
    TestController::start_over_with(&metros, clock, agents, |c| {
        for p in &mut c.probes {
            p.continent = continents
                .iter()
                .find(|(m, _)| *m == p.metro)
                .and_then(|(_, c)| c.map(str::to_string));
        }
    })
    .await
}

#[tokio::test]
async fn metros_are_grouped_by_continent_alphabetically_in_every_view() {
    let w = recent_window_start();
    let agents = FakeAgents::default();
    let continents = [
        ("ewr", Some("North America")),
        ("fra", Some("Europe")),
        ("sjc", Some("North America")),
        ("ams", Some("Europe")),
        ("zzz", None),
        ("sgp", Some("Asia")),
    ];
    let mesh = grouped_mesh(&continents, ManualClock::at(shown_from(w)), &agents).await;
    agents.finish(window("ams", w, vec![answered("fra", &[20.0])]));
    mesh.collect().await;

    // Continents in their canonical order, Metros alphabetical within
    // each; Metros with no continent last.
    let order = ["ewr", "sjc", "ams", "fra", "sgp", "zzz"];
    let groups = json!([
        { "continent": "North America", "probes": ["ewr", "sjc"] },
        { "continent": "Europe", "probes": ["ams", "fra"] },
        { "continent": "Asia", "probes": ["sgp"] },
        { "continent": null, "probes": ["zzz"] },
    ]);
    for q in [
        "",
        "?family=ipv6",
        "?protocol=icmp",
        &format!("?family=ipv6&protocol=payload&window={}", w - 60),
    ] {
        let m = mesh.get_json(&format!("/api/matrix{q}")).await;
        assert_eq!(m["probes"], json!(order), "{q}");
        assert_eq!(m["groups"], groups, "{q}");
        let rows: Vec<&str> = m["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["source"].as_str().unwrap())
            .collect();
        assert_eq!(rows, order, "{q}");
        for r in m["rows"].as_array().unwrap() {
            let cols: Vec<&str> = r["cells"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["destination"].as_str().unwrap())
                .collect();
            assert_eq!(cols, order, "{q}");
        }
        if q.is_empty() {
            // Cells move with their Probes: ams is row 2, fra column 3.
            assert_eq!(m["rows"][2]["source"], "ams");
            assert_eq!(m["rows"][2]["cells"][3]["destination"], "fra");
            assert_eq!(m["rows"][2]["cells"][3]["state"], "healthy");
        }

        let (html, _) = mesh.get_text(&format!("/{q}")).await;
        let page = Html::parse_document(&html);
        let heads: Vec<String> = page
            .select(&sel("thead th[data-dst]"))
            .map(|t| t.value().attr("data-dst").unwrap().to_string())
            .collect();
        assert_eq!(heads, order, "{q}");
        let row_heads: Vec<String> = page
            .select(&sel("tbody th[data-src]"))
            .map(|t| t.value().attr("data-src").unwrap().to_string())
            .collect();
        assert_eq!(row_heads, order, "{q}");
        // A header row names each continent over its Metros' columns.
        let bands: Vec<(String, String)> = page
            .select(&sel("thead tr.continents th[data-continent]"))
            .map(|t| {
                (
                    t.text().collect::<String>().trim().to_string(),
                    t.value().attr("colspan").unwrap_or("1").to_string(),
                )
            })
            .collect();
        assert_eq!(
            bands,
            [
                ("North America", "2"),
                ("Europe", "2"),
                ("Asia", "1"),
                ("Other", "1")
            ]
            .map(|(a, b)| (a.to_string(), b.to_string())),
            "{q}"
        );
    }
}

#[tokio::test]
async fn differently_ordered_configs_draw_the_same_views() {
    let w = recent_window_start();
    let agents = FakeAgents::default();
    agents.finish(window("ams", w, vec![answered("fra", &[20.0])]));
    let original = [
        ("ewr", Some("North America")),
        ("fra", Some("Europe")),
        ("sjc", Some("North America")),
        ("ams", Some("Europe")),
        ("zzz", None),
        ("sgp", Some("Asia")),
    ];
    let scrambled = [
        ("fra", Some("Europe")),
        ("sgp", Some("Asia")),
        ("zzz", None),
        ("sjc", Some("North America")),
        ("ams", Some("Europe")),
        ("ewr", Some("North America")),
    ];
    let a = grouped_mesh(&original, ManualClock::at(shown_from(w)), &agents).await;
    let b = grouped_mesh(&scrambled, ManualClock::at(shown_from(w)), &agents).await;
    a.collect().await;
    b.collect().await;

    let expected = ["ewr", "sjc", "ams", "fra", "sgp", "zzz"];
    let groups = json!([
        { "continent": "North America", "probes": ["ewr", "sjc"] },
        { "continent": "Europe", "probes": ["ams", "fra"] },
        { "continent": "Asia", "probes": ["sgp"] },
        { "continent": null, "probes": ["zzz"] },
    ]);

    // The Matrix JSON is byte-for-byte the same, whatever order the config
    // listed the Probes and continents in.
    let ma = a.get_json("/api/matrix").await;
    let mb = b.get_json("/api/matrix").await;
    assert_eq!(ma, mb);
    assert_eq!(mb["probes"], json!(expected));
    assert_eq!(mb["groups"], groups);

    // The Probe list, map model and Triage thumbnail agree too.
    assert_eq!(probe_metros(&a.probe_list().await), expected);
    assert_eq!(probe_metros(&b.probe_list().await), expected);
    assert_eq!(a.get_json("/api/map").await, b.get_json("/api/map").await);
    let map = b.get_json("/api/map").await;
    let map_metros: Vec<&str> = map["metros"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["metro"].as_str().unwrap())
        .collect();
    assert_eq!(map_metros, expected);
    assert_eq!(
        b.get_json("/api/problems").await["thumbnail"]["probes"],
        json!(expected)
    );

    // And the HTML views render the same columns, rows, bands and Metro
    // list order, not just the same JSON.
    for mesh in [&a, &b] {
        let (html, _) = mesh.get_text("/").await;
        let page = Html::parse_document(&html);
        let heads: Vec<String> = page
            .select(&sel("thead th[data-dst]"))
            .map(|t| t.value().attr("data-dst").unwrap().to_string())
            .collect();
        assert_eq!(heads, expected);
        let row_heads: Vec<String> = page
            .select(&sel("tbody th[data-src]"))
            .map(|t| t.value().attr("data-src").unwrap().to_string())
            .collect();
        assert_eq!(row_heads, expected);
        let bands: Vec<String> = page
            .select(&sel("thead tr.continents th[data-continent]"))
            .map(|t| t.value().attr("data-continent").unwrap().to_string())
            .collect();
        assert_eq!(bands, ["North America", "Europe", "Asia", "Other"]);

        let (map_html, _) = mesh.get_text("/map").await;
        let map_page = Html::parse_document(&map_html);
        let groups: Vec<String> = map_page
            .select(&sel(".metro-list h3"))
            .map(|h| h.text().collect::<String>().trim().to_string())
            .collect();
        assert_eq!(groups, ["North America", "Europe", "Asia", "Other"]);
    }
}

#[tokio::test]
async fn whitespace_around_a_continent_is_trimmed_in_every_view() {
    let w = recent_window_start();
    let agents = FakeAgents::default();
    agents.finish(window("ams", w, vec![answered("fra", &[20.0])]));
    let mesh = grouped_mesh(
        &[
            ("fra", Some(" Europe ")),
            ("ewr", Some(" North America ")),
            ("ams", Some("Europe")),
            ("zzz", None),
        ],
        ManualClock::at(shown_from(w)),
        &agents,
    )
    .await;
    mesh.collect().await;

    let expected = ["ewr", "ams", "fra", "zzz"];
    let m = mesh.matrix().await;
    assert_eq!(m["probes"], json!(expected));
    assert_eq!(
        m["groups"],
        json!([
            { "continent": "North America", "probes": ["ewr"] },
            { "continent": "Europe", "probes": ["ams", "fra"] },
            { "continent": null, "probes": ["zzz"] },
        ])
    );

    let map = mesh.get_json("/api/map").await;
    let metros: Vec<&str> = map["metros"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["metro"].as_str().unwrap())
        .collect();
    assert_eq!(metros, expected);
    let continents: Vec<Value> = map["metros"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["continent"].clone())
        .collect();
    assert_eq!(
        continents,
        [
            json!("North America"),
            json!("Europe"),
            json!("Europe"),
            Value::Null,
        ]
    );

    let (html, _) = mesh.get_text("/map").await;
    let page = Html::parse_document(&html);
    let groups: Vec<String> = page
        .select(&sel(".metro-list h3"))
        .map(|h| h.text().collect::<String>().trim().to_string())
        .collect();
    assert_eq!(groups, ["North America", "Europe", "Other"]);
}

#[test]
fn a_probe_s_continent_comes_from_the_config_file() {
    let config = pingmesh_controller::config::ControllerConfig::from_toml(
        r#"
[http]
bind = "127.0.0.1:0"

[clickhouse]
url = "http://127.0.0.1:8123"
database = "pingmesh"

[[probes]]
metro = "fra"
address = "root@fra.test"
continent = "Europe"

[[probes]]
metro = "ewr"
address = "root@ewr.test"
"#,
    )
    .unwrap();
    assert_eq!(config.probes[0].continent.as_deref(), Some("Europe"));
    assert_eq!(config.probes[1].continent, None);
}
