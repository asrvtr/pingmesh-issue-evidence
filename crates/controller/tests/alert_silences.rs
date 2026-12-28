//! Silences (ticket 20), at Seam 2: a Probe's Alerts are held back by a
//! manual Silence (`silence --metro X --for ...`), while the Primary
//! upgrades it, and after a noticed or recorded Rebuild; the Probe still
//! shows its state. Same scenario world as `alerts.rs`.

mod support;

use std::sync::Arc;
use std::time::Duration;

use pingmesh_controller::Clock;
use pingmesh_controller::config::WebhookFormat;
use pingmesh_controller::silence::OPERATION_LEASE_SECS;
use pingmesh_controller::upgrade::AgentRelease;
use pingmesh_export::{Family, Protocol};
use support::alerts::{Q, WebhookReceiver, at, pair};
use support::cloud::{StubCloud, plan};
use support::*;

const PROBES: [&str; 5] = ["ams", "fra", "sjc", "nrt", "syd"];

fn finish_all(agents: &FakeAgents, w0: i64, k: i64, q: &dyn Fn(&str, &str) -> Q) {
    support::alerts::finish_all(agents, &PROBES, w0, k, q, &[]);
}

async fn round(c: &TestController, w0: i64, k: i64) {
    c.clock.set(shown_from(at(w0, k)));
    c.collect().await;
}

/// All of `probe`'s Pairs, both ways, are red.
fn sick(probe: &'static str) -> impl Fn(&str, &str) -> Q {
    move |s, d| {
        if s == probe || d == probe {
            Q::Red
        } else {
            Q::Fine
        }
    }
}

fn fine(_: &str, _: &str) -> Q {
    Q::Fine
}

async fn primary(agents: &FakeAgents, hooks: &WebhookReceiver, w0: i64) -> TestController {
    let hook = hooks.webhook("ops", WebhookFormat::Json);
    TestController::start_over_with(&PROBES, ManualClock::at(shown_from(w0)), agents, |c| {
        c.primary = true;
        c.alerts.webhooks.push(hook);
    })
    .await
}

/// The same Primary, with production loss thresholds (15-Window span,
/// 300-Ping minimum), for tests of the release boundary across that span.
async fn primary_prod(agents: &FakeAgents, hooks: &WebhookReceiver, w0: i64) -> TestController {
    let hook = hooks.webhook("ops", WebhookFormat::Json);
    TestController::start_over_with(&PROBES, ManualClock::at(shown_from(w0)), agents, |c| {
        c.primary = true;
        c.thresholds = Default::default();
        c.alerts.webhooks.push(hook);
    })
    .await
}

/// Every Probe of `probes` finishes Window `k` in both families and both
/// TCP and STAMP: about 480 Pings per path per Window across directions.
fn finish_dual(
    agents: &FakeAgents,
    probes: &[&str],
    w0: i64,
    k: i64,
    quality: &dyn Fn(&str, &str) -> Q,
) {
    for src in probes {
        let mut pairs = Vec::new();
        for dst in probes.iter().filter(|d| **d != *src) {
            for family in [Family::Ipv4, Family::Ipv6] {
                for protocol in [Protocol::Tcp, Protocol::Stamp] {
                    pairs.push(pair(*dst, quality(*src, *dst)).with(family, protocol));
                }
            }
        }
        agents.finish(window(src, at(w0, k), pairs));
    }
}

fn ids(hooks: &WebhookReceiver) -> Vec<String> {
    hooks.events("ops").into_iter().map(|e| e.0).collect()
}

#[tokio::test]
async fn a_manual_silence_holds_back_one_probes_alerts_until_it_ends_and_is_shown_in_the_ui() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0).await;
    let role = c.controller.primary_role().unwrap();
    // 5 minutes from now (the clock is at Window 0's arrival, w0 + 90 s).
    c.controller
        .silence(&role, "fra", 300, "kernel upgrade")
        .await
        .unwrap();
    let silence_end = shown_from(w0) + 300;

    // fra is sick throughout; syd goes quiet from Window 1 (a lost Probe,
    // not silenced).
    let q = sick("fra");
    let step = |k: i64| {
        let silent: &[&str] = if k == 0 { &[] } else { &["syd"] };
        support::alerts::finish_all(&agents, &PROBES, w0, k, &q, silent);
    };
    for k in 0..5 {
        step(k);
        round(&c, w0, k).await;
    }
    assert_eq!(
        ids(&hooks),
        [format!("lost:syd@{}", at(w0, 1))],
        "only the Probe that is not silenced alerted"
    );

    // The Silence is shown on the Probe list, and the state still is.
    let list = c.probe_list().await;
    assert_eq!(probe_row(&list, "fra")["silenced_until"], silence_end);
    assert_eq!(probe_row(&list, "fra")["silence_reason"], "kernel upgrade");
    assert_eq!(
        probe_row(&list, "ams")["silenced_until"],
        serde_json::Value::Null
    );
    let (html, _) = c.get_text("/probes").await;
    assert!(html.contains("Silenced until"), "{html}");
    assert!(html.contains("kernel upgrade"));
    let api = c.get_json("/api/alerts").await;
    assert_eq!(api["silences"][0]["metro"], "fra");
    assert_eq!(api["silences"][0]["source"], "manual");
    let m = c.matrix().await;
    assert_eq!(cell(&m, "ams", "fra")["state"], "degraded");

    // The Silence ends at w0 + 390 s; Window 7 (w0 + 420 s) is after it,
    // and fra is still sick, so it alerts then, from its real start.
    for k in 5..8 {
        step(k);
        round(&c, w0, k).await;
    }
    assert_eq!(
        ids(&hooks),
        [
            format!("lost:syd@{}", at(w0, 1)),
            format!("ipv4/tcp/probe:fra@{}", at(w0, 0)),
        ]
    );
}

fn unreachable_probe(probe: &'static str) -> impl Fn(&str, &str) -> Q {
    move |s, d| {
        if s == probe || d == probe {
            Q::Unreachable
        } else {
            Q::Fine
        }
    }
}

async fn install_upgrade_at(c: &TestController, metro: &str, clock_at: i64) {
    c.clock.set(clock_at);
    c.transport
        .installing_gives_version("/opt/new/pingmesh", "pingmesh 9");
    let release = AgentRelease {
        binary: "/opt/new/pingmesh".into(),
        version: "pingmesh 9".into(),
    };
    let rollout = c
        .controller
        .upgrade_agents(&release, Some(metro))
        .await
        .unwrap();
    assert!(rollout.failed.is_none(), "{:?}", rollout.failed);
}

async fn released_at(c: &TestController, source: &str, metro: &str) -> Option<i64> {
    let rows = c
        .sql(&format!(
            "SELECT at FROM silence_events WHERE kind = 'released' AND id IN \
             (SELECT id FROM silences FINAL WHERE source = '{source}' AND metro = '{metro}') \
             ORDER BY at"
        ))
        .await;
    rows.first().and_then(|r| r["at"].as_i64())
}

async fn has_silence(c: &TestController, source: &str, metro: &str) -> bool {
    c.get_json("/api/alerts").await["silences"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["source"] == source && s["metro"] == metro)
}

/// An upgrade finishes at 18:24:28 with two healthy Windows starting at or
/// after it (18:25 and 18:26), so it is Ready at 18:27:00, the start of the
/// `fra` loss burst, without waiting for the Pair to become healthy.
#[tokio::test]
async fn upgrade_releases_at_two_post_finish_windows_even_when_pairs_stay_unreachable() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary_prod(&agents, &hooks, w0).await;
    finish_all(&agents, w0, 0, &fine);
    // Finished at Window 0 + 90 s (like 18:24:28 for an 18:24 Window).
    install_upgrade_at(&c, "fra", shown_from(w0)).await;
    assert!(has_silence(&c, "upgrade", "fra").await);
    round(&c, w0, 0).await;

    // The next two Windows starting at/after finished_at (k2 and k3) make it
    // Ready at the boundary (k3 end = k4 start). At k3's round the wall clock
    // is past that boundary even though `current_window()` still shows k3.
    for k in 1..=3 {
        finish_all(&agents, w0, k, &unreachable_probe("fra"));
        round(&c, w0, k).await;
        assert_eq!(
            ids(&hooks),
            Vec::<String>::new(),
            "the chronic red Pair must not fire while the upgrade Silence holds"
        );
        if k <= 2 {
            assert!(has_silence(&c, "upgrade", "fra").await, "k={k}");
        }
    }
    let boundary = at(w0, 4);
    assert!(
        !has_silence(&c, "upgrade", "fra").await,
        "ready at the boundary, before current_window() reaches it"
    );
    assert_eq!(released_at(&c, "upgrade", "fra").await, Some(boundary));

    for k in 4..=6 {
        finish_all(&agents, w0, k, &unreachable_probe("fra"));
        round(&c, w0, k).await;
        if k == 4 {
            assert!(
                !has_silence(&c, "upgrade", "fra").await,
                "the chronic red Pair cannot hold the upgrade Silence past readiness"
            );
            assert_eq!(released_at(&c, "upgrade", "fra").await, Some(boundary));
        }
    }
    assert_eq!(
        ids(&hooks),
        [format!("ipv4/tcp/probe:fra@{}", at(w0, 4))],
        "continuing loss after release fires from the boundary, not from carried-over loss"
    );
}

