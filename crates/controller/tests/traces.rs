//! Ticket 22: historical path traces. The Primary runs `pingmesh agent trace`
//! on a Probe (a fake transport here), stores the hops, marks path changes,
//! and traces by itself when a Pair goes red, within limits.

mod support;

use pingmesh_controller::TraceProtocol;
use pingmesh_controller::traces::{Hop, Reason, path_hash};
use pingmesh_export::Family;
use pingmesh_export::dest::{DestOutcome, parse_dest_probe};
use support::*;

async fn primary(metros: &[&str], w0: i64) -> TestController {
    TestController::start_over_with(
        metros,
        ManualClock::at(shown_from(w0)),
        &FakeAgents::default(),
        |c| c.primary = true,
    )
    .await
}

fn at(w0: i64, k: i64) -> i64 {
    w0 + 60 * k
}

fn fine(dst: &str) -> pingmesh_export::PairWindow {
    answered(dst, &times(60, 20.0))
}

fn lossy(dst: &str) -> pingmesh_export::PairWindow {
    with_lost(fine(dst), 10)
}

/// Drives ams -> fra healthy, healthy, red over three rounds, and every
/// other Pair healthy. Returns after the round that sees the red Window.
async fn make_ams_fra_go_red(c: &TestController, agents_metros: &[&str], w0: i64, steal_ams: bool) {
    // Each collect needs the fake transport to serve; use scripted streams.
    for k in 0..3 {
        for m in agents_metros {
            let pairs: Vec<_> = agents_metros
                .iter()
                .filter(|d| *d != m)
                .map(|d| {
                    if *m == "ams" && *d == "fra" && k == 2 {
                        lossy(d)
                    } else {
                        fine(d)
                    }
                })
                .collect();
            let mut w = window(m, at(w0, k), pairs);
            if steal_ams && *m == "ams" && k == 2 {
                w = with_steal(w, 35.0);
            }
            c.transport
                .serve(m, export_stream(&[w], &at(w0, k).to_string()));
        }
        c.clock.set(shown_from(at(w0, k)));
        c.collect().await;
    }
}

#[tokio::test]
async fn a_manual_trace_runs_both_directions_in_both_meshes_and_stores_every_hop() {
    let w0 = recent_window_start();
    let c = primary(&["ams", "fra"], w0).await;
    c.transport
        .set_trace_path("ams", "fra", &["10.0.0.1", "198.51.100.7", "203.0.113.9"]);
    let role = c.controller.primary_role().unwrap();
    let results = c
        .controller
        .trace_pair_everything(&role, "ams", "fra", None)
        .await
        .unwrap();
    assert_eq!(results.len(), 4, "2 directions x 2 Meshes x ICMP");
    assert!(results.iter().all(|r| r.is_ok()), "{results:?}");
    let calls = c.transport.trace_calls();
    assert_eq!(calls.len(), 4);
    assert_eq!(
        calls
            .iter()
            .filter(|t| t.source == "ams" && t.peer == "fra")
            .count(),
        2
    );
    assert_eq!(
        calls
            .iter()
            .filter(|t| t.source == "fra" && t.peer == "ams")
            .count(),
        2
    );
    assert!(calls.iter().any(|t| t.protocol == "icmp" && t.family == 6));
    assert!(calls.iter().any(|t| t.protocol == "icmp" && t.family == 4));
    assert!(calls.iter().all(|t| t.count == 10));

    let rows = c
        .sql("SELECT reason, hop_count, reached FROM traces ORDER BY source")
        .await;
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|r| r["reason"] == "manual"));

    let list = c.get_json("/api/traces?src=ams&dst=fra&family=ipv4").await;
    let list = list.as_array().unwrap();
    assert_eq!(list.len(), 2, "IPv4 only: 2 directions x ICMP");
    let t = list
        .iter()
        .find(|t| t["source"] == "ams" && t["protocol"] == "icmp")
        .unwrap();
    assert_eq!(t["hop_count"], 3);
    assert_eq!(t["reached"], true);
    assert_eq!(t["hops"][1]["addr"], "198.51.100.7");
    assert_eq!(t["verdict"], "No loss to the destination.");
    assert_eq!(t["first_lossy_ttl"], serde_json::Value::Null);
    assert_eq!(t["path_changed"], false);
}

#[tokio::test]
async fn a_changed_path_is_marked_and_an_unchanged_one_is_not() {
    let w0 = recent_window_start();
    let c = primary(&["ams", "fra"], w0).await;
    let role = c.controller.primary_role().unwrap();
    let trace = |at: i64| {
        let c = &c;
        let role = &role;
        async move {
            c.clock.set(at);
            c.controller
                .trace_pair(
                    role,
                    "ams",
                    "fra",
                    Family::Ipv4,
                    TraceProtocol::Icmp,
                    Reason::Manual,
                )
                .await
                .unwrap()
        }
    };
    let t0 = shown_from(w0);
    c.transport.set_trace_path("ams", "fra", &["a", "b", "dst"]);
    let first = trace(t0).await;
    assert!(!first.path_changed, "nothing before it to differ from");
    // Same hops but another address for the peer, and a silent extra hop is
    // not a change either: only the middle matters.
    c.transport
        .set_trace_path("ams", "fra", &["a", "b", "other-dst"]);
    let same = trace(t0 + 100).await;
    assert!(!same.path_changed);
    assert_eq!(same.path_hash, first.path_hash);
    c.transport.set_trace_path("ams", "fra", &["a", "c", "dst"]);
    let moved = trace(t0 + 200).await;
    assert!(moved.path_changed);
    assert_ne!(moved.path_hash, first.path_hash);
    // The other direction has its own history.
    let back = c
        .controller
        .trace_pair(
            &role,
            "fra",
            "ams",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Manual,
        )
        .await
        .unwrap();
    assert!(!back.path_changed);
    let list = c.get_json("/api/traces?src=fra&dst=ams&family=ipv4").await;
    let changed: Vec<_> = list
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["path_changed"] == true)
        .collect();
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0]["started_at"], t0 + 200);
}

fn answered_dest_probe(destination: &str, requested: u32) -> serde_json::Value {
    let raw = (0..requested)
        .map(|i| format!("x 29 {i}\nh 29 {destination}\np 29 1000 {i}\n"))
        .collect::<String>();
    let dp = parse_dest_probe(
        &raw,
        destination.parse().unwrap(),
        requested,
        30,
        900,
        "0.95",
    );
    serde_json::to_value(dp).unwrap()
}

#[tokio::test]
async fn a_failed_path_report_keeps_the_destination_result_and_never_claims_unreached() {
    let w0 = recent_window_start();
    let c = primary(&["ord", "ewr"], w0).await;
    let timing = serde_json::json!({
        "dest_probe_start_ms": 0,
        "dest_probe_end_ms": 120,
        "path_report_start_ms": 121,
        "path_report_end_ms": 240,
        "measurement_order": "dest_first"
    });
    c.transport.set_trace_doc(
        "ord",
        "ewr",
        serde_json::json!({
            "format": 1, "peer": "ewr", "addr": "203.0.113.9", "family": 4,
            "protocol": "icmp", "count": 10, "hops": [], "raw": "",
            "dest_probe": answered_dest_probe("203.0.113.9", 10),
            "path_error": "synthetic path failure",
            "timing": timing
        }),
    );
    let role = c.controller.primary_role().unwrap();
    let t = c
        .controller
        .trace_pair(
            &role,
            "ord",
            "ewr",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Manual,
        )
        .await
        .unwrap();
    assert!(t.hops.is_empty(), "{:?}", t.hops);
    assert_eq!(t.path_hash, "", "a failed path has no route hash");
    assert!(!t.path_changed, "a failed path is never a route change");
    assert!(
        t.verdict
            .starts_with("Path report failed: synthetic path failure; destination result: "),
        "{}",
        t.verdict
    );
    assert!(
        t.verdict
            .contains("No loss to the destination: 10 of 10 probes answered"),
        "{}",
        t.verdict
    );
    assert!(
        !t.verdict.to_lowercase().contains("did not reach"),
        "{}",
        t.verdict
    );

    let list = c.get_json("/api/traces?src=ord&dst=ewr&family=ipv4").await;
    let row = &list.as_array().unwrap()[0];
    assert_eq!(row["path_hash"], "");
    assert_eq!(row["path_changed"], false);
    assert_eq!(
        row["reached"], true,
        "10 of 10 destination probes answered means the peer was reached"
    );
    assert_eq!(row["path_error"], "synthetic path failure");
    assert_eq!(row["timing"]["measurement_order"], "dest_first");
    assert_eq!(row["timing"]["dest_probe_start_ms"], 0);
    assert_eq!(row["timing"]["path_report_end_ms"], 240);

    let (page, _) = c.get_text("/pair?src=ord&dst=ewr&family=ipv4").await;
    assert!(
        page.contains("Path report failed: synthetic path failure"),
        "{page}"
    );
    assert!(page.contains("destination result:"), "{page}");
    assert!(
        page.contains("No loss to the destination: 10 of 10 probes answered"),
        "{page}"
    );
    assert!(
        !page.contains("did not reach the peer"),
        "a failed path report must not claim the peer was unreached: {page}"
    );
    assert!(
        !page.contains(r#"class="t-inconclusive""#),
        "a conclusive 10 of 10 destination result is not inconclusive: {page}"
    );

    let rows = c
        .sql("SELECT path_hash, reached, timing, path_error, trace_id, origin, episode_key FROM traces")
        .await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["path_hash"], "");
    assert_eq!(
        rows[0]["reached"], 1,
        "10 of 10 destination probes answered means the peer was reached"
    );
    assert_eq!(rows[0]["path_error"], "synthetic path failure");
    assert!(
        rows[0]["timing"]
            .as_str()
            .unwrap()
            .contains("\"measurement_order\":\"dest_first\""),
        "{rows:?}"
    );
    assert_eq!(rows[0]["trace_id"], "");
    assert_eq!(rows[0]["origin"], "");
    assert_eq!(rows[0]["episode_key"], "");
}

