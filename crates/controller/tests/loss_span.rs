//! Seam 2: TCP and ICMP loss is judged over a span of Windows, not one (ADR-0008).
//!
//! One Window holds 60 Pings, so two stray losses in it are 3.3%, "red" under the old rule, and a
//! steady 1% (0.6 Pings a Window) is invisible. The defaults are now `loss_windows = 15` (about
//! 900 Pings) and red over 1% (`red_loss_pct = 1.0`). Worked numbers with 15 full Windows:
//!
//! - 2 lost of 900 = 0.22%: healthy (it was red as 2 of 60);
//! - 9 lost of 900 = 1.00%: not over 1%, so yellow; 10 lost = 1.11%: red;
//! - 60 sent and none answered in the shown Window: Unreachable at once, whatever the span.
//!
//! The fixtures of the other tests keep one-Window loss (`support::fixture_thresholds`); here the
//! Controller is restarted from TOML so it reads the real defaults.

mod support;

use pingmesh_controller::config::WebhookFormat;
use pingmesh_export::{Family, PairWindow, Protocol, Window};
use support::alerts::{WebhookReceiver, at};
use support::*;

fn icmp(p: PairWindow) -> PairWindow {
    p.with(Family::Ipv4, Protocol::Icmp)
}

/// `n` Windows of 60 answered Pings from `ams` to each of `dsts`, from Window `first`.
fn clean_windows(first: i64, n: i64, dsts: &[&str]) -> Vec<Window> {
    (0..n)
        .map(|k| {
            let pairs = dsts
                .iter()
                .map(|d| answered(d, &times(60, 20.0)))
                .collect();
            window("ams", first + 60 * k, pairs)
        })
        .collect()
}

#[tokio::test]
async fn two_stray_losses_in_a_minute_are_healthy_over_the_default_span_but_red_in_one_window() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    // 14 clean Windows, then one with 2 of 60 lost, TCP and ICMP alike.
    let mut windows = clean_windows(w - 14 * 60, 14, &["fra"]);
    windows.push(window(
        "ams",
        w,
        vec![
            with_lost(answered("fra", &times(58, 20.0)), 2),
            icmp(with_lost(answered("fra", &times(58, 20.0)), 2)),
        ],
    ));
    // The clean Windows have no ICMP: add it so the ICMP span is full too.
    for win in windows.iter_mut().take(14) {
        win.pairs.push(icmp(answered("fra", &times(60, 20.0))));
    }
    mesh.transport.serve("ams", export_stream(&windows, "a1"));
    mesh.collect().await;

    // The test fixtures' rule (one Window, red over 2%): 2 of 60 = 3.3%.
    let m = mesh.get_json("/api/matrix").await;
    assert_eq!(cell(&m, "ams", "fra")["level"], "red");

    // The defaults: 2 of 900 = 0.22%.
    let mesh = mesh.restart_with_toml("").await;
    for view in ["/api/matrix", "/api/matrix?protocol=icmp"] {
        let m = mesh.get_json(view).await;
        let c = cell(&m, "ams", "fra");
        assert_eq!(c["state"], "healthy", "{view}: {c}");
        assert_eq!(
            (&c["loss_windows"], &c["loss_sent"], &c["loss_answered"]),
            (&15.into(), &900.into(), &898.into()),
            "{view}"
        );
        // The shown Window's own counts are still its own.
        assert_eq!((&c["sent"], &c["answered"]), (&60.into(), &58.into()), "{view}");
    }

    // loss_windows = 1 and red over 2% bring the old rule back.
    let mesh = mesh
        .restart_with_toml("[thresholds]\nloss_windows = 1\nred_loss_pct = 2.0\n")
        .await;
    let m = mesh.get_json("/api/matrix").await;
    assert_eq!(cell(&m, "ams", "fra")["level"], "red");
}

