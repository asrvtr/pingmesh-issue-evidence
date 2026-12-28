//! Seam 2 migration retry-safety tests for issue #69 (W1): deterministic
//! migration ids, migration budget, wait-or-fail without dropping staging,
//! finished leftover staging recopy, concurrent fresh databases and no KILL
//! on client timeout/disconnect.

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use pingmesh_controller::config::ControllerConfig;
use pingmesh_controller::{Controller, migration_query_id};
use support::*;

const OLD_WINDOWS_DDL: &str = "CREATE TABLE windows (
    source LowCardinality(String),
    destination LowCardinality(String),
    family Enum8('ipv4' = 4, 'ipv6' = 6),
    protocol Enum8('tcp' = 1, 'icmp' = 2, 'payload' = 3, 'stamp' = 4),
    window_start DateTime('UTC'),
    sent UInt32,
    answered UInt32,
    histogram Array(UInt32),
    reflected Nullable(UInt32),
    forward_histogram Array(UInt32),
    reverse_histogram Array(UInt32),
    inserted_at DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
) ENGINE = ReplacingMergeTree(inserted_at)
ORDER BY (family, protocol, source, destination, window_start)";

const OLD_ROW: &str = "INSERT INTO windows (source, destination, family, protocol, window_start, sent, answered, histogram, reflected, forward_histogram, reverse_histogram) VALUES ('ams','fra','ipv4','tcp',now() - INTERVAL 1 HOUR,60,59,[],NULL,[],[])";

async fn ch_exec(database: &str, sql: &str) -> String {
    let ch = support::clickhouse::clickhouse();
    let resp = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
        .post(&ch.url)
        .query(&[("database", database)])
        .header("X-ClickHouse-User", support::clickhouse::USER)
        .header("X-ClickHouse-Key", support::clickhouse::PASSWORD)
        .body(sql.to_string())
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let text = resp.text().await.unwrap();
    assert!(status.is_success(), "{sql}: {status}: {text}");
    text
}

async fn ch_scalar(database: &str, sql: &str) -> String {
    ch_exec(database, sql).await.trim().to_string()
}

async fn create_database(database: &str) {
    ch_exec(
        "default",
        &format!("CREATE DATABASE IF NOT EXISTS {database}"),
    )
    .await;
}

async fn make_old_windows(database: &str) {
    create_database(database).await;
    ch_exec(database, OLD_WINDOWS_DDL).await;
    ch_exec(database, OLD_ROW).await;
}

fn config_for(database: &str, url: &str) -> ControllerConfig {
    let mut config = TestController::config_for(&["ams", "fra"], Default::default());
    config.clickhouse.database = database.to_string();
    config.clickhouse.url = url.to_string();
    config
}

async fn start_controller(config: ControllerConfig) -> anyhow::Result<Controller> {
    Controller::start(
        config,
        Arc::new(FakeTransport::default()),
        Arc::new(ManualClock::at(1_798_000_000)),
    )
    .await
}

fn query_param(req: &RecordedRequest, name: &str) -> Option<String> {
    req.query_string().split('&').find_map(|p| {
        let (k, v) = p.split_once('=')?;
        if k == name { Some(v.to_string()) } else { None }
    })
}

fn req_sql(req: &RecordedRequest) -> &str {
    &req.body
}

#[test]
fn migration_query_id_is_deterministic_strict_and_distinct_across_databases() {
    let a = migration_query_id("db_one", "windows");
    let b = migration_query_id("db_one", "windows");
    let c = migration_query_id("db_two", "windows");
    let d = migration_query_id("db_one", "received_windows");
    assert_eq!(a, b, "same database+table reuses the id on retry");
    assert_ne!(a, c, "different databases get distinct ids");
    assert_ne!(a, d, "different tables get distinct ids");
    for id in [&a, &c, &d] {
        assert!(
            id.starts_with("pm-mig-")
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "strict charset: {id}"
        );
    }
}