#[tokio::test]
async fn a_failed_path_with_an_inconclusive_destination_keeps_the_inconclusive_badge() {
    let w0 = recent_window_start();
    let c = primary(&["ord", "ewr"], w0).await;
    // One fixed-TTL probe was answered by another address, so the
    // destination result is inconclusive even though the path report failed.
    let mut raw = String::new();
    for i in 0..10 {
        let addr = if i == 0 { "192.0.2.99" } else { "203.0.113.9" };
        raw.push_str(&format!("x 29 {i}\nh 29 {addr}\np 29 1000 {i}\n"));
    }
    let dp = parse_dest_probe(&raw, "203.0.113.9".parse().unwrap(), 10, 30, 900, "0.95");
    c.transport.set_trace_doc(
        "ord",
        "ewr",
        serde_json::json!({
            "format": 1, "peer": "ewr", "addr": "203.0.113.9", "family": 4,
            "protocol": "icmp", "count": 10, "hops": [], "raw": "",
            "dest_probe": serde_json::to_value(dp).unwrap(),
            "path_error": "synthetic path failure"
        }),
    );
    let role = c.controller.primary_role().unwrap();
    let t = c
        .controller
        .trace_pair(
            &role,
            "ord",
            "ewr",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Manual,
        )
        .await
        .unwrap();
    assert!(
        t.verdict
            .starts_with("Path report failed: synthetic path failure; destination result: "),
        "{}",
        t.verdict
    );
    assert!(t.verdict.contains("Inconclusive:"), "{}", t.verdict);
    let (page, _) = c.get_text("/pair?src=ord&dst=ewr&family=ipv4").await;
    assert!(page.contains(r#"class="path-error""#), "{page}");
    assert!(
        page.contains(r#"class="t-inconclusive""#),
        "the badge must come from the destination result, not the verdict prefix: {page}"
    );
    assert!(!page.contains(r#"class="t-loss""#), "{page}");
}

#[tokio::test]
async fn path_failures_do_not_create_false_route_changes() {
    let w0 = recent_window_start();
    let c = primary(&["ams", "fra"], w0).await;
    let role = c.controller.primary_role().unwrap();
    let t0 = shown_from(w0);
    let trace = |at: i64| {
        let c = &c;
        let role = &role;
        async move {
            c.clock.set(at);
            c.controller
                .trace_pair(
                    role,
                    "ams",
                    "fra",
                    Family::Ipv4,
                    TraceProtocol::Icmp,
                    Reason::Manual,
                )
                .await
                .unwrap()
        }
    };
    c.transport.set_trace_path("ams", "fra", &["a", "b", "dst"]);
    let first = trace(t0).await;
    assert!(!first.path_hash.is_empty());

    c.transport.set_trace_doc(
        "ams",
        "fra",
        serde_json::json!({
            "format": 1, "peer": "fra", "addr": "203.0.113.9", "family": 4,
            "protocol": "icmp", "count": 10, "hops": [], "raw": "",
            "dest_probe": answered_dest_probe("203.0.113.9", 10),
            "path_error": "path report failed"
        }),
    );
    let failed = trace(t0 + 100).await;
    assert_eq!(failed.path_hash, "");
    assert!(!failed.path_changed);

    c.transport.clear_trace_doc("ams", "fra");
    c.transport.set_trace_path("ams", "fra", &["a", "b", "dst"]);
    let same = trace(t0 + 200).await;
    assert_eq!(same.path_hash, first.path_hash);
    assert!(
        !same.path_changed,
        "success A -> failure -> success A is not a route change"
    );

    c.transport.set_trace_path("ams", "fra", &["a", "c", "dst"]);
    let moved = trace(t0 + 300).await;
    assert_ne!(moved.path_hash, first.path_hash);
    assert!(moved.path_changed);

    let list = c.get_json("/api/traces?src=ams&dst=fra&family=ipv4").await;
    let arr = list.as_array().unwrap();
    let by_time = |at: i64| {
        arr.iter()
            .find(|t| t["started_at"] == at && t["protocol"] == "icmp")
            .unwrap()
    };
    assert_eq!(by_time(t0 + 100)["path_changed"], false);
    assert_eq!(by_time(t0 + 100)["path_hash"], "");
    assert_eq!(by_time(t0 + 200)["path_changed"], false);
    assert_eq!(by_time(t0 + 300)["path_changed"], true);
}

#[tokio::test]
async fn a_pair_going_red_is_traced_both_ways_in_both_meshes_but_only_once_per_ten_minutes() {
    let w0 = recent_window_start();
    let metros = ["ams", "fra", "lon", "sea", "sin"];
    let c = primary(&metros, w0).await;
    make_ams_fra_go_red(&c, &metros, w0, false).await;
    assert_eq!(
        c.transport.trace_calls().len(),
        0,
        "queued, not run by the round"
    );
    let role = c.controller.primary_role().unwrap();
    assert_eq!(c.controller.run_trace_jobs(&role).await, 4);
    let calls = c.transport.trace_calls();
    let mut got: Vec<_> = calls
        .iter()
        .map(|t| {
            (
                t.source.as_str(),
                t.peer.as_str(),
                t.family,
                t.protocol.as_str(),
            )
        })
        .collect();
    got.sort();
    assert_eq!(
        got,
        vec![
            ("ams", "fra", 4, "icmp"),
            ("ams", "fra", 6, "icmp"),
            ("fra", "ams", 4, "icmp"),
            ("fra", "ams", 6, "icmp"),
        ]
    );
    let rows = c.sql("SELECT DISTINCT reason FROM traces").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["reason"], "transition");

    // Healthy again, then red again two minutes later: inside ten minutes.
    for (k, red) in [(3, false), (4, true)] {
        for m in metros {
            let pairs: Vec<_> = metros
                .iter()
                .filter(|d| **d != m)
                .map(|d| {
                    if red && m == "ams" && *d == "fra" {
                        lossy(d)
                    } else {
                        fine(d)
                    }
                })
                .collect();
            c.transport.serve(
                m,
                export_stream(&[window(m, at(w0, k), pairs)], &at(w0, k).to_string()),
            );
        }
        c.clock.set(shown_from(at(w0, k)));
        c.collect().await;
    }
    assert_eq!(
        c.controller.run_trace_jobs(&role).await,
        0,
        "traced less than 10 minutes ago"
    );
    assert_eq!(c.transport.trace_calls().len(), 4);
}

/// Issue #64: one Metro failing makes most Probes part of a red Pair, and that
/// used to switch tracing off. It is sampled instead, worst Pairs first.
#[tokio::test]
async fn an_event_that_touches_most_probes_is_sampled_worst_first_not_skipped() {
    let w0 = recent_window_start();
    let metros = ["ams", "p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8"];
    let c = primary(&metros, w0).await;
    for k in 0..2 {
        for m in metros {
            let pairs: Vec<_> = metros
                .iter()
                .filter(|d| **d != m)
                .map(|d| match (k, m, d.strip_prefix('p')) {
                    // p8 loses the most, p1 the least.
                    (1, "ams", Some(n)) => with_lost(fine(d), 5 * n.parse::<u32>().unwrap()),
                    _ => fine(d),
                })
                .collect();
            c.transport.serve(
                m,
                export_stream(&[window(m, at(w0, k), pairs)], &at(w0, k).to_string()),
            );
        }
        c.clock.set(shown_from(at(w0, k)));
        c.collect().await;
    }
    let role = c.controller.primary_role().unwrap();
    c.controller.run_trace_jobs(&role).await;
    let calls = c.transport.trace_calls();
    let from_ams: Vec<_> = calls
        .iter()
        .filter(|t| t.source == "ams")
        .map(|t| (t.peer.as_str(), t.family))
        .collect();
    let expected_v4: Vec<(&str, u8)> = ["p8", "p7", "p6", "p5", "p4", "p3", "p2", "p1"]
        .into_iter()
        .map(|p| (p, 4))
        .collect();
    let expected_v6: Vec<(&str, u8)> = ["p8", "p7", "p6", "p5", "p4", "p3", "p2", "p1"]
        .into_iter()
        .map(|p| (p, 6))
        .collect();
    assert_eq!(
        from_ams,
        [expected_v4, expected_v6].concat(),
        "all affected paths are covered, worst first per family (no four-path cap)"
    );
    assert!(
        calls.iter().any(|t| t.source == "p1" && t.peer == "ams"),
        "the peers trace towards it at the same time"
    );
    assert!(calls.iter().all(|t| t.count == 30), "{calls:?}");
}

/// Issue #64: loss that builds up goes yellow first, and yellow to red is not
/// a Transition, so such a Pair was never traced when it turned red.
#[tokio::test]
async fn a_yellow_pair_turning_red_is_traced_without_a_transition() {
    let w0 = recent_window_start();
    let metros = ["ams", "fra", "lon", "sea", "sin"];
    let c = primary(&metros, w0).await;
    let role = c.controller.primary_role().unwrap();
    // 1 lost of 60 is yellow, 2 is red here, and neither is enough for the
    // trace that sudden loss starts at once.
    for (k, lost) in [(0, 0), (1, 1), (2, 1), (3, 2), (4, 2)] {
        for m in metros {
            let pairs: Vec<_> = metros
                .iter()
                .filter(|d| **d != m)
                .map(|d| {
                    if m == "ams" && *d == "fra" && lost > 0 {
                        with_lost(answered(d, &times(60 - lost as usize, 20.0)), lost)
                    } else {
                        fine(d)
                    }
                })
                .collect();
            c.transport.serve(
                m,
                export_stream(&[window(m, at(w0, k), pairs)], &at(w0, k).to_string()),
            );
        }
        c.clock.set(shown_from(at(w0, k)));
        c.collect().await;
        let ran = c.controller.run_trace_jobs(&role).await;
        assert_eq!(ran, if k == 3 { 4 } else { 0 }, "Window {k}");
    }
    let rows = c.sql("SELECT count() AS n FROM transitions").await;
    assert_eq!(rows[0]["n"], 1, "only Healthy to Degraded");
}

/// Issue #64: heavy loss is traced as soon as its Window is collected, before
/// the arrival grace lets the Matrix show it.
#[tokio::test]
async fn sudden_loss_is_traced_before_the_matrix_shows_its_window() {
    let w0 = recent_window_start();
    let metros = ["ams", "fra", "lon", "sea", "sin"];
    let c = primary(&metros, w0).await;
    let role = c.controller.primary_role().unwrap();
    serve_round(&c, &metros, w0, 0, &[]).await;
    c.clock.set(shown_from(w0));
    c.collect().await;
    serve_round(&c, &metros, w0, 1, &[("ams", "fra")]).await;
    c.clock.set(at(w0, 2) + 5);
    c.collect().await;
    assert_eq!(
        c.controller.current_window(),
        w0,
        "Window 1 is not shown yet"
    );
    assert_eq!(c.controller.run_trace_jobs(&role).await, 4);
    let calls = c.transport.trace_calls();
    let mut got: Vec<_> = calls
        .iter()
        .map(|t| (t.source.as_str(), t.peer.as_str(), t.family))
        .collect();
    got.sort();
    assert_eq!(
        got,
        [
            ("ams", "fra", 4),
            ("ams", "fra", 6),
            ("fra", "ams", 4),
            ("fra", "ams", 6),
        ]
    );

    // A Window collected late says nothing about loss now.
    serve_round(&c, &metros, w0, 2, &[("lon", "sea")]).await;
    c.clock.set(at(w0, 3) + 600);
    let queued_before = c.transport.trace_calls().len();
    c.controller.collect_once().await;
    assert_eq!(c.transport.trace_calls().len(), queued_before);
}

#[tokio::test]
async fn a_host_suspect_source_is_not_traced_from_but_its_peer_is() {
    let w0 = recent_window_start();
    let metros = ["ams", "fra", "lon", "sea", "sin"];
    let c = primary(&metros, w0).await;
    make_ams_fra_go_red(&c, &metros, w0, true).await;
    let role = c.controller.primary_role().unwrap();
    assert_eq!(c.controller.run_trace_jobs(&role).await, 2);
    assert!(c.transport.trace_calls().iter().all(|t| t.source == "fra"));
}

#[tokio::test]
async fn traces_obey_the_limit_on_the_fleet_and_say_busy() {
    let w0 = recent_window_start();
    let mut c = primary(&["ams", "fra", "lon"], w0).await;
    // Rebuild with a fleet limit of 1.
    let mut config = c.config.clone();
    config.traces.max_in_fleet = 1;
    c = TestController::start_over_with(
        &["ams", "fra", "lon"],
        ManualClock::at(shown_from(w0)),
        &FakeAgents::default(),
        move |cfg| {
            cfg.primary = true;
            cfg.traces = config.traces.clone();
        },
    )
    .await;
    c.transport.slow_traces(200);
    let role = c.controller.primary_role().unwrap();
    let run = |s: &'static str, d: &'static str| {
        let c = &c;
        let role = &role;
        async move {
            c.controller
                .trace_pair(
                    role,
                    s,
                    d,
                    Family::Ipv4,
                    TraceProtocol::Icmp,
                    Reason::Manual,
                )
                .await
        }
    };
    // Release B1 manual priority: a second manual request waits for the first
    // to finish (up to one 90 s trace deadline) instead of overlapping on the
    // same host/lock or immediately failing while the fleet slot is busy.
    let (a, b) = tokio::join!(run("ams", "fra"), run("lon", "fra"));
    assert!(a.is_ok(), "first manual failed: {a:?}");
    assert!(b.is_ok(), "second manual waited and then ran: {b:?}");
    assert_eq!(c.transport.trace_calls().len(), 2);
    assert!(c.transport.max_traces_in_flight() <= 1, "fleet cap held");
}

#[tokio::test]
async fn a_manual_request_waits_one_deadline_then_says_busy_without_409_before() {
    let w0 = recent_window_start();
    let c = primary(&["ams", "fra", "lon"], w0).await;
    // One virtual trace takes longer than the 90 s manual wait deadline.
    c.transport.simulate_trace_duration(c.clock.clone(), 120);
    let start = tokio::time::Instant::now();
    let first = tokio::spawn({
        let ctrl = c.controller.clone();
        async move {
            let role = ctrl.primary_role().unwrap();
            ctrl.trace_pair(
                &role,
                "ams",
                "fra",
                Family::Ipv4,
                TraceProtocol::Icmp,
                Reason::Manual,
            )
            .await
        }
    });
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while c.transport.trace_calls().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "first manual did not start"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let role = c.controller.primary_role().unwrap();
    let second = c
        .controller
        .trace_pair(
            &role,
            "ams",
            "lon",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Manual,
        )
        .await;
    let err = format!(
        "{:#}",
        second.expect_err("second manual must time out busy")
    );
    assert!(
        err.contains("already tracing") && err.contains("try again"),
        "after one deadline the manual request says busy: {err}"
    );
    assert!(
        start.elapsed() >= std::time::Duration::from_millis(250),
        "it waited for the active trace/deadline rather than failing immediately"
    );
    first.await.unwrap().unwrap();
}

#[tokio::test]
async fn every_pair_gets_a_baseline_trace_spread_over_rounds_and_none_when_off() {
    let w0 = recent_window_start();
    let c = primary(&["ams", "fra", "lon"], w0).await;
    c.clock.set(shown_from(w0));
    c.controller.trace_round().await;
    c.controller.trace_round().await;
    let calls = c.transport.trace_calls();
    assert_eq!(
        calls.len(),
        2,
        "one a round: 12 Pairs over 1440 rounds, rounded up"
    );
    assert_ne!(
        (&calls[0].source, &calls[0].peer, calls[0].family),
        (&calls[1].source, &calls[1].peer, calls[1].family)
    );
    assert!(calls.iter().all(|t| t.protocol == "icmp"));
    let rows = c.sql("SELECT DISTINCT reason FROM traces").await;
    assert_eq!(rows[0]["reason"], "periodic");

    let off = TestController::start_over_with(
        &["ams", "fra", "lon"],
        ManualClock::at(shown_from(w0)),
        &FakeAgents::default(),
        |c| {
            c.primary = true;
            c.traces.periodic_hours = 0;
        },
    )
    .await;
    off.controller.trace_round().await;
    assert!(off.transport.trace_calls().is_empty());
}

#[tokio::test]
async fn the_pair_page_has_a_trace_now_button_that_traces_and_shows_the_hops() {
    let w0 = recent_window_start();
    let c = primary(&["ams", "fra"], w0).await;
    c.transport
        .set_trace_path("ams", "fra", &["10.0.0.1", "198.51.100.7", "203.0.113.9"]);
    let (page, _) = c.get_text("/pair?src=ams&dst=fra").await;
    assert!(page.contains("Trace now"), "{page}");
    assert!(page.contains("No traces of this Pair"));

    let (status, location, _) = c.post_form("/trace", "src=ams&dst=fra&family=ipv4").await;
    assert_eq!(status, 303);
    assert_eq!(
        location.as_deref(),
        Some("/pair?src=ams&dst=fra&family=ipv4#traces")
    );
    let (page, _) = c.get_text("/pair?src=ams&dst=fra").await;
    assert!(page.contains("198.51.100.7"), "{page}");
    assert!(page.contains("asked for"));
    assert!(
        page.contains("rate-limit"),
        "the caveat about routers is shown"
    );
}

#[tokio::test]
async fn trace_now_from_a_configured_dns_host_works_and_cross_site_posts_stay_refused() {
    let w0 = recent_window_start();
    let c = TestController::start_over_with(
        &["ams", "fra"],
        ManualClock::at(shown_from(w0)),
        &FakeAgents::default(),
        |c| {
            c.primary = true;
            c.http.allowed_hosts = vec!["pingmesh.example.net".into()];
        },
    )
    .await;
    c.transport
        .set_trace_path("ams", "fra", &["10.0.0.1", "198.51.100.7", "203.0.113.9"]);
    let port = c.base_url.rsplit_once(':').unwrap().1;
    let host = format!("pingmesh.example.net:{port}");
    let origin = format!("http://{host}");
    let referer = format!("{origin}/pair?src=ams&dst=fra&family=ipv4#traces");

    let (page, _) = c.get_text("/pair?src=ams&dst=fra&family=ipv4").await;
    assert!(
        page.contains(r#"<form method="post" action="/trace">"#),
        "{page}"
    );
    assert!(page.contains("Trace now"), "{page}");

    // What a browser sends when it submits the Pair page's own form under its DNS name.
    let (status, location, body) = c
        .post_form_with_headers(
            "/trace",
            "src=ams&dst=fra&family=ipv4",
            &[
                ("host", &host),
                ("origin", &origin),
                ("referer", &referer),
                ("sec-fetch-site", "same-origin"),
            ],
        )
        .await;
    assert_eq!(status, 303, "{body}");
    assert_eq!(
        location.as_deref(),
        Some("/pair?src=ams&dst=fra&family=ipv4#traces")
    );
    let calls = c.transport.trace_calls();
    assert!(!calls.is_empty(), "Trace now ran the trace path");
    let (page, _) = c.get_text("/pair?src=ams&dst=fra&family=ipv4").await;
    assert!(page.contains("198.51.100.7"), "{page}");
    assert!(page.contains("asked for"), "{page}");

    // The trusted Host does not weaken cross-site protection, and a matching
    // Origin still needs a Host configured as trusted (DNS rebinding).
    let before = c.transport.trace_calls().len();
    let cases: Vec<Vec<(&str, &str)>> = vec![
        vec![("host", &host), ("origin", "http://evil.example")],
        vec![("host", &host), ("origin", "null")],
        vec![("host", &host), ("sec-fetch-site", "cross-site")],
        vec![("host", &host), ("referer", "http://evil.example/attack")],
        vec![("host", &host)],
        vec![("host", "evil.example"), ("origin", "http://evil.example")],
    ];
    for headers in cases {
        let (status, _, body) = c
            .post_form_with_headers("/trace", "src=ams&dst=fra&family=ipv4", &headers)
            .await;
        assert_eq!(status, 403, "{headers:?}: {body}");
        assert!(body.contains("cross-site request refused"), "{body}");
    }
    assert_eq!(
        c.transport.trace_calls().len(),
        before,
        "cross-site requests ran no trace"
    );

    // The reproduction in issue #39: without allowed_hosts the same DNS-host
    // form submission is refused instead of running.
    let unconfigured = primary(&["ams", "fra"], w0).await;
    let (status, _, body) = unconfigured
        .post_form_with_headers(
            "/trace",
            "src=ams&dst=fra&family=ipv4",
            &[
                ("host", &host),
                ("origin", &origin),
                ("referer", &referer),
                ("sec-fetch-site", "same-origin"),
            ],
        )
        .await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("cross-site request refused"), "{body}");
    assert!(unconfigured.transport.trace_calls().is_empty());
}

#[tokio::test]
async fn a_trace_that_fails_everywhere_is_an_error_not_a_redirect() {
    let w0 = recent_window_start();
    let c = primary(&["ams", "fra"], w0).await;
    c.transport.fail_traces_from(
        "ams",
        "mtr is not installed on this Probe (apt-get install mtr-tiny)",
    );
    c.transport.fail_traces_from(
        "fra",
        "mtr is not installed on this Probe (apt-get install mtr-tiny)",
    );
    let (status, _, body) = c.post_form("/trace", "src=ams&dst=fra").await;
    assert_eq!(status, 502);
    assert!(body.contains("mtr-tiny"), "{body}");
}

#[tokio::test]
async fn a_trace_that_is_partly_locked_redirects_and_keeps_what_succeeded() {
    let w0 = recent_window_start();
    let c = primary(&["ams", "fra"], w0).await;
    // ams holds the host trace lock; fra's two directions (IPv4 and IPv6)
    // succeed and must be stored and shown, not replaced by 409.
    c.transport
        .fail_traces_from("ams", "ssh failed: busy: trace lock held");
    let clock = c.clock.clone();
    tokio::spawn(async move {
        // Advance the manual clock past the 90 s manual wait deadline once
        // the request is in flight, however long HTTP setup takes.
        for _ in 0..30 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            clock.advance(100);
        }
    });
    let (status, location, body) = c.post_form("/trace", "src=ams&dst=fra&family=ipv4").await;
    assert_eq!(status, 303, "{body}");
    assert_eq!(
        location.as_deref(),
        Some("/pair?src=ams&dst=fra&family=ipv4#traces")
    );
    let rows = c.sql("SELECT source, destination FROM traces").await;
    assert_eq!(rows.len(), 2, "fra's two directions were stored: {rows:?}");
    assert!(rows.iter().all(|r| r["source"] == "fra"), "{rows:?}");
}

#[tokio::test]
async fn trace_now_returns_409_only_when_nothing_succeeded_and_one_is_locked() {
    let w0 = recent_window_start();
    let c = primary(&["ams", "fra"], w0).await;
    for source in ["ams", "fra"] {
        c.transport
            .fail_traces_from(source, "ssh failed: busy: trace lock held");
    }
    let clock = c.clock.clone();
    tokio::spawn(async move {
        // Advance the manual clock past the 90 s manual wait deadline once
        // the request is in flight, however long HTTP setup takes.
        for _ in 0..30 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            clock.advance(100);
        }
    });
    let (status, _, body) = c.post_form("/trace", "src=ams&dst=fra&family=ipv4").await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("already tracing"), "{body}");
    assert_eq!(c.sql("SELECT count() AS n FROM traces").await[0]["n"], 0);
}

#[tokio::test]
async fn only_the_primary_traces() {
    let w0 = recent_window_start();
    let c = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w0))).await;
    let (status, _, _) = c.post_form("/trace", "src=ams&dst=fra").await;
    assert_eq!(status, 403);
    assert!(c.transport.trace_calls().is_empty());
    let (page, _) = c.get_text("/pair?src=ams&dst=fra").await;
    assert!(page.contains("Primary Controller only"));
    assert!(!page.contains("Trace now"));
    c.controller.trace_round().await;
    assert!(c.transport.trace_calls().is_empty());
}

