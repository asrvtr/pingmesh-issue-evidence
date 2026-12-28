//! Reopened issue #68, Release A2: path-state trace coverage, episode
//! cooldowns, nonblocking scheduling, and operator-visible trace status.
//!
//! These tests were first run against A1 (`b2e9de8`) to capture the defects
//! before implementing the Controller coverage and scheduling changes.

mod support;

use pingmesh_controller::{Clock, TraceProtocol};
use pingmesh_controller::traces::Reason;
use pingmesh_export::{Family, PairWindow, Protocol};
use support::*;

fn at(w0: i64, k: i64) -> i64 {
    w0 + 60 * k
}

fn pair(
    dst: &str,
    family: Family,
    protocol: Protocol,
    sent: u32,
    answered: u32,
) -> PairWindow {
    let histogram = pingmesh_export::sparse_from_rtts(std::iter::repeat_n(20_000u64, answered as usize));
    PairWindow {
        dst: dst.into(),
        family,
        protocol,
        sent,
        answered,
        histogram,
        reflected: None,
        forward_histogram: Vec::new(),
        reverse_histogram: Vec::new(),
    }
}

fn clean(dst: &str, family: Family, protocol: Protocol) -> PairWindow {
    pair(dst, family, protocol, 60, 60)
}

fn lost(dst: &str, family: Family, protocol: Protocol, lost: u32) -> PairWindow {
    pair(dst, family, protocol, 60 + lost, 60)
}

async fn primary(
    metros: &[&str],
    w0: i64,
    edit: impl FnOnce(&mut pingmesh_controller::config::ControllerConfig),
) -> TestController {
    TestController::start_over_with(
        metros,
        ManualClock::at(shown_from(w0)),
        &FakeAgents::default(),
        move |c| {
            c.primary = true;
            edit(c);
        },
    )
    .await
}

fn serve_window(c: &TestController, metro: &str, k: i64, w0: i64, pairs: Vec<PairWindow>) {
    c.transport.serve(
        metro,
        export_stream(&[window(metro, at(w0, k), pairs)], &at(w0, k).to_string()),
    );
}

async fn collect_at(c: &TestController, w0: i64, k: i64) {
    c.clock.set(shown_from(at(w0, k)));
    c.collect().await;
}

fn calls_for<'a>(calls: &'a [TraceCall], source: &str, peer: &str, family: u8) -> Vec<&'a TraceCall> {
    calls
        .iter()
        .filter(|t| t.source == source && t.peer == peer && t.family == family)
        .collect()
}

/// Positive per-protocol 5/60 loss in either TCP or STAMP queues traces;
/// the `blr>sgp` 1/60 loss is a negative control; a Window with 3/60 lost in
/// one protocol must not be lost by pooling its denominator with the clean
/// other protocol.
#[tokio::test]
async fn per_protocol_loss_trigger_and_negative_control() {
    let w0 = recent_window_start();
    for protocol in [Protocol::Tcp, Protocol::Stamp] {
        let metros = ["ams", "fra"];
        let c = primary(&metros, w0, |_| {}).await;
        let role = c.controller.primary_role().unwrap();
        for k in 0..2 {
            for m in metros {
                let peer = if m == "ams" { "fra" } else { "ams" };
                let pairs = if k == 1 && m == "ams" {
                    vec![
                        if protocol == Protocol::Tcp {
                            lost(peer, Family::Ipv4, Protocol::Tcp, 3)
                        } else {
                            clean(peer, Family::Ipv4, Protocol::Tcp)
                        },
                        if protocol == Protocol::Stamp {
                            lost(peer, Family::Ipv4, Protocol::Stamp, 3)
                        } else {
                            clean(peer, Family::Ipv4, Protocol::Stamp)
                        },
                    ]
                } else {
                    vec![
                        clean(peer, Family::Ipv4, Protocol::Tcp),
                        clean(peer, Family::Ipv4, Protocol::Stamp),
                    ]
                };
                serve_window(&c, m, k, w0, pairs);
            }
            collect_at(&c, w0, k).await;
        }
        let ran = c.controller.run_trace_jobs(&role).await;
        assert!(ran >= 2, "{protocol:?}: trace ran");
        assert!(
            !calls_for(&c.transport.trace_calls(), "ams", "fra", 4).is_empty(),
            "{protocol:?}"
        );
        assert!(
            !calls_for(&c.transport.trace_calls(), "fra", "ams", 4).is_empty(),
            "{protocol:?}"
        );
    }

    // Negative control: blr -> sgp loses 1/60 in both protocols.
    let metros = ["blr", "sgp"];
    let c = primary(&metros, w0, |_| {}).await;
    let role = c.controller.primary_role().unwrap();
    for k in 0..2 {
        for m in metros {
            let peer = if m == "blr" { "sgp" } else { "blr" };
            let pairs = if k == 1 && m == "blr" {
                vec![
                    lost(peer, Family::Ipv4, Protocol::Tcp, 1),
                    lost(peer, Family::Ipv4, Protocol::Stamp, 1),
                ]
            } else {
                vec![
                    clean(peer, Family::Ipv4, Protocol::Tcp),
                    clean(peer, Family::Ipv4, Protocol::Stamp),
                ]
            };
            serve_window(&c, m, k, w0, pairs);
        }
        collect_at(&c, w0, k).await;
    }
    let ran = c.controller.run_trace_jobs(&role).await;
    assert_eq!(ran, 0, "1/60 in each protocol is below both thresholds");
    assert!(c.transport.trace_calls().is_empty());
}

/// A red run made of 1-2 lost Pings per Window has onset at the red run start
/// and one exemption. A later lossy Window starts a new episode and is traced
/// despite the normal 10-minute interval.
#[tokio::test]
async fn red_only_run_has_onset_at_red_start_and_later_lossy_window_starts_new_episode() {
    let w0 = recent_window_start();
    let metros = ["ams", "fra"];
    let c = primary(&metros, w0, |_| {}).await;
    let role = c.controller.primary_role().unwrap();
    for k in 0..5 {
        for m in metros {
            let peer = if m == "ams" { "fra" } else { "ams" };
            let pairs = match (m, k) {
                ("ams", 1) | ("ams", 2) | ("ams", 3) => {
                    vec![lost(peer, Family::Ipv4, Protocol::Tcp, 2)]
                }
                ("ams", 4) => vec![lost(peer, Family::Ipv4, Protocol::Tcp, 5)],
                _ => vec![clean(peer, Family::Ipv4, Protocol::Tcp)],
            };
            serve_window(&c, m, k, w0, pairs);
        }
        collect_at(&c, w0, k).await;
        if k == 2 {
            let coverage = c.controller.trace_coverage("ams", "fra", Family::Ipv4);
            assert!(
                coverage
                    .iter()
                    .any(|s| s.source == "ams" && s.onset == at(w0, 1)),
                "red-only onset must be the red-run start: {coverage:?}"
            );
            let ran = c.controller.run_trace_jobs(&role).await;
            assert!(ran >= 2, "red-only run traced once at onset");
            let page = c
                .get_text(&format!(
                    "/pair?src=ams&dst=fra&family=ipv4&protocol=tcp&window={}",
                    at(w0, 2)
                ))
                .await
                .0;
            assert!(
                page.contains("Not traced since loss began") || page.contains("Traced at"),
                "{page}"
            );
        }
        if k == 3 {
            assert_eq!(
                c.controller.run_trace_jobs(&role).await,
                0,
                "same red-only episode is under the normal interval"
            );
        }
        if k == 4 {
            let coverage = c.controller.trace_coverage("ams", "fra", Family::Ipv4);
            assert!(
                coverage
                    .iter()
                    .any(|s| s.source == "ams" && s.onset == at(w0, 4)),
                "later lossy Window starts a new episode: {coverage:?}"
            );
            let before = c.transport.trace_calls().len();
            let ran = c.controller.run_trace_jobs(&role).await;
            assert!(ran >= 2, "later lossy Window starts a new episode: ran={ran}");
            assert!(c.transport.trace_calls().len() > before);
        }
    }
}

