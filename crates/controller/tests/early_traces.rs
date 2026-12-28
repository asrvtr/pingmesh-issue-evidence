//! Release B2: Controller early-trace outbox ingestion and canary resolution.

mod support;

use std::time::{SystemTime, UNIX_EPOCH};

use pingmesh_controller::Clock;
use pingmesh_controller::traces::TraceCoverageStatus;
use pingmesh_export::{
    EARLY_ORIGIN, Family, TraceExportLine, TraceOutboxEntry, TraceTiming, early_trace_id,
};
use support::*;

fn now_ms_floor() -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    now * 1000
}

fn dest_probe(answered: bool) -> serde_json::Value {
    let probes: Vec<serde_json::Value> = (0..2)
        .map(|seq| {
            serde_json::json!({
                "seq": seq,
                "outcome": if answered { "answered" } else { "no_reply" },
                "rtt_us": if answered { Some(12_000) } else { None },
                "addr": "203.0.113.9"
            })
        })
        .collect();
    serde_json::json!({
        "ttl": 30,
        "requested": 2,
        "late_ms": 900,
        "mtr_version": "0.95",
        "probes": probes,
        "raw": ""
    })
}

fn hops(dest: &str) -> serde_json::Value {
    serde_json::json!([
        {
            "ttl": 1, "addr": "10.0.0.1", "addrs": ["10.0.0.1"],
            "loss_pct": 0.0, "sent": 30, "last_ms": 1.0, "avg_ms": 1.0,
            "best_ms": 1.0, "worst_ms": 1.0, "stdev_ms": 0.0
        },
        {
            "ttl": 2, "addr": dest, "addrs": [dest],
            "loss_pct": 0.0, "sent": 30, "last_ms": 1.0, "avg_ms": 1.0,
            "best_ms": 1.0, "worst_ms": 1.0, "stdev_ms": 0.0
        }
    ])
}

fn entry(source: &str, peer: &str, started_ms: i64) -> TraceOutboxEntry {
    let id = early_trace_id(source, started_ms, peer, Family::Ipv4);
    TraceOutboxEntry {
        outbox_format: 1,
        sequence: 1,
        id: id.clone(),
        trace_id: id,
        origin: EARLY_ORIGIN.into(),
        episode_key: format!("{source}>{peer}|ipv4|{}|early", started_ms / 1000 / 60 * 60),
        started_at_ms: started_ms,
        peer: peer.into(),
        addr: "203.0.113.9".into(),
        family: 4,
        protocol: "icmp".into(),
        port: None,
        count: 30,
        hops: hops("203.0.113.9"),
        raw: "Start: x\n".into(),
        dest_probe: dest_probe(true),
        path_error: None,
        timing: TraceTiming {
            dest_probe_start_ms: 0,
            dest_probe_end_ms: 20_000,
            path_report_start_ms: 20_000,
            path_report_end_ms: 30_000,
            measurement_order: "dest_first".into(),
        },
    }
}

fn stream(entries: &[TraceOutboxEntry], cursor: &str) -> String {
    let mut out = String::new();
    for e in entries {
        out += &serde_json::to_string(&TraceExportLine::Trace(e.clone())).unwrap();
        out.push('\n');
    }
    out += &serde_json::to_string(&TraceExportLine::Cursor {
        cursor: cursor.into(),
    })
    .unwrap();
    out.push('\n');
    out
}

fn lossy(dst: &str) -> pingmesh_export::PairWindow {
    with_lost(answered(dst, &times(60, 20.0)), 10)
}

fn clean(dst: &str) -> pingmesh_export::PairWindow {
    answered(dst, &times(60, 20.0))
}

async fn primary_two(clock: ManualClock) -> TestController {
    TestController::start_over_with(&["ams", "fra"], clock, &FakeAgents::default(), |c| {
        c.primary = true;
    })
    .await
}

fn serve_loss_windows(c: &TestController, w0: i64) {
    c.transport.serve(
        "ams",
        export_stream(&[window("ams", w0, vec![lossy("fra")])], &w0.to_string()),
    );
    c.transport.serve(
        "fra",
        export_stream(&[window("fra", w0, vec![clean("ams")])], &w0.to_string()),
    );
}

