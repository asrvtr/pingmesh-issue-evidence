//! Storage: ClickHouse over its HTTP interface.
//!
//! Schema (created on start if missing):
//!
//! The export's histograms are sparse, but they are stored dense: a fixed
//! `Array(UInt32)` of `BUCKETS` counts keeps `sumForEach` (merging) trivial,
//! and ClickHouse's compression makes the runs of zeros nearly free.
//!
//! ```sql
//! CREATE TABLE windows (
//!     source       LowCardinality(String),   -- source Probe's Metro
//!     destination  LowCardinality(String),   -- destination Probe's Metro
//!     family       Enum8('ipv4' = 4, 'ipv6' = 6),
//!     protocol     Enum8('tcp' = 1, 'icmp' = 2, 'payload' = 3, 'stamp' = 4),
//!     window_start DateTime('UTC'),
//!     sent         UInt32,
//!     answered     UInt32,
//!     histogram    Array(UInt32),            -- pingmesh_export::BUCKETS counts, dense
//!     reflected    Nullable(UInt32),         -- STAMP: Pings the far Probe reflected
//!     forward_histogram Array(UInt32),       -- STAMP: the same, of the Forward delay
//!     reverse_histogram Array(UInt32),       -- STAMP: the same, of the Reverse delay
//!     inserted_at  DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
//! ) ENGINE = ReplacingMergeTree(inserted_at)
//! PARTITION BY toYYYYMMDD(window_start)
//! ORDER BY (family, protocol, source, destination, window_start)
//! TTL window_start + INTERVAL 90 DAY
//! SETTINGS ttl_only_drop_parts = 1;
//!
//! CREATE TABLE cursors (
//!     metro      String,
//!     cursor     String,
//!     updated_at DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
//! ) ENGINE = ReplacingMergeTree(updated_at)
//! ORDER BY metro;
//!
//! CREATE TABLE received_windows (
//!     source       LowCardinality(String),   -- source Probe's Metro
//!     window_start DateTime('UTC'),
//!     inserted_at  DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
//! ) ENGINE = ReplacingMergeTree(inserted_at)
//! PARTITION BY toYYYYMM(window_start)
//! ORDER BY (source, window_start)
//! TTL window_start + INTERVAL 90 DAY;
//! ```
//!
//! The two direction histograms (ticket 29, ADR-0015) are the round-trip
//! histogram's own encoding and bucket edges, so they merge exactly as it
//! does, into `windows_hourly` and into a Baseline. They are **empty**, not
//! 468 zeros, for every protocol but STAMP and for a STAMP Window whose
//! Agent had no direction to read: a TCP row pays two empty arrays and a
//! STAMP row three histograms (ADR-0015, Consequences). Each reading is
//! the Probes' delay plus or minus their clock offset, never a one-way
//! latency, which is why nothing here or downstream publishes one.
//!
//! `received_windows` records that this Controller has a Window from a
//! Probe, even one with no Pairs in it. A Probe with no row for a Window is
//! Stale in it.
//!
//! A retried export stores the same Window again; the sorting key makes it
//! the same row, so every read uses `FINAL` and sees it once. `cursors`
//! holds this Controller's checkpoints of its in-memory cursor per Agent
//! (one database per Controller): normal collection advances the cursor in
//! memory and writes all dirty cursors in one batched INSERT periodically,
//! so a crash refetches from the last checkpoint and duplicate Windows are
//! replaced in place.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use pingmesh_export::{Family, PairWindow, Protocol, Window};
use serde::{Deserialize, Serialize};

use crate::config::ClickHouseConfig;
use crate::histogram_wire::{SparseDecoder, SparseHourRow, SparseMinuteRow};
use crate::query::{
    CancelReason, QueryBudget, QueryKind, QueryOrigin, QueryScope, StoreError, StoreErrorKind,
};
use crate::state::BaselineSpan;

#[derive(Clone)]
pub(crate) struct Store {
    http: reqwest::Client,
    url: String,
    database: String,
    user: Option<String>,
    password: Option<String>,
    config: ClickHouseConfig,
    kill: Arc<KillWorker>,
    /// Merged rolled-up hours, shared by every clone of this Store.
    pub(crate) hourly_merges: std::sync::Arc<crate::history::HourlyMerges>,
}

impl Store {
    pub(crate) fn config(&self) -> &ClickHouseConfig {
        &self.config
    }
}

/// One stored Pair Window, as read back for the Matrix.
#[derive(Deserialize, Debug)]
pub(crate) struct StoredPair {
    pub source: String,
    pub destination: String,
    pub sent: u32,
    pub answered: u32,
    pub histogram: Vec<u32>,
}

/// One Pair's histograms merged over a span of Windows.
#[derive(Deserialize, Debug)]
pub(crate) struct MergedPair {
    pub source: String,
    pub destination: String,
    pub histogram: Vec<u64>,
}

/// One Pair's one-way delay histograms merged over a span of Windows
/// (ticket 29). Only Pairs with at least one reading in the span exist.
#[derive(Deserialize, Debug)]
pub(crate) struct MergedOneWay {
    pub source: String,
    pub forward_histogram: Vec<u64>,
    pub reverse_histogram: Vec<u64>,
}

/// One Pair's answered Pings over a span of Windows.
///
/// A histogram's counts sum to the Window's `answered` (the contract's
/// invariant, checked on every Window stored), so this is what summing
/// [`MergedPair::histogram`] would give, read without the histogram.
#[derive(Deserialize, Debug)]
pub(crate) struct PairPings {
    pub source: String,
    pub destination: String,
    pub pings: u64,
}

/// One Pair's Ping counts summed over a span of Windows.
#[derive(Deserialize, Debug)]
pub(crate) struct LossSum {
    pub source: String,
    pub destination: String,
    #[serde(rename = "sent_sum")]
    pub sent: u64,
    #[serde(rename = "answered_sum")]
    pub answered: u64,
    /// Windows in the span that hold Pings for the Pair.
    pub windows: u64,
    /// Pings lost in the span's last Windows.
    #[serde(rename = "recent_lost_sum")]
    pub recent_lost: u64,
}

#[derive(Serialize)]
struct WindowRow<'a> {
    source: &'a str,
    destination: &'a str,
    family: Family,
    protocol: Protocol,
    window_start: i64,
    sent: u32,
    answered: u32,
    histogram: Vec<u32>,
    /// STAMP only: how many of the Window's Pings the far Probe is known
    /// to have reflected (ADR-0013).
    reflected: Option<u32>,
    /// STAMP only, and empty where there is no reading: the Forward and
    /// Reverse delay histograms, dense like `histogram` (ADR-0015).
    forward_histogram: Vec<u32>,
    reverse_histogram: Vec<u32>,
}

/// A direction's histogram as the `windows` row stores it: dense like the
/// round-trip one, or empty if the Agent sent no readings for it. Empty is
/// what keeps the other three protocols' rows as small as they were.
fn dense_or_empty(sparse: &[(u32, u32)]) -> Vec<u32> {
    if sparse.is_empty() {
        Vec::new()
    } else {
        pingmesh_export::dense_from_sparse(sparse)
    }
}

/// The column type of every `protocol` column, so that the tables that have
/// one stay in step. A protocol is only ever added at the end, with the next
/// number: ClickHouse can extend an Enum in place, even in the sorting key,
/// but never narrow it or renumber it.
macro_rules! protocol_enum {
    () => {
        "Enum8('tcp' = 1, 'icmp' = 2, 'payload' = 3, 'stamp' = 4)"
    };
}
pub(crate) use protocol_enum;

impl Store {
    /// Gives a table made by an earlier release the current `protocol`
    /// column type (the later protocols), so that rows naming one can be
    /// stored. Does nothing to a table that already has it.
    pub(crate) async fn extend_protocol_enum(&self, table: &str) -> anyhow::Result<()> {
        self.run_ddl(
            &format!(
                "ALTER TABLE {table} MODIFY COLUMN protocol {}",
                protocol_enum!()
            ),
            &[],
            None,
            true,
        )
        .await?;
        Ok(())
    }
}

impl Store {
    /// Brings a TTL-based table to its current time-partitioned schema,
    /// preserving every row. ClickHouse cannot change a partition key in
    /// place, so an old table is rebuilt once: a staging table with the
    /// current DDL is created, its rows are copied by column name in small
    /// blocks, `EXCHANGE TABLES` swaps it in atomically, and the old table is
    /// dropped. The old table is untouched until the swap, so a failed
    /// migration leaves the data in place and the next start retries from
    /// scratch (any leftover staging table is dropped first).
    ///
    /// Migration retry safety: the copy statement carries a deterministic
    /// query id derived from the current database and table. Before touching
    /// any staging table, startup checks `system.processes` for that exact
    /// id and database/user; while a previous copy is still active it waits
    /// boundedly within `clickhouse.migration_timeout_ms`, then fails clearly
    /// naming the table and safe query id without dropping staging or
    /// starting a second copy. Migrations are never KILLed: their server
    /// `max_execution_time` is `clickhouse.migration_timeout_ms` and a
    /// client disconnect does not cancel them.
    ///
    /// `ddl` is the table's full `CREATE TABLE IF NOT EXISTS <table> (...)`
    /// statement, with its current `PARTITION BY` and any table settings.
    pub(crate) async fn partition_by_time(
        &self,
        table: &str,
        ddl: &str,
        partition_key: &str,
    ) -> anyhow::Result<()> {
        let staging = format!("{table}__pingmesh_partitioned");
        let migration_id = migration_query_id(&self.database, table);
        self.wait_for_previous_migration(table, &migration_id)
            .await?;
        #[derive(Deserialize)]
        struct Table {
            name: String,
            partition_key: String,
        }
        let tables: Vec<Table> = self
            .select(
                "SELECT name, partition_key FROM system.tables
                 WHERE database = currentDatabase()
                   AND name IN ({table:String}, {staging:String})",
                &[("table", table.to_string()), ("staging", staging.clone())],
            )
            .await?;
        let Some(current) = tables.iter().find(|t| t.name == table) else {
            bail!("table {table} does not exist");
        };
        if current.partition_key == partition_key {
            // A crash after EXCHANGE TABLES but before dropping the old
            // table leaves a stale staging table; clear it.
            if tables.iter().any(|t| t.name == staging) {
                self.run_with(
                    QueryKind::Ddl,
                    QueryBudget::from_millis(self.config.ddl_timeout_ms),
                    &format!("DROP TABLE `{staging}`"),
                    &[],
                    None,
                    true,
                )
                .await?;
            }
            return Ok(());
        }
        // An old table with no PARTITION BY reports an empty partition_key;
        // any other key is rebuilt the same way. A leftover staging table
        // from a finished copy (no active copy for this table) is dropped
        // and recopied; the old table is preserved until EXCHANGE.
        self.run_with(
            QueryKind::Ddl,
            QueryBudget::from_millis(self.config.ddl_timeout_ms),
            &format!("DROP TABLE IF EXISTS `{staging}`"),
            &[],
            None,
            true,
        )
        .await?;
        let prefix = format!("CREATE TABLE IF NOT EXISTS {table}");
        let Some(rest) = ddl.strip_prefix(&prefix) else {
            bail!("schema DDL for {table} does not start with '{prefix}'");
        };
        self.run_with(
            QueryKind::Ddl,
            QueryBudget::from_millis(self.config.ddl_timeout_ms),
            &format!("CREATE TABLE IF NOT EXISTS `{staging}`{rest}"),
            &[],
            None,
            true,
        )
        .await?;
        #[derive(Deserialize)]
        struct Column {
            name: String,
        }
        let columns: Vec<Column> = self
            .select(
                "SELECT name FROM system.columns
                 WHERE database = currentDatabase() AND table = {table:String}
                 ORDER BY position",
                &[("table", staging.clone())],
            )
            .await?;
        anyhow::ensure!(
            !columns.is_empty(),
            "no columns found for staging table {staging}"
        );
        // Copy by name, not position: old tables may have columns appended
        // in a different order by their earlier ALTER migrations.
        let columns = columns
            .iter()
            .map(|c| format!("`{}`", c.name))
            .collect::<Vec<_>>()
            .join(", ");
        self.run_migration(
            &migration_id,
            &format!(
                "INSERT INTO `{staging}` ({columns}) SELECT {columns} FROM `{table}`
                 SETTINGS max_block_size = 4096, max_insert_block_size = 4096"
            ),
            &[],
            None,
            true,
        )
        .await?;
        self.run_with(
            QueryKind::Ddl,
            QueryBudget::from_millis(self.config.ddl_timeout_ms),
            &format!("EXCHANGE TABLES `{table}` AND `{staging}`"),
            &[],
            None,
            true,
        )
        .await?;
        self.run_with(
            QueryKind::Ddl,
            QueryBudget::from_millis(self.config.ddl_timeout_ms),
            &format!("DROP TABLE `{staging}`"),
            &[],
            None,
            true,
        )
        .await?;
        Ok(())
    }

