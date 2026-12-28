//! Metro incidents for `min_firing_alerts_per_metro > 1` (ADR-0018):
//! distinct impaired paths at one Metro, one notification per incident,
//! sick-Probe expansion, dual-stack/direction dedup, yellow exclusion,
//! attribution, escalation, Silences and the N=10 boundary.

mod support;

use std::collections::BTreeSet;

use pingmesh_controller::alerts::AlertSeverity;
use pingmesh_controller::config::WebhookFormat;
use pingmesh_export::{Family, PairWindow, Protocol};
use serde_json::Value;
use support::alerts::{Q, WebhookReceiver, at, pair};
use support::*;

const LARGE: [&str; 12] = [
    "del", "p01", "p02", "p03", "p04", "p05", "p06", "p07", "p08", "p09", "p10", "p11",
];
const FIVE: [&str; 5] = ["ams", "fra", "sjc", "nrt", "syd"];

async fn round(c: &TestController, w0: i64, k: i64) {
    c.clock.set(shown_from(at(w0, k)));
    c.collect().await;
}

fn ids(hooks: &WebhookReceiver, name: &str) -> Vec<String> {
    hooks.events(name).into_iter().map(|e| e.0).collect()
}

/// Every Probe of `probes` finishes Window `k` in both families; `quality`
/// says how each directed Pair did in that family.
fn finish_families(
    agents: &FakeAgents,
    probes: &[&str],
    w0: i64,
    k: i64,
    quality: &dyn Fn(&str, &str, Family) -> Q,
) {
    for src in probes {
        for family in [Family::Ipv4, Family::Ipv6] {
            let pairs = probes
                .iter()
                .filter(|d| *d != src)
                .map(|d| pair(d, quality(src, d, family)).with(family, Protocol::Tcp))
                .collect();
            agents.finish(window(src, at(w0, k), pairs));
        }
    }
}

fn finish_ipv4(
    agents: &FakeAgents,
    probes: &[&str],
    w0: i64,
    k: i64,
    quality: &dyn Fn(&str, &str) -> Q,
    silent: &[&str],
) {
    support::alerts::finish_all(agents, probes, w0, k, quality, silent);
}

async fn primary(
    agents: &FakeAgents,
    hooks: &WebhookReceiver,
    probes: &[&str],
    w0: i64,
    threshold: u32,
    edit: impl FnOnce(&mut pingmesh_controller::config::ControllerConfig, &WebhookReceiver),
) -> TestController {
    let hook = hooks.webhook("ops", WebhookFormat::Json);
    let edit = std::cell::RefCell::new(Some(edit));
    let hooks_ref = hooks;
    TestController::start_over_with(probes, ManualClock::at(shown_from(w0)), agents, |c| {
        c.primary = true;
        c.alerts.min_firing_alerts_per_metro = threshold;
        c.alerts.webhooks.push(hook);
        if let Some(f) = edit.borrow_mut().take() {
            f(c, hooks_ref);
        }
    })
    .await
}

fn open_ids(api: &Value) -> Vec<String> {
    api["open"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap().to_string())
        .collect()
}

fn incident_ids(api: &Value) -> Vec<String> {
    api["incidents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap().to_string())
        .collect()
}

/// N=10 boundary with a sick Probe: 9 red paths (both directions, both
/// families, plus one yellow path) send nothing; the 10th distinct path
/// sends exactly one FIRING; restart does not duplicate it.
#[tokio::test]
async fn n10_counts_distinct_dual_stack_paths_from_a_sick_probe_across_yellow_and_restarts() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 10, |c, h| {
        c.alerts.base_url = Some("https://pingmesh.test".into());
        let chat = h.webhook("chat", WebhookFormat::Slack);
        c.alerts.webhooks.push(chat);
    })
    .await;

    let mut red: BTreeSet<&str> = BTreeSet::new();
    for p in &LARGE[1..10] {
        red.insert(p);
    }
    let q = |k: i64| {
        let red = red.clone();
        move |s: &str, d: &str, _f: Family| {
            let is_red = |p: &str| red.contains(p) || (k >= 3 && p == "p10");
            let involves = (s == "del" && is_red(d)) || (d == "del" && is_red(s));
            if involves {
                Q::Red
            } else if (s == "del" && d == "p11") || (d == "del" && s == "p11") {
                Q::Yellow
            } else {
                Q::Fine
            }
        }
    };

    // 9 distinct red paths in both families and both directions: below N.
    for k in 0..3 {
        finish_families(&agents, &LARGE, w0, k, &q(k));
        round(&c, w0, k).await;
    }
    let api = c.get_json("/api/alerts").await;
    assert_eq!(
        ids(&hooks, "ops"),
        Vec::<String>::new(),
        "9 paths is below N=10"
    );
    assert!(incident_ids(&api).is_empty(), "{api:#?}");
    assert_eq!(open_ids(&api).len(), 2, "one sick-Probe Alert per family");
    assert_eq!(api["webhooks"][0]["queued"], 2, "individual rows stay held");

    // The 10th red path opens one incident for del, not 18 individual
    // Alerts and not one per family/direction.
    finish_families(&agents, &LARGE, w0, 3, &q(3));
    round(&c, w0, 3).await;
    let incident = format!("metro:del@{}", at(w0, 3));
    assert_eq!(ids(&hooks, "ops"), vec![incident.clone()]);
    let json = hooks.json("ops");
    assert_eq!(json.len(), 1, "{json:#?}");
    let m = &json[0];
    assert_eq!(m["id"], incident);
    assert_eq!(m["status"], "firing");
    assert_eq!(m["severity"], "red");
    assert_eq!(m["incident"]["metro"], "del");
    assert_eq!(m["incident"]["impaired_paths"], 10);
    assert_eq!(m["incident"]["total_paths"], 11);
    assert_eq!(
        m["incident"]["families"],
        serde_json::json!(["ipv4", "ipv6"])
    );
    assert_eq!(m["incident"]["worst_paths"].as_array().unwrap().len(), 3);
    assert_eq!(m["incident"]["more_paths"], 7);
    assert_eq!(m["title"], "del: 10 of 11 paths impaired (IPv4+IPv6)");
    assert!(
        m["incident"]["check"]
            .as_str()
            .unwrap()
            .contains("Check Probe del"),
        "{m:#?}"
    );
    assert!(
        m.get("traces").is_none(),
        "incident carries no mtr block: {m:#?}"
    );
    // The Slack body is bounded, actionable and never holds mtr or a URL.
    let chat = &hooks.requests("chat")[0].1;
    let text = serde_json::from_str::<Value>(chat).unwrap()["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(text.contains("Worst:"), "{text}");
    assert!(text.contains("Check:"), "{text}");
    assert!(text.contains("Triage") && text.contains("|Map>"), "{text}");
    assert!(!text.contains("mtr --report"), "{text}");
    assert!(!text.contains("s3cret"), "{text}");
    assert!(text.len() < 2000, "bounded message: {} chars", text.len());

    // Restart and another Window: the incident persists and is not resent.
    let c = c.restart_over_with(&agents, |_| {}).await;
    finish_families(&agents, &LARGE, w0, 4, &q(4));
    round(&c, w0, 4).await;
    assert_eq!(ids(&hooks, "ops"), vec![incident.clone()]);
    assert_eq!(
        hooks.requests("chat").len(),
        1,
        "Slack incident is not resent"
    );
    assert!(
        hooks.requests("chat")[0].1.contains(&incident),
        "{}",
        hooks.requests("chat")[0].1
    );
    assert_eq!(
        c.get_json("/api/alerts").await["incidents"][0]["id"],
        format!("metro:del@{}", at(w0, 3))
    );
    // Individual Alerts remain open and visible.
    assert_eq!(open_ids(&c.get_json("/api/alerts").await).len(), 2);
}

/// Two independent bad Metros with disjoint 10-path sets give two
/// incidents; the peers of one outage are not pushed over N.
#[tokio::test]
async fn two_independent_bad_metros_give_two_incidents_and_peers_stay_below_n() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 10, |_, _| {}).await;

    let bad = |s: &str, d: &str, f: Family| -> Q {
        if f != Family::Ipv4 {
            return Q::Fine;
        }
        let del_paths = s == "del" && (2..=11).any(|i| d == format!("p{i:02}"));
        let p01_paths = s == "p01" && (2..=11).any(|i| d == format!("p{i:02}"));
        if del_paths || p01_paths {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 0..3 {
        finish_families(&agents, &LARGE, w0, k, &bad);
        round(&c, w0, k).await;
    }
    let got = ids(&hooks, "ops");
    let del = format!("metro:del@{}", at(w0, 0));
    let p01 = format!("metro:p01@{}", at(w0, 0));
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got.contains(&del) && got.contains(&p01), "{got:?}");
    let incidents = incident_ids(&c.get_json("/api/alerts").await);
    assert_eq!(incidents.len(), 2, "{incidents:?}");
    assert!(
        incidents.contains(&del) && incidents.contains(&p01),
        "{incidents:?}"
    );
}

/// Open red -> unreachable sends exactly one escalation, including to an
/// unreachable-only webhook; further unreachable Windows send nothing.
#[tokio::test]
async fn red_to_unreachable_escalates_once_and_reaches_an_unreachable_only_webhook() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 10, |c, h| {
        let mut crit = h.webhook("crit", WebhookFormat::Json);
        crit.min_severity = AlertSeverity::Unreachable;
        crit.kinds = vec![pingmesh_controller::alerts::AlertKind::Network];
        c.alerts.webhooks.push(crit);
    })
    .await;

    let q = |sev: Q| {
        move |s: &str, d: &str, f: Family| -> Q {
            if f == Family::Ipv4 && s == "del" && (1..=10).any(|i| d == format!("p{i:02}")) {
                sev
            } else {
                Q::Fine
            }
        }
    };
    for k in 0..3 {
        finish_families(&agents, &LARGE, w0, k, &q(Q::Red));
        round(&c, w0, k).await;
    }
    let incident = format!("metro:del@{}", at(w0, 0));
    assert_eq!(ids(&hooks, "ops"), vec![incident.clone()]);
    assert_eq!(ids(&hooks, "crit"), Vec::<String>::new());

    finish_families(&agents, &LARGE, w0, 3, &q(Q::Unreachable));
    round(&c, w0, 3).await;
    let ops = hooks.json("ops");
    assert_eq!(ops.len(), 2, "{ops:#?}");
    assert_eq!(ops[0]["severity"], "red");
    assert_eq!(ops[1]["id"], incident);
    assert_eq!(ops[1]["status"], "firing");
    assert_eq!(ops[1]["severity"], "unreachable");
    assert_eq!(ops[1]["escalation"], true);
    let crit = hooks.json("crit");
    assert_eq!(crit.len(), 1, "{crit:#?}");
    assert_eq!(crit[0]["id"], incident);
    assert_eq!(crit[0]["severity"], "unreachable");
    assert_eq!(crit[0]["escalation"], true);

    for k in 4..6 {
        finish_families(&agents, &LARGE, w0, k, &q(Q::Unreachable));
        round(&c, w0, k).await;
    }
    assert_eq!(hooks.json("ops").len(), 2, "one escalation only");
    assert_eq!(hooks.json("crit").len(), 1, "one escalation only");
}

/// A few red Pairs at one Metro stay visible in /api/alerts and send no
/// incident while below N.
#[tokio::test]
async fn a_few_red_pairs_below_n_stay_visible_and_nothing_is_sent() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &FIVE, w0, 3, |_, _| {}).await;
    let q = |s: &str, d: &str| {
        if (s, d) == ("ams", "fra") || (s, d) == ("ams", "sjc") {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 0..3 {
        finish_ipv4(&agents, &FIVE, w0, k, &q, &[]);
        round(&c, w0, k).await;
    }
    let api = c.get_json("/api/alerts").await;
    assert_eq!(ids(&hooks, "ops"), Vec::<String>::new());
    assert!(incident_ids(&api).is_empty(), "{api:#?}");
    let open = open_ids(&api);
    assert_eq!(open.len(), 2, "{open:?}");
    assert_eq!(api["webhooks"][0]["queued"], 2, "individual rows wait");
}

/// Recovering Alerts (`good > 0`) do not count toward N even though they
/// are still open awaiting `resolve_after_windows`.
#[tokio::test]
async fn recovering_alerts_do_not_help_reach_n() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &FIVE, w0, 3, |_, _| {}).await;
    let q = |k: i64| {
        move |s: &str, d: &str| match (s, d) {
            ("ams", "nrt") if k <= 2 => Q::Red,
            ("ams", "fra") | ("ams", "sjc") if k >= 3 => Q::Red,
            _ => Q::Fine,
        }
    };
    for k in 0..6 {
        finish_ipv4(&agents, &FIVE, w0, k, &q(k), &[]);
        round(&c, w0, k).await;
    }
    let api = c.get_json("/api/alerts").await;
    assert_eq!(ids(&hooks, "ops"), Vec::<String>::new());
    assert!(incident_ids(&api).is_empty(), "{api:#?}");
    let open = open_ids(&api);
    let recovering = format!("ipv4/tcp/pair:ams>nrt@{}", at(w0, 0));
    assert!(open.contains(&recovering), "{open:?}");
    // Two present plus one recovering would be 3 if recovering counted.
    assert_eq!(open.len(), 3, "{open:?}");
}

