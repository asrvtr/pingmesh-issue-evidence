//! Ticket 23: a firing Pair Alert carries the `mtr --report` of the Pair, both directions, taken
//! when the Pair went red (ticket 22). The message never waits for a trace.

mod support;

use pingmesh_controller::config::WebhookFormat;
use support::alerts::{Q, WebhookReceiver, at};
use support::*;

const PROBES: [&str; 5] = ["ams", "fra", "sjc", "nrt", "syd"];

struct World {
    c: TestController,
    hooks: WebhookReceiver,
    agents: FakeAgents,
    w0: i64,
}

async fn world(edit: impl FnOnce(&mut pingmesh_controller::config::ControllerConfig)) -> World {
    let receiver = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = TestController::start_over_with(&PROBES, ManualClock::at(shown_from(w0)), &agents, |c| {
        c.primary = true;
        c.alerts.resolve_after_windows = 5;
        c.alerts.webhooks.push(receiver.webhook("ops", WebhookFormat::Json));
        c.alerts.webhooks.push(receiver.webhook("chat", WebhookFormat::Slack));
        edit(c);
    })
    .await;
    World { c, hooks: receiver, agents, w0 }
}

/// ams -> fra is Unreachable from Window 1 on; everything else is fine.
async fn round(w: &World, k: i64, run_traces: bool) {
    let q = |s: &str, d: &str| if (s, d) == ("ams", "fra") && k >= 1 { Q::Unreachable } else { Q::Fine };
    support::alerts::finish_all(&w.agents, &PROBES, w.w0, k, &q, &[]);
    w.c.clock.set(shown_from(at(w.w0, k)));
    w.c.collect().await;
    if run_traces {
        let role = w.c.controller.primary_role().unwrap();
        w.c.controller.run_trace_jobs(&role).await;
    }
}

#[tokio::test]
async fn the_firing_message_carries_the_mtr_report_of_both_directions() {
    let w = world(|_| {}).await;
    w.c.transport.set_trace_path("ams", "fra", &["10.0.0.1", "198.51.100.7", "203.0.113.9"]);
    for k in 0..5 {
        // The Transition into Unreachable (Window 1) is traced by the round after it.
        round(&w, k, true).await;
    }
    let firing: Vec<_> = w.hooks.json("ops").into_iter().filter(|m| m["status"] == "firing").collect();
    assert_eq!(firing.len(), 1, "{firing:?}");
    let t = firing[0]["traces"].as_array().expect("traces attached");
    assert_eq!(t.len(), 2);
    let dirs: Vec<_> = t.iter().map(|r| (r["source"].as_str().unwrap(), r["destination"].as_str().unwrap())).collect();
    assert!(dirs.contains(&("ams", "fra")) && dirs.contains(&("fra", "ams")), "{dirs:?}");
    assert!(t.iter().all(|r| r["mesh"] == "ipv4" && r["protocol"] == "icmp"));
    assert!(t.iter().all(|r| r["report"].as_str().unwrap().contains("HOST")));
    assert!(t.iter().all(|r| r["verdict"] == "No loss to the destination."), "{t:?}");

    let chat = w.hooks.json("chat");
    let text = chat.iter().find(|m| m["text"].as_str().unwrap().contains("FIRING")).unwrap()["text"].as_str().unwrap();
    assert!(text.contains("*mtr --report* ams -> fra"), "{text}");
    assert!(text.contains("*mtr --report* fra -> ams"), "{text}");
    assert_eq!(text.matches("```").count(), 4, "two code blocks: {text}");

    // The resolved message does not carry traces.
    for k in 5..12 {
        let q = |_: &str, _: &str| Q::Fine;
        support::alerts::finish_all(&w.agents, &PROBES, w.w0, k, &q, &[]);
        w.c.clock.set(shown_from(at(w.w0, k)));
        w.c.collect().await;
    }
    let resolved: Vec<_> = w.hooks.json("ops").into_iter().filter(|m| m["status"] == "resolved").collect();
    assert_eq!(resolved.len(), 1);
    assert!(resolved[0].get("traces").is_none());
}