    async fn wait_for_previous_migration(
        &self,
        table: &str,
        migration_id: &str,
    ) -> anyhow::Result<()> {
        #[derive(Deserialize)]
        struct Count {
            n: u64,
        }
        let timeout_ms = self.config.migration_timeout_ms;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let still_running = || {
            anyhow!(
                "table {table}: migration copy {migration_id} is still running after {timeout_ms} ms; refusing to drop staging or start a second copy"
            )
        };
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(still_running());
            }
            let budget = QueryBudget::from_deadline(deadline);
            if budget.check_deadline().is_err() {
                // The remaining migration budget is at/below the send
                // margin: wait out the finite budget without sending a
                // statement whose deadline would be clamped below the
                // server/client contract.
                tokio::time::sleep(remaining).await;
                return Err(still_running());
            }
            // Each polls read-only inside the remaining migration budget
            // (never the 120 s background read budget) and never arms a
            // cleanup KILL: a timeout fails startup safely, leaving the
            // previous copy and staging untouched.
            let rows: Vec<Count> = match self
                .select_migration_poll_with(
                    budget,
                    "SELECT count() AS n FROM system.processes
                     WHERE query_id = {id:String}
                       AND database = currentDatabase()
                       AND user = currentUser()",
                    &[("id", migration_id.to_string())],
                )
                .await
            {
                Ok(rows) => rows,
                Err(e) if e.kind() == StoreErrorKind::Timeout => {
                    return Err(still_running());
                }
                Err(e) => return Err(anyhow::Error::new(e)),
            };
            let active = rows.first().map_or(0, |r| r.n);
            if active == 0 {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(still_running());
            }
            // Poll read-only until the migration copy finishes or the
            // finite migration budget expires; never drop staging or KILL.
            tokio::time::sleep(remaining.min(Duration::from_millis(200))).await;
        }
    }
}

/// Deterministic migration copy query id: stable hash of the current
/// database, table and schema version, strict `[A-Za-z0-9_-]`, reused on
/// retry of the same table/schema version and distinct across databases.
pub fn migration_query_id(database: &str, table: &str) -> String {
    const SCHEMA_VERSION: &str = "partitioned-v1";
    let mut hash = 0xcbf29ce484222325u64;
    for b in database
        .bytes()
        .chain(std::iter::once(0))
        .chain(table.bytes())
        .chain(std::iter::once(0))
        .chain(SCHEMA_VERSION.bytes())
    {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let clean: String = table
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .take(32)
        .collect();
    format!("pm-mig-{hash:016x}-{clean}")
}

/// How many rows a read of a dense `histogram` column takes in one block.
///
/// ClickHouse materialises a whole block of a column at a time, in each
/// reading thread, and one row of `histogram` is [`pingmesh_export::BUCKETS`]
/// counts: with the default block (65,409 rows) one block of them is
/// `468 × 4 × 65,409` ≈ 117 MiB per thread, however few or many Pair
/// Windows the read covers in total. A Controller's ClickHouse does not
/// have that — it is given a fraction of a Controller VM — so it answers
/// `MEMORY_LIMIT_EXCEEDED` instead, and the wider the Mesh the more
/// threads it is spent in at once.
///
/// So every read of the histogram column caps the block at this many rows
/// (`468 × 4 × 512` ≈ 0.94 MiB a block), which makes the server's memory a
/// function of the block and not of the Pair Windows read. The block is an
/// execution knob: it changes no answer, only how much of one is held at
/// once. `tests/triage_day_cost.rs` measures what the day read spends.
pub(crate) const HISTOGRAM_BLOCK_ROWS: usize = 512;

/// Whether a dense-histogram read lets ClickHouse use its default reading
/// threads.
///
/// [`HISTOGRAM_BLOCK_ROWS`] bounds one block per thread, but reading threads
/// still multiply what a query holds at once for a wide scan or a `FINAL`
/// merge on ClickHouse 26.11. Wide/day reads (a whole Mesh's seven-day
/// Baseline bound and the narrowed 24h chunks) therefore use
/// [`ReadThreads::Single`]; the small interactive reads (a single Window's
/// Matrix, a Problem's 60-Window span, one Pair's history) keep ClickHouse's
/// default threads so they do not pay a latency penalty for a memory bound
/// they do not need. The single-window Matrix and per-Pair reads already
/// have only one block's worth of rows per Pair in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadThreads {
    /// Leave ClickHouse's `max_threads` at its default.
    Default,
    /// Read with `max_threads = 1` to bound the server's peak memory.
    Single,
}

impl ReadThreads {
    /// The comma-prefixed `SETTINGS` clause to append after the block-size
    /// setting; empty for the default threads.
    pub(crate) fn setting(self) -> &'static str {
        match self {
            ReadThreads::Default => "",
            ReadThreads::Single => ", max_threads = 1",
        }
    }
}

const WINDOWS_SQL: &str = concat!(
    "CREATE TABLE IF NOT EXISTS windows (
        source       LowCardinality(String),
        destination  LowCardinality(String),
        family       Enum8('ipv4' = 4, 'ipv6' = 6),
        protocol     ",
    protocol_enum!(),
    ",
        window_start DateTime('UTC'),
        sent         UInt32,
        answered     UInt32,
        histogram    Array(UInt32),
        reflected    Nullable(UInt32),
        forward_histogram Array(UInt32),
        reverse_histogram Array(UInt32),
        inserted_at  DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
    ) ENGINE = ReplacingMergeTree(inserted_at)
    PARTITION BY toYYYYMMDD(window_start)
    ORDER BY (family, protocol, source, destination, window_start)
    TTL window_start + INTERVAL 90 DAY
    SETTINGS ttl_only_drop_parts = 1"
);

const RECEIVED_WINDOWS_SQL: &str = "CREATE TABLE IF NOT EXISTS received_windows (
        source       LowCardinality(String),
        window_start DateTime('UTC'),
        inserted_at  DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
    ) ENGINE = ReplacingMergeTree(inserted_at)
    PARTITION BY toYYYYMM(window_start)
    ORDER BY (source, window_start)
    TTL window_start + INTERVAL 90 DAY";

const SCHEMA: &[&str] = &[
    WINDOWS_SQL,
    "CREATE TABLE IF NOT EXISTS cursors (
        metro      String,
        cursor     String,
        updated_at DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
    ) ENGINE = ReplacingMergeTree(updated_at)
    ORDER BY metro",
    RECEIVED_WINDOWS_SQL,
];

impl Store {
    /// A Store pointing at `url` for unit tests with a mock HTTP server.
    #[cfg(test)]
    pub(crate) fn for_test(url: &str, database: &str) -> Self {
        let config = ClickHouseConfig {
            url: url.to_string(),
            database: database.to_string(),
            user: None,
            password: None,
            connect_timeout_ms: 2_000,
            read_timeout_ms: 120_000,
            write_timeout_ms: 120_000,
            ddl_timeout_ms: 300_000,
            migration_timeout_ms: 21_600_000,
            slow_query_ms: 1_000,
            cancel_timeout_ms: 2_000,
        };
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let kill = KillWorker::start(&config, http.clone());
        Self {
            http,
            url: url.to_string(),
            database: database.to_string(),
            user: None,
            password: None,
            config,
            kill,
            hourly_merges: Default::default(),
        }
    }

