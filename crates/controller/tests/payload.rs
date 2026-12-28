//! Seam 2: the Payload Matrix, chosen with the protocol toggle, is coloured
//! by Payload Pings alone. Observed over HTTP (JSON and HTML).
//!
//! Payload Pings run about 6 per Window, so their loss is judged over the
//! shown Window and the 9 before it (`payload_loss_windows`, default 10):
//! up to 60 Pings, as many as TCP sends in one Window. Unreachable and
//! latency stay per Window. Worked numbers, with the default limits (yellow
//! over 0.5%, red over 2%):
//!
//! - 1 of 60 lost = 1.67%: yellow (the same as 1 lost TCP Ping of 60);
//! - 3 of 6 in one Window with 54 clean before = 3/60 = 5%: red;
//! - 3 of 6 in each of 10 Windows = 30/60 = 50%: red;
//! - 0 of 6 answered in the shown Window: Unreachable at once.

mod support;

use pingmesh_export::{Family, PairWindow, Protocol, Window};
use scraper::{Html, Selector};
use support::*;

fn payload(p: PairWindow) -> PairWindow {
    p.with(Family::Ipv4, Protocol::Payload)
}

fn icmp(p: PairWindow) -> PairWindow {
    p.with(Family::Ipv4, Protocol::Icmp)
}

/// `from_k..=to_k` Windows (k minutes after `w0`) from `ams` with these
/// Payload Pings to `dst`.
fn payload_windows(w0: i64, ks: std::ops::RangeInclusive<i64>, pair: PairWindow) -> Vec<Window> {
    ks.map(|k| window("ams", w0 + 60 * k, vec![pair.clone()]))
        .collect()
}