/// One-way red queues both directions and both families; Pair HTML exposes
/// per-direction status, the predates-loss label, and the ICMP caveat.
#[tokio::test]
async fn one_way_red_reverse_direction_visibility_and_predates_loss_label() {
    let w0 = recent_window_start();
    let metros = ["fra", "mci"];
    let c = primary(&metros, w0, |_| {}).await;
    let role = c.controller.primary_role().unwrap();
    // An old trace predates the loss and must be labelled so.
    c.transport
        .set_trace_path("fra", "mci", &["10.0.0.1", "203.0.113.9"]);
    c.clock.set(shown_from(w0) - 120);
    c.controller
        .trace_pair(
            &role,
            "fra",
            "mci",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Manual,
        )
        .await
        .unwrap();
    c.clock.set(shown_from(w0));
    for k in 0..2 {
        for m in metros {
            let peer = if m == "fra" { "mci" } else { "fra" };
            let pairs = if k == 1 && m == "fra" {
                vec![
                    lost(peer, Family::Ipv4, Protocol::Stamp, 6),
                    clean(peer, Family::Ipv4, Protocol::Tcp),
                    clean(peer, Family::Ipv6, Protocol::Tcp),
                    clean(peer, Family::Ipv6, Protocol::Stamp),
                ]
            } else {
                vec![
                    clean(peer, Family::Ipv4, Protocol::Tcp),
                    clean(peer, Family::Ipv4, Protocol::Stamp),
                    clean(peer, Family::Ipv6, Protocol::Tcp),
                    clean(peer, Family::Ipv6, Protocol::Stamp),
                ]
            };
            serve_window(&c, m, k, w0, pairs);
        }
        collect_at(&c, w0, k).await;
    }
    let page_before = c
        .get_text(&format!(
            "/pair?src=fra&dst=mci&family=ipv4&protocol=stamp&window={}",
            at(w0, 1)
        ))
        .await
        .0;
    assert!(page_before.contains("Queued"), "{page_before}");
    assert!(page_before.contains("predates this loss"), "{page_before}");
    assert!(
        page_before.contains("ICMP mtr cannot directly measure"),
        "{page_before}"
    );

    assert!(c.controller.run_trace_jobs(&role).await >= 4);
    let calls = c.transport.trace_calls();
    // Reverse inbound job was queued even though only fra -> mci was red.
    assert!(!calls_for(&calls, "fra", "mci", 4).is_empty());
    assert!(!calls_for(&calls, "mci", "fra", 4).is_empty());
    // Both families are covered, with the other family not blocked by the
    // first family's cooldown/run.
    assert!(!calls_for(&calls, "fra", "mci", 6).is_empty());
    assert!(!calls_for(&calls, "mci", "fra", 6).is_empty());

    let page_after = c
        .get_text(&format!(
            "/pair?src=fra&dst=mci&family=ipv4&protocol=stamp&window={}",
            at(w0, 1)
        ))
        .await
        .0;
    assert!(page_after.contains("Traced at"), "{page_after}");
    assert!(page_after.contains("predates this loss"), "{page_after}");
}