#[tokio::test]
async fn migration_copy_uses_deterministic_id_migration_budget_and_preserves_rows() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let db = support::clickhouse::fresh_database();
    make_old_windows(&db).await;
    let expected_id = migration_query_id(&db, "windows");
    let mut config = config_for(&db, &proxy.url());
    config.clickhouse.migration_timeout_ms = 3_600_000;
    proxy.clear_recorded();
    let _controller = start_controller(config).await.expect("controller starts");
    let recorded = proxy.recorded();
    let copy = recorded
        .iter()
        .find(|r| req_sql(r).starts_with("INSERT INTO `windows__pingmesh_partitioned`"))
        .expect("migration copy recorded");
    assert_eq!(
        query_param(copy, "query_id").as_deref(),
        Some(expected_id.as_str())
    );
    assert_eq!(
        query_param(copy, "timeout_overflow_mode").as_deref(),
        Some("throw")
    );
    assert!(!copy.query_string().contains("readonly="));
    assert!(
        !copy
            .query_string()
            .contains("cancel_http_readonly_queries_on_client_close")
    );
    let max: f64 = query_param(copy, "max_execution_time")
        .expect("migration server deadline")
        .parse()
        .unwrap();
    assert!(max > 3_500.0 && max <= 3_600.0, "migration budget {max}");
    assert!(
        !recorded.iter().any(|r| r.sql().starts_with("KILL QUERY")),
        "migration never KILLs"
    );
    assert_eq!(
        ch_scalar(
            &db,
            "SELECT count() FROM windows FINAL WHERE source = 'ams' AND destination = 'fra'"
        )
        .await,
        "1"
    );
    assert_eq!(
        ch_scalar(
            &db,
            "SELECT partition_key FROM system.tables WHERE database = currentDatabase() AND name = 'windows'"
        )
        .await,
        "toYYYYMMDD(window_start)"
    );
}

#[tokio::test]
async fn previous_active_migration_waits_then_fails_without_dropping_staging() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let db = support::clickhouse::fresh_database();
    make_old_windows(&db).await;
    // Leave a distinct leftover staging table that a naive restart would drop.
    ch_exec(
        &db,
        "CREATE TABLE `windows__pingmesh_partitioned` AS windows",
    )
    .await;
    ch_exec(
        &db,
        "INSERT INTO `windows__pingmesh_partitioned` (source, destination, family, protocol, window_start, sent, answered, histogram) VALUES ('canary','keep','ipv4','tcp',now() - INTERVAL 1 HOUR,1,1,[])",
    )
    .await;
    let migration_id = migration_query_id(&db, "windows");
    // Simulate a previous Controller's copy still running with the exact id.
    let ch = support::clickhouse::clickhouse();
    let dummy = {
        let url = format!("{}/?database={db}&query_id={migration_id}", ch.url);
        tokio::spawn(async move {
            let _ = reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .post(url)
                .header("X-ClickHouse-User", support::clickhouse::USER)
                .header("X-ClickHouse-Key", support::clickhouse::PASSWORD)
                .body("SELECT sleep(1) FROM numbers(1)")
                .send()
                .await;
        })
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let n: u64 = ch_scalar(
            "default",
            &format!("SELECT count() FROM system.processes WHERE query_id = '{migration_id}'"),
        )
        .await
        .parse()
        .unwrap();
        if n > 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "dummy migration query did not start"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let mut config = config_for(&db, &proxy.url());
    config.clickhouse.migration_timeout_ms = 350;
    proxy.clear_recorded();
    let started = Instant::now();
    let err = match start_controller(config).await {
        Err(e) => e,
        Ok(_) => panic!("second Controller must fail while copy is active"),
    };
    let elapsed = started.elapsed();
    let msg = format!("{err:#}");
    assert!(msg.contains("windows"), "{msg}");
    assert!(msg.contains(&migration_id), "{msg}");
    assert!(
        elapsed >= Duration::from_millis(250),
        "waited bounded: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "did not wait forever: {elapsed:?}"
    );
    // No staging drop, no second copy, no KILL.
    let recorded = proxy.recorded();
    assert!(
        !recorded.iter().any(|r| req_sql(r).starts_with("DROP TABLE")
            || req_sql(r).contains("windows__pingmesh_partitioned")
                && req_sql(r).starts_with("INSERT INTO `windows__pingmesh_partitioned`")),
        "must not touch staging: {recorded:#?}"
    );
    assert!(!recorded.iter().any(|r| r.sql().starts_with("KILL QUERY")));
    assert_eq!(
        ch_scalar(&db, "SELECT count() FROM `windows__pingmesh_partitioned`").await,
        "1",
        "leftover staging preserved while active copy exists"
    );
    // Once the previous copy finishes, a restart succeeds and migrates.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let n: u64 = ch_scalar(
            "default",
            &format!("SELECT count() FROM system.processes WHERE query_id = '{migration_id}'"),
        )
        .await
        .parse()
        .unwrap();
        if n == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "dummy copy did not finish");
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(1), dummy).await;
    let mut config = config_for(&db, &proxy.url());
    config.clickhouse.migration_timeout_ms = 1_000;
    let _controller = start_controller(config)
        .await
        .expect("restart after previous copy finished succeeds");
    assert_eq!(
        ch_scalar(
            &db,
            "SELECT count() FROM windows FINAL WHERE source = 'ams'"
        )
        .await,
        "1"
    );
}