#[tokio::test]
async fn a_real_fault_after_upgrade_readiness_alerts_normally() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0).await;
    finish_all(&agents, w0, 0, &fine);
    install_upgrade_at(&c, "fra", shown_from(w0)).await;
    for k in 0..=4 {
        finish_all(&agents, w0, k, &fine);
        round(&c, w0, k).await;
        if k <= 2 {
            assert!(has_silence(&c, "upgrade", "fra").await, "k={k}");
        }
    }
    assert!(
        !has_silence(&c, "upgrade", "fra").await,
        "released as soon as the readiness boundary passed"
    );
    assert_eq!(released_at(&c, "upgrade", "fra").await, Some(at(w0, 4)));

    for k in 5..=7 {
        finish_all(&agents, w0, k, &unreachable_probe("fra"));
        round(&c, w0, k).await;
    }
    assert_eq!(
        ids(&hooks),
        [format!("ipv4/tcp/probe:fra@{}", at(w0, 5))],
        "a fault after readiness is a new occurrence from its own first Window"
    );
}

/// Old buffered Windows (started before finished_at) and a single
/// post-finish Window cannot release an upgrade; the second qualifying
/// Window sets the ready boundary.
#[tokio::test]
async fn old_buffered_exports_cannot_release_an_upgrade_early() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0).await;
    // A pre-upgrade Window exists so the upgrade's verification export works.
    finish_all(&agents, w0, -1, &fine);
    // Finish at Window 0 + 28 s: Window 0 itself starts before finished_at.
    install_upgrade_at(&c, "fra", at(w0, 0) + 28).await;

    for k in 0..=2 {
        finish_all(&agents, w0, k, &fine);
        round(&c, w0, k).await;
        if k <= 1 {
            assert!(
                has_silence(&c, "upgrade", "fra").await,
                "k={k}: Window 0 is old buffered and k1 is only one complete post-finish Window"
            );
            assert_eq!(released_at(&c, "upgrade", "fra").await, None);
        } else {
            assert!(
                !has_silence(&c, "upgrade", "fra").await,
                "k2 completes the second post-finish Window; its boundary has passed"
            );
            assert_eq!(released_at(&c, "upgrade", "fra").await, Some(at(w0, 3)));
        }
    }
    // k1 = Window 0+60 and k2 = Window 0+120 are the two qualifying Windows;
    // Ready boundary is their end, Window 3 (Window 0+180).
    finish_all(&agents, w0, 3, &fine);
    round(&c, w0, 3).await;
    assert!(!has_silence(&c, "upgrade", "fra").await);
    assert_eq!(released_at(&c, "upgrade", "fra").await, Some(at(w0, 3)));
}

/// The production `fra` timing: finish 18:24:28 releases at 18:27:00,
/// before the 18:27 burst is judged, and the burst alerts from 18:27.
#[tokio::test]
async fn fra_upgrade_finished_at_18_24_28_releases_at_18_27_before_the_burst() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary_prod(&agents, &hooks, w0).await;
    finish_all(&agents, w0, -1, &fine);
    install_upgrade_at(&c, "fra", at(w0, 0) + 28).await;

    for k in 0..=2 {
        finish_all(&agents, w0, k, &fine);
        round(&c, w0, k).await;
        if k <= 1 {
            assert!(has_silence(&c, "upgrade", "fra").await, "k={k}");
        }
    }
    // Window 3 is 18:27, the release boundary; by k2's round the clock is
    // 18:27:30, already past it.
    assert!(!has_silence(&c, "upgrade", "fra").await);
    assert_eq!(released_at(&c, "upgrade", "fra").await, Some(at(w0, 3)));
    for k in 3..=5 {
        finish_all(&agents, w0, k, &unreachable_probe("fra"));
        round(&c, w0, k).await;
        if k == 3 {
            assert!(
                !has_silence(&c, "upgrade", "fra").await,
                "released at 18:27"
            );
            assert_eq!(released_at(&c, "upgrade", "fra").await, Some(at(w0, 3)));
        }
    }
    assert_eq!(
        ids(&hooks),
        [format!("ipv4/tcp/probe:fra@{}", at(w0, 3))],
        "the 18:27 burst is not hidden by carried-over pre-boundary state"
    );
}

/// Missing exports release an upgrade at finished_at + 300 s (the Window
/// containing that cap time), and the lost-Probe Alert can then fire.
#[tokio::test]
async fn missing_exports_release_an_upgrade_at_300s_and_the_lost_probe_alert_fires() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0).await;
    finish_all(&agents, w0, 0, &fine);
    install_upgrade_at(&c, "fra", shown_from(w0)).await;
    // finished_at = Window 0+90; cap = Window 0+390, containing Window 6
    // (Window 0+360).
    for k in 0..=8 {
        let silent: &[&str] = if k == 0 { &[] } else { &["fra"] };
        support::alerts::finish_all(&agents, &PROBES, w0, k, &fine, silent);
        round(&c, w0, k).await;
        if k <= 4 {
            assert!(has_silence(&c, "upgrade", "fra").await, "k={k} before cap");
        }
        if k == 5 {
            assert!(
                !has_silence(&c, "upgrade", "fra").await,
                "cap releases at the cap time in k5's round"
            );
            assert_eq!(released_at(&c, "upgrade", "fra").await, Some(at(w0, 6)));
        }
        if k == 6 {
            assert!(
                !has_silence(&c, "upgrade", "fra").await,
                "cap stays released"
            );
            assert_eq!(released_at(&c, "upgrade", "fra").await, Some(at(w0, 6)));
        }
    }
    assert_eq!(
        ids(&hooks),
        [format!("lost:fra@{}", at(w0, 6))],
        "three post-boundary missing Windows fire the lost-Probe Alert from the boundary"
    );
}

/// A completed upgrade releases at its two-Window readiness boundary even
/// while the paths touching the Probe stay chronically unreachable and the
/// alert evaluator's display Window still lags behind the boundary.
#[tokio::test]
async fn completed_upgrade_with_chronic_red_paths_releases_before_current_window_catches_up() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary_prod(&agents, &hooks, w0).await;
    finish_all(&agents, w0, 0, &fine);
    install_upgrade_at(&c, "fra", shown_from(w0)).await;
    // finished_at = Window 0+90; windows k2 and k3 qualify, boundary k4.
    for k in 1..=3 {
        finish_all(&agents, w0, k, &unreachable_probe("fra"));
        round(&c, w0, k).await;
        if k <= 2 {
            assert!(has_silence(&c, "upgrade", "fra").await, "k={k}");
        }
    }
    let boundary = at(w0, 4);
    assert!(
        c.controller.current_window() < boundary,
        "precondition: the display Window lags behind the release boundary"
    );
    assert!(
        !has_silence(&c, "upgrade", "fra").await,
        "chronic unreachable paths cannot hold a completed upgrade Silence"
    );
    assert_eq!(released_at(&c, "upgrade", "fra").await, Some(boundary));
    let (page, _) = c.get_text("/probes").await;
    assert!(
        !page.contains("Also silenced automatically"),
        "the completed upgrade is not rendered as silenced: {page}"
    );
}