#[tokio::test]
async fn one_percent_of_the_span_is_the_limit_yellow_at_one_percent_red_over_it() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra", "lhr"], ManualClock::at(shown_from(w))).await;
    // 15 Windows (the last is `w`); one Ping lost per Window for the last 9 of them to fra (9/900 = 1.00%)
    // and for 10 of them to lhr (10/900 = 1.11%).
    let windows: Vec<Window> = (0..15)
        .map(|k| {
            let lost = |n: i64, d: &str| {
                if k >= 15 - n {
                    with_lost(answered(d, &times(59, 20.0)), 1)
                } else {
                    answered(d, &times(60, 20.0))
                }
            };
            window("ams", w - 14 * 60 + 60 * k, vec![lost(9, "fra"), lost(10, "lhr")])
        })
        .collect();
    mesh.transport.serve("ams", export_stream(&windows, "a1"));
    mesh.collect().await;
    let mesh = mesh.restart_with_toml("").await;
    let m = mesh.get_json("/api/matrix").await;
    let (fra, lhr) = (cell(&m, "ams", "fra"), cell(&m, "ams", "lhr"));
    assert_eq!((&fra["state"], &fra["level"]), (&"degraded".into(), &"yellow".into()), "{fra}");
    assert_eq!((&lhr["state"], &lhr["level"]), (&"degraded".into(), &"red".into()), "{lhr}");
    assert_eq!((&lhr["loss_sent"], &lhr["loss_answered"]), (&900.into(), &890.into()));
}

#[tokio::test]
async fn a_pair_that_answers_nothing_in_the_shown_window_is_unreachable_at_once() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let mut windows = clean_windows(w - 14 * 60, 14, &["fra"]);
    windows.push(window("ams", w, vec![unanswered("fra", 60)]));
    mesh.transport.serve("ams", export_stream(&windows, "a1"));
    mesh.collect().await;
    let mesh = mesh.restart_with_toml("").await;
    let m = mesh.get_json("/api/matrix").await;
    assert_eq!(cell(&m, "ams", "fra")["state"], "unreachable");
}

// --- Alerts, end to end -----------------------------------------------------------------------

const PROBES: [&str; 3] = ["ams", "fra", "sjc"];

/// Every Probe finishes Window `k`; `lost(src, dst, k)` Pings of the 60 to `dst` are lost.
fn finish_all(agents: &FakeAgents, w0: i64, k: i64, lost: &dyn Fn(&str, &str, i64) -> u32) {
    for src in PROBES {
        let pairs = PROBES
            .iter()
            .filter(|d| **d != src)
            .map(|d| with_lost(answered(d, &times(60 - lost(src, d, k) as usize, 20.0)), lost(src, d, k)))
            .collect();
        agents.finish(window(src, at(w0, k), pairs));
    }
}

#[tokio::test]
async fn stray_losses_never_alert_but_one_percent_that_lasts_does() {
    let receiver = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = TestController::start_over_with(&PROBES, ManualClock::at(shown_from(w0)), &agents, |c| {
        c.primary = true;
        c.thresholds = Default::default(); // ADR-0008's defaults, not the fixtures' rule
        c.alerts.webhooks.push(receiver.webhook("ops", WebhookFormat::Json));
    })
    .await;
    let bad = |s: &str, d: &str| (s, d) == ("ams", "fra");
    // Windows 0 to 14 are clean. Windows 15, 16 and 17 lose 2 of 60 to fra: three red Windows in a
    // row under the old rule (3.3% each), which used to fire. Over 15 Windows they are 2, 4 and 6
    // of 900: healthy, healthy, yellow (0.67%). Then every Window loses 1 (1.67% on its own: yellow
    // under the old rule, which never alerted): the span passes 1% at Window 21 (10 of 900) and
    // the Alert fires after 3 red Windows, at Window 23.
    let lost = |s: &str, d: &str, k: i64| -> u32 {
        match (bad(s, d), k) {
            (true, 15..=17) => 2,
            (true, 18..) => 1,
            _ => 0,
        }
    };
    for k in 0..=22 {
        finish_all(&agents, w0, k, &lost);
        c.clock.set(shown_from(at(w0, k)));
        c.collect().await;
        assert_eq!(receiver.events("ops"), [], "no Alert yet at Window {k}");
    }
    finish_all(&agents, w0, 23, &lost);
    c.clock.set(shown_from(at(w0, 23)));
    c.collect().await;
    let events = receiver.events("ops");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].0, format!("ipv4/tcp/pair:ams>fra@{}", at(w0, 21)));
    assert_eq!(events[0].1, "firing");
}