/// Shape change Pairs -> sick Probe -> Pairs stays one incident with one
/// id and no extra messages.
#[tokio::test]
async fn shape_change_between_sick_probe_and_pairs_stays_one_incident() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 10, |_, _| {}).await;

    let ten = |weird: bool| {
        move |s: &str, d: &str, f: Family| -> Q {
            if f != Family::Ipv4 {
                return Q::Fine;
            }
            if weird {
                // Only del -> p01 remains bad: a Pair Alert replaces the
                // sick-Probe Alert.
                if s == "del" && d == "p01" {
                    Q::Red
                } else {
                    Q::Fine
                }
            } else if s == "del" && (1..=10).any(|i| d == format!("p{i:02}")) {
                Q::Red
            } else {
                Q::Fine
            }
        }
    };
    for k in 0..3 {
        finish_families(&agents, &LARGE, w0, k, &ten(false));
        round(&c, w0, k).await;
    }
    let incident = format!("metro:del@{}", at(w0, 0));
    assert_eq!(ids(&hooks, "ops"), vec![incident.clone()]);

    finish_families(&agents, &LARGE, w0, 3, &ten(true));
    round(&c, w0, 3).await;
    finish_families(&agents, &LARGE, w0, 4, &ten(false));
    round(&c, w0, 4).await;
    assert_eq!(ids(&hooks, "ops"), vec![incident.clone()]);
    assert_eq!(
        c.get_json("/api/alerts").await["incidents"][0]["id"],
        incident
    );
}

/// A silenced Metro's open incident is held without escalation or
/// resolution; lifting the Silence lets the pending escalation go once.
#[tokio::test]
async fn a_silenced_metro_incident_is_held_and_escalates_after_the_lift() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &FIVE, w0, 2, |_, _| {}).await;
    let role = c.controller.primary_role().unwrap();
    let q = |sev: Q| {
        move |s: &str, d: &str| {
            if s == "ams" && (d == "fra" || d == "sjc") {
                sev
            } else {
                Q::Fine
            }
        }
    };
    for k in 0..3 {
        finish_ipv4(&agents, &FIVE, w0, k, &q(Q::Red), &[]);
        round(&c, w0, k).await;
    }
    let incident = format!("metro:ams@{}", at(w0, 0));
    assert_eq!(ids(&hooks, "ops"), vec![incident.clone()]);

    c.controller
        .silence(&role, "ams", 24 * 3600, "work")
        .await
        .unwrap();
    for k in 3..6 {
        finish_ipv4(&agents, &FIVE, w0, k, &q(Q::Unreachable), &[]);
        round(&c, w0, k).await;
    }
    assert_eq!(
        ids(&hooks, "ops"),
        vec![incident.clone()],
        "held, not escalated"
    );
    assert_eq!(
        c.get_json("/api/alerts").await["incidents"][0]["id"],
        incident
    );

    c.controller
        .lift_manual_silence(&role, "ams")
        .await
        .unwrap();
    // The lift is stamped at the current clock; the next Window after it is
    // Window 7 (Window 6 still starts before the lift).
    finish_ipv4(&agents, &FIVE, w0, 7, &q(Q::Unreachable), &[]);
    round(&c, w0, 7).await;
    let json = hooks.json("ops");
    assert_eq!(json.len(), 2, "{json:#?}");
    assert_eq!(json[1]["id"], incident);
    assert_eq!(json[1]["severity"], "unreachable");
    assert_eq!(json[1]["escalation"], true);
}

/// Lowering N from 10 to 1 through the form releases the held individual
/// rows in that request, and raising it back holds new ones again.
#[tokio::test]
async fn threshold_ten_to_one_releases_held_individual_rows_then_raising_holds_them() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 10, |_, _| {}).await;
    let q = |s: &str, d: &str, f: Family| -> Q {
        if f == Family::Ipv4 && s == "del" && (1..=9).any(|i| d == format!("p{i:02}")) {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 0..3 {
        finish_families(&agents, &LARGE, w0, k, &q);
        round(&c, w0, k).await;
    }
    assert_eq!(
        ids(&hooks, "ops"),
        Vec::<String>::new(),
        "9 paths held at N=10"
    );
    let pair = format!("ipv4/tcp/probe:del@{}", at(w0, 0));

    let body = "min_firing_alerts_per_metro=1";
    let (status, _, page) = c.post_form("/alerts/threshold", body).await;
    assert_eq!(status, 303, "{page}");
    assert_eq!(ids(&hooks, "ops"), vec![pair.clone()]);

    let (status, _, page) = c
        .post_form("/alerts/threshold", "min_firing_alerts_per_metro=10")
        .await;
    assert_eq!(status, 303, "{page}");
    assert_eq!(ids(&hooks, "ops"), [pair], "raising never retracts");
}

/// Lowering N from 10 to 5 does not open an incident inside the POST; it
/// takes effect at the next evaluation Window.
#[tokio::test]
async fn lowering_n_to_five_opens_an_incident_at_the_next_evaluation() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 10, |_, _| {}).await;
    let q = |s: &str, d: &str, f: Family| -> Q {
        if f == Family::Ipv4 && s == "del" && (1..=9).any(|i| d == format!("p{i:02}")) {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 0..3 {
        finish_families(&agents, &LARGE, w0, k, &q);
        round(&c, w0, k).await;
    }
    assert_eq!(ids(&hooks, "ops"), Vec::<String>::new());
    let (status, _, page) = c
        .post_form("/alerts/threshold", "min_firing_alerts_per_metro=5")
        .await;
    assert_eq!(status, 303, "{page}");
    assert_eq!(
        ids(&hooks, "ops"),
        Vec::<String>::new(),
        "next evaluation only"
    );

    finish_families(&agents, &LARGE, w0, 3, &q);
    round(&c, w0, 3).await;
    let incident = format!("metro:del@{}", at(w0, 0));
    assert_eq!(ids(&hooks, "ops"), vec![incident.clone()]);
    let m = &hooks.json("ops")[0];
    assert_eq!(m["incident"]["impaired_paths"], 9);
    assert_eq!(
        c.get_json("/api/alerts").await["incidents"][0]["id"],
        incident
    );
}

/// A healthy controller resumes; configured webhook min severity filters
/// only the firing acceptance. With N=1 an alert that fires at Unreachable
/// and then tails down to Red must still deliver its RESOLVED to an
/// unreachable-only webhook, as it did before ADR-0018.
#[tokio::test]
async fn n1_unreachable_only_webhook_gets_resolved_after_red_tail() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &FIVE, w0, 1, |c, _| {
        c.alerts.resolve_after_windows = 2;
        c.alerts.webhooks[0].min_severity = AlertSeverity::Unreachable;
    })
    .await;
    let q = |k: i64| {
        move |s: &str, d: &str| {
            if (s, d) == ("ams", "fra") {
                if k <= 2 { Q::Unreachable } else { Q::Red }
            } else {
                Q::Fine
            }
        }
    };
    for k in 0..3 {
        finish_ipv4(&agents, &FIVE, w0, k, &q(k), &[]);
        round(&c, w0, k).await;
    }
    // A red tail after the unreachable firing must not change the Alert's
    // firing severity used to accept its resolution.
    finish_ipv4(&agents, &FIVE, w0, 3, &q(3), &[]);
    round(&c, w0, 3).await;
    let fine = |_: &str, _: &str| Q::Fine;
    for k in 4..6 {
        finish_ipv4(&agents, &FIVE, w0, k, &fine, &[]);
        round(&c, w0, k).await;
    }
    let events = hooks.events("ops");
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0].1, "firing");
    assert_eq!(events[1].1, "resolved");
    assert_eq!(events[1].2.as_deref(), Some("recovered"));
}

/// A pending/cancelled repeat row must not prevent the RESOLVED of a firing
/// that was already delivered.
#[tokio::test]
async fn delivered_firing_gets_resolved_after_a_pending_repeat_is_cancelled() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &FIVE, w0, 1, |c, _| {
        c.alerts.resolve_after_windows = 1;
        c.alerts.webhooks[0].repeat_every = Some("2m".into());
    })
    .await;
    let red = |s: &str, d: &str| {
        if (s, d) == ("ams", "fra") {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 0..3 {
        finish_ipv4(&agents, &FIVE, w0, k, &red, &[]);
        round(&c, w0, k).await;
    }
    let id = format!("ipv4/tcp/pair:ams>fra@{}", at(w0, 0));
    assert_eq!(hooks.events("ops").len(), 1);

    // Make the repeat due while the endpoint fails so it stays pending.
    hooks.answer_with("ops", Some(500));
    for k in 3..5 {
        finish_ipv4(&agents, &FIVE, w0, k, &red, &[]);
        round(&c, w0, k).await;
    }
    // The alert recovers; the stale repeat is cancelled and the RESOLVED of
    // the delivered FIRING is not.
    hooks.answer_with("ops", None);
    let fine = |_: &str, _: &str| Q::Fine;
    finish_ipv4(&agents, &FIVE, w0, 5, &fine, &[]);
    round(&c, w0, 5).await;
    let events = hooks.events("ops");
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0].0, id);
    assert_eq!(events[1].0, id);
    assert_eq!(events[1].1, "resolved");
    assert_eq!(c.get_json("/api/alerts").await["webhooks"][0]["queued"], 0);
}

/// A pending/cancelled escalation row must not prevent the RESOLVED of a
/// Metro incident whose original FIRING was delivered.
#[tokio::test]
async fn delivered_incident_gets_resolved_after_a_pending_escalation_is_cancelled() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 10, |c, _| {
        c.alerts.resolve_after_windows = 1;
    })
    .await;
    let q = |sev: Q| {
        move |s: &str, d: &str, f: Family| -> Q {
            if f == Family::Ipv4 && s == "del" && (1..=10).any(|i| d == format!("p{i:02}")) {
                sev
            } else {
                Q::Fine
            }
        }
    };
    for k in 0..3 {
        finish_families(&agents, &LARGE, w0, k, &q(Q::Red));
        round(&c, w0, k).await;
    }
    let incident = format!("metro:del@{}", at(w0, 0));
    assert_eq!(ids(&hooks, "ops"), vec![incident.clone()]);

    hooks.answer_with("ops", Some(500));
    finish_families(&agents, &LARGE, w0, 3, &q(Q::Unreachable));
    round(&c, w0, 3).await;
    assert_eq!(
        hooks.json("ops").len(),
        1,
        "escalation is pending, not sent"
    );

    hooks.answer_with("ops", None);
    finish_families(&agents, &LARGE, w0, 4, &q(Q::Fine));
    round(&c, w0, 4).await;
    let events = hooks.events("ops");
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0].0, incident);
    assert_eq!(events[0].1, "firing");
    assert_eq!(events[1].0, incident);
    assert_eq!(events[1].1, "resolved");
    assert_eq!(events[1].2.as_deref(), Some("recovered"));
}