    /// Connects and creates the database and tables if they are missing.
    pub async fn open(config: &ClickHouseConfig) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !config.database.is_empty()
                && config
                    .database
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_'),
            "ClickHouse database name must be letters, digits and _: {:?}",
            config.database
        );
        let http = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_millis(config.connect_timeout_ms))
            .build()?;
        let kill = KillWorker::start(config, http.clone());
        let store = Self {
            // ClickHouse is local or internal: never through an HTTP proxy.
            http,
            url: config.url.trim_end_matches('/').to_string(),
            database: config.database.clone(),
            user: config.user.clone(),
            password: config.password.clone(),
            config: config.clone(),
            kill,
            hourly_merges: Default::default(),
        };
        store
            .run_ddl(
                &format!("CREATE DATABASE IF NOT EXISTS {}", store.database),
                &[],
                None,
                false,
            )
            .await?;
        for ddl in SCHEMA {
            store.run_ddl(ddl, &[], None, true).await?;
        }
        store.extend_protocol_enum("windows").await?;
        // Tables made before the far Probe's reflected count existed get
        // the column; a Window stored before it keeps a NULL, which is
        // what "nothing is known about it" reads as.
        store
            .run_ddl(
                "ALTER TABLE windows ADD COLUMN IF NOT EXISTS reflected Nullable(UInt32)",
                &[],
                None,
                true,
            )
            .await?;
        // And the two one-way delay histograms. A Window stored before
        // them keeps an empty array, which reads as "no direction readings".
        for column in ["forward_histogram", "reverse_histogram"] {
            store
                .run_ddl(
                    &format!("ALTER TABLE windows ADD COLUMN IF NOT EXISTS {column} Array(UInt32)"),
                    &[],
                    None,
                    true,
                )
                .await?;
        }
        store
            .partition_by_time("windows", WINDOWS_SQL, "toYYYYMMDD(window_start)")
            .await?;
        store
            .partition_by_time(
                "received_windows",
                RECEIVED_WINDOWS_SQL,
                "toYYYYMM(window_start)",
            )
            .await?;
        Ok(store)
    }

    /// Stores the Windows. Storing a Window again replaces it, so retries
    /// never duplicate. The matching `received_windows` rows are written
    /// separately by [`Self::insert_received_windows`], in one batch for the
    /// whole collection round.
    pub async fn insert_windows(&self, windows: &[Window]) -> anyhow::Result<()> {
        let mut body = String::new();
        for w in windows {
            for p in &w.pairs {
                let PairWindow {
                    dst,
                    family,
                    protocol,
                    sent,
                    answered,
                    histogram,
                    reflected,
                    forward_histogram,
                    reverse_histogram,
                } = p;
                let row = WindowRow {
                    source: &w.metro,
                    destination: dst,
                    family: *family,
                    protocol: *protocol,
                    window_start: w.start,
                    sent: *sent,
                    answered: *answered,
                    histogram: pingmesh_export::dense_from_sparse(histogram),
                    reflected: *reflected,
                    forward_histogram: dense_or_empty(forward_histogram),
                    reverse_histogram: dense_or_empty(reverse_histogram),
                };
                body += &serde_json::to_string(&row)?;
                body.push('\n');
            }
        }
        if !body.is_empty() {
            self.run_write(
                "INSERT INTO windows (source, destination, family, protocol, window_start, sent, answered, histogram, reflected, forward_histogram, reverse_histogram) FORMAT JSONEachRow",
                &[],
                Some(body),
                true,
            )
            .await?;
        }
        Ok(())
    }

    /// Records that this Controller received each `(metro, window_start)`
    /// Window. The caller batches all Probes of a collection round into one
    /// statement, because these rows are one per Window and freshness only
    /// requires them to be present when the round finishes.
    pub async fn insert_received_windows(&self, receipts: &[(String, i64)]) -> anyhow::Result<()> {
        let mut body = String::new();
        for (metro, start) in receipts {
            body += &serde_json::json!({ "source": metro, "window_start": start }).to_string();
            body.push('\n');
        }
        if !body.is_empty() {
            self.run_write(
                "INSERT INTO received_windows (source, window_start) FORMAT JSONEachRow",
                &[],
                Some(body),
                true,
            )
            .await?;
        }
        Ok(())
    }

    /// The Probes this Controller has a Window from, for the Window at `start`.
    pub async fn sources_with_window(&self, start: i64) -> anyhow::Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Row {
            source: String,
        }
        let rows: Vec<Row> = self
            .select(
                "SELECT source FROM received_windows FINAL
                 WHERE window_start = toDateTime({start:Int64}, 'UTC')",
                &[("start", start.to_string())],
            )
            .await?;
        Ok(rows.into_iter().map(|r| r.source).collect())
    }

    /// The Window starts this Controller has received from `metro` from
    /// `from` through `to`, oldest first. Used for automatic Silence
    /// readiness (two complete Windows starting at/after the finish).
    pub async fn received_windows_between(
        &self,
        metro: &str,
        from: i64,
        to: i64,
    ) -> anyhow::Result<Vec<i64>> {
        #[derive(Deserialize)]
        struct Start {
            start: i64,
        }
        if to < from {
            return Ok(Vec::new());
        }
        let rows: Vec<Start> = self
            .select(
                "SELECT toInt64(toUnixTimestamp(window_start)) AS start
                 FROM received_windows FINAL
                 WHERE source = {source:String}
                   AND window_start >= toDateTime({from:Int64}, 'UTC')
                   AND window_start <= toDateTime({to:Int64}, 'UTC')
                 ORDER BY window_start
                 SETTINGS output_format_json_quote_64bit_integers = 0",
                &[
                    ("source", metro.to_string()),
                    ("from", from.to_string()),
                    ("to", to.to_string()),
                ],
            )
            .await?;
        Ok(rows.into_iter().map(|r| r.start).collect())
    }

    /// Writes a batch of cursor checkpoints, one row per Probe, in one
    /// INSERT. The caller supplies only the Probes changed since the last
    /// checkpoint.
    pub async fn insert_cursors(&self, cursors: &[(String, String)]) -> anyhow::Result<()> {
        let mut body = String::new();
        for (metro, cursor) in cursors {
            body += &serde_json::json!({ "metro": metro, "cursor": cursor }).to_string();
            body.push('\n');
        }
        if !body.is_empty() {
            self.run_write(
                "INSERT INTO cursors (metro, cursor) FORMAT JSONEachRow",
                &[],
                Some(body),
                true,
            )
            .await?;
        }
        Ok(())
    }

    /// Every stored Pair for one Mesh and protocol in the Window at `start`.
    pub async fn pairs_in_window(
        &self,
        family: Family,
        protocol: Protocol,
        start: i64,
    ) -> anyhow::Result<Vec<StoredPair>> {
        self.select(
            &format!(
                "SELECT source, destination, sent, answered, histogram FROM windows FINAL
                 WHERE family = {{family:String}} AND protocol = {{protocol:String}}
                   AND window_start = toDateTime({{start:Int64}}, 'UTC')
                 SETTINGS max_block_size = {HISTOGRAM_BLOCK_ROWS}"
            ),
            &[
                ("family", enum_name(&family)?),
                ("protocol", enum_name(&protocol)?),
                ("start", start.to_string()),
            ],
        )
        .await
    }

    /// Each Pair's sent and answered counts of one Mesh and protocol, summed
    /// over the Windows starting from `first` to `last` (both included).
    pub async fn loss_sums(
        &self,
        family: Family,
        protocol: Protocol,
        first: i64,
        last: i64,
        recent_first: i64,
    ) -> anyhow::Result<Vec<LossSum>> {
        self.select(
            "SELECT source, destination, sum(sent) AS sent_sum, sum(answered) AS answered_sum,
                    count() AS windows,
                    sumIf(sent - answered, window_start >= toDateTime({recent_first:Int64}, 'UTC')) AS recent_lost_sum
             FROM windows FINAL
             WHERE family = {family:String} AND protocol = {protocol:String}
               AND window_start >= toDateTime({first:Int64}, 'UTC')
               AND window_start <= toDateTime({last:Int64}, 'UTC')
               AND sent > 0
             GROUP BY source, destination
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[
                ("family", enum_name(&family)?),
                ("protocol", enum_name(&protocol)?),
                ("first", first.to_string()),
                ("last", last.to_string()),
                ("recent_first", recent_first.to_string()),
            ],
        )
        .await
    }

    /// Raw per-Window loss counts for every Pair touching one of `metros`
    /// in `first..=last`, so the caller can apply per-Metro release
    /// boundaries to the trailing loss span.
    pub(crate) async fn loss_rows_for_metros(
        &self,
        family: Family,
        protocol: Protocol,
        first: i64,
        last: i64,
        metros: &[String],
    ) -> anyhow::Result<Vec<LossWindowRow>> {
        if metros.is_empty() {
            return Ok(Vec::new());
        }
        let metros = format!(
            "[{}]",
            metros
                .iter()
                .map(|m| format!("'{}'", m.replace('\\', "\\\\").replace('\'', "\\'")))
                .collect::<Vec<_>>()
                .join(",")
        );
        self.select(
            "SELECT source, destination,
                    toInt64(toUnixTimestamp(window_start)) AS start,
                    sent, answered
             FROM windows FINAL
             WHERE family = {family:String} AND protocol = {protocol:String}
               AND window_start >= toDateTime({first:Int64}, 'UTC')
               AND window_start <= toDateTime({last:Int64}, 'UTC')
               AND sent > 0
               AND (has({metros:Array(String)}, source)
                    OR has({metros:Array(String)}, destination))
             ORDER BY source, destination, start
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[
                ("family", enum_name(&family)?),
                ("protocol", enum_name(&protocol)?),
                ("first", first.to_string()),
                ("last", last.to_string()),
                ("metros", metros),
            ],
        )
        .await
    }

    /// Raw per-Window counts across TCP/STAMP and both Meshes for every path
    /// touching one of `metros`, for bounded pooled incident loss.
    pub(crate) async fn pooled_loss_rows_for_metros(
        &self,
        protocols: &[Protocol],
        first: i64,
        last: i64,
        metros: &[String],
    ) -> anyhow::Result<Vec<PooledWindowRow>> {
        let mut names = Vec::new();
        for p in protocols {
            names.push(format!("'{}'", enum_name(p)?));
        }
        if names.is_empty() || metros.is_empty() {
            return Ok(Vec::new());
        }
        let metros = format!(
            "[{}]",
            metros
                .iter()
                .map(|m| format!("'{}'", m.replace('\\', "\\\\").replace('\'', "\\'")))
                .collect::<Vec<_>>()
                .join(",")
        );
        self.select(
            &format!(
                "SELECT source, destination,
                        toString(family) AS family, toString(protocol) AS protocol,
                        toInt64(toUnixTimestamp(window_start)) AS start,
                        sent, answered
                 FROM windows FINAL
                 WHERE family IN ('ipv4', 'ipv6') AND protocol IN ({names})
                   AND window_start >= toDateTime({{first:Int64}}, 'UTC')
                   AND window_start <= toDateTime({{last:Int64}}, 'UTC')
                   AND sent > 0
                   AND (has({{metros:Array(String)}}, source)
                        OR has({{metros:Array(String)}}, destination))
                 ORDER BY source, destination, start
                 SETTINGS output_format_json_quote_64bit_integers = 0",
                names = names.join(", "),
            ),
            &[
                ("first", first.to_string()),
                ("last", last.to_string()),
                ("metros", metros),
            ],
        )
        .await
    }

    /// Each unordered path that lost more than `loss_pct` percent of its
    /// Pings over the Windows from `first` to `last`, its `protocols`, both
    /// Meshes and both directions added together, and is still losing them in
    /// the last one. At least `min_sent` Pings are needed to say so.
    pub(crate) async fn pooled_loss(
        &self,
        protocols: &[Protocol],
        first: i64,
        last: i64,
        loss_pct: f64,
        min_sent: u32,
    ) -> anyhow::Result<Vec<PooledLoss>> {
        let mut names = Vec::new();
        for p in protocols {
            names.push(format!("'{}'", enum_name(p)?));
        }
        if names.is_empty() {
            return Ok(Vec::new());
        }
        self.select(
            &format!(
                "SELECT least(source, destination) AS a, greatest(source, destination) AS b,
                        sum(sent) AS sent_sum, sum(sent - least(answered, sent)) AS lost_sum,
                        arraySort(groupUniqArrayIf(toString(family), answered < sent)) AS families,
                        arraySort(groupUniqArrayIf(toString(protocol), answered < sent)) AS protocols,
                        arraySort(groupUniqArrayIf(concat(source, '>', destination), answered < sent)) AS directions
                 FROM windows FINAL
                 WHERE family IN ('ipv4', 'ipv6') AND protocol IN ({names})
                   AND window_start >= toDateTime({{first:Int64}}, 'UTC')
                   AND window_start <= toDateTime({{last:Int64}}, 'UTC')
                   AND sent > 0
                 GROUP BY a, b
                 HAVING sent_sum >= {{min_sent:UInt32}}
                    AND lost_sum * 100 > {{loss_pct:Float64}} * sent_sum
                    AND maxIf(window_start, answered < sent) = toDateTime({{last:Int64}}, 'UTC')
                 ORDER BY a, b
                 SETTINGS output_format_json_quote_64bit_integers = 0",
                names = names.join(", "),
            ),
            &[
                ("first", first.to_string()),
                ("last", last.to_string()),
                ("min_sent", min_sent.to_string()),
                ("loss_pct", loss_pct.to_string()),
            ],
        )
        .await
    }

    /// Each Pair's histograms of one Mesh and protocol, merged (summed
    /// bucket by bucket) over the Windows starting in `span`. Pairs with no
    /// answered Pings in it are left out.
    pub async fn merged_histograms(
        &self,
        family: Family,
        protocol: Protocol,
        span: &BaselineSpan,
        only: Option<&[crate::timeline::PairId]>,
        threads: ReadThreads,
    ) -> anyhow::Result<Vec<MergedPair>> {
        let (clause, tuples) = crate::history::pair_filter(only);
        self.select(
            &format!(
                "SELECT source, destination, sumForEach(histogram) AS histogram FROM windows FINAL
                 WHERE family = {{family:String}} AND protocol = {{protocol:String}}
                   AND window_start >= toDateTime({{from:Int64}}, 'UTC')
                   AND window_start < toDateTime({{to:Int64}}, 'UTC')
                   AND answered > 0 {clause}
                 GROUP BY source, destination
                 SETTINGS output_format_json_quote_64bit_integers = 0,
                          max_block_size = {HISTOGRAM_BLOCK_ROWS}{threads}",
                threads = threads.setting(),
            ),
            &[
                ("family", enum_name(&family)?),
                ("protocol", enum_name(&protocol)?),
                ("from", span.0.start.to_string()),
                ("to", span.0.end.to_string()),
                ("only", tuples),
            ],
        )
        .await
    }

    /// Each Pair's answered Pings of one Mesh and protocol over the Windows
    /// starting in `span`: [`Self::merged_histograms`]'s rows, counted
    /// rather than merged, and so without reading the histogram column.
    pub async fn ping_counts(
        &self,
        family: Family,
        protocol: Protocol,
        span: &BaselineSpan,
    ) -> anyhow::Result<Vec<PairPings>> {
        self.select(
            "SELECT source, destination, sum(answered) AS pings FROM windows FINAL
             WHERE family = {family:String} AND protocol = {protocol:String}
               AND window_start >= toDateTime({from:Int64}, 'UTC')
               AND window_start < toDateTime({to:Int64}, 'UTC')
               AND answered > 0
             GROUP BY source, destination
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[
                ("family", enum_name(&family)?),
                ("protocol", enum_name(&protocol)?),
                ("from", span.0.start.to_string()),
                ("to", span.0.end.to_string()),
            ],
        )
        .await
    }

    /// Each Pair's one-way delay histograms of one Mesh and protocol,
    /// merged over the Windows starting in `span`, from the one-minute
    /// Windows alone. [`crate::history::merged_one_way`] reads whole hours
    /// from the rollups instead.
    pub async fn merged_one_way(
        &self,
        family: Family,
        protocol: Protocol,
        span: &BaselineSpan,
        only: Option<&[crate::timeline::PairId]>,
    ) -> anyhow::Result<Vec<MergedOneWay>> {
        let (clause, tuples) = crate::history::pair_filter(only);
        self.select(
            &format!(
                "SELECT source, destination,
                        sumForEach(forward_histogram) AS forward_histogram,
                        sumForEach(reverse_histogram) AS reverse_histogram FROM (
                     SELECT source, destination, forward_histogram, reverse_histogram
                     FROM windows FINAL
                     WHERE family = {{family:String}} AND protocol = {{protocol:String}}
                       AND window_start >= toDateTime({{from:Int64}}, 'UTC')
                       AND window_start < toDateTime({{to:Int64}}, 'UTC')
                       AND length(forward_histogram) > 0 {clause}
                 )
                 GROUP BY source, destination
                 SETTINGS output_format_json_quote_64bit_integers = 0,
                          max_block_size = {HISTOGRAM_BLOCK_ROWS}"
            ),
            &[
                ("family", enum_name(&family)?),
                ("protocol", enum_name(&protocol)?),
                ("from", span.0.start.to_string()),
                ("to", span.0.end.to_string()),
                ("only", tuples),
            ],
        )
        .await
    }

    pub(crate) async fn select<T: for<'de> Deserialize<'de>>(
        &self,
        sql: &str,
        params: &[(&str, String)],
    ) -> anyhow::Result<Vec<T>> {
        self.select_kind(QueryKind::Read, sql, params)
            .await
            .map_err(Into::into)
    }

    /// Reads `sql` as JSONEachRow with an explicit kind and budget.
    pub(crate) async fn select_with<T: for<'de> Deserialize<'de>>(
        &self,
        kind: QueryKind,
        budget: QueryBudget,
        sql: &str,
        params: &[(&str, String)],
    ) -> Result<Vec<T>, StoreError> {
        let out = self
            .execute_text(
                kind,
                budget,
                None,
                &format!("{sql} FORMAT JSONEachRow"),
                params,
                None,
                true,
            )
            .await?;
        parse_json_each_row(&out)
    }

    /// Read-only `system.processes` poll for a previous migration copy.
    /// It uses the explicit remaining migration budget and never arms a
    /// cleanup KILL, so a held or slow poll fails startup safely instead
    /// of touching the copy or its staging table.
    async fn select_migration_poll_with<T: for<'de> Deserialize<'de>>(
        &self,
        budget: QueryBudget,
        sql: &str,
        params: &[(&str, String)],
    ) -> Result<Vec<T>, StoreError> {
        let out = self
            .execute_text_inner(
                QueryKind::Read,
                budget,
                None,
                &format!("{sql} FORMAT JSONEachRow"),
                params,
                None,
                true,
                false,
            )
            .await?;
        parse_json_each_row(&out)
    }

    pub(crate) async fn select_kind<T: for<'de> Deserialize<'de>>(
        &self,
        kind: QueryKind,
        sql: &str,
        params: &[(&str, String)],
    ) -> Result<Vec<T>, StoreError> {
        let budget = crate::query::resolve_statement_budget(self, kind)?;
        self.select_with(kind, budget, sql, params).await
    }

    /// Reads `sql` with ClickHouse's `RowBinary` format, decoding sparse
    /// rolled-up hourly rows (`source, destination, start, windows, sent,
    /// answered, rolled_us, hist_len, nonzero`).
    pub(crate) async fn select_sparse_hour_rows(
        &self,
        sql: &str,
        params: &[(&str, String)],
    ) -> Result<Vec<SparseHourRow>, StoreError> {
        let budget = crate::query::resolve_statement_budget(self, QueryKind::Read)?;
        self.select_sparse_rows_with::<crate::histogram_wire::SparseHourDecoder>(
            QueryKind::Read,
            budget,
            sql,
            params,
        )
        .await
    }

    /// Reads `sql` with ClickHouse's `RowBinary` format, decoding sparse
    /// minute rows (`source, destination, start, sent, answered, hist_len,
    /// nonzero`).
    pub(crate) async fn select_sparse_minute_rows(
        &self,
        sql: &str,
        params: &[(&str, String)],
    ) -> Result<Vec<SparseMinuteRow>, StoreError> {
        let budget = crate::query::resolve_statement_budget(self, QueryKind::Read)?;
        self.select_sparse_rows_with::<crate::histogram_wire::SparseMinuteDecoder>(
            QueryKind::Read,
            budget,
            sql,
            params,
        )
        .await
    }

    async fn select_sparse_rows_with<D: SparseDecoder>(
        &self,
        kind: QueryKind,
        budget: QueryBudget,
        sql: &str,
        params: &[(&str, String)],
    ) -> Result<Vec<D::Row>, StoreError> {
        let sql = format!("{sql} FORMAT RowBinary");
        let scope = QueryScope::current().unwrap_or_else(crate::query::fallback_scope);
        let budget_ms = budget.remaining_ms();
        let prepared = self.prepare_request(
            &scope, kind, budget, None, &sql, params, None, true, true,
        )?;
        let PreparedRequest {
            req,
            guard,
            query_id,
            ..
        } = prepared;
        let started = Instant::now();
        let fut = async {
            let _db = crate::timing::begin_db();
            let mut resp = req.send().await.map_err(reqwest_error)?;
            let status = resp.status().as_u16();
            let header_code = exception_code_from_headers(resp.headers());
            if !resp.status().is_success() || status == 202 {
                let bytes = bounded_body(resp, 8192).await?;
                let code = header_code.or(find_code(&bytes));
                return Err(StoreError::from_http_status(status, code));
            }
            if let Some(code) = header_code {
                return Err(StoreError::from_clickhouse_code(code));
            }
            let _decode = crate::triage_profile::ScopedStage::new("chunks.transfer_decode");
            let mut scanner = StreamExceptionScanner::default();
            let mut decoder = D::default();
            let mut rows: Vec<D::Row> = Vec::new();
            while let Some(chunk) = resp.chunk().await.map_err(reqwest_error)? {
                match scanner.push(&chunk)? {
                    StreamScan::Exception(code) => {
                        return Err(StoreError::from_clickhouse_code(code));
                    }
                    StreamScan::Data(data) => {
                        if !data.is_empty() {
                            if let Err(err) = decoder.push(&data, &mut rows) {
                                return Err(classify_decode_error(err, decoder.pending()));
                            }
                        }
                    }
                }
            }
            match scanner.finish()? {
                StreamScan::Exception(code) => {
                    return Err(StoreError::from_clickhouse_code(code));
                }
                StreamScan::Data(data) => {
                    if !data.is_empty() {
                        if let Err(err) = decoder.push(&data, &mut rows) {
                            return Err(classify_decode_error(err, decoder.pending()));
                        }
                    }
                }
            }
            if let Err(err) = decoder.finish() {
                return Err(classify_decode_error(err, decoder.pending()));
            }
            Ok(rows)
        };
        tokio::pin!(fut);
        let result = if kind == QueryKind::Read {
            tokio::select! {
                biased;
                res = &mut fut => res,
                reason = scope.cancelled() => Err(cancel_to_store_error(reason)),
            }
        } else {
            fut.await
        };
        let elapsed = started.elapsed();
        match result {
            Ok(rows) => {
                finish_success(
                    guard,
                    &scope,
                    kind,
                    &query_id,
                    elapsed,
                    budget_ms,
                    self.config.slow_query_ms,
                );
                Ok(rows)
            }
            Err(e) => {
                let e = e.with_query_id(&query_id);
                log_query_error(&scope, kind, &query_id, elapsed, Some(budget_ms), &e);
                drop(guard);
                Err(e)
            }
        }
    }

    /// Explicit read entry point: a SELECT/text statement with the read
    /// budget category (interactive scope deadline when present, else
    /// `clickhouse.read_timeout_ms`).
    #[allow(dead_code)]
    pub(crate) async fn run_read(
        &self,
        sql: &str,
        params: &[(&str, String)],
        body: Option<String>,
        in_database: bool,
    ) -> anyhow::Result<String> {
        let budget = crate::query::resolve_statement_budget(self, QueryKind::Read)?;
        self.run_with(QueryKind::Read, budget, sql, params, body, in_database)
            .await
            .map_err(Into::into)
    }

    /// Explicit ordinary-write entry point (INSERT, including
    /// INSERT...SELECT rollups): `clickhouse.write_timeout_ms`, never KILLed.
    pub(crate) async fn run_write(
        &self,
        sql: &str,
        params: &[(&str, String)],
        body: Option<String>,
        in_database: bool,
    ) -> anyhow::Result<String> {
        let budget = QueryBudget::from_millis(self.config.write_timeout_ms);
        self.run_with(QueryKind::Write, budget, sql, params, body, in_database)
            .await
            .map_err(Into::into)
    }

    /// Explicit DDL entry point: `clickhouse.ddl_timeout_ms`, never KILLed.
    pub(crate) async fn run_ddl(
        &self,
        sql: &str,
        params: &[(&str, String)],
        body: Option<String>,
        in_database: bool,
    ) -> anyhow::Result<String> {
        let budget = QueryBudget::from_millis(self.config.ddl_timeout_ms);
        self.run_with(QueryKind::Ddl, budget, sql, params, body, in_database)
            .await
            .map_err(Into::into)
    }

    /// Explicit partition-copy migration entry point: the deterministic
    /// query id and finite `clickhouse.migration_timeout_ms`, never KILLed.
    #[allow(dead_code)]
    pub(crate) async fn run_migration(
        &self,
        query_id: &str,
        sql: &str,
        params: &[(&str, String)],
        body: Option<String>,
        in_database: bool,
    ) -> anyhow::Result<String> {
        let budget = QueryBudget::from_millis(self.config.migration_timeout_ms);
        self.run_with_id(
            QueryKind::Migration,
            budget,
            query_id,
            sql,
            params,
            body,
            in_database,
        )
        .await
        .map_err(Into::into)
    }

    /// Explicit KILL cleanup entry point: enqueue one bounded, exact-ID
    /// read-only KILL batch. Never called for writes, DDL or migrations.
    #[allow(dead_code)]
    pub(crate) fn kill(
        &self,
        request_id: String,
        origin: QueryOrigin,
        route: String,
        operation: &'static str,
        params: Vec<(String, String)>,
        query_ids: Vec<String>,
    ) {
        self.kill.enqueue(KillTask {
            request_id,
            origin,
            route,
            operation,
            params,
            query_ids,
        });
    }

    pub(crate) async fn run_with(
        &self,
        kind: QueryKind,
        budget: QueryBudget,
        sql: &str,
        params: &[(&str, String)],
        body: Option<String>,
        in_database: bool,
    ) -> Result<String, StoreError> {
        self.execute_text(kind, budget, None, sql, params, body, in_database)
            .await
    }

    pub(crate) async fn run_with_id(
        &self,
        kind: QueryKind,
        budget: QueryBudget,
        query_id: &str,
        sql: &str,
        params: &[(&str, String)],
        body: Option<String>,
        in_database: bool,
    ) -> Result<String, StoreError> {
        self.execute_text(kind, budget, Some(query_id), sql, params, body, in_database)
            .await
    }

    async fn execute_text(
        &self,
        kind: QueryKind,
        budget: QueryBudget,
        explicit_id: Option<&str>,
        sql: &str,
        params: &[(&str, String)],
        body: Option<String>,
        in_database: bool,
    ) -> Result<String, StoreError> {
        self.execute_text_inner(
            kind,
            budget,
            explicit_id,
            sql,
            params,
            body,
            in_database,
            true,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_text_inner(
        &self,
        kind: QueryKind,
        budget: QueryBudget,
        explicit_id: Option<&str>,
        sql: &str,
        params: &[(&str, String)],
        body: Option<String>,
        in_database: bool,
        arm_kill: bool,
    ) -> Result<String, StoreError> {
        let scope = QueryScope::current().unwrap_or_else(crate::query::fallback_scope);
        let budget_ms = budget.remaining_ms();
        let prepared = self.prepare_request(
            &scope,
            kind,
            budget,
            explicit_id,
            sql,
            params,
            body,
            in_database,
            arm_kill,
        )?;
        let PreparedRequest {
            req,
            guard,
            query_id,
            ..
        } = prepared;
        let started = Instant::now();
        let fut = async {
            let _db = crate::timing::begin_db();
            let mut resp = req.send().await.map_err(reqwest_error)?;
            let status = resp.status().as_u16();
            let header_code = exception_code_from_headers(resp.headers());
            if !resp.status().is_success() || status == 202 {
                let bytes = bounded_body(resp, 8192).await?;
                let code = header_code.or(find_code(&bytes));
                return Err(StoreError::from_http_status(status, code));
            }
            if let Some(code) = header_code {
                return Err(StoreError::from_clickhouse_code(code));
            }
            let mut scanner = StreamExceptionScanner::default();
            let mut raw: Vec<u8> = Vec::new();
            while let Some(chunk) = resp.chunk().await.map_err(reqwest_error)? {
                match scanner.push(&chunk)? {
                    StreamScan::Exception(code) => {
                        return Err(StoreError::from_clickhouse_code(code));
                    }
                    StreamScan::Data(data) => raw.extend_from_slice(&data),
                }
            }
            match scanner.finish()? {
                StreamScan::Exception(code) => {
                    return Err(StoreError::from_clickhouse_code(code));
                }
                StreamScan::Data(data) => raw.extend_from_slice(&data),
            }
            Ok(String::from_utf8_lossy(&raw).into_owned())
        };
        tokio::pin!(fut);
        let result = if kind == QueryKind::Read {
            tokio::select! {
                biased;
                res = &mut fut => res,
                reason = scope.cancelled() => Err(cancel_to_store_error(reason)),
            }
        } else {
            fut.await
        };
        let elapsed = started.elapsed();
        match result {
            Ok(text) => {
                finish_success(
                    guard,
                    &scope,
                    kind,
                    &query_id,
                    elapsed,
                    budget_ms,
                    self.config.slow_query_ms,
                );
                Ok(text)
            }
            Err(e) => {
                let e = e.with_query_id(&query_id);
                log_query_error(&scope, kind, &query_id, elapsed, Some(budget_ms), &e);
                drop(guard);
                Err(e)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_request(
        &self,
        scope: &QueryScope,
        kind: QueryKind,
        budget: QueryBudget,
        explicit_id: Option<&str>,
        sql: &str,
        params: &[(&str, String)],
        body: Option<String>,
        in_database: bool,
        arm_kill: bool,
    ) -> Result<PreparedRequest, StoreError> {
        if scope.is_cancelled() && kind == QueryKind::Read {
            return Err(cancel_to_store_error(
                scope.cancel_reason().unwrap_or(CancelReason::Cancelled),
            ));
        }
        budget.check_deadline()?;
        let query_id = match explicit_id {
            Some(id) => {
                if !crate::query::is_strict_id(id) {
                    return Err(StoreError::bad_request());
                }
                id.to_string()
            }
            None => scope.next_query_id(),
        };
        let sql = scrub_deadline_overrides(sql);
        let mut query: Vec<(String, String)> = params
            .iter()
            .map(|(k, v)| (format!("param_{k}"), v.clone()))
            .collect();
        if in_database {
            query.push(("database".into(), self.database.clone()));
        }
        query.push(("query_id".into(), query_id.clone()));
        query.push((
            "max_execution_time".into(),
            budget.max_execution_time_setting(),
        ));
        query.push(("timeout_overflow_mode".into(), "throw".into()));
        if kind == QueryKind::Read {
            query.push(("readonly".into(), "2".into()));
            query.push((
                "cancel_http_readonly_queries_on_client_close".into(),
                "1".into(),
            ));
        }
        let body = match body {
            Some(data) => {
                query.push(("query".into(), sql.to_string()));
                data
            }
            None => sql.to_string(),
        };
        let remaining = budget.remaining();
        if remaining.is_zero() {
            return Err(StoreError::timeout());
        }
        // reqwest's total timeout includes connecting and the whole body, so
        // the connect phase is inside the remaining budget (never T + connect).
        let mut req = self
            .http
            .post(&self.url)
            .query(&query)
            .body(body)
            .timeout(remaining);
        if let Some(user) = &self.user {
            req = req.header("X-ClickHouse-User", user);
        }
        if let Some(password) = &self.password {
            req = req.header("X-ClickHouse-Key", password);
        }
        let guard = QueryGuard::new(scope, &self.kill, kind, &query_id, arm_kill);
        Ok(PreparedRequest {
            req,
            guard,
            query_id,
        })
    }
}

struct PreparedRequest {
    req: reqwest::RequestBuilder,
    guard: QueryGuard,
    query_id: String,
}

fn parse_json_each_row<T: for<'de> Deserialize<'de>>(out: &str) -> Result<Vec<T>, StoreError> {
    out.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).map_err(|_| StoreError::protocol()))
        .collect()
}

fn cancel_to_store_error(reason: CancelReason) -> StoreError {
    match reason {
        CancelReason::Deadline => StoreError::timeout(),
        CancelReason::Cancelled => StoreError::cancelled(),
    }
}

fn reqwest_error(e: reqwest::Error) -> StoreError {
    reqwest_send_error(e)
}

fn reqwest_send_error(e: reqwest::Error) -> StoreError {
    if e.is_timeout() {
        StoreError::timeout()
    } else {
        StoreError::unavailable(None)
    }
}

fn classify_decode_error(_err: anyhow::Error, bytes: &[u8]) -> StoreError {
    if let Some(code) = find_stream_exception_code(bytes) {
        StoreError::from_clickhouse_code(code)
    } else {
        StoreError::protocol()
    }
}

fn exception_code_from_headers(headers: &reqwest::header::HeaderMap) -> Option<u16> {
    headers
        .get("x-clickhouse-exception-code")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u16>().ok())
}

fn find_code(bytes: &[u8]) -> Option<u16> {
    let needle = b"Code: ";
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let mut j = i + needle.len();
            let mut value: u32 = 0;
            let mut digits = 0;
            while j < bytes.len() && bytes[j].is_ascii_digit() && digits < 6 {
                value = value * 10 + u32::from(bytes[j] - b'0');
                j += 1;
                digits += 1;
            }
            // A complete code is delimited by a non-digit byte (for
            // example `Code: 159. DB::Exception`). If the buffer ends in
            // the middle of the digits, wait for more bytes rather than
            // classifying a truncated prefix such as 15 instead of 159.
            if digits > 0 && j < bytes.len() && !bytes[j].is_ascii_digit() {
                return u16::try_from(value).ok();
            }
        }
        i += 1;
    }
    None
}