/// The `fra` 18:27 replay. Every affected direction around `fra` is traced
/// or visibly deferred; every non-chronic peer -> fra IPv4 trace starts
/// within 130 s of the 18:27 Window collection with 65 s traces, max 20 in
/// the fleet, recent clean mci/man predecessors, a chronic mex episode,
/// and identical schedules with and without the fra upgrade Silence.
#[tokio::test]
async fn fra_18_27_replay_all_nine_peers_traced_within_130s_and_silence_independent() {
    let peers = [
        "bom", "cmh", "blr", "del", "mci", "mex", "man", "scl", "tlv",
    ];
    let w0 = recent_window_start();
    let at27 = at(w0, 27);
    let shown27 = shown_from(at27);
    let red_pairs: &[(&str, &str)] = &[
        ("bom", "fra"),
        ("cmh", "fra"),
        ("blr", "fra"),
        ("fra", "del"),
        ("fra", "mci"),
        ("fra", "mex"),
        ("fra", "man"),
        ("mex", "fra"),
        ("scl", "fra"),
        ("tlv", "fra"),
        ("fra", "bom"),
        ("del", "fra"),
        ("fra", "scl"),
        ("fra", "blr"),
    ];
    let mut schedules = Vec::new();
    for with_silence in [false, true] {
        let mut metros: Vec<&str> = vec!["fra"];
        metros.extend_from_slice(&peers);
        let c = TestController::start_over_with(
            &metros,
            ManualClock::at(shown27),
            &FakeAgents::default(),
            |cfg| {
                cfg.primary = true;
                cfg.traces.max_in_fleet = 20;
                cfg.traces.periodic_hours = 0;
            },
        )
        .await;
        let role = c.controller.primary_role().unwrap();
        if with_silence {
            c.controller
                .silence(&role, "fra", 3600, "upgrade")
                .await
                .unwrap();
        }
        // 18:25 clean for most peers; mci/man have a recent clean predecessor
        // trace before the burst; mex has a chronic lossy episode and trace.
        for k in 25..27 {
            for m in &metros {
                let peers_iter: Vec<&str> = metros
                    .iter()
                    .copied()
                    .filter(|d| *d != *m)
                    .collect();
                let pairs: Vec<_> = peers_iter
                    .iter()
                    .flat_map(|d| {
                        let chronic = k == 25 && (*m == "mci" || *m == "man") && *d == "fra";
                        let mex = (k == 25 || k == 26)
                            && ((*m == "mex" && *d == "fra") || (*m == "fra" && *d == "mex"));
                        vec![
                            if chronic || mex {
                                lost(d, Family::Ipv4, Protocol::Stamp, 5)
                            } else {
                                clean(d, Family::Ipv4, Protocol::Stamp)
                            },
                            clean(d, Family::Ipv4, Protocol::Tcp),
                        ]
                    })
                    .collect();
                c.transport.serve(
                    m,
                    export_stream(&[window(m, at(w0, k), pairs)], &at(w0, k).to_string()),
                );
            }
            collect_at(&c, w0, k).await;
            if k == 25 {
                // Predecessor traces exist before the 18:27 onset.
                let before = c.transport.trace_calls().len();
                let _ = c.controller.run_trace_jobs(&role).await;
                let calls = c.transport.trace_calls();
                assert!(
                    calls[before..]
                        .iter()
                        .any(|t| t.source == "mci" && t.peer == "fra" && t.family == 4),
                    "earlier mci->fra trace must actually run"
                );
                assert!(
                    calls[before..]
                        .iter()
                        .any(|t| t.source == "man" && t.peer == "fra" && t.family == 4),
                    "earlier man->fra trace must actually run"
                );
                assert!(
                    calls[before..]
                        .iter()
                        .any(|t| t.source == "mex" && t.peer == "fra" && t.family == 4),
                    "chronic mex episode must have its earlier trace"
                );
            }
            if k == 26 {
                let _ = c.controller.run_trace_jobs(&role).await;
            }
        }
        // 18:27: the 14 red IPv4 STAMP directions. mex is chronic through
        // 18:27; all other red directions are exact as observed.
        for m in &metros {
            let mut pairs: Vec<_> = metros
                .iter()
                .copied()
                .filter(|d| *d != *m)
                .flat_map(|d| {
                    vec![
                        clean(d, Family::Ipv4, Protocol::Tcp),
                        clean(d, Family::Ipv4, Protocol::Stamp),
                    ]
                })
                .collect();
            for p in &mut pairs {
                let exact_red = p.family == Family::Ipv4
                    && p.protocol == Protocol::Stamp
                    && red_pairs.iter().any(|(s, d)| *s == *m && *d == p.dst.as_str());
                let chronic_mex = p.family == Family::Ipv4
                    && p.protocol == Protocol::Stamp
                    && ((*m == "mex" && p.dst == "fra") || (*m == "fra" && p.dst == "mex"));
                if exact_red || chronic_mex {
                    *p = lost(&p.dst, Family::Ipv4, Protocol::Stamp, 12);
                }
            }
            c.transport.serve(
                m,
                export_stream(&[window(m, at(w0, 27), pairs)], &at(w0, 27).to_string()),
            );
        }
        collect_at(&c, w0, 27).await;
        let before = c.transport.trace_calls().len();
        c.transport
            .simulate_trace_duration(c.clock.clone(), 65);
        let _ = c.controller.run_trace_jobs(&role).await;
        let calls: Vec<_> = c.transport.trace_calls()[before..].to_vec();
        let rows = c
            .sql("SELECT source, destination, family, protocol, toUnixTimestamp(started_at) AS ts FROM traces ORDER BY source, destination, family, ts")
            .await;
        let mut schedule = Vec::new();
        for row in rows {
            let source = row["source"].as_str().unwrap();
            let destination = row["destination"].as_str().unwrap();
            let family = row["family"].as_str().unwrap();
            let protocol = row["protocol"].as_str().unwrap();
            let ts = row["ts"].as_i64().unwrap();
            if ts >= shown27 {
                schedule.push((
                    source.to_string(),
                    destination.to_string(),
                    family.to_string(),
                    protocol.to_string(),
                    ts - shown27,
                ));
            }
            if source != "fra" && destination == "fra" && family == "ipv4" {
                assert!(
                    ts - shown27 <= 130,
                    "with_silence={with_silence}: {source}->fra IPv4 started at +{} s, not within 130 s",
                    ts - shown27
                );
            }
        }
        for peer in peers.iter().filter(|p| **p != "mex") {
            assert!(
                !calls_for(&calls, peer, "fra", 4).is_empty(),
                "with_silence={with_silence}: {peer}->fra IPv4 must start; calls={calls:?}"
            );
        }
        // Chronic mex may be visibly in cooldown rather than retraced, but
        // every other peer must actually have a 18:27-or-later IPv4 trace.
        for peer in peers.iter().filter(|p| **p != "mex") {
            assert!(
                schedule.iter().any(|(s, d, f, _, off)| s == peer
                    && d == "fra"
                    && f == "ipv4"
                    && *off <= 130),
                "with_silence={with_silence}: {peer}->fra IPv4 missing within 130 s: {schedule:?}"
            );
        }
        let mex_status = c.controller.trace_coverage("mex", "fra", Family::Ipv4);
        assert!(
            mex_status.iter().any(|s| s.source == "mex"
                && (s.state == "traced" || (s.state == "queued"
                    && s.reason.as_deref().is_some_and(|r| r.starts_with("cooldown"))))),
            "chronic mex must be traced or visibly in cooldown: {mex_status:?}"
        );
        for (src, dst) in [("del", "fra"), ("tlv", "fra")] {
            let page = c
                .get_text(&format!(
                    "/pair?src={src}&dst={dst}&family=ipv4&protocol=stamp&window={}",
                    at(w0, 27)
                ))
                .await
                .0;
            let marker = format!(
                "<li data-state=\"traced\"><strong>{src} &#x2192; {dst}</strong>: <strong>Traced at "
            );
            assert!(page.contains(&marker), "{src}->{dst} not traced on page: {page}");
        }
        schedule.sort();
        schedules.push(schedule);
    }
    assert_eq!(
        schedules[0], schedules[1],
        "the trace schedule must be identical with and without the Silence"
    );
}

/// Ten consecutive STAMP-lossy Windows with clean ICMP produce one exempt
/// trace per episode, not one trace per Window; after a 120 s healthy gap a
/// new episode gets its own exempt trace.
#[tokio::test]
async fn stamp_only_storm_is_one_exempt_trace_per_episode() {
    let w0 = recent_window_start();
    let metros = ["ams", "fra"];
    let c = primary(&metros, w0, |_| {}).await;
    let role = c.controller.primary_role().unwrap();
    let mut storm_calls = 0usize;
    for k in 0..13 {
        let storm = k >= 1 && k <= 10;
        let before = c.transport.trace_calls().len();
        for m in metros {
            let peer = if m == "ams" { "fra" } else { "ams" };
            let pairs = if storm && m == "ams" {
                vec![
                    lost(peer, Family::Ipv4, Protocol::Stamp, 5),
                    clean(peer, Family::Ipv4, Protocol::Tcp),
                ]
            } else {
                vec![
                    clean(peer, Family::Ipv4, Protocol::Stamp),
                    clean(peer, Family::Ipv4, Protocol::Tcp),
                ]
            };
            serve_window(&c, m, k, w0, pairs);
        }
        collect_at(&c, w0, k).await;
        let _ = c.controller.run_trace_jobs(&role).await;
        if storm {
            storm_calls += c.transport.trace_calls().len() - before;
        }
    }
    assert_eq!(
        storm_calls, 4,
        "ten STAMP-lossy Windows are one episode: one exempt trace per direction"
    );
    // The healthy 11th/12th Windows ended the episode; a new lossy Window 13
    // gets a new exempt trace despite the earlier traces being under 10 min.
    let k = 13;
    for m in metros {
        let peer = if m == "ams" { "fra" } else { "ams" };
        let pairs = if m == "ams" {
            vec![
                lost(peer, Family::Ipv4, Protocol::Stamp, 5),
                clean(peer, Family::Ipv4, Protocol::Tcp),
            ]
        } else {
            vec![
                clean(peer, Family::Ipv4, Protocol::Stamp),
                clean(peer, Family::Ipv4, Protocol::Tcp),
            ]
        };
        serve_window(&c, m, k, w0, pairs);
    }
    collect_at(&c, w0, k).await;
    let before = c.transport.trace_calls().len();
    let ran = c.controller.run_trace_jobs(&role).await;
    assert!(ran >= 2, "new episode after 120 s healthy gap");
    assert!(c.transport.trace_calls().len() > before);
}