/// A Mesh collapsing to widespread holds the open Metro incident instead of
/// reporting it recovered while every Pair is still bad.
#[tokio::test]
async fn incident_is_held_when_the_mesh_collapses_to_widespread() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &FIVE, w0, 2, |c, _| {
        c.alerts.resolve_after_windows = 3;
    })
    .await;
    let partial = |s: &str, d: &str| {
        if s == "ams" && (d == "fra" || d == "sjc") {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 0..3 {
        finish_ipv4(&agents, &FIVE, w0, k, &partial, &[]);
        round(&c, w0, k).await;
    }
    let incident = format!("metro:ams@{}", at(w0, 0));
    assert_eq!(ids(&hooks, "ops"), vec![incident.clone()]);

    let all_red = |_: &str, _: &str| Q::Red;
    for k in 3..8 {
        finish_ipv4(&agents, &FIVE, w0, k, &all_red, &[]);
        round(&c, w0, k).await;
    }
    let json = hooks.json("ops");
    assert!(
        json.iter().any(|m| {
            m["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("ipv4/tcp/widespread@"))
                && m["status"] == "firing"
        }),
        "widespread fires: {json:#?}"
    );
    assert!(
        json.iter()
            .all(|m| !(m["id"] == incident && m["status"] == "resolved")),
        "the ams incident must not resolve as recovered: {json:#?}"
    );
    assert!(
        incident_ids(&c.get_json("/api/alerts").await).contains(&incident),
        "incident stays open while widespread covers ams"
    );
}

/// A lost Probe at the incident's Metro holds it open instead of resolving
/// it as recovered.
#[tokio::test]
async fn incident_is_held_when_its_metro_probe_is_lost() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &FIVE, w0, 2, |c, _| {
        c.alerts.resolve_after_windows = 3;
    })
    .await;
    let partial = |s: &str, d: &str| {
        if s == "ams" && (d == "fra" || d == "sjc") {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 0..3 {
        finish_ipv4(&agents, &FIVE, w0, k, &partial, &[]);
        round(&c, w0, k).await;
    }
    let incident = format!("metro:ams@{}", at(w0, 0));
    assert_eq!(ids(&hooks, "ops"), vec![incident.clone()]);

    let fine = |_: &str, _: &str| Q::Fine;
    for k in 3..8 {
        finish_ipv4(&agents, &FIVE, w0, k, &fine, &["ams"]);
        round(&c, w0, k).await;
    }
    let json = hooks.json("ops");
    assert!(
        json.iter().any(|m| {
            m["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("lost:ams@"))
                && m["status"] == "firing"
        }),
        "lost:ams fires: {json:#?}"
    );
    assert!(
        json.iter()
            .all(|m| !(m["id"] == incident && m["status"] == "resolved")),
        "the ams incident must not resolve as recovered: {json:#?}"
    );
}

/// When 1..N-1 paths remain, the incident resolves with a truthful
/// `below N` reason and lists the remaining paths instead of saying
/// "recovered".
#[tokio::test]
async fn incident_below_n_resolves_with_truthful_reason_and_still_impaired_paths() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &FIVE, w0, 3, |c, _| {
        c.alerts.resolve_after_windows = 2;
    })
    .await;
    let three = |s: &str, d: &str| {
        if s == "ams" && (d == "fra" || d == "sjc" || d == "nrt") {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 0..3 {
        finish_ipv4(&agents, &FIVE, w0, k, &three, &[]);
        round(&c, w0, k).await;
    }
    let two = |s: &str, d: &str| {
        if s == "ams" && (d == "fra" || d == "sjc") {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 3..5 {
        finish_ipv4(&agents, &FIVE, w0, k, &two, &[]);
        round(&c, w0, k).await;
    }
    let json = hooks.json("ops");
    let firing = json
        .iter()
        .find(|m| m["status"] == "firing")
        .unwrap_or_else(|| panic!("firing incident: {json:#?}"));
    let resolved = json
        .iter()
        .find(|m| m["status"] == "resolved")
        .unwrap_or_else(|| panic!("resolved incident: {json:#?}"));
    // Grafana IRM's default templates correlate by groupKey and auto-resolve
    // when status is resolved. Both notifications must name one occurrence.
    assert_eq!(firing["groupKey"], firing["id"]);
    assert_eq!(resolved["groupKey"], firing["groupKey"]);
    assert_eq!(resolved["resolution"], "below N: 2 paths still impaired");
    assert_eq!(
        resolved["incident"]["still_impaired"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(
        resolved["incident"].get("still_more_paths").is_none(),
        "zero is omitted: {resolved:#?}"
    );
}

/// A fading incident below N must not seed ownership of its last path and
/// keep another Metro below the exact N boundary.
#[tokio::test]
async fn fading_incident_does_not_hold_another_metro_below_n() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 10, |_, _| {}).await;

    // del has 10 paths -> incident del.
    let del_ten = |s: &str, d: &str| {
        if s == "del" && (1..=10).any(|i| d == format!("p{i:02}")) {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 0..3 {
        finish_ipv4(&agents, &LARGE, w0, k, &del_ten, &[]);
        round(&c, w0, k).await;
    }
    let del = format!("metro:del@{}", at(w0, 0));
    assert_eq!(ids(&hooks, "ops"), vec![del.clone()]);

    // del is down to just del-p01; p01 has exactly 10 paths (that shared
    // path plus p01-p02..p01-p10).
    let p01_ten = |s: &str, d: &str| {
        if (s == "del" && d == "p01") || (s == "p01" && (2..=10).any(|i| d == format!("p{i:02}"))) {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 3..6 {
        finish_ipv4(&agents, &LARGE, w0, k, &p01_ten, &[]);
        round(&c, w0, k).await;
    }
    let p01 = format!("metro:p01@{}", at(w0, 3));
    let got = ids(&hooks, "ops");
    assert!(got.contains(&p01), "p01 boundary incident opens: {got:?}");
    let p01_msg = hooks
        .json("ops")
        .into_iter()
        .find(|m| m["id"] == p01)
        .unwrap_or_else(|| panic!("no p01 incident in {got:?}"));
    assert_eq!(p01_msg["incident"]["metro"], "p01");
    assert_eq!(p01_msg["incident"]["impaired_paths"], 10);
}

/// Worst paths rank by per-path severity (Unreachable before Red), not by
/// the whole sick-Probe Alert's severity copied to every path.
#[tokio::test]
async fn worst_paths_put_an_unreachable_path_before_red_paths_of_a_sick_probe() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let six: [&str; 6] = ["ams", "zzz", "bbb", "ccc", "ddd", "eee"];
    let c = primary(&agents, &hooks, &six, w0, 5, |_, _| {}).await;
    let q = |s: &str, d: &str| {
        if s == "ams" {
            if d == "zzz" {
                Q::Unreachable
            } else if ["bbb", "ccc", "ddd", "eee"].contains(&d) {
                Q::Red
            } else {
                Q::Fine
            }
        } else {
            Q::Fine
        }
    };
    for k in 0..3 {
        finish_ipv4(&agents, &six, w0, k, &q, &[]);
        round(&c, w0, k).await;
    }
    let m = &hooks.json("ops")[0];
    assert_eq!(
        m["incident"]["worst_paths"],
        serde_json::json!(["ams-zzz", "ams-bbb", "ams-ccc"]),
        "{m:#?}"
    );
    assert_eq!(m["incident"]["more_paths"], 2);
}

/// A silenced incident's title, paths and severity stay frozen while held;
/// a peer's sick-Probe Alert raising severity during the Silence must still
/// escalate once after the lift.
#[tokio::test]
async fn silenced_incident_keeps_state_and_escalates_from_its_pre_silence_severity() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 5, |_, _| {}).await;
    let role = c.controller.primary_role().unwrap();
    let q = |k: i64| {
        move |s: &str, d: &str| {
            if k <= 2 {
                if s == "del" && ["p01", "p02", "p03", "p04", "p05"].contains(&d) {
                    Q::Red
                } else {
                    Q::Fine
                }
            } else if [
                ("del", "p01"),
                ("p01", "del"),
                ("p01", "p02"),
                ("p02", "p01"),
                ("p01", "p03"),
                ("p03", "p01"),
                ("p01", "p04"),
                ("p04", "p01"),
                ("del", "p05"),
                ("del", "p06"),
                ("del", "p07"),
                ("del", "p08"),
            ]
            .contains(&(s, d))
            {
                Q::Unreachable
            } else {
                Q::Fine
            }
        }
    };
    for k in 0..3 {
        finish_ipv4(&agents, &LARGE, w0, k, &q(k), &[]);
        round(&c, w0, k).await;
    }
    let incident = format!("metro:del@{}", at(w0, 0));
    assert_eq!(ids(&hooks, "ops"), vec![incident.clone()]);
    let before = c.get_json("/api/alerts").await;
    let title_before = before["incidents"][0]["title"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(title_before, "del: 5 of 11 paths impaired (IPv4)");

    c.controller
        .silence(&role, "del", 24 * 3600, "work")
        .await
        .unwrap();
    for k in 3..6 {
        finish_ipv4(&agents, &LARGE, w0, k, &q(k), &[]);
        round(&c, w0, k).await;
    }
    let during = c.get_json("/api/alerts").await;
    assert_eq!(during["incidents"][0]["title"], title_before);
    assert_eq!(ids(&hooks, "ops"), vec![incident.clone()]);
    // p01's Alert has 4 paths (< N = 5), so it does not open its own
    // incident during the Silence.
    assert_eq!(
        during["incidents"].as_array().unwrap().len(),
        1,
        "{during:#?}"
    );

    c.controller
        .lift_manual_silence(&role, "del")
        .await
        .unwrap();
    for k in [6, 7] {
        finish_ipv4(&agents, &LARGE, w0, k, &q(k), &[]);
        round(&c, w0, k).await;
    }
    let json = hooks.json("ops");
    let escalation = json.iter().find(|m| m["escalation"] == true);
    assert!(
        escalation.is_some(),
        "escalation after lift from pre-silence Red severity: {json:#?}"
    );
    assert_eq!(escalation.unwrap()["id"], incident);
    assert_eq!(escalation.unwrap()["severity"], "unreachable");
}

/// A silenced peer is excluded per path when a sick-Probe Alert is
/// expanded: four red paths plus an unreachable path to the silenced peer
/// still count only four and must not open an incident at N = 5.
#[tokio::test]
async fn silenced_peer_paths_do_not_count_through_a_sick_probe_alert() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 5, |_, _| {}).await;
    let role = c.controller.primary_role().unwrap();
    c.controller
        .silence(&role, "p01", 24 * 3600, "planned work")
        .await
        .unwrap();
    let q = |s: &str, d: &str| {
        let peer = if s == "del" {
            Some(d)
        } else if d == "del" {
            Some(s)
        } else {
            None
        };
        match peer {
            Some("p01") => Q::Unreachable,
            Some(p) if ["p02", "p03", "p04", "p05"].contains(&p) => Q::Red,
            _ => Q::Fine,
        }
    };
    for k in 0..3 {
        finish_ipv4(&agents, &LARGE, w0, k, &q, &[]);
        round(&c, w0, k).await;
    }
    let api = c.get_json("/api/alerts").await;
    assert_eq!(
        ids(&hooks, "ops"),
        Vec::<String>::new(),
        "only the four unsilenced paths count"
    );
    assert!(incident_ids(&api).is_empty(), "{api:#?}");
    let open = open_ids(&api);
    assert_eq!(open.len(), 1, "{open:?}");
    assert!(
        open[0].starts_with("ipv4/tcp/probe:del@"),
        "del is grouped as a sick Probe: {open:?}"
    );
}

/// A silenced peer going down must not escalate an open red incident, and
/// must leave its single escalation available for a later genuine failure.
#[tokio::test]
async fn silenced_peer_going_down_does_not_escalate_an_open_red_incident() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 5, |c, h| {
        let mut crit = h.webhook("crit", WebhookFormat::Json);
        crit.min_severity = AlertSeverity::Unreachable;
        crit.kinds = vec![pingmesh_controller::alerts::AlertKind::Network];
        c.alerts.webhooks.push(crit);
    })
    .await;
    let role = c.controller.primary_role().unwrap();
    let q = |unreachable: &str| {
        let unreachable = unreachable.to_string();
        move |s: &str, d: &str| {
            let peer = if s == "del" {
                Some(d)
            } else if d == "del" {
                Some(s)
            } else {
                None
            };
            match peer {
                Some(p) if p == unreachable => Q::Unreachable,
                Some("p01" | "p02" | "p03" | "p04" | "p05" | "p06") => Q::Red,
                _ => Q::Fine,
            }
        }
    };
    let red = q("none");
    for k in 0..3 {
        finish_ipv4(&agents, &LARGE, w0, k, &red, &[]);
        round(&c, w0, k).await;
    }
    let incident = format!("metro:del@{}", at(w0, 0));
    assert_eq!(ids(&hooks, "ops"), vec![incident.clone()]);
    assert!(ids(&hooks, "crit").is_empty());

    c.controller
        .silence(&role, "p01", 24 * 3600, "rebuild")
        .await
        .unwrap();
    let p01_down = q("p01");
    for k in 3..6 {
        finish_ipv4(&agents, &LARGE, w0, k, &p01_down, &[]);
        round(&c, w0, k).await;
    }
    assert_eq!(
        ids(&hooks, "ops"),
        vec![incident.clone()],
        "no escalation while p01 is silenced"
    );
    assert!(
        ids(&hooks, "crit").is_empty(),
        "silenced p01 must not page the unreachable-only webhook"
    );

    // A non-silenced peer becoming unreachable is a genuine worsening and
    // still escalates once to both webhooks.
    let p02_down = q("p02");
    finish_ipv4(&agents, &LARGE, w0, 6, &p02_down, &[]);
    round(&c, w0, 6).await;
    let ops = hooks.json("ops");
    assert_eq!(ops.len(), 2, "{ops:#?}");
    assert_eq!(ops[1]["id"], incident);
    assert_eq!(ops[1]["severity"], "unreachable");
    assert_eq!(ops[1]["escalation"], true);
    let crit = hooks.json("crit");
    assert_eq!(crit.len(), 1, "{crit:#?}");
    assert_eq!(crit[0]["id"], incident);
    assert_eq!(crit[0]["severity"], "unreachable");
    assert_eq!(crit[0]["escalation"], true);
}

/// A resolved incident's still-impaired list applies the same per-path
/// Silence filter, so planned work is not reported as still impaired.
#[tokio::test]
async fn resolved_still_impaired_excludes_silenced_paths() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 5, |c, _| {
        c.alerts.resolve_after_windows = 1;
    })
    .await;
    let role = c.controller.primary_role().unwrap();
    let q = |p01_unreachable: bool| {
        move |s: &str, d: &str| {
            let peer = if s == "del" {
                Some(d)
            } else if d == "del" {
                Some(s)
            } else {
                None
            };
            match peer {
                Some("p01") if p01_unreachable => Q::Unreachable,
                Some("p01" | "p02" | "p03" | "p04" | "p05") => Q::Red,
                _ => Q::Fine,
            }
        }
    };
    for k in 0..3 {
        finish_ipv4(&agents, &LARGE, w0, k, &q(false), &[]);
        round(&c, w0, k).await;
    }
    let incident = format!("metro:del@{}", at(w0, 0));
    assert_eq!(ids(&hooks, "ops"), vec![incident.clone()]);

    c.controller
        .silence(&role, "p01", 24 * 3600, "planned work")
        .await
        .unwrap();
    finish_ipv4(&agents, &LARGE, w0, 3, &q(true), &[]);
    round(&c, w0, 3).await;
    let json = hooks.json("ops");
    let resolved = json
        .iter()
        .find(|m| m["status"] == "resolved")
        .unwrap_or_else(|| panic!("resolved incident: {json:#?}"));
    assert_eq!(resolved["resolution"], "below N: 4 paths still impaired");
    let still = resolved["incident"]["still_impaired"].as_array().unwrap();
    assert_eq!(still.len(), 3, "bounded list: {resolved:#?}");
    assert_eq!(resolved["incident"]["still_more_paths"], 1);
    assert!(
        still.iter().all(|p| p.as_str() != Some("del-p01")),
        "{still:#?}"
    );
}

/// Builds only IPv4 TCP Windows, with optional CPU steal per Probe.
fn finish_ipv4_steal(
    agents: &FakeAgents,
    probes: &[&str],
    w0: i64,
    k: i64,
    quality: &dyn Fn(&str, &str) -> Q,
    steal: &[(&str, f64)],
) {
    for src in probes {
        let pairs = probes
            .iter()
            .filter(|d| *d != src)
            .map(|d| pair(d, quality(src, d)))
            .collect();
        let mut win = window(src, at(w0, k), pairs);
        if let Some((_, pct)) = steal.iter().find(|(m, _)| m == src) {
            win = with_steal(win, *pct);
        }
        agents.finish(win);
    }
}

/// A Host-suspect Alert about a peer sharing a path must not tell the
/// operator to check the incident Metro's host; the Check line names the
/// mixed failing directions instead.
#[tokio::test]
async fn peer_host_suspect_alert_does_not_blame_the_incident_metro() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &FIVE, w0, 2, |_, _| {}).await;
    let q = |s: &str, d: &str| {
        if (s, d) == ("ams", "sjc") || (s, d) == ("fra", "ams") {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 0..3 {
        finish_ipv4_steal(&agents, &FIVE, w0, k, &q, &[("fra", 35.0)]);
        round(&c, w0, k).await;
    }
    let m = &hooks.json("ops")[0];
    assert_eq!(m["incident"]["metro"], "ams");
    assert_eq!(m["incident"]["impaired_paths"], 2);
    let check = m["incident"]["check"].as_str().unwrap_or("");
    assert!(
        !check.contains("ams's host"),
        "peer Host-suspect must not blame ams: {m:#?}"
    );
    assert!(check.contains("mixed directions"), "{m:#?}");
}

/// A sick Probe that is also Host-suspect carries the Host-suspect fact
/// through to the incident Check line (kind `probe` no longer hides it).
#[tokio::test]
async fn host_suspect_fact_reaches_the_incident_check_line() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &FIVE, w0, 3, |_, _| {}).await;
    let q = |s: &str, d: &str| {
        if s == "ams" && (d == "fra" || d == "sjc" || d == "nrt") {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 0..3 {
        finish_ipv4_steal(&agents, &FIVE, w0, k, &q, &[("ams", 35.0)]);
        round(&c, w0, k).await;
    }
    let m = &hooks.json("ops")[0];
    let check = m["incident"]["check"].as_str().unwrap_or("");
    assert!(
        check.contains("Check ams's host first (Host-suspect)"),
        "{m:#?}"
    );
}

// ---------------------------------------------------------------- issue #64

fn del_paths(n: usize) -> impl Fn(&str, &str) -> bool {
    move |s, d| {
        let peer = if s == "del" { d } else { s };
        (s == "del" || d == "del")
            && peer
                .strip_prefix('p')
                .and_then(|p| p.parse::<usize>().ok())
                .is_some_and(|i| i <= n)
    }
}

/// N paths red at once are their own confirmation: the message leaves with the
/// first red Window, not after each path has been red for three.
#[tokio::test]
async fn n_paths_red_in_one_window_open_the_incident_at_once_and_trace_the_worst() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 10, |_, _| {}).await;
    let bad = del_paths(10);
    let q = |k: i64| {
        let bad = &bad;
        move |s: &str, d: &str| {
            if k >= 1 && bad(s, d) { Q::Red } else { Q::Fine }
        }
    };
    finish_ipv4(&agents, &LARGE, w0, 0, &q(0), &[]);
    round(&c, w0, 0).await;
    assert!(ids(&hooks, "ops").is_empty());
    finish_ipv4(&agents, &LARGE, w0, 1, &q(1), &[]);
    round(&c, w0, 1).await;
    let incident = format!("metro:del@{}", at(w0, 1));
    assert_eq!(ids(&hooks, "ops"), std::slice::from_ref(&incident));
    let m = &hooks.json("ops")[0];
    assert_eq!(m["incident"]["protocols"], serde_json::json!(["tcp"]));
    assert!(m["incident"].get("low_loss_paths").is_none(), "{m:#}");
    let api = c.get_json("/api/alerts").await;
    assert!(open_ids(&api).is_empty(), "individual Alerts still wait");

    let role = c.controller.primary_role().unwrap();
    assert!(c.controller.run_trace_jobs(&role).await > 0);
    assert!(c.transport.trace_calls().iter().any(|t| t.source == "del"));

    // It goes on, individual Alerts open underneath, and nothing more is sent.
    for k in 2..6 {
        finish_ipv4(&agents, &LARGE, w0, k, &q(k), &[]);
        round(&c, w0, k).await;
    }
    assert_eq!(ids(&hooks, "ops"), [incident]);
}