#[tokio::test]
async fn a_thin_span_judges_no_loss_but_shows_the_counts_and_still_sees_unreachable() {
    // ADR-0008: a new Pair's first Windows hold too few Pings for a percentage to mean anything
    // (1 lost of 82 is 1.2%; a true 0.3% gives that one time in five). Loss is judged only once
    // the span holds 300 Pings (`loss_min_pings`); the counts are shown from the start.
    let w = recent_window_start();
    let thin = |lost: u32| {
        vec![
            window("ams", w - 60, vec![answered("fra", &times(22, 20.0))]),
            window("ams", w, vec![with_lost(answered("fra", &times(60 - lost as usize, 20.0)), lost)]),
        ]
    };
    for lost in [1, 5] {
        // 5 of 82 is 6%: far over any limit, and still not judged in 82 Pings.
        let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
        mesh.transport.serve("ams", export_stream(&thin(lost), "a1"));
        mesh.collect().await;
        let mesh = mesh.restart_with_toml("").await;
        let m = mesh.get_json("/api/matrix").await;
        let c = cell(&m, "ams", "fra");
        assert_eq!(c["state"], "healthy", "{lost} lost: {c}");
        assert_eq!((&c["loss_judged"], &c["loss_sent"]), (&false.into(), &82.into()), "{c}");
        assert_eq!(c["loss_answered"], 82 - lost, "the counts are shown: {c}");
        let (page, _) = mesh.get_text("/").await;
        assert!(page.contains("loss is not judged yet"), "the tooltip says why");
    }

    // Nothing answered is Unreachable at once, thin span or not.
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let windows = vec![window("ams", w, vec![unanswered("fra", 60)])];
    mesh.transport.serve("ams", export_stream(&windows, "a1"));
    mesh.collect().await;
    let mesh = mesh.restart_with_toml("").await;
    let m = mesh.get_json("/api/matrix").await;
    assert_eq!(cell(&m, "ams", "fra")["state"], "unreachable");
}

#[tokio::test]
async fn once_the_span_holds_300_pings_loss_is_judged_and_four_lost_are_red() {
    // 5 Windows = 300 Pings: red needs more than 1%, so 4 lost (1.33%); 3 lost (1%) is yellow.
    let w = recent_window_start();
    for (lost, want) in [(3, "yellow"), (4, "red")] {
        let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
        let mut windows = clean_windows(w - 4 * 60, 4, &["fra"]);
        windows.push(window("ams", w, vec![with_lost(answered("fra", &times(60 - lost, 20.0)), lost as u32)]));
        mesh.transport.serve("ams", export_stream(&windows, "a1"));
        mesh.collect().await;
        let mesh = mesh.restart_with_toml("").await;
        let m = mesh.get_json("/api/matrix").await;
        let c = cell(&m, "ams", "fra");
        assert_eq!(c["loss_judged"], true, "{c}");
        assert_eq!(c["loss_sent"], 300);
        assert_eq!(c["level"], want, "{lost} lost of 300: {c}");
    }
    // The gate is a setting: 0 judges at once.
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let windows = vec![
        window("ams", w - 60, vec![answered("fra", &times(22, 20.0))]),
        window("ams", w, vec![with_lost(answered("fra", &times(55, 20.0)), 5)]),
    ];
    mesh.transport.serve("ams", export_stream(&windows, "a1"));
    mesh.collect().await;
    let mesh = mesh.restart_with_toml("[thresholds]\nloss_min_pings = 0\n").await;
    let m = mesh.get_json("/api/matrix").await;
    assert_eq!(cell(&m, "ams", "fra")["level"], "red");
}

