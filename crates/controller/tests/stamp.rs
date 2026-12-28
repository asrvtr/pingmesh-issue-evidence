//! STAMP, the fourth protocol (ticket 24), at Seam 2: a Controller that
//! knows it before any Agent sends it. The exports below are written the
//! way a version 2 Agent will print them; no Agent does yet.
//!
//! The Matrix, the Pair page, the Map and Triage offer STAMP next to TCP,
//! ICMP and Payload; TCP stays the default view; with no STAMP Windows
//! stored, choosing STAMP shows an empty view, not an error.

mod support;

use pingmesh_controller::config::ControllerConfig;
use pingmesh_export::{Family, LossDirection, LostCause, LostPing, Protocol};
use scraper::{Html, Selector};
use support::alerts::WebhookReceiver;
use support::*;

fn stamp(p: pingmesh_export::PairWindow) -> pingmesh_export::PairWindow {
    p.with(Family::Ipv4, Protocol::Stamp)
}

fn sel(css: &str) -> Selector {
    Selector::parse(css).unwrap()
}

/// The `href` of the link `text` in the page's Mesh and protocol switches.
fn switch_link(page: &Html, text: &str) -> String {
    page.select(&sel("nav.seg a"))
        .find(|a| a.text().collect::<String>() == text)
        .unwrap_or_else(|| panic!("no {text} link in a switch"))
        .value()
        .attr("href")
        .unwrap()
        .to_string()
}