/// At a small threshold a couple of noisy Pairs could reach N by chance, so
/// each path still has to last.
#[tokio::test]
async fn a_small_threshold_still_waits_for_three_red_windows() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 4, |_, _| {}).await;
    let bad = del_paths(4);
    let q = |s: &str, d: &str| if bad(s, d) { Q::Red } else { Q::Fine };
    for k in 0..3 {
        assert!(ids(&hooks, "ops").is_empty(), "Window {k}");
        finish_ipv4(&agents, &LARGE, w0, k, &q, &[]);
        round(&c, w0, k).await;
    }
    assert_eq!(ids(&hooks, "ops").len(), 1);
}

/// Low loss spread over many paths: every Pair loses 1 Ping of 60 a Window,
/// too little for any Pair to be judged red yet, but each path loses 1.7%
/// over both directions and Meshes.
#[tokio::test]
async fn low_loss_over_many_paths_opens_an_incident_that_says_so() {
    let run = |incident_loss_windows: u32| async move {
        let hooks = WebhookReceiver::start().await;
        let w0 = recent_window_start();
        let agents = FakeAgents::default();
        let c = primary(&agents, &hooks, &LARGE, w0, 10, |c, h| {
            c.thresholds = Default::default();
            c.alerts.incident_loss_windows = incident_loss_windows;
            let chat = h.webhook("chat", WebhookFormat::Slack);
            c.alerts.webhooks.push(chat);
        })
        .await;
        let bad = del_paths(10);
        for k in 0..3 {
            let q = |s: &str, d: &str, _: Family| if bad(s, d) { Q::Yellow } else { Q::Fine };
            finish_families(&agents, &LARGE, w0, k, &q);
            round(&c, w0, k).await;
        }
        let m = c.get_json("/api/matrix?family=ipv4&protocol=tcp").await;
        assert!(
            !m.to_string().contains("\"level\":\"red\""),
            "no Pair is red"
        );
        (hooks.json("ops"), hooks.json("chat"))
    };
    let (json, chat) = run(3).await;
    assert_eq!(json.len(), 1, "{json:#?}");
    assert_eq!(json[0]["title"], "del: 10 of 11 paths impaired (IPv4+IPv6)");
    assert_eq!(json[0]["incident"]["low_loss_paths"], 10);
    let text = chat[0]["text"].as_str().unwrap();
    assert!(
        text.contains("10 of these paths may not look red on the Matrix"),
        "{text}"
    );
    assert!(text.contains("Seen in: TCP"), "{text}");
    let (json, _) = run(0).await;
    assert!(json.is_empty(), "0 counts red paths only: {json:#?}");
}

/// The same paths failing in TCP and STAMP are one incident naming both, and
/// a fault only STAMP sees opens one too.
#[tokio::test]
async fn stamp_joins_the_metro_incident_and_can_open_one_alone() {
    for (tcp_red, protocols) in [
        (true, serde_json::json!(["tcp", "stamp"])),
        (false, serde_json::json!(["stamp"])),
    ] {
        let hooks = WebhookReceiver::start().await;
        let w0 = recent_window_start();
        let agents = FakeAgents::default();
        let c = primary(&agents, &hooks, &LARGE, w0, 10, |_, _| {}).await;
        let bad = del_paths(10);
        for k in 0..4 {
            for src in LARGE {
                let mut pairs = Vec::new();
                for dst in LARGE.iter().filter(|d| **d != src) {
                    let red = bad(src, dst);
                    let q = |red: bool| if red { Q::Red } else { Q::Fine };
                    pairs.push(pair(dst, q(red && tcp_red)));
                    pairs.push(pair(dst, q(red)).with(Family::Ipv4, Protocol::Stamp));
                }
                agents.finish(window(src, at(w0, k), pairs));
            }
            round(&c, w0, k).await;
        }
        let json = hooks.json("ops");
        assert_eq!(json.len(), 1, "{json:#?}");
        assert_eq!(json[0]["incident"]["impaired_paths"], 10);
        assert_eq!(json[0]["incident"]["protocols"], protocols);
    }
}

/// With N = 1 the same Pair failing in TCP and STAMP is one message. If TCP
/// recovers and STAMP does not, STAMP's Alert speaks up.
#[tokio::test]
async fn one_pair_failing_in_tcp_and_stamp_is_one_message_until_tcp_recovers() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &FIVE, w0, 1, |c, _| {
        c.alerts.resolve_after_windows = 2;
    })
    .await;
    for k in 0..9 {
        for src in FIVE {
            let mut pairs = Vec::new();
            for dst in FIVE.iter().filter(|d| **d != src) {
                let bad = (src, *dst) == ("ams", "fra");
                let q = |red: bool| if red { Q::Red } else { Q::Fine };
                pairs.push(pair(dst, q(bad && k < 4)));
                pairs.push(pair(dst, q(bad && k < 7)).with(Family::Ipv4, Protocol::Stamp));
            }
            agents.finish(window(src, at(w0, k), pairs));
        }
        round(&c, w0, k).await;
        if k == 3 {
            assert_eq!(ids(&hooks, "ops"), [format!("ipv4/tcp/pair:ams>fra@{w0}")]);
            assert_eq!(open_ids(&c.get_json("/api/alerts").await).len(), 2);
        }
    }
    let got: Vec<_> = hooks
        .events("ops")
        .into_iter()
        .map(|e| (e.0.split('/').nth(1).unwrap().to_string(), e.1))
        .collect();
    let want = [
        ("tcp", "firing"),
        ("stamp", "firing"),
        ("tcp", "resolved"),
        ("stamp", "resolved"),
    ];
    let mut sorted = got.clone();
    sorted.sort();
    let mut want: Vec<_> = want
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
    want.sort();
    assert_eq!(sorted, want, "{got:?}");
}