#[tokio::test]
async fn with_no_trace_the_alert_still_fires_at_once_and_one_is_queued_for_the_next_message() {
    let w = world(|_| {}).await;
    for k in 0..5 {
        // The queued Transition traces are never run before the Alert fires.
        round(&w, k, false).await;
    }
    let firing: Vec<_> = w.hooks.json("ops").into_iter().filter(|m| m["status"] == "firing").collect();
    assert_eq!(firing.len(), 1, "the Alert is not held back");
    assert!(firing[0].get("traces").is_none(), "{:?}", firing[0]);
    assert!(w.c.transport.trace_calls().is_empty(), "sending the message ran nothing itself");
    let slack = w.hooks.json("chat");
    assert!(slack.iter().all(|m| !m["text"].as_str().unwrap().contains("mtr --report")));
    // The queue now holds the traces, so they run on the next trace round.
    let role = w.c.controller.primary_role().unwrap();
    assert!(w.c.controller.run_trace_jobs(&role).await >= 2);
}

#[tokio::test]
async fn a_trace_that_is_too_old_or_traces_switched_off_attach_nothing() {
    let w = world(|c| c.traces.enabled = false).await;
    for k in 0..5 {
        round(&w, k, true).await;
    }
    let firing: Vec<_> = w.hooks.json("ops").into_iter().filter(|m| m["status"] == "firing").collect();
    assert_eq!(firing.len(), 1);
    assert!(firing[0].get("traces").is_none());
    assert!(w.c.transport.trace_calls().is_empty());

    // A manual trace taken long ago is not attached either.
    let w = world(|_| {}).await;
    let role = w.c.controller.primary_role().unwrap();
    w.c.clock.set(shown_from(w.w0) - 3 * 3600);
    for (s, d) in [("ams", "fra"), ("fra", "ams")] {
        w.c.controller
            .trace_pair(&role, s, d, pingmesh_export::Family::Ipv4, pingmesh_controller::TraceProtocol::Icmp, pingmesh_controller::traces::Reason::Manual)
            .await
            .unwrap();
    }
    for k in 0..5 {
        round(&w, k, false).await;
    }
    let firing: Vec<_> = w.hooks.json("ops").into_iter().filter(|m| m["status"] == "firing").collect();
    assert_eq!(firing.len(), 1);
    assert!(firing[0].get("traces").is_none(), "3 hours old");
}


#[tokio::test]
async fn an_inconclusive_trace_keeps_its_inconclusive_verdict_in_the_alert() {
    // The stored report is of a run with 10 packets per hop.
    let w = world(|c| c.traces.loss_count = 10).await;
    // The issue #32 raw pattern: the destination answered at two TTLs and
    // the last hop has 8 of 10 probes, so the verdict is inconclusive.
    let raw = include_str!("fixtures/trace-1797910660.txt");
    w.c.transport.set_trace_report("ams", "fra", raw);
    for k in 0..5 {
        round(&w, k, true).await;
    }
    let firing: Vec<_> = w.hooks.json("ops").into_iter().filter(|m| m["status"] == "firing").collect();
    assert_eq!(firing.len(), 1, "{firing:?}");
    let t = firing[0]["traces"].as_array().expect("traces attached");
    let ams = t
        .iter()
        .find(|r| r["source"] == "ams" && r["destination"] == "fra")
        .expect("ams -> fra trace");
    let verdict = ams["verdict"].as_str().unwrap();
    assert!(verdict.starts_with("Inconclusive:"), "{verdict}");
    assert!(verdict.contains("partial/multi-TTL destination sample"), "{verdict}");
    assert!(verdict.contains("only 8 of the 10 requested probes"), "{verdict}");
    assert!(!verdict.contains("real loss signal"), "{verdict}");
    assert!(!verdict.contains("artifact"), "{verdict}");
    assert!(!verdict.contains("all 10"), "{verdict}");
    assert_eq!(ams["loss_starts_at_hop"], serde_json::Value::Null);
    assert!(ams["report"].as_str().unwrap().contains("64.176.215.47"));
    let chat = w.hooks.json("chat");
    let text = chat
        .iter()
        .find(|m| m["text"].as_str().unwrap().contains("FIRING"))
        .unwrap()["text"]
        .as_str()
        .unwrap();
    assert!(text.contains("Inconclusive:"), "{text}");
    assert!(!text.contains("real loss signal"), "{text}");
    assert!(!text.contains("artifact"), "{text}");
}

