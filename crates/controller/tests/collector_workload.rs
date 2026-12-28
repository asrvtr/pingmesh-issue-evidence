//! Seam 2: the collector's ClickHouse workload. Cursors and last-pull times
//! live in memory and are checkpointed in batches; `received_windows` and
//! `probe_health` are batched per round; crash recovery refetches from the
//! last checkpoint and duplicate Windows replace their rows in place.
//!
//! The final test is a focused measurement harness: it counts what one
//! steady-state collection round sends to ClickHouse, from ClickHouse's own
//! `system.query_log`.

mod support;

use pingmesh_controller::Clock;
use pingmesh_export::{Family, LostPing, Protocol};
use serde_json::Value;
use support::*;

const PROBES: [&str; 2] = ["ams", "fra"];

fn at(w0: i64, k: i64) -> i64 {
    w0 + 60 * k
}

/// Window `k` for `src` -> every other Probe in [`PROBES`], with health.
fn finish_window(agents: &FakeAgents, w0: i64, k: i64, src: &str, steal: f64) {
    let pairs = PROBES
        .iter()
        .filter(|&&d| d != src)
        .map(|d| answered(d, &times(10, 20.0)))
        .collect();
    let w = with_steal(window(src, at(w0, k), pairs), steal);
    agents.finish(w);
}

/// Both directions of Window `k`. Window 0 from `ams` also carries one
/// lost-Ping record, so duplicate delivery covers `lost_pings` too.
fn finish_both(agents: &FakeAgents, w0: i64, k: i64) {
    let mut ams = window("ams", at(w0, k), vec![answered("fra", &times(10, 20.0))]);
    ams = with_steal(ams, 35.0);
    if k == 0 {
        ams.lost_pings.push(LostPing {
            at_ms: (at(w0, k) + 5) * 1000,
            dst: "fra".into(),
            family: Family::Ipv4,
            protocol: Protocol::Tcp,
            src_port: Some(40001),
            cause: None,
            direction: None,
        });
    }
    agents.finish(ams);
    let fra = with_steal(
        window("fra", at(w0, k), vec![answered("ams", &times(10, 20.0))]),
        1.0,
    );
    agents.finish(fra);
}

async fn count(c: &TestController, query: &str) -> u64 {
    c.sql(query).await[0]["n"].as_u64().unwrap()
}

#[tokio::test]
async fn a_crash_refetches_from_the_last_checkpoint_and_duplicates_replace_in_place() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let clock = ManualClock::at(shown_from(at(w0, 3)));
    let c = TestController::start_over(&PROBES, clock.clone(), &agents).await;

    for k in 0..=2 {
        finish_both(&agents, w0, k);
    }
    c.collect().await;
    assert_eq!(c.transport.pulls_of("ams"), vec![None]);

    // The first round committed cursors in memory but nothing was
    // checkpointed yet: the clock has not reached the 60 s interval.
    assert_eq!(count(&c, "SELECT count() AS n FROM cursors").await, 0);
    assert_eq!(count(&c, "SELECT count() AS n FROM probe_pulls").await, 0);

    // Crash before the checkpoint. Window 3 is new, so the restarted
    // Controller fetches Windows 0..=3 from the beginning again.
    finish_both(&agents, w0, 3);
    let c = c.crash_restart_over(&agents).await;
    c.collect().await;
    assert_eq!(c.transport.pulls_of("ams"), vec![None]);
    assert_eq!(c.transport.pulls_of("fra"), vec![None]);

    // Every table reduced the refetched duplicates by its ReplacingMergeTree
    // key: one row per Window (four Windows, two Probes), one lost Ping.
    assert_eq!(
        count(&c, "SELECT count() AS n FROM windows FINAL").await,
        8,
        "two Pairs per Window over four Windows"
    );
    assert_eq!(
        count(&c, "SELECT count() AS n FROM received_windows FINAL").await,
        8
    );
    assert_eq!(
        count(&c, "SELECT count() AS n FROM probe_health FINAL").await,
        8
    );
    assert_eq!(
        count(&c, "SELECT count() AS n FROM lost_pings FINAL").await,
        1
    );
    let m = c.matrix().await;
    assert_eq!(cell(&m, "ams", "fra")["sent"], 10, "duplicates not summed");
    assert_eq!(cell(&m, "fra", "ams")["sent"], 10);

    // A periodic checkpoint writes all dirty cursors and pull times in one
    // batch per table: one row per Probe, not one row per export.
    clock.advance(60);
    c.collect().await;
    assert_eq!(count(&c, "SELECT count() AS n FROM cursors").await, 2);
    assert_eq!(count(&c, "SELECT count() AS n FROM probe_pulls").await, 2);
    let cursors = c
        .sql("SELECT metro, cursor FROM cursors FINAL ORDER BY metro")
        .await;
    assert_eq!(cursors.len(), 2);
    assert_eq!(cursors[0]["metro"], "ams");
    assert_eq!(cursors[0]["cursor"], at(w0, 3).to_string());
    assert_eq!(cursors[1]["metro"], "fra");
    assert_eq!(cursors[1]["cursor"], at(w0, 3).to_string());

    // Another crash after the checkpoint resumes from it: only Window 4 is
    // pulled, not Windows 0..=3 again.
    clock.advance(60);
    finish_both(&agents, w0, 4);
    let c = c.crash_restart_over(&agents).await;
    c.collect().await;
    assert_eq!(
        c.transport.pulls_of("ams"),
        vec![Some(at(w0, 3).to_string())]
    );
    assert_eq!(
        c.transport.pulls_of("fra"),
        vec![Some(at(w0, 3).to_string())]
    );
    assert_eq!(
        count(&c, "SELECT count() AS n FROM windows FINAL").await,
        10,
        "four old Windows plus the new Window 4, two Pairs each"
    );
}