fn serve_clean_windows(c: &TestController, w0: i64, cursor: &str) {
    c.transport.serve(
        "ams",
        export_stream(&[window("ams", w0, vec![clean("fra")])], cursor),
    );
    c.transport.serve(
        "fra",
        export_stream(&[window("fra", w0, vec![clean("ams")])], cursor),
    );
}

#[tokio::test]
async fn valid_primary_early_trace_is_stored_with_identity_and_sets_coverage_without_duplicate() {
    let w0 = recent_window_start();
    let clock = ManualClock::at(shown_from(w0));
    let c = primary_two(clock.clone()).await;
    serve_loss_windows(&c, w0);
    let started_ms = clock.now() * 1000 - 1000;
    let e = entry("ams", "fra", started_ms);
    c.transport
        .serve_early("ams", stream(&[e.clone()], "outboxA:1"));

    c.collect().await;

    assert_eq!(c.transport.early_pulls_of("ams"), [None]);
    let rows = c
        .sql(
            "SELECT toUnixTimestamp(started_at) AS ts, source, destination,
                    toString(family) AS family, toString(protocol) AS protocol,
                    toString(reason) AS reason, trace_id, origin, episode_key,
                    timing, path_error, hop_count, reached
             FROM traces",
        )
        .await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let r = &rows[0];
    assert_eq!(r["source"], "ams");
    assert_eq!(r["destination"], "fra");
    assert_eq!(r["family"], "ipv4");
    assert_eq!(r["protocol"], "icmp");
    assert_eq!(r["reason"], "transition");
    assert_eq!(r["trace_id"], e.trace_id);
    assert_eq!(r["origin"], EARLY_ORIGIN);
    assert_eq!(r["episode_key"], e.episode_key);
    assert_eq!(r["path_error"], "");
    assert_eq!(r["reached"], 1);
    assert_eq!(r["ts"], started_ms.div_euclid(1000));
    let timing: TraceTiming = serde_json::from_str(r["timing"].as_str().unwrap()).unwrap();
    assert_eq!(timing, e.timing);

    let cov = c.controller.trace_coverage("ams", "fra", Family::Ipv4);
    let ams = cov
        .iter()
        .find(|s: &&TraceCoverageStatus| s.source == "ams")
        .expect("coverage target");
    assert_eq!(ams.state, "traced");
    assert_eq!(ams.origin.as_deref(), Some(EARLY_ORIGIN));
    assert_eq!(ams.protocol.as_deref(), Some("icmp"));

    let page = c
        .get_text(&format!(
            "/pair?src=ams&dst=fra&family=ipv4&protocol=tcp&window={w0}"
        ))
        .await
        .0;
    assert!(page.contains("agent_early"), "{page}");
    assert!(page.contains("Traced at"), "{page}");

    // The Controller's own scheduler must not immediately duplicate the
    // early-traced direction/family.
    let role = c.controller.primary_role().unwrap();
    let _ = c.controller.run_trace_jobs(&role).await;
    let dup = c
        .transport
        .trace_calls()
        .into_iter()
        .filter(|t| t.source == "ams" && t.peer == "fra" && t.family == 4)
        .count();
    assert_eq!(dup, 0, "Controller duplicated an early-traced direction");

    c.controller.checkpoint_ingest().await.unwrap();
    let cursors = c
        .sql("SELECT metro, cursor FROM trace_cursors FINAL ORDER BY metro")
        .await;
    assert_eq!(cursors.len(), 1);
    assert_eq!(cursors[0]["metro"], "ams");
    assert_eq!(cursors[0]["cursor"], "outboxA:1");
}