/// Readiness is applied by a Primary read path too, not only by a collection
/// round's alert evaluator: once the second qualifying export receipt exists,
/// /probes and /api/alerts stop showing the upgrade Silence immediately.
#[tokio::test]
async fn completed_upgrade_releases_on_probes_read_before_a_collection_round() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary_prod(&agents, &hooks, w0).await;
    finish_all(&agents, w0, 0, &fine);
    install_upgrade_at(&c, "fra", shown_from(w0)).await;
    for k in 1..=2 {
        finish_all(&agents, w0, k, &unreachable_probe("fra"));
        round(&c, w0, k).await;
    }
    assert!(has_silence(&c, "upgrade", "fra").await);
    assert_eq!(released_at(&c, "upgrade", "fra").await, None);

    // The second qualifying Window's receipt is stored, but no collection
    // round has run its alert pass since the boundary passed.
    c.exec_sql(&format!(
        "INSERT INTO received_windows (source, window_start) \
         VALUES ('fra', toDateTime({}, 'UTC'))",
        at(w0, 3)
    ))
    .await;
    let boundary = at(w0, 4);
    c.clock.set(boundary + 8);
    assert!(c.controller.current_window() < boundary);

    let (page, _) = c.get_text("/probes").await;
    assert!(
        !page.contains("Also silenced automatically"),
        "the ready upgrade is released on the Probes read path: {page}"
    );
    assert!(!has_silence(&c, "upgrade", "fra").await);
    let list = c.get_json("/api/probes").await;
    assert_eq!(
        probe_row(&list, "fra")["silenced_until"],
        serde_json::Value::Null
    );
    assert_eq!(released_at(&c, "upgrade", "fra").await, Some(boundary));
}

/// Missing exports release at the 300 s cap, not early at the Window boundary
/// before the cap time and not only once the evaluator's lagging current
/// Window catches up to the cap Window. Even a round that would otherwise
/// return early because no new Window is due applies the release.
#[tokio::test]
async fn missing_exports_release_at_the_cap_even_without_a_new_judged_window() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0).await;
    finish_all(&agents, w0, 0, &fine);
    // finished_at = Window 0+100; cap = Window 0+400, whose Window starts at
    // Window 0+360 (k6).
    install_upgrade_at(&c, "fra", at(w0, 0) + 100).await;
    for k in 1..=5 {
        support::alerts::finish_all(&agents, &PROBES, w0, k, &fine, &["fra"]);
        round(&c, w0, k).await;
        assert!(has_silence(&c, "upgrade", "fra").await, "k={k} before cap");
        assert_eq!(released_at(&c, "upgrade", "fra").await, None, "k={k}");
    }
    let cap_ts = at(w0, 0) + 100 + 300;
    let cap_boundary = at(w0, 6);
    assert!(
        c.clock.now() < cap_ts,
        "precondition: k5 is past the cap Window start but before the cap"
    );
    assert!(c.controller.current_window() < cap_boundary);

    c.clock.set(cap_ts + 8);
    assert_eq!(c.controller.current_window(), at(w0, 5));
    c.collect().await;
    assert!(!has_silence(&c, "upgrade", "fra").await, "cap releases");
    assert_eq!(released_at(&c, "upgrade", "fra").await, Some(cap_boundary));
}

/// Heavy pre-release loss plus only one lost Ping after release does not
/// alert: pre-boundary Windows are excluded from the 15-Window loss span and
/// loss_min_pings still needs 300 Pings.
#[tokio::test]
async fn heavy_loss_before_release_plus_one_lost_ping_afterwards_does_not_alert() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary_prod(&agents, &hooks, w0).await;
    finish_all(&agents, w0, 0, &fine);
    install_upgrade_at(&c, "fra", shown_from(w0)).await;

    let quality = |k: i64| {
        move |s: &str, d: &str| {
            if (1..=3).contains(&k) && (s == "fra" || d == "fra") {
                Q::Red
            } else if k == 4 && s == "fra" && d == "ams" {
                Q::Yellow // one lost Ping of 60
            } else {
                Q::Fine
            }
        }
    };
    for k in 0..=8 {
        finish_all(&agents, w0, k, &quality(k));
        round(&c, w0, k).await;
    }
    assert!(!has_silence(&c, "upgrade", "fra").await);
    assert_eq!(released_at(&c, "upgrade", "fra").await, Some(at(w0, 4)));
    assert_eq!(
        ids(&hooks),
        Vec::<String>::new(),
        "carried-over heavy loss must not revive from one post-boundary lost Ping"
    );
}

/// On the first post-boundary Window the 15-Window loss span is still below
/// loss_min_pings for each path, but the pooled incident rule can still
/// judge the broad first Window immediately and open at the boundary.
#[tokio::test]
async fn pooled_incident_judges_a_broad_first_post_boundary_window_immediately() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let probes = ["ams", "fra", "sjc", "nrt", "syd", "lon"];
    let hook = hooks.webhook("ops", WebhookFormat::Json);
    let c =
        TestController::start_over_with(&probes, ManualClock::at(shown_from(w0)), &agents, |c| {
            c.primary = true;
            c.thresholds = Default::default();
            c.alerts.min_firing_alerts_per_metro = 5;
            c.alerts.webhooks.push(hook);
        })
        .await;
    finish_dual(&agents, &probes, w0, 0, &fine);
    install_upgrade_at(&c, "fra", shown_from(w0)).await;
    for k in 0..=3 {
        finish_dual(&agents, &probes, w0, k, &fine);
        round(&c, w0, k).await;
        if k <= 2 {
            assert!(has_silence(&c, "upgrade", "fra").await, "k={k}");
        }
    }
    assert!(
        !has_silence(&c, "upgrade", "fra").await,
        "two post-finish Windows release at the readiness boundary"
    );
    assert_eq!(released_at(&c, "upgrade", "fra").await, Some(at(w0, 4)));

    // Five paths from fra each lose 10 of 60 Pings in every TCP/STAMP
    // IPv4/IPv6 direction in the first post-boundary Window: each path has
    // about 480 Pings (above loss_min_pings = 300), so pooled incident loss
    // can judge the broad first Window immediately.
    let q = |s: &str, _d: &str| {
        if s == "fra" { Q::Red } else { Q::Fine }
    };
    finish_dual(&agents, &probes, w0, 4, &q);
    round(&c, w0, 4).await;
    assert!(!has_silence(&c, "upgrade", "fra").await);
    assert_eq!(released_at(&c, "upgrade", "fra").await, Some(at(w0, 4)));
    let api = c.get_json("/api/alerts").await;
    let incidents: Vec<&str> = api["incidents"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["id"].as_str())
        .collect();
    assert!(
        incidents.contains(&format!("metro:fra@{}", at(w0, 4)).as_str()),
        "broad first post-boundary Window opens at the boundary: {api}"
    );
}

#[tokio::test]
async fn a_noticed_rebuild_releases_at_two_post_rebuild_windows_even_while_pairs_are_bad() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let cloud = cloud();
    let hook = hooks.webhook("ops", WebhookFormat::Json);
    let metros = vec![
        metro("ams", "Amsterdam", "Europe"),
        metro("fra", "Frankfurt", "Europe"),
        metro("sjc", "Silicon Valley", "North America"),
    ];
    let c = TestController::start_fleet(
        metros,
        ManualClock::at(shown_from(w0)),
        &agents,
        Arc::new(cloud.clone()),
        |c| {
            c.primary = true;
            c.alerts.webhooks.push(hook);
        },
    )
    .await;
    c.refresh().await;
    let three = ["ams", "fra", "sjc"];
    for k in 0..=1 {
        support::alerts::finish_all(&agents, &three, w0, k, &fine, &[]);
        round(&c, w0, k).await;
    }
    cloud.replace_instance("fra");
    c.clock.set(at(w0, 2) + 10);
    c.reconcile().await;

    // Rebuild mark is Window 2+10; qualifying Windows are k3 and k4, ready
    // boundary k5. fra is Unreachable from k3 through k7.
    for k in 2..=7 {
        let quality = move |s: &str, d: &str| {
            if (3..=7).contains(&k) && (s == "fra" || d == "fra") {
                Q::Unreachable
            } else {
                Q::Fine
            }
        };
        support::alerts::finish_all(&agents, &three, w0, k, &quality, &[]);
        round(&c, w0, k).await;
        if k == 3 {
            // MTR must also keep running while the Rebuild Silence is active.
            let role = c.controller.primary_role().unwrap();
            c.controller.run_trace_jobs(&role).await;
            let calls = c.transport.trace_calls();
            assert!(
                calls.iter().any(|t| t.source == "fra" || t.peer == "fra"),
                "a fresh loss during a Rebuild Silence still queues and runs mtr: {calls:?}"
            );
        }
        if k <= 3 {
            assert!(has_silence(&c, "rebuild", "fra").await, "k={k}");
        }
        if k == 4 {
            assert!(
                !has_silence(&c, "rebuild", "fra").await,
                "Rebuild releases at its two-Window readiness, before current_window() catches up"
            );
        }
        if k == 5 {
            assert!(
                !has_silence(&c, "rebuild", "fra").await,
                "Rebuild uses the same two-Window readiness, not Pair health"
            );
            let api = c.get_json("/api/alerts").await;
            assert!(
                api["silences"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|s| s["source"] != "rebuild"),
                "{api}"
            );
        }
    }
    assert_eq!(ids(&hooks), [format!("ipv4/tcp/probe:fra@{}", at(w0, 5))]);
}