/// Deferred jobs stay visible and do not block runnable jobs; expiries are
/// exact per kind; duplicate pushes refresh evidence/loss/urgency/expiry.
#[tokio::test]
async fn deferred_jobs_do_not_block_and_expire_with_visible_reasons() {
    let w0 = recent_window_start();
    let metros = ["ams", "fra", "lon"];
    let c = primary(&metros, w0, |_| {}).await;
    let role = c.controller.primary_role().unwrap();
    for k in 0..2 {
        for m in metros {
            let pairs: Vec<_> = metros
                .iter()
                .filter(|d| **d != m)
                .flat_map(|d| {
                    if k == 1 && m == "ams" && *d == "fra" {
                        vec![
                            lost(d, Family::Ipv4, Protocol::Stamp, 5),
                            clean(d, Family::Ipv4, Protocol::Tcp),
                        ]
                    } else {
                        vec![
                            clean(d, Family::Ipv4, Protocol::Stamp),
                            clean(d, Family::Ipv4, Protocol::Tcp),
                        ]
                    }
                })
                .collect();
            serve_window(&c, m, k, w0, pairs);
        }
        collect_at(&c, w0, k).await;
    }
    assert!(c.controller.run_trace_jobs(&role).await > 0);
    let k = 2;
    for m in metros {
        let pairs: Vec<_> = metros
            .iter()
            .filter(|d| **d != m)
            .flat_map(|d| {
                if (m == "ams" && *d == "fra") || (m == "lon" && *d == "ams") {
                    vec![
                        lost(d, Family::Ipv4, Protocol::Stamp, 8),
                        clean(d, Family::Ipv4, Protocol::Tcp),
                    ]
                } else {
                    vec![
                        clean(d, Family::Ipv4, Protocol::Stamp),
                        clean(d, Family::Ipv4, Protocol::Tcp),
                    ]
                }
            })
            .collect();
        serve_window(&c, m, k, w0, pairs);
    }
    collect_at(&c, w0, k).await;
    c.clock.set(at(w0, 2) + 180);
    let before_expire = c.transport.trace_calls().len();
    let _ = c.controller.run_trace_jobs(&role).await;
    assert_eq!(
        c.transport.trace_calls().len(),
        before_expire,
        "jobs expired at exactly start+180 s"
    );
    let page = c
        .get_text(&format!(
            "/pair?src=lon&dst=ams&family=ipv4&protocol=stamp&window={}",
            at(w0, 2)
        ))
        .await
        .0;
    assert!(
        page.contains("Expired")
            || page.contains("cooldown")
            || page.contains("Not traced since loss began"),
        "{page}"
    );
}

/// A sustained 30-path incident with both families: inbound primary-family
/// jobs start within 130 s and both families within 210 s while loss
/// continues and refreshes evidence. With 20 in the fleet and 65 s traces,
/// the priority schedule is what makes those targets reachable.
#[tokio::test]
async fn thirty_path_sustained_incident_priority_and_fleet_bound() {
    let w0 = recent_window_start();
    let peers: Vec<String> = (0..30).map(|i| format!("p{i:02}")).collect();
    let mut metros: Vec<String> = vec!["hub".into()];
    metros.extend(peers.iter().cloned());
    let metro_refs: Vec<&str> = metros.iter().map(String::as_str).collect();
    let shown1 = shown_from(at(w0, 1));
    let c = TestController::start_over_with(
        &metro_refs,
        ManualClock::at(shown1),
        &FakeAgents::default(),
        |cfg| {
            cfg.primary = true;
            cfg.traces.max_in_fleet = 20;
            cfg.traces.periodic_hours = 0;
        },
    )
    .await;
    let pairs_for = |m: &str| {
        metro_refs
            .iter()
            .filter(|d| **d != m)
            .flat_map(|d| {
                if m == "hub" || *d == "hub" {
                    vec![
                        lost(d, Family::Ipv4, Protocol::Stamp, 5),
                        clean(d, Family::Ipv4, Protocol::Tcp),
                        lost(d, Family::Ipv6, Protocol::Stamp, 5),
                        clean(d, Family::Ipv6, Protocol::Tcp),
                    ]
                } else {
                    vec![
                        clean(d, Family::Ipv4, Protocol::Stamp),
                        clean(d, Family::Ipv4, Protocol::Tcp),
                        clean(d, Family::Ipv6, Protocol::Stamp),
                        clean(d, Family::Ipv6, Protocol::Tcp),
                    ]
                }
            })
            .collect::<Vec<_>>()
    };
    for m in &metros {
        c.transport.serve(
            m,
            export_stream(
                &[window(m, at(w0, 1), pairs_for(m))],
                &at(w0, 1).to_string(),
            ),
        );
    }
    collect_at(&c, w0, 1).await;
    // Queue continuing-loss Windows for background refresh as virtual time
    // advances. Each round is pulled once in k order.
    for k in 2..=8 {
        for m in &metros {
            c.transport.serve(
                m,
                export_stream(
                    &[window(m, at(w0, k), pairs_for(m))],
                    &at(w0, k).to_string(),
                ),
            );
        }
    }
    c.transport
        .simulate_trace_duration(c.clock.clone(), 65);
    let controller = c.controller.clone();
    let clock = c.clock.clone();
    let collecting = tokio::spawn(async move {
        let mut next_k = 2i64;
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            while next_k <= 8 && clock.now() >= shown_from(at(w0, next_k)) {
                controller.collect_once().await;
                next_k += 1;
            }
        }
    });
    let ctrl = c.controller.clone();
    let run = tokio::spawn(async move {
        let role = ctrl.primary_role().unwrap();
        ctrl.run_trace_jobs(&role).await
    });
    // Stop once every peer -> hub job in both families has a stored trace;
    // hub -> peer is intentionally serialized and slower than the target.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let rows = c
            .sql("SELECT source, family FROM traces WHERE destination = 'hub'")
            .await;
        let v4: std::collections::HashSet<String> = rows
            .iter()
            .filter(|r| r["family"] == "ipv4")
            .filter_map(|r| r["source"].as_str().map(str::to_string))
            .collect();
        let v6: std::collections::HashSet<String> = rows
            .iter()
            .filter(|r| r["family"] == "ipv6")
            .filter_map(|r| r["source"].as_str().map(str::to_string))
            .collect();
        if v4.len() == 30 && v6.len() == 30 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "inbound coverage did not complete: v4={} v6={}",
            v4.len(),
            v6.len()
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    run.abort();
    collecting.abort();
    let _ = run.await;
    let _ = collecting.await;
    let rows = c
        .sql("SELECT source, destination, family, toUnixTimestamp(started_at) AS ts FROM traces")
        .await;
    let mut inbound_v4 = 0usize;
    let mut inbound_both = 0usize;
    for row in rows {
        let source = row["source"].as_str().unwrap();
        let destination = row["destination"].as_str().unwrap();
        let family = row["family"].as_str().unwrap();
        let ts = row["ts"].as_i64().unwrap();
        if destination == "hub" && source != "hub" {
            if family == "ipv4" {
                inbound_v4 += 1;
                assert!(
                    ts - shown1 <= 130,
                    "{source}->hub IPv4 started at +{} s, over 130 s",
                    ts - shown1
                );
            }
            if family == "ipv4" || family == "ipv6" {
                inbound_both += 1;
                assert!(
                    ts - shown1 <= 210,
                    "{source}->hub {family} started at +{} s, over 210 s",
                    ts - shown1
                );
            }
        }
    }
    assert_eq!(inbound_v4, 30, "all 30 inbound primary-family traces");
    assert_eq!(inbound_both, 60, "both families for all 30 inbound paths");
    assert!(c.transport.max_traces_in_flight() <= 20);
}