#[tokio::test]
async fn old_agent_is_quiet_noop_and_secondary_never_pulls_ingests_or_advances_cursor() {
    let w0 = recent_window_start();
    let clock = ManualClock::at(shown_from(w0));

    // Secondary: never even calls export-traces, even if an outbox stream is
    // available in the fake transport.
    let sec = TestController::start_over_with(
        &["ams", "fra"],
        clock.clone(),
        &FakeAgents::default(),
        |_| {},
    )
    .await;
    serve_clean_windows(&sec, w0, &w0.to_string());
    let e = entry("ams", "fra", clock.now() * 1000 - 1000);
    sec.transport
        .serve_early("ams", stream(&[e.clone()], "sec:1"));
    sec.collect().await;
    assert!(sec.transport.early_pulls().is_empty());
    assert!(sec.sql("SELECT trace_id FROM traces").await.is_empty());
    assert!(sec.sql("SELECT metro FROM trace_cursors").await.is_empty());

    // Primary with an old Agent (unknown subcommand -> capability absent).
    let pri = primary_two(clock.clone()).await;
    serve_clean_windows(&pri, w0, &w0.to_string());
    pri.transport.early_absent("ams");
    pri.transport.early_absent("fra");
    pri.collect().await;
    let rows = pri.sql("SELECT count() AS n FROM windows").await;
    assert!(rows[0]["n"].as_u64().unwrap() > 0, "Window still stored");
    assert!(pri.sql("SELECT trace_id FROM traces").await.is_empty());
    assert!(pri.transport.early_pulls_of("ams") == vec![None]);
    assert!(pri.transport.early_pulls_of("fra") == vec![None]);
}

#[tokio::test]
async fn poison_entries_are_skipped_bounded_and_cursor_advances_past_them() {
    let w0 = recent_window_start();
    let clock = ManualClock::at(shown_from(w0));
    let c = primary_two(clock.clone()).await;
    serve_clean_windows(&c, w0, &w0.to_string());
    let started_ms = clock.now() * 1000 - 1000;
    let good = entry("ams", "fra", started_ms);

    let mut forged_peer = entry("ams", "fra", started_ms + 1);
    forged_peer.peer = "zzz".into();
    forged_peer.id = early_trace_id("ams", forged_peer.started_at_ms, "zzz", Family::Ipv4);
    forged_peer.trace_id = forged_peer.id.clone();

    let stale_ms = (clock.now() - 7 * 3600) * 1000;
    let stale = entry("ams", "fra", stale_ms);

    let mut both_failed = entry("ams", "fra", started_ms + 2);
    both_failed.path_error = Some("synthetic path failure".into());
    both_failed.dest_probe = serde_json::json!({
        "ttl": 30, "requested": 2, "late_ms": 900, "mtr_version": "0.95",
        "probes": [], "error": "synthetic destination-probe failure", "raw": ""
    });

    let oversized = "x".repeat(pingmesh_export::MAX_OUTBOX_ENTRY_BYTES + 1);
    let mut s = String::new();
    s += "{not json\n";
    s += &oversized;
    s.push('\n');
    for bad in [&forged_peer, &stale, &both_failed] {
        s += &serde_json::to_string(&TraceExportLine::Trace(bad.clone())).unwrap();
        s.push('\n');
    }
    s += &serde_json::to_string(&TraceExportLine::Trace(good.clone())).unwrap();
    s.push('\n');
    s += &serde_json::to_string(&TraceExportLine::Cursor {
        cursor: "poison:7".into(),
    })
    .unwrap();
    s.push('\n');
    c.transport.serve_early("ams", s);

    c.collect().await;
    let rows = c.sql("SELECT trace_id, origin FROM traces").await;
    assert_eq!(rows.len(), 1, "only the valid entry is stored: {rows:?}");
    assert_eq!(rows[0]["trace_id"], good.trace_id);
    assert_eq!(rows[0]["origin"], EARLY_ORIGIN);

    // The next pull asks for the advanced cursor: poison did not stall.
    serve_clean_windows(&c, w0, &(w0 + 60).to_string());
    c.transport.early_absent("ams");
    c.collect().await;
    assert_eq!(
        c.transport.early_pulls_of("ams"),
        [None, Some("poison:7".into())]
    );
}