/// A FIRING the webhook refused is not sent once the paths have recovered.
#[tokio::test]
async fn a_delayed_incident_firing_is_not_sent_after_the_paths_recovered() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 10, |c, _| {
        c.alerts.resolve_after_windows = 3;
    })
    .await;
    let bad = del_paths(10);
    let q = |k: i64| {
        let bad = &bad;
        move |s: &str, d: &str| if k < 2 && bad(s, d) { Q::Red } else { Q::Fine }
    };
    hooks.answer_with("ops", Some(500));
    for k in 0..2 {
        finish_ipv4(&agents, &LARGE, w0, k, &q(k), &[]);
        round(&c, w0, k).await;
    }
    assert!(hooks.attempts("ops") >= 1);
    hooks.answer_with("ops", None);
    for k in 2..7 {
        finish_ipv4(&agents, &LARGE, w0, k, &q(k), &[]);
        round(&c, w0, k).await;
    }
    assert_eq!(
        hooks.events("ops"),
        [],
        "neither a stale FIRING nor its RESOLVED"
    );
    assert_eq!(c.get_json("/api/alerts").await["webhooks"][0]["queued"], 0);
}

// ---------------------------------------------------------------- issue #68

const SIX: [&str; 6] = ["del", "p01", "p02", "p03", "p04", "p05"];

fn del_n(n: usize) -> impl Fn(&str, &str) -> bool {
    move |s, d| {
        let peer = if s == "del" { d } else { s };
        (s == "del" || d == "del")
            && peer
                .strip_prefix('p')
                .and_then(|p| p.parse::<usize>().ok())
                .is_some_and(|i| i <= n)
    }
}

/// T1: the incident starts at the onset of this occurrence (when N paths
/// were impaired), not at the oldest lingering member path's Alert start.
#[tokio::test]
async fn incident_start_is_onset_not_oldest_path() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 10, |c, h| {
        c.alerts.resolve_after_windows = 1;
        let chat = h.webhook("chat", WebhookFormat::Slack);
        c.alerts.webhooks.push(chat);
    })
    .await;
    let bad = |k: i64, s: &str, d: &str| {
        if k > 30 {
            return false;
        }
        if k < 30 {
            s == "del" && d == "p01"
        } else {
            s == "del" && (1..=10).any(|i| d == format!("p{i:02}"))
        }
    };
    // Seed the persistent path red for 30 Windows, then evaluate Window 29
    // (an old open Pair Alert now carries a 30-Window-old start).
    for k in 0..30 {
        finish_ipv4(&agents, &LARGE, w0, k, &|s, d| {
            if bad(k, s, d) { Q::Red } else { Q::Fine }
        }, &[]);
    }
    c.clock.set(shown_from(at(w0, 29)));
    c.collect().await;
    assert!(ids(&hooks, "ops").is_empty(), "below N before k=30");

    for k in 30..=32 {
        finish_ipv4(&agents, &LARGE, w0, k, &|s, d| {
            if bad(k, s, d) { Q::Red } else { Q::Fine }
        }, &[]);
        round(&c, w0, k).await;
    }
    let expected_start = at(w0, 30);
    let expected_id = format!("metro:del@{expected_start}");
    let ops = hooks.json("ops");
    let firing = ops
        .iter()
        .find(|m| {
            m["status"] == "firing"
                && m["id"].as_str().is_some_and(|id| id.starts_with("metro:del@"))
        })
        .unwrap_or_else(|| panic!("no incident firing: {ops:#?}"));
    assert_eq!(firing["id"], expected_id, "{firing:#?}");
    assert_eq!(firing["started_at"], expected_start, "{firing:#?}");
    let resolved = ops
        .iter()
        .find(|m| m["status"] == "resolved" && m["id"].as_str().is_some_and(|id| id.starts_with("metro:del@")))
        .unwrap_or_else(|| panic!("no incident resolution: {ops:#?}"));
    assert_eq!(resolved["id"], expected_id, "{resolved:#?}");
    let started = resolved["started_at"].as_i64().unwrap();
    let resolved_at = resolved["resolved_at"].as_i64().unwrap();
    assert_eq!(started, expected_start);
    assert_eq!(
        resolved_at - started,
        2 * 60,
        "duration is from incident onset: {resolved:#?}"
    );
    let texts: Vec<String> = hooks
        .requests("chat")
        .into_iter()
        .map(|(_, body)| {
            serde_json::from_str::<Value>(&body).unwrap()["text"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert!(
        texts
            .iter()
            .any(|t| t.contains("RESOLVED") && t.contains("Duration: 2m")),
        "{texts:#?}"
    );
    assert!(
        texts.iter().all(|t| !t.contains("Duration: 32m")),
        "{texts:#?}"
    );
}

/// T2: two occurrences at one Metro get distinct ids/groupKeys, and within
/// each occurrence FIRING, escalation and RESOLVED share identity and use
/// that occurrence's own start.
#[tokio::test]
async fn separate_incidents_at_one_metro_get_distinct_ids_and_share_occurrence_key() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &SIX, w0, 5, |c, _| {
        c.alerts.resolve_after_windows = 1;
    })
    .await;
    let role = c.controller.primary_role().unwrap();
    let red = |s: &str, d: &str| {
        if s == "del" && (1..=5).any(|i| d == format!("p{i:02}")) {
            Q::Red
        } else {
            Q::Fine
        }
    };
    let p01_only = |s: &str, d: &str| {
        if s == "del" && d == "p01" { Q::Red } else { Q::Fine }
    };
    let fine = |_: &str, _: &str| Q::Fine;

    // Occurrence 1: five red paths at del from Window 0.
    for k in 0..3 {
        finish_ipv4(&agents, &SIX, w0, k, &red, &[]);
        round(&c, w0, k).await;
    }
    let id1 = format!("metro:del@{}", at(w0, 0));
    assert_eq!(ids(&hooks, "ops"), vec![id1.clone()]);

    // Silence the four peers so only del-p01 remains attributed: below N,
    // resolves while the persistent path stays red.
    for p in ["p02", "p03", "p04", "p05"] {
        c.controller
            .silence(&role, p, 24 * 3600, "work")
            .await
            .unwrap();
    }
    for k in 3..5 {
        finish_ipv4(&agents, &SIX, w0, k, &p01_only, &[]);
        round(&c, w0, k).await;
    }
    // Lift: Window 5 is still covered by the lift; Window 6 is the first
    // unsilenced Window, with four newly red paths plus the persistent one.
    for p in ["p02", "p03", "p04", "p05"] {
        c.controller.lift_manual_silence(&role, p).await.unwrap();
    }
    finish_ipv4(&agents, &SIX, w0, 5, &p01_only, &[]);
    round(&c, w0, 5).await;
    finish_ipv4(&agents, &SIX, w0, 6, &red, &[]);
    round(&c, w0, 6).await;
    // Make one path Unreachable: exactly one escalation, same occurrence.
    let escalate = |s: &str, d: &str| {
        if s == "del" && d == "p02" {
            Q::Unreachable
        } else if s == "del" && (1..=5).any(|i| d == format!("p{i:02}")) {
            Q::Red
        } else {
            Q::Fine
        }
    };
    finish_ipv4(&agents, &SIX, w0, 7, &escalate, &[]);
    round(&c, w0, 7).await;
    finish_ipv4(&agents, &SIX, w0, 8, &fine, &[]);
    round(&c, w0, 8).await;

    let metro: Vec<Value> = hooks
        .json("ops")
        .into_iter()
        .filter(|m| {
            m["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("metro:del@"))
        })
        .collect();
    assert_eq!(metro.len(), 5, "{metro:#?}");
    let (f1, r1, f2, e2, r2) = (&metro[0], &metro[1], &metro[2], &metro[3], &metro[4]);
    assert_eq!(f1["status"], "firing");
    assert!(f1.get("escalation").is_none() || f1["escalation"] == false, "{f1:#?}");
    assert_eq!(f1["id"], id1);
    assert_eq!(r1["status"], "resolved");
    assert_eq!(r1["id"], f1["id"]);
    assert_eq!(r1["groupKey"], f1["groupKey"]);
    assert_eq!(
        r1["resolved_at"].as_i64().unwrap() - f1["started_at"].as_i64().unwrap(),
        4 * 60
    );

    assert_eq!(f2["status"], "firing");
    assert!(f2.get("escalation").is_none() || f2["escalation"] == false, "{f2:#?}");
    assert_ne!(f2["id"], f1["id"], "separate occurrences need distinct ids");
    assert_eq!(e2["status"], "firing");
    assert_eq!(e2["escalation"], true);
    assert_eq!(e2["id"], f2["id"]);
    assert_eq!(e2["groupKey"], f2["groupKey"]);
    assert_eq!(r2["status"], "resolved");
    assert_eq!(r2["id"], f2["id"]);
    assert_eq!(r2["groupKey"], f2["groupKey"]);
    assert_eq!(
        r2["resolved_at"].as_i64().unwrap() - f2["started_at"].as_i64().unwrap(),
        3 * 60,
        "occurrence 2 duration uses its own start: {r2:#?}"
    );
}

/// T3: a latency-only Metro incident names latency drift in JSON and Slack,
/// and a red Pair with yellow-band loss (1 of 60 = 1.67%) is classified
/// latency_drift, not loss_and_latency_drift.
#[tokio::test]
async fn latency_only_incident_names_latency_and_ignores_yellow_band_loss() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 10, |c, h| {
        let chat = h.webhook("chat", WebhookFormat::Slack);
        c.alerts.webhooks.push(chat);
    })
    .await;
    let bad = |s: &str, d: &str| {
        s == "del" && (1..=10).any(|i| d == format!("p{i:02}"))
    };
    let all = |src: &str, start: i64, current: bool| {
        let mut pairs = Vec::new();
        for dst in LARGE.iter().filter(|d| **d != src) {
            for (family, protocol) in [
                (Family::Ipv4, Protocol::Tcp),
                (Family::Ipv4, Protocol::Stamp),
                (Family::Ipv6, Protocol::Tcp),
                (Family::Ipv6, Protocol::Stamp),
            ] {
                let p = if !current {
                    answered(dst, &times(60, 20.0)).with(family, protocol)
                } else if bad(src, dst) {
                    if src == "del" && *dst == "p10" && family == Family::Ipv4 && protocol == Protocol::Tcp {
                        // 1 of 60 = 1.67%: over the 0.5% yellow limit, under
                        // the 2.0% red limit, and red from latency alone.
                        with_lost(answered(dst, &times(59, 60.0)), 1).with(family, protocol)
                    } else {
                        answered(dst, &times(60, 60.0)).with(family, protocol)
                    }
                } else {
                    answered(dst, &times(60, 20.0)).with(family, protocol)
                };
                pairs.push(p);
            }
        }
        window(src, start, pairs)
    };
    // Baseline history an hour ago, then a red-latency Window now.
    for src in LARGE {
        agents.finish(all(src, w0 - 3600, false));
        agents.finish(all(src, w0, true));
    }
    c.clock.set(shown_from(w0));
    c.collect().await;

    let problems = c.get_json("/api/problems?family=ipv4&protocol=tcp").await;
    let pair = problems["problems"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|p| p["pairs"].as_array().unwrap())
        .find(|q| q["source"] == "del" && q["destination"] == "p10")
        .unwrap_or_else(|| panic!("no del>p10 in {problems:#?}"));
    assert_eq!(
        pair["cause"], "latency_drift",
        "red latency with yellow-band loss is latency drift: {pair:#?}"
    );

    let ops = hooks.json("ops");
    assert_eq!(ops.len(), 1, "{ops:#?}");
    let m = &ops[0];
    assert_eq!(m["status"], "firing");
    assert_eq!(m["incident"]["metro"], "del");
    assert_eq!(m["incident"]["impaired_paths"], 10);
    assert_eq!(m["incident"]["latency_paths"], 10, "{m:#?}");
    assert!(
        m["incident"]["loss_paths"].as_u64().unwrap_or(0) == 0,
        "{m:#?}"
    );
    assert!(
        m["incident"]["unreachable_paths"].as_u64().unwrap_or(0) == 0,
        "{m:#?}"
    );
    let chat = &hooks.requests("chat")[0].1;
    let text = serde_json::from_str::<Value>(chat).unwrap()["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        text.contains("Latency: all 10 paths are impaired by latency drift"),
        "{text}"
    );
    assert!(!text.contains("may not look red on the Matrix"), "{text}");
}