#[tokio::test]
async fn a_complete_high_loss_trace_keeps_its_real_loss_verdict_in_the_alert() {
    let w = world(|c| c.traces.loss_count = 10).await;
    let raw = "Start: x\nHOST: ord  Loss% Snt Last Avg Best Wrst StDev\n  1.|-- 10.0.0.1  0.0% 10 1.0 1.0 1.0 1.0 0.0\n  2.|-- 198.51.100.8  80.0% 10 1.0 1.0 1.0 1.0 0.0\n  3.|-- 203.0.113.9  80.0% 10 1.0 1.0 1.0 1.0 0.0\n";
    w.c.transport.set_trace_report("ams", "fra", raw);
    for k in 0..5 {
        round(&w, k, true).await;
    }
    let firing: Vec<_> = w.hooks.json("ops").into_iter().filter(|m| m["status"] == "firing").collect();
    assert_eq!(firing.len(), 1, "{firing:?}");
    let t = firing[0]["traces"].as_array().expect("traces attached");
    let ams = t
        .iter()
        .find(|r| r["source"] == "ams" && r["destination"] == "fra")
        .expect("ams -> fra trace");
    assert_eq!(
        ams["verdict"],
        "80.0% loss to the destination, running on from hop 2: a real loss signal."
    );
    assert!(!ams["verdict"].as_str().unwrap().contains("artifact"));
    assert_eq!(ams["loss_starts_at_hop"], 2);
    let chat = w.hooks.json("chat");
    let text = chat
        .iter()
        .find(|m| m["text"].as_str().unwrap().contains("FIRING"))
        .unwrap()["text"]
        .as_str()
        .unwrap();
    assert!(text.contains("80.0% loss to the destination"), "{text}");
    assert!(!text.contains("artifact"), "{text}");
}

#[tokio::test]
async fn an_old_stored_row_attached_to_an_alert_is_reclassified_inconclusive() {
    let w = world(|_| {}).await;
    // A legacy row (old columns only: no destination_addr/requested_count,
    // no addrs on hops) within the 30-minute attach window when the Alert fires.
    let t0 = shown_from(w.w0) + 10;
    let raw = include_str!("fixtures/trace-1797910660.txt");
    let hops = serde_json::to_string(&serde_json::json!([
        {"ttl": 15, "addr": "66.55.132.245", "loss_pct": 10.0, "sent": 10,
         "last_ms": 1.0, "avg_ms": 1.0, "best_ms": 1.0, "worst_ms": 1.0, "stdev_ms": 0.0,
         "host": "66.55.132.245.vultrusercontent.com"},
        {"ttl": 16, "addr": "64.176.215.47", "loss_pct": 12.5, "sent": 8,
         "last_ms": 1.0, "avg_ms": 1.0, "best_ms": 1.0, "worst_ms": 1.0, "stdev_ms": 0.0}
    ]))
    .unwrap();
    let row = serde_json::json!({
        "started_at": t0, "source": "ams", "destination": "fra",
        "family": "ipv4", "protocol": "tcp", "reason": "transition",
        "path_hash": "c800c94165f8bab4", "hop_count": 2, "reached": 1,
        "hops": hops, "raw": raw,
    });
    w.c.exec_sql(&format!(
        "INSERT INTO traces (started_at, source, destination, family, protocol, reason, path_hash, hop_count, reached, hops, raw) FORMAT JSONEachRow\n{row}"
    ))
    .await;
    for k in 0..5 {
        round(&w, k, false).await;
    }
    let firing: Vec<_> = w.hooks.json("ops").into_iter().filter(|m| m["status"] == "firing").collect();
    assert_eq!(firing.len(), 1, "{firing:?}");
    let t = firing[0]["traces"].as_array().expect("traces attached");
    let ams = t
        .iter()
        .find(|r| r["source"] == "ams" && r["destination"] == "fra")
        .expect("ams -> fra legacy trace");
    let verdict = ams["verdict"].as_str().unwrap();
    assert!(verdict.starts_with("Inconclusive:"), "{verdict}");
    assert!(!verdict.contains("real loss signal"), "{verdict}");
    assert!(!verdict.contains("artifact"), "{verdict}");
    assert_eq!(ams["loss_starts_at_hop"], serde_json::Value::Null);
    let chat = w.hooks.json("chat");
    let text = chat
        .iter()
        .find(|m| m["text"].as_str().unwrap().contains("FIRING"))
        .unwrap()["text"]
        .as_str()
        .unwrap();
    assert!(text.contains("Inconclusive:"), "{text}");
    assert!(!text.contains("real loss signal"), "{text}");
    assert!(!text.contains("artifact"), "{text}");
}