#[tokio::test]
async fn both_path_and_destination_failure_is_rejected_and_does_not_count_as_coverage() {
    let w0 = recent_window_start();
    let clock = ManualClock::at(shown_from(w0));
    let c = primary_two(clock.clone()).await;
    serve_loss_windows(&c, w0);
    let mut failed = entry("ams", "fra", clock.now() * 1000 - 1000);
    failed.path_error = Some("path failed".into());
    failed.dest_probe = serde_json::json!({
        "ttl": 30, "requested": 2, "late_ms": 900, "mtr_version": "0.95",
        "probes": [], "error": "no answers", "raw": ""
    });
    c.transport.serve_early("ams", stream(&[failed], "fail:1"));
    c.collect().await;
    assert!(c.sql("SELECT trace_id FROM traces").await.is_empty());
    let cov = c.controller.trace_coverage("ams", "fra", Family::Ipv4);
    let ams = cov.iter().find(|s| s.source == "ams").unwrap();
    // It was never stored, so it is queued/not_traced, not counted as traced.
    assert_ne!(ams.state, "traced", "{ams:?}");
}

#[tokio::test]
async fn repeated_pull_rebuild_cursor_change_and_primary_takeover_never_duplicate_plain_mergetree_rows()
 {
    let w0 = recent_window_start();
    let clock = ManualClock::at(shown_from(w0));
    let agents = FakeAgents::default();
    agents.finish(window("ams", w0, vec![clean("fra")]));
    agents.finish(window("fra", w0, vec![clean("ams")]));
    let c = TestController::start_over_with(&["ams", "fra"], clock.clone(), &agents, |c| {
        c.primary = true;
    })
    .await;
    let started_ms = clock.now() * 1000 - 1000;
    let e = entry("ams", "fra", started_ms);
    let first = stream(&[e.clone()], "oldoutbox:1");
    agents.early_stream("ams", Ok(Some(first.clone())));
    c.collect().await;
    let rows = c.sql("SELECT trace_id FROM traces").await;
    assert_eq!(rows.len(), 1, "{rows:?}");

    // A repeated pull of the same entry (crash before cursor checkpoint)
    // must not add a row even though traces is a plain MergeTree.
    c.transport.serve_early("ams", first.clone());
    serve_clean_windows(&c, w0 + 60, &(w0 + 60).to_string());
    c.collect().await;
    let rows = c.sql("SELECT trace_id FROM traces").await;
    assert_eq!(rows.len(), 1, "repeated pull duplicated: {rows:?}");

    // Rebuild/new VM: the outbox id changes and the Agent reads from the
    // start, returning the same stable trace_id; still one row.
    agents.early_stream("ams", Ok(Some(stream(&[e.clone()], "newoutbox:1"))));
    serve_clean_windows(&c, w0 + 120, &(w0 + 120).to_string());
    c.collect().await;
    let rows = c.sql("SELECT trace_id FROM traces").await;
    assert_eq!(rows.len(), 1, "rebuild cursor reset duplicated: {rows:?}");

    // Primary takeover with no cursor checkpoint: the new Primary reads the
    // already-stored trace again and dedups against the plain MergeTree.
    let c = c
        .crash_restart_over_with(&agents, |cfg| cfg.primary = true)
        .await;
    serve_clean_windows(&c, w0 + 180, &(w0 + 180).to_string());
    agents.early_stream("ams", Ok(Some(stream(&[e.clone()], "newoutbox:1"))));
    c.collect().await;
    let rows = c.sql("SELECT trace_id FROM traces").await;
    assert_eq!(rows.len(), 1, "takeover pull duplicated: {rows:?}");
}