/// A Rebuild with no exports keeps its one-hour cap from Silence start and
/// releases at the cap, after which the lost-Probe Alert can fire from the
/// boundary instead of carrying pre-release stale Windows.
#[tokio::test]
async fn rebuild_with_missing_exports_releases_at_its_one_hour_cap() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let cloud = cloud();
    let hook = hooks.webhook("ops", WebhookFormat::Json);
    let metros = vec![
        metro("ams", "Amsterdam", "Europe"),
        metro("fra", "Frankfurt", "Europe"),
        metro("sjc", "Silicon Valley", "North America"),
    ];
    let c = TestController::start_fleet(
        metros,
        ManualClock::at(shown_from(w0)),
        &agents,
        Arc::new(cloud.clone()),
        |c| {
            c.primary = true;
            c.alerts.webhooks.push(hook);
        },
    )
    .await;
    c.refresh().await;
    let three = ["ams", "fra", "sjc"];
    for k in 0..=1 {
        support::alerts::finish_all(&agents, &three, w0, k, &fine, &[]);
        round(&c, w0, k).await;
    }
    cloud.replace_instance("fra");
    // Mark at Window 2+50; cap = mark + 3600 = Window 0+3770, whose Window
    // starts at k62 (Window 0+3720).
    c.clock.set(at(w0, 2) + 50);
    c.reconcile().await;
    for k in 2..=64 {
        support::alerts::finish_all(&agents, &three, w0, k, &fine, &["fra"]);
    }

    // Catch-up judges 60 Windows (k2..k61); the cap Window k62 is not reached.
    c.clock.set(shown_from(at(w0, 61)));
    c.collect().await;
    assert!(
        has_silence(&c, "rebuild", "fra").await,
        "still inside the cap"
    );
    assert_eq!(ids(&hooks), Vec::<String>::new());

    // Reaches k62 (cap boundary), k63 and k64: lost-Probe run 3 fires from k62.
    c.clock.set(shown_from(at(w0, 64)));
    c.collect().await;
    assert!(!has_silence(&c, "rebuild", "fra").await, "cap released");
    assert_eq!(
        ids(&hooks),
        [format!("lost:fra@{}", at(w0, 62))],
        "missing exports release at the one-hour cap and the lost-Probe Alert fires from the boundary"
    );
}

#[tokio::test]
async fn manual_silence_keeps_its_planned_span_even_with_healthy_windows() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0).await;
    let role = c.controller.primary_role().unwrap();
    c.controller
        .silence(&role, "fra", 300, "planned maintenance")
        .await
        .unwrap();
    for k in 0..=6 {
        finish_all(&agents, w0, k, &fine);
        round(&c, w0, k).await;
        if k <= 4 {
            assert!(has_silence(&c, "manual", "fra").await, "k={k}");
        }
    }
    assert!(
        !has_silence(&c, "manual", "fra").await,
        "manual ends at its planned until"
    );
}

#[tokio::test]
async fn mtr_runs_while_manual_and_upgrade_silences_are_active() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0).await;
    let role = c.controller.primary_role().unwrap();
    c.controller
        .silence(&role, "fra", 3600, "planned maintenance")
        .await
        .unwrap();
    finish_all(&agents, w0, 0, &fine);
    install_upgrade_at(&c, "fra", shown_from(w0)).await;
    round(&c, w0, 0).await;

    // Fresh loss during both manual and upgrade Silences.
    finish_all(&agents, w0, 1, &sick("fra"));
    round(&c, w0, 1).await;
    assert!(has_silence(&c, "manual", "fra").await);
    assert!(has_silence(&c, "upgrade", "fra").await);
    let stored = c.controller.run_trace_jobs(&role).await;
    assert!(stored > 0, "trace jobs ran during the Silences");
    let calls = c.transport.trace_calls();
    assert!(
        calls.iter().any(|t| t.source == "fra" || t.peer == "fra"),
        "fresh-loss mtr is not blocked by manual or upgrade Silences: {calls:?}"
    );
}

#[tokio::test]
async fn an_open_incident_survives_a_silence_release() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let hook = hooks.webhook("ops", WebhookFormat::Json);
    let c =
        TestController::start_over_with(&PROBES, ManualClock::at(shown_from(w0)), &agents, |c| {
            c.primary = true;
            c.thresholds = Default::default();
            c.alerts.min_firing_alerts_per_metro = 2;
            c.alerts.webhooks.push(hook);
        })
        .await;
    let quality = |s: &str, d: &str| {
        let involves = |p: &str| p == "ams" || p == "sjc";
        if (s == "fra" && involves(d)) || (d == "fra" && involves(s)) {
            Q::Unreachable
        } else {
            Q::Fine
        }
    };
    for k in 0..=2 {
        finish_all(&agents, w0, k, &quality);
        round(&c, w0, k).await;
    }
    let before = c.get_json("/api/alerts").await;
    let incident_id = before["incidents"][0]["id"].as_str().unwrap().to_string();
    assert!(incident_id.starts_with("metro:fra@"), "{incident_id}");

    // Upgrade while the incident is open; fra stays Unreachable throughout.
    finish_all(&agents, w0, 3, &quality);
    install_upgrade_at(&c, "fra", shown_from(at(w0, 2))).await;
    // finished_at = k2 shown (Window 0+210); qualifying k4 and k5, ready k6.
    for k in 3..=6 {
        finish_all(&agents, w0, k, &quality);
        round(&c, w0, k).await;
    }
    assert!(!has_silence(&c, "upgrade", "fra").await);
    let after = c.get_json("/api/alerts").await;
    let incidents = after["incidents"].as_array().unwrap();
    assert!(
        incidents.iter().any(|i| i["id"] == incident_id),
        "the already open incident keeps its id and is not resolved by the release: {after}"
    );
    let resolved = hooks
        .events("ops")
        .into_iter()
        .filter(|(id, status, _)| id == &incident_id && status == "resolved")
        .count();
    assert_eq!(resolved, 0, "release must not resolve the open incident");
}

#[tokio::test]
async fn a_failed_upgrade_ends_its_silence_at_once_and_lets_alerts_fire() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0).await;
    finish_all(&agents, w0, 0, &fine);
    // Judge the healthy Window 0 before the failed upgrade.
    round(&c, w0, 0).await;
    assert_eq!(ids(&hooks), Vec::<String>::new());

    c.transport.fail_installs("fra", true);
    let release = AgentRelease {
        binary: "/opt/new/pingmesh".into(),
        version: "pingmesh 9".into(),
    };
    let rollout = c
        .controller
        .upgrade_agents(&release, Some("fra"))
        .await
        .unwrap();
    assert_eq!(rollout.failed.as_ref().unwrap().metro, "fra");

    // The failed upgrade's Silence is terminal immediately, so no API,
    // Probe list or HTML view shows an active upgrade Silence.
    let api = c.get_json("/api/alerts").await;
    assert_eq!(api["silences"], serde_json::json!([]), "{api}");
    let list = c.get_json("/api/probes").await;
    assert_eq!(
        probe_row(&list, "fra")["silenced_until"],
        serde_json::Value::Null
    );
    let (page, _) = c.get_text("/probes").await;
    assert!(!page.contains("Also silenced automatically"), "{page}");
    assert!(!page.contains("Silenced until"), "{page}");
    let events = c
        .sql("SELECT kind, at, until_ts FROM silence_events WHERE id IN (SELECT id FROM silences FINAL WHERE metro = 'fra' AND source = 'upgrade')")
        .await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["kind"], "finished");
    assert_eq!(events[0]["until_ts"], events[0]["at"]);
    let api = c.get_json("/api/alerts").await;
    assert!(
        api["silences"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["source"] != "upgrade"),
        "terminal failed event hides the row: {api}"
    );

    // With the failed upgrade over, fra's real sickness is no longer held
    // back and fires after its usual three bad Windows.
    let q = sick("fra");
    for k in 1..=3 {
        finish_all(&agents, w0, k, &q);
        round(&c, w0, k).await;
    }
    assert_eq!(ids(&hooks), [format!("ipv4/tcp/probe:fra@{}", at(w0, 1))]);
}