/// Detects a ClickHouse exception trailer inside an HTTP 200 streaming body
/// (`__exception__` marker or a `Code: N ... DB::Exception` suffix) and
/// extracts its complete exception code before RowBinary decoding can
/// mistake the text for rows. Returns `None` for ordinary data chunks,
/// incomplete markers/codes, or arbitrary data.
fn find_stream_exception_code(bytes: &[u8]) -> Option<u16> {
    let marker = b"__exception__";
    if let Some(pos) = find_subslice(bytes, marker) {
        return find_code(&bytes[pos..]);
    }
    if find_subslice(bytes, b"DB::Exception").is_some() {
        return find_code(bytes);
    }
    None
}

/// How many trailing bytes of a normal streaming response are held back
/// until the next chunk: enough to reassemble a split `__exception__` /
/// `DB::Exception` marker or a `Code: N. DB::Exception` trailer that starts
/// near the end of a chunk, so trailer text never reaches the RowBinary
/// decoder.
const EXCEPTION_LOOKBEHIND_BYTES: usize = 128;
/// Upper bound on buffered bytes once an exception trailer has started but
/// its complete delimited code has not arrived; a malformed/truncated
/// trailer beyond this becomes a safe protocol error instead of buffering
/// without bound.
const MAX_EXCEPTION_TRAILER_BYTES: usize = 64 * 1024;