#[tokio::test]
async fn checkpointed_outbox_cursor_survives_graceful_restart() {
    let w0 = recent_window_start();
    let clock = ManualClock::at(shown_from(w0));
    let agents = FakeAgents::default();
    agents.finish(window("ams", w0, vec![clean("fra")]));
    agents.finish(window("fra", w0, vec![clean("ams")]));
    let c = TestController::start_over_with(&["ams", "fra"], clock.clone(), &agents, |c| {
        c.primary = true;
    })
    .await;
    let started_ms = clock.now() * 1000 - 1000;
    let e = entry("ams", "fra", started_ms);
    let first = stream(&[e.clone()], "saved:1");
    c.transport.serve_early("ams", first.clone());
    c.collect().await;
    assert_eq!(c.sql("SELECT trace_id FROM traces").await.len(), 1);

    let c = c.restart_over_with(&agents, |cfg| cfg.primary = true).await;
    agents.finish(window("ams", w0 + 60, vec![clean("fra")]));
    agents.finish(window("fra", w0 + 60, vec![clean("ams")]));
    agents.early_stream("ams", Ok(Some(first)));
    c.collect().await;
    assert_eq!(
        c.transport.early_pulls_of("ams"),
        [Some("saved:1".into())],
        "restart loaded the checkpointed outbox cursor"
    );
    assert_eq!(
        c.sql("SELECT trace_id FROM traces").await.len(),
        1,
        "repeated entry after restart deduped"
    );
}

#[tokio::test]
async fn outbox_failure_leaves_window_collection_window_cursor_and_window_rows_untouched() {
    let w0 = recent_window_start();
    let clock = ManualClock::at(shown_from(w0));
    let c = primary_two(clock.clone()).await;
    serve_loss_windows(&c, w0);
    c.transport.fail_early("ams", "early ssh timeout");
    c.transport.fail_early("fra", "early ssh timeout");

    c.collect().await;

    let rows = c.sql("SELECT count() AS n FROM windows").await;
    assert!(
        rows[0]["n"].as_u64().unwrap() >= 1,
        "Window stored: {rows:?}"
    );
    let receipts = c.sql("SELECT count() AS n FROM received_windows").await;
    assert!(receipts[0]["n"].as_u64().unwrap() >= 1, "companion stored");
    assert!(c.sql("SELECT trace_id FROM traces").await.is_empty());
    assert_eq!(c.transport.early_pulls_of("ams"), [None]);

    // Window cursor advanced normally (next export asks for w0), while the
    // failed outbox cursor did not advance.
    serve_clean_windows(&c, w0 + 60, &(w0 + 60).to_string());
    c.transport.early_absent("ams");
    c.transport.early_absent("fra");
    c.collect().await;
    assert!(c.transport.pulls_of("ams").contains(&Some(w0.to_string())));
    assert_eq!(
        c.transport.early_pulls_of("ams"),
        [None, None],
        "outbox failure must not advance outbox cursor"
    );
}

#[tokio::test]
async fn actual_agent_export_traces_output_flows_through_controller_to_clickhouse_and_pair_coverage()
 {
    let w0 = recent_window_start();
    let clock = ManualClock::at(shown_from(w0));
    let state = tempfile::tempdir().unwrap();
    let started_ms = clock.now() * 1000 - 1000;
    let e = entry("ams", "fra", started_ms);

    // Write the same on-disk layout the real Agent's outbox writes, then
    // obtain the pull stream from the actual `pingmesh agent export-traces`
    // command, not a hand-built controller fixture.
    std::fs::create_dir_all(state.path().join("traces")).unwrap();
    std::fs::write(state.path().join("outbox-id"), "e2eoutbox\n").unwrap();
    std::fs::write(state.path().join("outbox-sequence"), "1\n").unwrap();
    std::fs::write(
        state.path().join("traces/00000000000000000001.json"),
        serde_json::to_vec(&e).unwrap(),
    )
    .unwrap();
    let output = std::process::Command::new(pingmesh_testkit::pingmesh_binary())
        .args(["agent", "export-traces", "--state-dir"])
        .arg(state.path())
        .args(["--since", ""])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let exported = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<TraceExportLine> = exported
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        lines
            .iter()
            .any(|l| matches!(l, TraceExportLine::Trace(x) if x.trace_id == e.trace_id))
    );

    let c = primary_two(clock).await;
    serve_loss_windows(&c, w0);
    c.transport.serve_early("ams", exported);
    c.collect().await;

    let rows = c
        .sql("SELECT trace_id, origin, episode_key, timing, path_error FROM traces")
        .await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["trace_id"], e.trace_id);
    assert_eq!(rows[0]["origin"], EARLY_ORIGIN);
    assert_eq!(rows[0]["episode_key"], e.episode_key);
    assert!(!rows[0]["timing"].as_str().unwrap().is_empty());
    let cov = c.controller.trace_coverage("ams", "fra", Family::Ipv4);
    let ams = cov.iter().find(|s| s.source == "ams").unwrap();
    assert_eq!(ams.state, "traced");
    assert_eq!(ams.origin.as_deref(), Some(EARLY_ORIGIN));
    // Sanity: no accidental use of current wall-clock time for freshness.
    assert!(started_ms < now_ms_floor());
}