/// T4: mixed latency + unreachable uses the partial latency wording and
/// never says "all".
#[tokio::test]
async fn mixed_latency_and_unreachable_uses_partial_latency_wording() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 10, |c, h| {
        let chat = h.webhook("chat", WebhookFormat::Slack);
        c.alerts.webhooks.push(chat);
    })
    .await;
    let latency = |s: &str, d: &str| {
        s == "del" && (1..=6).any(|i| d == format!("p{i:02}"))
    };
    let unreachable = |s: &str, d: &str| {
        s == "del" && (7..=10).any(|i| d == format!("p{i:02}"))
    };
    for src in LARGE {
        let history = LARGE
            .iter()
            .filter(|d| **d != src)
            .map(|d| pair(d, Q::Fine))
            .collect();
        agents.finish(window(src, w0 - 3600, history));
        let pairs = LARGE
            .iter()
            .filter(|d| **d != src)
            .map(|d| {
                if latency(src, d) {
                    answered(d, &times(60, 60.0))
                } else if unreachable(src, d) {
                    unanswered(d, 60)
                } else {
                    pair(d, Q::Fine)
                }
            })
            .collect();
        agents.finish(window(src, w0, pairs));
    }
    c.clock.set(shown_from(w0));
    c.collect().await;

    let ops = hooks.json("ops");
    assert_eq!(ops.len(), 1, "{ops:#?}");
    let m = &ops[0];
    assert_eq!(m["incident"]["metro"], "del");
    assert_eq!(m["severity"], "unreachable", "{m:#?}");
    assert_eq!(m["incident"]["impaired_paths"], 10);
    assert_eq!(m["incident"]["latency_paths"], 6, "{m:#?}");
    assert_eq!(m["incident"]["unreachable_paths"], 4, "{m:#?}");
    assert!(
        m["incident"]["loss_paths"].as_u64().unwrap_or(0) == 0,
        "{m:#?}"
    );
    let chat = &hooks.requests("chat")[0].1;
    let text = serde_json::from_str::<Value>(chat).unwrap()["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        text.contains("Latency: 6 of 10 paths are impaired by latency drift"),
        "{text}"
    );
    assert!(!text.contains("Latency: all"), "{text}");
}

/// T3b: pooled loss is merged into paths that are already red from latency
/// alone, keeping their `loss_paths` count and avoiding an absolute "all
/// latency / no loss" Slack claim.
#[tokio::test]
async fn pooled_loss_merges_into_latency_red_paths_without_denying_loss() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 10, |c, h| {
        c.thresholds = Default::default();
        let chat = h.webhook("chat", WebhookFormat::Slack);
        c.alerts.webhooks.push(chat);
    })
    .await;
    let bad = |s: &str, d: &str| {
        (s == "del" && (1..=10).any(|i| d == format!("p{i:02}")))
            || (d == "del" && (1..=10).any(|i| s == format!("p{i:02}")))
    };
    let all = |src: &str, start: i64, current: bool| {
        let mut pairs = Vec::new();
        for dst in LARGE.iter().filter(|d| **d != src) {
            for (family, protocol) in [
                (Family::Ipv4, Protocol::Tcp),
                (Family::Ipv4, Protocol::Stamp),
                (Family::Ipv6, Protocol::Tcp),
                (Family::Ipv6, Protocol::Stamp),
            ] {
                let p = if !current {
                    answered(dst, &times(60, 20.0)).with(family, protocol)
                } else if bad(src, dst) {
                    // Latency-red, with 1 of 60 lost on every direction,
                    // family and protocol: under the red limit and under
                    // the 300-Ping span minimum Pair by Pair, but 8 of 480
                    // (1.67% > 1%) when the path's history is pooled.
                    with_lost(answered(dst, &times(59, 60.0)), 1).with(family, protocol)
                } else {
                    answered(dst, &times(60, 20.0)).with(family, protocol)
                };
                pairs.push(p);
            }
        }
        window(src, start, pairs)
    };
    for src in LARGE {
        agents.finish(all(src, w0 - 3600, false));
        agents.finish(all(src, w0, true));
    }
    c.clock.set(shown_from(w0));
    c.collect().await;

    let ops = hooks.json("ops");
    assert_eq!(ops.len(), 1, "{ops:#?}");
    let m = &ops[0];
    assert_eq!(m["incident"]["metro"], "del");
    assert_eq!(m["incident"]["impaired_paths"], 10, "{m:#?}");
    assert_eq!(m["incident"]["latency_paths"], 10, "{m:#?}");
    assert_eq!(
        m["incident"]["loss_paths"], 10,
        "pooled loss must be merged into latency-red paths: {m:#?}"
    );
    assert!(
        m["incident"].get("low_loss_paths").is_none(),
        "genuinely red paths are not low-loss-only: {m:#?}"
    );
    let chat = &hooks.requests("chat")[0].1;
    let text = serde_json::from_str::<Value>(chat).unwrap()["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        text.contains("Latency: 10 of 10 paths are impaired by latency drift"),
        "{text}"
    );
    assert!(!text.contains("Latency: all"), "{text}");
    assert!(!text.contains("no path is over the loss limit"), "{text}");
}

/// T5: lowering N to 1 records last_resolved_at; raising N again opens a
/// later occurrence whose start is never before that floor and id differs.
#[tokio::test]
async fn threshold_lowered_resolution_records_floor_and_reopen_gets_new_id() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &FIVE, w0, 2, |_, _| {}).await;
    let red = |s: &str, d: &str| {
        if (s, d) == ("ams", "fra") || (s, d) == ("ams", "sjc") {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 0..3 {
        finish_ipv4(&agents, &FIVE, w0, k, &red, &[]);
        round(&c, w0, k).await;
    }
    let id1 = format!("metro:ams@{}", at(w0, 0));
    let api = c.get_json("/api/alerts").await;
    assert_eq!(api["incidents"][0]["id"], id1);

    let (status, _, page) = c
        .post_form("/alerts/threshold", "min_firing_alerts_per_metro=1")
        .await;
    assert_eq!(status, 303, "{page}");
    finish_ipv4(&agents, &FIVE, w0, 3, &red, &[]);
    round(&c, w0, 3).await;
    let metro_events = |hooks: &WebhookReceiver| -> Vec<Value> {
        hooks
            .json("ops")
            .into_iter()
            .filter(|m| {
                m["id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("metro:ams@"))
            })
            .collect()
    };
    let first = metro_events(&hooks);
    let resolved = first
        .iter()
        .find(|m| m["status"] == "resolved")
        .unwrap_or_else(|| panic!("no incident resolution: {first:#?}"));
    assert_eq!(resolved["id"], id1);
    assert_eq!(resolved["resolution"], "threshold lowered to 1");
    let resolved_at = resolved["resolved_at"].as_i64().unwrap();
    assert_eq!(resolved_at, at(w0, 4));

    let rows = c.sql("SELECT state FROM alert_progress FINAL").await;
    let state: Value = serde_json::from_str(rows[0]["state"].as_str().unwrap()).unwrap();
    assert_eq!(
        state["last_resolved_at"]["ams"], resolved_at,
        "last_resolved_at is persisted: {state:#?}"
    );

    let (status, _, page) = c
        .post_form("/alerts/threshold", "min_firing_alerts_per_metro=2")
        .await;
    assert_eq!(status, 303, "{page}");
    finish_ipv4(&agents, &FIVE, w0, 4, &red, &[]);
    round(&c, w0, 4).await;
    let events = metro_events(&hooks);
    let firing2 = events
        .iter()
        .rev()
        .find(|m| m["status"] == "firing")
        .unwrap_or_else(|| panic!("no reopened incident: {events:#?}"));
    let started2 = firing2["started_at"].as_i64().unwrap();
    assert!(
        started2 >= resolved_at,
        "new start {started2} is before the previous resolution {resolved_at}: {firing2:#?}"
    );
    assert_ne!(firing2["id"], id1, "{firing2:#?}");
}

/// T6a: exactly 60 stored red Windows match the previous onset when N is
/// raised from 1 before the first evaluation. Both the breadth branch
/// (N=10) and the below-breadth branch (N=2, individual Alerts) must match
/// the old onset. Runs longer than 60 are capped (intentional change from
/// the old 24 h lookback; see ADR-0020), so no test here claims beyond it.
#[tokio::test]
async fn full_lookback_onset_is_preserved_when_threshold_raised_from_one() {
    // Sub-case 1: breadth shortcut, N=10, 60 stored red Windows.
    {
        let hooks = WebhookReceiver::start().await;
        let w0 = recent_window_start();
        let agents = FakeAgents::default();
        let seed = TestController::start_over_with(
            &LARGE,
            ManualClock::at(shown_from(at(w0, 59))),
            &agents,
            |c| {
                c.primary = false;
                c.alerts.min_firing_alerts_per_metro = 1;
            },
        )
        .await;
        let bad = del_n(10);
        for k in 0..60 {
            finish_ipv4(&agents, &LARGE, w0, k, &|s, d| {
                if bad(s, d) { Q::Red } else { Q::Fine }
            }, &[]);
        }
        seed.collect().await;
        let hook = hooks.webhook("ops", WebhookFormat::Json);
        let c = seed
            .restart_over_with(&agents, |c| {
                c.primary = true;
                c.alerts.min_firing_alerts_per_metro = 10;
                c.alerts.webhooks.push(hook);
            })
            .await;
        c.collect().await;
        let expected = at(w0, 0);
        let json = hooks.json("ops");
        assert_eq!(json.len(), 1, "N=10 breadth: {json:#?}");
        assert_eq!(json[0]["id"], format!("metro:del@{expected}"));
        assert_eq!(json[0]["started_at"], expected);
    }
    // Sub-case 2: below breadth, N=2 (raised from 1), 60 stored red Windows.
    {
        let hooks = WebhookReceiver::start().await;
        let w0 = recent_window_start();
        let agents = FakeAgents::default();
        let seed = TestController::start_over_with(
            &FIVE,
            ManualClock::at(shown_from(at(w0, 59))),
            &agents,
            |c| {
                c.primary = false;
                c.alerts.min_firing_alerts_per_metro = 1;
            },
        )
        .await;
        let red = |s: &str, d: &str| {
            if (s, d) == ("ams", "fra") || (s, d) == ("ams", "sjc") {
                Q::Red
            } else {
                Q::Fine
            }
        };
        for k in 0..60 {
            finish_ipv4(&agents, &FIVE, w0, k, &red, &[]);
        }
        seed.collect().await;
        let hook = hooks.webhook("ops", WebhookFormat::Json);
        let c = seed
            .restart_over_with(&agents, |c| {
                c.primary = true;
                c.alerts.min_firing_alerts_per_metro = 2;
                c.alerts.webhooks.push(hook);
            })
            .await;
        c.collect().await;
        let expected = at(w0, 0);
        let json = hooks.json("ops");
        assert_eq!(json.len(), 1, "N=2 below breadth: {json:#?}");
        assert_eq!(json[0]["id"], format!("metro:ams@{expected}"));
        assert_eq!(json[0]["started_at"], expected);
    }
}

/// T6b: exactly 60 stored red Windows preserve the old onset at the end of
/// a long Silence. A longer surfacing outage would be capped at 60 Windows
/// (an intentional, documented change from the old 24 h lookback).
#[tokio::test]
async fn full_lookback_onset_is_preserved_at_the_end_of_a_long_silence() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 10, |_, _| {}).await;
    let role = c.controller.primary_role().unwrap();
    c.controller
        .silence(&role, "del", 24 * 3600, "work")
        .await
        .unwrap();
    let bad = del_n(10);
    let red = |s: &str, d: &str| if bad(s, d) { Q::Red } else { Q::Fine };
    let fine = |_: &str, _: &str| Q::Fine;
    // Reds from k=2 through k=61: exactly 60 stored red Windows ending at
    // the first unsilenced Window (k=61), matching the 60-Window cap.
    finish_ipv4(&agents, &LARGE, w0, 0, &fine, &[]);
    finish_ipv4(&agents, &LARGE, w0, 1, &fine, &[]);
    for k in 2..60 {
        finish_ipv4(&agents, &LARGE, w0, k, &red, &[]);
    }
    c.clock.set(shown_from(at(w0, 59)));
    c.collect().await;
    assert!(
        ids(&hooks, "ops")
            .iter()
            .all(|id| !id.starts_with("metro:del@")),
        "silenced: {:?}",
        ids(&hooks, "ops")
    );
    c.controller.lift_manual_silence(&role, "del").await.unwrap();
    // The lift covers the Window in progress; Window 60 is still silenced,
    // Window 61 is the first unsilenced Window.
    finish_ipv4(&agents, &LARGE, w0, 60, &red, &[]);
    round(&c, w0, 60).await;
    finish_ipv4(&agents, &LARGE, w0, 61, &red, &[]);
    round(&c, w0, 61).await;
    let expected = at(w0, 2);
    let json = hooks.json("ops");
    let firing = json
        .iter()
        .find(|m| {
            m["status"] == "firing"
                && m["id"].as_str().is_some_and(|id| id.starts_with("metro:del@"))
        })
        .unwrap_or_else(|| panic!("no incident after silence: {json:#?}"));
    assert_eq!(firing["id"], format!("metro:del@{expected}"));
    assert_eq!(firing["started_at"], expected);
}