#[tokio::test]
async fn an_orphaned_operation_silence_expires_after_its_lease_without_clearing_live_or_manual_ones()
 {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0).await;
    let now = c.clock.now();
    let from = now - 600;
    let until = from + 3600;
    let role = c.controller.primary_role().unwrap();
    c.controller
        .silence(&role, "fra", 24 * 3600, "planned manual hold")
        .await
        .unwrap();
    let insert = |id: &str, metro: &str, source: &str, reason: &str| {
        format!(
            "INSERT INTO silences (id, metro, source, reason, from_ts, until_ts, until_healthy, finished_at, lifted_at, heartbeat_at, released_at) \
             VALUES ('{id}', '{metro}', '{source}', '{reason}', {from}, {until}, 1, NULL, NULL, NULL, NULL)"
        )
    };
    let lease = |id: &str, heartbeat: i64| {
        format!("INSERT INTO silence_leases (id, heartbeat_at) VALUES ('{id}', {heartbeat})")
    };
    let stale_id = format!("upgrade:fra:{from}");
    let live_id = format!("upgrade:ams:{from}");
    c.exec_sql(&insert(
        &stale_id,
        "fra",
        "upgrade",
        "stale interrupted operation",
    ))
    .await;
    c.exec_sql(&lease(&stale_id, now - OPERATION_LEASE_SECS - 1))
        .await;
    c.exec_sql(&insert(&live_id, "ams", "upgrade", "live operation"))
        .await;
    c.exec_sql(&lease(&live_id, now - 10)).await;

    // A Primary read path reconciles the expired lease: the stale upgrade
    // Silence is ended, while the live operation's fresh lease and the
    // manual Silence on the same Metro stay in force.
    let api = c.get_json("/api/alerts").await;
    let silences = api["silences"].as_array().unwrap();
    assert_eq!(silences.len(), 2, "{api}");
    assert!(
        silences
            .iter()
            .any(|s| s["id"] == live_id && s["source"] == "upgrade"),
        "{api}"
    );
    assert!(
        silences
            .iter()
            .any(|s| s["metro"] == "fra" && s["source"] == "manual"),
        "{api}"
    );
    assert!(silences.iter().all(|s| s["id"] != stale_id), "{api}");

    let stale = c
        .sql(&format!(
            "SELECT kind, at, until_ts, guard_heartbeat FROM silence_events WHERE id = '{stale_id}'"
        ))
        .await;
    assert_eq!(stale.len(), 1, "{stale:?}");
    assert_eq!(stale[0]["kind"], "expired");
    assert_eq!(stale[0]["at"], now);
    assert_eq!(stale[0]["until_ts"], now);
    assert_eq!(stale[0]["guard_heartbeat"], now - OPERATION_LEASE_SECS - 1);
    let live_lease = c
        .sql(&format!(
            "SELECT max(heartbeat_at) AS heartbeat FROM silence_leases WHERE id = '{live_id}'"
        ))
        .await;
    assert_eq!(live_lease[0]["heartbeat"], now - 10);
    let live = c
        .sql(&format!(
            "SELECT kind FROM silence_events WHERE id = '{live_id}'"
        ))
        .await;
    assert!(live.is_empty(), "a live lease is not expired: {live:?}");

    let (page, _) = c.get_text("/probes").await;
    assert!(
        !page.contains("stale interrupted operation"),
        "the stale automatic Silence is gone from /probes: {page}"
    );
    assert!(page.contains("live operation"), "{page}");
    assert!(page.contains("planned manual hold"), "{page}");

    // A Controller restarted over the same database as read-only agrees on
    // the cleared stale state (and shows no controls). This is a role
    // change on one database, not a separate Secondary host, which has its
    // own independent ClickHouse (ADR-0003).
    let secondary = c
        .restart_over_with(&agents, |cfg| cfg.primary = false)
        .await;
    let api = secondary.get_json("/api/alerts").await;
    let silences = api["silences"].as_array().unwrap();
    assert_eq!(silences.len(), 2, "{api}");
    assert!(silences.iter().all(|s| s["id"] != stale_id), "{api}");
    let (page, _) = secondary.get_text("/probes").await;
    assert!(!page.contains("stale interrupted operation"), "{page}");
    assert!(page.contains("live operation"), "{page}");
    assert!(!page.contains("action=\"/silence/clear\""), "{page}");
}

#[tokio::test]
async fn stale_operation_silences_expire_at_startup_and_on_probes_read() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0).await;
    let now = c.clock.now();
    let from = now - 600;
    let until = from + 3600;
    let startup_id = format!("upgrade:fra:{from}");
    c.exec_sql(&format!(
        "INSERT INTO silences (id, metro, source, reason, from_ts, until_ts, until_healthy, finished_at, lifted_at, heartbeat_at, released_at) \
         VALUES ('{startup_id}', 'fra', 'upgrade', 'startup stale operation', {from}, {until}, 1, NULL, NULL, NULL, NULL)"
    ))
    .await;
    c.exec_sql(&format!(
        "INSERT INTO silence_leases (id, heartbeat_at) VALUES ('{startup_id}', {})",
        now - OPERATION_LEASE_SECS - 1
    ))
    .await;

    // Startup reconciliation expires it before serving any HTTP read.
    let c = c.restart_over_with(&agents, |cfg| cfg.primary = true).await;
    let startup = c
        .sql(&format!(
            "SELECT kind, at, until_ts FROM silence_events WHERE id = '{startup_id}'"
        ))
        .await;
    assert_eq!(startup.len(), 1, "{startup:?}");
    assert_eq!(startup[0]["kind"], "expired");
    assert_eq!(startup[0]["at"], now);
    assert_eq!(startup[0]["until_ts"], now);

    // A second stale operation inserted while running is expired by a
    // plain GET /probes read path (no /api/alerts call).
    let read_id = format!("upgrade:ams:{from}");
    c.exec_sql(&format!(
        "INSERT INTO silences (id, metro, source, reason, from_ts, until_ts, until_healthy, finished_at, lifted_at, heartbeat_at, released_at) \
         VALUES ('{read_id}', 'ams', 'upgrade', 'probes-read stale operation', {from}, {until}, 1, NULL, NULL, NULL, NULL)"
    ))
    .await;
    c.exec_sql(&format!(
        "INSERT INTO silence_leases (id, heartbeat_at) VALUES ('{read_id}', {})",
        now - OPERATION_LEASE_SECS - 1
    ))
    .await;
    let (page, _) = c.get_text("/probes").await;
    assert!(!page.contains("probes-read stale operation"), "{page}");
    let read = c
        .sql(&format!(
            "SELECT kind, at, until_ts FROM silence_events WHERE id = '{read_id}'"
        ))
        .await;
    assert_eq!(read.len(), 1, "{read:?}");
    assert_eq!(read[0]["kind"], "expired");
    assert_eq!(read[0]["at"], now);
    assert_eq!(read[0]["until_ts"], now);
}