/// Issue #64: a clean baseline from before the fault says nothing about it. It
/// is not attached, and it does not stop the fault from being traced.
#[tokio::test]
async fn a_baseline_from_before_the_fault_is_neither_attached_nor_a_reason_not_to_trace() {
    use pingmesh_controller::traces::Reason;
    let w = world(|_| {}).await;
    round(&w, 0, false).await;
    let role = w.c.controller.primary_role().unwrap();
    for (s, d) in [("ams", "fra"), ("fra", "ams")] {
        // Window 0 is healthy and the fault starts in Window 1.
        w.c.controller
            .trace_pair(&role, s, d, pingmesh_export::Family::Ipv4, pingmesh_controller::TraceProtocol::Icmp, Reason::Periodic)
            .await
            .unwrap();
    }
    w.c.clock.set(shown_from(at(w.w0, 0)));
    let before = w.c.transport.trace_calls().len();
    for k in 1..4 {
        round(&w, k, false).await;
    }
    let firing: Vec<_> = w.hooks.json("ops").into_iter().filter(|m| m["status"] == "firing").collect();
    assert_eq!(firing.len(), 1);
    // The baselines ran at Window 0's display time, which is inside Window 1.
    // Only a trace begun after the Alert's start may be attached.
    let started = firing[0]["started_at"].as_i64().unwrap();
    for t in firing[0]["traces"].as_array().into_iter().flatten() {
        assert!(t["traced_at"].as_i64().unwrap() >= started, "{t}");
    }
    assert!(w.c.controller.run_trace_jobs(&role).await >= 2);
    assert!(w.c.transport.trace_calls().len() >= before + 2, "traced although a baseline just ran");
}

#[tokio::test]
async fn a_failed_path_alert_keeps_the_verdict_and_omits_the_empty_code_block() {
    let w = world(|_| {}).await;
    let probes: Vec<_> = (0..10)
        .map(|i| serde_json::json!({"seq": i, "outcome": "answered", "rtt_us": 1000}))
        .collect();
    let doc = serde_json::json!({
        "format": 1, "peer": "peer", "addr": "203.0.113.9", "family": 4,
        "protocol": "icmp", "count": 10, "hops": [], "raw": "",
        "dest_probe": {
            "ttl": 30, "requested": 10, "late_ms": 900, "mtr_version": "0.95",
            "probes": probes, "raw": ""
        },
        "path_error": "synthetic path failure"
    });
    for (s, d) in [("ams", "fra"), ("fra", "ams")] {
        w.c.transport.set_trace_doc(s, d, doc.clone());
    }
    for k in 0..5 {
        round(&w, k, true).await;
    }
    let firing: Vec<_> = w.hooks.json("ops").into_iter().filter(|m| m["status"] == "firing").collect();
    assert_eq!(firing.len(), 1, "{firing:?}");
    let traces = firing[0]["traces"].as_array().expect("traces attached");
    assert_eq!(traces.len(), 2, "{traces:?}");
    for t in traces {
        assert_eq!(t["report"], "", "{t:#}");
        let verdict = t["verdict"].as_str().unwrap();
        assert!(verdict.starts_with("Path report failed: synthetic path failure"), "{verdict}");
        assert!(
            verdict.contains("No loss to the destination: 10 of 10 probes answered"),
            "{verdict}"
        );
    }
    let chat = w.hooks.json("chat");
    let text = chat
        .iter()
        .find(|m| m["text"].as_str().unwrap().contains("FIRING"))
        .unwrap()["text"]
        .as_str()
        .unwrap();
    assert!(text.contains("*mtr --report* ams -> fra"), "{text}");
    assert!(text.contains("*mtr --report* fra -> ams"), "{text}");
    assert!(text.contains("Path report failed: synthetic path failure"), "{text}");
    assert!(text.contains("10 of 10 probes answered"), "{text}");
    assert!(!text.contains("```"), "empty report must omit the code block: {text}");
}
