//! Seam 2: time partitioning of ClickHouse's TTL-based tables.
//!
//! New databases create daily partitions for the high-volume raw tables
//! (`windows`, `lost_pings`) and monthly partitions for the low-volume ones
//! (`windows_hourly`, `received_windows`, `probe_health`, `traces`). Databases
//! made before partitioning existed are rebuilt once at start-up without
//! losing rows, and a later restart is a no-op.

mod support;

use support::*;

const DAY: i64 = 86_400;

/// The partition key each TTL-based table must have.
const PARTITIONS: [(&str, &str); 6] = [
    ("windows", "toYYYYMMDD(window_start)"),
    ("lost_pings", "toYYYYMMDD(sent_at)"),
    ("windows_hourly", "toYYYYMM(hour_start)"),
    ("received_windows", "toYYYYMM(window_start)"),
    ("probe_health", "toYYYYMM(window_start)"),
    ("traces", "toYYYYMM(started_at)"),
];

async fn partition_key(c: &TestController, table: &str) -> String {
    let rows = c
        .sql(&format!(
            "SELECT partition_key FROM system.tables
             WHERE database = currentDatabase() AND name = '{table}'"
        ))
        .await;
    rows.first()
        .and_then(|r| r["partition_key"].as_str())
        .unwrap_or("")
        .to_string()
}

async fn assert_partitioning_and_ttl(c: &TestController) {
    for (table, expected) in PARTITIONS {
        assert_eq!(
            partition_key(c, table).await,
            expected,
            "{table} partition key"
        );
        let rows = c
            .sql(&format!(
                "SELECT engine_full FROM system.tables
                 WHERE database = currentDatabase() AND name = '{table}'"
            ))
            .await;
        let engine = rows[0]["engine_full"].as_str().unwrap();
        // The daily raw tables can drop a whole expired partition with at
        // most a day of over-retention; the monthly low-volume tables keep
        // row-level expiry so their 90-day TTL is not extended by a month.
        let wants_whole_part_drop = matches!(table, "windows" | "lost_pings");
        assert_eq!(
            engine.contains("ttl_only_drop_parts = 1"),
            wants_whole_part_drop,
            "{table} whole-part drop setting: {engine}"
        );
    }
}

async fn active_partitions(c: &TestController, table: &str) -> Vec<String> {
    c.sql(&format!(
        "SELECT DISTINCT partition FROM system.parts
         WHERE database = currentDatabase() AND table = '{table}' AND active
         ORDER BY partition"
    ))
    .await
    .into_iter()
    .map(|r| r["partition"].as_str().unwrap().to_string())
    .collect()
}

#[tokio::test]
async fn new_ttl_tables_are_partitioned_by_day_or_month() {
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(1_800_000_000)).await;
    assert_partitioning_and_ttl(&mesh).await;

    // Daily raw table: two days become two partitions.
    mesh.exec_sql(&format!(
        "INSERT INTO windows (source, destination, family, protocol, window_start,
                              sent, answered, histogram)
         VALUES ('ams', 'fra', 'ipv4', 'tcp', toStartOfDay(now()), 1, 1, []),
                ('ams', 'fra', 'ipv4', 'tcp', toStartOfDay(now()) - INTERVAL 1 DAY, 1, 1, [])"
    ))
    .await;
    assert_eq!(active_partitions(&mesh, "windows").await.len(), 2);

    // Monthly low-volume table: this month and last month are two partitions.
    mesh.exec_sql(
        "INSERT INTO probe_health (source, window_start, steal_pct)
         VALUES ('ams', toStartOfMonth(now()), 0),
                ('ams', toStartOfMonth(now()) - INTERVAL 1 MONTH, 0)",
    )
    .await;
    assert_eq!(active_partitions(&mesh, "probe_health").await.len(), 2);
}

/// A `SHOW CREATE` statement with the partition key and part-dropping
/// setting removed, i.e. what an older Pingmesh build created.
fn legacy_ddl(ddl: &str, partition_key: &str) -> String {
    ddl.replace(&format!("PARTITION BY {partition_key} "), "")
        .replace("ttl_only_drop_parts = 1, ", "")
        .replace(", ttl_only_drop_parts = 1", "")
        .replace(
            "SETTINGS ttl_only_drop_parts = 1",
            "SETTINGS index_granularity = 8192",
        )
}

