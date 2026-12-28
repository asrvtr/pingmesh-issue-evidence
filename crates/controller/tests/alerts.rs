//! Alerts (ticket 20), at Seam 2: the real Controller with a scripted
//! Agent transport, a manual clock, real ClickHouse and a real HTTP
//! receiver standing in for the webhooks. Observed through what the
//! receiver is sent, `/api/alerts`, `/api/probes` and the pages.
//!
//! Five Probes (ams, fra, sjc, nrt, syd); each Window every Probe finishes
//! a Window with a Pair to each of the others. A Pair is Fine, Red (14%
//! loss), Unreachable (nothing answered) or Yellow (1.7% loss), so no
//! expected value depends on histogram edges. Window `k` is `w0 + 60 k`.

mod support;

use pingmesh_controller::config::WebhookFormat;
use support::alerts::{Q, WebhookReceiver, at};
use support::*;

const PROBES: [&str; 5] = ["ams", "fra", "sjc", "nrt", "syd"];

/// Every Probe not in `silent` finishes Window `k`; `quality(src, dst)`
/// says how each Pair did.
fn finish_all(
    agents: &FakeAgents,
    w0: i64,
    k: i64,
    quality: &dyn Fn(&str, &str) -> Q,
    silent: &[&str],
) {
    support::alerts::finish_all(agents, &PROBES, w0, k, quality, silent);
}

/// Window `k` is current and collected: one round.
async fn round(c: &TestController, w0: i64, k: i64) {
    c.clock.set(shown_from(at(w0, k)));
    c.collect().await;
}

struct World {
    c: TestController,
    agents: FakeAgents,
    hooks: WebhookReceiver,
    w0: i64,
}

/// A Primary with the webhooks `hooks` (after `edit`) over fresh agents.
async fn world(
    hooks: &[(&str, WebhookFormat)],
    edit: impl FnOnce(&mut pingmesh_controller::config::ControllerConfig),
) -> World {
    let receiver = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c =
        TestController::start_over_with(&PROBES, ManualClock::at(shown_from(w0)), &agents, |c| {
            c.primary = true;
            for (name, format) in hooks {
                c.alerts.webhooks.push(receiver.webhook(name, *format));
            }
            edit(c);
        })
        .await;
    World {
        c,
        agents,
        hooks: receiver,
        w0,
    }
}

fn id(w0: i64, subject: &str, k: i64) -> String {
    format!("ipv4/tcp/{subject}@{}", at(w0, k))
}

fn ev(id: String, status: &str, resolution: Option<&str>) -> (String, String, Option<String>) {
    (id, status.into(), resolution.map(str::to_string))
}

#[tokio::test]
async fn a_pair_that_is_red_for_three_windows_fires_and_five_good_windows_resolve_it_under_the_same_id()
 {
    let w = world(&[("ops", WebhookFormat::Json)], |c| c.alerts.resolve_after_windows = 5).await;
    let bad = |s: &str, d: &str| {
        if (s, d) == ("ams", "fra") {
            Q::Red
        } else {
            Q::Fine
        }
    };
    let fine = |_: &str, _: &str| Q::Fine;
    let alert = id(w.w0, "pair:ams>fra", 0);

    for k in 0..3 {
        finish_all(&w.agents, w.w0, k, &bad, &[]);
        round(&w.c, w.w0, k).await;
        if k < 2 {
            assert_eq!(
                w.hooks.events("ops"),
                [],
                "no Alert after {} Windows",
                k + 1
            );
        }
    }
    assert_eq!(w.hooks.events("ops"), [ev(alert.clone(), "firing", None)]);
    let m = &w.hooks.json("ops")[0];
    assert_eq!(m["kind"], "network");
    assert_eq!(m["severity"], "red");
    assert_eq!(m["pair"]["source"], "ams");
    assert_eq!(m["pair"]["destination"], "fra");
    assert_eq!(m["mesh"], "ipv4");
    assert_eq!(m["protocol"], "tcp");
    assert_eq!(m["started_at"], w.w0);
    assert_eq!(m["links"], serde_json::Value::Null, "no base_url, no links");

    // Five good Windows resolve it; four do not.
    for k in 3..8 {
        finish_all(&w.agents, w.w0, k, &fine, &[]);
        round(&w.c, w.w0, k).await;
        if k < 7 {
            assert_eq!(w.hooks.events("ops").len(), 1, "still firing at Window {k}");
        }
    }
    assert_eq!(
        w.hooks.events("ops"),
        [
            ev(alert.clone(), "firing", None),
            ev(alert, "resolved", Some("recovered"))
        ]
    );
    assert_eq!(w.hooks.json("ops")[1]["resolved_at"], at(w.w0, 8));
}