#[tokio::test]
async fn replayed_duplicate_windows_are_stored_once_in_every_table() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let clock = ManualClock::at(shown_from(at(w0, 1)));
    let c = TestController::start_over(&PROBES, clock, &agents).await;
    for k in 0..=1 {
        finish_both(&agents, w0, k);
    }
    c.collect().await;

    // The Agent ignores the cursor and delivers both Windows again, twice.
    agents.replay_everything(true);
    c.collect().await;
    c.collect().await;
    assert_eq!(count(&c, "SELECT count() AS n FROM windows FINAL").await, 4);
    assert_eq!(
        count(&c, "SELECT count() AS n FROM received_windows FINAL").await,
        4
    );
    assert_eq!(
        count(&c, "SELECT count() AS n FROM probe_health FINAL").await,
        4
    );
    assert_eq!(
        count(&c, "SELECT count() AS n FROM lost_pings FINAL").await,
        1
    );
    let m = c.matrix().await;
    assert_eq!(cell(&m, "ams", "fra")["sent"], 10);
    assert_eq!(cell(&m, "fra", "ams")["sent"], 10);

    // Back to normal: the in-memory cursor advances past the both Windows.
    agents.replay_everything(false);
    finish_both(&agents, w0, 2);
    c.collect().await;
    assert_eq!(
        c.transport.pulls_of("ams").last().unwrap(),
        &Some(at(w0, 1).to_string())
    );
}

#[tokio::test]
async fn views_and_probe_list_are_fresh_before_a_periodic_checkpoint() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let clock = ManualClock::at(shown_from(at(w0, 1)));
    let c = TestController::start_over_with(&PROBES, clock.clone(), &agents, |cfg| {
        cfg.collector.checkpoint_interval_secs = 120;
    })
    .await;
    finish_window(&agents, w0, 0, "ams", 1.0);
    finish_window(&agents, w0, 0, "fra", 1.0);
    // The current Window has ams Host-suspect.
    finish_window(&agents, w0, 1, "ams", 35.0);
    finish_window(&agents, w0, 1, "fra", 1.0);
    c.collect().await;

    // Freshness does not wait for the cursor checkpoint: the Matrix sees
    // the Window, the health flag and the batched companion rows.
    let m = c.matrix().await;
    assert_eq!(cell(&m, "ams", "fra")["state"], "healthy");
    assert_eq!(m["host_suspect"][0]["probe"], "ams");
    assert_eq!(
        count(&c, "SELECT count() AS n FROM received_windows FINAL").await,
        4
    );
    assert_eq!(
        count(&c, "SELECT count() AS n FROM probe_health FINAL").await,
        4
    );
    // The Probe list also sees the new pull and cursor from memory.
    let t1 = clock.now();
    let list = c.probe_list().await;
    let ams = probe_row(&list, "ams");
    assert_eq!(ams["last_pull"], t1);
    assert_eq!(ams["cursor"], at(w0, 1).to_string());
    assert_eq!(ams["cursor_lag_secs"], t1 - (at(w0, 1) + 60));
    assert_eq!(count(&c, "SELECT count() AS n FROM cursors").await, 0);
    assert_eq!(count(&c, "SELECT count() AS n FROM probe_pulls").await, 0);

    // Before 120 s have passed, another round still writes no cursor or
    // pull checkpoint; the views stay fresh from memory.
    clock.advance(60);
    c.collect().await;
    assert_eq!(
        probe_row(&c.probe_list().await, "ams")["last_pull"],
        t1 + 60
    );
    assert_eq!(count(&c, "SELECT count() AS n FROM cursors").await, 0);
    assert_eq!(count(&c, "SELECT count() AS n FROM probe_pulls").await, 0);

    // At 120 s both dirty cursors and both pull times are written together.
    clock.advance(60);
    c.collect().await;
    assert_eq!(count(&c, "SELECT count() AS n FROM cursors").await, 2);
    assert_eq!(count(&c, "SELECT count() AS n FROM probe_pulls").await, 2);
    let pulls = c
        .sql("SELECT metro, toInt64(toUnixTimestamp(max(pulled_at))) AS t FROM probe_pulls GROUP BY metro ORDER BY metro")
        .await;
    assert_eq!(pulls.len(), 2);
    assert_eq!(pulls[0]["t"], t1 + 120);
    assert_eq!(pulls[1]["t"], t1 + 120);
}