#[tokio::test]
async fn finished_leftover_staging_is_dropped_and_recopied_preserving_old_table() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let db = support::clickhouse::fresh_database();
    make_old_windows(&db).await;
    ch_exec(
        &db,
        "CREATE TABLE `windows__pingmesh_partitioned` AS windows",
    )
    .await;
    ch_exec(
        &db,
        "INSERT INTO `windows__pingmesh_partitioned` (source, destination, family, protocol, window_start, sent, answered, histogram) VALUES ('stale','marker','ipv4','tcp',now() - INTERVAL 1 HOUR,1,1,[])",
    )
    .await;
    let mut config = config_for(&db, &proxy.url());
    config.clickhouse.migration_timeout_ms = 60_000;
    proxy.clear_recorded();
    let _controller = start_controller(config).await.expect("controller starts");
    let recorded = proxy.recorded();
    let sqls: Vec<String> = recorded.iter().map(|r| req_sql(r).to_string()).collect();
    let drop_pos = sqls
        .iter()
        .position(|s| s.starts_with("DROP TABLE IF EXISTS `windows__pingmesh_partitioned`"))
        .expect("stale staging dropped");
    let copy_pos = sqls
        .iter()
        .position(|s| s.starts_with("INSERT INTO `windows__pingmesh_partitioned`"))
        .expect("copy recopied");
    let exchange_pos = sqls
        .iter()
        .position(|s| s.starts_with("EXCHANGE TABLES `windows`"))
        .expect("exchange");
    assert!(drop_pos < copy_pos && copy_pos < exchange_pos, "{sqls:#?}");
    // Old row preserved, stale staging marker gone.
    assert_eq!(
        ch_scalar(
            &db,
            "SELECT count() FROM windows FINAL WHERE source = 'ams'"
        )
        .await,
        "1"
    );
    assert_eq!(
        ch_scalar(
            &db,
            "SELECT count() FROM windows FINAL WHERE source = 'stale'"
        )
        .await,
        "0"
    );
}

#[tokio::test]
async fn migration_client_timeout_issues_no_kill_and_is_bounded_safely() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let db = support::clickhouse::fresh_database();
    make_old_windows(&db).await;
    let mut config = config_for(&db, &proxy.url());
    config.clickhouse.migration_timeout_ms = 900;
    proxy.clear_recorded();
    let (started, release) =
        proxy.hold_next_containing("INSERT INTO `windows__pingmesh_partitioned`");
    let start = tokio::spawn(start_controller(config));
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("migration copy reached gate");
    let result = tokio::time::timeout(Duration::from_secs(4), start)
        .await
        .expect("startup bounded")
        .unwrap();
    let err = match result {
        Err(e) => e,
        Ok(_) => panic!("timed-out migration fails startup"),
    };
    let msg = format!("{err:#}");
    assert!(
        !msg.contains("http://") && !msg.contains("INSERT INTO") && !msg.contains("pingmesh\":"),
        "startup error must be safe: {msg}"
    );
    release.notify_one();
    tokio::time::sleep(Duration::from_millis(250)).await;
    let recorded = proxy.recorded();
    let copy = recorded
        .iter()
        .find(|r| req_sql(r).starts_with("INSERT INTO `windows__pingmesh_partitioned`"))
        .expect("copy recorded");
    let max: f64 = query_param(copy, "max_execution_time")
        .expect("migration server deadline")
        .parse()
        .unwrap();
    assert!(max > 0.5 && max <= 0.9, "migration timeout {max}");
    assert!(!copy.query_string().contains("readonly="));
    assert!(
        !recorded.iter().any(|r| r.sql().starts_with("KILL QUERY")),
        "a dropped/timed-out migration must not be KILLed"
    );
}