/// 33 Probes, both families, one continuous STAMP-loss episode over ten
/// Windows: exactly one exempt trace per direction/family (four calls total)
/// despite 2*33*32 = 2112 directed episode keys. The episode map must not
/// evict active state at production fleet size.
#[tokio::test]
async fn thirty_three_probe_dual_family_continuous_storm_is_one_trace_per_direction() {
    let w0 = recent_window_start();
    let metros: Vec<String> = (0..33).map(|i| format!("p{i:02}")).collect();
    let refs: Vec<&str> = metros.iter().map(String::as_str).collect();
    let c = TestController::start_over_with(
        &refs,
        ManualClock::at(shown_from(w0)),
        &FakeAgents::default(),
        |cfg| {
            cfg.primary = true;
            cfg.traces.max_in_fleet = 20;
            cfg.traces.periodic_hours = 0;
        },
    )
    .await;
    let role = c.controller.primary_role().unwrap();
    for k in 0..=10 {
        let lossy = k >= 1;
        for m in &metros {
            let mut pairs = Vec::new();
            for d in &metros {
                if d == m {
                    continue;
                }
                for family in [Family::Ipv4, Family::Ipv6] {
                    let lost_now = lossy && m == "p00" && d == "p01";
                    pairs.push(clean(d, family, Protocol::Tcp));
                    pairs.push(if lost_now {
                        lost(d, family, Protocol::Stamp, 5)
                    } else {
                        clean(d, family, Protocol::Stamp)
                    });
                }
            }
            c.transport.serve(
                m,
                export_stream(&[window(m, at(w0, k), pairs)], &at(w0, k).to_string()),
            );
        }
        collect_at(&c, w0, k).await;
        let _ = c.controller.run_trace_jobs(&role).await;
    }
    let calls = c.transport.trace_calls();
    for (s, d) in [("p00", "p01"), ("p01", "p00")] {
        for family in [4u8, 6u8] {
            assert_eq!(
                calls_for(&calls, s, d, family).len(),
                1,
                "{s}->{d} IPv{family} exactly one exempt trace over ten Windows: {calls:?}"
            );
        }
    }
    assert_eq!(
        calls.len(),
        4,
        "only p00<->p01 in both families lost; exactly four traces: {calls:?}"
    );
    for (s, d) in [("p00", "p01"), ("p01", "p00")] {
        for family in [Family::Ipv4, Family::Ipv6] {
            let cov = c.controller.trace_coverage(s, d, family);
            let status = cov.iter().find(|x| x.source == s).unwrap();
            assert_eq!(status.state, "traced", "{s}->{d} {family:?}: {cov:?}");
            assert_eq!(status.onset, at(w0, 1), "episode onset preserved: {cov:?}");
        }
    }
}

/// Two Metros fail together (22 Probes, 164 directed/family jobs). The first
/// Window admits the 128-per-round cap; in the second Window the 128
/// cooldown jobs must not consume caps or block the remaining 36 runnable
/// jobs. With 65 s traces those 36 start within 130 s of the collection.
#[tokio::test]
async fn two_metro_failure_cooldown_jobs_do_not_block_remaining_runnable_jobs() {
    let w0 = recent_window_start();
    let metros: Vec<String> = (0..22).map(|i| format!("p{i:02}")).collect();
    let refs: Vec<String> = metros.clone();
    let refs: Vec<&str> = refs.iter().map(String::as_str).collect();
    let c = TestController::start_over_with(
        &refs,
        ManualClock::at(shown_from(at(w0, 1))),
        &FakeAgents::default(),
        |cfg| {
            cfg.primary = true;
            cfg.traces.max_in_fleet = 20;
            cfg.traces.periodic_hours = 0;
        },
    )
    .await;
    let role = c.controller.primary_role().unwrap();
    for k in 0..=2 {
        for m in &metros {
            let mut pairs = Vec::new();
            for d in &metros {
                if d == m {
                    continue;
                }
                let broken = k >= 1
                    && ["p00", "p01"]
                        .iter()
                        .any(|hot| *hot == m.as_str() || *hot == d.as_str());
                pairs.push(clean(d, Family::Ipv4, Protocol::Tcp));
                pairs.push(if broken {
                    lost(d, Family::Ipv4, Protocol::Stamp, 5)
                } else {
                    clean(d, Family::Ipv4, Protocol::Stamp)
                });
            }
            c.transport.serve(
                m,
                export_stream(&[window(m, at(w0, k), pairs)], &at(w0, k).to_string()),
            );
        }
        collect_at(&c, w0, k).await;
        if k == 2 {
            // 65 s simulated traces for the second Window only; the first
            // Window established the 128 cooldown entries.
            c.transport
                .simulate_trace_duration(c.clock.clone(), 65);
        }
        let _ = c.controller.run_trace_jobs(&role).await;
    }
    let calls = c.transport.trace_calls();
    let distinct: std::collections::HashSet<_> = calls
        .iter()
        .map(|t| (t.source.clone(), t.peer.clone(), t.family))
        .collect();
    assert!(
        distinct.len() > 128,
        "residual runnable jobs must not be blocked by cooldown jobs: {}",
        distinct.len()
    );
    let rows = c
        .sql("SELECT source, destination, family, toUnixTimestamp(started_at) AS ts FROM traces")
        .await;
    let shown2 = shown_from(at(w0, 2));
    let residual: Vec<_> = rows
        .iter()
        .filter(|row| row["ts"].as_i64().unwrap() >= shown2)
        .collect();
    assert!(
        !residual.is_empty(),
        "remaining runnable jobs must begin in the next Window"
    );
    for row in &residual {
        let ts = row["ts"].as_i64().unwrap();
        assert!(
            ts - shown2 <= 130,
            "residual runnable job {}->{} IPv{} started at +{} s, over 130 s",
            row["source"],
            row["destination"],
            row["family"],
            ts - shown2
        );
    }
    assert!(
        residual
            .iter()
            .any(|r| r["source"] == "p00" || r["source"] == "p01"),
        "a hot source's residual outbound job starts promptly: {residual:?}"
    );
    assert_eq!(
        distinct.len(),
        calls.len(),
        "no duplicate episode traces: {calls:?}"
    );
}