#[tokio::test]
async fn a_burst_that_is_over_stops_colouring_after_five_quiet_windows() {
    // A 10 s blackhole loses 10 of 60 in one Window: 10 of 900 is 1.11%, over the limit for the 15
    // Windows it stays in the span. Once the last 5 Windows lost nothing (`loss_recent_windows`) it no longer
    // colours the cell; the counts and the tooltip still say so.
    let w = recent_window_start();
    let burst_at = |quiet: i64| {
        (0..15)
            .map(|k| {
                let lost = if k == 14 - quiet { 10 } else { 0 };
                window("ams", w - 14 * 60 + 60 * k, vec![with_lost(answered("fra", &times(60 - lost as usize, 20.0)), lost)])
            })
            .collect::<Vec<Window>>()
    };
    for (quiet, want_level, recent) in [(0, Some("red"), true), (4, Some("red"), true), (5, None, false)] {
        let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
        mesh.transport.serve("ams", export_stream(&burst_at(quiet), "a1"));
        mesh.collect().await;
        let mesh = mesh.restart_with_toml("").await;
        let m = mesh.get_json("/api/matrix").await;
        let c = cell(&m, "ams", "fra");
        assert_eq!(c["loss_sent"], 900);
        assert_eq!(c["loss_answered"], 890, "the counts stay: {c}");
        assert_eq!(c["level"], serde_json::json!(want_level), "{quiet} quiet Windows: {c}");
        assert_eq!(c["loss_recent"], recent, "{c}");
    }
    // `loss_recent_windows = 0` keeps it red for the whole span.
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    mesh.transport.serve("ams", export_stream(&burst_at(8), "a1"));
    mesh.collect().await;
    let mesh = mesh.restart_with_toml("[thresholds]\nloss_recent_windows = 0\n").await;
    let m = mesh.get_json("/api/matrix").await;
    assert_eq!(cell(&m, "ams", "fra")["level"], "red");
}

#[tokio::test]
async fn icmp_loss_needs_three_times_the_loss_of_tcp_to_colour_a_cell() {
    // 12 of 900 lost (1.33%) in the last Windows: red for TCP, not for ICMP (limits x3: red over
    // 3%, yellow over 1.5%). 30 of 900 (3.3%) is red for ICMP too.
    let w = recent_window_start();
    for (lost_per_window, icmp_level) in [(1, None), (2, Some("red"))] {
        let tcp_lost = if lost_per_window == 1 { 12 } else { 30 };
        let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
        // 15 Windows of 60; lose `tcp_lost` in total, spread so that the last 5 Windows lose some.
        let windows: Vec<Window> = (0..15)
            .map(|k| {
                let lost = tcp_lost / 15 + usize::from(k < tcp_lost % 15);
                let make = |proto: Protocol| {
                    with_lost(answered("fra", &times(60 - lost, 20.0)), lost as u32).with(Family::Ipv4, proto)
                };
                window("ams", w - 14 * 60 + 60 * k as i64, vec![make(Protocol::Tcp), make(Protocol::Icmp)])
            })
            .collect();
        mesh.transport.serve("ams", export_stream(&windows, "a1"));
        mesh.collect().await;
        let mesh = mesh.restart_with_toml("").await;
        let tcp = mesh.get_json("/api/matrix").await;
        assert_eq!(cell(&tcp, "ams", "fra")["level"], "red", "TCP {tcp}");
        let icmp = mesh.get_json("/api/matrix?protocol=icmp").await;
        assert_eq!(cell(&icmp, "ams", "fra")["level"], serde_json::json!(icmp_level), "ICMP, {tcp_lost} lost: {icmp}");
    }
}