#[tokio::test]
async fn hop_hostnames_are_looked_up_when_a_trace_is_stored_and_can_be_switched_off() {
    let w0 = recent_window_start();
    let c = primary(&["ams", "fra"], w0).await;
    c.transport.set_trace_report(
        "ams",
        "fra",
        "Start: 2026-01-01T00:00:00+0000\nHOST: ams  Loss%   Snt   Last   Avg  Best  Wrst StDev\n  1.|-- 10.0.0.1  0.0% 10 1.0 1.0 1.0 1.0 0.0\n  2.|-- 198.51.100.7  0.0% 10 1.0 1.0 1.0 1.0 0.0\n        198.51.100.8\n  3.|-- 203.0.113.9  0.0% 10 1.0 1.0 1.0 1.0 0.0\n",
    );
    c.transport
        .set_hostname("198.51.100.7", "edge2.example.net");
    c.transport
        .set_hostname("198.51.100.8", "ecmp2.example.net");
    let role = c.controller.primary_role().unwrap();
    c.controller
        .trace_pair_everything(&role, "ams", "fra", None)
        .await
        .unwrap();
    let list = c.get_json("/api/traces?src=ams&dst=fra&family=ipv4").await;
    let t = list
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["source"] == "ams" && t["protocol"] == "icmp")
        .unwrap();
    assert_eq!(t["hops"][1]["host"], "edge2.example.net");
    assert_eq!(t["hops"][1]["addrs"][1], "198.51.100.8");
    assert_eq!(t["hops"][1]["hosts"]["198.51.100.8"], "ecmp2.example.net");
    assert!(t["hops"][0].get("host").is_none(), "no name, no field: {t}");
    let (page, _) = c.get_text("/pair?src=ams&dst=fra").await;
    assert!(
        page.contains("edge2.example.net")
            && page.contains("ecmp2.example.net")
            && page.contains("198.51.100.7")
            && page.contains("198.51.100.8"),
        "both views contain primary and secondary ECMP responders"
    );

    let off = TestController::start_over_with(
        &["ams", "fra"],
        ManualClock::at(shown_from(w0)),
        &FakeAgents::default(),
        |c| {
            c.primary = true;
            c.traces.resolve_hostnames = false;
        },
    )
    .await;
    off.transport.set_hostname("10.0.0.1", "gw.example.net");
    let role = off.controller.primary_role().unwrap();
    off.controller
        .trace_pair_everything(&role, "ams", "fra", None)
        .await
        .unwrap();
    let list = off
        .get_json("/api/traces?src=ams&dst=fra&family=ipv4")
        .await;
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .all(|t| { t["hops"][0].get("host").is_none() && t["hops"][0].get("hosts").is_none() })
    );
}

const ISSUE_32_RAW: &str = include_str!("fixtures/trace-1797910660.txt");

fn legacy_hop(ttl: u32, addr: &str, loss: f64, sent: u32) -> serde_json::Value {
    serde_json::json!({
        "ttl": ttl, "addr": addr, "loss_pct": loss, "sent": sent,
        "last_ms": 1.0, "avg_ms": 1.0, "best_ms": 1.0, "worst_ms": 1.0, "stdev_ms": 0.0
    })
}

/// The hash the old and new parsers agree on for these primary addresses.
fn hash_of(hops: &[(u32, &str)]) -> String {
    let hops: Vec<Hop> = hops
        .iter()
        .map(|(ttl, addr)| Hop {
            ttl: *ttl,
            addr: Some((*addr).into()),
            addrs: Vec::new(),
            loss_pct: 0.0,
            sent: 10,
            last_ms: 1.0,
            avg_ms: 1.0,
            best_ms: 1.0,
            worst_ms: 1.0,
            stdev_ms: 0.0,
            host: None,
            hosts: Default::default(),
            incomplete: false,
        })
        .collect();
    path_hash(&hops)
}