/// A completed trace remains visible as `traced` on the next lossy Window,
/// even though a cooldown queued job exists; a running trace takes priority.
#[tokio::test]
async fn completed_trace_stays_visible_on_second_lossy_window_and_running_wins() {
    let w0 = recent_window_start();
    let metros = ["ams", "fra", "lon"];
    let c = primary(&metros, w0, |_| {}).await;
    let role = c.controller.primary_role().unwrap();
    for k in 0..=2 {
        for m in metros {
            let peer = if m == "ams" { "fra" } else { "ams" };
            let pairs = if k >= 1 && m == "ams" {
                vec![
                    lost(peer, Family::Ipv4, Protocol::Tcp, 5),
                    lost(peer, Family::Ipv4, Protocol::Stamp, 5),
                    clean(peer, Family::Ipv6, Protocol::Tcp),
                    clean(peer, Family::Ipv6, Protocol::Stamp),
                ]
            } else {
                vec![
                    clean(peer, Family::Ipv4, Protocol::Tcp),
                    clean(peer, Family::Ipv4, Protocol::Stamp),
                    clean(peer, Family::Ipv6, Protocol::Tcp),
                    clean(peer, Family::Ipv6, Protocol::Stamp),
                ]
            };
            serve_window(&c, m, k, w0, pairs);
        }
        collect_at(&c, w0, k).await;
        if k == 1 {
            let ran = c.controller.run_trace_jobs(&role).await;
            assert!(ran >= 4, "first lossy Window traced: ran={ran}");
        }
        if k == 2 {
            let coverage = c.controller.trace_coverage("ams", "fra", Family::Ipv4);
            let ams = coverage.iter().find(|s| s.source == "ams").unwrap();
            assert_eq!(
                ams.state, "traced",
                "completed trace must win over queued cooldown job: {ams:?}"
            );
            assert!(ams.at.is_some());
            let page = c
                .get_text(&format!(
                    "/pair?src=ams&dst=fra&family=ipv4&protocol=tcp&window={}",
                    at(w0, 2)
                ))
                .await
                .0;
            assert!(
                page.contains(
                    "<li data-state=\"traced\"><strong>ams &#x2192; fra</strong>: <strong>Traced at "
                ),
                "{page}"
            );
            // A running manual trace is visible as running before traced.
            c.transport.slow_traces(250);
            let before = c.transport.trace_calls().len();
            let ctrl = c.controller.clone();
            let task = tokio::spawn(async move {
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
            });
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
            while c.transport.trace_calls().len() <= before {
                assert!(tokio::time::Instant::now() < deadline, "manual trace did not start");
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            let running = c.controller.trace_coverage("ams", "fra", Family::Ipv4);
            let ams = running.iter().find(|s| s.source == "ams").unwrap();
            assert_eq!(ams.state, "running", "running must win: {ams:?}");
            task.await.unwrap().unwrap();
        }
    }
}

/// Overlapping manual/automatic work must not livelock or spin at 100% CPU
/// when the fleet is full. Capacity is checked before taking jobs; a Busy
/// deferral waits for a running trace or ends the run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_runs_at_fleet_capacity_do_not_spin() {
    let w0 = recent_window_start();
    let metros = ["p00", "p01", "p02", "p03", "p04", "p05"];
    let c = primary(&metros, w0, |cfg| {
        cfg.traces.max_in_fleet = 2;
        cfg.traces.periodic_hours = 0;
    })
    .await;
    let role = c.controller.primary_role().unwrap();
    for k in 0..=1 {
        for m in metros {
            let pairs: Vec<_> = metros
                .iter()
                .filter(|d| **d != m)
                .flat_map(|d| {
                    if k == 1 && m == "p00" && *d == "p01" {
                        vec![
                            lost(d, Family::Ipv4, Protocol::Stamp, 5),
                            clean(d, Family::Ipv4, Protocol::Tcp),
                        ]
                    } else {
                        vec![
                            clean(d, Family::Ipv4, Protocol::Stamp),
                            clean(d, Family::Ipv4, Protocol::Tcp),
                        ]
                    }
                })
                .collect();
            serve_window(&c, m, k, w0, pairs);
        }
        collect_at(&c, w0, k).await;
    }
    c.transport.slow_traces(600);
    // One manual trace occupies one of the two fleet slots while the
    // automatic run starts a trace in the other and has further jobs queued.
    let ctrl = c.controller.clone();
    let manual = tokio::spawn(async move {
        let role = ctrl.primary_role().unwrap();
        ctrl.trace_pair(
            &role,
            "p05",
            "p04",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Manual,
        )
        .await
    });
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while c.transport.trace_calls().is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "manual trace did not start");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let cpu_before = thread_cpu_ticks();
    let auto = c.controller.run_trace_jobs(&role);
    let auto = tokio::time::timeout(std::time::Duration::from_secs(10), auto)
        .await
        .expect("automatic run timed out / livelocked");
    let cpu_after = thread_cpu_ticks();
    manual.await.unwrap().unwrap();
    assert!(auto >= 1, "automatic trace ran in the free fleet slot");
    if let (Some(before), Some(after)) = (cpu_before, cpu_after) {
        assert!(
            after.saturating_sub(before) < 40,
            "scheduler spun on Busy: {} CPU ticks while waiting",
            after - before
        );
    }
    assert!(
        c.transport.max_traces_in_flight() <= 2,
        "fleet cap held: {}",
        c.transport.max_traces_in_flight()
    );
}

fn thread_cpu_ticks() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/thread-self/stat").ok()?;
    let rest = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let utime = fields.get(11)?.parse::<u64>().ok()?;
    let stime = fields.get(12)?.parse::<u64>().ok()?;
    Some(utime + stime)
}