#[tokio::test]
async fn clear_beats_an_inflight_renewal_and_expiry_yields_to_a_later_renewal() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0).await;
    let now = c.clock.now();
    let from = now - 60;
    let until = from + 3600;
    let cleared_id = format!("upgrade:fra:{from}");
    c.exec_sql(&format!(
        "INSERT INTO silences (id, metro, source, reason, from_ts, until_ts, until_healthy, finished_at, lifted_at, heartbeat_at, released_at) \
         VALUES ('{cleared_id}', 'fra', 'upgrade', 'cleared live operation', {from}, {until}, 1, NULL, NULL, NULL, NULL)"
    ))
    .await;
    c.exec_sql(&format!(
        "INSERT INTO silence_leases (id, heartbeat_at) VALUES ('{cleared_id}', {now})"
    ))
    .await;

    // The operator clears while the lease task is alive.
    let (status, location, body) = c
        .post_form("/silence/clear", &format!("metro=fra&id={}", cleared_id))
        .await;
    assert_eq!(status, 303, "{body}");
    assert_eq!(location.as_deref(), Some("/probes#silences"));

    // A renewal already in flight lands after the clear with a newer
    // heartbeat. It writes only the lease table and cannot resurrect the
    // Silence (nor make the operator's 303 a lie).
    c.exec_sql(&format!(
        "INSERT INTO silence_leases (id, heartbeat_at) VALUES ('{cleared_id}', {})",
        now + 10
    ))
    .await;
    let api = c.get_json("/api/alerts").await;
    assert!(
        api["silences"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["id"] != cleared_id),
        "a later lease renewal cannot resurrect a cleared Silence: {api}"
    );
    let list = c.get_json("/api/probes").await;
    assert_eq!(
        probe_row(&list, "fra")["silenced_until"],
        serde_json::Value::Null
    );
    let (page, _) = c.get_text("/probes").await;
    assert!(!page.contains(&cleared_id), "{page}");
    assert!(!page.contains("cleared live operation"), "{page}");

    // An expiry that observed a stale lease must not end an operation whose
    // renewal landed afterwards: the appended expiry event records the lease
    // it saw as a guard, and the newer heartbeat makes it inapplicable.
    let live_id = format!("upgrade:ams:{from}");
    c.exec_sql(&format!(
        "INSERT INTO silences (id, metro, source, reason, from_ts, until_ts, until_healthy, finished_at, lifted_at, heartbeat_at, released_at) \
         VALUES ('{live_id}', 'ams', 'upgrade', 'renewed after expiry check', {from}, {until}, 1, NULL, NULL, NULL, NULL)"
    ))
    .await;
    c.exec_sql(&format!(
        "INSERT INTO silence_leases (id, heartbeat_at) VALUES ('{live_id}', {})",
        now - OPERATION_LEASE_SECS - 1
    ))
    .await;
    let first = c.get_json("/api/alerts").await;
    assert!(
        first["silences"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["id"] != live_id),
        "the stale row is reconciled while its lease is old: {first}"
    );
    let expired = c
        .sql(&format!(
            "SELECT kind, guard_heartbeat FROM silence_events WHERE id = '{live_id}'"
        ))
        .await;
    assert_eq!(expired.len(), 1, "{expired:?}");
    assert_eq!(expired[0]["kind"], "expired");

    // The late renewal makes the guard stale, so the operation stays live.
    c.exec_sql(&format!(
        "INSERT INTO silence_leases (id, heartbeat_at) VALUES ('{live_id}', {})",
        now + 20
    ))
    .await;
    let second = c.get_json("/api/alerts").await;
    let row = second["silences"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == live_id)
        .unwrap_or_else(|| panic!("a renewal after the expiry check keeps it live: {second}"));
    assert_eq!(row["heartbeat_at"], now + 20);
    assert_eq!(row["finished_at"], serde_json::Value::Null);
}

#[tokio::test]
async fn a_cancelled_operation_lease_stops_and_its_silence_expires() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0).await;
    finish_all(&agents, w0, 0, &fine);
    c.transport
        .installing_gives_version("/opt/new/pingmesh", "pingmesh 9");
    // Keep the abandoned operation's future pending until we cancel it.
    c.transport.slow_installs(5_000);
    let release = AgentRelease {
        binary: "/opt/new/pingmesh".into(),
        version: "pingmesh 9".into(),
    };
    let controller = c.controller.clone();
    let task = tokio::spawn(async move { controller.upgrade_agents(&release, Some("fra")).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if c.transport.events().iter().any(|e| e == "install fra") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the upgrade reached the install step");

    // The real operation started its lease before the install was cancelled.
    let id = c
        .sql("SELECT id FROM silences FINAL WHERE metro = 'fra' AND source = 'upgrade'")
        .await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let lease = c
        .sql(&format!(
            "SELECT max(heartbeat_at) AS heartbeat FROM silence_leases WHERE id = '{id}'"
        ))
        .await;
    assert_eq!(lease[0]["heartbeat"], c.clock.now());

    task.abort();
    let _ = task.await;
    // Cancellation dropped the lease future; advancing the clock past the
    // lease lets reconciliation expire the row even with no finish event.
    c.clock.advance(OPERATION_LEASE_SECS + 1);
    let api = c.get_json("/api/alerts").await;
    assert!(
        api["silences"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["id"] != id),
        "a cancelled operation's lease expires: {api}"
    );
    let events = c
        .sql(&format!(
            "SELECT kind, at, until_ts FROM silence_events WHERE id = '{id}'"
        ))
        .await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["kind"], "expired");
    assert_eq!(events[0]["until_ts"], c.clock.now());
}

fn cloud() -> StubCloud {
    let mut cloud = StubCloud::new();
    for m in ["ams", "fra", "sjc"] {
        cloud = cloud
            .offer(m, vec![plan("vc2-1c-1gb", 500, 1024)])
            .existing(m, "vc2-1c-1gb");
    }
    cloud
}

#[tokio::test]
async fn a_noticed_rebuild_silences_the_probe_until_it_is_healthy() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let cloud = cloud();
    let hook = hooks.webhook("ops", WebhookFormat::Json);
    let metros = vec![
        metro("ams", "Amsterdam", "Europe"),
        metro("fra", "Frankfurt", "Europe"),
        metro("sjc", "Silicon Valley", "North America"),
    ];
    let c = TestController::start_fleet(
        metros,
        ManualClock::at(shown_from(w0)),
        &agents,
        Arc::new(cloud.clone()),
        |c| {
            c.primary = true;
            c.alerts.webhooks.push(hook);
        },
    )
    .await;
    c.refresh().await;
    let three = ["ams", "fra", "sjc"];
    let step = |k: i64, q: &dyn Fn(&str, &str) -> Q| {
        support::alerts::finish_all(&agents, &three, w0, k, q, &[]);
    };
    for k in 0..2 {
        step(k, &fine);
        round(&c, w0, k).await;
    }
    // Someone replaces fra's VM in the console; the next reconcile notices,
    // 10 s into Window 2.
    cloud.replace_instance("fra");
    c.clock.set(at(w0, 2) + 10);
    c.reconcile().await;

    // fra is bad for Windows 2-4 (the new VM is settling), good for 5-6,
    // and bad again for 7-9: only the last is an Alert.
    let q = |k: i64| {
        let sick = sick("fra");
        move |s: &str, d: &str| {
            if (5..=6).contains(&k) {
                Q::Fine
            } else {
                sick(s, d)
            }
        }
    };
    for k in 2..10 {
        step(k, &q(k));
        round(&c, w0, k).await;
        if k == 3 {
            assert_eq!(
                ids(&hooks),
                Vec::<String>::new(),
                "silenced after the noticed Rebuild"
            );
            let api = c.get_json("/api/alerts").await;
            assert_eq!(api["silences"][0]["metro"], "fra");
            assert_eq!(api["silences"][0]["source"], "rebuild");
        }
        if k == 4 {
            assert_eq!(
                ids(&hooks),
                Vec::<String>::new(),
                "still held for the pre-boundary Windows"
            );
            assert!(
                !has_silence(&c, "rebuild", "fra").await,
                "Rebuild readiness passed at the boundary"
            );
        }
    }
    assert_eq!(ids(&hooks), [format!("ipv4/tcp/probe:fra@{}", at(w0, 7))]);
}