#[tokio::test]
async fn the_issue_32_raw_report_is_inconclusive_and_keeps_the_extra_address() {
    let w0 = recent_window_start();
    let c = primary(&["ord", "ewr"], w0).await;
    c.transport.set_trace_report("ord", "ewr", ISSUE_32_RAW);
    let role = c.controller.primary_role().unwrap();
    let t = c
        .controller
        .trace_pair(
            &role,
            "ord",
            "ewr",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Periodic,
        )
        .await
        .unwrap();
    assert!(t.reached);
    assert!(t.verdict.starts_with("Inconclusive:"), "{}", t.verdict);
    assert!(
        t.verdict.contains("partial/multi-TTL destination sample"),
        "{}",
        t.verdict
    );
    assert!(
        t.verdict.contains("only 8 of the 10 requested probes"),
        "{}",
        t.verdict
    );
    assert!(t.verdict.contains("answered at hop 15"), "{}", t.verdict);
    assert!(!t.verdict.contains("real loss signal"), "{}", t.verdict);
    assert!(!t.verdict.contains("artifact"), "{}", t.verdict);
    assert!(!t.verdict.contains("all 10"), "{}", t.verdict);
    assert!(!t.verdict.contains("did not answer"), "{}", t.verdict);
    assert!(!t.verdict.contains("12.5%"), "{}", t.verdict);
    assert_eq!(t.first_lossy_ttl, None);
    assert_eq!(t.hop_count, 16, "the extra line is not a hop");
    assert_eq!(t.hops[14].ttl, 15);
    assert_eq!(t.hops[14].addrs, ["66.55.132.245", "64.176.215.47"]);
    assert_eq!(t.hops[15].sent, 8);
    assert_eq!(
        t.path_hash, "c800c94165f8bab4",
        "the full raw reproduces the stored hash"
    );

    let rows = c.sql("SELECT requested_count, reached FROM traces").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["requested_count"], 10);
    assert_eq!(rows[0]["reached"], 1);

    let list = c.get_json("/api/traces?src=ord&dst=ewr&family=ipv4").await;
    let t = list
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["source"] == "ord" && t["protocol"] == "icmp")
        .unwrap();
    assert_eq!(t["reached"], true);
    assert_eq!(t["first_lossy_ttl"], serde_json::Value::Null);
    assert!(t["verdict"].as_str().unwrap().starts_with("Inconclusive:"));
    assert_eq!(t["hops"][14]["addr"], "66.55.132.245");
    assert_eq!(t["hops"][14]["addrs"][0], "66.55.132.245");
    assert_eq!(
        t["hops"][14]["addrs"][1], "64.176.215.47",
        "the extra address is kept"
    );
    assert_eq!(t["hops"][15]["addr"], "64.176.215.47");
    assert_eq!(t["hops"][15]["sent"], 8);
    assert!(t["raw"].as_str().unwrap().contains("64.176.215.47"));

    let (page, _) = c.get_text("/pair?src=ord&dst=ewr&family=ipv4").await;
    assert!(page.contains("Inconclusive:"), "{page}");
    assert!(page.contains(r#"class="t-inconclusive""#), "{page}");
    assert!(
        !page.contains(r#"class="t-loss""#),
        "must not be marked as destination loss: {page}"
    );
}

#[tokio::test]
async fn fixed_ttl_destination_outcomes_override_the_ambiguous_path_percentage() {
    let w0 = recent_window_start();
    let c = primary(&["ord", "ewr"], w0).await;
    let destination = "64.176.215.47";
    let raw = (0..10)
        .map(|i| format!("x 29 {i}\nh 29 {destination}\np 29 1000 {i}\n"))
        .collect::<String>();
    let mut dp = parse_dest_probe(&raw, destination.parse().unwrap(), 10, 30, 900, "0.95");
    let hops = pingmesh_export::mtr::parse_report(ISSUE_32_RAW)
        .iter()
        .map(|h| {
            serde_json::json!({
                "ttl": h.ttl, "addr": h.addr, "addrs": h.addrs,
                "loss_pct": h.loss_pct, "sent": h.sent, "last_ms": h.last_ms,
                "avg_ms": h.avg_ms, "best_ms": h.best_ms, "worst_ms": h.worst_ms,
                "stdev_ms": h.stdev_ms, "incomplete": h.incomplete
            })
        })
        .collect::<Vec<serde_json::Value>>();
    c.transport.set_trace_doc(
        "ord",
        "ewr",
        serde_json::json!({
            "format": 1, "peer": "ewr", "addr": destination, "family": 4,
            "protocol": "tcp", "count": 10, "hops": hops, "raw": ISSUE_32_RAW,
            "dest_probe": dp
        }),
    );
    let role = c.controller.primary_role().unwrap();
    let t = c
        .controller
        .trace_pair(
            &role,
            "ord",
            "ewr",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Periodic,
        )
        .await
        .unwrap();
    assert_eq!(
        t.verdict,
        "No loss to the destination: 10 of 10 probes answered within 900 ms."
    );
    assert_eq!(t.first_lossy_ttl, None);
    assert_eq!(t.dest_probe.unwrap().probes.len(), 10);
    let (page, _) = c.get_text("/pair?src=ord&dst=ewr&family=ipv4").await;
    assert!(
        page.contains("No loss to the destination: 10 of 10 probes answered within 900 ms."),
        "{page}"
    );
    assert!(!page.contains(r#"class="t-inconclusive""#), "{page}");
    assert!(!page.contains(r#"class="t-loss""#), "{page}");

    dp.probes[0].outcome = DestOutcome::NoReply;
    dp.probes[1].outcome = DestOutcome::Late;
    assert_eq!(
        pingmesh_controller::traces::dest_probe_verdict(&dp),
        "2 of 10 probes to the destination got no answer within 900 ms (20.0%): a real loss signal."
    );
}

#[tokio::test]
async fn a_complete_unambiguous_destination_sample_still_reports_real_loss() {
    let w0 = recent_window_start();
    let c = primary(&["ams", "fra"], w0).await;
    c.transport
        .set_trace_path("ams", "fra", &["10.0.0.1", "198.51.100.7", "203.0.113.9"]);
    c.transport.set_trace_loss("ams", "fra", &[0.0, 2.0, 2.0]);
    let role = c.controller.primary_role().unwrap();
    let t = c
        .controller
        .trace_pair(
            &role,
            "ams",
            "fra",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Periodic,
        )
        .await
        .unwrap();
    assert!(t.reached);
    assert_eq!(
        t.verdict,
        "2.0% loss to the destination, running on from hop 2: a real loss signal."
    );
    assert_eq!(t.first_lossy_ttl, Some(2));
    let list = c.get_json("/api/traces?src=ams&dst=fra&family=ipv4").await;
    let t = list
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["protocol"] == "icmp")
        .unwrap();
    assert_eq!(t["first_lossy_ttl"], 2);
    assert!(
        t["verdict"]
            .as_str()
            .unwrap()
            .contains("a real loss signal")
    );
    let (page, _) = c.get_text("/pair?src=ams&dst=fra&family=ipv4").await;
    assert!(page.contains(r#"class="t-loss""#), "{page}");
}

#[tokio::test]
async fn intermediate_only_loss_stays_ignored() {
    let w0 = recent_window_start();
    let c = primary(&["ams", "fra"], w0).await;
    c.transport
        .set_trace_path("ams", "fra", &["10.0.0.1", "198.51.100.7", "203.0.113.9"]);
    c.transport.set_trace_loss("ams", "fra", &[0.0, 40.0, 0.0]);
    let role = c.controller.primary_role().unwrap();
    let t = c
        .controller
        .trace_pair(
            &role,
            "ams",
            "fra",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Periodic,
        )
        .await
        .unwrap();
    assert_eq!(
        t.verdict,
        "No loss to the destination. Loss shown on intermediate hops is ignored: routers rate-limit their own replies."
    );
    assert_eq!(t.first_lossy_ttl, None);
}

#[tokio::test]
async fn legacy_stored_rows_stay_readable_are_reclassified_from_raw_and_keep_path_hash_semantics() {
    let w0 = recent_window_start();
    let c = primary(&["ord", "ewr"], w0).await;
    let t0 = shown_from(w0);
    // An old row exactly as the previous parser stored it: no `addrs`, no
    // `host`, no requested count, and the extra-address line only in `raw`.
    let legacy_hops = serde_json::to_string(&vec![
        legacy_hop(1, "10.0.0.1", 0.0, 10),
        legacy_hop(12, "198.51.100.12", 70.0, 10),
        legacy_hop(14, "198.51.100.14", 50.0, 10),
        legacy_hop(15, "66.55.132.245", 10.0, 10),
        legacy_hop(16, "64.176.215.47", 12.5, 8),
    ])
    .unwrap();
    let legacy_hash = hash_of(&[
        (1, "10.0.0.1"),
        (12, "198.51.100.12"),
        (14, "198.51.100.14"),
        (15, "66.55.132.245"),
        (16, "64.176.215.47"),
    ]);
    let row = serde_json::json!({
        "started_at": t0,
        "source": "ord",
        "destination": "ewr",
        "family": "ipv4",
        "protocol": "tcp",
        "reason": "periodic",
        "path_hash": legacy_hash,
        "hop_count": 5,
        "reached": 1,
        "hops": legacy_hops,
        "raw": ISSUE_32_RAW,
    });
    c.exec_sql(&format!(
        "INSERT INTO traces (started_at, source, destination, family, protocol, reason, path_hash, hop_count, reached, hops, raw) FORMAT JSONEachRow\n{row}"
    ))
    .await;

    let list = c.get_json("/api/traces?src=ord&dst=ewr&family=ipv4").await;
    let t = list
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["source"] == "ord")
        .unwrap();
    assert_eq!(t["hop_count"], 5);
    assert_eq!(
        t["hops"][3]["addr"], "66.55.132.245",
        "stored primary stays"
    );
    assert_eq!(
        t["hops"][3]["addrs"][1], "64.176.215.47",
        "recovered from kept raw"
    );
    assert_eq!(t["hops"][4]["sent"], 8);
    assert!(t["verdict"].as_str().unwrap().starts_with("Inconclusive:"));
    assert!(!t["verdict"].as_str().unwrap().contains("real loss signal"));
    assert_eq!(t["first_lossy_ttl"], serde_json::Value::Null);
    assert_eq!(t["path_changed"], false);

    // A new row with the same primary path is not a path change, and the
    // legacy row's hash is the one it is compared with.
    c.clock.set(t0 + 600);
    c.transport.set_trace_path(
        "ord",
        "ewr",
        &[
            "10.0.0.1",
            "198.51.100.12",
            "198.51.100.14",
            "66.55.132.245",
            "64.176.215.47",
        ],
    );
    let role = c.controller.primary_role().unwrap();
    let same = c
        .controller
        .trace_pair(
            &role,
            "ord",
            "ewr",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Periodic,
        )
        .await
        .unwrap();
    assert_eq!(same.path_hash, legacy_hash);
    assert!(!same.path_changed);
    let list = c.get_json("/api/traces?src=ord&dst=ewr&family=ipv4").await;
    let newer = list
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["started_at"] == t0 + 600 && t["protocol"] == "icmp")
        .unwrap();
    assert_eq!(newer["path_changed"], false);

    // Moving a middle hop is still a path change.
    c.clock.set(t0 + 900);
    c.transport.set_trace_path(
        "ord",
        "ewr",
        &[
            "10.0.0.1",
            "198.51.100.99",
            "198.51.100.14",
            "66.55.132.245",
            "64.176.215.47",
        ],
    );
    let moved = c
        .controller
        .trace_pair(
            &role,
            "ord",
            "ewr",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Periodic,
        )
        .await
        .unwrap();
    assert!(moved.path_changed);

    // A legacy row with a complete sample still reports real destination loss.
    let loss_hops = serde_json::to_string(&vec![
        legacy_hop(1, "10.0.0.2", 0.0, 10),
        legacy_hop(2, "198.51.100.8", 2.0, 10),
        legacy_hop(3, "198.51.100.9", 2.0, 10),
    ])
    .unwrap();
    let row = serde_json::json!({
        "started_at": t0,
        "source": "ewr",
        "destination": "ord",
        "family": "ipv4",
        "protocol": "tcp",
        "reason": "periodic",
        "path_hash": hash_of(&[(1, "10.0.0.2"), (2, "198.51.100.8"), (3, "198.51.100.9")]),
        "hop_count": 3,
        "reached": 1,
        "hops": loss_hops,
        "raw": "Start: x\nHOST: ewr  Loss% Snt Last Avg Best Wrst StDev\n  1.|-- 10.0.0.2   0.0% 10 1.0 1.0 1.0 1.0 0.0\n  2.|-- 198.51.100.8   2.0% 10 1.0 1.0 1.0 1.0 0.0\n  3.|-- 198.51.100.9   2.0% 10 1.0 1.0 1.0 1.0 0.0\n",
    });
    c.exec_sql(&format!(
        "INSERT INTO traces (started_at, source, destination, family, protocol, reason, path_hash, hop_count, reached, hops, raw) FORMAT JSONEachRow\n{row}"
    ))
    .await;
    let list = c.get_json("/api/traces?src=ord&dst=ewr&family=ipv4").await;
    let reverse = list
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["source"] == "ewr" && t["destination"] == "ord")
        .unwrap();
    assert_eq!(
        reverse["verdict"],
        "2.0% loss to the destination, running on from hop 2: a real loss signal."
    );
    assert_eq!(reverse["first_lossy_ttl"], 2);
}

#[tokio::test]
async fn automatic_traces_from_one_source_never_overlap_even_to_different_destinations() {
    let w0 = recent_window_start();
    let c = TestController::start_over_with(
        &["ams", "fra", "lon"],
        ManualClock::at(shown_from(w0)),
        &FakeAgents::default(),
        |cfg| {
            cfg.primary = true;
            // A round queues 4 baseline traces, all from ams (to two
            // destinations, both Meshes), so overlap would be visible.
            cfg.collector.interval_secs = 7200;
        },
    )
    .await;
    c.transport.slow_traces(120);
    c.clock.set(shown_from(w0));
    c.controller.trace_round().await;
    let calls = c.transport.trace_calls();
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert!(calls.iter().all(|t| t.source == "ams"), "{calls:?}");
    assert!(calls.iter().any(|t| t.peer == "fra") && calls.iter().any(|t| t.peer == "lon"));
    assert!(calls.iter().any(|t| t.family == 4) && calls.iter().any(|t| t.family == 6));
    assert_eq!(
        c.transport.max_traces_in_flight_on("ams"),
        1,
        "automatic traces from one Probe must not overlap"
    );
    assert_eq!(c.transport.max_traces_in_flight(), 1);
    let rows = c.sql("SELECT count() AS n FROM traces").await;
    assert_eq!(
        rows[0]["n"], 4,
        "all four traces still ran, one after the other"
    );
}

#[tokio::test]
async fn a_second_automatic_trace_on_the_same_probe_says_busy_while_one_runs() {
    let w0 = recent_window_start();
    let c = primary(&["ams", "fra", "lon"], w0).await;
    c.transport.slow_traces(200);
    let role = c.controller.primary_role().unwrap();
    let run = |s: &'static str, d: &'static str| {
        let c = &c;
        let role = &role;
        async move {
            c.controller
                .trace_pair(
                    role,
                    s,
                    d,
                    Family::Ipv4,
                    TraceProtocol::Icmp,
                    Reason::Periodic,
                )
                .await
        }
    };
    let (a, b) = tokio::join!(run("ams", "fra"), run("ams", "lon"));
    let mut errors = Vec::new();
    for r in [&a, &b] {
        if let Err(e) = r {
            errors.push(format!("{e:#}"));
        }
    }
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("busy"), "{errors:?}");
    assert_eq!(c.transport.max_traces_in_flight_on("ams"), 1);

    // Different source Probes may still run side by side: serialization is
    // per Probe, not fleet-wide.
    c.transport.slow_traces(120);
    let (a, b) = tokio::join!(run("ams", "fra"), run("fra", "ams"));
    assert!(a.is_ok() && b.is_ok(), "{a:?} {b:?}");
    assert_eq!(c.transport.max_traces_in_flight_on("ams"), 1);
    assert_eq!(c.transport.max_traces_in_flight_on("fra"), 1);
    assert!(c.transport.max_traces_in_flight() >= 2);
}

/// The old parser dropped mtr's extra-address lines and the old verdict used
/// the last main hop alone, with no requested-count or multi-TTL check.
fn old_classification(raw: &str) -> String {
    let hops: Vec<Hop> = pingmesh_export::mtr::parse_report(raw)
        .into_iter()
        .map(|h| Hop {
            ttl: h.ttl,
            addr: h.addr,
            addrs: Vec::new(),
            loss_pct: h.loss_pct,
            sent: h.sent,
            last_ms: h.last_ms,
            avg_ms: h.avg_ms,
            best_ms: h.best_ms,
            worst_ms: h.worst_ms,
            stdev_ms: h.stdev_ms,
            host: None,
            hosts: Default::default(),
            incomplete: false,
        })
        .collect();
    let last = hops.last().unwrap();
    if last.loss_pct >= 0.5 {
        format!(
            "{:.1}% loss to the destination: a real loss signal.",
            last.loss_pct
        )
    } else if hops.iter().any(|h| h.loss_pct >= 0.5) {
        "No loss to the destination. Loss shown on intermediate hops is ignored.".into()
    } else {
        "No loss to the destination.".into()
    }
}

fn replayed_hops(raw: &str) -> Vec<Hop> {
    pingmesh_export::mtr::parse_report(raw)
        .into_iter()
        .map(|h| Hop {
            ttl: h.ttl,
            addr: h.addr,
            addrs: h.addrs,
            loss_pct: h.loss_pct,
            sent: h.sent,
            last_ms: h.last_ms,
            avg_ms: h.avg_ms,
            best_ms: h.best_ms,
            worst_ms: h.worst_ms,
            stdev_ms: h.stdev_ms,
            host: None,
            hosts: Default::default(),
            incomplete: false,
        })
        .collect()
}

/// Replays archived/representative raw reports through both classifications
/// without running mtr: the issue's partial/multi-TTL pattern stops being a
/// real loss signal, while a whole-run destination loss and intermediate-only
/// loss keep their ADR-0010 meaning.
#[test]
fn replaying_raw_reports_compares_old_and_new_classifications() {
    let issue = ISSUE_32_RAW;
    // A complete, unambiguous loss (all 10 probes at a single destination TTL).
    let positive = "Start: x\nHOST: ord  Loss% Snt Last Avg Best Wrst StDev\n  1.|-- 10.0.0.1  0.0% 10 1.0 1.0 1.0 1.0 0.0\n  2.|-- 198.51.100.8  2.0% 10 1.0 1.0 1.0 1.0 0.0\n  3.|-- 198.51.100.9  2.0% 10 1.0 1.0 1.0 1.0 0.0\n";
    // Loss that does not continue to the destination (ADR-0010).
    let intermediate = "Start: x\nHOST: ord  Loss% Snt Last Avg Best Wrst StDev\n  1.|-- 10.0.0.1  0.0% 10 1.0 1.0 1.0 1.0 0.0\n  2.|-- 198.51.100.8  40.0% 10 1.0 1.0 1.0 1.0 0.0\n  3.|-- 198.51.100.9  0.0% 10 1.0 1.0 1.0 1.0 0.0\n";
    // The destination answered at TTL 2 as an extra address and at TTL 3
    // with the full 10 probes: still a variable path, not a whole-run sample.
    let multi_ttl = "Start: x\nHOST: ord  Loss% Snt Last Avg Best Wrst StDev\n  1.|-- 10.0.0.1  0.0% 10 1.0 1.0 1.0 1.0 0.0\n  2.|-- 198.51.100.8  20.0% 10 1.0 1.0 1.0 1.0 0.0\n        198.51.100.9\n  3.|-- 198.51.100.9  20.0% 10 1.0 1.0 1.0 1.0 0.0\n";
    // A partial last-hop sample at one TTL only.
    let partial = "Start: x\nHOST: ord  Loss% Snt Last Avg Best Wrst StDev\n  1.|-- 10.0.0.1  0.0% 10 1.0 1.0 1.0 1.0 0.0\n  2.|-- 198.51.100.9  25.0% 8 1.0 1.0 1.0 1.0 0.0\n";

    assert!(old_classification(issue).contains("real loss signal"));
    let hops = replayed_hops(issue);
    let new = pingmesh_controller::traces::verdict_for(&hops, true, 10);
    assert!(new.starts_with("Inconclusive:"), "{new}");
    assert!(!new.contains("real loss signal"), "{new}");
    assert!(!new.contains("artifact"), "{new}");
    assert!(!new.contains("all 10"), "{new}");
    assert_eq!(
        pingmesh_controller::traces::first_lossy_hop_for(&hops, true, 10),
        None
    );

    assert!(old_classification(positive).contains("real loss signal"));
    let hops = replayed_hops(positive);
    let new = pingmesh_controller::traces::verdict_for(&hops, true, 10);
    assert_eq!(
        new,
        "2.0% loss to the destination, running on from hop 2: a real loss signal."
    );
    assert_eq!(
        pingmesh_controller::traces::first_lossy_hop_for(&hops, true, 10),
        Some(2)
    );

    assert!(old_classification(intermediate).contains("ignored"));
    let hops = replayed_hops(intermediate);
    let new = pingmesh_controller::traces::verdict_for(&hops, true, 10);
    assert_eq!(
        new,
        "No loss to the destination. Loss shown on intermediate hops is ignored: routers rate-limit their own replies."
    );
    assert_eq!(
        pingmesh_controller::traces::first_lossy_hop_for(&hops, true, 10),
        None
    );

    assert!(old_classification(multi_ttl).contains("real loss signal"));
    let hops = replayed_hops(multi_ttl);
    let new = pingmesh_controller::traces::verdict_for(&hops, true, 10);
    assert!(
        new.contains("Inconclusive: multi-TTL destination sample"),
        "{new}"
    );
    assert!(!new.contains("real loss signal"), "{new}");

    assert!(old_classification(partial).contains("real loss signal"));
    let hops = replayed_hops(partial);
    let new = pingmesh_controller::traces::verdict_for(&hops, true, 10);
    assert!(
        new.contains("Inconclusive: partial destination sample"),
        "{new}"
    );
    assert!(!new.contains("real loss signal"), "{new}");
}

/// Build the Agent JSON document a trace from a raw report would print,
/// with explicit peer address and requested count.
fn report_doc(raw: &str, addr: &str, count: u32) -> serde_json::Value {
    let hops: Vec<serde_json::Value> = pingmesh_export::mtr::parse_report(raw)
        .into_iter()
        .map(|h| {
            serde_json::json!({
                "ttl": h.ttl, "addr": h.addr, "addrs": h.addrs,
                "loss_pct": h.loss_pct, "sent": h.sent,
                "last_ms": h.last_ms, "avg_ms": h.avg_ms,
                "best_ms": h.best_ms, "worst_ms": h.worst_ms,
                "stdev_ms": h.stdev_ms, "incomplete": h.incomplete
            })
        })
        .collect();
    serde_json::json!({
        "format": 1, "peer": "peer", "addr": addr, "family": 4,
        "protocol": "tcp", "port": 7070, "count": count, "hops": hops, "raw": raw
    })
}

const COMPLETE_80: &str = "Start: x\nHOST: ord  Loss% Snt Last Avg Best Wrst StDev\n  1.|-- 10.0.0.1  0.0% 10 1.0 1.0 1.0 1.0 0.0\n  2.|-- 198.51.100.8  80.0% 10 1.0 1.0 1.0 1.0 0.0\n        198.51.100.9\n  3.|-- 203.0.113.9  80.0% 10 1.0 1.0 1.0 1.0 0.0\n";
const PARTIAL_ZERO: &str = "Start: x\nHOST: ord  Loss% Snt Last Avg Best Wrst StDev\n  1.|-- 10.0.0.1  0.0% 10 1.0 1.0 1.0 1.0 0.0\n  2.|-- 203.0.113.9  0.0% 8 1.0 1.0 1.0 1.0 0.0\n";
const MULTI_TTL_ONLY: &str = "Start: x\nHOST: ord  Loss% Snt Last Avg Best Wrst StDev\n  1.|-- 10.0.0.1  0.0% 10 1.0 1.0 1.0 1.0 0.0\n  2.|-- 198.51.100.8  20.0% 10 1.0 1.0 1.0 1.0 0.0\n        203.0.113.9\n  3.|-- 203.0.113.9  20.0% 10 1.0 1.0 1.0 1.0 0.0\n";
const MULTI_TTL_MAIN: &str = "Start: x\nHOST: ord  Loss% Snt Last Avg Best Wrst StDev\n  1.|-- 10.0.0.1  0.0% 10 1.0 1.0 1.0 1.0 0.0\n  2.|-- 203.0.113.9  0.0% 10 1.0 1.0 1.0 1.0 0.0\n  3.|-- 198.51.100.8  0.0% 10 1.0 1.0 1.0 1.0 0.0\n  4.|-- 203.0.113.9  20.0% 10 1.0 1.0 1.0 1.0 0.0\n";
const DEST_EARLIER_ONLY: &str = "Start: x\nHOST: ord  Loss% Snt Last Avg Best Wrst StDev\n  1.|-- 10.0.0.1  0.0% 10 1.0 1.0 1.0 1.0 0.0\n  2.|-- 198.51.100.8  50.0% 10 1.0 1.0 1.0 1.0 0.0\n        203.0.113.9\n  3.|-- ???  100.0 10 0.0 0.0 0.0 0.0 0.0\n";

#[tokio::test]
async fn complete_high_loss_fixture_stays_real_loss_and_never_an_artifact() {
    let w0 = recent_window_start();
    let c = primary(&["ord", "ewr"], w0).await;
    c.transport.set_trace_report("ord", "ewr", COMPLETE_80);
    let role = c.controller.primary_role().unwrap();
    let t = c
        .controller
        .trace_pair(
            &role,
            "ord",
            "ewr",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Periodic,
        )
        .await
        .unwrap();
    assert_eq!(
        t.verdict,
        "80.0% loss to the destination, running on from hop 2: a real loss signal."
    );
    assert!(!t.verdict.contains("artifact"), "{}", t.verdict);
    assert_eq!(t.first_lossy_ttl, Some(2));
    assert_eq!(t.hops[1].addrs, ["198.51.100.8", "198.51.100.9"]);
    let (page, _) = c.get_text("/pair?src=ord&dst=ewr&family=ipv4").await;
    assert!(page.contains(r#"class="t-loss""#), "{page}");
    assert!(!page.contains("artifact"), "{page}");
}

#[tokio::test]
async fn independent_partial_zero_multi_ttl_and_dest_earlier_only_cases_are_inconclusive() {
    let w0 = recent_window_start();
    let c = primary(&["ord", "ewr"], w0).await;
    let role = c.controller.primary_role().unwrap();
    let run = |peer: &'static str, raw: &'static str, addr: &'static str, count: u32| {
        let c = &c;
        let role = &role;
        async move {
            c.transport
                .set_trace_doc("ord", peer, report_doc(raw, addr, count));
            c.controller
                .trace_pair(
                    role,
                    "ord",
                    "ewr",
                    Family::Ipv4,
                    TraceProtocol::Icmp,
                    Reason::Periodic,
                )
                .await
                .unwrap()
        }
    };

    // Partial last hop with 0% shown: still inconclusive, not "No loss".
    let t = run("ewr", PARTIAL_ZERO, "203.0.113.9", 10).await;
    assert!(
        t.verdict
            .starts_with("Inconclusive: partial destination sample"),
        "{}",
        t.verdict
    );
    assert!(
        !t.verdict.contains("No loss to the destination"),
        "{}",
        t.verdict
    );
    assert!(!t.verdict.contains("artifact"), "{}", t.verdict);
    assert_eq!(t.first_lossy_ttl, None);

    // Multi-TTL with the full requested count, destination in an extra line.
    c.clock.advance(600);
    let t = run("ewr", MULTI_TTL_ONLY, "203.0.113.9", 10).await;
    assert!(
        t.verdict
            .starts_with("Inconclusive: multi-TTL destination sample"),
        "{}",
        t.verdict
    );
    assert!(!t.verdict.contains("real loss signal"), "{}", t.verdict);
    assert_eq!(t.first_lossy_ttl, None);

    // Multi-TTL with the destination on two main lines.
    c.clock.advance(600);
    let t = run("ewr", MULTI_TTL_MAIN, "203.0.113.9", 10).await;
    assert!(
        t.verdict
            .starts_with("Inconclusive: multi-TTL destination sample"),
        "{}",
        t.verdict
    );
    assert!(!t.verdict.contains("real loss signal"), "{}", t.verdict);
    assert_eq!(t.first_lossy_ttl, None);

    // Destination answered only at an earlier TTL (extra line), last hop
    // silent: inconclusive, never "did not answer".
    c.clock.advance(600);
    let t = run("ewr", DEST_EARLIER_ONLY, "203.0.113.9", 10).await;
    assert!(
        t.verdict
            .starts_with("Inconclusive: variable-path destination sample"),
        "{}",
        t.verdict
    );
    assert!(t.verdict.contains("answered at hop 2"), "{}", t.verdict);
    assert!(!t.verdict.contains("did not answer"), "{}", t.verdict);
    assert!(!t.verdict.contains("multi-TTL"), "{}", t.verdict);
    assert!(!t.verdict.contains("real loss signal"), "{}", t.verdict);
    assert_eq!(t.first_lossy_ttl, None);
    let rows = c
        .sql("SELECT requested_count, destination_addr, reached FROM traces ORDER BY started_at")
        .await;
    let earlier = rows
        .iter()
        .find(|r| r["destination_addr"] == "203.0.113.9")
        .unwrap();
    assert_eq!(earlier["requested_count"], 10);
    assert_eq!(
        earlier["reached"], 1,
        "the destination answered at an earlier TTL"
    );
}

#[tokio::test]
async fn requested_count_comes_from_the_trace_run_not_the_current_config() {
    let w0 = recent_window_start();
    let c = primary(&["ord", "ewr"], w0).await;
    let role = c.controller.primary_role().unwrap();
    // Config count is 10. A trace run with count 4 and 4 sent per hop is
    // complete for that run and still reports loss.
    let raw4 = "Start: x\nHOST: ord  Loss% Snt Last Avg Best Wrst StDev\n  1.|-- 10.0.0.1  0.0% 4 1.0 1.0 1.0 1.0 0.0\n  2.|-- 203.0.113.9  25.0% 4 1.0 1.0 1.0 1.0 0.0\n";
    c.transport
        .set_trace_doc("ord", "ewr", report_doc(raw4, "203.0.113.9", 4));
    let t = c
        .controller
        .trace_pair(
            &role,
            "ord",
            "ewr",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Periodic,
        )
        .await
        .unwrap();
    assert_eq!(
        t.verdict,
        "25.0% loss to the destination, running on from hop 2: a real loss signal."
    );
    assert_eq!(t.first_lossy_ttl, Some(2));

    // Agent JSON count 10, but every hop reports only 8 sent: partial.
    c.clock.advance(600);
    let raw8 = "Start: x\nHOST: ord  Loss% Snt Last Avg Best Wrst StDev\n  1.|-- 10.0.0.1  0.0% 8 1.0 1.0 1.0 1.0 0.0\n  2.|-- 203.0.113.9  25.0% 8 1.0 1.0 1.0 1.0 0.0\n";
    c.transport
        .set_trace_doc("ord", "ewr", report_doc(raw8, "203.0.113.9", 10));
    let t = c
        .controller
        .trace_pair(
            &role,
            "ord",
            "ewr",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Periodic,
        )
        .await
        .unwrap();
    assert!(
        t.verdict
            .starts_with("Inconclusive: partial destination sample"),
        "{}",
        t.verdict
    );
    assert!(!t.verdict.contains("real loss signal"), "{}", t.verdict);

    // Agent JSON count 20, last hop sent 10: inconsistent/partial.
    c.clock.advance(600);
    let raw10 = "Start: x\nHOST: ord  Loss% Snt Last Avg Best Wrst StDev\n  1.|-- 10.0.0.1  0.0% 10 1.0 1.0 1.0 1.0 0.0\n  2.|-- 203.0.113.9  20.0% 10 1.0 1.0 1.0 1.0 0.0\n";
    c.transport
        .set_trace_doc("ord", "ewr", report_doc(raw10, "203.0.113.9", 20));
    let t = c
        .controller
        .trace_pair(
            &role,
            "ord",
            "ewr",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Periodic,
        )
        .await
        .unwrap();
    assert!(
        t.verdict
            .starts_with("Inconclusive: partial destination sample"),
        "{}",
        t.verdict
    );
    assert!(!t.verdict.contains("real loss signal"), "{}", t.verdict);
    let rows = c
        .sql("SELECT requested_count FROM traces ORDER BY started_at")
        .await;
    let counts: Vec<_> = rows.iter().map(|r| r["requested_count"].clone()).collect();
    assert_eq!(
        counts,
        vec![
            serde_json::json!(4),
            serde_json::json!(10),
            serde_json::json!(20)
        ]
    );
}

#[tokio::test]
async fn extra_responders_on_a_new_trace_do_not_change_path_hash_or_path_changed() {
    let w0 = recent_window_start();
    let c = primary(&["ord", "ewr"], w0).await;
    let role = c.controller.primary_role().unwrap();
    let raw_a = "Start: x\nHOST: ord  Loss% Snt Last Avg Best Wrst StDev\n  1.|-- 10.0.0.1  0.0% 10 1.0 1.0 1.0 1.0 0.0\n  2.|-- 198.51.100.8  0.0% 10 1.0 1.0 1.0 1.0 0.0\n        198.51.100.9\n  3.|-- 203.0.113.9  0.0% 10 1.0 1.0 1.0 1.0 0.0\n";
    let raw_b = "Start: x\nHOST: ord  Loss% Snt Last Avg Best Wrst StDev\n  1.|-- 10.0.0.1  0.0% 10 1.0 1.0 1.0 1.0 0.0\n  2.|-- 198.51.100.8  0.0% 10 1.0 1.0 1.0 1.0 0.0\n        198.51.100.77\n  3.|-- 203.0.113.99  0.0% 10 1.0 1.0 1.0 1.0 0.0\n";
    c.transport.set_trace_report("ord", "ewr", raw_a);
    let a = c
        .controller
        .trace_pair(
            &role,
            "ord",
            "ewr",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Periodic,
        )
        .await
        .unwrap();
    c.clock.advance(600);
    c.transport.set_trace_report("ord", "ewr", raw_b);
    let b = c
        .controller
        .trace_pair(
            &role,
            "ord",
            "ewr",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Periodic,
        )
        .await
        .unwrap();
    assert_eq!(
        a.path_hash, b.path_hash,
        "extra responders and last-hop peer address do not hash"
    );
    assert!(!b.path_changed);
}

#[tokio::test]
async fn old_schema_upgrades_keeps_legacy_rows_and_is_idempotent() {
    let w0 = recent_window_start();
    let c = primary(&["ord", "ewr"], w0).await;
    let t0 = shown_from(w0);
    // Replace `traces` with the 11-column table v0.3.1 created.
    c.exec_sql("DROP TABLE traces").await;
    c.exec_sql(
        "CREATE TABLE traces (
            started_at  DateTime('UTC'),
            source      LowCardinality(String),
            destination LowCardinality(String),
            family      Enum8('ipv4' = 4, 'ipv6' = 6),
            protocol    Enum8('tcp' = 1, 'icmp' = 2),
            reason      Enum8('manual' = 1, 'transition' = 2, 'periodic' = 3),
            path_hash   String,
            hop_count   UInt16,
            reached     UInt8,
            hops        String,
            raw         String
        ) ENGINE = MergeTree
        ORDER BY (source, destination, family, protocol, started_at)
        TTL started_at + INTERVAL 90 DAY",
    )
    .await;
    // A legacy row with the issue #32 pattern (no `addrs`, no `host`).
    let legacy_hops = serde_json::to_string(&vec![
        legacy_hop(1, "169.254.169.254", 0.0, 10),
        legacy_hop(15, "66.55.132.245", 10.0, 10),
        legacy_hop(16, "64.176.215.47", 12.5, 8),
    ])
    .unwrap();
    let hash = hash_of(&[
        (1, "169.254.169.254"),
        (15, "66.55.132.245"),
        (16, "64.176.215.47"),
    ]);
    let row = serde_json::json!({
        "started_at": t0, "source": "ord", "destination": "ewr",
        "family": "ipv4", "protocol": "tcp", "reason": "periodic",
        "path_hash": hash, "hop_count": 3, "reached": 1,
        "hops": legacy_hops, "raw": ISSUE_32_RAW,
    });
    c.exec_sql(&format!(
        "INSERT INTO traces (started_at, source, destination, family, protocol, reason, path_hash, hop_count, reached, hops, raw) FORMAT JSONEachRow\n{row}"
    ))
    .await;

    let agents = FakeAgents::default();
    let c = c.restart_over_with(&agents, |_| {}).await;
    let cols = c
        .sql(
            "SELECT name, type FROM system.columns
             WHERE database = currentDatabase() AND table = 'traces'
               AND name IN ('requested_count', 'destination_addr', 'dest_probe', 'host_state',
                            'trace_id', 'origin', 'episode_key', 'timing', 'path_error')",
        )
        .await;
    let col = |name: &str| {
        cols.iter()
            .find(|r| r["name"] == name)
            .unwrap_or_else(|| panic!("missing {name}: {cols:?}"))["type"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(col("requested_count"), "UInt32");
    assert_eq!(col("destination_addr"), "String");
    assert_eq!(col("dest_probe"), "String");
    assert_eq!(col("host_state"), "String");
    assert_eq!(col("trace_id"), "String");
    assert_eq!(col("origin"), "LowCardinality(String)");
    assert_eq!(col("episode_key"), "String");
    assert_eq!(col("timing"), "String");
    assert_eq!(col("path_error"), "String");

    let old = c
        .sql("SELECT requested_count, destination_addr, dest_probe, host_state, reached, path_hash, trace_id, origin, episode_key, timing, path_error FROM traces")
        .await;
    assert_eq!(old.len(), 1);
    assert_eq!(old[0]["requested_count"], 0);
    assert_eq!(old[0]["destination_addr"], "");
    assert_eq!(old[0]["dest_probe"], "");
    assert_eq!(old[0]["host_state"], "");
    assert_eq!(old[0]["path_hash"], hash);
    for col in ["trace_id", "origin", "episode_key", "timing", "path_error"] {
        assert_eq!(old[0][col], "", "old row default for {col}");
    }
    let list = c.get_json("/api/traces?src=ord&dst=ewr&family=ipv4").await;
    let t = &list.as_array().unwrap()[0];
    assert_eq!(t["hop_count"], 3);
    assert_eq!(
        t["hops"][1]["addrs"][1], "64.176.215.47",
        "recovered from raw"
    );
    assert!(
        t["verdict"].as_str().unwrap().starts_with("Inconclusive:"),
        "{t}"
    );
    assert!(!t["verdict"].as_str().unwrap().contains("real loss signal"));
    assert_eq!(t["first_lossy_ttl"], serde_json::Value::Null);
    assert!(
        t.get("host_state").is_none(),
        "old row has no host_state: {t}"
    );

    // A new trace stores the new columns.
    c.clock.set(t0 + 600);
    let role = c.controller.primary_role().unwrap();
    let new_t = c
        .controller
        .trace_pair(
            &role,
            "ord",
            "ewr",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Periodic,
        )
        .await
        .unwrap();
    assert_eq!(new_t.hop_count, 2);
    let rows = c
        .sql("SELECT requested_count, destination_addr, hops FROM traces ORDER BY started_at")
        .await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1]["requested_count"], 10);
    assert_eq!(rows[1]["destination_addr"], "192.0.2.3");
    assert!(rows[1]["hops"].as_str().unwrap().contains("\"addrs\""));

    // Restarting again is idempotent.
    let agents = FakeAgents::default();
    let c = c.restart_over_with(&agents, |_| {}).await;
    let cols2 = c
        .sql(
            "SELECT name, type FROM system.columns
             WHERE database = currentDatabase() AND table = 'traces'
               AND name IN ('requested_count', 'destination_addr', 'dest_probe', 'host_state')
             ORDER BY name",
        )
        .await;
    assert_eq!(cols2.len(), 4);
    assert_eq!(c.sql("SELECT count() AS n FROM traces").await[0]["n"], 2);
}

#[tokio::test]
async fn host_state_is_captured_with_new_traces_without_changing_real_loss_or_old_rows() {
    let w0 = recent_window_start();
    let c = primary(&["ord", "ewr"], w0).await;
    let t0 = shown_from(w0);
    let role = c.controller.primary_role().unwrap();
    c.transport
        .set_trace_path("ord", "ewr", &["10.0.0.1", "198.51.100.7", "203.0.113.9"]);
    c.transport.set_trace_loss("ord", "ewr", &[0.0, 80.0, 80.0]);
    let host_lines = [
        "h\tconntrack_count\t2345",
        "h\tconntrack_max\t7680",
        "h\tload1\t0.42",
        "h\tsteal_pct\t1.25",
        "h\tnft_present\t1",
        "h\tnft_table_handle\t7",
        "h\tfirewall_generation\t4",
        "h\tfirewall_applied_at\t1766300000",
        "h\tsoftnet_dropped\t0",
        "h\tnic_rx_dropped\t0",
        "h\tnic_tx_dropped\t2",
        "h\tnic_rx_errors\t0",
        "h\tnic_tx_errors\t0",
        "h\tqdisc_dropped\t0",
        "h\tqdisc_overlimits\t0",
        "h\tdmesg_table_full\t13",
        "h\tnft_line\ttcp dport 7070 ip saddr @probes4 counter packets 10 bytes 600 accept",
        "h\tnft_line\ttcp dport 7070 counter packets 3 bytes 180 comment \"Agent port from a sender that is not a peer: dropped\"",
        "h\tnft_line\tcounter packets 20000 bytes 1200000 comment \"no rule matched: dropped by policy\"",
    ]
    .join("\n")
        + "\n";
    c.transport.set_host_state_output("ord", &host_lines);
    let trace = c
        .controller
        .trace_pair(
            &role,
            "ord",
            "ewr",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Periodic,
        )
        .await
        .unwrap();
    assert_eq!(
        trace.verdict,
        "80.0% loss to the destination, running on from hop 2: a real loss signal."
    );
    assert_eq!(trace.first_lossy_ttl, Some(2));
    assert_eq!(c.transport.host_state_calls(), vec!["ord"]);
    let hs = trace.host_state.as_ref().expect("captured host state");
    assert_eq!(hs.nf_conntrack_count, Some(2345));
    assert_eq!(hs.nf_conntrack_max, Some(7680));
    assert_eq!(hs.firewall_generation, Some(4));
    assert_eq!(hs.dmesg_table_full, Some(13));
    assert_eq!(hs.nft_counters["non_peer_agent_port_dropped"].packets, 3);
    assert_eq!(hs.nft_counters["policy_dropped"].packets, 20000);

    let rows = c.sql("SELECT host_state FROM traces").await;
    assert_eq!(rows.len(), 1);
    let raw = rows[0]["host_state"].as_str().unwrap();
    assert!(!raw.is_empty());
    let stored: serde_json::Value = serde_json::from_str(raw).unwrap();
    assert_eq!(stored["nf_conntrack_count"], 2345);
    assert_eq!(stored["nft_counters"]["peer_tcp_accept_v4"]["packets"], 10);
    assert!(raw.len() <= pingmesh_controller::host_state::MAX_HOST_STATE_BYTES);

    let list = c.get_json("/api/traces?src=ord&dst=ewr&family=ipv4").await;
    let t = &list.as_array().unwrap()[0];
    assert_eq!(t["host_state"]["firewall_generation"], 4);
    assert_eq!(t["verdict"], trace.verdict);
    assert_eq!(t["first_lossy_ttl"], 2);
    assert!(
        t["raw"].as_str().unwrap().contains("HOST:"),
        "raw preserved"
    );

    // A failed capture must not lose the trace; the column stays ''.
    c.clock.set(t0 + 600);
    c.transport
        .fail_host_state_from("ord", "ssh: host state timed out");
    let trace2 = c
        .controller
        .trace_pair(
            &role,
            "ord",
            "ewr",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Periodic,
        )
        .await
        .unwrap();
    assert!(trace2.host_state.is_none());
    assert!(trace2.verdict.contains("a real loss signal"));
    let rows2 = c
        .sql("SELECT host_state FROM traces ORDER BY started_at")
        .await;
    assert_eq!(rows2.len(), 2);
    assert!(!rows2[0]["host_state"].as_str().unwrap().is_empty());
    assert_eq!(rows2[1]["host_state"], "");

    // An old row (stored without host_state) still reads, with no field in the API.
    c.exec_sql("DROP TABLE traces").await;
    c.exec_sql(
        "CREATE TABLE traces (
            started_at  DateTime('UTC'),
            source      LowCardinality(String),
            destination LowCardinality(String),
            family      Enum8('ipv4' = 4, 'ipv6' = 6),
            protocol    Enum8('tcp' = 1, 'icmp' = 2),
            reason      Enum8('manual' = 1, 'transition' = 2, 'periodic' = 3),
            path_hash   String,
            hop_count   UInt16,
            reached     UInt8,
            hops        String,
            raw         String,
            requested_count UInt32 DEFAULT 0,
            destination_addr String DEFAULT '',
            dest_probe String DEFAULT ''
        ) ENGINE = MergeTree
        ORDER BY (source, destination, family, protocol, started_at)
        TTL started_at + INTERVAL 90 DAY",
    )
    .await;
    let old_hops = serde_json::to_string(&vec![
        legacy_hop(1, "10.0.0.1", 0.0, 10),
        legacy_hop(2, "203.0.113.9", 0.0, 10),
    ])
    .unwrap();
    let old_row = serde_json::json!({
        "started_at": t0, "source": "ord", "destination": "ewr",
        "family": "ipv4", "protocol": "tcp", "reason": "periodic",
        "path_hash": hash_of(&[(1, "10.0.0.1"), (2, "203.0.113.9")]),
        "hop_count": 2, "reached": 1, "hops": old_hops, "raw": "",
    });
    c.exec_sql(&format!(
        "INSERT INTO traces (started_at, source, destination, family, protocol, reason, path_hash, hop_count, reached, hops, raw) FORMAT JSONEachRow\n{old_row}"
    ))
    .await;
    let agents = FakeAgents::default();
    let c = c.restart_over_with(&agents, |_| {}).await;
    let old = c.sql("SELECT host_state FROM traces").await;
    assert_eq!(old[0]["host_state"], "");
    // An old binary's insert (naming only the old columns) still works after
    // the additive column exists, and gets the empty default.
    let old_row2 = serde_json::json!({
        "started_at": t0 + 1, "source": "ord", "destination": "ewr",
        "family": "ipv4", "protocol": "tcp", "reason": "periodic",
        "path_hash": hash_of(&[(1, "10.0.0.1"), (2, "203.0.113.9")]),
        "hop_count": 2, "reached": 1, "hops": old_hops, "raw": "",
    });
    c.exec_sql(&format!(
        "INSERT INTO traces (started_at, source, destination, family, protocol, reason, path_hash, hop_count, reached, hops, raw) FORMAT JSONEachRow\n{old_row2}"
    ))
    .await;
    let both = c
        .sql("SELECT host_state, timing, path_error, trace_id, origin, episode_key FROM traces ORDER BY started_at")
        .await;
    assert_eq!(both.len(), 2);
    assert!(both.iter().all(|r| r["host_state"] == ""));
    for col in ["timing", "path_error", "trace_id", "origin", "episode_key"] {
        assert!(
            both.iter().all(|r| r[col] == ""),
            "old binary insert default for {col}: {both:?}"
        );
    }
    let list = c.get_json("/api/traces?src=ord&dst=ewr&family=ipv4").await;
    let old_t = &list.as_array().unwrap()[0];
    assert_eq!(old_t["verdict"], "No loss to the destination.");
    assert!(old_t.get("host_state").is_none());
    assert!(
        old_t.get("timing").is_none(),
        "old row has no timing: {old_t}"
    );
    assert!(
        old_t.get("path_error").is_none(),
        "old row has no path_error: {old_t}"
    );
}

#[tokio::test]
async fn legacy_unreached_and_empty_rows_read_without_panic_or_false_claims() {
    let w0 = recent_window_start();
    let c = primary(&["ord", "ewr"], w0).await;
    let t0 = shown_from(w0);
    let unreached_hops = serde_json::to_string(&vec![
        legacy_hop(1, "10.0.0.1", 0.0, 10),
        legacy_hop(2, "198.51.100.8", 40.0, 10),
        legacy_hop(3, "203.0.113.9", 0.0, 10),
    ])
    .unwrap();
    for (ts, reached, hops, raw) in [
        (t0, 0u8, unreached_hops, String::new()),
        (t0 + 1, 0, "[]".to_string(), String::new()),
    ] {
        let row = serde_json::json!({
            "started_at": ts, "source": "ord", "destination": "ewr",
            "family": "ipv4", "protocol": "tcp", "reason": "periodic",
            "path_hash": "", "hop_count": 0, "reached": reached,
            "hops": hops, "raw": raw,
        });
        c.exec_sql(&format!(
            "INSERT INTO traces (started_at, source, destination, family, protocol, reason, path_hash, hop_count, reached, hops, raw) FORMAT JSONEachRow\n{row}"
        ))
        .await;
    }
    let list = c.get_json("/api/traces?src=ord&dst=ewr&family=ipv4").await;
    let arr = list.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    for t in arr {
        let verdict = t["verdict"].as_str().unwrap();
        assert!(!verdict.contains("real loss signal"), "{verdict}");
        assert!(!verdict.contains("artifact"), "{verdict}");
        assert_eq!(t["first_lossy_ttl"], serde_json::Value::Null);
        assert_eq!(t["reached"], false);
    }
    let (page, _) = c.get_text("/pair?src=ord&dst=ewr&family=ipv4").await;
    assert!(
        page.contains("did not answer") || page.contains("No hops."),
        "{page}"
    );
    assert!(
        !page.contains("ignored: not seen at the destination"),
        "{page}"
    );
}

#[tokio::test]
async fn automatic_trace_lock_busy_is_requeued_without_stamping_last_auto() {
    let w0 = recent_window_start();
    let c = TestController::start_over_with(
        &["ams", "fra"],
        ManualClock::at(shown_from(w0)),
        &FakeAgents::default(),
        |cfg| {
            cfg.primary = true;
            cfg.traces.max_in_fleet = 1;
            cfg.traces.periodic_hours = 1;
            cfg.collector.interval_secs = 3600;
        },
    )
    .await;
    c.clock.set(shown_from(w0));
    c.transport
        .fail_traces_from("ams", "ssh failed: busy: trace lock held");
    let role = c.controller.primary_role().unwrap();
    assert!(c.controller.queue_periodic_traces(&role).await.unwrap() >= 1);
    // Lock-busy skips only the locked source: fra still runs in this round.
    let stored = c.controller.run_trace_jobs(&role).await;
    assert!(stored >= 1, "free Probe must be traced in the same round");
    let calls = c.transport.trace_calls();
    assert_eq!(
        calls.iter().filter(|t| t.source == "ams").count(),
        1,
        "locked source attempted once then skipped for the round: {calls:?}"
    );
    assert!(calls.iter().any(|t| t.source == "fra"), "{calls:?}");
    // The Busy attempt did not stamp last_auto: the next run retries ams
    // immediately rather than waiting min_interval_secs.
    assert_eq!(c.controller.run_trace_jobs(&role).await, 0);
    assert_eq!(
        c.transport
            .trace_calls()
            .iter()
            .filter(|t| t.source == "ams")
            .count(),
        2
    );
    assert_eq!(
        c.sql("SELECT count() AS n FROM traces WHERE source = 'ams'")
            .await[0]["n"],
        0
    );
}

#[tokio::test]
async fn twenty_four_probes_with_twenty_locked_still_trace_the_four_free_sources() {
    let w0 = recent_window_start();
    let metros: Vec<String> = (0..24).map(|i| format!("p{i:02}")).collect();
    let names: Vec<&str> = metros.iter().map(String::as_str).collect();
    let locked: Vec<String> = metros[..20].to_vec();
    let c = TestController::start_over_with(
        &names,
        ManualClock::at(shown_from(w0)),
        &FakeAgents::default(),
        |cfg| {
            cfg.primary = true;
            // Default max_in_fleet = 20, max_per_probe = 2.
            assert_eq!(cfg.traces.max_in_fleet, 20);
            cfg.traces.periodic_hours = 1;
            cfg.collector.interval_secs = 3600;
            for p in &mut cfg.probes {
                p.ipv6 = None;
            }
        },
    )
    .await;
    c.clock.set(shown_from(w0));
    for m in &locked {
        c.transport
            .fail_traces_from(m, "ssh failed: busy: trace lock held");
    }
    let role = c.controller.primary_role().unwrap();
    assert!(c.controller.queue_periodic_traces(&role).await.unwrap() >= 1);
    c.controller.run_trace_jobs(&role).await;
    let calls = c.transport.trace_calls();
    for m in &locked {
        assert_eq!(
            calls.iter().filter(|t| t.source == *m).count(),
            1,
            "locked source {m} should be skipped after one busy result: {calls:?}"
        );
    }
    for m in &metros[20..] {
        assert!(
            calls.iter().filter(|t| t.source == *m).count() > 0,
            "free source {m} was never traced in the round"
        );
    }
    let rows = c
        .sql("SELECT DISTINCT source FROM traces ORDER BY source")
        .await;
    let stored: Vec<String> = rows
        .iter()
        .map(|r| r["source"].as_str().unwrap().to_string())
        .collect();
    for m in &metros[20..] {
        assert!(
            stored.contains(m),
            "free source {m} missing from stored traces"
        );
    }
    for m in &locked {
        assert!(!stored.contains(m), "locked source {m} must not be stored");
    }
}

#[tokio::test]
async fn two_probes_cap_one_with_one_locked_still_tries_the_free_probe() {
    let w0 = recent_window_start();
    let c = TestController::start_over_with(
        &["ams", "fra"],
        ManualClock::at(shown_from(w0)),
        &FakeAgents::default(),
        |cfg| {
            cfg.primary = true;
            cfg.traces.max_in_fleet = 1;
            cfg.traces.periodic_hours = 1;
            cfg.collector.interval_secs = 3600;
            for p in &mut cfg.probes {
                p.ipv6 = None;
            }
        },
    )
    .await;
    c.clock.set(shown_from(w0));
    c.transport
        .fail_traces_from("ams", "ssh failed: busy: trace lock held");
    let role = c.controller.primary_role().unwrap();
    assert!(c.controller.queue_periodic_traces(&role).await.unwrap() >= 1);
    let mut stored = 0;
    for _ in 0..5 {
        stored += c.controller.run_trace_jobs(&role).await;
    }
    assert!(stored >= 1, "the free Probe must be tried despite the lock");
    let rows = c.sql("SELECT DISTINCT source FROM traces").await;
    assert!(
        rows.iter().any(|r| r["source"] == "fra"),
        "free Probe fra was never traced: {rows:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_waiting_preempts_the_automatic_queue_and_runs_next() {
    let w0 = recent_window_start();
    let c = TestController::start_over_with(
        &["ams", "fra", "lon"],
        ManualClock::at(shown_from(w0)),
        &FakeAgents::default(),
        |cfg| {
            cfg.primary = true;
            cfg.traces.max_in_fleet = 1;
            cfg.traces.periodic_hours = 1;
            cfg.collector.interval_secs = 3600;
        },
    )
    .await;
    c.clock.set(shown_from(w0));
    let role = c.controller.primary_role().unwrap();
    assert!(c.controller.queue_periodic_traces(&role).await.unwrap() >= 1);
    c.transport.slow_traces(300);
    let auto = tokio::spawn({
        let ctrl = c.controller.clone();
        async move {
            let role = ctrl.primary_role().unwrap();
            ctrl.run_trace_jobs(&role).await
        }
    });
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while c.transport.trace_calls().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "automatic trace did not start"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let manual = tokio::spawn({
        let ctrl = c.controller.clone();
        async move {
            let role = ctrl.primary_role().unwrap();
            ctrl.trace_pair(
                &role,
                "lon",
                "ams",
                Family::Ipv4,
                TraceProtocol::Icmp,
                Reason::Manual,
            )
            .await
        }
    });
    manual.await.unwrap().unwrap();
    let _ = auto.await.unwrap();
    let calls = c.transport.trace_calls();
    assert!(calls.len() >= 2, "{calls:?}");
    assert_eq!(
        (&calls[0].source, &calls[0].peer),
        (&"ams".to_string(), &"fra".to_string()),
        "first automatic job chosen normally: {calls:?}"
    );
    assert_eq!(
        (&calls[1].source, &calls[1].peer),
        (&"lon".to_string(), &"ams".to_string()),
        "manual request ran next ahead of queued automatic work: {calls:?}"
    );
    assert_eq!(c.transport.max_traces_in_flight(), 1, "fleet cap held");
    let _ = role;
}

#[tokio::test]
async fn a_fleet_busy_automatic_job_is_requeued_not_dropped_or_rate_limited() {
    let w0 = recent_window_start();
    let c = TestController::start_over_with(
        &["ams", "fra", "lon"],
        ManualClock::at(shown_from(w0)),
        &FakeAgents::default(),
        |cfg| {
            cfg.primary = true;
            cfg.traces.max_in_fleet = 1;
            cfg.traces.periodic_hours = 1;
            cfg.collector.interval_secs = 3600; // one periodic round queues every due Pair
        },
    )
    .await;
    c.clock.set(shown_from(w0));
    c.transport.slow_traces(120);
    // One trace_round queues all 12 due baseline pairs; with max_in_fleet=1
    // only one can start, the rest must stay queued without last_auto.
    c.controller.trace_round().await;
    let role = c.controller.primary_role().unwrap();
    let mut stored_total = c.sql("SELECT count() AS n FROM traces").await[0]["n"]
        .as_u64()
        .unwrap();
    for _ in 0..40 {
        let n = c.controller.run_trace_jobs(&role).await;
        stored_total += n as u64;
        if stored_total >= 12 {
            break;
        }
    }
    assert_eq!(stored_total, 12, "every due periodic job eventually ran");
    assert_eq!(c.transport.max_traces_in_flight(), 1, "fleet limit held");
    let rows = c.sql("SELECT count() AS n FROM traces").await;
    assert_eq!(rows[0]["n"], 12);
    let reasons = c.sql("SELECT DISTINCT reason FROM traces").await;
    assert_eq!(reasons.len(), 1);
    assert_eq!(reasons[0]["reason"], "periodic");
}

async fn serve_round(c: &TestController, metros: &[&str], w0: i64, k: i64, red: &[(&str, &str)]) {
    for m in metros {
        let pairs: Vec<_> = metros
            .iter()
            .filter(|d| *d != m)
            .map(|d| {
                if red.contains(&(*m, *d)) {
                    lossy(d)
                } else {
                    fine(d)
                }
            })
            .collect();
        c.transport.serve(
            m,
            export_stream(&[window(m, at(w0, k), pairs)], &at(w0, k).to_string()),
        );
    }
}

#[tokio::test]
async fn concurrent_trace_rounds_serialize_one_source_and_never_drop_the_waiting_jobs() {
    let w0 = recent_window_start();
    let metros = ["ams", "fra", "lon", "sea", "sin", "syd", "nrt"];
    let c = primary(&metros, w0).await;
    for k in 0..3 {
        let red: &[(&str, &str)] = if k == 2 { &[("ams", "fra")] } else { &[] };
        serve_round(&c, &metros, w0, k, red).await;
        c.clock.set(shown_from(at(w0, k)));
        c.collect().await;
    }
    c.transport.slow_traces(180);
    let ctrl1 = c.controller.clone();
    let run1 = tokio::spawn(async move {
        let role = ctrl1.primary_role().unwrap();
        ctrl1.run_trace_jobs(&role).await
    });
    // Wait (bounded) until the first round is really inside a trace.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while c.transport.trace_calls().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "first trace round did not start"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    // While it runs, another collect queues a new red Pair from the same
    // source (ams -> lon), as a second spawned trace_round would.
    serve_round(&c, &metros, w0, 3, &[("ams", "fra"), ("ams", "lon")]).await;
    c.clock.set(shown_from(at(w0, 3)));
    c.collect().await;
    let ctrl2 = c.controller.clone();
    let run2 = tokio::spawn(async move {
        let role = ctrl2.primary_role().unwrap();
        ctrl2.run_trace_jobs(&role).await
    });
    let r1 = tokio::time::timeout(std::time::Duration::from_secs(15), run1)
        .await
        .expect("run1 timed out")
        .unwrap();
    let r2 = tokio::time::timeout(std::time::Duration::from_secs(15), run2)
        .await
        .expect("run2 timed out")
        .unwrap();
    let role = c.controller.primary_role().unwrap();
    let mut total = r1 + r2;
    for _ in 0..10 {
        if total >= 8 {
            break;
        }
        total += c.controller.run_trace_jobs(&role).await;
    }
    assert_eq!(total, 8, "both Pairs' jobs ran (4 for fra + 4 for lon)");
    assert_eq!(
        c.transport.max_traces_in_flight_on("ams"),
        1,
        "automatic traces from ams never overlapped"
    );
    let calls = c.transport.trace_calls();
    assert_eq!(calls.len(), 8, "{calls:?}");
    assert!(
        calls
            .iter()
            .filter(|t| t.source == "ams")
            .any(|t| t.peer == "fra")
    );
    assert!(
        calls
            .iter()
            .filter(|t| t.source == "ams")
            .any(|t| t.peer == "lon")
    );
    assert_eq!(c.sql("SELECT count() AS n FROM traces").await[0]["n"], 8);
}