enum StreamScan {
    Data(Vec<u8>),
    Exception(u16),
}

/// Bounded rolling scanner for a ClickHouse HTTP-200 exception trailer
/// across arbitrary HTTP chunk boundaries. It holds back a small tail of
/// each chunk until the next chunk arrives (or EOF), detects a complete
/// `__exception__` / `DB::Exception` trailer with a complete delimited
/// `Code: N`, and only releases bytes that cannot be part of such a
/// trailer to the streaming decoders. The same scanner is used for dense
/// RowBinary, sparse RowBinary and text reads.
#[derive(Default)]
struct StreamExceptionScanner {
    pending: Vec<u8>,
}

impl StreamExceptionScanner {
    fn push(&mut self, chunk: &[u8]) -> Result<StreamScan, StoreError> {
        self.pending.extend_from_slice(chunk);
        if let Some(code) = find_stream_exception_code(&self.pending) {
            self.pending.clear();
            return Ok(StreamScan::Exception(code));
        }
        if find_subslice(&self.pending, b"__exception__").is_some()
            || find_subslice(&self.pending, b"DB::Exception").is_some()
        {
            if self.pending.len() > MAX_EXCEPTION_TRAILER_BYTES {
                self.pending.clear();
                return Err(StoreError::protocol());
            }
            return Ok(StreamScan::Data(Vec::new()));
        }
        let release = self
            .pending
            .len()
            .saturating_sub(EXCEPTION_LOOKBEHIND_BYTES);
        let data = self.pending.drain(..release).collect();
        Ok(StreamScan::Data(data))
    }

    fn finish(&mut self) -> Result<StreamScan, StoreError> {
        if let Some(code) = find_stream_exception_code(&self.pending) {
            self.pending.clear();
            return Ok(StreamScan::Exception(code));
        }
        let data = std::mem::take(&mut self.pending);
        Ok(StreamScan::Data(data))
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

async fn bounded_body(mut resp: reqwest::Response, limit: usize) -> Result<Vec<u8>, StoreError> {
    let mut out = Vec::new();
    while out.len() < limit {
        let chunk = resp.chunk().await.map_err(reqwest_send_error)?;
        let Some(chunk) = chunk else { break };
        let take = (limit - out.len()).min(chunk.len());
        out.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            break;
        }
    }
    Ok(out)
}

fn finish_success(
    guard: QueryGuard,
    scope: &QueryScope,
    kind: QueryKind,
    query_id: &str,
    elapsed: Duration,
    budget_ms: u64,
    slow_query_ms: u64,
) {
    guard.disarm();
    let elapsed_ms = elapsed.as_secs_f64() * 1000.0;
    if elapsed_ms >= slow_query_ms as f64 {
        crate::query_log::query_event(
            "query_slow",
            scope.request_id(),
            scope.origin(),
            kind,
            scope.route(),
            scope.operation(),
            crate::query::current_stage().unwrap_or_else(|| scope.operation()),
            scope.params(),
            query_id,
            "ok",
            elapsed_ms,
            Some(budget_ms),
            Some(200),
            None,
        );
    }
}

fn log_query_error(
    scope: &QueryScope,
    kind: QueryKind,
    query_id: &str,
    elapsed: Duration,
    budget_ms: Option<u64>,
    e: &StoreError,
) {
    let event = if e.is_timeout() {
        "query_timeout"
    } else if e.is_cancelled() {
        "query_cancel"
    } else {
        "query_error"
    };
    crate::query_log::query_event(
        event,
        scope.request_id(),
        scope.origin(),
        kind,
        scope.route(),
        scope.operation(),
        crate::query::current_stage().unwrap_or_else(|| scope.operation()),
        scope.params(),
        query_id,
        e.kind().as_str(),
        elapsed.as_secs_f64() * 1000.0,
        budget_ms,
        e.http_status(),
        e.code(),
    );
}

/// Removes any `max_execution_time` / `timeout_overflow_mode` assignment
/// from SQL outside quoted strings, so a query's own SETTINGS clause cannot
/// override the URL deadline/enforcement (verified on ClickHouse 26.11:
/// SQL SETTINGS otherwise wins over URL settings). Our own SQL never sets
/// them; this guards future/tuning queries and the lifecycle test.
pub(crate) fn scrub_deadline_overrides(sql: &str) -> String {
    const KEYS: [&str; 2] = ["max_execution_time", "timeout_overflow_mode"];
    let bytes = sql.as_bytes();
    let lower = sql.to_ascii_lowercase();
    let lower_bytes = lower.as_bytes();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                if i + 1 < bytes.len() && bytes[i + 1] == q {
                    i += 2;
                    continue;
                }
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'\'' || b == b'"' || b == b'`' {
            quote = Some(b);
            i += 1;
            continue;
        }
        let mut matched = None;
        for key in KEYS {
            let kb = key.as_bytes();
            if i + kb.len() <= bytes.len() && &lower_bytes[i..i + kb.len()] == kb {
                let before_ok =
                    i == 0 || matches!(bytes[i - 1], b' ' | b'\n' | b'\r' | b'\t' | b',' | b'(');
                let after = i + kb.len();
                let after_ok = after >= bytes.len()
                    || matches!(bytes[after], b' ' | b'\n' | b'\r' | b'\t' | b'=');
                if before_ok && after_ok {
                    matched = Some(kb.len());
                    break;
                }
            }
        }
        if let Some(len) = matched {
            let mut j = i + len;
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\n' | b'\r' | b'\t') {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\n' | b'\r' | b'\t') {
                    j += 1;
                }
                if j < bytes.len() && (bytes[j] == b'\'' || bytes[j] == b'"') {
                    let q = bytes[j];
                    j += 1;
                    while j < bytes.len() {
                        if bytes[j] == q {
                            if j + 1 < bytes.len() && bytes[j + 1] == q {
                                j += 2;
                                continue;
                            }
                            j += 1;
                            break;
                        }
                        j += 1;
                    }
                } else {
                    while j < bytes.len()
                        && !matches!(bytes[j], b',' | b')' | b' ' | b'\n' | b'\r' | b'\t')
                    {
                        j += 1;
                    }
                }
                // Expand over a trailing comma or, failing that, a preceding
                // comma so the SETTINGS list stays syntactically valid.
                let mut end = j;
                while end < bytes.len() && matches!(bytes[end], b' ' | b'\n' | b'\r' | b'\t') {
                    end += 1;
                }
                if end < bytes.len() && bytes[end] == b',' {
                    end += 1;
                    while end < bytes.len() && matches!(bytes[end], b' ' | b'\n' | b'\r' | b'\t') {
                        end += 1;
                    }
                    spans.push((i, end));
                    i = end;
                    continue;
                }
                let mut start = i;
                while start > 0 && matches!(bytes[start - 1], b' ' | b'\n' | b'\r' | b'\t') {
                    start -= 1;
                }
                if start > 0 && bytes[start - 1] == b',' {
                    spans.push((start - 1, j));
                    i = j;
                    continue;
                }
                spans.push((i, j));
                i = j;
                continue;
            }
        }
        i += 1;
    }
    if spans.is_empty() {
        return sql.to_string();
    }
    let mut out = String::with_capacity(sql.len());
    let mut last = 0;
    for (a, b) in spans {
        if a >= last {
            out.push_str(&sql[last..a]);
            last = b;
        }
    }
    out.push_str(&sql[last..]);
    out
}

/// RAII registration of one generated query id. On timeout, cancellation,
/// transport/decode error or future drop (while armed), the Read guard
/// enqueues the exact active query ids of its request into the bounded
/// cleanup worker; writes/DDL/migrations never KILL. A successful
/// completion disarms it.
struct QueryGuard {
    query_id: String,
    scope: QueryScope,
    kill: Arc<KillWorker>,
    kind: QueryKind,
    stage: &'static str,
    armed: bool,
}

impl QueryGuard {
    fn new(
        scope: &QueryScope,
        kill: &Arc<KillWorker>,
        kind: QueryKind,
        query_id: &str,
        arm_kill: bool,
    ) -> Self {
        scope.register_query(query_id);
        Self {
            query_id: query_id.to_string(),
            scope: scope.clone(),
            kill: kill.clone(),
            kind,
            stage: crate::query::current_stage().unwrap_or_else(|| scope.operation()),
            armed: arm_kill && kind.kills_on_drop(),
        }
    }

    fn disarm(mut self) {
        self.armed = false;
        self.scope.unregister_query(&self.query_id);
    }
}

impl Drop for QueryGuard {
    fn drop(&mut self) {
        self.scope.unregister_query(&self.query_id);
        if self.armed {
            let ids = self.scope.take_kill_batch(&self.query_id);
            if !ids.is_empty() {
                // A future drop (for example an HTTP client disconnect) has
                // no error-return logging path: record every victim's exact
                // generated query id and cancellation outcome here, before
                // the bounded KILL worker reports the actual KILL result.
                for id in &ids {
                    crate::query_log::query_event(
                        "query_cancel",
                        self.scope.request_id(),
                        self.scope.origin(),
                        self.kind,
                        self.scope.route(),
                        self.scope.operation(),
                        self.stage,
                        self.scope.params(),
                        id,
                        "dropped",
                        0.0,
                        None,
                        None,
                        None,
                    );
                }
                self.kill.enqueue(KillTask {
                    request_id: self.scope.request_id().to_string(),
                    origin: self.scope.origin(),
                    route: self.scope.route().to_string(),
                    operation: self.scope.operation(),
                    params: self.scope.params().to_vec(),
                    query_ids: ids,
                });
            }
        }
    }
}

struct KillTask {
    request_id: String,
    origin: QueryOrigin,
    route: String,
    operation: &'static str,
    params: Vec<(String, String)>,
    query_ids: Vec<String>,
}

/// Bounded non-recursive cleanup worker: KILLs only the exact generated ids
/// of one cancelled/timed-out request (never patterns, writes, migrations or unrelated queries), with its own generated query_id, absolute
/// deadline and client timeout. Tolerates code 785 (already finished).
struct KillWorker {
    senders: Vec<tokio::sync::mpsc::Sender<KillTask>>,
    next: AtomicUsize,
}