#[tokio::test]
async fn oversized_line_plus_valid_entry_stores_valid_row_and_advances_cursor() {
    let w0 = recent_window_start();
    let clock = ManualClock::at(shown_from(w0));
    let c = primary_two(clock.clone()).await;
    serve_loss_windows(&c, w0);
    let started_ms = clock.now() * 1000 - 1000;
    let good = entry("ams", "fra", started_ms);
    let oversized = "x".repeat(pingmesh_export::MAX_OUTBOX_ENTRY_BYTES + 1);
    let mut s = String::new();
    s += &oversized;
    s.push('\n');
    s += &serde_json::to_string(&TraceExportLine::Trace(good.clone())).unwrap();
    s.push('\n');
    s += &serde_json::to_string(&TraceExportLine::Cursor {
        cursor: "oversized:2".into(),
    })
    .unwrap();
    s.push('\n');
    c.transport.serve_early("ams", s);

    c.collect().await;

    let rows = c.sql("SELECT trace_id, origin FROM traces").await;
    assert_eq!(rows.len(), 1, "valid row survives oversized poison: {rows:?}");
    assert_eq!(rows[0]["trace_id"], good.trace_id);
    assert_eq!(rows[0]["origin"], EARLY_ORIGIN);

    serve_clean_windows(&c, w0, &(w0 + 60).to_string());
    c.transport.early_absent("ams");
    c.collect().await;
    assert_eq!(
        c.transport.early_pulls_of("ams"),
        [None, Some("oversized:2".into())],
        "cursor advances past the oversized line"
    );
}

#[tokio::test]
async fn more_than_32_trace_lines_are_bounded_and_do_not_stall_cursor() {
    let w0 = recent_window_start();
    let clock = ManualClock::at(shown_from(w0));
    let c = primary_two(clock.clone()).await;
    serve_loss_windows(&c, w0);
    let base_ms = clock.now() * 1000 - 1000;
    let entries: Vec<_> = (0..33)
        .map(|i| entry("ams", "fra", base_ms - i * 1000))
        .collect();
    let mut s = String::new();
    for e in &entries {
        s += &serde_json::to_string(&TraceExportLine::Trace(e.clone())).unwrap();
        s.push('\n');
    }
    s += &serde_json::to_string(&TraceExportLine::Cursor {
        cursor: "many:33".into(),
    })
    .unwrap();
    s.push('\n');
    c.transport.serve_early("ams", s);

    c.collect().await;

    let rows = c.sql("SELECT trace_id FROM traces").await;
    assert_eq!(
        rows.len(),
        pingmesh_export::MAX_OUTBOX_EXPORT_ENTRIES,
        "at most 32 entries are stored: {rows:?}"
    );
    let stored: std::collections::HashSet<String> = rows
        .iter()
        .map(|r| r["trace_id"].as_str().unwrap().to_string())
        .collect();
    for e in &entries[..pingmesh_export::MAX_OUTBOX_EXPORT_ENTRIES] {
        assert!(stored.contains(&e.trace_id), "missing {}", e.trace_id);
    }

    serve_clean_windows(&c, w0, &(w0 + 60).to_string());
    c.transport.early_absent("ams");
    c.collect().await;
    assert_eq!(
        c.transport.early_pulls_of("ams"),
        [None, Some("many:33".into())],
        "more than 32 Trace lines must not stall the cursor"
    );
}