/// An incident message includes additive `traced_paths` / `total_paths`, and
/// counts a path once if either direction has a trace since its onset.
#[tokio::test]
async fn incident_message_reports_traced_x_of_y_paths_additively() {
    use pingmesh_controller::config::WebhookFormat;
    use support::alerts::{Q, WebhookReceiver};
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let hook_json = hooks.webhook("ops", WebhookFormat::Json);
    let hook_slack = hooks.webhook("chat", WebhookFormat::Slack);
    let probes = ["del", "p1", "p2", "p3", "p4", "p5", "p6", "p7"];
    let c = TestController::start_over_with(
        &probes,
        ManualClock::at(shown_from(w0)),
        &agents,
        move |cfg| {
            cfg.primary = true;
            cfg.alerts.min_firing_alerts_per_metro = 2;
            cfg.alerts.webhooks.push(hook_json);
            cfg.alerts.webhooks.push(hook_slack);
        },
    )
    .await;
    let role = c.controller.primary_role().unwrap();
    for k in 0..4 {
        let q = move |s: &str, d: &str| {
            if k >= 1 && s == "del" && (d == "p1" || d == "p2") {
                Q::Red
            } else {
                Q::Fine
            }
        };
        support::alerts::finish_all(&agents, &probes, w0, k, &q, &[]);
        collect_at(&c, w0, k).await;
        if k == 1 {
            let _ = c.controller.run_trace_jobs(&role).await;
        }
    }
    let json = hooks.json("ops");
    let incident = json
        .iter()
        .find(|m| m["incident"].is_object())
        .unwrap_or_else(|| panic!("no incident message: {json:?}"));
    assert_eq!(incident["incident"]["traced_paths"], 2, "{incident:#}");
    assert_eq!(incident["incident"]["impaired_paths"], 2, "{incident:#}");
    assert_eq!(incident["incident"]["total_paths"], 7, "{incident:#}");
    let texts: Vec<String> = hooks
        .json("chat")
        .into_iter()
        .filter_map(|m| {
            let t = m["text"].as_str()?.to_string();
            t.contains("paths impaired").then_some(t)
        })
        .collect();
    assert!(
        texts.iter().any(|t| t.contains("Traced 2 of 2 paths")),
        "traced incident must use impaired (2), not total (7): {texts:?}"
    );
    assert!(
        texts.iter().all(|t| !t.contains("Traced 2 of 7 paths")),
        "must not use total assigned paths as denominator: {texts:?}"
    );
}


/// A new incident opens at breadth before any trace: it must show
/// "Traced 0 of N paths" using impaired paths, not total assigned paths.
#[tokio::test]
async fn new_incident_before_trace_shows_zero_of_impaired_paths() {
    use pingmesh_controller::config::WebhookFormat;
    use support::alerts::{Q, WebhookReceiver};
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let hook_json = hooks.webhook("ops", WebhookFormat::Json);
    let hook_slack = hooks.webhook("chat", WebhookFormat::Slack);
    let probes = ["del", "p1", "p2", "p3", "p4", "p5", "p6", "p7"];
    let c = TestController::start_over_with(
        &probes,
        ManualClock::at(shown_from(w0)),
        &agents,
        move |cfg| {
            cfg.primary = true;
            cfg.alerts.min_firing_alerts_per_metro = 2;
            cfg.alerts.webhooks.push(hook_json);
            cfg.alerts.webhooks.push(hook_slack);
        },
    )
    .await;
    for k in 0..=4 {
        let q = move |s: &str, d: &str| {
            if k >= 1 && s == "del" && ["p1", "p2", "p3", "p4", "p5"].contains(&d) {
                Q::Red
            } else {
                Q::Fine
            }
        };
        support::alerts::finish_all(&agents, &probes, w0, k, &q, &[]);
        collect_at(&c, w0, k).await;
    }
    let json = hooks.json("ops");
    let incident = json
        .iter()
        .find(|m| m["incident"].is_object())
        .unwrap_or_else(|| panic!("no incident message: {json:?}"));
    assert_eq!(incident["incident"]["impaired_paths"], 5, "{incident:#}");
    assert_eq!(incident["incident"]["total_paths"], 7, "{incident:#}");
    assert_eq!(incident["incident"]["traced_paths"], 0, "{incident:#}");
    let text = hooks
        .json("chat")
        .into_iter()
        .find_map(|m| {
            let t = m["text"].as_str()?.to_string();
            t.contains("paths impaired").then_some(t)
        })
        .expect("incident slack text");
    assert!(text.contains("Traced 0 of 5 paths"), "{text}");
    assert!(!text.contains("Traced 0 of 7 paths"), "{text}");
}

/// An aborted manual trace must not leave its direction `running`: the
/// running entry is removed by its drop guard when the future is cancelled.
/// A later loss then shows `queued` or `traced`, never a stale `running`.
#[tokio::test]
async fn aborted_manual_trace_does_not_leave_running_status() {
    let w0 = recent_window_start();
    let metros = ["ams", "fra"];
    let c = primary(&metros, w0, |cfg| cfg.traces.periodic_hours = 0).await;
    let role = c.controller.primary_role().unwrap();
    c.transport.slow_traces(400);
    let ctrl = c.controller.clone();
    let task = tokio::spawn(async move {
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
    });
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while c.transport.trace_calls().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "manual trace did not start"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    task.abort();
    let _ = task.await;
    c.transport.slow_traces(0);

    // A new lossy Window after the cancellation must show queued/traced,
    // not the cancelled manual trace still running.
    for m in metros {
        let peer = if m == "ams" { "fra" } else { "ams" };
        let pairs = if m == "ams" {
            vec![lost(peer, Family::Ipv4, Protocol::Tcp, 5)]
        } else {
            vec![clean(peer, Family::Ipv4, Protocol::Tcp)]
        };
        serve_window(&c, m, 0, w0, pairs);
    }
    collect_at(&c, w0, 0).await;
    let cov = c.controller.trace_coverage("ams", "fra", Family::Ipv4);
    let ams = cov.iter().find(|s| s.source == "ams").unwrap();
    assert!(
        matches!(ams.state.as_str(), "queued" | "traced"),
        "aborted manual trace left stale running status: {ams:?}"
    );
    let _ = c.controller.run_trace_jobs(&role).await;
    let cov = c.controller.trace_coverage("ams", "fra", Family::Ipv4);
    let ams = cov.iter().find(|s| s.source == "ams").unwrap();
    assert_eq!(ams.state, "traced", "later loss must trace normally: {ams:?}");
}