impl KillWorker {
    fn start(config: &ClickHouseConfig, http: reqwest::Client) -> Arc<Self> {
        const KILL_WORKER_CONCURRENCY: usize = 2;
        const KILL_QUEUE_PER_WORKER: usize = 16; // total queue <= 32 tasks
        let concurrency = KILL_WORKER_CONCURRENCY;
        let mut senders = Vec::with_capacity(concurrency);
        for _ in 0..concurrency {
            let (tx, mut rx) = tokio::sync::mpsc::channel::<KillTask>(KILL_QUEUE_PER_WORKER);
            senders.push(tx);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let cfg = config.clone();
                let client = http.clone();
                handle.spawn(async move {
                    while let Some(task) = rx.recv().await {
                        run_kill_task(&cfg, &client, task).await;
                    }
                });
            }
        }
        Arc::new(Self {
            senders,
            next: AtomicUsize::new(0),
        })
    }

    fn enqueue(&self, mut task: KillTask) {
        if task.query_ids.is_empty() || self.senders.is_empty() {
            return;
        }
        let n = self.senders.len();
        let start = self.next.fetch_add(1, Ordering::Relaxed) % n;
        for off in 0..n {
            match self.senders[(start + off) % n].try_send(task) {
                Ok(()) => return,
                Err(tokio::sync::mpsc::error::TrySendError::Full(returned))
                | Err(tokio::sync::mpsc::error::TrySendError::Closed(returned)) => {
                    task = returned;
                }
            }
        }
        crate::query_log::kill_outcome(
            &task.request_id,
            task.origin,
            &task.route,
            task.operation,
            "kill_cleanup",
            &task.params,
            &task.query_ids,
            "pm-kill-dropped",
            "queue_full",
            0.0,
            None,
            None,
        );
    }
}

async fn run_kill_task(config: &ClickHouseConfig, client: &reqwest::Client, task: KillTask) {
    let mut ids: Vec<String> = task
        .query_ids
        .into_iter()
        .filter(|id| crate::query::is_strict_id(id))
        .collect();
    ids.sort();
    ids.dedup();
    if ids.is_empty() {
        return;
    }
    let batch_query_id = format!("pm-kill-{}", crate::query::new_background_id());
    let budget = QueryBudget::from_millis(config.cancel_timeout_ms);
    let started = Instant::now();
    let log = |outcome: &str, http_status: Option<u16>, ch_code: Option<u16>| {
        crate::query_log::kill_outcome(
            &task.request_id,
            task.origin,
            &task.route,
            task.operation,
            "kill_cleanup",
            &task.params,
            &ids,
            &batch_query_id,
            outcome,
            started.elapsed().as_secs_f64() * 1000.0,
            http_status,
            ch_code,
        );
    };
    if budget.check_deadline().is_err() {
        log("budget_exhausted", None, None);
        return;
    }
    let list: Vec<String> = ids.iter().map(|id| format!("'{id}'")).collect();
    let sql = format!("KILL QUERY WHERE query_id IN ({}) SYNC", list.join(", "));
    let base = config.url.trim_end_matches('/');
    let url = format!("{base}/");
    let mut outcome = "failed";
    let mut http_status = None;
    let mut ch_code = None;
    // At most two KILL statements: one transport retry when headers never
    // arrived, or one recheck after code 785 (a read that had not yet
    // registered in ClickHouse when the KILL ran can start right after it;
    // rechecking once within cancel_timeout_ms closes that race before
    // declaring 785 benign).
    let mut transport_retried = false;
    let mut rechecked_785 = false;
    for _attempt in 0..2 {
        // The same exhausted-budget/no-send rule as prepare_request applies
        // to every KILL attempt, including a 785 recheck or a transport
        // retry: remaining <= 250 ms sends nothing (never a clamped 0.001 s
        // server deadline).
        if budget.check_deadline().is_err() {
            outcome = "budget_exhausted";
            break;
        }
        let remaining = budget.remaining();
        let query = vec![
            ("query_id", batch_query_id.clone()),
            ("max_execution_time", budget.max_execution_time_setting()),
            ("timeout_overflow_mode", "throw".to_string()),
            ("database", config.database.clone()),
        ];
        // Total client timeout includes connect and stays inside the budget.
        let mut req = client
            .post(&url)
            .query(&query)
            .body(sql.clone())
            .timeout(remaining);
        if let Some(user) = &config.user {
            req = req.header("X-ClickHouse-User", user);
        }
        if let Some(password) = &config.password {
            req = req.header("X-ClickHouse-Key", password);
        }
        match req.send().await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                http_status = Some(status);
                let header_code = exception_code_from_headers(resp.headers());
                let bytes = bounded_body(resp, 4096).await.unwrap_or_default();
                let code = header_code.or(find_code(&bytes));
                ch_code = code;
                if code == Some(785) {
                    // The original read may not have registered yet: wait a
                    // short bounded delay and issue one exact-ID recheck
                    // while the cancel budget still allows it.
                    if !rechecked_785 {
                        if budget.check_deadline().is_err() {
                            outcome = "budget_exhausted";
                            break;
                        }
                        if budget.remaining() > Duration::from_millis(200) {
                            rechecked_785 = true;
                            let delay = Duration::from_millis(150)
                                .min(budget.remaining() - Duration::from_millis(20));
                            tokio::time::sleep(delay).await;
                            continue;
                        }
                        outcome = "budget_exhausted";
                        break;
                    }
                    outcome = "already_finished";
                } else if code == Some(394) {
                    outcome = "already_finished";
                } else if code == Some(202) || status == 202 {
                    // KILL itself was rejected because ClickHouse is overloaded.
                    outcome = "overloaded";
                } else if code == Some(403) || status == 403 {
                    outcome = "forbidden";
                } else if status == 200 {
                    outcome = "ok";
                } else {
                    outcome = "failed";
                }
                break;
            }
            Err(_e) if !transport_retried && budget.check_deadline().is_ok() => {
                // Headers never arrived: retry once shortly, but only while
                // the budget still allows a further send.
                transport_retried = true;
                tokio::time::sleep(Duration::from_millis(40)).await;
                continue;
            }
            Err(e) => {
                outcome = if budget.check_deadline().is_err() {
                    "budget_exhausted"
                } else if e.is_timeout() {
                    "timeout"
                } else {
                    "transport_error"
                };
                break;
            }
        }
    }
    log(outcome, http_status, ch_code);
}

/// One row of [`Store::pooled_loss`].
#[derive(Deserialize, Debug, Clone)]
pub(crate) struct PooledLoss {
    pub a: String,
    pub b: String,
    pub sent_sum: u64,
    pub lost_sum: u64,
    pub families: Vec<String>,
    pub protocols: Vec<String>,
    pub directions: Vec<String>,
}

/// One Pair's counts in one Window, used to recompute a bounded loss span.
#[derive(Deserialize, Debug)]
pub(crate) struct LossWindowRow {
    pub source: String,
    pub destination: String,
    pub start: i64,
    pub sent: u32,
    pub answered: u32,
}

/// One protocol/family Pair's counts in one Window for bounded pooled loss.
#[derive(Deserialize, Debug)]
pub(crate) struct PooledWindowRow {
    pub source: String,
    pub destination: String,
    pub family: String,
    pub protocol: String,
    pub start: i64,
    pub sent: u32,
    pub answered: u32,
}