fn current(page: &Html) -> Vec<String> {
    page.select(&sel(r#"[aria-current="page"]"#))
        .map(|e| e.text().collect())
        .collect()
}

#[tokio::test]
async fn stamp_pairs_from_a_version_2_export_show_in_the_matrix_pair_page_and_map_while_tcp_stays_the_default()
 {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra", "lhr"], ManualClock::at(shown_from(w))).await;
    // ams → fra: TCP at 20 ms, STAMP at 30 ms, both clean. ams → lhr: TCP
    // clean, STAMP loses 3 of 60 (5%: red). One of those lost Pings is
    // recorded.
    let mut ams = window(
        "ams",
        w,
        vec![
            answered("fra", &times(60, 20.0)),
            answered("lhr", &times(60, 8.0)),
            stamp(answered("fra", &times(60, 30.0))),
            stamp(with_lost(answered("lhr", &times(57, 9.0)), 3)),
        ],
    );
    ams.lost_pings.push(LostPing {
        at_ms: (w + 5) * 1000,
        dst: "lhr".into(),
        family: Family::Ipv4,
        protocol: Protocol::Stamp,
        src_port: Some(40001),
        cause: Some(LostCause::Timeout),
        direction: None,
    });
    assert_eq!(ams.version, 2, "a version 2 export");
    mesh.transport.serve("ams", export_stream(&[ams], "a1"));
    mesh.transport.serve(
        "fra",
        export_stream(
            &[window("fra", w, vec![answered("ams", &times(60, 12.0))])],
            "f1",
        ),
    );
    mesh.collect().await;

    // TCP is still the default view, and judged on TCP alone.
    let m = mesh.get_json("/api/matrix").await;
    assert_eq!(m["protocol"], "tcp");
    assert_close(&cell(&m, "ams", "fra")["p50_ms"], 20.0, 3.0);
    assert_eq!(cell(&m, "ams", "lhr")["state"], "healthy");

    // The STAMP Matrix.
    let m = mesh.get_json("/api/matrix?protocol=stamp").await;
    assert_eq!(m["protocol"], "stamp");
    let fra = cell(&m, "ams", "fra");
    assert_eq!(fra["state"], "healthy");
    assert_close(&fra["p50_ms"], 30.0, 3.0);
    let lhr = cell(&m, "ams", "lhr");
    assert_eq!(
        (&lhr["state"], &lhr["level"], &lhr["sent"], &lhr["answered"]),
        (&"degraded".into(), &"red".into(), &60.into(), &57.into())
    );

    // The protocol switch leads to it, and says which one is shown.
    let (html, _) = mesh.get_text("/").await;
    let page = Html::parse_document(&html);
    assert_eq!(current(&page), ["Matrix", "IPv4", "TCP"]);
    let (html, _) = mesh.get_text(&switch_link(&page, "STAMP")).await;
    let page = Html::parse_document(&html);
    assert_eq!(current(&page), ["Matrix", "IPv4", "STAMP"]);
    let state_of = |dst: &str| {
        page.select(&sel(&format!(r#"td[data-src="ams"][data-dst="{dst}"]"#)))
            .next()
            .unwrap()
            .value()
            .attr("data-state")
            .unwrap()
            .to_string()
    };
    assert_eq!(
        (state_of("fra"), state_of("lhr")),
        ("healthy".into(), "degraded".into())
    );

    // The Pair page: STAMP is one of the protocols with history, its
    // lost Ping is listed, and the page itself can be opened on it.
    let pair = mesh
        .get_json("/api/pair?src=ams&dst=lhr&protocol=stamp")
        .await;
    assert_eq!(pair["protocol"], "stamp");
    assert_eq!(pair["forward"]["cell"]["state"], "degraded");
    let names: Vec<&str> = pair["forward"]["protocols"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["protocol"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["tcp", "stamp"]);
    let lost = &pair["forward"]["lost_pings"]["recent"];
    assert_eq!(
        (
            &lost[0]["protocol"],
            &lost[0]["src_port"],
            &lost[0]["cause"]
        ),
        (&"stamp".into(), &40001.into(), &"timeout".into())
    );
    let (html, _) = mesh.get_text("/pair?src=ams&dst=lhr&protocol=stamp").await;
    let page = Html::parse_document(&html);
    assert!(
        page.select(&sel(r#"figure.chart[data-protocol="stamp"]"#))
            .next()
            .is_some(),
        "a STAMP chart on the Pair page"
    );
    assert!(
        current(&page).contains(&"STAMP".to_string()),
        "{:?}",
        current(&page)
    );
    // The Pair page opened on TCP is still the default.
    let pair = mesh.get_json("/api/pair?src=ams&dst=lhr").await;
    assert_eq!(pair["protocol"], "tcp");

    // The Map.
    let map = mesh
        .get_json("/api/map?protocol=stamp&metro=ams&dir=from")
        .await;
    assert_eq!(map["protocol"], "stamp");
    let peer = |id: &str| {
        map["peers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["metro"] == id)
            .unwrap_or_else(|| panic!("no peer {id} in {map}"))
    };
    assert_eq!(peer("fra")["state"], "healthy");
    assert_eq!(
        (&peer("lhr")["state"], &peer("lhr")["level"]),
        (&"degraded".into(), &"red".into())
    );
    let (html, _) = mesh.get_text("/map?protocol=stamp&metro=ams").await;
    let page = Html::parse_document(&html);
    assert_eq!(current(&page), ["Map", "IPv4", "STAMP", "From ams"]);
    let (html, _) = mesh.get_text("/map").await;
    let page = Html::parse_document(&html);
    assert!(
        switch_link(&page, "STAMP").contains("protocol=stamp"),
        "the Map offers STAMP"
    );

    // Triage has the protocol switch too (and its Range switch offers Now).
    let (html, _) = mesh.get_text("/triage?protocol=stamp").await;
    let page = Html::parse_document(&html);
    assert_eq!(current(&page), ["Triage", "IPv4", "STAMP", "Now"]);
    // The 24-hour Triage view has the same four-protocol switch.
    let (html, _) = mesh.get_text("/triage?range=24h&protocol=stamp").await;
    let page = Html::parse_document(&html);
    assert!(
        switch_link(&page, "STAMP").contains("protocol=stamp"),
        "the 24h Triage view offers STAMP"
    );
    assert_eq!(current(&page), ["Triage", "IPv4", "STAMP", "24h"]);
}

#[tokio::test]
async fn with_no_agent_upgraded_choosing_stamp_shows_an_empty_view_not_an_error() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    // Both Agents still export TCP only.
    mesh.transport.serve(
        "ams",
        export_stream(
            &[window("ams", w, vec![answered("fra", &times(60, 20.0))])],
            "a1",
        ),
    );
    mesh.transport.serve(
        "fra",
        export_stream(
            &[window("fra", w, vec![answered("ams", &times(60, 20.0))])],
            "f1",
        ),
    );
    mesh.collect().await;

    let m = mesh.get_json("/api/matrix?protocol=stamp").await;
    assert_eq!(m["protocol"], "stamp");
    for (src, dst) in [("ams", "fra"), ("fra", "ams")] {
        let c = cell(&m, src, dst);
        assert_eq!(c["state"], "no_data", "{src} -> {dst}: {c}");
        assert!(c["p50_ms"].is_null(), "{c}");
    }
    let (html, _) = mesh.get_text("/?protocol=stamp").await;
    let page = Html::parse_document(&html);
    assert_eq!(current(&page), ["Matrix", "IPv4", "STAMP"]);
    assert_eq!(
        page.select(&sel(r#"td[data-src="ams"][data-dst="fra"]"#))
            .next()
            .unwrap()
            .value()
            .attr("data-state"),
        Some("no_data")
    );
    // The Pair page, the Map and Triage are empty too.
    let pair = mesh
        .get_json("/api/pair?src=ams&dst=fra&protocol=stamp")
        .await;
    assert_eq!(pair["forward"]["cell"]["state"], "no_data");
    let names: Vec<&str> = pair["forward"]["protocols"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["protocol"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["tcp"]);
    for path in [
        "/pair?src=ams&dst=fra&protocol=stamp",
        "/map?protocol=stamp",
        "/api/map?protocol=stamp",
        "/triage?protocol=stamp",
        "/api/problems?protocol=stamp",
        "/?protocol=stamp&family=ipv6",
    ] {
        let (status, body) = mesh.get_status(path).await;
        assert_eq!(status, 200, "{path}: {body}");
    }
    // And TCP is untouched.
    assert_eq!(cell(&mesh.matrix().await, "ams", "fra")["state"], "healthy");
}

#[tokio::test]
async fn a_protocol_name_nobody_knows_is_a_bad_request_not_an_empty_view() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    for path in [
        "/api/matrix?protocol=sctp",
        "/?protocol=sctp",
        "/api/pair?src=ams&dst=fra&protocol=sctp",
        "/pair?src=ams&dst=fra&protocol=sctp",
        "/api/map?protocol=sctp",
        "/map?protocol=sctp",
        "/api/problems?protocol=sctp",
        "/triage?protocol=sctp",
        "/api/episodes?protocol=sctp",
        "/triage?range=24h&protocol=sctp",
        // The name the fallback goes by is not a protocol either.
        "/api/matrix?protocol=unknown",
    ] {
        let (status, body) = mesh.get_status(path).await;
        assert_eq!(status, 400, "{path}: {body}");
    }
}

#[tokio::test]
async fn the_primary_records_transitions_of_the_stamp_mesh() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let primary = TestController::start_over_with(
        &["ams", "fra"],
        ManualClock::at(shown_from(w0)),
        &agents,
        |c| c.primary = true,
    )
    .await;
    // STAMP from ams → fra is clean, then loses 3 of 60 (red).
    for k in 0..2 {
        let pair = if k == 0 {
            stamp(answered("fra", &times(60, 30.0)))
        } else {
            stamp(with_lost(answered("fra", &times(57, 30.0)), 3))
        };
        agents.finish(window("ams", w0 + 60 * k, vec![pair]));
        primary.clock.set(shown_from(w0 + 60 * k));
        primary.collect().await;
    }
    assert_eq!(
        primary.transitions().await,
        vec![Transition {
            protocol: "stamp".into(),
            ..Transition::tcp4("ams", "fra", "healthy", "degraded", w0 + 60)
        }]
    );
}

/// Every Probe finishes Window `k` with clean TCP Pairs to the others;
/// ams → fra also has STAMP Pings, 3 of 20 lost in the Windows that are
/// `bad`.
async fn five_probes_one_bad_stamp_pair(
    protocols: &[Protocol],
    bad: std::ops::Range<i64>,
) -> (TestController, WebhookReceiver, i64) {
    const PROBES: [&str; 5] = ["ams", "fra", "sjc", "nrt", "syd"];
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c =
        TestController::start_over_with(&PROBES, ManualClock::at(shown_from(w0)), &agents, |c| {
            c.primary = true;
            c.alerts.protocols = protocols.to_vec();
            c.alerts
                .webhooks
                .push(hooks.webhook("ops", pingmesh_controller::config::WebhookFormat::Json));
        })
        .await;
    for k in 0..bad.end {
        for src in PROBES {
            let mut pairs: Vec<_> = PROBES
                .iter()
                .filter(|d| **d != src)
                .map(|d| answered(d, &times(60, 10.0)))
                .collect();
            if src == "ams" {
                let lost = if bad.contains(&k) { 3 } else { 0 };
                pairs.push(stamp(with_lost(
                    answered("fra", &times(20 - lost as usize, 30.0)),
                    lost,
                )));
            }
            agents.finish(window(src, w0 + 60 * k, pairs));
        }
        c.clock.set(shown_from(w0 + 60 * k));
        c.collect().await;
    }
    (c, hooks, w0)
}

#[tokio::test]
async fn stamp_can_be_named_in_the_alert_protocols_and_then_a_bad_stamp_pair_alerts() {
    let (_c, hooks, w0) =
        five_probes_one_bad_stamp_pair(&[Protocol::Tcp, Protocol::Stamp], 0..3).await;
    let events = hooks.json("ops");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["status"], "firing");
    assert_eq!(events[0]["protocol"], "stamp");
    assert_eq!(events[0]["id"], format!("ipv4/stamp/pair:ams>fra@{w0}"));
}

#[tokio::test]
async fn stamp_alerts_by_default_and_stays_quiet_when_left_out_of_the_alert_protocols() {
    let defaults = ControllerConfig::from_toml(
        "[http]\nbind = \"127.0.0.1:8080\"\n[clickhouse]\nurl = \"http://127.0.0.1:8123\"\ndatabase = \"pingmesh\"\n",
    )
    .unwrap();
    assert_eq!(defaults.alerts.protocols, [Protocol::Tcp, Protocol::Stamp]);

    let (_c, hooks, _w0) = five_probes_one_bad_stamp_pair(&[Protocol::Tcp], 0..4).await;
    assert_eq!(hooks.json("ops"), Vec::<serde_json::Value>::new());
}

#[tokio::test]
async fn a_database_made_before_stamp_takes_stamp_rows_after_the_start_up_migration() {
    let w = recent_window_start();
    let old_w = w - 60;
    let old_hour = old_w.div_euclid(3600) * 3600;
    let old_lost_ms = old_w * 1000 + 1234;
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    // Make the database look exactly as it did before STAMP: the four
    // protocol tables with the three-protocol Enum and none of the
    // additive columns (`reflected`, the two directional histograms, the
    // lost-Ping `direction`, and even `cause` on a table made before it).
    let old_tables = [
        r#"CREATE TABLE windows (
            source       LowCardinality(String),
            destination  LowCardinality(String),
            family       Enum8('ipv4' = 4, 'ipv6' = 6),
            protocol     Enum8('tcp' = 1, 'icmp' = 2, 'payload' = 3),
            window_start DateTime('UTC'),
            sent         UInt32,
            answered     UInt32,
            histogram    Array(UInt32),
            inserted_at  DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
        ) ENGINE = ReplacingMergeTree(inserted_at)
        ORDER BY (family, protocol, source, destination, window_start)
        TTL window_start + INTERVAL 90 DAY"#,
        r#"CREATE TABLE windows_hourly (
            source       LowCardinality(String),
            destination  LowCardinality(String),
            family       Enum8('ipv4' = 4, 'ipv6' = 6),
            protocol     Enum8('tcp' = 1, 'icmp' = 2, 'payload' = 3),
            hour_start   DateTime('UTC'),
            windows      UInt32,
            sent         UInt64,
            answered     UInt64,
            histogram    Array(UInt64),
            rolled_at    DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
        ) ENGINE = ReplacingMergeTree(rolled_at)
        ORDER BY (family, protocol, source, destination, hour_start)
        TTL hour_start + INTERVAL 2 YEAR"#,
        r#"CREATE TABLE lost_pings (
            source       LowCardinality(String),
            destination  LowCardinality(String),
            family       Enum8('ipv4' = 4, 'ipv6' = 6),
            protocol     Enum8('tcp' = 1, 'icmp' = 2, 'payload' = 3),
            sent_at      DateTime64(3, 'UTC'),
            source_port  Nullable(UInt16),
            inserted_at  DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
        ) ENGINE = ReplacingMergeTree(inserted_at)
        ORDER BY (family, protocol, source, destination, sent_at)
        TTL toDateTime(sent_at) + INTERVAL 90 DAY"#,
        r#"CREATE TABLE transitions (
            source         LowCardinality(String),
            destination    LowCardinality(String),
            family         Enum8('ipv4' = 4, 'ipv6' = 6),
            protocol       Enum8('tcp' = 1, 'icmp' = 2, 'payload' = 3),
            window_start   DateTime('UTC'),
            previous_state Enum8('stale' = 1, 'unreachable' = 2, 'degraded' = 3, 'healthy' = 4),
            new_state      Enum8('stale' = 1, 'unreachable' = 2, 'degraded' = 3, 'healthy' = 4),
            recorded_at    DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
        ) ENGINE = ReplacingMergeTree(recorded_at)
        ORDER BY (family, protocol, source, destination, window_start)"#,
    ];
    for (table, ddl) in ["windows", "windows_hourly", "lost_pings", "transitions"]
        .into_iter()
        .zip(old_tables)
    {
        mesh.exec_sql(&format!("DROP TABLE {table}")).await;
        mesh.exec_sql(ddl).await;
    }
    // Rows an old Controller had already stored, in each of the four tables.
    mesh.exec_sql(&format!(
        "INSERT INTO windows (source, destination, family, protocol, window_start, sent, answered, histogram)
         VALUES ('ams', 'fra', 'ipv4', 'tcp', toDateTime({old_w}), 60, 59,
                 arrayMap(x -> if(x = 100, toUInt32(59), toUInt32(0)), range(468)))"
    ))
    .await;
    mesh.exec_sql(&format!(
        "INSERT INTO windows_hourly (source, destination, family, protocol, hour_start, windows, sent, answered, histogram)
         VALUES ('ams', 'fra', 'ipv4', 'tcp', toDateTime({old_hour}), 1, 60, 59,
                 arrayMap(x -> if(x = 100, toUInt64(59), toUInt64(0)), range(468)))"
    ))
    .await;
    mesh.exec_sql(&format!(
        "INSERT INTO lost_pings (source, destination, family, protocol, sent_at, source_port)
         VALUES ('ams', 'fra', 'ipv4', 'tcp', fromUnixTimestamp64Milli({old_lost_ms}), toUInt16(40001))"
    ))
    .await;
    mesh.exec_sql(&format!(
        "INSERT INTO transitions (source, destination, family, protocol, window_start, previous_state, new_state)
         VALUES ('ams', 'fra', 'ipv4', 'tcp', toDateTime({old_w}), 'healthy', 'degraded')"
    ))
    .await;

    let mesh = mesh.restart().await;
    for table in ["windows", "windows_hourly", "lost_pings", "transitions"] {
        let t = mesh
            .sql(&format!(
                "SELECT type FROM system.columns WHERE database = currentDatabase() AND table = '{table}' AND name = 'protocol'"
            ))
            .await;
        assert!(
            t[0]["type"].as_str().unwrap().contains("'stamp' = 4"),
            "{table}: {t:?}"
        );
    }
    let mut columns = std::collections::HashMap::new();
    for row in mesh
        .sql(
            "SELECT table, name, type FROM system.columns
             WHERE database = currentDatabase()
               AND table IN ('windows', 'windows_hourly', 'lost_pings')",
        )
        .await
    {
        columns.insert(
            (
                row["table"].as_str().unwrap().to_string(),
                row["name"].as_str().unwrap().to_string(),
            ),
            row["type"].as_str().unwrap().to_string(),
        );
    }
    let column_type = |table: &str, name: &str| {
        columns
            .get(&(table.to_string(), name.to_string()))
            .unwrap_or_else(|| panic!("missing column {table}.{name}: {columns:?}"))
            .as_str()
    };
    assert_eq!(column_type("windows", "reflected"), "Nullable(UInt32)");
    assert_eq!(column_type("windows", "forward_histogram"), "Array(UInt32)");
    assert_eq!(column_type("windows", "reverse_histogram"), "Array(UInt32)");
    assert_eq!(
        column_type("windows_hourly", "forward_histogram"),
        "Array(UInt64)"
    );
    assert_eq!(
        column_type("windows_hourly", "reverse_histogram"),
        "Array(UInt64)"
    );
    assert_eq!(column_type("lost_pings", "cause"), "LowCardinality(String)");
    assert_eq!(
        column_type("lost_pings", "direction"),
        "LowCardinality(String)"
    );

    // The rows stored before the migration are still there and read as
    // defaults in the new columns.
    let old_windows = mesh
        .sql(&format!(
            "SELECT sent, answered, histogram[101] AS bucket,
                    reflected IS NULL AS no_reflected,
                    empty(forward_histogram) AS no_forward,
                    empty(reverse_histogram) AS no_reverse
             FROM windows FINAL
             WHERE protocol = 'tcp' AND window_start = toDateTime({old_w})"
        ))
        .await;
    assert_eq!(old_windows.len(), 1, "{old_windows:?}");
    assert_eq!(
        (
            &old_windows[0]["sent"],
            &old_windows[0]["answered"],
            &old_windows[0]["bucket"],
            &old_windows[0]["no_reflected"],
            &old_windows[0]["no_forward"],
            &old_windows[0]["no_reverse"],
        ),
        (
            &serde_json::json!(60),
            &serde_json::json!(59),
            &serde_json::json!(59),
            &serde_json::json!(1),
            &serde_json::json!(1),
            &serde_json::json!(1),
        )
    );
    let old_hourly = mesh
        .sql(&format!(
            "SELECT windows, sent, answered, empty(forward_histogram) AS no_forward,
                    empty(reverse_histogram) AS no_reverse
             FROM windows_hourly FINAL
             WHERE protocol = 'tcp' AND hour_start = toDateTime({old_hour})"
        ))
        .await;
    assert_eq!(old_hourly.len(), 1, "{old_hourly:?}");
    assert_eq!(
        (
            &old_hourly[0]["windows"],
            &old_hourly[0]["sent"],
            &old_hourly[0]["no_forward"],
            &old_hourly[0]["no_reverse"],
        ),
        (
            &serde_json::json!(1),
            &serde_json::json!(60),
            &serde_json::json!(1),
            &serde_json::json!(1),
        )
    );
    let old_lost = mesh
        .sql(
            "SELECT source_port, cause, direction FROM lost_pings FINAL
             WHERE protocol = 'tcp' AND source = 'ams'",
        )
        .await;
    assert_eq!(old_lost.len(), 1, "{old_lost:?}");
    assert_eq!(
        (
            &old_lost[0]["source_port"],
            old_lost[0]["cause"].as_str(),
            old_lost[0]["direction"].as_str(),
        ),
        (&serde_json::json!(40001), Some(""), Some(""))
    );
    let old_transition = mesh
        .sql(&format!(
            "SELECT toString(previous_state) AS before, toString(new_state) AS after
             FROM transitions FINAL
             WHERE protocol = 'tcp' AND window_start = toDateTime({old_w})"
        ))
        .await;
    assert_eq!(old_transition.len(), 1, "{old_transition:?}");
    assert_eq!(
        (
            old_transition[0]["before"].as_str(),
            old_transition[0]["after"].as_str()
        ),
        (Some("healthy"), Some("degraded"))
    );

    let mut stamp_window = window(
        "ams",
        w,
        vec![stamp(with_lost(answered("fra", &times(59, 30.0)), 1))],
    );
    stamp_window.lost_pings.push(LostPing {
        at_ms: (w + 5) * 1000,
        dst: "fra".into(),
        family: Family::Ipv4,
        protocol: Protocol::Stamp,
        src_port: Some(40001),
        cause: Some(LostCause::Timeout),
        direction: Some(LossDirection::Forward),
    });
    mesh.transport
        .serve("ams", export_stream(&[stamp_window], "a1"));
    mesh.collect().await;
    let m = mesh.get_json("/api/matrix?protocol=stamp").await;
    assert_close(&cell(&m, "ams", "fra")["p50_ms"], 30.0, 3.0);
    let stamp_lost = mesh
        .sql("SELECT count() AS n, any(direction) AS direction FROM lost_pings WHERE protocol = 'stamp'")
        .await;
    assert_eq!(stamp_lost[0]["n"], serde_json::json!(1), "{stamp_lost:?}");
    assert_eq!(
        stamp_lost[0]["direction"].as_str(),
        Some("forward"),
        "{stamp_lost:?}"
    );
}

// ---------------------------------------------------------------------------
// Ticket 27, criterion 7: a STAMP cell is judged exactly like a TCP one
// ---------------------------------------------------------------------------

fn stamp6(p: pingmesh_export::PairWindow) -> pingmesh_export::PairWindow {
    p.with(Family::Ipv6, Protocol::Stamp)
}

/// A STAMP Pair is judged by the same loss rules as its TCP Pair: the same
/// limits, the same 15-Window span (ADR-0008), and **no** ICMP allowance.
/// ICMP's limits are loosened threefold because routers answer echo from a
/// rate-limited slow path; a Probe's Session-Reflector is our own software
/// on the Probe's own hot path, so STAMP loss is as real as TCP loss.
#[tokio::test]
async fn stamp_loss_is_judged_by_the_tcp_limits_and_gets_no_icmp_allowance() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    // 12 lost of 900 over the span (1.33%), the same loss on all three
    // protocols, with losses in the last 5 Windows so the burst rule is met.
    let windows: Vec<pingmesh_export::Window> = (0..15)
        .map(|k| {
            let lost = usize::from(k < 12);
            let make = |protocol| {
                with_lost(answered("fra", &times(60 - lost, 20.0)), lost as u32)
                    .with(Family::Ipv4, protocol)
            };
            window(
                "ams",
                w - 14 * 60 + 60 * k as i64,
                vec![
                    make(Protocol::Tcp),
                    make(Protocol::Icmp),
                    make(Protocol::Stamp),
                ],
            )
        })
        .collect();
    mesh.transport.serve("ams", export_stream(&windows, "a1"));
    mesh.collect().await;
    // ADR-0008's real defaults, not the fixtures' one-Window rule.
    let mesh = mesh.restart_with_toml("").await;

    for (view, level) in [
        ("/api/matrix", Some("red")),
        ("/api/matrix?protocol=stamp", Some("red")),
        ("/api/matrix?protocol=icmp", None),
    ] {
        let m = mesh.get_json(view).await;
        let c = cell(&m, "ams", "fra");
        assert_eq!(
            (&c["loss_windows"], &c["loss_sent"], &c["loss_answered"]),
            (&15.into(), &900.into(), &888.into()),
            "{view}: {c}"
        );
        assert_eq!(c["level"], serde_json::json!(level), "{view}: {c}");
    }
}

/// A STAMP Pair has its own Baseline, per Mesh: the corrected round-trip
/// time a reflector reports is its own measurement and need not agree with
/// the TCP handshake's, and the two Meshes take different paths.
#[tokio::test]
async fn a_stamp_pair_is_coloured_against_its_own_baseline_in_each_mesh() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    // ams → fra is normally 20 ms over TCP, 50 ms over STAMP in the IPv4
    // Mesh and 150 ms over STAMP in the IPv6 Mesh.
    let windows = [
        window(
            "ams",
            w - 3600,
            vec![
                answered("fra", &times(10, 20.0)),
                stamp(answered("fra", &times(10, 50.0))),
                stamp6(answered("fra", &times(10, 150.0))),
            ],
        ),
        // Now TCP and IPv4 STAMP both read 50 ms, and IPv6 STAMP 160 ms.
        window(
            "ams",
            w,
            vec![
                answered("fra", &times(10, 50.0)),
                stamp(answered("fra", &times(10, 50.0))),
                stamp6(answered("fra", &times(10, 160.0))),
            ],
        ),
    ];
    mesh.transport.serve("ams", export_stream(&windows, "a1"));
    mesh.collect().await;

    // TCP: 50 ms against a 20 ms Baseline is over 20 + max(25%, 15 ms): red.
    let m = mesh.get_json("/api/matrix").await;
    let c = cell(&m, "ams", "fra");
    assert_close(&c["baseline_ms"], 20.0, 5.0);
    assert_eq!(
        (&c["state"], &c["level"]),
        (&"degraded".into(), &"red".into()),
        "{c}"
    );
    // STAMP, IPv4: the very same 50 ms, against STAMP's own 50 ms Baseline.
    // Judged against TCP's Baseline it would be red.
    let m = mesh.get_json("/api/matrix?protocol=stamp").await;
    let c = cell(&m, "ams", "fra");
    assert_close(&c["baseline_ms"], 50.0, 5.0);
    assert_eq!(c["state"], "healthy", "{c}");
    // STAMP, IPv6: 160 ms against its own 150 ms Baseline is within
    // max(10%, 5 ms). Against the IPv4 Mesh's 50 ms it would be red.
    let m = mesh
        .get_json("/api/matrix?protocol=stamp&family=ipv6")
        .await;
    let c = cell(&m, "ams", "fra");
    assert_close(&c["baseline_ms"], 150.0, 5.0);
    assert_eq!(c["state"], "healthy", "{c}");
}

// ---------------------------------------------------------------------------
// Which direction a lost Ping went missing in (ticket 28)
// ---------------------------------------------------------------------------

/// The Pair Window with the far Probe's reflected count on it: how many of
/// its STAMP Pings the far Session-Reflector is known to have reflected.
fn reflecting(
    mut pair: pingmesh_export::PairWindow,
    reflected: u32,
) -> pingmesh_export::PairWindow {
    pair.reflected = Some(reflected);
    pair
}

/// One lost STAMP Ping of `dst`, sent `at_ms`, from `src_port`, that went
/// missing in `direction`.
fn lost_stamp(at_ms: i64, dst: &str, src_port: u16, direction: Option<LossDirection>) -> LostPing {
    LostPing {
        at_ms,
        dst: dst.into(),
        family: Family::Ipv4,
        protocol: Protocol::Stamp,
        src_port: Some(src_port),
        cause: Some(LostCause::Timeout),
        direction,
    }
}

/// The text of every cell of the Pair page's lost-Ping table, row by row.
fn lost_rows(page: &Html) -> Vec<Vec<String>> {
    page.select(&sel("table.lost tbody tr"))
        .map(|tr| {
            tr.select(&sel("td"))
                .map(|td| td.text().collect::<String>().trim().to_string())
                .collect()
        })
        .collect()
}

/// Criteria 3, 4 and 6: a lost STAMP Ping's direction rides the export to
/// the Pair page and is shown beside its source port and its cause; the
/// Window's summary says how many Pings reached the far Probe; and a Ping
/// whose direction cannot be told reads as unknown, never as a guess.
#[tokio::test]
async fn loss_direction_reaches_the_pair_page_beside_each_lost_pings_port_and_cause() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    // ams → fra over STAMP: 60 sent, 54 answered. The far Probe reflected
    // 58 of them, so 2 went missing on the way out and the other 4 on the
    // way back — except that one of the six is the last Ping of the
    // Window, which nothing can settle.
    let mut ams = window(
        "ams",
        w,
        vec![
            answered("fra", &times(59, 20.0)),
            with_lost(answered("fra", &times(59, 20.0)), 1),
            reflecting(stamp(with_lost(answered("fra", &times(54, 9.0)), 6)), 58),
        ],
    );
    ams.pairs[1] = with_lost(answered("fra", &times(59, 20.0)), 1);
    ams.lost_pings = vec![
        lost_stamp((w + 5) * 1000, "fra", 40001, Some(LossDirection::Forward)),
        lost_stamp((w + 9) * 1000, "fra", 40001, Some(LossDirection::Forward)),
        lost_stamp((w + 20) * 1000, "fra", 40001, Some(LossDirection::Reverse)),
        lost_stamp((w + 24) * 1000, "fra", 40001, Some(LossDirection::Reverse)),
        lost_stamp((w + 31) * 1000, "fra", 40001, Some(LossDirection::Reverse)),
        // The last Ping of the Window: only the next Window's first answer
        // could settle it, and that is another session.
        lost_stamp((w + 59) * 1000, "fra", 40001, Some(LossDirection::Unknown)),
        // A TCP Ping has no direction at all — which is not "unknown".
        LostPing {
            at_ms: (w + 12) * 1000,
            dst: "fra".into(),
            family: Family::Ipv4,
            protocol: Protocol::Tcp,
            src_port: Some(33005),
            cause: Some(LostCause::Timeout),
            direction: None,
        },
    ];
    mesh.transport.serve("ams", export_stream(&[ams], "a1"));
    mesh.transport.serve(
        "fra",
        export_stream(
            &[window("fra", w, vec![answered("ams", &times(60, 12.0))])],
            "f1",
        ),
    );
    mesh.collect().await;

    // Every lost STAMP Ping carries its direction; the TCP one carries none.
    let pair = mesh
        .get_json("/api/pair?src=ams&dst=fra&protocol=stamp")
        .await;
    let recent = pair["forward"]["lost_pings"]["recent"].as_array().unwrap();
    let directions: Vec<(&str, Option<&str>)> = recent
        .iter()
        .map(|l| (l["protocol"].as_str().unwrap(), l["direction"].as_str()))
        .collect();
    assert_eq!(
        directions,
        [
            ("stamp", Some("unknown")),
            ("stamp", Some("reverse")),
            ("stamp", Some("reverse")),
            ("stamp", Some("reverse")),
            ("tcp", None),
            ("stamp", Some("forward")),
            ("stamp", Some("forward")),
        ],
        "newest first, and a TCP record has no direction: {recent:#?}"
    );

    // The Window's summary: how many of the 60 reached the far Probe.
    let stamp_history = pair["forward"]["protocols"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["protocol"] == "stamp")
        .expect("a STAMP history");
    let now = stamp_history["windows"].as_array().unwrap().last().unwrap();
    assert_eq!(
        (&now["sent"], &now["answered"], &now["reflected"]),
        (&60.into(), &54.into(), &58.into()),
        "the summary says how many got there: {now}"
    );

    // And the page shows both, beside the source port and the cause.
    let (html, _) = mesh.get_text("/pair?src=ams&dst=fra&protocol=stamp").await;
    let page = Html::parse_document(&html);
    let headers: Vec<String> = page
        .select(&sel("table.lost thead th"))
        .map(|th| th.text().collect())
        .collect();
    assert_eq!(
        headers,
        [
            "Sent (UTC)",
            "Protocol",
            "Source port",
            "Cause",
            "Direction"
        ],
        "the direction sits beside the source port and the cause"
    );
    let rows = lost_rows(&page);
    let shown: Vec<(String, String)> = rows.iter().map(|r| (r[1].clone(), r[4].clone())).collect();
    assert_eq!(
        shown,
        [
            ("STAMP".to_string(), "unknown".to_string()),
            ("STAMP".to_string(), "Reverse".to_string()),
            ("STAMP".to_string(), "Reverse".to_string()),
            ("STAMP".to_string(), "Reverse".to_string()),
            ("TCP".to_string(), "\u{2013}".to_string()),
            ("STAMP".to_string(), "Forward".to_string()),
            ("STAMP".to_string(), "Forward".to_string()),
        ],
        "a lost Ping that cannot be attributed says so: {rows:?}"
    );
    let caption: String = page.select(&sel("p.cap")).next().unwrap().text().collect();
    assert!(
        caption.contains("2 Forward, 3 Reverse, 1 unknown"),
        "the summary counts the directions: {caption}"
    );
    let chart: String = page
        .select(&sel(r#"figure.chart[data-protocol="stamp"] figcaption"#))
        .next()
        .expect("a STAMP chart")
        .text()
        .collect();
    assert!(
        chart.contains("far Probe received 58 of 60"),
        "the Pair's summary counts say how many got there: {chart}"
    );
}

/// Criterion 5: a Pair is Degraded for losing Pings whichever way they
/// went. Two Pairs lose the same Pings in the same Windows; one of them
/// says which direction each went missing in and the other says nothing.
/// Their states, their colours and their Transitions are the same.
#[tokio::test]
async fn loss_direction_changes_no_pair_state_colour_or_transition() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let metros = ["ams", "fra", "lhr"];
    let primary =
        TestController::start_over_with(&metros, ManualClock::at(shown_from(w0)), &agents, |c| {
            c.primary = true
        })
        .await;
    // Window 0 clean, Window 1 lossy, Window 2 clean again, for both Pairs.
    // ams → fra carries directions and a reflected count; ams → lhr is
    // what an Agent that cannot tell sends, and nothing else differs.
    for k in 0..3 {
        let start = w0 + 60 * k;
        let lossy = k == 1;
        let (answered_n, lost_n) = if lossy { (57, 3) } else { (60, 0) };
        // The far Probe received 59 of the 60: one Ping went missing on
        // the way out and two on the way back. The judgement must not
        // care, and must not quietly count the 59 as answered.
        let reflected_n = if lossy { 59 } else { 60 };
        let mut ams = window(
            "ams",
            start,
            vec![
                answered("fra", &times(60, 20.0)),
                answered("lhr", &times(60, 20.0)),
                reflecting(
                    stamp(with_lost(answered("fra", &times(answered_n, 9.0)), lost_n)),
                    reflected_n,
                ),
                stamp(with_lost(answered("lhr", &times(answered_n, 9.0)), lost_n))
                    .with(Family::Ipv4, Protocol::Stamp),
            ],
        );
        ams.pairs[3].dst = "lhr".into();
        if lossy {
            ams.lost_pings = [
                LossDirection::Forward,
                LossDirection::Reverse,
                LossDirection::Reverse,
            ]
            .into_iter()
            .enumerate()
            .map(|(i, direction)| {
                lost_stamp(
                    (start + 10 + i as i64) * 1000,
                    "fra",
                    40001,
                    Some(direction),
                )
            })
            .chain((0..3).map(|i| lost_stamp((start + 10 + i) * 1000, "lhr", 40002, None)))
            .collect();
        }
        agents.finish(ams);
        for metro in ["fra", "lhr"] {
            agents.finish(window(
                metro,
                start,
                vec![stamp(answered("ams", &times(60, 9.0)))],
            ));
        }
        primary.clock.set(shown_from(start));
        primary.collect().await;
    }

    // The same state and the same colour in the lossy Window.
    primary.clock.set(shown_from(w0 + 60));
    let m = primary.get_json("/api/matrix?protocol=stamp").await;
    let (with_direction, without) = (cell(&m, "ams", "fra"), cell(&m, "ams", "lhr"));
    assert_eq!(
        (&with_direction["state"], &with_direction["level"]),
        (&"degraded".into(), &"red".into()),
        "3 lost of 60 is red whichever way they went: {with_direction}"
    );
    assert_eq!(
        (&with_direction["state"], &with_direction["level"]),
        (&without["state"], &without["level"]),
        "knowing the direction changed the colour: {with_direction} vs {without}"
    );

    // And the same Transitions, in and out of Degraded, for both Pairs.
    let transitions: Vec<(String, String, String, i64)> = primary
        .transitions()
        .await
        .into_iter()
        .filter(|t| t.protocol == "stamp")
        .map(|t| {
            (
                t.destination.clone(),
                t.previous_state.clone(),
                t.new_state.clone(),
                t.window_start,
            )
        })
        .collect();
    assert_eq!(
        transitions,
        [
            (
                "fra".to_string(),
                "healthy".into(),
                "degraded".into(),
                w0 + 60
            ),
            (
                "lhr".to_string(),
                "healthy".into(),
                "degraded".into(),
                w0 + 60
            ),
            (
                "fra".to_string(),
                "degraded".into(),
                "healthy".into(),
                w0 + 120
            ),
            (
                "lhr".to_string(),
                "degraded".into(),
                "healthy".into(),
                w0 + 120
            ),
        ],
        "the direction is evidence, not a state: {transitions:?}"
    );
}

// ---------------------------------------------------------------------------
// One-way delay, per direction (ticket 29)
// ---------------------------------------------------------------------------
//
// A Forward and a Reverse delay histogram ride each STAMP Pair Window, are
// stored beside the round-trip one, merge into the hourly rollups like it,
// and the Pair page shows how each has moved against its own Baseline.
// Never an absolute figure: each reading carries the two Probes' clock
// offset (ADR-0015).

const HOUR: i64 = 3600;

/// The sparse histogram of these delays, in ms.
fn delays(ms: &[f64]) -> Vec<(u32, u32)> {
    pingmesh_export::sparse_from_rtts(ms.iter().map(|ms| (ms * 1000.0).round() as u64))
}

/// `n` STAMP Pings to `dst`, all answered, each read as `forward_ms` one
/// way and `reverse_ms` the other: the round trip is their sum, which is
/// the corrected round-trip time, the clock offset having cancelled.
fn stamp_pair(
    dst: &str,
    n: usize,
    forward_ms: f64,
    reverse_ms: f64,
) -> pingmesh_export::PairWindow {
    let mut pair = stamp(answered(dst, &times(n, forward_ms + reverse_ms)));
    pair.forward_histogram = delays(&times(n, forward_ms));
    pair.reverse_histogram = delays(&times(n, reverse_ms));
    pair
}

/// The p50 the Controller reports for a histogram of one delay, in ms.
fn p50_of(ms: f64) -> f64 {
    pingmesh_controller::matrix::p50_ms(&pingmesh_export::dense_from_sparse(&delays(&[ms])))
        .unwrap()
}

fn u64s(v: &serde_json::Value) -> Vec<u64> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_u64().unwrap())
        .collect()
}