/// With production thresholds, an already open loss-red Alert must stay
/// open across an upgrade release even while the restarted span is below
/// loss_min_pings; release cannot resolve it and make it fire with a new id.
#[tokio::test]
async fn open_loss_red_alert_survives_release_with_production_thresholds() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let probes = ["ams", "fra", "sjc", "nrt", "syd", "lon"];
    let hook = hooks.webhook("ops", WebhookFormat::Json);
    let c =
        TestController::start_over_with(&probes, ManualClock::at(shown_from(w0)), &agents, |c| {
            c.primary = true;
            c.thresholds = Default::default();
            c.alerts.resolve_after_windows = 3;
            c.alerts.webhooks.push(hook);
        })
        .await;
    let mut alert_id = String::new();
    for k in 0..=22 {
        support::alerts::finish_all(&agents, &probes, w0, k, &sick("fra"), &[]);
        round(&c, w0, k).await;
        if k == 9 {
            install_upgrade_at(&c, "fra", shown_from(at(w0, 9))).await;
        }
        if k == 8 {
            let api = c.get_json("/api/alerts").await;
            let open = api["open"].as_array().unwrap();
            assert_eq!(
                open.len(),
                1,
                "one loss-red Alert is open before the upgrade: {api}"
            );
            alert_id = open[0]["id"].as_str().unwrap().to_string();
        }
        if (13..=17).contains(&k) {
            let api = c.get_json("/api/alerts").await;
            let open: Vec<&str> = api["open"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|a| a["id"].as_str())
                .collect();
            assert!(
                open.contains(&alert_id.as_str()),
                "open loss-red Alert keeps its id at k={k} during the restarted span: {api}"
            );
            let events = hooks.events("ops");
            assert!(
                !events
                    .iter()
                    .any(|(id, status, _)| id == &alert_id && status == "resolved"),
                "release must not falsely resolve the still-losing Alert: {events:?}"
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|(id, status, _)| id == &alert_id && status == "firing")
                    .count(),
                1,
                "no second firing with a new id for the same loss: {events:?}"
            );
        }
    }
}

/// With production thresholds and N=5, an already open loss-red incident
/// whose loss has left the 3-Window pooled span (so it is below the pooled
/// limit) must stay open across an upgrade release, keeping its id.
#[tokio::test]
async fn open_loss_red_incident_below_pooled_limit_survives_release_with_production_thresholds() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let probes = ["ams", "fra", "sjc", "nrt", "syd", "lon"];
    let hook = hooks.webhook("ops", WebhookFormat::Json);
    let c =
        TestController::start_over_with(&probes, ManualClock::at(shown_from(w0)), &agents, |c| {
            c.primary = true;
            c.thresholds = Default::default();
            c.alerts.min_firing_alerts_per_metro = 5;
            c.alerts.resolve_after_windows = 3;
            c.alerts.webhooks.push(hook);
        })
        .await;
    let mut incident_id = String::new();
    for k in 0..=14 {
        // One lost Ping outbound in every Window: each path turns red under
        // the 15-Window span/loss_min_pings = 300 at k4, while its pooled
        // loss over the last 3 Windows stays below 1% (3 of ~360 Pings).
        let quality = |s: &str, _d: &str| if s == "fra" { Q::Yellow } else { Q::Fine };
        support::alerts::finish_all(&agents, &probes, w0, k, &quality, &[]);
        round(&c, w0, k).await;
        if k == 4 {
            let api = c.get_json("/api/alerts").await;
            let incidents = api["incidents"].as_array().unwrap();
            assert_eq!(
                incidents.len(),
                1,
                "loss-red incident is open before upgrade: {api}"
            );
            incident_id = incidents[0]["id"].as_str().unwrap().to_string();
            assert!(incident_id.starts_with("metro:fra@"), "{incident_id}");
            install_upgrade_at(&c, "fra", shown_from(at(w0, 4))).await;
        }
        if (8..=11).contains(&k) {
            let api = c.get_json("/api/alerts").await;
            let incidents: Vec<&str> = api["incidents"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|i| i["id"].as_str())
                .collect();
            assert!(
                incidents.contains(&incident_id.as_str()),
                "open loss-red incident keeps its id at k={k} after release: {api}"
            );
            let events = hooks.events("ops");
            assert!(
                !events
                    .iter()
                    .any(|(id, status, _)| id == &incident_id && status == "resolved"),
                "release must not falsely resolve the open incident: {events:?}"
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|(id, status, _)| id == &incident_id && status == "firing")
                    .count(),
                1,
                "no replacement incident with a new id: {events:?}"
            );
        }
    }
}

/// One lost Ping in each direction in a single Window is a thin sample
/// (120 Pings per path, below loss_min_pings = 300). After an upgrade
/// release the truncated pooled span must still enforce that minimum and
/// not open a Metro incident; the same loss without an upgrade sends nothing.
#[tokio::test]
async fn thin_pooled_loss_sample_after_upgrade_does_not_open_an_incident() {
    for upgrade in [false, true] {
        let hooks = WebhookReceiver::start().await;
        let w0 = recent_window_start();
        let agents = FakeAgents::default();
        let probes = ["ams", "fra", "sjc", "nrt", "syd", "lon"];
        let hook = hooks.webhook("ops", WebhookFormat::Json);
        let c = TestController::start_over_with(
            &probes,
            ManualClock::at(shown_from(w0)),
            &agents,
            |c| {
                c.primary = true;
                c.thresholds = Default::default();
                c.alerts.min_firing_alerts_per_metro = 5;
                c.alerts.webhooks.push(hook);
            },
        )
        .await;
        support::alerts::finish_all(&agents, &probes, w0, 0, &fine, &[]);
        if upgrade {
            install_upgrade_at(&c, "fra", shown_from(w0)).await;
        }
        for k in 0..=6 {
            let quality = move |s: &str, d: &str| {
                if k == 4 && (s == "fra" || d == "fra") {
                    Q::Yellow // one lost Ping of 60 in each direction
                } else {
                    Q::Fine
                }
            };
            support::alerts::finish_all(&agents, &probes, w0, k, &quality, &[]);
            round(&c, w0, k).await;
        }
        assert!(
            hooks.events("ops").is_empty(),
            "thin pooled sample (upgrade={upgrade}) must not fire: {:?}",
            hooks.events("ops")
        );
        let api = c.get_json("/api/alerts").await;
        assert!(
            api["incidents"].as_array().unwrap().is_empty(),
            "thin pooled sample (upgrade={upgrade}) must not open an incident: {api}"
        );
    }
}

/// Opus 5.6 correction 1: confirmed present open Alerts at one Metro still
/// open a Metro incident for N >= 5 while a different Mesh is widespread.
/// (IPv6 TCP widespread and fra red on all five IPv4 TCP paths.)
#[tokio::test]
async fn metro_incident_opens_while_another_mesh_is_widespread() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let probes = ["ams", "fra", "sjc", "nrt", "syd", "lon"];
    let hook = hooks.webhook("ops", WebhookFormat::Json);
    let c =
        TestController::start_over_with(&probes, ManualClock::at(shown_from(w0)), &agents, |c| {
            c.primary = true;
            c.alerts.min_firing_alerts_per_metro = 5;
            c.alerts.webhooks.push(hook);
        })
        .await;
    for k in 0..=6 {
        for src in probes {
            let mut pairs = Vec::new();
            for dst in probes.iter().filter(|d| **d != src) {
                let v4 = if src == "fra" || *dst == "fra" {
                    Q::Red
                } else {
                    Q::Fine
                };
                pairs.push(pair(dst, v4).with(Family::Ipv4, Protocol::Tcp));
                pairs.push(pair(dst, Q::Red).with(Family::Ipv6, Protocol::Tcp));
            }
            agents.finish(window(src, at(w0, k), pairs));
        }
        round(&c, w0, k).await;
    }
    let e = hooks.events("ops");
    assert!(
        e.iter()
            .any(|(id, s, _)| id.starts_with("ipv6/tcp/widespread@") && s == "firing"),
        "widespread fires: {e:?}"
    );
    assert!(
        e.iter()
            .any(|(id, s, _)| id.starts_with("metro:fra@") && s == "firing"),
        "metro:fra opens while another Mesh is widespread: {e:?}"
    );
}