#[tokio::test]
async fn a_graceful_restart_keeps_the_checkpointed_cursors_and_pulls() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let clock = ManualClock::at(shown_from(w0));
    let c = TestController::start_over(&PROBES, clock.clone(), &agents).await;
    finish_both(&agents, w0, 0);
    c.collect().await;

    // Graceful restart checkpoints even though the periodic interval has
    // not elapsed yet.
    let c = c.restart_over_with(&agents, |_| {}).await;
    finish_both(&agents, w0, 1);
    c.collect().await;
    assert_eq!(
        c.transport.pulls_of("ams"),
        vec![Some(at(w0, 0).to_string())],
        "the restarted Controller continued after Window 0"
    );
    let list = c.probe_list().await;
    assert_eq!(probe_row(&list, "ams")["last_pull"], clock.now());
    assert_eq!(probe_row(&list, "ams")["cursor"], at(w0, 1).to_string());
}

// ------------------------------------------------------------ measurement

#[derive(Debug, Default, Clone, Copy)]
struct TableCost {
    inserts: u64,
    written_rows: u64,
    selects: u64,
}

async fn query_log_rows(c: &TestController, since: &str) -> Vec<Value> {
    c.exec_sql("SYSTEM FLUSH LOGS").await;
    let db = &c.config.clickhouse.database;
    c.sql(&format!(
        "SELECT query_kind AS kind, tables, written_rows, query
         FROM system.query_log
         WHERE type = 'QueryFinish'
           AND event_time_microseconds > toDateTime64('{since}', 6)
           AND has(databases, '{db}')"
    ))
    .await
}

fn cost_for(rows: &[Value], table: &str) -> TableCost {
    let suffix = format!(".{table}");
    let mut cost = TableCost::default();
    for row in rows {
        let touches = || {
            row["tables"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t.as_str().is_some_and(|t| t.ends_with(&suffix)))
        };
        // `tables` is empty for a few statements, so also check for the
        // table name surrounded by spaces as a fallback.
        let needle = format!(" {table} ");
        let mentions = || row["query"].as_str().is_some_and(|q| q.contains(&needle));
        if !touches() && !mentions() {
            continue;
        }
        match row["kind"].as_str() {
            Some("Insert") => {
                cost.inserts += 1;
                cost.written_rows += row["written_rows"].as_u64().unwrap_or(0);
            }
            Some("Select") => cost.selects += 1,
            _ => {}
        }
    }
    cost
}

#[tokio::test]
async fn a_collection_round_batches_health_receipts_cursors_and_pulls() {
    const METROS: [&str; 8] = ["ams", "fra", "lhr", "sjc", "nyc", "sin", "syd", "gru"];
    const ROUNDS: i64 = 5;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let clock = ManualClock::at(shown_from(w0));
    let c = TestController::start_over(&METROS, clock.clone(), &agents).await;

    let finish_round = |k: i64| {
        for src in METROS {
            let pairs = METROS
                .iter()
                .filter(|&&d| d != src)
                .map(|d| answered(d, &times(10, 20.0)))
                .collect();
            agents.finish(with_steal(window(src, at(w0, k), pairs), 1.0));
        }
    };

    // Warm up: creates the tables/rows and loads the baseline query log.
    finish_round(0);
    c.collect().await;
    let before = c.sql("SELECT toString(now64(6)) AS t").await.remove(0)["t"]
        .as_str()
        .unwrap()
        .to_string();

    // Five steady-state rounds at 15 s each: one 60 s cursor/pull
    // checkpoint falls inside the measured window.
    for k in 1..=ROUNDS {
        clock.advance(15);
        finish_round(k);
        c.collect().await;
    }
    let rows = query_log_rows(&c, &before).await;

    let cursors = cost_for(&rows, "cursors");
    let pulls = cost_for(&rows, "probe_pulls");
    let health = cost_for(&rows, "probe_health");
    let receipts = cost_for(&rows, "received_windows");
    let windows = cost_for(&rows, "windows");
    println!(
        "5 rounds x 8 Probes: cursors {:?}, probe_pulls {:?}, probe_health {:?}, \
         received_windows {:?}, windows {:?}",
        cursors, pulls, health, receipts, windows
    );

    // Cursors and pulls: no per-export SELECT or INSERT. The one checkpoint
    // writes every dirty Probe in one INSERT per table.
    assert_eq!(cursors.selects, 0, "cursor loaded once at startup only");
    assert_eq!(pulls.selects, 0, "pulls loaded once at startup only");
    assert_eq!(cursors.inserts, 1, "one batched cursor checkpoint in 75 s");
    assert_eq!(pulls.inserts, 1, "one batched pull checkpoint in 75 s");
    assert_eq!(cursors.written_rows, 8);
    assert_eq!(pulls.written_rows, 8);

    // Health and receipts: one INSERT per round for all eight Probes,
    // rather than one per Probe.
    assert_eq!(receipts.inserts, ROUNDS as u64);
    assert_eq!(receipts.written_rows, 8 * ROUNDS as u64);
    assert_eq!(health.inserts, ROUNDS as u64);
    assert_eq!(health.written_rows, 8 * ROUNDS as u64);
}