/// Criteria 1 and 4: a Window's Forward and Reverse delays are stored as
/// full histograms in the Window's own row, beside the round-trip one; they
/// merge into the hourly rollup bucket by bucket, and the rollup gives the
/// percentile the minutes it came from give.
///
/// An hour of ams → fra over STAMP: 30 minutes with Forward at 23 ms and
/// Reverse at 7 ms, then 28 at 53 and 7, then two minutes from an Agent
/// that cannot read directions (round trip only). Merged, 308 of the 608
/// Forward readings are at 53 ms, so the hour's p50 is 53 ms; an average of
/// the minutes' p50s would say about 38.
#[tokio::test]
async fn the_direction_histograms_are_stored_whole_and_merge_into_the_hourly_rollups() {
    let w = recent_window_start();
    let h = hour_of(w) - 3 * HOUR;
    let agents = FakeAgents::default();
    let mesh =
        TestController::start_over(&["ams", "fra"], ManualClock::at(shown_from(w)), &agents).await;
    for m in 0..60 {
        let stamp_pair = if m < 30 {
            stamp_pair("fra", 10, 23.0, 7.0)
        } else if m < 58 {
            stamp_pair("fra", 11, 53.0, 7.0)
        } else {
            // An Agent that predates directions: a round trip, nothing more.
            stamp(answered("fra", &times(11, 60.0)))
        };
        agents.finish(window(
            "ams",
            h + m * 60,
            vec![answered("fra", &times(10, 20.0)), stamp_pair],
        ));
    }
    mesh.collect().await;

    // Stored in full: a Window's row holds 468 buckets for each direction
    // as it does for the round trip, and they count the same Pings.
    let rows = mesh
        .sql(
            "SELECT toString(protocol) AS protocol,
                    toInt64(toUnixTimestamp(window_start)) AS window_start,
                    answered, length(histogram) AS rtt_len, arraySum(histogram) AS rtt_sum,
                    length(forward_histogram) AS fwd_len, arraySum(forward_histogram) AS fwd_sum,
                    length(reverse_histogram) AS rev_len, arraySum(reverse_histogram) AS rev_sum
             FROM windows FINAL ORDER BY window_start, protocol",
        )
        .await;
    let buckets = pingmesh_export::BUCKETS as u64;
    let stamp_rows: Vec<&serde_json::Value> =
        rows.iter().filter(|r| r["protocol"] == "stamp").collect();
    assert_eq!(stamp_rows.len(), 60);
    for r in &stamp_rows[..58] {
        assert_eq!(
            (&r["fwd_len"], &r["rev_len"]),
            (&buckets.into(), &buckets.into()),
            "a full histogram per direction, not percentiles: {r}"
        );
        assert_eq!(
            (&r["fwd_sum"], &r["rev_sum"], &r["rtt_len"]),
            (&r["answered"], &r["answered"], &buckets.into()),
            "each counts every answered Ping: {r}"
        );
    }
    for r in &stamp_rows[58..] {
        assert_eq!(
            (&r["fwd_sum"], &r["rev_sum"]),
            (&0.into(), &0.into()),
            "an Agent that cannot read directions has none: {r}"
        );
    }
    for r in rows.iter().filter(|r| r["protocol"] == "tcp") {
        assert_eq!(
            (&r["fwd_sum"], &r["rev_sum"]),
            (&0.into(), &0.into()),
            "only STAMP has directions: {r}"
        );
    }

    // Rolled up: the hour's row is the bucket-by-bucket sum of its minutes.
    let hourly = mesh
        .sql(&format!(
            "SELECT forward_histogram, reverse_histogram FROM windows_hourly FINAL
             WHERE source = 'ams' AND destination = 'fra' AND toString(protocol) = 'stamp'
               AND toInt64(toUnixTimestamp(hour_start)) = {h}"
        ))
        .await;
    assert_eq!(hourly.len(), 1, "{hourly:?}");
    let (forward, reverse) = (
        u64s(&hourly[0]["forward_histogram"]),
        u64s(&hourly[0]["reverse_histogram"]),
    );
    let minutes = mesh
        .sql(&format!(
            "SELECT sumForEach(forward_histogram) AS forward_histogram,
                    sumForEach(reverse_histogram) AS reverse_histogram
             FROM windows FINAL
             WHERE source = 'ams' AND destination = 'fra' AND toString(protocol) = 'stamp'
               AND window_start >= toDateTime({h}, 'UTC') AND window_start < toDateTime({}, 'UTC')",
            h + HOUR
        ))
        .await;
    assert_eq!(forward, u64s(&minutes[0]["forward_histogram"]));
    assert_eq!(reverse, u64s(&minutes[0]["reverse_histogram"]));
    let at = |ms: f64| pingmesh_export::bucket_index((ms * 1000.0) as u64);
    assert_eq!(
        (
            forward[at(23.0)],
            forward[at(53.0)],
            forward.iter().sum::<u64>()
        ),
        (300, 308, 608),
        "30 minutes of 10 at 23 ms and 28 of 11 at 53 ms"
    );
    assert_eq!((reverse[at(7.0)], reverse.iter().sum::<u64>()), (608, 608));
    // The same percentile from the hour as from the minutes: 53 ms, which
    // is what the merged readings say and not what their average would.
    let p50 = |h: &[u64]| pingmesh_controller::matrix::p50_ms(h).unwrap();
    assert_eq!(p50(&forward), p50_of(53.0));
    assert_eq!(p50(&reverse), p50_of(7.0));
    // A TCP row has nothing in either column to merge.
    let tcp = mesh
        .sql(&format!(
            "SELECT arraySum(forward_histogram) AS f, arraySum(reverse_histogram) AS r
             FROM windows_hourly FINAL WHERE toString(protocol) = 'tcp'
               AND toInt64(toUnixTimestamp(hour_start)) = {h}"
        ))
        .await;
    assert_eq!((&tcp[0]["f"], &tcp[0]["r"]), (&0.into(), &0.into()));
}