/// Opus 5.6 correction 1 for lost:fleet: confirmed present open Alerts at fra
/// still open a Metro incident while more than half the fleet is lost.
#[tokio::test]
async fn metro_incident_opens_while_the_fleet_is_mostly_lost() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let live = ["ams", "fra", "sjc", "nrt", "syd", "lon"];
    let probes = [
        "ams", "fra", "sjc", "nrt", "syd", "lon", "p01", "p02", "p03", "p04", "p05", "p06", "p07",
    ];
    let hook = hooks.webhook("ops", WebhookFormat::Json);
    let c =
        TestController::start_over_with(&probes, ManualClock::at(shown_from(w0)), &agents, |c| {
            c.primary = true;
            c.alerts.min_firing_alerts_per_metro = 5;
            c.alerts.webhooks.push(hook);
        })
        .await;
    let quality = |s: &str, d: &str| {
        if s == "fra" || d == "fra" {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 0..=6 {
        support::alerts::finish_all(&agents, &live, w0, k, &quality, &[]);
        round(&c, w0, k).await;
    }
    let e = hooks.events("ops");
    assert!(
        e.iter()
            .any(|(id, s, _)| id.starts_with("lost:fleet@") && s == "firing"),
        "lost:fleet fires: {e:?}"
    );
    assert!(
        e.iter()
            .any(|(id, s, _)| id.starts_with("metro:fra@") && s == "firing"),
        "metro:fra opens while lost:fleet stands: {e:?}"
    );
}

/// Opus 5.6 correction 2: after an upgrade release at N = 1, one Unreachable
/// Pair and the rest of fra loss-red must not fire a new Pair Alert while
/// probe:fra is already present and covers it.
#[tokio::test]
async fn mixed_open_probe_alert_does_not_refire_pairs_after_release() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let probes = ["ams", "fra", "sjc", "nrt", "syd", "lon"];
    let hook = hooks.webhook("ops", WebhookFormat::Json);
    let c =
        TestController::start_over_with(&probes, ManualClock::at(shown_from(w0)), &agents, |c| {
            c.primary = true;
            c.thresholds = Default::default();
            c.alerts.webhooks.push(hook);
        })
        .await;
    let q = |s: &str, d: &str| {
        if (s == "fra" && d == "sjc") || (s == "sjc" && d == "fra") {
            Q::Unreachable
        } else if s == "fra" || d == "fra" {
            Q::Red
        } else {
            Q::Fine
        }
    };
    let mut release_at = 0;
    for k in 0..=22 {
        support::alerts::finish_all(&agents, &probes, w0, k, &q, &[]);
        round(&c, w0, k).await;
        if k == 9 {
            release_at = at(w0, 9);
            install_upgrade_at(&c, "fra", shown_from(release_at)).await;
        }
        let api = c.get_json("/api/alerts").await;
        let open: Vec<_> = api["open"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["id"].clone())
            .collect();
        eprintln!("k={k} open={open:?}");
    }
    let e = hooks.events("ops");
    let late_new: Vec<_> = e
        .iter()
        .filter(|(id, status, _)| {
            status == "firing"
                && id.contains("pair:")
                && id.rsplit('@').next().unwrap().parse::<i64>().unwrap() > release_at
                && *id != format!("ipv4/tcp/pair:fra>sjc@{w0}")
        })
        .collect();
    assert!(
        late_new.is_empty(),
        "no new Pair Alert after release: {e:?}"
    );
    let new_ids: Vec<_> = e
        .iter()
        .filter(|(id, status, _)| {
            status == "firing"
                && id.contains("pair:")
                && id.rsplit('@').next().unwrap().parse::<i64>().unwrap() > release_at
        })
        .map(|(id, _, _)| id.clone())
        .collect();
    assert!(new_ids.is_empty(), "no NEW Pair ID fires at all: {e:?}");
}

/// Steady outage with production loss thresholds: all Pairs between `bad`
/// Probes are red for Windows 0..=20, and `fra` gets one upgrade at Window 9.
/// Checks that its Silence releases and that the already-open collapsed
/// Alert is the only message sent, with no duplicate Probe/Pair/Metro pages
/// after release.
async fn assert_only_collapsed_alert_after_release(
    n: u32,
    probes: &[&str],
    bad: &[&str],
    incident_loss_windows: u32,
) {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let hook = hooks.webhook("ops", WebhookFormat::Json);
    let c =
        TestController::start_over_with(probes, ManualClock::at(shown_from(w0)), &agents, |c| {
            c.primary = true;
            c.thresholds = Default::default();
            c.alerts.min_firing_alerts_per_metro = n;
            c.alerts.incident_loss_windows = incident_loss_windows;
            c.alerts.webhooks.push(hook);
        })
        .await;
    let quality = |s: &str, d: &str| {
        if bad.contains(&s) && bad.contains(&d) {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 0..=20 {
        support::alerts::finish_all(&agents, probes, w0, k, &quality, &[]);
        round(&c, w0, k).await;
        if k == 9 {
            install_upgrade_at(&c, "fra", shown_from(at(w0, 9))).await;
        }
    }
    assert!(
        released_at(&c, "upgrade", "fra").await.is_some(),
        "upgrade Silence released (N={n})"
    );
    let events = hooks.events("ops");
    let firing_widespread = events
        .iter()
        .filter(|(id, status, _)| id.contains("/widespread@") && status == "firing")
        .count();
    assert_eq!(firing_widespread, 1, "one widespread firing (N={n}): {events:?}");
    let extra: Vec<_> = events
        .iter()
        .filter(|(id, status, _)| !(id.contains("/widespread@") && status == "firing"))
        .collect();
    assert!(
        extra.is_empty(),
        "no duplicate pages after release at N={n}: {extra:?} in {events:?}"
    );
}

/// N = 1 with production loss thresholds: after the fra upgrade Silence
/// releases, individual Probe/Pair Alerts must not fire while the existing
/// widespread Alert covers the steady outage.
#[tokio::test]
async fn no_duplicate_probe_alerts_after_upgrade_release_at_n1() {
    const PROBES: &[&str] = &["ams", "fra", "sjc", "nrt", "syd", "lon", "p01", "p02"];
    const BAD: &[&str] = &["ams", "fra", "sjc", "nrt", "syd", "lon"];
    assert_only_collapsed_alert_after_release(1, PROBES, BAD, 3).await;
}

/// N = 3 (below breadth confirmation) with production loss thresholds:
/// release must not open duplicate Metro incidents while widespread stands.
#[tokio::test]
async fn no_duplicate_metro_incidents_after_upgrade_release_below_breadth() {
    const PROBES: &[&str] = &["ams", "fra", "sjc", "nrt", "syd", "lon", "p01", "p02"];
    const BAD: &[&str] = &["ams", "fra", "sjc", "nrt", "syd", "lon"];
    assert_only_collapsed_alert_after_release(3, PROBES, BAD, 3).await;
}

/// N = 5 with production loss thresholds: the breadth guard must see the
/// still-open collapsed Alert in the unrestarted data and not open a new
/// Metro incident after release. incident_loss_windows = 0 keeps the
/// pre-release incident from already being open, isolating the guard.
#[tokio::test]
async fn no_duplicate_metro_incident_after_upgrade_release_at_n5() {
    const PROBES: &[&str] = &["ams", "fra", "sjc", "nrt", "syd", "lon", "p01", "p02", "p03", "p04"];
    const BAD: &[&str] = &["ams", "fra", "sjc", "nrt", "syd", "lon", "p01"];
    assert_only_collapsed_alert_after_release(5, PROBES, BAD, 0).await;
}

/// Lost-fleet guard: with more than half the fleet stale and one fra
/// upgrade, release must not send individual `lost:<Probe>` pages while
/// `lost:fleet` is open.
#[tokio::test]
async fn no_single_lost_alert_after_release_while_lost_fleet_is_open() {
    const LIVE: &[&str] = &["ams", "fra", "sjc", "nrt", "syd", "lon"];
    const PROBES: &[&str] = &[
        "ams", "fra", "sjc", "nrt", "syd", "lon", "p01", "p02", "p03", "p04", "p05", "p06", "p07",
    ];
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let hook = hooks.webhook("ops", WebhookFormat::Json);
    let c =
        TestController::start_over_with(PROBES, ManualClock::at(shown_from(w0)), &agents, |c| {
            c.primary = true;
            c.thresholds = Default::default();
            c.alerts.webhooks.push(hook);
        })
        .await;
    for k in 0..=20 {
        support::alerts::finish_all(&agents, LIVE, w0, k, &fine, &[]);
        round(&c, w0, k).await;
        if k == 9 {
            install_upgrade_at(&c, "fra", shown_from(at(w0, 9))).await;
        }
    }
    assert!(
        released_at(&c, "upgrade", "fra").await.is_some(),
        "upgrade Silence released"
    );
    let events = hooks.events("ops");
    assert!(
        events
            .iter()
            .any(|(id, status, _)| id.starts_with("lost:fleet@") && status == "firing"),
        "lost:fleet fires: {events:?}"
    );
    let single_lost: Vec<_> = events
        .iter()
        .filter(|(id, status, _)| id.starts_with("lost:") && !id.starts_with("lost:fleet@") && status == "firing")
        .collect();
    assert!(
        single_lost.is_empty(),
        "no individual lost Probe pages after release: {events:?}"
    );
}