/// T6c: exactly 60 stored red Windows preserve the old onset at the end of
/// a widespread collapse; underlying Pairs stay red in stored windows so
/// runs remain continuous. Longer runs are capped, not the old 24 h span.
#[tokio::test]
async fn full_lookback_onset_is_preserved_at_the_end_of_a_widespread_collapse() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 10, |_, _| {}).await;
    let all_red = |_: &str, _: &str| Q::Red;
    let fine = |_: &str, _: &str| Q::Fine;
    // Window 0 is fine; k=1..59 collapse, k=60 only del: the del paths then
    // have exactly 60 stored red Windows ending at the opening Window.
    finish_ipv4(&agents, &LARGE, w0, 0, &fine, &[]);
    for k in 1..60 {
        finish_ipv4(&agents, &LARGE, w0, k, &all_red, &[]);
    }
    c.clock.set(shown_from(at(w0, 59)));
    c.collect().await;
    assert!(
        ids(&hooks, "ops")
            .iter()
            .all(|id| !id.starts_with("metro:del@")),
        "wide collapse: {:?}",
        ids(&hooks, "ops")
    );
    let bad = del_n(10);
    finish_ipv4(&agents, &LARGE, w0, 60, &|s, d| {
        if bad(s, d) { Q::Red } else { Q::Fine }
    }, &[]);
    round(&c, w0, 60).await;
    let expected = at(w0, 1);
    let json = hooks.json("ops");
    let firing = json
        .iter()
        .find(|m| {
            m["status"] == "firing"
                && m["id"].as_str().is_some_and(|id| id.starts_with("metro:del@"))
        })
        .unwrap_or_else(|| panic!("no incident after collapse: {json:#?}"));
    assert_eq!(firing["id"], format!("metro:del@{expected}"));
    assert_eq!(firing["started_at"], expected);
}

/// T6d: the floor survives persistence and restart: after occurrence 1
/// resolves, occurrence 2 starts at or after that resolved_at and gets a
/// new id.
#[tokio::test]
async fn persisted_restart_keeps_resolution_floor_for_next_occurrence() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &SIX, w0, 5, |c, _| {
        c.alerts.resolve_after_windows = 1;
    })
    .await;
    let role = c.controller.primary_role().unwrap();
    let red = |s: &str, d: &str| {
        if s == "del" && (1..=5).any(|i| d == format!("p{i:02}")) {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 0..3 {
        finish_ipv4(&agents, &SIX, w0, k, &red, &[]);
        round(&c, w0, k).await;
    }
    let id1 = format!("metro:del@{}", at(w0, 0));
    assert_eq!(ids(&hooks, "ops"), vec![id1.clone()]);
    for p in ["p02", "p03", "p04", "p05"] {
        c.controller
            .silence(&role, p, 24 * 3600, "work")
            .await
            .unwrap();
    }
    for k in 3..5 {
        finish_ipv4(&agents, &SIX, w0, k, &red, &[]);
        round(&c, w0, k).await;
    }
    let c = c.restart_over_with(&agents, |_| {}).await;
    let role = c.controller.primary_role().unwrap();
    for p in ["p02", "p03", "p04", "p05"] {
        c.controller.lift_manual_silence(&role, p).await.unwrap();
    }
    // Window 5 is still covered by the lift; Window 6 is unsilenced, all
    // five underlying paths still red.
    for k in 5..7 {
        finish_ipv4(&agents, &SIX, w0, k, &red, &[]);
        round(&c, w0, k).await;
    }
    let metro: Vec<Value> = hooks
        .json("ops")
        .into_iter()
        .filter(|m| {
            m["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("metro:del@"))
        })
        .collect();
    let resolved1 = metro
        .iter()
        .find(|m| m["status"] == "resolved")
        .unwrap_or_else(|| panic!("no first resolution: {metro:#?}"));
    let resolved_at = resolved1["resolved_at"].as_i64().unwrap();
    assert_eq!(resolved1["id"], id1);
    let firing2 = metro
        .iter()
        .rev()
        .find(|m| m["status"] == "firing")
        .unwrap_or_else(|| panic!("no second occurrence: {metro:#?}"));
    let start2 = firing2["started_at"].as_i64().unwrap();
    assert!(
        start2 >= resolved_at,
        "second occurrence start {start2} before floor {resolved_at}: {firing2:#?}"
    );
    assert_ne!(firing2["id"], id1, "{firing2:#?}");
}

/// T6e: one long path (60-Window run) plus N-1 short paths: the onset is
/// the Nth-largest run (short), not the long path's extended start.
#[tokio::test]
async fn long_path_extended_run_does_not_date_incident_with_short_paths() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 10, |_, _| {}).await;
    for k in 0..60 {
        let short = k >= 57;
        finish_ipv4(&agents, &LARGE, w0, k, &|s, d| {
            if s == "del" && d == "p01" {
                Q::Red
            } else if short && s == "del" && (2..=10).any(|i| d == format!("p{i:02}")) {
                Q::Red
            } else {
                Q::Fine
            }
        }, &[]);
    }
    c.clock.set(shown_from(at(w0, 59)));
    c.collect().await;
    let expected = at(w0, 57);
    let json = hooks.json("ops");
    assert_eq!(json.len(), 1, "{json:#?}");
    assert_eq!(json[0]["started_at"], expected, "{json:#?}");
    assert_eq!(json[0]["id"], format!("metro:del@{expected}"));
}

/// T8: accepted rare manual-takeover limit. With empty `alert_progress`,
/// changed member paths can change the Nth-longest run and therefore derive
/// a new start/id for an incident that is still open in the old Primary
/// (ADR-0020); the old IRM group needs manual cleanup.
#[tokio::test]
async fn empty_state_takeover_with_changed_member_paths_can_move_incident_id() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &LARGE, w0, 10, |_, _| {}).await;
    let long = |s: &str, d: &str| s == "del" && (1..=5).any(|i| d == format!("p{i:02}"));
    let all_ten = |s: &str, d: &str| s == "del" && (1..=10).any(|i| d == format!("p{i:02}"));
    for k in 0..16 {
        let q = match k {
            0..=4 => all_ten,
            5..=14 => long,
            _ => all_ten,
        };
        // p01..p05 stay red throughout; p06..p10 recover for 10 Windows and
        // go red again, so at k=15 their run is 1 while p01..p05's run is 16.
        finish_ipv4(
            &agents,
            &LARGE,
            w0,
            k,
            &|s, d| if q(s, d) { Q::Red } else { Q::Fine },
            &[],
        );
        round(&c, w0, k).await;
    }
    let id1 = format!("metro:del@{}", at(w0, 0));
    let api = c.get_json("/api/alerts").await;
    assert_eq!(api["incidents"][0]["id"], id1, "{api:#?}");

    // Manual Primary move with empty alert_progress: data-derived onset is
    // the 10th-largest run (1), i.e. k=15, so the id moves.
    let c = c
        .restart_over_with(&agents, |cfg| cfg.primary = false)
        .await;
    let c = c.restart_over_with(&agents, |cfg| cfg.primary = true).await;
    c.collect().await;
    let id2 = format!("metro:del@{}", at(w0, 15));
    let api = c.get_json("/api/alerts").await;
    let inc = &api["incidents"][0];
    assert_eq!(inc["id"], id2, "{api:#?}");
    assert_eq!(inc["started"], at(w0, 15));
    assert_ne!(id2, id1);
    let ops = hooks.json("ops");
    assert!(
        ops.iter()
            .any(|m| m["status"] == "firing" && m["id"] == id2),
        "new Primary derives and sends the moved id: {ops:#?}"
    );
}

/// T7: a legacy persisted state (no new fields, old id/start, PathDetail
/// without run/cause) loads and keeps its stored id/start through escalation
/// and resolution with no Latency line; takeover/reset with NO earlier
/// resolution derives the same id/start within the 60-Window timeline.
#[tokio::test]
async fn legacy_state_and_takeover_preserve_occurrence_identity_without_earlier_resolution() {
    // Takeover determinism: no earlier resolution at ams/del.
    {
        let hooks = WebhookReceiver::start().await;
        let w0 = recent_window_start();
        let agents = FakeAgents::default();
        let c = primary(&agents, &hooks, &LARGE, w0, 10, |_, _| {}).await;
        let bad = del_n(10);
        for k in 0..3 {
            finish_ipv4(&agents, &LARGE, w0, k, &|s, d| {
                if bad(s, d) { Q::Red } else { Q::Fine }
            }, &[]);
        }
        c.clock.set(shown_from(at(w0, 2)));
        c.collect().await;
        let json = hooks.json("ops");
        assert_eq!(json.len(), 1, "{json:#?}");
        let id1 = json[0]["id"].as_str().unwrap().to_string();
        let start1 = json[0]["started_at"].as_i64().unwrap();
        assert_eq!(id1, format!("metro:del@{}", at(w0, 0)));
        assert_eq!(start1, at(w0, 0));

        let c = c.restart_over_with(&agents, |_| {}).await;
        let api = c.get_json("/api/alerts").await;
        assert_eq!(api["incidents"][0]["id"], id1);
        assert_eq!(api["incidents"][0]["started"], start1);

        // State reset: become non-Primary (prepare wipes alert_progress),
        // then promote to Primary with no state: data derives the same id.
        let c = c
            .restart_over_with(&agents, |cfg| cfg.primary = false)
            .await;
        let c = c
            .restart_over_with(&agents, |cfg| cfg.primary = true)
            .await;
        c.collect().await;
        let api = c.get_json("/api/alerts").await;
        assert_eq!(api["incidents"][0]["id"], id1);
        assert_eq!(api["incidents"][0]["started"], start1);
    }
    // Legacy persisted AlertState JSON lacking new fields.
    {
        let hooks = WebhookReceiver::start().await;
        let w0 = recent_window_start();
        let agents = FakeAgents::default();
        let c = primary(&agents, &hooks, &FIVE, w0, 2, |c, h| {
            c.alerts.resolve_after_windows = 1;
            let chat = h.webhook("chat", WebhookFormat::Slack);
            c.alerts.webhooks.push(chat);
        })
        .await;
        let red = |s: &str, d: &str| {
            if (s, d) == ("ams", "fra") || (s, d) == ("ams", "sjc") {
                Q::Red
            } else {
                Q::Fine
            }
        };
        let fine = |_: &str, _: &str| Q::Fine;
        for k in 0..3 {
            finish_ipv4(&agents, &FIVE, w0, k, &red, &[]);
            round(&c, w0, k).await;
        }
        let rows = c.sql("SELECT last_window_start, state FROM alert_progress FINAL").await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        let last = rows[0]["last_window_start"].as_i64().unwrap();
        let mut state: Value =
            serde_json::from_str(rows[0]["state"].as_str().unwrap()).unwrap();
        state.as_object_mut().unwrap().remove("last_resolved_at");
        if let Some(open) = state["open"].as_array_mut() {
            for a in open {
                if let Some(pm) = a["path_meta"].as_object_mut() {
                    for (_, d) in pm {
                        if let Some(o) = d.as_object_mut() {
                            o.remove("run");
                            o.remove("cause");
                        }
                    }
                }
            }
        }
        let old_start = at(w0, 0) - 3600;
        let old_id = format!("metro:ams@{old_start}");
        let incidents = state["incidents"].as_array_mut().unwrap();
        assert_eq!(incidents.len(), 1, "{state:#?}");
        {
            let inc = &mut incidents[0];
            assert_eq!(inc["metro"], "ams");
            inc["alert"]["started"] = serde_json::json!(old_start);
            inc["alert"]["id"] = serde_json::json!(old_id);
            if let Some(o) = inc.as_object_mut() {
                o.remove("latency_paths");
                o.remove("loss_paths");
                o.remove("unreachable_paths");
            }
        }
        c.exec_sql("TRUNCATE TABLE alert_progress").await;
        let state_str = serde_json::to_string(&state)
            .unwrap()
            .replace('\\', "\\\\")
            .replace('\'', "\\'");
        c.exec_sql(&format!(
            "INSERT INTO alert_progress (last_window_start, state) VALUES ({last}, '{state_str}')"
        ))
        .await;
        let c = c.restart_over_with(&agents, |_| {}).await;
        let api = c.get_json("/api/alerts").await;
        assert_eq!(api["incidents"][0]["id"], old_id);
        assert_eq!(api["incidents"][0]["started"], old_start);
        let escalate = |s: &str, d: &str| {
            if (s, d) == ("ams", "fra") {
                Q::Unreachable
            } else if (s, d) == ("ams", "sjc") {
                Q::Red
            } else {
                Q::Fine
            }
        };
        finish_ipv4(&agents, &FIVE, w0, 3, &escalate, &[]);
        round(&c, w0, 3).await;
        finish_ipv4(&agents, &FIVE, w0, 4, &fine, &[]);
        round(&c, w0, 4).await;
        let json = hooks.json("ops");
        let escalation = json
            .iter()
            .find(|m| m["id"] == old_id.as_str() && m["escalation"] == true)
            .unwrap_or_else(|| panic!("no legacy escalation: {json:#?}"));
        assert_eq!(escalation["started_at"], old_start);
        let resolved = json
            .iter()
            .find(|m| m["id"] == old_id.as_str() && m["status"] == "resolved")
            .unwrap_or_else(|| panic!("no legacy resolution: {json:#?}"));
        assert_eq!(resolved["started_at"], old_start);
        for (_, body) in hooks.requests("chat") {
            let text = serde_json::from_str::<Value>(&body).unwrap()["text"]
                .as_str()
                .unwrap()
                .to_string();
            assert!(!text.contains("Latency:"), "{text}");
        }
    }
}