#[tokio::test]
async fn two_fresh_databases_migrate_concurrently_with_distinct_ids() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let db1 = support::clickhouse::fresh_database();
    let db2 = support::clickhouse::fresh_database();
    make_old_windows(&db1).await;
    make_old_windows(&db2).await;
    let id1 = migration_query_id(&db1, "windows");
    let id2 = migration_query_id(&db2, "windows");
    assert_ne!(id1, id2);
    let mut c1 = config_for(&db1, &proxy.url());
    let mut c2 = config_for(&db2, &proxy.url());
    c1.clickhouse.migration_timeout_ms = 120_000;
    c2.clickhouse.migration_timeout_ms = 120_000;
    proxy.clear_recorded();
    let (r1, r2) = tokio::join!(start_controller(c1), start_controller(c2));
    r1.expect("db1 starts");
    r2.expect("db2 starts");
    let recorded = proxy.recorded();
    for (db, expected) in [(&db1, &id1), (&db2, &id2)] {
        let copy = recorded
            .iter()
            .find(|r| {
                req_sql(r).starts_with("INSERT INTO `windows__pingmesh_partitioned`")
                    && query_param(r, "database").as_deref() == Some(db.as_str())
            })
            .unwrap_or_else(|| panic!("copy recorded for {db}"));
        assert_eq!(
            query_param(copy, "query_id").as_deref(),
            Some(expected.as_str())
        );
    }
    for db in [&db1, &db2] {
        assert_eq!(
            ch_scalar(
                db,
                "SELECT partition_key FROM system.tables WHERE database = currentDatabase() AND name = 'windows'"
            )
            .await,
            "toYYYYMMDD(window_start)"
        );
        assert_eq!(
            ch_scalar(db, "SELECT count() FROM windows FINAL").await,
            "1"
        );
    }
}

/// A held `system.processes` polling statement must be bounded by the whole
/// remaining `migration_timeout_ms` budget (not the 120 s background read
/// budget), fail startup safely without touching staging and never KILL.
#[tokio::test]
async fn held_previous_migration_poll_is_bounded_by_migration_timeout_and_never_kills() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let db = support::clickhouse::fresh_database();
    make_old_windows(&db).await;
    let migration_id = migration_query_id(&db, "windows");
    let mut config = config_for(&db, &proxy.url());
    config.clickhouse.migration_timeout_ms = 400;
    proxy.clear_recorded();
    let (held, release) = proxy.hold_next_containing("FROM system.processes");
    let started_at = Instant::now();
    let controller = tokio::spawn(start_controller(config));
    tokio::time::timeout(Duration::from_secs(2), held.notified())
        .await
        .expect("previous-migration poll reached the hold");
    let waited = Instant::now();
    let result = tokio::time::timeout(Duration::from_millis(900), controller)
        .await
        .expect("held poll must finish within the migration budget, not 120 s")
        .expect("controller task joins");
    let elapsed = waited.elapsed();
    assert!(
        elapsed < Duration::from_millis(900),
        "held poll outlived migration timeout: {elapsed:?}"
    );
    assert!(
        started_at.elapsed() < Duration::from_millis(1_500),
        "startup did not return bounded: {:?}",
        started_at.elapsed()
    );
    let err = match result {
        Err(e) => e,
        Ok(_) => panic!("held previous-migration poll must fail startup"),
    };
    let msg = format!("{err:#}");
    assert!(msg.contains("windows"), "{msg}");
    assert!(msg.contains(&migration_id), "{msg}");
    assert!(
        !msg.contains("http://") && !msg.contains("SELECT ") && !msg.contains("INSERT INTO"),
        "startup error must be safe: {msg}"
    );
    let recorded = proxy.recorded();
    let poll = recorded
        .iter()
        .find(|r| req_sql(r).contains("FROM system.processes"))
        .expect("held poll recorded");
    let max: f64 = query_param(poll, "max_execution_time")
        .expect("poll server deadline")
        .parse()
        .unwrap();
    assert!(
        max > 0.0 && max <= 0.4,
        "poll max_execution_time must be capped by the migration budget: {max}"
    );
    assert_eq!(
        query_param(poll, "readonly").as_deref(),
        Some("2"),
        "the poll is a read-only SELECT"
    );
    release.notify_one();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let recorded = proxy.recorded();
    assert!(
        !recorded.iter().any(|r| r.sql().starts_with("KILL QUERY")),
        "a timed-out previous-migration poll must not issue KILL: {recorded:#?}"
    );
    assert!(
        !recorded.iter().any(|r| {
            let sql = req_sql(r);
            sql.starts_with("DROP TABLE") || sql.starts_with("INSERT INTO `windows__pingmesh_partitioned`")
        }),
        "must not drop staging or start a copy: {recorded:#?}"
    );
    // The old table and any staging are untouched.
    assert_eq!(
        ch_scalar(&db, "SELECT count() FROM windows FINAL WHERE source = 'ams'").await,
        "1"
    );
}