/// Criteria 3 and 5: a step in one direction shows on the Pair page as a
/// step in that direction against its own Baseline and nowhere in the
/// other, and the page says plainly that these are relative movements,
/// never giving an absolute one-way figure.
///
/// Eight hours of ams → fra over STAMP, Forward at 23 ms and Reverse at
/// 7 ms. In the last hour Forward steps to 53 ms (30 ms more) and Reverse
/// does not move. fra → ams over the same hours does not move at all. The
/// first six hours are old enough to be in the hourly rollups, so the
/// Baseline has to be read through them: it is 23 ms, not a mixture of
/// what the page's two hours show.
#[tokio::test]
async fn the_pair_page_shows_a_step_in_one_direction_against_its_own_baseline_and_says_it_is_relative()
 {
    let w = recent_window_start();
    let agents = FakeAgents::default();
    let mesh =
        TestController::start_over(&["ams", "fra"], ManualClock::at(shown_from(w)), &agents).await;
    for k in (0..8 * 60).rev() {
        let t = w - k * 60;
        let stepped = k < 60;
        agents.finish(window(
            "ams",
            t,
            vec![
                answered("fra", &times(5, 20.0)),
                stamp_pair("fra", 10, if stepped { 53.0 } else { 23.0 }, 7.0),
            ],
        ));
        // The other way over the same hours: Forward here is fra → ams.
        agents.finish(window("fra", t, vec![stamp_pair("ams", 10, 12.0, 18.0)]));
    }
    mesh.collect().await;
    let rolled = mesh
        .sql("SELECT count() AS n FROM windows_hourly FINAL WHERE toString(protocol) = 'stamp'")
        .await;
    assert!(
        rolled[0]["n"].as_u64().unwrap() >= 6,
        "the Baseline has to be read through hourly rollups: {rolled:?}"
    );

    let pair = mesh
        .get_json("/api/pair?src=ams&dst=fra&protocol=stamp")
        .await;
    let stamp_windows = |direction: &str| -> Vec<serde_json::Value> {
        pair[direction]["protocols"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["protocol"] == "stamp")
            .unwrap_or_else(|| panic!("no STAMP history for {direction}"))["windows"]
            .as_array()
            .unwrap()
            .clone()
    };
    let changes = |points: &[serde_json::Value]| -> Vec<(f64, f64)> {
        points
            .iter()
            .map(|p| {
                (
                    p["one_way"]["forward_change_ms"]
                        .as_f64()
                        .unwrap_or_else(|| panic!("{p}")),
                    p["one_way"]["reverse_change_ms"]
                        .as_f64()
                        .unwrap_or_else(|| panic!("{p}")),
                )
            })
            .collect()
    };
    let ams_fra = changes(&stamp_windows("forward"));
    assert_eq!(ams_fra.len(), 120);
    let step = p50_of(53.0) - p50_of(23.0);
    for (i, (forward, reverse)) in ams_fra.iter().enumerate() {
        let stepped = i >= 60;
        let (want_forward, _) = if stepped { (step, ()) } else { (0.0, ()) };
        assert!(
            (forward - want_forward).abs() < 0.01,
            "Window {i}: Forward moved {forward:+.3} ms against its Baseline, wanted {want_forward:+.3}"
        );
        assert!(
            reverse.abs() < 0.01,
            "Window {i}: Reverse is flat but moved {reverse:+.3} ms"
        );
    }
    // The way back over the same hours moved in neither direction.
    for (i, (forward, reverse)) in changes(&stamp_windows("reverse")).iter().enumerate() {
        assert!(
            forward.abs() < 0.01 && reverse.abs() < 0.01,
            "Window {i} of fra → ams: {forward:+.3}, {reverse:+.3}"
        );
    }
    // The same changes whether the Baseline is read through the hourly
    // rollups or merged from the one-minute Windows alone: forget that any
    // hour was ever rolled up and ask again. (Criterion 4 at the page.)
    mesh.exec_sql("TRUNCATE TABLE rollup_progress").await;
    // The external TRUNCATE bypasses the Controller's data epoch, and the
    // Pair model now lives until its inputs change (issue #38), so restart
    // the Controller to recompute without the cached answer.
    let mesh = mesh.restart().await;
    let from_minutes = mesh
        .get_json("/api/pair?src=ams&dst=fra&protocol=stamp")
        .await;
    assert_eq!(
        from_minutes["forward"]["protocols"], pair["forward"]["protocols"],
        "the rollups changed what the Baseline says"
    );
    assert_eq!(
        from_minutes["reverse"]["protocols"], pair["reverse"]["protocols"],
        "the rollups changed what the Baseline says"
    );
    // What is published is a change, never a delay: no absolute figure
    // anywhere in a point. A TCP point has no one-way reading at all.
    let point = &stamp_windows("forward")[119];
    let mut keys: Vec<&String> = point["one_way"].as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["forward_change_ms", "reverse_change_ms"], "{point}");
    let tcp = pair["forward"]["protocols"]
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
            .all(|p| p.get("one_way").is_none())
    );

    // The page: a chart of each direction's change in each Pair, and the
    // plain statement that these are relative movements.
    let (html, _) = mesh.get_text("/pair?src=ams&dst=fra&protocol=stamp").await;
    let page = Html::parse_document(&html);
    for (section, from, to) in [("forward", "ams", "fra"), ("reverse", "fra", "ams")] {
        let figure = page
            .select(&sel(&format!(
                r#"section.dir[data-direction="{section}"] figure.one-way"#
            )))
            .next()
            .unwrap_or_else(|| panic!("no one-way figure for {section}"));
        let text = |css: &str| -> String {
            figure
                .select(&sel(css))
                .next()
                .unwrap_or_else(|| panic!("no {css} in the {section} figure"))
                .text()
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        let note = text(".one-way-note");
        assert!(
            note.contains("relative movements") && note.contains("not absolute one-way latencies"),
            "the page must say plainly what these are: {note}"
        );
        let caption = text("figcaption");
        assert!(
            caption.contains(&format!("Forward {from} \u{2192} {to}"))
                && caption.contains(&format!("Reverse {to} \u{2192} {from}")),
            "each direction is named for the Probes it runs between: {caption}"
        );
        if section == "forward" {
            // Now: Forward is +30 against its own Baseline, Reverse is flat.
            assert!(
                caption.contains(&format!("{step:+.1} ms")) && caption.contains("+0.0 ms"),
                "the change now, in words: {caption}"
            );
        }
        // And the chart is of change, so it cannot be mistaken for latency.
        assert_eq!(figure.select(&sel("svg path.one-way-forward")).count(), 1);
        assert_eq!(figure.select(&sel("svg path.one-way-reverse")).count(), 1);
    }
    // Issue #50: the enlarged one-way chart uses its own wide geometry with
    // adaptive signed Y ticks, UTC X ticks, and both lines/notes preserved.
    let delay_viewer = page
        .select(&sel("#graph-forward-stamp-delay"))
        .next()
        .expect("forward STAMP delay viewer");
    let large_delay = delay_viewer
        .select(&sel(".chart-large svg"))
        .next()
        .expect("server-rendered enlarged delay-change SVG");
    assert_eq!(
        large_delay.value().attr("data-chart-kind"),
        Some("delay-change")
    );
    assert_eq!(large_delay.value().attr("data-protocol"), Some("stamp"));
    assert_eq!(large_delay.value().attr("data-direction"), Some("forward"));
    let delay_text = |e: scraper::ElementRef| e.text().collect::<Vec<_>>().join(" ");
    let delay_times: Vec<String> = large_delay
        .select(&sel("text.time"))
        .map(delay_text)
        .collect();
    assert!(
        (6..=10).contains(&delay_times.len()),
        "enlarged delay chart has adaptive X ticks: {delay_times:?}"
    );
    assert!(delay_times.iter().all(|t| t.ends_with("UTC")));
    let delay_ys: Vec<String> = large_delay.select(&sel("text.y")).map(delay_text).collect();
    assert!(
        (5..=7).contains(&delay_ys.len()),
        "enlarged delay chart has 5-7 signed Y ticks: {delay_ys:?}"
    );
    assert!(delay_ys.contains(&"0".to_string()), "{delay_ys:?}");
    assert!(delay_ys.iter().any(|y| y.starts_with('+')), "{delay_ys:?}");
    assert!(
        delay_ys.iter().any(|y| y.starts_with('\u{2212}')),
        "{delay_ys:?}"
    );
    let mut unique_delay_y = delay_ys.clone();
    unique_delay_y.sort();
    unique_delay_y.dedup();
    assert_eq!(unique_delay_y.len(), delay_ys.len(), "{delay_ys:?}");
    assert_eq!(large_delay.select(&sel("path.one-way-forward")).count(), 1);
    assert_eq!(large_delay.select(&sel("path.one-way-reverse")).count(), 1);
    let large_note = delay_viewer
        .select(&sel(".chart-large .one-way-note"))
        .next()
        .expect("enlarged one-way note");
    let large_note = large_note.text().collect::<Vec<_>>().join(" ");
    assert!(
        large_note.contains("relative movements")
            && large_note.contains("not absolute one-way latencies"),
        "{large_note}"
    );
    assert!(
        delay_viewer
            .select(&sel(
                ".chart-large .one-way-withheld, .chart-large .one-way-absolute"
            ))
            .next()
            .is_some(),
        "the absolute one-way figure or its withholding reason is preserved in the enlarged view"
    );
    // The TCP chart is untouched by any of this.
    assert_eq!(
        page.select(&sel(r#"figure.chart[data-protocol="tcp"] .one-way-note"#))
            .count(),
        0
    );
    // The reverse STAMP delay-change viewer and its zoom control live in
    // Reverse Pair, while the forward one lives in Graphs.
    assert_eq!(
        page.select(&sel(r##"#panel-graphs #graph-forward-stamp-delay"##))
            .count(),
        1
    );
    assert_eq!(
        page.select(&sel(r##"#panel-graphs #graph-reverse-stamp-delay"##))
            .count(),
        0
    );
    assert_eq!(
        page.select(&sel(r##"#panel-reverse #graph-reverse-stamp-delay"##))
            .count(),
        1
    );
    assert_eq!(
        page.select(&sel(
            r##"#panel-reverse a.chart-zoom[href="#graph-reverse-stamp-delay"]"##
        ))
        .count(),
        1
    );
    // No absolute one-way figure anywhere on the page: the delays were
    // 53, 23 and 7 ms (as the Controller reads their buckets).
    for ms in [53.0, 23.0, 7.0, 12.0, 18.0] {
        assert!(
            !html.contains(&format!("{:.1} ms", p50_of(ms))),
            "an absolute one-way figure of {ms} ms is on the page"
        );
    }
}

/// Criterion 6: Pair states, colours and Transitions are unchanged. Two
/// Controllers are given the same round-trip times and the same loss for
/// the same Pair; one is also told wildly different delays in each
/// direction, moving about, and the other is told none. They agree on
/// every Window's state and colour and on every Transition.
#[tokio::test]
async fn one_way_delay_changes_no_pair_state_colour_or_transition() {
    let w0 = recent_window_start();
    let metros = ["ams", "fra"];
    let mut controllers = Vec::new();
    for with_directions in [true, false] {
        let agents = FakeAgents::default();
        let mesh = TestController::start_over_with(
            &metros,
            ManualClock::at(shown_from(w0)),
            &agents,
            |c| c.primary = true,
        )
        .await;
        // Healthy at 30 ms for 12 Windows, then 60 ms (a step the Baseline
        // makes Degraded), then lossy, then healthy again.
        for k in 0..20i64 {
            let rtt = if (12..16).contains(&k) { 60.0 } else { 30.0 };
            let lost = if k == 17 { 6 } else { 0 };
            let mut pair = stamp(with_lost(
                answered("fra", &times(60 - lost, rtt)),
                lost as u32,
            ));
            if with_directions {
                // Forward and Reverse always sum to the round trip, and
                // otherwise do as they please: here, a Forward of 90 ms
                // that leaves Reverse negative and clamped, and a swing
                // from one to the other.
                let forward = if k % 2 == 0 { 2.0 } else { rtt - 2.0 } + (k as f64) * 3.0;
                pair.forward_histogram = delays(&times(60 - lost, forward));
                pair.reverse_histogram = delays(&times(60 - lost, (rtt - forward).max(0.0)));
            }
            agents.finish(window("ams", w0 + 60 * k, vec![pair]));
            agents.finish(window(
                "fra",
                w0 + 60 * k,
                vec![stamp(answered("ams", &times(60, 30.0)))],
            ));
            mesh.clock.set(shown_from(w0 + 60 * k));
            mesh.collect().await;
        }
        controllers.push(mesh);
    }
    let (with, without) = (&controllers[0], &controllers[1]);
    let mut seen = Vec::new();
    for k in 0..20i64 {
        for mesh in [with, without] {
            mesh.clock.set(shown_from(w0 + 60 * k));
        }
        let a = cell(
            &with.get_json("/api/matrix?protocol=stamp").await,
            "ams",
            "fra",
        )
        .clone();
        let b = cell(
            &without.get_json("/api/matrix?protocol=stamp").await,
            "ams",
            "fra",
        )
        .clone();
        assert_eq!(a, b, "Window {k}: the cell differs for knowing directions");
        seen.push(format!("{} {}", a["state"], a["level"]));
    }
    // The data must really move the Pair, or agreeing proves nothing: the
    // round-trip step and the loss each make it Degraded, and it recovers.
    let degraded = |k: usize| seen[k].contains("degraded");
    assert!(
        (12..16).any(degraded) && degraded(17) && !degraded(0) && !degraded(19),
        "the data does not move the Pair through states, so this proves nothing: {seen:?}"
    );
    let (a, b) = (with.transitions().await, without.transitions().await);
    assert!(a.len() >= 2, "the Pair has Transitions to compare: {a:?}");
    assert_eq!(a, b, "directions changed a Transition");
}

/// A Window whose direction histograms do not hold the Pings it says they
/// do is refused whole, as a malformed round-trip histogram is: stored as
/// nothing, and the cursor stays where it was.
#[tokio::test]
async fn an_export_with_a_malformed_one_way_histogram_is_rejected_whole() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let with = |forward: Vec<(u32, u32)>, reverse: Vec<(u32, u32)>| {
        let mut pair = stamp_pair("fra", 2, 23.0, 7.0);
        pair.forward_histogram = forward;
        pair.reverse_histogram = reverse;
        export_stream(&[window("ams", w, vec![pair])], "bad")
    };
    let good = || (delays(&[23.0, 23.0]), delays(&[7.0, 7.0]));
    let bad = [
        (
            "a Forward index past the last bucket",
            with(vec![(468, 2)], good().1),
        ),
        (
            "an unsorted Reverse",
            with(good().0, vec![(300, 1), (100, 1)]),
        ),
        (
            "a duplicate index",
            with(vec![(100, 1), (100, 1)], good().1),
        ),
        (
            "more Forward readings than answered Pings",
            with(vec![(100, 3)], vec![(100, 3)]),
        ),
        (
            "Forward and Reverse counting different Pings",
            with(delays(&[23.0, 23.0]), delays(&[7.0])),
        ),
        (
            "a Forward reading with no Reverse",
            with(delays(&[23.0]), Vec::new()),
        ),
    ];
    for (why, stream) in bad {
        mesh.transport.serve("ams", stream);
        mesh.collect().await;
        let m = mesh.get_json("/api/matrix?protocol=stamp").await;
        assert_eq!(cell(&m, "ams", "fra")["state"], "stale", "{why}");
    }
    // Fewer than answered is fine: some Pings' timestamps cannot be read.
    mesh.transport
        .serve("ams", with(delays(&[23.0]), delays(&[7.0])));
    mesh.collect().await;
    let m = mesh.get_json("/api/matrix?protocol=stamp").await;
    assert_eq!(cell(&m, "ams", "fra")["answered"], 2);
    assert!(mesh.transport.pulls_of("ams").iter().all(Option::is_none));
}

/// Criterion 6 over more than the newest 100 lost Pings: the Pair summary
/// counts cover every lost Ping in the two hours, not just those listed.
#[tokio::test]
async fn the_lost_ping_direction_summary_counts_every_lost_ping_not_only_the_newest_hundred() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    // 150 STAMP lost Pings: the oldest 50 went Forward, the newest 100
    // Reverse. The table lists the newest 100 (all Reverse); the summary
    // must still report all 150 and the 50/100 direction split.
    let mut ams = window(
        "ams",
        w,
        vec![stamp(with_lost(answered("fra", &times(10, 20.0)), 150))],
    );
    ams.lost_pings = (0..150)
        .map(|i| {
            let direction = if i < 50 {
                LossDirection::Forward
            } else {
                LossDirection::Reverse
            };
            lost_stamp(
                w * 1000 + i * 100,
                "fra",
                if i % 2 == 0 { 40001 } else { 40002 },
                Some(direction),
            )
        })
        .collect();
    mesh.transport.serve("ams", export_stream(&[ams], "a1"));
    mesh.transport.serve(
        "fra",
        export_stream(
            &[window(
                "fra",
                w,
                vec![stamp(answered("ams", &times(10, 20.0)))],
            )],
            "f1",
        ),
    );
    mesh.collect().await;

    let pair = mesh
        .get_json("/api/pair?src=ams&dst=fra&protocol=stamp")
        .await;
    let lost = &pair["forward"]["lost_pings"];
    assert_eq!(lost["total"], 150, "{lost}");
    assert_eq!(
        lost["recent"].as_array().unwrap().len(),
        100,
        "the table still lists the newest 100"
    );
    assert_eq!(
        lost["summary"],
        serde_json::json!([
            {
                "protocol": "stamp",
                "lost": 150,
                "ports": 2,
                "directions": { "forward": 50, "reverse": 100, "unknown": 0 }
            }
        ]),
        "the summary counts all 150 lost Pings: {lost}"
    );

    let (html, _) = mesh.get_text("/pair?src=ams&dst=fra&protocol=stamp").await;
    let page = Html::parse_document(&html);
    let caption: String = page.select(&sel("p.cap")).next().unwrap().text().collect();
    assert!(
        caption.contains("Recent lost Pings: 150, newest 100 shown"),
        "{caption}"
    );
    assert!(
        caption.contains("STAMP 150 over 2 source ports, 50 Forward, 100 Reverse"),
        "{caption}"
    );
    assert_eq!(lost_rows(&page).len(), 100, "only the newest 100 rows");
}

/// Structurally malformed STAMP-only fields on another protocol are still
/// refused whole, like a malformed histogram: nothing stored, cursor
/// unchanged. (An inconsistent reflected count on STAMP is recoverable
/// metadata and is covered below instead.)
#[tokio::test]
async fn an_export_with_structurally_malformed_stamp_fields_is_rejected_whole() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let stream =
        |pair: pingmesh_export::PairWindow| export_stream(&[window("ams", w, vec![pair])], "bad");
    let mut bad = Vec::new();
    let mut tcp_reflected = answered("fra", &times(2, 20.0));
    tcp_reflected.reflected = Some(1);
    bad.push(("reflected on a TCP Pair", stream(tcp_reflected)));
    let mut tcp_direction_hist = answered("fra", &times(2, 20.0));
    tcp_direction_hist.forward_histogram = delays(&[20.0, 20.0]);
    tcp_direction_hist.reverse_histogram = delays(&[20.0, 20.0]);
    bad.push((
        "direction histograms on a TCP Pair",
        stream(tcp_direction_hist),
    ));
    let mut tcp_lost = window("ams", w, vec![answered("fra", &times(2, 20.0))]);
    tcp_lost.lost_pings = vec![LostPing {
        at_ms: (w + 5) * 1000,
        dst: "fra".into(),
        family: Family::Ipv4,
        protocol: Protocol::Tcp,
        src_port: Some(40001),
        cause: Some(LostCause::Timeout),
        direction: Some(LossDirection::Forward),
    }];
    bad.push((
        "loss direction on a TCP lost Ping",
        export_stream(&[tcp_lost], "bad"),
    ));

    for (why, stream) in bad {
        mesh.transport.serve("ams", stream);
        mesh.collect().await;
        let m = mesh.get_json("/api/matrix?protocol=stamp").await;
        assert_eq!(cell(&m, "ams", "fra")["state"], "stale", "{why}");
    }
    // A well-formed STAMP Pair with reflected inside bounds is accepted,
    // proving the rejections were for the structural fault and not the
    // fixtures.
    let mut good = stamp_pair("fra", 2, 23.0, 7.0);
    good.reflected = Some(2);
    mesh.transport.serve("ams", stream(good));
    mesh.collect().await;
    let m = mesh.get_json("/api/matrix?protocol=stamp").await;
    assert_eq!(cell(&m, "ams", "fra")["answered"], 2);
}

/// An inconsistent reflected count is untrusted metadata, not a malformed
/// export: the Controller drops just that field, logs a warning, ingests
/// the rest of the Window (STAMP and TCP pairs alike) and advances the
/// cursor rather than refusing the whole Probe stream forever.
#[tokio::test]
async fn an_inconsistent_stamp_reflected_count_is_dropped_and_the_cursor_advances() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra", "lhr"], ManualClock::at(shown_from(w))).await;
    // One Pair whose count is below its answered Pings and one above its
    // sent Pings, plus a clean TCP Pair in the same Window.
    let mut too_low = stamp_pair("fra", 20, 23.0, 7.0);
    too_low.reflected = Some(10);
    let mut too_high = stamp_pair("lhr", 2, 23.0, 7.0);
    too_high.reflected = Some(3);
    let ams = window(
        "ams",
        w,
        vec![too_low, too_high, answered("fra", &times(5, 20.0))],
    );
    mesh.transport.serve("ams", export_stream(&[ams], "a1"));
    mesh.transport.serve("fra", export_stream(&[], "f1"));
    mesh.transport.serve("lhr", export_stream(&[], "l1"));
    mesh.collect().await;

    assert_eq!(
        mesh.transport.pulls_of("ams"),
        vec![None],
        "the first pull asked from the start"
    );
    let m = mesh.get_json("/api/matrix?protocol=stamp").await;
    for (dst, answered_n) in [("fra", 20), ("lhr", 2)] {
        let c = cell(&m, "ams", dst);
        assert_ne!(c["state"], "stale", "the Window was ingested: {c}");
        assert_eq!(c["sent"], answered_n, "{c}");
        assert_eq!(c["answered"], answered_n, "{c}");
    }
    // The rest of the export was ingested too: the TCP Pair in the same
    // Window is present, not lost with the bad STAMP metadata.
    let tcp = mesh.get_json("/api/matrix").await;
    assert_eq!(cell(&tcp, "ams", "fra")["answered"], 5);

    // The stored summaries dropped the untrusted counts rather than
    // showing the stale numbers.
    for dst in ["fra", "lhr"] {
        let pair = mesh
            .get_json(&format!("/api/pair?src=ams&dst={dst}&protocol=stamp"))
            .await;
        let stamp_history = pair["forward"]["protocols"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["protocol"] == "stamp")
            .expect("a STAMP history");
        let now = stamp_history["windows"].as_array().unwrap().last().unwrap();
        assert_eq!(
            now["reflected"],
            serde_json::Value::Null,
            "the inconsistent count {dst} was dropped: {now}"
        );
    }

    // The cursor moved on, so the next round asks from a1 rather than
    // re-pulling the same Window for ever.
    mesh.transport.serve("ams", export_stream(&[], "a2"));
    mesh.transport.serve("fra", export_stream(&[], "f2"));
    mesh.transport.serve("lhr", export_stream(&[], "l2"));
    mesh.collect().await;
    assert_eq!(
        mesh.transport.pulls_of("ams"),
        vec![None, Some("a1".to_string())],
        "the inconsistent field did not freeze the cursor"
    );
}

/// Issue #50: an archived STAMP page whose range has STAMP rows but no
/// direction readings (e.g. a whole-range outage or no one-way Baseline)
/// still renders the delay-change viewer, so stepping Windows in that view
/// does not close it. The empty chart is honest: no invented paths.
#[tokio::test]
async fn archived_delay_viewer_survives_stamp_rows_without_direction_readings() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let ams = window(
        "ams",
        w,
        vec![
            stamp(answered("fra", &times(10, 20.0))),
            answered("fra", &times(10, 20.0)),
        ],
    );
    let fra = window(
        "fra",
        w,
        vec![
            stamp(answered("ams", &times(10, 20.0))),
            answered("ams", &times(10, 20.0)),
        ],
    );
    mesh.transport.serve("ams", export_stream(&[ams], "a1"));
    mesh.transport.serve("fra", export_stream(&[fra], "f1"));
    mesh.collect().await;
    let pair = mesh
        .get_json(&format!(
            "/api/pair?src=ams&dst=fra&protocol=stamp&range=2h&window={w}"
        ))
        .await;
    assert!(
        pair["forward"]["protocols"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|p| p["windows"].as_array().unwrap())
            .all(|p| p.get("one_way").is_none()),
        "fixture has no direction readings: {pair}"
    );
    let (html, _) = mesh
        .get_text(&format!(
            "/pair?src=ams&dst=fra&protocol=stamp&range=2h&window={w}"
        ))
        .await;
    let page = Html::parse_document(&html);
    let delay = page
        .select(&sel("#graph-forward-stamp-delay"))
        .next()
        .expect("archived delay viewer stays rendered without readings");
    assert!(
        delay.select(&sel(".chart-large svg")).next().is_some(),
        "server-rendered empty delay chart"
    );
    let caption = delay
        .select(&sel(".chart-large .graph-caption"))
        .next()
        .unwrap()
        .text()
        .collect::<String>();
    assert!(caption.contains("Delay change"), "{caption}");
    assert!(
        delay.select(&sel("path.one-way-forward")).next().is_none()
            && delay.select(&sel("path.one-way-reverse")).next().is_none(),
        "no invented direction readings"
    );
    assert!(
        delay.select(&sel(".one-way-note")).next().is_some(),
        "one-way note preserved"
    );
    assert!(
        delay.select(&sel(".graph-step")).next().is_some(),
        "archive navigation controls present"
    );
}

// ---------------------------------------------------------------------------
// Physical-direction loss charts (issue #34)
// ---------------------------------------------------------------------------

/// One Window from `metro` with a STAMP Pair to `dst` carrying `directions`
/// lost Pings: `answered_n` answered plus one lost record per direction in
/// the slice. `None` is a record with no direction at all (an older Agent).
fn stamp_loss_window(
    metro: &str,
    w: i64,
    dst: &str,
    answered_n: u32,
    directions: &[Option<LossDirection>],
) -> pingmesh_export::Window {
    let lost = directions.len() as u32;
    let pair = stamp(with_lost(
        answered(dst, &times(answered_n as usize, 9.0)),
        lost,
    ));
    let mut win = window(metro, w, vec![pair]);
    win.lost_pings = directions
        .iter()
        .enumerate()
        .map(|(i, direction)| lost_stamp((w + i as i64 + 1) * 1000, dst, 40001, *direction))
        .collect();
    win
}

/// The STAMP chart of `section` (`forward` or `reverse`) on the Pair page.
fn stamp_chart<'a>(page: &'a Html, section: &str) -> scraper::ElementRef<'a> {
    page.select(&sel(&format!(
        r#"section.dir[data-direction="{section}"] figure.chart[data-protocol="stamp"]"#
    )))
    .next()
    .unwrap_or_else(|| panic!("no STAMP chart for {section}"))
}

/// A STAMP loss bar: its `data-loss` kind, its physical `data-leg` (if any),
/// and the text of its `<title>`.
type LossBar = (String, Option<String>, String);

fn stamp_loss_bars(page: &Html, section: &str) -> Vec<LossBar> {
    stamp_chart(page, section)
        .select(&sel("svg rect.loss"))
        .map(|r| {
            (
                r.value()
                    .attr("data-loss")
                    .unwrap_or_else(|| panic!("loss bar without data-loss: {:?}", r.value()))
                    .to_string(),
                r.value().attr("data-leg").map(str::to_string),
                r.select(&sel("title"))
                    .next()
                    .map(|t| t.text().collect::<String>())
                    .unwrap_or_default(),
            )
        })
        .collect()
}

fn stamp_point<'a>(
    pair: &'a serde_json::Value,
    direction: &str,
    window_start: i64,
) -> &'a serde_json::Value {
    pair[direction]["protocols"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["protocol"] == "stamp")
        .unwrap_or_else(|| panic!("no STAMP history for {direction}"))["windows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["window_start"] == window_start)
        .unwrap_or_else(|| panic!("no STAMP Window {window_start} for {direction}"))
}