// ------------------------------------------------- Metro alert timing (issue #70)

fn n(v: &Value) -> i64 {
    v.as_i64().unwrap_or_else(|| panic!("not a number: {v}"))
}

fn all_episode_ids(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for key in ["episodes", "ongoing_probes"] {
        if let Some(list) = v[key].as_array() {
            for e in list {
                out.push(e["id"].as_str().unwrap().to_string());
            }
        }
    }
    out
}

fn find_episode<'a>(v: &'a Value, id: &str) -> Option<&'a Value> {
    for key in ["episodes", "ongoing_probes"] {
        if let Some(list) = v[key].as_array() {
            for e in list {
                if e["id"] == id {
                    return Some(e);
                }
            }
        }
    }
    None
}

/// A Metro alert can open on N distinct red paths before a Probe Episode
/// starts: at actual -25 two red LHR paths open `metro:lhr@<base>` while
/// 2/10 < 30% leaves no `probe:lhr`; at actual -24 five red directed LHR
/// Pairs start `probe:lhr@<base+60>` ongoing while the incident id stays
/// `metro:lhr@<base>` through actual now.
#[tokio::test]
async fn red_metro_alert_may_precede_the_probe_episode_at_thirty_percent() {
    const SIX_METROS: [&str; 6] = ["ams", "fra", "sjc", "nyc", "tlv", "lhr"];
    let hooks = WebhookReceiver::start().await;
    let base = recent_window_start() - 25 * 60;
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, &SIX_METROS, base, 2, |c, _| {
        c.thresholds.loss_windows = 1;
        c.thresholds.loss_min_pings = 10;
        c.alerts.fire_after_windows = 1;
        c.alerts.incident_loss_windows = 0;
    })
    .await;

    let five = [
        ("lhr", "ams"),
        ("fra", "lhr"),
        ("lhr", "sjc"),
        ("lhr", "nyc"),
        ("lhr", "tlv"),
    ];
    let red = |k: i64, s: &str, d: &str| {
        if k == 0 {
            matches!((s, d), ("lhr", "ams") | ("fra", "lhr"))
        } else {
            five.contains(&(s, d))
        }
    };
    let base_incident = format!("metro:lhr@{}", at(base, 0));
    let probe_id = format!("probe:lhr@{}", at(base, 1));
    let mut end = None;
    for k in 0..=25 {
        finish_ipv4(
            &agents,
            &SIX_METROS,
            base,
            k,
            &|s, d| if red(k, s, d) { Q::Red } else { Q::Fine },
            &[],
        );
        round(&c, base, k).await;
        let api = c.get_json("/api/alerts").await;
        match k {
            0 => {
                assert_eq!(
                    incident_ids(&api),
                    vec![base_incident.clone()],
                    "two red LHR paths open the incident at base: {api:#?}"
                );
                assert!(
                    ids(&hooks, "ops").contains(&base_incident),
                    "the incident notification was sent: {:?}",
                    ids(&hooks, "ops")
                );
                let v = c
                    .get_json(&format!(
                        "/api/episodes?family=ipv4&protocol=tcp&window={}",
                        at(base, 0)
                    ))
                    .await;
                assert!(
                    !all_episode_ids(&v)
                        .iter()
                        .any(|id| id.starts_with("probe:lhr@")),
                    "2/10 red paths are under 30%: no probe:lhr yet: {v:#}"
                );
            }
            1 => {
                assert_eq!(
                    incident_ids(&api),
                    vec![base_incident.clone()],
                    "the incident id stays at its earlier onset at k=1: {api:#?}"
                );
                let v = c
                    .get_json(&format!(
                        "/api/episodes?family=ipv4&protocol=tcp&window={}",
                        at(base, 1)
                    ))
                    .await;
                let e = find_episode(&v, &probe_id)
                    .unwrap_or_else(|| panic!("no {probe_id} in {v:#}"));
                assert_eq!(e["kind"], "probe");
                assert_eq!(e["ongoing"], true);
                assert_eq!(n(&e["start"]), at(base, 1));
                assert_eq!(e["end"], Value::Null);
            }
            _ => {
                assert_eq!(
                    incident_ids(&api),
                    vec![base_incident.clone()],
                    "the incident id is stable through k={k}: {api:#?}"
                );
            }
        }
        if k == 25 {
            end = Some(at(base, 25));
        }
    }
    let end = end.unwrap();
    let v = c
        .get_json(&format!(
            "/api/episodes?family=ipv4&protocol=tcp&window={end}"
        ))
        .await;
    let e = find_episode(&v, &probe_id).unwrap_or_else(|| panic!("no {probe_id} in {v:#}"));
    assert_eq!(e["kind"], "probe");
    assert_eq!(e["ongoing"], true);
    assert_eq!(n(&e["start"]), at(base, 1));
    assert_eq!(e["end"], Value::Null);
    assert_eq!(n(&e["windows"]), 25);

    let (html, _) = c
        .get_text(&format!(
            "/triage?range=24h&family=ipv4&protocol=tcp&window={end}"
        ))
        .await;
    assert!(
        html.contains("A Probe Episode starts when its Probe first claimed 30% or more of its Pairs"),
        "missing scoped 30% Probe Episode timing copy"
    );
    assert!(
        html.contains("A Metro alert may start earlier when fewer than 30% of its Pairs are bad"),
        "missing earlier Metro-alert timing copy"
    );
}

/// Five low-loss/yellow LHR paths at actual -25 open `metro:lhr@<base>`
/// with `low_loss_paths=5` while no Probe Episode exists (5/22 < 30%);
/// adding two more bad paths at actual -24 reaches 7/22 >= 30% and starts
/// `probe:lhr@<base+60>` ongoing while the incident id stays at base.
#[tokio::test]
async fn pooled_yellow_paths_let_the_metro_alert_precede_the_probe_episode() {
    let hooks = WebhookReceiver::start().await;
    let base = recent_window_start() - 25 * 60;
    let agents = FakeAgents::default();
    let yellow: Vec<&str> = std::iter::once("lhr")
        .chain((1..=11).map(|i| {
            [
                "p01", "p02", "p03", "p04", "p05", "p06", "p07", "p08", "p09", "p10", "p11",
            ][i - 1]
        }))
        .collect();
    let bad = |n_bad: usize, s: &str, d: &str| {
        if s != "lhr" {
            return false;
        }
        d.strip_prefix('p')
            .and_then(|x| x.parse::<usize>().ok())
            .is_some_and(|i| (1..=n_bad).contains(&i))
    };
    let finish_yellow = |k: i64, n_bad: usize| {
        for src in &yellow {
            let pairs: Vec<PairWindow> = yellow
                .iter()
                .copied()
                .filter(|d| *d != *src)
                .map(|dst| {
                    if bad(n_bad, src, dst) {
                        with_lost(answered(dst, &times(55, 20.0)), 5)
                    } else {
                        answered(dst, &times(60, 20.0))
                    }
                })
                .collect();
            agents.finish(window(src, at(base, k), pairs));
        }
    };
    // Twenty-one healthy prior Windows: the trailing 15-Window loss span
    // holds 14 healthy Windows plus the bad current one (5/900 = 0.556%,
    // yellow), while the pooled current Window is over 1%.
    for k in -21..0 {
        finish_yellow(k, 0);
    }
    let c = primary(&agents, &hooks, &yellow, base, 5, |c, _| {
        c.thresholds = Default::default();
        c.thresholds.loss_min_pings = 10;
        c.alerts.incident_loss_windows = 1;
    })
    .await;

    let base_incident = format!("metro:lhr@{}", at(base, 0));
    let probe_id = format!("probe:lhr@{}", at(base, 1));

    // k=0: five yellow low-loss LHR paths (22.7% < 30%).
    finish_yellow(0, 5);
    round(&c, base, 0).await;
    let m = c
        .get_json(&format!(
            "/api/matrix?family=ipv4&protocol=tcp&window={}",
            at(base, 0)
        ))
        .await;
    for i in 1..=5 {
        let c_cell = cell(&m, "lhr", &format!("p{i:02}"));
        assert_eq!(c_cell["state"], "degraded", "{c_cell:#}");
        assert_eq!(c_cell["level"], "yellow", "{c_cell:#}");
    }
    assert!(
        !m.to_string().contains("\"level\":\"red\""),
        "the five paths are yellow, not red: {m:#}"
    );
    let api = c.get_json("/api/alerts").await;
    assert_eq!(
        incident_ids(&api),
        vec![base_incident.clone()],
        "five pooled low-loss paths at N=5 open the incident at base: {api:#?}"
    );
    let sent = hooks.json("ops");
    let firing = sent
        .iter()
        .find(|m| m["id"] == base_incident.as_str())
        .unwrap_or_else(|| panic!("no firing incident in {sent:#?}"));
    assert_eq!(firing["incident"]["low_loss_paths"], 5);
    let v0 = c
        .get_json(&format!(
            "/api/episodes?family=ipv4&protocol=tcp&window={}",
            at(base, 0)
        ))
        .await;
    assert!(
        !all_episode_ids(&v0)
            .iter()
            .any(|id| id.starts_with("probe:lhr@")),
        "5/22 bad outbound Pairs are under 30%: no probe:lhr yet: {v0:#}"
    );

    // k=1..=25: two more bad LHR paths make 7/22 >= 30%.
    for k in 1..=25 {
        finish_yellow(k, 7);
        round(&c, base, k).await;
        let api = c.get_json("/api/alerts").await;
        assert_eq!(
            incident_ids(&api),
            vec![base_incident.clone()],
            "the incident id stays at base through k={k}: {api:#?}"
        );
    }
    let end = at(base, 25);
    let v = c
        .get_json(&format!(
            "/api/episodes?family=ipv4&protocol=tcp&window={end}"
        ))
        .await;
    let e = find_episode(&v, &probe_id).unwrap_or_else(|| panic!("no {probe_id} in {v:#}"));
    assert_eq!(e["kind"], "probe");
    assert_eq!(e["ongoing"], true);
    assert_eq!(n(&e["start"]), at(base, 1));
    assert_eq!(e["end"], Value::Null);

    let (html, _) = c
        .get_text(&format!(
            "/triage?range=24h&family=ipv4&protocol=tcp&window={end}"
        ))
        .await;
    assert!(
        html.contains("A Probe Episode starts when its Probe first claimed 30% or more of its Pairs"),
        "missing scoped 30% Probe Episode claiming rule"
    );
    assert!(
        html.contains("A Metro alert may start earlier when fewer than 30% of its Pairs are bad"),
        "missing earlier Metro alert timing copy"
    );
    assert!(
        html.contains("pooled low-loss paths that can still be yellow on the Matrix"),
        "missing pooled-yellow/low-loss wording"
    );
}