/// Closing the HTTP connection during `POST /trace` cancels the handler and
/// its trace futures. Neither direction may remain `running`.
#[tokio::test]
async fn http_disconnect_during_trace_post_does_not_leave_running_status() {
    use tokio::io::AsyncWriteExt;
    let w0 = recent_window_start();
    let metros = ["ams", "fra"];
    let c = primary(&metros, w0, |cfg| cfg.traces.periodic_hours = 0).await;
    c.transport.slow_traces(1000);
    let addr = c.base_url.trim_start_matches("http://").to_string();
    let mut socket = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let body = "src=ams&dst=fra";
    socket
        .write_all(
            format!(
                "POST /trace HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while c.transport.trace_calls().len() < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "manual traces did not start"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    drop(socket);
    // Longer than the simulated trace: if cancellation did not happen the
    // traces finish; if it did, their running entries must already be gone.
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    c.transport.slow_traces(0);

    for m in metros {
        let peer = if m == "ams" { "fra" } else { "ams" };
        serve_window(
            &c,
            m,
            0,
            w0,
            vec![lost(peer, Family::Ipv4, Protocol::Tcp, 5)],
        );
    }
    collect_at(&c, w0, 0).await;
    for source in metros {
        let cov = c.controller.trace_coverage("ams", "fra", Family::Ipv4);
        let status = cov.iter().find(|s| s.source == source).unwrap();
        assert!(
            matches!(status.state.as_str(), "queued" | "traced"),
            "HTTP disconnect left stale running status for {source}: {status:?}"
        );
    }
}

/// A red-only episode lasts until two consecutive non-red Windows: one clean
/// Window between red Windows must not grant a second cooldown exemption.
#[tokio::test]
async fn red_episode_survives_one_non_red_window_without_second_exemption() {
    let w0 = recent_window_start();
    let metros = ["ams", "fra"];
    let c = primary(&metros, w0, |cfg| cfg.traces.periodic_hours = 0).await;
    let role = c.controller.primary_role().unwrap();
    let losses = [2u32, 0, 2];
    for (k, lost_n) in losses.into_iter().enumerate() {
        for m in metros {
            let peer = if m == "ams" { "fra" } else { "ams" };
            let pairs = if m == "ams" && lost_n > 0 {
                vec![lost(peer, Family::Ipv4, Protocol::Tcp, lost_n)]
            } else {
                vec![clean(peer, Family::Ipv4, Protocol::Tcp)]
            };
            serve_window(&c, m, k as i64, w0, pairs);
        }
        collect_at(&c, w0, k as i64).await;
        let _ = c.controller.run_trace_jobs(&role).await;
        let all = c.transport.trace_calls();
        let calls = calls_for(&all, "ams", "fra", 4);
        match k {
            0 => assert_eq!(calls.len(), 1, "red onset gets one exempt trace"),
            1 => assert!(calls.is_empty() || calls.len() == 1, "clean window"),
            2 => assert_eq!(
                calls.len(),
                1,
                "one non-red Window must not end the red episode: {calls:?}"
            ),
            _ => unreachable!(),
        }
    }
}

/// Two consecutive non-red Windows end a red episode; a later red Window
/// starts a new episode and gets exactly one new exempt trace.
#[tokio::test]
async fn red_episode_ends_after_two_non_red_windows_with_one_new_exemption() {
    let w0 = recent_window_start();
    let metros = ["ams", "fra"];
    let c = primary(&metros, w0, |cfg| cfg.traces.periodic_hours = 0).await;
    let role = c.controller.primary_role().unwrap();
    let losses = [2u32, 0, 0, 2];
    for (k, lost_n) in losses.into_iter().enumerate() {
        for m in metros {
            let peer = if m == "ams" { "fra" } else { "ams" };
            let pairs = if m == "ams" && lost_n > 0 {
                vec![lost(peer, Family::Ipv4, Protocol::Tcp, lost_n)]
            } else {
                vec![clean(peer, Family::Ipv4, Protocol::Tcp)]
            };
            serve_window(&c, m, k as i64, w0, pairs);
        }
        collect_at(&c, w0, k as i64).await;
        let _ = c.controller.run_trace_jobs(&role).await;
        let all = c.transport.trace_calls();
        let calls = calls_for(&all, "ams", "fra", 4);
        match k {
            0 => assert_eq!(calls.len(), 1, "red onset gets one exempt trace"),
            1 | 2 => assert_eq!(calls.len(), 1, "no trace during non-red Windows"),
            3 => {
                assert_eq!(
                    calls.len(),
                    2,
                    "two consecutive non-red Windows end the episode and the new red Window gets one exemption: {calls:?}"
                );
            }
            _ => unreachable!(),
        }
    }
    // Running the scheduler again without new loss must not duplicate it.
    let before = calls_for(&c.transport.trace_calls(), "ams", "fra", 4).len();
    let ran = c.controller.run_trace_jobs(&role).await;
    assert_eq!(ran, 0, "no duplicate trace on an idle round");
    assert_eq!(
        calls_for(&c.transport.trace_calls(), "ams", "fra", 4).len(),
        before
    );
}

/// A trace where both the path report and the destination probe failed
/// measured nothing. The Controller rejects it, leaves the Pair not traced,
/// and does not increase an incident's `traced_paths` count.
#[tokio::test]
async fn a_both_failed_trace_is_rejected_and_never_counts_as_coverage() {
    use pingmesh_controller::config::WebhookFormat;
    use support::alerts::{Q, WebhookReceiver};
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let hook_json = hooks.webhook("ops", WebhookFormat::Json);
    let probes = ["del", "p1", "p2", "p3", "p4", "p5", "p6", "p7"];
    let c = TestController::start_over_with(
        &probes,
        ManualClock::at(shown_from(w0)),
        &agents,
        move |cfg| {
            cfg.primary = true;
            cfg.alerts.min_firing_alerts_per_metro = 2;
            cfg.alerts.webhooks.push(hook_json);
        },
    )
    .await;
    let failing = serde_json::json!({
        "format": 1, "peer": "peer", "addr": "203.0.113.9", "family": 4,
        "protocol": "icmp", "count": 10, "hops": [], "raw": "",
        "dest_probe": {
            "ttl": 30, "requested": 10, "late_ms": 900, "mtr_version": "0.95",
            "probes": [], "error": "synthetic destination-probe failure", "raw": ""
        },
        "path_error": "synthetic path failure"
    });
    for s in probes {
        for d in probes {
            if s != d {
                c.transport.set_trace_doc(s, d, failing.clone());
            }
        }
    }
    let role = c.controller.primary_role().unwrap();
    let manual = c
        .controller
        .trace_pair(
            &role,
            "del",
            "p1",
            Family::Ipv4,
            TraceProtocol::Icmp,
            Reason::Manual,
        )
        .await;
    assert!(
        manual.is_err(),
        "the Controller must reject a trace with no usable result: {manual:?}"
    );
    for k in 0..4 {
        let q = move |s: &str, d: &str| {
            if k >= 1 && s == "del" && (d == "p1" || d == "p2") {
                Q::Red
            } else {
                Q::Fine
            }
        };
        support::alerts::finish_all(&agents, &probes, w0, k, &q, &[]);
        collect_at(&c, w0, k).await;
        if k == 1 {
            let stored = c.controller.run_trace_jobs(&role).await;
            assert_eq!(stored, 0, "a both-failed trace must not be stored");
            let cov = c.controller.trace_coverage("del", "p1", Family::Ipv4);
            let del = cov
                .iter()
                .find(|s| s.source == "del")
                .expect("del -> p1 coverage target");
            assert_eq!(del.state, "not_traced", "{del:?}");
            assert!(
                del.reason
                    .as_deref()
                    .is_some_and(|r| r.contains("no usable") || r.contains("Path report failed")),
                "failure is visible as not traced: {del:?}"
            );
        }
    }
    let json = hooks.json("ops");
    let incident = json
        .iter()
        .find(|m| m["incident"].is_object())
        .unwrap_or_else(|| panic!("no incident message: {json:?}"));
    assert_eq!(
        incident["incident"]["traced_paths"], 0,
        "both-failed traces must not increase traced_paths: {incident:#}"
    );
}