/// Acceptance: only Forward request loss on atl -> jnb shows on that
/// physical leg, not as comparable directional loss on jnb -> atl. The
/// mirrored Pair presents the same physical-direction result with the
/// endpoint labels swapped, and ordered-Pair health is unchanged.
#[tokio::test]
async fn stamp_forward_only_loss_shows_on_that_physical_leg_and_the_mirror_swaps_endpoint_labels() {
    let w = recent_window_start();
    let mesh = TestController::start(&["atl", "jnb"], ManualClock::at(shown_from(w))).await;
    // atl -> jnb: its six losses are Forward (requests lost on atl -> jnb).
    let mut atl = stamp_loss_window("atl", w, "jnb", 54, &[Some(LossDirection::Forward); 6]);
    atl.pairs[0].reflected = Some(54);
    // jnb -> atl: its six losses are Reverse (replies lost on atl -> jnb).
    let mut jnb = stamp_loss_window("jnb", w, "atl", 54, &[Some(LossDirection::Reverse); 6]);
    jnb.pairs[0].reflected = Some(60);
    mesh.transport.serve("atl", export_stream(&[atl], "a1"));
    mesh.transport.serve("jnb", export_stream(&[jnb], "j1"));
    mesh.collect().await;

    let pair = mesh
        .get_json("/api/pair?src=atl&dst=jnb&protocol=stamp")
        .await;
    assert_eq!(
        stamp_point(&pair, "forward", w)["loss_directions"],
        serde_json::json!({ "forward": 6, "reverse": 0, "unknown": 0 }),
        "atl -> jnb lost only on its Forward leg"
    );
    assert_eq!(
        stamp_point(&pair, "reverse", w)["loss_directions"],
        serde_json::json!({ "forward": 0, "reverse": 6, "unknown": 0 }),
        "jnb -> atl lost only on its Reverse leg, the same physical atl -> jnb leg"
    );
    // Both ordered Pairs keep the same health derived from total
    // transaction loss: degraded red, 54 of 60 answered.
    for direction in ["forward", "reverse"] {
        let c = &pair[direction]["cell"];
        assert_eq!(
            (&c["state"], &c["level"], &c["sent"], &c["answered"]),
            (&"degraded".into(), &"red".into(), &60.into(), &54.into()),
            "{direction} health must not change with direction attribution: {c}"
        );
    }

    let (html, _) = mesh.get_text("/pair?src=atl&dst=jnb&protocol=stamp").await;
    let page = Html::parse_document(&html);
    let fwd = stamp_loss_bars(&page, "forward");
    assert_eq!(
        fwd.len(),
        1,
        "one bar segment for the Forward only: {fwd:?}"
    );
    assert_eq!(fwd[0].0, "forward");
    assert_eq!(fwd[0].1.as_deref(), Some("atl->jnb"));
    assert!(
        fwd[0].2.contains("atl") && fwd[0].2.contains("jnb") && fwd[0].2.contains("request lost"),
        "the bar names the physical endpoints: {:?}",
        fwd[0]
    );
    let rev = stamp_loss_bars(&page, "reverse");
    assert_eq!(
        rev.len(),
        1,
        "one bar segment for the mirrored Pair: {rev:?}"
    );
    assert_eq!(rev[0].0, "reverse");
    assert_eq!(
        rev[0].1.as_deref(),
        Some("atl->jnb"),
        "jnb -> atl's Reverse loss is still on physical atl -> jnb"
    );
    assert!(
        rev[0].2.contains("atl") && rev[0].2.contains("jnb") && rev[0].2.contains("reply lost"),
        "the mirrored bar names the same physical endpoints: {:?}",
        rev[0]
    );
    for section in ["forward", "reverse"] {
        let bars = stamp_loss_bars(&page, section);
        assert!(
            bars.iter().all(|b| b.1.as_deref() != Some("jnb->atl")),
            "{section} must show no comparable loss on jnb -> atl: {bars:?}"
        );
        let fig = stamp_chart(&page, section);
        assert!(fig.select(&sel("rect.loss-unknown")).next().is_none());
        assert!(
            fig.select(&sel("rect.loss-forward")).count()
                + fig.select(&sel("rect.loss-reverse")).count()
                == 1
        );
    }
    let fwd_text = stamp_chart(&page, "forward")
        .text()
        .collect::<Vec<_>>()
        .join(" ");
    let fwd_text = fwd_text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        fwd_text.contains("Forward leg atl \u{2192} jnb (request lost): 6 lost in 2 h"),
        "{fwd_text}"
    );
    assert!(
        fwd_text.contains("Reverse leg jnb \u{2192} atl (reply lost): 0 lost in 2 h"),
        "{fwd_text}"
    );
    assert!(
        fwd_text.contains("transaction loss (request or reply) 10.0% now"),
        "the total is labelled as request-or-reply transaction loss: {fwd_text}"
    );
    let fwd_svg = stamp_chart(&page, "forward")
        .select(&sel("svg"))
        .next()
        .expect("forward STAMP chart has an SVG");
    assert_eq!(
        fwd_svg.value().attr("aria-label"),
        Some("STAMP p50 and loss by physical direction of atl to jnb, last 2 hours"),
        "the label names physical direction once, without duplicating loss"
    );
    // Issue #50: the enlarged STAMP chart keeps the same stacked loss bars
    // (direction attributes, legs, titles), legend and hatch.
    let large_stamp = page
        .select(&sel("#graph-forward-stamp .chart-large svg"))
        .next()
        .expect("enlarged STAMP SVG");
    let large_bars: Vec<LossBar> = large_stamp
        .select(&sel("rect.loss"))
        .map(|r| {
            (
                r.value().attr("data-loss").unwrap().to_string(),
                r.value().attr("data-leg").map(str::to_string),
                r.select(&sel("title"))
                    .next()
                    .map(|t| t.text().collect::<String>())
                    .unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        large_bars, fwd,
        "enlarged bars preserve direction and titles"
    );
    let large_stale = large_stamp
        .select(&sel("rect.stale"))
        .next()
        .expect("Stale hatch in enlarged STAMP chart");
    assert_eq!(
        large_stale.value().attr("fill"),
        Some("url(#stale-hatch-forward-stamp-large)")
    );
    let large_legend = page
        .select(&sel(r#"#graph-forward-stamp .chart-large .loss-legend[data-scope="stamp-loss-by-direction"]"#))
        .next()
        .expect("STAMP legend in enlarged view");
    let large_legend = large_legend
        .text()
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        large_legend.contains("Forward leg atl \u{2192} jnb (request lost): 6 lost in 2 h")
            && large_legend.contains("Reverse leg jnb \u{2192} atl (reply lost): 0 lost in 2 h"),
        "{large_legend}"
    );
    let large_stamp_times = large_stamp.select(&sel("text.time")).count();
    assert!((6..=10).contains(&large_stamp_times), "{large_stamp_times}");
    let large_stamp_ys = large_stamp.select(&sel("text.y")).count();
    assert!((5..=7).contains(&large_stamp_ys), "{large_stamp_ys}");
    let rev_text = stamp_chart(&page, "reverse")
        .text()
        .collect::<Vec<_>>()
        .join(" ");
    let rev_text = rev_text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        rev_text.contains("Forward leg jnb \u{2192} atl (request lost): 0 lost in 2 h"),
        "{rev_text}"
    );
    assert!(
        rev_text.contains("Reverse leg atl \u{2192} jnb (reply lost): 6 lost in 2 h"),
        "{rev_text}"
    );

    // Opening the mirrored Pair itself: the two section labels swap, while
    // the heavy segment remains on the physical atl -> jnb leg.
    let (mirror_html, _) = mesh.get_text("/pair?src=jnb&dst=atl&protocol=stamp").await;
    let mirror = Html::parse_document(&mirror_html);
    let mfwd = stamp_loss_bars(&mirror, "forward");
    assert_eq!(mfwd.len(), 1);
    assert_eq!(mfwd[0].0, "reverse");
    assert_eq!(mfwd[0].1.as_deref(), Some("atl->jnb"));
    let mrev = stamp_loss_bars(&mirror, "reverse");
    assert_eq!(mrev.len(), 1);
    assert_eq!(mrev[0].0, "forward");
    assert_eq!(mrev[0].1.as_deref(), Some("atl->jnb"));
    let mfwd_text = stamp_chart(&mirror, "forward")
        .text()
        .collect::<Vec<_>>()
        .join(" ");
    let mfwd_text = mfwd_text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        mfwd_text.contains("Forward leg jnb \u{2192} atl (request lost): 0 lost in 2 h"),
        "{mfwd_text}"
    );
    assert!(
        mfwd_text.contains("Reverse leg atl \u{2192} jnb (reply lost): 6 lost in 2 h"),
        "{mfwd_text}"
    );
}