#[tokio::test]
async fn a_two_window_blip_and_a_yellow_pair_never_alert() {
    let w = world(&[("ops", WebhookFormat::Json)], |_| {}).await;
    // ams>fra is red for two Windows only; ams>sjc is yellow throughout; and
    // nrt>syd is red from Window 3, which does alert, so the quiet above is
    // not a broken pipeline.
    let q = |k: i64| {
        move |s: &str, d: &str| match (s, d) {
            ("ams", "fra") if (1..=2).contains(&k) => Q::Red,
            ("ams", "sjc") => Q::Yellow,
            ("nrt", "syd") if k >= 3 => Q::Red,
            _ => Q::Fine,
        }
    };
    for k in 0..6 {
        finish_all(&w.agents, w.w0, k, &q(k), &[]);
        round(&w.c, w.w0, k).await;
    }
    assert_eq!(
        w.hooks.events("ops"),
        [ev(id(w.w0, "pair:nrt>syd", 3), "firing", None)]
    );
}

#[tokio::test]
async fn a_pair_that_grows_into_a_sick_probe_is_superseded_and_back_again() {
    let w = world(&[("ops", WebhookFormat::Json)], |_| {}).await;
    let lone = |s: &str, d: &str| {
        if (s, d) == ("ams", "fra") {
            Q::Red
        } else {
            Q::Fine
        }
    };
    let sick = |s: &str, d: &str| {
        if s == "fra" || d == "fra" {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 0..3 {
        finish_all(&w.agents, w.w0, k, &lone, &[]);
        round(&w.c, w.w0, k).await;
    }
    // Window 3: all of fra's Pairs are bad. One Alert for the Probe, which
    // fires at once (its Pair has been bad since Window 0), and the Pair's
    // resolves; not eight Pair Alerts.
    finish_all(&w.agents, w.w0, 3, &sick, &[]);
    round(&w.c, w.w0, 3).await;
    let pair_alert = id(w.w0, "pair:ams>fra", 0);
    let probe_alert = id(w.w0, "probe:fra", 0);
    assert_eq!(
        w.hooks.events("ops"),
        [
            ev(pair_alert.clone(), "firing", None),
            ev(probe_alert.clone(), "firing", None),
            ev(
                pair_alert.clone(),
                "resolved",
                Some("superseded by Probe fra")
            ),
        ]
    );
    // Window 4: only the one Pair is bad again: the reverse.
    finish_all(&w.agents, w.w0, 4, &lone, &[]);
    round(&w.c, w.w0, 4).await;
    assert_eq!(
        w.hooks.events("ops")[3..],
        [
            ev(pair_alert, "firing", None),
            ev(
                probe_alert,
                "resolved",
                Some("superseded by Pair ams -> fra")
            ),
        ]
    );
}

#[tokio::test]
async fn a_probe_that_is_stale_for_three_windows_fires_probe_lost_and_resolves_on_its_first_fresh_export()
 {
    let w = world(&[("ops", WebhookFormat::Json)], |_| {}).await;
    let fine = |_: &str, _: &str| Q::Fine;
    for k in 0..4 {
        // nrt delivers Window 0, then goes quiet for Windows 1, 2 and 3.
        let silent: &[&str] = if k == 0 { &[] } else { &["nrt"] };
        finish_all(&w.agents, w.w0, k, &fine, silent);
        round(&w.c, w.w0, k).await;
        if k < 3 {
            assert_eq!(w.hooks.events("ops"), [], "Window {k}");
        }
    }
    let lost = format!("lost:nrt@{}", at(w.w0, 1));
    assert_eq!(w.hooks.events("ops"), [ev(lost.clone(), "firing", None)]);
    let m = &w.hooks.json("ops")[0];
    assert_eq!(m["kind"], "probe_lost");
    assert_eq!(m["probe"], "nrt");
    assert_eq!(m["mesh"], serde_json::Value::Null);

    finish_all(&w.agents, w.w0, 4, &fine, &[]);
    round(&w.c, w.w0, 4).await;
    assert_eq!(
        w.hooks.events("ops"),
        [
            ev(lost.clone(), "firing", None),
            ev(lost, "resolved", Some("recovered"))
        ]
    );
}

#[tokio::test]
async fn more_than_half_the_probes_lost_is_one_alert() {
    let w = world(&[("ops", WebhookFormat::Json)], |_| {}).await;
    let fine = |_: &str, _: &str| Q::Fine;
    for k in 0..4 {
        let silent: &[&str] = if k == 0 { &[] } else { &["ams", "fra", "sjc"] };
        finish_all(&w.agents, w.w0, k, &fine, silent);
        round(&w.c, w.w0, k).await;
    }
    let ids: Vec<_> = w.hooks.events("ops").into_iter().map(|e| e.0).collect();
    assert_eq!(ids, [format!("lost:fleet@{}", at(w.w0, 1))]);
    assert_eq!(w.hooks.json("ops")[0]["status"], "firing");
}

#[tokio::test]
async fn a_widespread_network_outage_is_one_alert_not_one_per_sick_probe() {
    let w = world(&[("ops", WebhookFormat::Json)], |_| {}).await;
    // Three of five Probes cannot reach anything.
    let outage = |s: &str, d: &str| {
        if ["fra", "sjc", "nrt"].contains(&s) || ["fra", "sjc", "nrt"].contains(&d) {
            Q::Unreachable
        } else {
            Q::Fine
        }
    };
    for k in 0..3 {
        finish_all(&w.agents, w.w0, k, &outage, &[]);
        round(&w.c, w.w0, k).await;
    }
    assert_eq!(
        w.hooks.events("ops"),
        [ev(id(w.w0, "widespread", 0), "firing", None)]
    );
    assert_eq!(w.hooks.json("ops")[0]["severity"], "unreachable");
}

#[tokio::test]
async fn each_webhook_gets_only_the_severities_and_kinds_it_asks_for_in_its_own_format_with_links_and_repeats()
 {
    let mut crit = None;
    let w = world(
        &[
            ("ops", WebhookFormat::Json),
            ("chat", WebhookFormat::Slack),
            ("crit", WebhookFormat::Json),
        ],
        |c| {
            c.alerts.base_url = Some("https://pingmesh.test/".into());
            let ops = &mut c.alerts.webhooks[0];
            ops.repeat_every = Some("10m".into());
            ops.auth_header = Some("Authorization: Bearer tok".into());
            let h = &mut c.alerts.webhooks[2];
            h.min_severity = pingmesh_controller::alerts::AlertSeverity::Unreachable;
            h.kinds = vec![pingmesh_controller::alerts::AlertKind::Network];
            crit = Some(());
        },
    )
    .await;
    assert!(crit.is_some());
    // ams>fra unreachable, sjc>nrt red; syd is lost from Window 1.
    let q = |s: &str, d: &str| match (s, d) {
        ("ams", "fra") => Q::Unreachable,
        ("sjc", "nrt") => Q::Red,
        _ => Q::Fine,
    };
    for k in 0..14 {
        let silent: &[&str] = if k == 0 { &[] } else { &["syd"] };
        finish_all(&w.agents, w.w0, k, &q, silent);
        round(&w.c, w.w0, k).await;
        if k == 3 {
            // Everything has fired once by now (syd's third stale Window is 3).
            assert_eq!(w.hooks.events("ops").len(), 3);
        }
    }

    // crit: severity unreachable, network only: just the unreachable Pair.
    let crit_ids: Vec<_> = w.hooks.events("crit").into_iter().map(|e| e.0).collect();
    assert_eq!(crit_ids, [id(w.w0, "pair:ams>fra", 0)]);

    // ops: all three, with the auth header, links and one repeat of each
    // after 10 minutes.
    let ops = w.hooks.requests("ops");
    assert!(ops.iter().all(|(a, _)| a.as_deref() == Some("Bearer tok")));
    let json = w.hooks.json("ops");
    let first = json
        .iter()
        .find(|m| m["id"] == id(w.w0, "pair:ams>fra", 0))
        .unwrap();
    assert_eq!(first["severity"], "unreachable");
    assert_eq!(
        first["links"]["pair"],
        "https://pingmesh.test/pair?src=ams&dst=fra&family=ipv4&protocol=tcp"
    );
    assert_eq!(
        first["links"]["traces"],
        "https://pingmesh.test/pair?src=ams&dst=fra&family=ipv4&protocol=tcp#traces"
    );
    assert_eq!(
        first["links"]["triage"],
        "https://pingmesh.test/triage?family=ipv4&protocol=tcp#pair:ams%3Efra"
    );
    let repeats: Vec<_> = json.iter().filter(|m| m["repeat"] == true).collect();
    assert_eq!(
        repeats.len(),
        3,
        "each firing Alert repeated once: {json:#?}"
    );
    assert!(repeats.iter().all(|m| m["status"] == "firing"));

    // chat: a body Slack and Mattermost accept, no repeats, no auth.
    let chat = w.hooks.requests("chat");
    assert_eq!(chat.len(), 3);
    assert!(chat.iter().all(|(a, _)| a.is_none()));
    let text = |i: usize| {
        let v: serde_json::Value = serde_json::from_str(&chat[i].1).unwrap();
        assert_eq!(v.as_object().unwrap().len(), 1, "only `text`");
        v["text"].as_str().unwrap().to_string()
    };
    let all: String = (0..3).map(text).collect::<Vec<_>>().join("\n");
    assert!(all.contains("FIRING"), "{all}");
    assert!(all.contains("Pair ams -> fra is unreachable"), "{all}");
    assert!(
        all.contains("<https://pingmesh.test/pair?src=ams&dst=fra&family=ipv4&protocol=tcp|Pair>"),
        "{all}"
    );
    assert!(all.contains("|Traces>"), "{all}");
    assert!(
        all.contains("Probe nrt") || all.contains("Probe syd is lost"),
        "{all}"
    );
}

#[tokio::test]
async fn a_failing_webhook_is_retried_in_order_shown_on_every_page_and_never_reveals_its_url() {
    let w = world(&[("ops", WebhookFormat::Json)], |c| c.alerts.resolve_after_windows = 5).await;
    w.hooks.answer_with("ops", Some(500));
    let bad = |s: &str, d: &str| {
        if (s, d) == ("ams", "fra") {
            Q::Red
        } else {
            Q::Fine
        }
    };
    let fine = |_: &str, _: &str| Q::Fine;
    for k in 0..3 {
        finish_all(&w.agents, w.w0, k, &bad, &[]);
        round(&w.c, w.w0, k).await;
    }
    assert_eq!(w.hooks.attempts("ops"), 1, "tried when it fired");
    assert_eq!(w.hooks.events("ops"), []);

    // The next Window is 60 s later, after the 30 s backoff: tried again.
    finish_all(&w.agents, w.w0, 3, &fine, &[]);
    round(&w.c, w.w0, 3).await;
    assert_eq!(w.hooks.attempts("ops"), 2);

    // The failure is shown on every page and in the JSON, by name only.
    for page in ["/", "/probes", "/triage", "/map"] {
        let (html, _) = w.c.get_text(page).await;
        assert!(html.contains(r#"id="webhook-banner""#), "{page}");
        assert!(html.contains("ops (HTTP 500)"), "{page}");
        assert!(!html.contains("s3cret"), "{page} shows the URL");
    }
    let (probes, _) = w.c.get_text("/probes").await;
    assert!(probes.contains(r#"data-webhook="ops" data-failing="true""#));
    let api = w.c.get_json("/api/alerts").await;
    assert_eq!(api["webhooks"][0]["failing"], true);
    assert_eq!(api["webhooks"][0]["last_error"], "HTTP 500");
    assert!(api["webhooks"][0]["queued"].as_u64().unwrap() >= 1);
    for text in [
        api.to_string(),
        w.c.get_json("/api/probes").await.to_string(),
    ] {
        assert!(!text.contains("s3cret"), "the URL leaked: {text}");
    }
    assert!(!format!("{:?}", w.c.config).contains("s3cret"));

    // The endpoint recovers. The Alert resolves meanwhile; the messages
    // arrive in order: firing, then resolved, each once.
    w.hooks.answer_with("ops", None);
    for k in 4..14 {
        finish_all(&w.agents, w.w0, k, &fine, &[]);
        round(&w.c, w.w0, k).await;
    }
    let alert = id(w.w0, "pair:ams>fra", 0);
    assert_eq!(
        w.hooks.events("ops"),
        [
            ev(alert.clone(), "firing", None),
            ev(alert, "resolved", Some("recovered"))
        ]
    );
    let (html, _) = w.c.get_text("/probes").await;
    assert!(!html.contains("webhook-banner"));
    let api = w.c.get_json("/api/alerts").await;
    assert_eq!(api["webhooks"][0]["failing"], false);
    assert_eq!(api["webhooks"][0]["queued"], 0);
}

#[tokio::test]
async fn queued_messages_survive_a_restart() {
    let w = world(&[("ops", WebhookFormat::Json)], |_| {}).await;
    w.hooks.answer_with("ops", Some(503));
    let bad = |s: &str, d: &str| {
        if (s, d) == ("ams", "fra") {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 0..3 {
        finish_all(&w.agents, w.w0, k, &bad, &[]);
        round(&w.c, w.w0, k).await;
    }
    assert_eq!(w.hooks.events("ops"), []);

    let World {
        c,
        agents,
        hooks,
        w0,
    } = w;
    let c = c.restart_over_with(&agents, |_| {}).await;
    hooks.answer_with("ops", None);
    finish_all(&agents, w0, 3, &bad, &[]);
    round(&c, w0, 3).await;

    // Delivered once after the restart, and the restarted Primary did not
    // fire the Alert a second time.
    assert_eq!(
        hooks.events("ops"),
        [ev(id(w0, "pair:ams>fra", 0), "firing", None)]
    );
}

#[tokio::test]
async fn the_new_primary_re_sends_open_alerts_under_the_same_ids_and_only_the_primary_sends() {
    let receiver = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let config = |primary: bool| {
        let hook = receiver.webhook("ops", WebhookFormat::Json);
        let url = receiver.heartbeat_url();
        move |c: &mut pingmesh_controller::config::ControllerConfig| {
            c.primary = primary;
            c.alerts.webhooks.push(hook);
            c.alerts.heartbeat_url = Some(url);
        }
    };
    let a = TestController::start_over_with(
        &PROBES,
        ManualClock::at(shown_from(w0)),
        &agents,
        config(true),
    )
    .await;
    // Its own ClickHouse database, its own cursors: it knows nothing of A.
    let b = TestController::start_over_with(
        &PROBES,
        ManualClock::at(shown_from(w0)),
        &agents,
        config(false),
    )
    .await;
    let bad = |s: &str, d: &str| {
        if (s, d) == ("ams", "fra") {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 0..5 {
        finish_all(&agents, w0, k, &bad, &[]);
        round(&a, w0, k).await;
        round(&b, w0, k).await;
    }
    let alert = id(w0, "pair:ams>fra", 0);
    assert_eq!(
        receiver.events("ops"),
        [ev(alert.clone(), "firing", None)],
        "only the Primary sent"
    );
    // The heartbeat is pinged every Window by the Primary only.
    assert_eq!(receiver.heartbeats(), 5);

    // The role moves by hand: A steps down, B takes over, both restarted.
    let a = a.restart_over_with(&agents, |c| c.primary = false).await;
    let b = b.restart_over_with(&agents, |c| c.primary = true).await;
    finish_all(&agents, w0, 5, &bad, &[]);
    round(&a, w0, 5).await;
    round(&b, w0, 5).await;

    assert_eq!(
        receiver.events("ops"),
        [ev(alert.clone(), "firing", None), ev(alert, "firing", None)],
        "the new Primary sends the open Alert under the same id; the old one is quiet"
    );
    assert_eq!(receiver.heartbeats(), 6);
    let api = a.get_json("/api/alerts").await;
    assert_eq!(api["primary"], false);
    assert_eq!(api["open"].as_array().unwrap().len(), 0);
    let api = b.get_json("/api/alerts").await;
    assert_eq!(api["open"][0]["id"], id(w0, "pair:ams>fra", 0));
}

#[tokio::test]
async fn a_pair_that_keeps_flapping_is_one_open_alert_not_a_firing_and_a_resolved_every_time() {
    // Resolves after 2 good Windows, but once an Alert has fired twice (flap_after_fires) it
    // resolves only after 6.
    let w = world(&[("ops", WebhookFormat::Json)], |c| {
        c.alerts.resolve_after_windows = 2;
        c.alerts.flap_after_fires = 2;
        c.alerts.flap_resolve_after_windows = 6;
    })
    .await;
    let bad = |s: &str, d: &str| if (s, d) == ("ams", "fra") { Q::Red } else { Q::Fine };
    let fine = |_: &str, _: &str| Q::Fine;
    let mut k = 0;
    let mut run = async |quality: &dyn Fn(&str, &str) -> Q, windows: i64| {
        for _ in 0..windows {
            finish_all(&w.agents, w.w0, k, quality, &[]);
            round(&w.c, w.w0, k).await;
            k += 1;
        }
    };
    // First cycle: fires, and resolves after 2 good Windows (an ordinary Alert).
    run(&bad, 3).await;
    run(&fine, 2).await;
    let statuses = |w: &World| -> Vec<String> { w.hooks.events("ops").into_iter().map(|e| e.1).collect() };
    assert_eq!(statuses(&w), ["firing", "resolved"]);
    // Second cycle: fires again, and is now flapping.
    run(&bad, 3).await;
    assert_eq!(statuses(&w), ["firing", "resolved", "firing"]);
    let m = &w.hooks.json("ops")[2];
    assert!(m["title"].as_str().unwrap().contains("flapping"), "{m}");
    // Five good Windows do not resolve it any more (6 are needed) ...
    run(&fine, 5).await;
    assert_eq!(statuses(&w), ["firing", "resolved", "firing"]);
    // ... and a relapse inside that spell is the same Alert: no new message at all.
    run(&bad, 3).await;
    assert_eq!(statuses(&w), ["firing", "resolved", "firing"]);
    // Six good Windows resolve it.
    run(&fine, 6).await;
    assert_eq!(statuses(&w), ["firing", "resolved", "firing", "resolved"]);
}