#[tokio::test]
async fn legacy_tables_are_migrated_preserving_rows_and_partitions() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;

    let mut legacy = Vec::new();
    for (table, partition) in PARTITIONS {
        let rows = mesh
            .sql(&format!(
                "SELECT create_table_query FROM system.tables
                 WHERE database = currentDatabase() AND name = '{table}'"
            ))
            .await;
        let ddl = rows[0]["create_table_query"].as_str().unwrap();
        assert!(ddl.contains("PARTITION BY"), "{table}: {ddl}");
        let legacy_sql = legacy_ddl(ddl, partition);
        assert!(
            !legacy_sql.contains("PARTITION BY"),
            "{table}: {legacy_sql}"
        );
        assert!(
            !legacy_sql.contains("ttl_only_drop_parts"),
            "{table}: {legacy_sql}"
        );
        legacy.push((table, legacy_sql));
    }
    for (table, ddl) in &legacy {
        mesh.exec_sql(&format!("DROP TABLE {table}")).await;
        mesh.exec_sql(ddl).await;
        assert_eq!(partition_key(&mesh, table).await, "", "{table} legacy key");
    }

    // Two days of raw rows and two months of rollups / low-volume rows.
    let prev_day = w - DAY;
    mesh.exec_sql(&format!(
        "INSERT INTO windows (source, destination, family, protocol, window_start,
                              sent, answered, histogram)
         VALUES ('ams', 'fra', 'ipv4', 'tcp', toDateTime({w}), 10, 9, []),
                ('ams', 'fra', 'ipv4', 'tcp', toDateTime({prev_day}), 10, 10, [])"
    ))
    .await;
    mesh.exec_sql(&format!(
        "INSERT INTO received_windows (source, window_start)
         VALUES ('ams', toStartOfMonth(toDateTime({w}))),
                ('ams', toStartOfMonth(toDateTime({w})) - INTERVAL 1 MONTH)"
    ))
    .await;
    mesh.exec_sql(&format!(
        "INSERT INTO windows_hourly (source, destination, family, protocol, hour_start,
                                     windows, sent, answered, histogram)
         VALUES ('ams', 'fra', 'ipv4', 'tcp', toStartOfMonth(toDateTime({w})), 1, 10, 9, [toUInt64(9)]),
                ('ams', 'fra', 'ipv4', 'tcp', toStartOfMonth(toDateTime({w})) - INTERVAL 1 MONTH,
                 1, 10, 9, [toUInt64(9)])"
    ))
    .await;
    mesh.exec_sql(&format!(
        "INSERT INTO lost_pings (source, destination, family, protocol, sent_at,
                                 source_port, cause, direction)
         VALUES ('ams', 'fra', 'ipv4', 'tcp', fromUnixTimestamp64Milli({w}000), 40001, 'timeout', ''),
                ('ams', 'fra', 'ipv4', 'tcp', fromUnixTimestamp64Milli({prev_day}000), 40002, 'refused', '')"
    ))
    .await;
    mesh.exec_sql(&format!(
        "INSERT INTO probe_health (source, window_start, steal_pct)
         VALUES ('ams', toStartOfMonth(toDateTime({w})), 1.0),
                ('ams', toStartOfMonth(toDateTime({w})) - INTERVAL 1 MONTH, 2.0)"
    ))
    .await;
    mesh.exec_sql(&format!(
        "INSERT INTO traces (started_at, source, destination, family, protocol, reason,
                             path_hash, hop_count, reached, hops, raw,
                             requested_count, destination_addr, dest_probe, host_state)
         VALUES (toStartOfMonth(toDateTime({w})), 'ams', 'fra', 'ipv4', 'icmp', 'manual',
                'h1', 1, 1, '[]', 'old trace', 1, '203.0.113.1', '', ''),
                (toStartOfMonth(toDateTime({w})) - INTERVAL 1 MONTH, 'ams', 'fra', 'ipv4', 'icmp', 'manual',
                'h2', 1, 1, '[]', 'older trace', 1, '203.0.113.1', '', '')"
    ))
    .await;

    // A staging table left by an interrupted earlier migration must be
    // discarded without touching the legacy table.
    mesh.exec_sql("CREATE TABLE windows__pingmesh_partitioned (junk UInt8) ENGINE = Memory")
        .await;
    let rows = mesh.sql("SELECT count() AS n FROM windows").await;
    assert_eq!(rows[0]["n"], 2);

    let mesh = mesh.restart().await;
    assert_partitioning_and_ttl(&mesh).await;
    let leftovers = mesh
        .sql(
            "SELECT name FROM system.tables
             WHERE database = currentDatabase() AND name LIKE '%__pingmesh_partitioned'",
        )
        .await;
    assert!(
        leftovers.is_empty(),
        "staging tables left behind: {leftovers:?}"
    );

    // Every row survived, with its values and its new partition split.
    for (table, _) in PARTITIONS {
        let rows = mesh.sql(&format!("SELECT count() AS n FROM {table}")).await;
        assert_eq!(rows[0]["n"], 2, "{table} rows");
        let parts = active_partitions(&mesh, table).await;
        assert_eq!(parts.len(), 2, "{table} partitions: {parts:?}");
    }
    let windows = mesh
        .sql("SELECT sum(sent) AS sent, sum(answered) AS answered FROM windows FINAL")
        .await;
    assert_eq!(windows[0]["sent"], 20);
    assert_eq!(windows[0]["answered"], 19);
    let lost = mesh
        .sql(
            "SELECT count() AS n, groupArray(cause) AS causes FROM lost_pings FINAL
             WHERE source_port IN (40001, 40002)",
        )
        .await;
    assert_eq!(lost[0]["n"], 2);
    let hours = mesh
        .sql("SELECT sum(sent) AS sent FROM windows_hourly FINAL")
        .await;
    assert_eq!(hours[0]["sent"], 20);
    let traces = mesh.sql("SELECT raw FROM traces ORDER BY started_at").await;
    assert_eq!(traces.len(), 2);
    assert_eq!(traces[0]["raw"], "older trace");
    assert_eq!(traces[1]["raw"], "old trace");

    // Starting again with the new schema changes nothing and adds no rows.
    let mesh = mesh.restart().await;
    assert_partitioning_and_ttl(&mesh).await;
    for (table, _) in PARTITIONS {
        let rows = mesh.sql(&format!("SELECT count() AS n FROM {table}")).await;
        assert_eq!(rows[0]["n"], 2, "{table} rows after second restart");
    }
}