#[tokio::test]
async fn a_large_packet_drop_shows_in_the_payload_matrix_while_tcp_and_icmp_stay_healthy() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra", "lhr"], ManualClock::at(shown_from(w))).await;
    // The 9 Windows before: every Payload Ping answered (6 per Window).
    let mut windows: Vec<Window> = (0..=8)
        .map(|k| {
            let clean = vec![
                payload(answered("fra", &times(6, 20.0))),
                payload(answered("lhr", &times(6, 9.0))),
            ];
            window("ams", w - 540 + 60 * k, clean)
        })
        .collect();
    // ams → fra drops large packets: its 6 Payload Pings are all lost.
    // ams → lhr loses 1 of 6, in a single Window.
    let pairs = vec![
        answered("fra", &times(60, 20.0)),
        icmp(answered("fra", &times(60, 19.0))),
        payload(unanswered("fra", 6)),
        answered("lhr", &times(60, 8.0)),
        icmp(answered("lhr", &times(60, 8.0))),
        payload(with_lost(answered("lhr", &times(5, 9.0)), 1)),
    ];
    windows.push(window("ams", w, pairs));
    mesh.transport.serve("ams", export_stream(&windows, "a1"));
    mesh.collect().await;

    for view in ["/api/matrix", "/api/matrix?protocol=icmp"] {
        let m = mesh.get_json(view).await;
        for dst in ["fra", "lhr"] {
            assert_eq!(cell(&m, "ams", dst)["state"], "healthy", "{view} {dst}");
        }
    }
    let m = mesh.get_json("/api/matrix?protocol=payload").await;
    assert_eq!(m["protocol"], "payload");
    // All lost in the shown Window: Unreachable at once, whatever the
    // history. The span is 10 Windows: 60 sent, the 54 earlier ones answered.
    let fra = cell(&m, "ams", "fra");
    assert_eq!(
        (&fra["state"], &fra["sent"], &fra["answered"]),
        (&"unreachable".into(), &6.into(), &0.into())
    );
    assert_eq!(
        (
            &fra["loss_windows"],
            &fra["loss_sent"],
            &fra["loss_answered"]
        ),
        (&10.into(), &60.into(), &54.into())
    );
    // One lost Payload Ping of 6 used to be 16.7%: red. Over 10 Windows it
    // is 1 of 60 = 1.67%: yellow, like one lost TCP Ping of 60.
    let lhr = cell(&m, "ams", "lhr");
    assert_eq!(
        (&lhr["state"], &lhr["level"], &lhr["sent"], &lhr["answered"]),
        (&"degraded".into(), &"yellow".into(), &6.into(), &5.into())
    );
    assert_eq!(
        (
            &lhr["loss_windows"],
            &lhr["loss_sent"],
            &lhr["loss_answered"]
        ),
        (&10.into(), &60.into(), &59.into())
    );
    assert_close(&lhr["p50_ms"], 9.0, 1.0);
    // TCP and ICMP are judged on the shown Window alone.
    let tcp = mesh.get_json("/api/matrix").await;
    let c = cell(&tcp, "ams", "fra");
    assert_eq!(
        (&c["loss_windows"], &c["loss_sent"], &c["loss_answered"]),
        (&1.into(), &60.into(), &60.into())
    );

    // The Pair page and the Map judge the same way.
    let pair = mesh
        .get_json("/api/pair?src=ams&dst=lhr&protocol=payload")
        .await;
    assert_eq!(pair["forward"]["cell"]["state"], "degraded");
    assert_eq!(pair["forward"]["cell"]["level"], "yellow");
    assert_eq!(pair["forward"]["cell"]["loss_sent"], 60);
    let map = mesh
        .get_json("/api/map?protocol=payload&metro=ams&dir=from")
        .await;
    let peer = |id: &str| {
        map["peers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["metro"] == id)
            .unwrap_or_else(|| panic!("no peer {id} in {map}"))
    };
    assert_eq!(
        (&peer("fra")["state"], &peer("fra")["level"]),
        (&"unreachable".into(), &serde_json::Value::Null)
    );
    assert_eq!(
        (&peer("lhr")["state"], &peer("lhr")["level"]),
        (&"degraded".into(), &"yellow".into())
    );

    // In the HTML, the protocol switch's Payload link leads to the same view.
    let (html, _) = mesh.get_text("/").await;
    let page = Html::parse_document(&html);
    let link = Selector::parse("nav.seg a").unwrap();
    let href = page
        .select(&link)
        .find(|a| a.text().collect::<String>() == "Payload")
        .expect("a Payload link in the protocol switch")
        .value()
        .attr("href")
        .unwrap()
        .to_string();
    let (html, _) = mesh.get_text(&href).await;
    let page = Html::parse_document(&html);
    let state_of = |dst: &str| {
        let td = Selector::parse(&format!(r#"td[data-src="ams"][data-dst="{dst}"]"#)).unwrap();
        page.select(&td)
            .next()
            .unwrap()
            .value()
            .attr("data-state")
            .unwrap()
            .to_string()
    };
    assert_eq!(
        (state_of("fra"), state_of("lhr")),
        ("unreachable".into(), "degraded".into())
    );
    let current: Vec<String> = page
        .select(&Selector::parse(r#"[aria-current="page"]"#).unwrap())
        .map(|e| e.text().collect())
        .collect();
    assert_eq!(current, ["Matrix", "IPv4", "Payload"]);
}

#[tokio::test]
async fn sustained_payload_loss_is_red_and_tcp_loss_is_still_judged_per_window() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    // ams → fra loses 3 of 6 Payload Pings in each of the last 10 Windows
    // (30 of 60 = 50%: red). Its TCP Pings lose 2 of 60 in the shown Window
    // only (3.3%: red, with nothing to dilute it).
    let half = payload(with_lost(answered("fra", &times(3, 20.0)), 3));
    let mut windows = payload_windows(w - 540, 0..=9, half);
    windows[9]
        .pairs
        .push(with_lost(answered("fra", &times(58, 20.0)), 2));
    mesh.transport.serve("ams", export_stream(&windows, "a1"));
    mesh.collect().await;

    let m = mesh.get_json("/api/matrix?protocol=payload").await;
    let c = cell(&m, "ams", "fra");
    assert_eq!(
        (
            &c["state"],
            &c["level"],
            &c["loss_sent"],
            &c["loss_answered"]
        ),
        (&"degraded".into(), &"red".into(), &60.into(), &30.into())
    );
    let tcp = mesh.get_json("/api/matrix").await;
    assert_eq!(cell(&tcp, "ams", "fra")["level"], "red");
}

#[tokio::test]
async fn payload_loss_windows_in_the_config_sets_the_span() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let mut windows = payload_windows(w - 540, 0..=8, payload(answered("fra", &times(6, 20.0))));
    windows.push(window(
        "ams",
        w,
        vec![payload(with_lost(answered("fra", &times(5, 20.0)), 1))],
    ));
    mesh.transport.serve("ams", export_stream(&windows, "a1"));
    mesh.collect().await;
    let m = mesh.get_json("/api/matrix?protocol=payload").await;
    assert_eq!(cell(&m, "ams", "fra")["level"], "yellow");

    // A span of one Window judges the single drop on its own: 1 of 6 = red.
    let mesh = mesh
        .restart_with_toml("[thresholds]\npayload_loss_windows = 1\n")
        .await;
    let m = mesh.get_json("/api/matrix?protocol=payload").await;
    let c = cell(&m, "ams", "fra");
    assert_eq!(
        (&c["level"], &c["loss_windows"], &c["loss_sent"]),
        (&"red".into(), &1.into(), &6.into())
    );
}

#[tokio::test]
async fn transitions_follow_the_payload_span_a_single_drop_stays_degraded_until_it_ages_out() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let primary = TestController::start_over_with(
        &["ams", "fra"],
        ManualClock::at(shown_from(w0)),
        &agents,
        |c| c.primary = true,
    )
    .await;
    // Window 10 loses one Payload Ping of 6; the rest are clean. That drop
    // is in the span of Windows 10 to 19 (1 of 60: yellow), and out of it
    // in Window 20.
    for k in 0..=20 {
        let pair = if k == 10 {
            payload(with_lost(answered("fra", &times(5, 20.0)), 1))
        } else {
            payload(answered("fra", &times(6, 20.0)))
        };
        agents.finish(window("ams", w0 + 60 * k, vec![pair]));
        primary.clock.set(shown_from(w0 + 60 * k));
        primary.collect().await;
    }

    let payload_transition = |previous: &str, new: &str, k: i64| Transition {
        protocol: "payload".into(),
        ..Transition::tcp4("ams", "fra", previous, new, w0 + 60 * k)
    };
    assert_eq!(
        primary.transitions().await,
        vec![
            payload_transition("healthy", "degraded", 10),
            payload_transition("degraded", "healthy", 20),
        ]
    );
}