/// The serde name of a contract enum, e.g. `Family::Ipv4` → `"ipv4"`.
fn enum_name<T: Serialize>(v: &T) -> anyhow::Result<String> {
    match serde_json::to_value(v)? {
        serde_json::Value::String(s) => Ok(s),
        other => bail!("not a unit enum: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::StoreErrorKind;

    fn varint(mut v: usize, out: &mut Vec<u8>) {
        loop {
            let mut byte = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if v == 0 {
                break;
            }
        }
    }

    #[tokio::test]
    async fn read_requests_set_readonly_cancel_while_writes_do_not() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = {
            let seen = std::sync::Arc::clone(&seen);
            tokio::spawn(async move {
                for _ in 0..2 {
                    let (mut sock, _) = listener.accept().await.unwrap();
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    loop {
                        let n = sock.read(&mut chunk).await.unwrap();
                        assert!(n > 0, "request ended before its headers");
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(&buf);
                    seen.lock()
                        .unwrap()
                        .push(text.lines().next().unwrap().to_string());
                    sock.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .unwrap();
                }
            })
        };
        let store = Store::for_test(&format!("http://{addr}"), "pingmesh");
        let rows: Vec<serde_json::Value> = store.select("SELECT 1", &[]).await.unwrap();
        assert!(rows.is_empty());
        store
            .run_ddl("CREATE TABLE nothing", &[], None, true)
            .await
            .unwrap();
        server.await.unwrap();
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        assert!(
            seen[0].contains("readonly=2")
                && seen[0].contains("cancel_http_readonly_queries_on_client_close=1"),
            "a SELECT is read-only and cancels on client close: {}",
            seen[0]
        );
        assert!(
            !seen[1].contains("readonly=")
                && !seen[1].contains("cancel_http_readonly_queries_on_client_close"),
            "DDL/writes keep their normal request shape: {}",
            seen[1]
        );
    }

    #[tokio::test]
    async fn streaming_read_reports_a_clickhouse_error_status() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut req = [0u8; 1024];
            let _ = sock.read(&mut req).await;
            sock.write_all(
                b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 13\r\nConnection: close\r\n\r\nCode: 241 bad",
            )
            .await
            .unwrap();
        });
        let store = Store::for_test(&format!("http://{addr}"), "pingmesh");
        let se = store
            .select_sparse_minute_rows("SELECT 1", &[])
            .await
            .unwrap_err();
        assert_eq!(se.kind(), StoreErrorKind::Overloaded);
        assert_eq!(se.code(), Some(241));
        let text = se.to_string();
        assert!(!text.contains("Code: 241 bad"), "{text}");
        assert!(!text.contains("500"), "{text}");
        server.await.unwrap();
    }

    // ------------------------------------------------------------ issue #69 lifecycle unit tests

    #[test]
    fn scrub_deadline_overrides_removes_url_setting_overrides_outside_quotes() {
        assert_eq!(scrub_deadline_overrides("SELECT 1"), "SELECT 1");
        let s = scrub_deadline_overrides(
            "SELECT 1 SETTINGS max_execution_time = 0, output_format_json_quote_64bit_integers = 0",
        );
        assert!(!s.contains("max_execution_time"), "{s}");
        assert!(
            s.contains("output_format_json_quote_64bit_integers = 0"),
            "{s}"
        );
        let s = scrub_deadline_overrides(
            "SELECT 1 SETTINGS output_format_json_quote_64bit_integers=0, timeout_overflow_mode='break'",
        );
        assert!(!s.contains("timeout_overflow_mode"), "{s}");
        assert!(
            s.contains("output_format_json_quote_64bit_integers=0"),
            "{s}"
        );
        let s = scrub_deadline_overrides(
            "SELECT 'max_execution_time = 0' AS x SETTINGS max_execution_time=9, max_block_size=512",
        );
        assert!(s.contains("'max_execution_time = 0'"), "{s}");
        assert!(!s.contains("max_execution_time=9"), "{s}");
        assert!(s.contains("max_block_size=512"), "{s}");
    }

    #[tokio::test]
    async fn exhausted_budget_never_sends_a_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let store = Store::for_test(&format!("http://{addr}"), "pingmesh");
        let err = store
            .run_with(
                QueryKind::Read,
                QueryBudget::from_millis(200),
                "SELECT 1",
                &[],
                None,
                true,
            )
            .await
            .expect_err("an exhausted budget must not send");
        assert_eq!(err.kind(), StoreErrorKind::Timeout);
        let accepted =
            tokio::time::timeout(std::time::Duration::from_millis(80), listener.accept()).await;
        assert!(
            accepted.is_err(),
            "no HTTP request may be made for an exhausted budget"
        );
    }

    #[tokio::test]
    async fn http_200_exception_trailer_is_classified_before_rowbinary_decode() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut req = [0u8; 2048];
            let _ = sock.read(&mut req).await;
            let body = b"\x00\x00\x00__exception__\r\ntag\r\nCode: 159. DB::Exception: timeout";
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            sock.write_all(head.as_bytes()).await.unwrap();
            sock.write_all(body).await.unwrap();
        });
        let store = Store::for_test(&format!("http://{addr}"), "pingmesh");
        let se = store
            .select_sparse_minute_rows("SELECT 1", &[])
            .await
            .expect_err("HTTP 200 exception trailer must not decode as rows");
        assert_eq!(se.kind(), StoreErrorKind::Timeout);
        assert_eq!(se.code(), Some(159));
        assert!(!se.to_string().contains("DB::Exception"), "{se}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn http_200_exception_code_header_is_classified() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut req = [0u8; 2048];
            let _ = sock.read(&mut req).await;
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nX-ClickHouse-Exception-Code: 241\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        });
        let store = Store::for_test(&format!("http://{addr}"), "pingmesh");
        let err = store
            .select::<serde_json::Value>("SELECT 1", &[])
            .await
            .unwrap_err();
        let se = err.downcast_ref::<StoreError>().expect("typed StoreError");
        assert_eq!(se.kind(), StoreErrorKind::Overloaded);
        assert_eq!(se.code(), Some(241));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn bounded_error_body_never_leaks_into_the_typed_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let canary = "canary-secret-body-".repeat(1000);
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut req = [0u8; 2048];
            let _ = sock.read(&mut req).await;
            let body = format!("Code: 241. DB::Exception: {canary} http://127.0.0.1/secret");
            let head = format!(
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            sock.write_all(head.as_bytes()).await.unwrap();
            let _ = sock.write_all(body.as_bytes()).await;
        });
        let store = Store::for_test(&format!("http://{addr}"), "pingmesh");
        let err = store
            .select::<serde_json::Value>("SELECT 1", &[])
            .await
            .unwrap_err();
        let se = err.downcast_ref::<StoreError>().expect("typed StoreError");
        assert_eq!(se.kind(), StoreErrorKind::Overloaded);
        assert_eq!(se.code(), Some(241));
        let text = format!("{se:?} {se}");
        assert!(!text.contains("canary"), "{text}");
        assert!(!text.contains("http://"), "{text}");
        assert!(!text.contains("DB::Exception"), "{text}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn write_and_ddl_and_migration_requests_have_no_read_cancel_shape() {
        // A mock server that answers every request and records the query strings.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = {
            let seen = std::sync::Arc::clone(&seen);
            tokio::spawn(async move {
                for _ in 0..3 {
                    let (mut sock, _) = listener.accept().await.unwrap();
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    loop {
                        let n = sock.read(&mut chunk).await.unwrap();
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(&buf);
                    seen.lock()
                        .unwrap()
                        .push(text.lines().next().unwrap().to_string());
                    sock.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .unwrap();
                }
            })
        };
        let store = Store::for_test(&format!("http://{addr}"), "pingmesh");
        store
            .run_with(
                QueryKind::Write,
                QueryBudget::from_millis(5_000),
                "INSERT INTO t FORMAT JSONEachRow",
                &[],
                Some(String::new()),
                true,
            )
            .await
            .unwrap();
        store
            .run_with(
                QueryKind::Ddl,
                QueryBudget::from_millis(6_000),
                "CREATE TABLE t (x UInt8)",
                &[],
                None,
                true,
            )
            .await
            .unwrap();
        store
            .run_with_id(
                QueryKind::Migration,
                QueryBudget::from_millis(7_000),
                "pm-mig-test-1",
                "INSERT INTO staging SELECT * FROM t",
                &[],
                None,
                true,
            )
            .await
            .unwrap();
        server.await.unwrap();
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 3);
        for line in &seen {
            assert!(!line.contains("readonly="), "{line}");
            assert!(
                !line.contains("cancel_http_readonly_queries_on_client_close"),
                "{line}"
            );
            assert!(line.contains("query_id="), "{line}");
            assert!(line.contains("timeout_overflow_mode=throw"), "{line}");
            assert!(line.contains("max_execution_time="), "{line}");
        }
        let max_of = |line: &str| -> f64 {
            line.split_once("max_execution_time=")
                .and_then(|(_, rest)| rest.split('&').next())
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.0)
        };
        assert!((4.0..=4.75).contains(&max_of(&seen[0])), "{}", seen[0]);
        assert!((5.0..=5.75).contains(&max_of(&seen[1])), "{}", seen[1]);
        assert!((6.0..=6.75).contains(&max_of(&seen[2])), "{}", seen[2]);
        assert!(seen[2].contains("query_id=pm-mig-test-1"), "{}", seen[2]);
    }
    #[tokio::test]
    async fn exhausted_budget_never_sends_for_every_category_and_kill() {
        let _log_guard = crate::query_log::test_serial_lock();
        // Every Store category refuses a budget at/below the 250 ms margin.
        for kind in [
            QueryKind::Read,
            QueryKind::Write,
            QueryKind::Ddl,
            QueryKind::Migration,
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let store = Store::for_test(&format!("http://{addr}"), "pingmesh");
            for ms in [0u64, 200, 250] {
                let err = store
                    .run_with(
                        kind,
                        QueryBudget::from_millis(ms),
                        "SELECT 1",
                        &[],
                        None,
                        true,
                    )
                    .await
                    .expect_err("exhausted budget must not send");
                assert_eq!(err.kind(), StoreErrorKind::Timeout, "{kind:?} {ms}");
            }
            let accepted =
                tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept()).await;
            assert!(accepted.is_err(), "no request may be sent for {kind:?}");
        }
        // KILL with a tiny own budget also refuses to send and logs outcome.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut cfg = Store::for_test(&format!("http://{addr}"), "pingmesh")
            .config()
            .clone();
        cfg.cancel_timeout_ms = 200;
        crate::query_log::clear_captured_events();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        run_kill_task(
            &cfg,
            &client,
            KillTask {
                request_id: "req-kill-bound".into(),
                origin: QueryOrigin::HttpGet,
                route: "/api/episodes".into(),
                operation: "episodes_day",
                params: Vec::new(),
                query_ids: vec!["pm-req-kill-bound-1".into()],
            },
        )
        .await;
        let accepted =
            tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept()).await;
        assert!(accepted.is_err(), "exhausted KILL budget sends nothing");
        assert!(crate::query_log::captured_events().iter().any(|e| {
            e["event"] == "kill_outcome" && e["outcome"] == "budget_exhausted"
        }));
    }

    #[tokio::test]
    async fn statement_just_above_margin_is_sent_with_positive_server_deadline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let server = {
            let seen = std::sync::Arc::clone(&seen);
            tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = vec![0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap();
                *seen.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).into_owned();
                sock.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            })
        };
        let store = Store::for_test(&format!("http://{addr}"), "pingmesh");
        store
            .run_with(
                QueryKind::Read,
                QueryBudget::from_millis(400),
                "SELECT 1",
                &[],
                None,
                true,
            )
            .await
            .unwrap();
        server.await.unwrap();
        let line = seen.lock().unwrap().clone();
        let max: f64 = line
            .split_once("max_execution_time=")
            .and_then(|(_, rest)| rest.split('&').next())
            .and_then(|v| v.parse().ok())
            .expect("max_execution_time");
        assert!(max > 0.0 && max <= 0.15, "positive bounded deadline {max}");
    }

    #[tokio::test]
    async fn sql_settings_override_is_scrubbed_before_sending() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::from("")));
        let server = {
            let seen = std::sync::Arc::clone(&seen);
            tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    let n = sock.read(&mut chunk).await.unwrap();
                    if n == 0 { break; }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                        let cl = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if buf.len() >= pos + 4 + cl {
                            break;
                        }
                    }
                }
                *seen.lock().unwrap() = String::from_utf8_lossy(&buf).into_owned();
                sock.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            })
        };
        let store = Store::for_test(&format!("http://{addr}"), "pingmesh");
        store
            .run_with(
                QueryKind::Read,
                QueryBudget::from_millis(2_000),
                "SELECT 1 SETTINGS max_execution_time = 0, output_format_json_quote_64bit_integers = 0",
                &[],
                None,
                true,
            )
            .await
            .unwrap();
        server.await.unwrap();
        let text = seen.lock().unwrap().clone();
        let body = text.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
        assert!(!body.to_ascii_lowercase().contains("max_execution_time"), "{body}");
        assert!(
            body.contains("output_format_json_quote_64bit_integers = 0"),
            "{body}"
        );
        assert!(text.contains("max_execution_time="), "{text}");
        assert!(text.contains("timeout_overflow_mode=throw"), "{text}");
    }

    #[tokio::test]
    async fn kill_worker_queue_is_bounded_at_32_and_logs_drops() {
        let _log_guard = crate::query_log::test_serial_lock();
        let mut senders = Vec::new();
        let mut receivers = Vec::new();
        for _ in 0..2 {
            let (tx, rx) = tokio::sync::mpsc::channel::<KillTask>(16);
            senders.push(tx);
            receivers.push(rx);
        }
        let worker = KillWorker {
            senders,
            next: AtomicUsize::new(0),
        };
        crate::query_log::clear_captured_events();
        for i in 0..32 {
            worker.enqueue(KillTask {
                request_id: format!("req-q-{i}"),
                origin: QueryOrigin::HttpGet,
                route: "/api/episodes".into(),
                operation: "episodes_day",
                params: Vec::new(),
                query_ids: vec![format!("pm-req-q-{i}-1")],
            });
        }
        assert!(
            !crate::query_log::captured_events()
                .iter()
                .any(|e| e["event"] == "kill_outcome" && e["outcome"] == "queue_full"),
            "32 queued tasks fit the bounded queue"
        );
        worker.enqueue(KillTask {
            request_id: "req-q-overflow".into(),
            origin: QueryOrigin::HttpGet,
            route: "/api/episodes".into(),
            operation: "episodes_day",
            params: Vec::new(),
            query_ids: vec!["pm-req-q-overflow-1".into()],
        });
        assert!(
            crate::query_log::captured_events()
                .iter()
                .any(|e| e["event"] == "kill_outcome"
                    && e["outcome"] == "queue_full"
                    && e["request_id"] == "req-q-overflow"),
            "33rd task is dropped and logged"
        );
        drop(receivers);
    }

    // ---------------------------------------------------- review revision 2 regression tests

    fn scan_chunks(chunks: &[&[u8]]) -> (Vec<u8>, Option<u16>) {
        let mut scanner = StreamExceptionScanner::default();
        let mut out = Vec::new();
        for chunk in chunks {
            match scanner.push(chunk).unwrap() {
                StreamScan::Data(data) => out.extend_from_slice(&data),
                StreamScan::Exception(code) => return (out, Some(code)),
            }
        }
        match scanner.finish().unwrap() {
            StreamScan::Data(data) => out.extend_from_slice(&data),
            StreamScan::Exception(code) => return (out, Some(code)),
        }
        (out, None)
    }

    #[test]
    fn streaming_exception_scanner_requires_complete_delimited_code_across_any_split() {
        for (code, kind) in [
            (159u16, StoreErrorKind::Timeout),
            (394u16, StoreErrorKind::Cancelled),
            (241u16, StoreErrorKind::Overloaded),
        ] {
            let classified = StoreError::from_clickhouse_code(code);
            assert_eq!(classified.kind(), kind);
            assert_eq!(classified.code(), Some(code));
            assert!(!classified.to_string().contains("DB::Exception"));

            let trailers = [
                format!("__exception__\r\ntag\r\nCode: {code}. DB::Exception: canary-secret"),
                format!("Code: {code}. DB::Exception: canary-secret"),
                format!("__exception__ Code: {code}. DB::Exception: canary-secret"),
            ];
            for trailer in trailers {
                let mut full = vec![b'x'; 180];
                full.extend_from_slice(trailer.as_bytes());
                // Every possible two-chunk split, plus one byte at a time.
                for split in 1..full.len() {
                    let (data, got) = scan_chunks(&[&full[..split], &full[split..]]);
                    assert_eq!(got, Some(code), "split at {split} for {trailer}");
                    let data = String::from_utf8_lossy(&data);
                    assert!(!data.contains("Code:"), "trailer leaked at {split}: {data}");
                    assert!(
                        !data.contains("__exception__") && !data.contains("DB::Exception"),
                        "marker leaked at {split}: {data}"
                    );
                }
                let mut scanner = StreamExceptionScanner::default();
                let mut got = None;
                let mut released = Vec::new();
                for byte in &full {
                    match scanner.push(std::slice::from_ref(byte)).unwrap() {
                        StreamScan::Data(data) => released.extend_from_slice(&data),
                        StreamScan::Exception(code) => {
                            got = Some(code);
                            break;
                        }
                    }
                    if got.is_some() {
                        break;
                    }
                }
                if got.is_none() {
                    match scanner.finish().unwrap() {
                        StreamScan::Data(data) => released.extend_from_slice(&data),
                        StreamScan::Exception(code) => got = Some(code),
                    }
                }
                assert_eq!(got, Some(code), "byte-at-a-time for {trailer}");
                let released = String::from_utf8_lossy(&released);
                assert!(!released.contains("Code:"), "trailer leaked: {released}");
                assert!(!released.contains("DB::Exception"), "marker leaked: {released}");
            }
        }
        // A truncated code without its delimiter is never classified.
        for incomplete in [
            b"__exception__\r\nCode: 159".as_slice(),
            b"DB::Exception Code: 159".as_slice(),
            b"DB::Exception Code: 15".as_slice(),
        ] {
            assert_eq!(find_stream_exception_code(incomplete), None);
            let (_data, got) = scan_chunks(&[incomplete]);
            assert_eq!(got, None, "incomplete code must not classify");
        }
        assert_eq!(
            find_stream_exception_code(b"Code: 159. DB::Exception"),
            Some(159)
        );
    }

    fn hour_row_bytes() -> Vec<u8> {
        let mut out = Vec::new();
        varint(3, &mut out);
        out.extend_from_slice(b"ams");
        varint(3, &mut out);
        out.extend_from_slice(b"fra");
        out.extend_from_slice(&60i64.to_le_bytes());
        out.extend_from_slice(&1u64.to_le_bytes()); // windows
        out.extend_from_slice(&10u64.to_le_bytes()); // sent
        out.extend_from_slice(&0u64.to_le_bytes()); // answered
        out.extend_from_slice(&0i64.to_le_bytes()); // rolled_us
        out.extend_from_slice(&0u64.to_le_bytes()); // hist_len
        varint(0, &mut out); // nonzero array
        out
    }

    fn minute_row_bytes() -> Vec<u8> {
        let mut out = Vec::new();
        varint(3, &mut out);
        out.extend_from_slice(b"ams");
        varint(3, &mut out);
        out.extend_from_slice(b"fra");
        out.extend_from_slice(&60i64.to_le_bytes());
        out.extend_from_slice(&10u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        varint(0, &mut out);
        out
    }

    async fn read_request(sock: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 2048];
        loop {
            match tokio::time::timeout(Duration::from_millis(80), sock.read(&mut chunk)).await {
                Ok(Ok(0)) | Err(_) => break,
                Ok(Ok(n)) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]);
                        let cl = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if buf.len() >= pos + 4 + cl {
                            break;
                        }
                    }
                }
                Ok(Err(_)) => break,
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    async fn spawn_chunked_error_server(
        fragments: Vec<Vec<u8>>,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let fragments = std::sync::Arc::new(fragments);
        let server_recorded = std::sync::Arc::clone(&recorded);
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let recorded = std::sync::Arc::clone(&server_recorded);
                let fragments = std::sync::Arc::clone(&fragments);
                tokio::spawn(async move {
                    let req = read_request(&mut sock).await;
                    let is_kill = req.contains("KILL QUERY");
                    recorded.lock().unwrap().push(req);
                    if is_kill {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        return;
                    }
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    for fragment in fragments.iter() {
                        if fragment.is_empty() {
                            continue;
                        }
                        if sock
                            .write_all(format!("{:x}\r\n", fragment.len()).as_bytes())
                            .await
                            .is_err()
                        {
                            return;
                        }
                        if sock.write_all(fragment).await.is_err() {
                            return;
                        }
                        if sock.write_all(b"\r\n").await.is_err() {
                            return;
                        }
                        let _ = sock.flush().await;
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                    let _ = sock.write_all(b"0\r\n\r\n").await;
                    let _ = sock.flush().await;
                });
            }
        });
        (format!("http://{addr}"), recorded, server)
    }

    fn fragment_boundaries(full: &[u8], code: u16) -> Vec<usize> {
        let mut points = Vec::new();
        if let Some(p) = find_subslice(full, b"__exception__") {
            points.push(p);
            points.push(p + 5);
            points.push(p + b"__exception__".len());
        }
        if let Some(p) = find_subslice(full, b"Code: ") {
            points.push(p);
            points.push(p + 5);
            points.push(p + 6);
            let digits = code.to_string().len();
            for offset in 1..=digits {
                points.push(p + 6 + offset);
            }
        }
        if let Some(p) = find_subslice(full, b"DB::Exception") {
            points.push(p);
            points.push(p + 4);
            points.push(p + b"DB::Exception".len());
        }
        points.push(full.len().saturating_sub(1));
        points.retain(|p| *p > 0 && *p < full.len());
        points.sort_unstable();
        points.dedup();
        points
    }

    fn split_at_boundaries(full: &[u8], boundaries: &[usize]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut start = 0;
        for &end in boundaries {
            if end > start {
                out.push(full[start..end].to_vec());
                start = end;
            }
        }
        if start < full.len() {
            out.push(full[start..].to_vec());
        }
        out
    }

    async fn wait_captured<F>(mut pred: F) -> bool
    where
        F: FnMut(&[serde_json::Value]) -> bool,
    {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let events = crate::query_log::captured_events();
            if pred(&events) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    #[tokio::test]
    async fn fragmented_stream_exception_classifies_safely_and_cleans_up_all_read_paths() {
        let _log_guard = crate::query_log::test_serial_lock();
        let canary = "canary-secret-stream-body";
        for (code, kind, event_name) in [
            (159u16, StoreErrorKind::Timeout, "query_timeout"),
            (394u16, StoreErrorKind::Cancelled, "query_cancel"),
            (241u16, StoreErrorKind::Overloaded, "query_error"),
        ] {
            for path in ["sparse_hour", "sparse_minute", "text"] {
                let mut full = match path {
                    "sparse_hour" => hour_row_bytes().repeat(20),
                    "sparse_minute" => minute_row_bytes().repeat(20),
                    _ => "{\"n\":1}\n".repeat(20).into_bytes(),
                };
                let trailer = if code == 394 {
                    format!("Code: {code}. DB::Exception: {canary}")
                } else {
                    format!("__exception__\r\ntag\r\nCode: {code}. DB::Exception: {canary}")
                };
                full.extend_from_slice(trailer.as_bytes());
                let boundaries = fragment_boundaries(&full, code);
                let fragments = split_at_boundaries(&full, &boundaries);
                let (url, recorded, server) = spawn_chunked_error_server(fragments).await;
                let store = Store::for_test(&url, "pingmesh");
                let err: StoreError = match path {
                    "sparse_hour" => store
                        .select_sparse_hour_rows("SELECT 1", &[])
                        .await
                        .expect_err("exception trailer must not decode as rows"),
                    "sparse_minute" => store
                        .select_sparse_minute_rows("SELECT 1", &[])
                        .await
                        .expect_err("exception trailer must not decode as rows"),
                    _ => store
                        .select::<serde_json::Value>("SELECT 1", &[])
                        .await
                        .unwrap_err()
                        .downcast_ref::<StoreError>()
                        .expect("typed StoreError")
                        .clone(),
                };
                assert_eq!(err.kind(), kind, "{code} {path}");
                assert_eq!(err.code(), Some(code), "{code} {path}");
                let display = err.to_string();
                assert!(!display.contains(canary), "{display}");
                assert!(!display.contains("DB::Exception"), "{display}");
                assert!(!display.contains("Code:"), "{display}");
                let qid = err.query_id().expect("query id for cleanup/logs");
                let logged = wait_captured(|events| {
                    events.iter().any(|e| {
                        e["query_id"] == qid
                            && e["event"] == event_name
                            && e["ch_code"] == code
                            && e["outcome"] == kind.as_str()
                    })
                })
                .await;
                assert!(
                    logged,
                    "missing safe {event_name} log for {code} {path}: {:#?}",
                    crate::query_log::captured_events()
                );
                let events = crate::query_log::captured_events();
                let event = events
                    .iter()
                    .find(|e| e["query_id"] == qid && e["event"] == event_name)
                    .expect("query event");
                let event_text = event.to_string();
                assert!(!event_text.contains(canary), "{event_text}");
                assert!(!event_text.contains("DB::Exception"), "{event_text}");
                assert!(!event_text.contains("SELECT 1"), "{event_text}");
                assert!(!event_text.contains("http://"), "{event_text}");
                // Error/drop cleanup enqueues a bounded exact-ID KILL for
                // the failed read and logs its outcome.
                let kill_ok = wait_captured(|events| {
                    events.iter().any(|e| {
                        e["query_id"] == qid
                            && e["event"] == "kill_outcome"
                            && e["outcome"] == "ok"
                    })
                })
                .await;
                assert!(
                    kill_ok,
                    "missing kill cleanup outcome for {code} {path}: {:#?}",
                    crate::query_log::captured_events()
                );
                let kills: Vec<String> = recorded
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|r| r.contains("KILL QUERY"))
                    .cloned()
                    .collect();
                assert!(!kills.is_empty(), "kill request not recorded for {path}");
                for kill in &kills {
                    assert!(kill.contains(&format!("'{qid}'")), "{kill}");
                    assert!(kill.contains("query_id=pm-kill-"), "{kill}");
                }
                server.abort();
            }
        }
    }

    enum KillMockMode {
        CloseFirstThenOk,
        First785ThenOk,
    }

    async fn spawn_kill_server(
        mode: KillMockMode,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let server_recorded = std::sync::Arc::clone(&recorded);
        let mode = std::sync::Arc::new(mode);
        let server = tokio::spawn(async move {
            let mut count = 0usize;
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let req = read_request(&mut sock).await;
                server_recorded.lock().unwrap().push(req);
                count += 1;
                match (&*mode, count) {
                    (KillMockMode::CloseFirstThenOk, 1) => {
                        drop(sock);
                    }
                    (KillMockMode::First785ThenOk, 1) => {
                        let body = "Code: 785. DB::Exception: query is not running";
                        let head = format!(
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(body.as_bytes()).await;
                    }
                    _ => {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    }
                }
            }
        });
        (format!("http://{addr}"), recorded, server)
    }

    fn query_param_in(req: &str, name: &str) -> Option<String> {
        let line = req.lines().next()?;
        let query = line.split_once('?')?.1.split_whitespace().next()?;
        query.split('&').find_map(|p| {
            let (k, v) = p.split_once('=')?;
            if k == name {
                Some(v.to_string())
            } else {
                None
            }
        })
    }

    fn kill_task_for(request_id: &str) -> KillTask {
        KillTask {
            request_id: request_id.to_string(),
            origin: QueryOrigin::HttpGet,
            route: "/api/episodes".into(),
            operation: "episodes_day",
            params: Vec::new(),
            query_ids: vec![format!("pm-{request_id}-1")],
        }
    }

    async fn wait_kill_event(request_id: &str, outcome: &str) -> bool {
        wait_captured(|events| {
            events.iter().any(|e| {
                e["event"] == "kill_outcome"
                    && e["request_id"] == request_id
                    && e["outcome"] == outcome
            })
        })
        .await
    }

    #[test]
    fn kill_retry_budget_margin_boundaries() {
        let now = Instant::now();
        assert!(QueryBudget::from_deadline(now + Duration::from_millis(260))
            .check_deadline()
            .is_ok());
        assert!(QueryBudget::from_deadline(now + Duration::from_millis(250))
            .check_deadline()
            .is_err());
        assert!(QueryBudget::from_deadline(now + Duration::from_millis(249))
            .check_deadline()
            .is_err());
        assert!(QueryBudget::from_deadline(now).check_deadline().is_err());
    }

    #[tokio::test]
    async fn kill_worker_transport_retry_respects_250ms_margin_and_exhausted_budget() {
        let _log_guard = crate::query_log::test_serial_lock();
        // Expired/equal/below the 250 ms margin: no request at all.
        for (idx, ms) in [0u64, 100, 249, 250].into_iter().enumerate() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut cfg = Store::for_test(&format!("http://{addr}"), "pingmesh")
                .config()
                .clone();
            cfg.cancel_timeout_ms = ms;
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let rid = format!("req-kill-margin-{idx}-{ms}");
            run_kill_task(&cfg, &client, kill_task_for(&rid)).await;
            let accepted =
                tokio::time::timeout(Duration::from_millis(80), listener.accept()).await;
            assert!(accepted.is_err(), "cancel_timeout_ms={ms} must send nothing");
            assert!(
                wait_kill_event(&rid, "budget_exhausted").await,
                "missing budget_exhausted for cancel_timeout_ms={ms}"
            );
        }

        // First transport failure, then the 40 ms retry delay leaves below
        // the margin: only the first attempt may be sent.
        let (url, recorded, server) = spawn_kill_server(KillMockMode::CloseFirstThenOk).await;
        let mut cfg = Store::for_test(&url, "pingmesh").config().clone();
        cfg.cancel_timeout_ms = 280;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let rid = "req-kill-transport-below";
        run_kill_task(&cfg, &client, kill_task_for(rid)).await;
        assert!(
            wait_kill_event(rid, "budget_exhausted").await,
            "transport retry below margin must log budget_exhausted"
        );
        let reqs = recorded.lock().unwrap().clone();
        assert_eq!(reqs.len(), 1, "no retry when retry budget is exhausted: {reqs:#?}");
        server.abort();

        // First transport failure with enough budget left: one retry is
        // sent with a positive server deadline and succeeds.
        let (url, recorded, server) = spawn_kill_server(KillMockMode::CloseFirstThenOk).await;
        let mut cfg = Store::for_test(&url, "pingmesh").config().clone();
        cfg.cancel_timeout_ms = 500;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let rid = "req-kill-transport-above";
        run_kill_task(&cfg, &client, kill_task_for(rid)).await;
        assert!(
            wait_kill_event(rid, "ok").await,
            "transport retry above margin must succeed"
        );
        let reqs = recorded.lock().unwrap().clone();
        assert_eq!(reqs.len(), 2, "one bounded transport retry: {reqs:#?}");
        let max: f64 = query_param_in(&reqs[1], "max_execution_time")
            .expect("retry server deadline")
            .parse()
            .unwrap();
        assert!(max > 0.0, "retry sent with positive max_execution_time: {max}");
        server.abort();
    }

    #[tokio::test]
    async fn kill_worker_785_recheck_respects_250ms_margin_and_exhausted_budget() {
        let _log_guard = crate::query_log::test_serial_lock();
        // 785 with only enough budget for the first attempt + recheck sleep:
        // the recheck must not send below the 250 ms margin.
        let (url, recorded, server) = spawn_kill_server(KillMockMode::First785ThenOk).await;
        let mut cfg = Store::for_test(&url, "pingmesh").config().clone();
        cfg.cancel_timeout_ms = 280;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let rid = "req-kill-785-below";
        run_kill_task(&cfg, &client, kill_task_for(rid)).await;
        assert!(
            wait_kill_event(rid, "budget_exhausted").await,
            "785 recheck below margin must log budget_exhausted"
        );
        let reqs = recorded.lock().unwrap().clone();
        assert_eq!(reqs.len(), 1, "no 785 recheck when budget is exhausted: {reqs:#?}");
        server.abort();

        // 785 with enough budget for the 150 ms recheck delay and a second
        // send just above the margin: the recheck runs once.
        let (url, recorded, server) = spawn_kill_server(KillMockMode::First785ThenOk).await;
        let mut cfg = Store::for_test(&url, "pingmesh").config().clone();
        cfg.cancel_timeout_ms = 500;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let rid = "req-kill-785-above";
        run_kill_task(&cfg, &client, kill_task_for(rid)).await;
        assert!(
            wait_kill_event(rid, "ok").await,
            "785 recheck above margin must succeed"
        );
        let reqs = recorded.lock().unwrap().clone();
        assert_eq!(reqs.len(), 2, "one bounded 785 recheck: {reqs:#?}");
        let max: f64 = query_param_in(&reqs[1], "max_execution_time")
            .expect("recheck server deadline")
            .parse()
            .unwrap();
        assert!(max > 0.0, "recheck sent with positive max_execution_time: {max}");
        server.abort();
    }
}