/// Acceptance: Reverse-only loss has its own explicit fixture and shows on
/// the destination -> source physical leg only.
#[tokio::test]
async fn stamp_reverse_only_loss_shows_only_on_the_reverse_physical_leg() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let ams = stamp_loss_window("ams", w, "fra", 55, &[Some(LossDirection::Reverse); 5]);
    let fra = window("fra", w, vec![stamp(answered("ams", &times(60, 9.0)))]);
    mesh.transport.serve("ams", export_stream(&[ams], "a1"));
    mesh.transport.serve("fra", export_stream(&[fra], "f1"));
    mesh.collect().await;

    let pair = mesh
        .get_json("/api/pair?src=ams&dst=fra&protocol=stamp")
        .await;
    assert_eq!(
        stamp_point(&pair, "forward", w)["loss_directions"],
        serde_json::json!({ "forward": 0, "reverse": 5, "unknown": 0 })
    );
    assert_eq!(
        stamp_point(&pair, "reverse", w)["loss_directions"],
        serde_json::json!({ "forward": 0, "reverse": 0, "unknown": 0 })
    );

    let (html, _) = mesh.get_text("/pair?src=ams&dst=fra&protocol=stamp").await;
    let page = Html::parse_document(&html);
    let bars = stamp_loss_bars(&page, "forward");
    assert_eq!(bars.len(), 1, "{bars:?}");
    assert_eq!(bars[0].0, "reverse");
    assert_eq!(bars[0].1.as_deref(), Some("fra->ams"));
    assert!(
        bars[0].2.contains("fra") && bars[0].2.contains("ams") && bars[0].2.contains("reply lost"),
        "{:?}",
        bars[0]
    );
    assert!(
        stamp_loss_bars(&page, "reverse").is_empty(),
        "the clean reverse Pair has no loss bar"
    );
    let text = stamp_chart(&page, "forward")
        .text()
        .collect::<Vec<_>>()
        .join(" ");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        text.contains("Forward leg ams \u{2192} fra (request lost): 0 lost in 2 h"),
        "{text}"
    );
    assert!(
        text.contains("Reverse leg fra \u{2192} ams (reply lost): 5 lost in 2 h"),
        "{text}"
    );
}

/// Acceptance: unknown loss, and historical Windows with no usable
/// attribution, stay unknown/total only. They are never assigned to a
/// direction retrospectively.
#[tokio::test]
async fn stamp_unknown_and_historical_unattributed_loss_stays_unknown() {
    let w = recent_window_start();
    let historical = w - 60;
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    // Historical Window: 6 lost, but its Agent stored no lost-Ping records.
    let historical_ams = window(
        "ams",
        historical,
        vec![stamp(with_lost(answered("fra", &times(54, 9.0)), 6))],
    );
    // Current Window: 3 told-but-unknown records and 3 records with no
    // direction at all. Neither says which physical leg they were on.
    let current_ams = stamp_loss_window(
        "ams",
        w,
        "fra",
        54,
        &[
            Some(LossDirection::Unknown),
            Some(LossDirection::Unknown),
            Some(LossDirection::Unknown),
            None,
            None,
            None,
        ],
    );
    let historical_fra = window(
        "fra",
        historical,
        vec![stamp(answered("ams", &times(60, 9.0)))],
    );
    let current_fra = window("fra", w, vec![stamp(answered("ams", &times(60, 9.0)))]);
    mesh.transport
        .serve("ams", export_stream(&[historical_ams, current_ams], "a2"));
    mesh.transport
        .serve("fra", export_stream(&[historical_fra, current_fra], "f2"));
    mesh.collect().await;

    let pair = mesh
        .get_json("/api/pair?src=ams&dst=fra&protocol=stamp")
        .await;
    for window_start in [historical, w] {
        assert_eq!(
            stamp_point(&pair, "forward", window_start)["loss_directions"],
            serde_json::json!({ "forward": 0, "reverse": 0, "unknown": 6 }),
            "Window {window_start} must not guess a direction"
        );
        assert_eq!(
            stamp_point(&pair, "forward", window_start)["loss_pct"],
            10.0
        );
    }

    let (html, _) = mesh.get_text("/pair?src=ams&dst=fra&protocol=stamp").await;
    let page = Html::parse_document(&html);
    let bars = stamp_loss_bars(&page, "forward");
    assert_eq!(
        bars.len(),
        2,
        "both lossy Windows have an unknown bar: {bars:?}"
    );
    for bar in &bars {
        assert_eq!(bar.0, "unknown", "{bar:?}");
        assert_eq!(
            bar.1, None,
            "unknown loss has no physical direction: {bar:?}"
        );
        assert!(bar.2.contains("Unknown/unattributable loss"), "{bar:?}");
    }
    let figure = stamp_chart(&page, "forward");
    assert_eq!(
        figure.select(&sel("rect.loss-forward")).count()
            + figure.select(&sel("rect.loss-reverse")).count(),
        0,
        "no directional segment for unattributed loss"
    );
    let text = figure.text().collect::<Vec<_>>().join(" ");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        text.contains("unknown/unattributable: 12 lost in 2 h"),
        "{text}"
    );
    assert!(
        text.contains("Forward leg ams \u{2192} fra (request lost): 0 lost in 2 h"),
        "{text}"
    );
    assert!(
        text.contains("Reverse leg fra \u{2192} ams (reply lost): 0 lost in 2 h"),
        "{text}"
    );
}
