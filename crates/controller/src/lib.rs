//! The Controller: see .scratch/pingmesh/spec.md.
//!
//! It reaches the outside world through narrow edges: an
//! [`AgentTransport`] to pull Agents, a [`Clock`], and ClickHouse. Build one
//! with [`Controller::start`], drive collection with
//! [`Controller::collect_once`] (or [`Controller::run_collector`]) and serve
//! the UI with [`Controller::router`] / [`Controller::serve`].

pub mod alerts;
mod alerts_page;
pub mod cache;
mod clock;
pub mod cloud;
pub mod coincidence;
pub mod config;
pub mod config_pull;
pub mod coordinates;
mod edges;
pub mod episodes;
mod episodes_html;
mod firewall;
pub mod fleet;
pub mod health;
mod histogram_wire;
mod history;
mod host_firewall;
pub mod host_state;
mod html;
pub mod inventory;
mod known_protocol;
pub mod map;
mod map_html;
pub mod matrix;
mod narrowing;
mod navigation;
pub mod order;
mod origin;
mod page;
pub mod pair;
mod pair_graph;
mod pair_html;
pub mod primary;
mod probes_page;
pub mod problems;
mod problems_html;
mod query;
pub mod query_log;
mod read_error;
pub mod rebuild;
pub mod silence;
mod silence_html;
mod ssh;
pub mod state;
mod store;
mod timeline;
mod timing;
pub mod traces;
mod traces_html;
mod transitions;
mod triage_profile;
pub mod upgrade;
mod vultr;
pub mod webhook;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use axum::Router;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use pingmesh_export::{
    ExportLine, Family, Protocol, WINDOW_SECS, Window, check_sparse, sparse_total,
};
use serde::Deserialize;

pub use edges::{AgentTransport, Clock, SystemClock, TraceProtocol, TransportError};
pub use ssh::SshTransport;
pub use vultr::VultrCloud;

use config::{ControllerConfig, ProbeConfig};
use matrix::{LossSpan, Matrix, MatrixCell, MatrixRow};
use store::Store;
pub use store::migration_query_id;

/// Slack on top of the collector interval and the SSH command timeout in the
/// arrival grace (see [`Controller::arrival_grace_secs`]): clock skew and
/// the time to store what a pull returned.
pub const ARRIVAL_GRACE_EXTRA_SECS: i64 = 5;

/// The ordered Probes and in-Mesh membership of one Mesh, derived only from
/// the Probe list and the family's address predicate. Both the Matrix and
/// the day view use it so their Pair order and membership cannot drift, and
/// the day view does not pay for Matrix state it never reads. The ordered
/// Pair list is built only on request by [`Self::pairs`] so the Matrix path
/// does not allocate O(N^2) names it never consumes.
pub(crate) struct MeshAxis {
    pub(crate) groups: Vec<order::MetroGroup>,
    pub(crate) probes: Vec<String>,
    /// Probes with an address in this Mesh. Every Probe has IPv4.
    pub(crate) in_mesh: HashSet<String>,
}

impl MeshAxis {
    /// Ordered `(source index, destination index)` Pairs in `probes`, and
    /// the same Pairs as Metro names.
    pub(crate) fn pairs(&self) -> (Vec<(usize, usize)>, Vec<crate::timeline::PairId>) {
        let mut ends = Vec::new();
        let mut names = Vec::new();
        for i in 0..self.probes.len() {
            for j in 0..self.probes.len() {
                if i != j
                    && self.in_mesh.contains(&self.probes[i])
                    && self.in_mesh.contains(&self.probes[j])
                {
                    ends.push((i, j));
                    names.push((self.probes[i].clone(), self.probes[j].clone()));
                }
            }
        }
        (ends, names)
    }
}

fn mesh_axis_from(all_probes: &[ProbeConfig], family: Family) -> MeshAxis {
    // Every view lists Metros in this order: grouped by continent.
    let groups = order::groups(all_probes);
    let probes: Vec<String> = groups.iter().flat_map(|g| g.probes.clone()).collect();
    let in_mesh: HashSet<String> = all_probes
        .iter()
        .filter(|p| family == Family::Ipv4 || p.ipv6.is_some())
        .map(|p| p.metro.clone())
        .collect();
    MeshAxis {
        groups,
        probes,
        in_mesh,
    }
}

/// A running Controller. Cheap to clone; clones share everything.
#[derive(Clone)]
pub struct Controller {
    inner: Arc<Inner>,
}

/// In-memory ingest bookkeeping: each Probe's cursor and last successful
/// pull. Both are loaded once at startup and updated after a pull's data is
/// stored; [`Controller::checkpoint_ingest`] writes the dirty entries to
/// ClickHouse in batched checkpoints rather than on every export.
#[derive(Default)]
struct IngestState {
    cursors: HashMap<String, String>,
    dirty_cursors: HashSet<String>,
    pulls: HashMap<String, i64>,
    dirty_pulls: HashSet<String>,
    /// Per-Probe early-trace outbox cursors, additive with the Window
    /// cursors and checkpointed in the same batched writes.
    outbox_cursors: HashMap<String, String>,
    dirty_outbox_cursors: HashSet<String>,
    /// Clock time of the last successful checkpoint (or startup).
    last_checkpoint_at: i64,
}

struct Inner {
    config: ControllerConfig,
    store: Store,
    transport: Arc<dyn AgentTransport>,
    clock: Arc<dyn Clock>,
    ingest: std::sync::Mutex<IngestState>,
    /// Posts webhook messages and the heartbeat.
    http: reqwest::Client,
    /// The Cloud interface, if this Controller manages a fleet.
    cloud: Option<Arc<dyn cloud::Cloud>>,
    fleet: std::sync::RwLock<fleet::FleetState>,
    /// Queue and limits of the path traces (Primary only).
    traces: traces::Gate,
    /// The Pairs that were red or Unreachable in the last Window judged for
    /// Transitions, and that Window. In memory only (see
    /// [`Controller::record_transitions`]).
    alarming: std::sync::Mutex<Option<(i64, HashSet<transitions::PairKey>)>>,
    /// Serialises ingest checkpoints so a periodic one cannot write an older
    /// cursor after a shutdown/upgrade checkpoint wrote a newer one.
    checkpoint_lock: tokio::sync::Mutex<()>,
    /// Cached read models (Matrix, Problems, Pair, Episodes, Baselines):
    /// data-epoch or day-cache freshness with single-flight coalescing and
    /// bounded memory.
    read_cache: cache::ReadCache,
    /// Data-change broadcasts so a background warm cancels an in-flight
    /// load only when the changed data can affect that load's own key.
    change_tx: tokio::sync::broadcast::Sender<cache::DataChange>,
    /// The day-range combinations a viewer has asked for recently, worth
    /// warming in the background.
    day_cache: episodes::DayCache,
    /// Last day-warm duration and the earliest clock time the next one may
    /// start, so background day warming stays within a bounded duty cycle.
    day_warm: std::sync::Mutex<DayWarmState>,
    /// One background current-view warm run at a time.
    warming: std::sync::atomic::AtomicBool,
    /// One background 24h warm item at a time, independent of `warming` so a
    /// long day warm does not block warming the next Window's Matrix/Problems.
    day_warming: std::sync::atomic::AtomicBool,
    /// Serialises manual Silence creation and lifting so the one-active
    /// check and the write are atomic within this Controller process.
    silence_lock: tokio::sync::Mutex<()>,
    /// Serialises threshold edits with the delivery pass they trigger.
    alert_settings_lock: tokio::sync::Mutex<()>,
    /// Serialises webhook delivery passes (and the evaluator's publication
    /// of new queue rows with open-Alert state) so concurrent rounds and UI
    /// edits cannot send the same queued notification twice or cancel a new
    /// notification against stale open-Alert state.
    delivery_lock: tokio::sync::Mutex<()>,
}

/// What one collection round did for one Probe.
#[derive(Debug)]
pub struct ProbeCollection {
    pub metro: String,
    /// Windows stored, or why the pull failed (the cursor is then unchanged).
    pub result: Result<usize, String>,
}

/// One Probe's successful pull, before the round's batched companion writes
/// and in-memory cursor advance.
struct PulledProbe {
    metro: String,
    windows: Vec<Window>,
    cursor: String,
    now: i64,
}

/// How many times the last day warm's duration the background warmer waits
/// before starting another day warm.
const DAY_WARM_DUTY_FACTOR: i64 = 4;

/// The shortest duration recorded for a day warm, so even a load that
/// finishes inside one clock second leaves a short quiet gap before another.
const DAY_WARM_MIN_DURATION_SECS: i64 = 1;

/// Duty-cycle bookkeeping for background 24h warming. The warmer runs at
/// most one day item at a time (the outer `warming` flag serialises runs)
/// and waits at least four times the previous day load's duration before
/// starting the next one.
#[derive(Default)]
struct DayWarmState {
    last_duration_secs: i64,
    next_allowed_at: i64,
}

/// Clears an atomic "a background warm run is active" flag on drop, even if
/// the future is dropped (as a cancelled warm item does).
struct WarmingGuard<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for WarmingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

impl DayWarmState {
    fn may_start(&self, now: i64) -> bool {
        now >= self.next_allowed_at
    }

    /// Record a day warm that started at `started` and ended (finished,
    /// failed or was cancelled) at `finished`, measured by the Controller's
    /// Clock.
    fn record(&mut self, started: i64, finished: i64) {
        let duration = finished
            .saturating_sub(started)
            .max(DAY_WARM_MIN_DURATION_SECS);
        self.last_duration_secs = duration;
        self.next_allowed_at =
            finished.saturating_add(duration.saturating_mul(DAY_WARM_DUTY_FACTOR));
    }
}

/// Runs one background warm item, dropping its future (and so cancelling an
/// in-flight load and any chunk tasks it owns) only if a data change that
/// can affect `key` arrives first. A collection that stores a newer Window
/// leaves an older Window's in-flight Matrix, Problems or day load running
/// to completion so its answer can be cached instead of restarting cold.
async fn warm_item<F: std::future::Future>(
    rx: &mut tokio::sync::broadcast::Receiver<cache::DataChange>,
    key: &cache::ReadKey,
    fut: F,
) -> Option<F::Output> {
    tokio::pin!(fut);
    loop {
        tokio::select! {
            biased;
            out = &mut fut => return Some(out),
            event = rx.recv() => match event {
                Ok(change) if key.changed_by(change) => return None,
                Ok(_) => {}
                // Dropped events make cancellation conservative: a warm
                // item is cheaper to restart than a long stale read.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => return None,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    return Some(fut.await);
                }
            },
        }
    }
}

impl Controller {
    /// Connects to ClickHouse and creates the schema if needed.
    pub async fn start(
        config: ControllerConfig,
        transport: Arc<dyn AgentTransport>,
        clock: Arc<dyn Clock>,
    ) -> anyhow::Result<Self> {
        Self::start_inner(config, transport, clock, None).await
    }

    /// Like [`Self::start`], with a Cloud interface for the fleet
    /// (`[fleet]`, see [`fleet`]). Starts from the fleet last stored; call
    /// [`Self::reconcile_fleet`] (or [`Self::run_fleet`]) to update it.
    pub async fn start_with_cloud(
        config: ControllerConfig,
        transport: Arc<dyn AgentTransport>,
        clock: Arc<dyn Clock>,
        cloud: Arc<dyn cloud::Cloud>,
    ) -> anyhow::Result<Self> {
        Self::start_inner(config, transport, clock, Some(cloud)).await
    }

    async fn start_inner(
        config: ControllerConfig,
        transport: Arc<dyn AgentTransport>,
        clock: Arc<dyn Clock>,
        cloud: Option<Arc<dyn cloud::Cloud>>,
    ) -> anyhow::Result<Self> {
        let scope = query::QueryScope::background(query::QueryOrigin::Cli, None);
        query::in_scope(
            scope,
            Self::start_inner_unscoped(config, transport, clock, cloud),
        )
        .await
    }

    async fn start_inner_unscoped(
        config: ControllerConfig,
        transport: Arc<dyn AgentTransport>,
        clock: Arc<dyn Clock>,
        cloud: Option<Arc<dyn cloud::Cloud>>,
    ) -> anyhow::Result<Self> {
        let store = Store::open(&config.clickhouse).await?;
        transitions::prepare(&store, config.primary).await?;
        alerts::prepare(&store, config.primary).await?;
        history::prepare(&store).await?;
        health::prepare(&store).await?;
        pair::prepare(&store).await?;
        traces::prepare(&store).await?;
        fleet::prepare(&store).await?;
        rebuild::prepare(&store).await?;
        inventory::prepare(&store).await?;
        if config.primary
            && let Err(e) = silence::expire_stale_ops(&store, clock.now()).await
        {
            eprintln!("pingmesh controller: expiring stale operation Silences: {e:#}");
        }
        // Load the ingest checkpoints once; normal operation uses memory.
        let cursors = fleet::cursors(&store).await?;
        let pulls = fleet::last_pulls(&store).await?;
        let outbox_cursors = Controller::outbox_cursors(&store).await?;
        let checkpoint_at = clock.now();
        // Start from the Inventory last seen; the first round reads it again.
        let (metros, known) = match config.fleet.inventory {
            config::InventorySource::Csv => {
                let metros = inventory::stored_metros(&store).await?;
                let known = fleet::load(&store, &metros).await?;
                (metros, known)
            }
            config::InventorySource::Vultr if cloud.is_some() => {
                let known = fleet::load(&store, &config.fleet.metros).await?;
                (config.fleet.metros.clone(), known)
            }
            config::InventorySource::Vultr => (config.fleet.metros.clone(), Vec::new()),
        };
        Ok(Self {
            inner: Arc::new(Inner {
                config,
                store,
                transport,
                clock,
                http: reqwest::Client::builder()
                    .timeout(Duration::from_secs(10))
                    .build()?,
                cloud,
                traces: Default::default(),
                alarming: Default::default(),
                checkpoint_lock: tokio::sync::Mutex::new(()),
                ingest: std::sync::Mutex::new(IngestState {
                    cursors,
                    pulls,
                    outbox_cursors,
                    last_checkpoint_at: checkpoint_at,
                    ..Default::default()
                }),
                read_cache: cache::ReadCache::default(),
                change_tx: tokio::sync::broadcast::channel(1024).0,
                day_cache: Default::default(),
                day_warm: std::sync::Mutex::new(DayWarmState::default()),
                warming: std::sync::atomic::AtomicBool::new(false),
                day_warming: std::sync::atomic::AtomicBool::new(false),
                silence_lock: tokio::sync::Mutex::new(()),
                alert_settings_lock: tokio::sync::Mutex::new(()),
                delivery_lock: tokio::sync::Mutex::new(()),
                fleet: std::sync::RwLock::new(fleet::FleetState {
                    metros,
                    probes: known,
                    ..Default::default()
                }),
            }),
        })
    }

    pub fn config(&self) -> &ControllerConfig {
        &self.inner.config
    }

    pub(crate) fn bump_data_epoch(&self) {
        self.inner.read_cache.invalidate();
        let _ = self.inner.change_tx.send(cache::DataChange::Structural);
    }

    /// A Window starting at `from_start` was stored or re-stored. Clear only
    /// the cached read models whose answer that Window can change (an
    /// ordinary newer Window leaves older Windows' Matrix, Problems,
    /// Baselines and day answers cached) and broadcast the change to the
    /// background warmer.
    pub(crate) fn invalidate_windows_from(&self, from_start: i64) {
        self.inner.read_cache.invalidate_windows(from_start);
        let _ = self
            .inner
            .change_tx
            .send(cache::DataChange::Windows { from_start });
    }

    /// What the read-model cache is holding and how often it has served a
    /// request or coalesced one: for tests and operators.
    pub fn cache_stats(&self) -> cache::CacheStats {
        self.inner.read_cache.stats()
    }

    /// Warm the deliberately small default current working set: the
    /// IPv4/TCP current Matrix and Triage (Problems) models, plus any other
    /// Mesh/protocol Episodes combination a viewer asked for within the last
    /// [`episodes::DAY_WARM_RECENCY_SECS`] (10 minutes). It never warms the
    /// Cartesian product of families, protocols and historical Windows, and
    /// it never warms the 24h view without a recent viewer request.
    ///
    /// Current-view warming and day warming are guarded separately and run
    /// one item of each kind at a time, so a long 24h warm left running
    /// from an earlier call does not stop a later call from warming the
    /// new Window's default Matrix and Problems. Each warm loads through the
    /// same coalescing read cache as an interactive request: an in-flight
    /// warm is shared rather than duplicated, each background item yields
    /// before starting so an interactive request can take its turn, and only
    /// a data change that can affect the item's own key drops its in-flight
    /// load future (cancelling its ClickHouse read and chunk tasks). A day
    /// warm also waits at least four times the previous day load's duration
    /// after it finishes, does not start while an interactive day load for
    /// the same key is already in flight, and picks the least recently warmed
    /// recent combination first so one viewer's combination cannot starve the
    /// others. Called after each collection round and once at startup;
    /// exposed for the bounded latency benchmark and operator diagnostics.
    pub async fn warm_current_views(&self) {
        let scope = query::QueryScope::background(query::QueryOrigin::Warm, None);
        query::in_scope(scope, async {
            self.warm_default_current_views().await;
            self.warm_recent_day_view().await;
        })
        .await;
    }

    /// The default IPv4/TCP current Matrix and Problems, guarded so only one
    /// current-view warm run executes at a time.
    async fn warm_default_current_views(&self) {
        use std::sync::atomic::Ordering;
        if self.inner.warming.swap(true, Ordering::AcqRel) {
            return;
        }
        let _running = WarmingGuard(&self.inner.warming);

        let clock = self.inner.clock.as_ref();
        let window = self.current_window();
        let family = Family::Ipv4;
        let protocol = Protocol::Tcp;
        let items = [
            (
                cache::ReadKey::Matrix {
                    family,
                    protocol,
                    window,
                },
                "Matrix",
            ),
            (
                cache::ReadKey::Problems {
                    family,
                    protocol,
                    window,
                },
                "Triage view",
            ),
        ];
        for (index, (key, label)) in items.into_iter().enumerate() {
            if index > 0 {
                // Let an interactive request that is ready to run take its
                // turn before the next background warm item starts.
                tokio::task::yield_now().await;
            }
            if self.inner.read_cache.contains(&key, clock) {
                continue;
            }

            // Subscribe only now, so an earlier change (already reflected in
            // the cache) cannot cancel a load that is about to read the new
            // data, and a later change affecting this key cancels it.
            let mut change_rx = self.inner.change_tx.subscribe();
            let result = warm_item(&mut change_rx, &key, async {
                match key {
                    cache::ReadKey::Matrix { .. } => {
                        self.matrix_at(family, protocol, window).await.map(|_| ())
                    }
                    cache::ReadKey::Problems { .. } => {
                        self.problems_at(family, protocol, window).await.map(|_| ())
                    }
                    _ => unreachable!("only Matrix and Problems are default warm items"),
                }
            })
            .await;
            match result {
                Some(Ok(())) => {}
                Some(Err(e)) => {
                    eprintln!("pingmesh controller: warming the {label}: {e:#}")
                }
                None => break,
            }
        }
    }

    /// At most one recent 24h combination's current-Window day view, guarded
    /// so only one day warm runs at a time. The fairness order from
    /// [`episodes::DayCache::warm_combos`] rotates among the combinations a
    /// viewer asked for recently; the duty cycle normally allows only one
    /// per run.
    async fn warm_recent_day_view(&self) {
        use std::sync::atomic::Ordering;
        if self.inner.day_warming.swap(true, Ordering::AcqRel) {
            return;
        }
        let _running = WarmingGuard(&self.inner.day_warming);

        let clock = self.inner.clock.as_ref();
        let window = self.current_window();
        let now = clock.now();
        let combos = self
            .inner
            .day_cache
            .warm_combos(now, episodes::DAY_WARM_RECENCY_SECS);
        if combos.is_empty() {
            return;
        }
        if !self.inner.day_warm.lock().unwrap().may_start(now) {
            return;
        }
        for (family, protocol) in combos {
            if !self.inner.day_warm.lock().unwrap().may_start(clock.now()) {
                break;
            }
            let key = cache::ReadKey::Episodes {
                family,
                protocol,
                window,
            };
            if self.inner.read_cache.contains(&key, clock) {
                continue;
            }
            if self.inner.read_cache.has_inflight(&key) {
                // An interactive viewer's day load is already running: do not
                // start a background load beside or instead of it.
                continue;
            }
            // Let an interactive request that is ready to run take its turn
            // before the background day warm starts.
            tokio::task::yield_now().await;
            if self.inner.read_cache.contains(&key, clock)
                || self.inner.read_cache.has_inflight(&key)
            {
                continue;
            }

            // Subscribe only now, so an earlier change (already reflected in
            // the cache) cannot cancel a load that is about to read the new
            // data, and a later change affecting this key cancels it.
            let mut change_rx = self.inner.change_tx.subscribe();
            let started_at = clock.now();
            let result = warm_item(&mut change_rx, &key, async {
                self.episodes_over_day_warm(family, protocol, window)
                    .await
                    .map(|_| ())
            })
            .await;
            let finished_at = clock.now();
            self.inner
                .day_warm
                .lock()
                .unwrap()
                .record(started_at, finished_at);
            self.inner
                .day_cache
                .mark_warmed(family, protocol, finished_at);
            if let Some(Err(e)) = result {
                eprintln!("pingmesh controller: warming the 24h view: {e:#}");
            }
            // One day warm per run: the duty cycle charges the next slot and
            // the next run picks the least recently warmed combination.
            break;
        }
    }

    /// One collection round: pulls every Probe at once, each with its own
    /// in-memory cursor, stores its Windows, then advances its cursor after
    /// the round's batched `received_windows` and `probe_health` writes
    /// succeed. A Probe that fails leaves its cursor alone and does not
    /// affect the others. Cursors and last-pull times are checkpointed in
    /// batches when due ([`Self::checkpoint_ingest`]). On the Primary, the
    /// round ends by queueing traces of fresh loss, then evaluating and
    /// delivering Alerts, then recording Transitions
    /// ([`Self::record_transitions`]): what people wait for goes first.
    pub async fn collect_once(&self) -> Vec<ProbeCollection> {
        let scope = query::QueryScope::background(query::QueryOrigin::Collector, None);
        query::in_scope(scope, self.collect_once_inner()).await
    }

    async fn collect_once_inner(&self) -> Vec<ProbeCollection> {
        let probes = self.probes();
        let scope = query::QueryScope::current()
            .unwrap_or_else(|| query::QueryScope::background(query::QueryOrigin::Collector, None));
        let mut tasks = tokio::task::JoinSet::new();
        for (i, probe) in probes.iter().cloned().enumerate() {
            let this = self.clone();
            let task_scope = scope.clone();
            tasks.spawn(async move {
                query::in_scope(task_scope, async move {
                    let result = this.pull_probe(&probe).await;
                    (i, probe.metro, result)
                })
                .await
            });
        }
        let mut done: Vec<_> = tasks.join_all().await;
        done.sort_by_key(|(i, _, _)| *i);

        let mut outcomes: Vec<(String, Result<usize, String>)> = probes
            .iter()
            .map(|p| (p.metro.clone(), Err("collection did not run".to_string())))
            .collect();
        let mut pulled = Vec::new();
        let mut pulled_indices = Vec::new();
        for (i, metro, result) in done {
            match result {
                Ok(p) => {
                    pulled_indices.push(i);
                    pulled.push(p);
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    eprintln!("pingmesh controller: pulling {metro}: {msg}");
                    outcomes[i] = (metro, Err(msg));
                }
            }
        }
        // received_windows and probe_health are both one row per Window;
        // write all Probes of this round in one statement per table. The
        // views read them after the round, so batching within the round
        // does not delay freshness.
        if self.config().primary {
            self.observe_trace_coverage(&pulled);
        }
        let results = self.finish_pulled_batch(&pulled).await;
        for (idx, result) in pulled_indices.into_iter().zip(results) {
            let metro = outcomes[idx].0.clone();
            if let Err(msg) = &result {
                eprintln!("pingmesh controller: pulling {metro}: {msg}");
            }
            outcomes[idx] = (metro, result);
        }

        // Early traces live in a separate Agent outbox. Only the Primary
        // pulls/ingests them, after Window storage and companion writes are
        // settled, and an outbox failure never changes the Window outcomes
        // or cursors above.
        if let Some(role) = self.primary_role() {
            self.pull_early_traces(&role, &probes).await;
        }

        self.checkpoint_ingest_if_due().await;

        match self.roll_up_hours().await {
            Ok(true) => self.bump_data_epoch(),
            Ok(false) => {}
            Err(e) => eprintln!("pingmesh controller: rolling up hours: {e:#}"),
        }
        // Alerts first: they do not need the Transitions, whose eight Matrix
        // reads would only make them later.
        if let Some(role) = self.primary_role() {
            let alert_scope = || query::QueryScope::background(query::QueryOrigin::Alert, None);
            if let Err(e) = query::in_scope(alert_scope(), self.evaluate_alerts(&role)).await {
                eprintln!("pingmesh controller: judging Alerts: {e:#}");
            }
            if let Err(e) = query::in_scope(alert_scope(), self.deliver_alerts(&role)).await {
                eprintln!("pingmesh controller: delivering Alerts: {e:#}");
            }
            let transition_scope =
                || query::QueryScope::background(query::QueryOrigin::Transition, None);
            if let Err(e) =
                query::in_scope(transition_scope(), self.record_transitions(&role)).await
            {
                eprintln!("pingmesh controller: recording Transitions: {e:#}");
            }
        }
        outcomes
            .into_iter()
            .map(|(metro, result)| ProbeCollection { metro, result })
            .collect()
    }

    /// One Probe's successful pull, with its Windows already stored in
    /// `windows` and `lost_pings` and any late-window rollups done. Its
    /// `received_windows`, `probe_health`, in-memory cursor and last-pull
    /// time are committed by [`Self::finish_pulled_batch`].
    async fn pull_probe(&self, probe: &ProbeConfig) -> anyhow::Result<PulledProbe> {
        let store = &self.inner.store;
        let since = self.cursor_for(&probe.metro);
        let stream = self.inner.transport.export(probe, since.as_deref()).await?;
        let (windows, cursor) = parse_export(&probe.metro, &stream)?;
        let from_start = windows.iter().map(|w| w.start).min();
        let insert_result = store.insert_windows(&windows).await;
        if insert_result.is_err() {
            // A failed multi-batch insert may have committed an earlier
            // batch; clear every cached view it could have changed.
            if let Some(from_start) = from_start {
                self.invalidate_windows_from(from_start);
            }
            insert_result?;
        }
        if let Some(from_start) = from_start {
            // Stored pair data changed: clear the data-epoch read models at
            // once, before any further write can fail, and drop only the day
            // views whose range includes this Window.
            self.invalidate_windows_from(from_start);
        }
        if let Err(e) = pair::store_lost_pings(store, &windows).await {
            if let Some(from_start) = from_start {
                self.invalidate_windows_from(from_start);
            }
            return Err(e);
        }
        let rolled = self.roll_up_late_windows(&probe.metro, &windows).await;
        if let Some(from_start) = from_start {
            // A late Window may have re-rolled its hour in windows_hourly, or
            // a failed companion/rollup write may have left part of it
            // changed; clear any data-epoch read cached in the middle of this
            // collection. Unaffected past day views stay cached.
            self.invalidate_windows_from(from_start);
        }
        rolled?;
        Ok(PulledProbe {
            metro: probe.metro.clone(),
            windows,
            cursor,
            now: self.inner.clock.now(),
        })
    }

    /// Batches the companion rows for a round's successful pulls and then
    /// advances their in-memory ingest state. If either batch write fails,
    /// the affected Probes stay at their old cursors so the next pull
    /// refetches them (duplicate Windows are replaced in place).
    async fn finish_pulled_batch(&self, pulled: &[PulledProbe]) -> Vec<Result<usize, String>> {
        if pulled.is_empty() {
            return Vec::new();
        }
        let store = &self.inner.store;
        let receipts: Vec<(String, i64)> = pulled
            .iter()
            .flat_map(|p| {
                p.windows
                    .iter()
                    .map(|w| (p.metro.clone(), w.start))
                    .collect::<Vec<_>>()
            })
            .collect();
        let from_start = pulled
            .iter()
            .flat_map(|p| p.windows.iter().map(|w| w.start))
            .min();
        let mut companions_changed = false;
        let mut batch_error = None;
        if !receipts.is_empty() {
            match store.insert_received_windows(&receipts).await {
                Ok(()) => companions_changed = true,
                Err(e) => batch_error = Some(format!("storing received Windows: {e:#}")),
            }
        }
        if batch_error.is_none() {
            let health_windows = pulled.iter().flat_map(|p| p.windows.iter());
            match health::store_health(store, health_windows).await {
                Ok(()) => companions_changed = true,
                Err(e) => batch_error = Some(format!("storing Probe health: {e:#}")),
            }
        }
        // The companion rows (`received_windows` and `probe_health`) just
        // changed too. A reader that arrived between `pull_probe` and this
        // commit has cached a Matrix or Problems model without them; clear
        // those data-epoch models now, even when a later companion write
        // failed after an earlier one succeeded, so it cannot stay stale for
        // the new epoch. Day views whose range includes one of these Windows
        // are dropped as well.
        if companions_changed && let Some(from_start) = from_start {
            self.invalidate_windows_from(from_start);
        }
        if let Some(msg) = batch_error {
            return pulled.iter().map(|_| Err(msg.clone())).collect();
        }
        pulled
            .iter()
            .map(|p| {
                self.commit_probe_success(&p.metro, &p.cursor, p.now);
                Ok(p.windows.len())
            })
            .collect()
    }

    /// One Probe's pull and store, used by Agent upgrade verification. It
    /// commits the in-memory cursor and last-pull time after the companion
    /// writes succeed; the upgrade command checkpoints at the end.
    async fn collect_probe(&self, probe: &ProbeConfig) -> anyhow::Result<usize> {
        let pulled = self.pull_probe(probe).await?;
        self.finish_pulled_batch(std::slice::from_ref(&pulled))
            .await
            .into_iter()
            .next()
            .unwrap_or_else(|| Err("no pull result".to_string()))
            .map_err(anyhow::Error::msg)
    }

    /// This Controller's in-memory cursor for `metro`, if it has one.
    fn cursor_for(&self, metro: &str) -> Option<String> {
        self.inner
            .ingest
            .lock()
            .unwrap()
            .cursors
            .get(metro)
            .cloned()
    }

    /// A snapshot of the in-memory cursors and last successful pulls, as
    /// the Probe list reads them.
    pub(crate) fn ingest_snapshot(&self) -> (HashMap<String, String>, HashMap<String, i64>) {
        let state = self.inner.ingest.lock().unwrap();
        (state.cursors.clone(), state.pulls.clone())
    }

    /// Advances one Probe's in-memory cursor and last-pull time after its
    /// Windows and companion rows were stored.
    fn commit_probe_success(&self, metro: &str, cursor: &str, now: i64) {
        let mut state = self.inner.ingest.lock().unwrap();
        state.cursors.insert(metro.to_string(), cursor.to_string());
        state.dirty_cursors.insert(metro.to_string());
        state.pulls.insert(metro.to_string(), now);
        state.dirty_pulls.insert(metro.to_string());
    }

    /// Writes every dirty in-memory cursor and last-pull time to ClickHouse,
    /// one batched INSERT per table. Called periodically by the collector
    /// and on graceful shutdown; a crash loses only the updates since the
    /// last checkpoint, and the next pull refetches those Windows.
    pub async fn checkpoint_ingest(&self) -> anyhow::Result<()> {
        let _checkpoint = self.inner.checkpoint_lock.lock().await;
        let now = self.inner.clock.now();
        let (cursor_rows, pull_rows, outbox_rows) = {
            let mut state = self.inner.ingest.lock().unwrap();
            let cursor_rows: Vec<(String, String)> = state
                .dirty_cursors
                .iter()
                .filter_map(|m| state.cursors.get(m).map(|c| (m.clone(), c.clone())))
                .collect();
            let pull_rows: Vec<(String, i64)> = state
                .dirty_pulls
                .iter()
                .filter_map(|m| state.pulls.get(m).map(|t| (m.clone(), *t)))
                .collect();
            let outbox_rows: Vec<(String, String)> = state
                .dirty_outbox_cursors
                .iter()
                .filter_map(|m| {
                    state
                        .outbox_cursors
                        .get(m)
                        .map(|c| (m.clone(), c.clone()))
                })
                .collect();
            state.dirty_cursors.clear();
            state.dirty_pulls.clear();
            state.dirty_outbox_cursors.clear();
            (cursor_rows, pull_rows, outbox_rows)
        };
        let mut failed = false;
        if !cursor_rows.is_empty()
            && let Err(e) = self.inner.store.insert_cursors(&cursor_rows).await
        {
            failed = true;
            let mut state = self.inner.ingest.lock().unwrap();
            for (metro, _) in &cursor_rows {
                state.dirty_cursors.insert(metro.clone());
            }
            eprintln!("pingmesh controller: checkpointing cursors: {e:#}");
        }
        if !pull_rows.is_empty()
            && let Err(e) = fleet::record_pulls(&self.inner.store, &pull_rows).await
        {
            failed = true;
            let mut state = self.inner.ingest.lock().unwrap();
            for (metro, _) in &pull_rows {
                state.dirty_pulls.insert(metro.clone());
            }
            eprintln!("pingmesh controller: checkpointing last pulls: {e:#}");
        }
        if !outbox_rows.is_empty()
            && let Err(e) = Controller::insert_outbox_cursors(&self.inner.store, &outbox_rows).await
        {
            failed = true;
            let mut state = self.inner.ingest.lock().unwrap();
            for (metro, _) in &outbox_rows {
                state.dirty_outbox_cursors.insert(metro.clone());
            }
            eprintln!("pingmesh controller: checkpointing early-trace cursors: {e:#}");
        }
        if failed {
            anyhow::bail!("writing ingest checkpoints failed");
        }
        self.inner.ingest.lock().unwrap().last_checkpoint_at = now;
        Ok(())
    }

    /// Checkpoints the ingest state when the configured interval has passed
    /// since the last successful checkpoint.
    async fn checkpoint_ingest_if_due(&self) {
        let interval = self.inner.config.collector.checkpoint_interval_secs;
        let now = self.inner.clock.now();
        let due = {
            let state = self.inner.ingest.lock().unwrap();
            now.saturating_sub(state.last_checkpoint_at) >= interval as i64
        };
        if due && let Err(e) = self.checkpoint_ingest().await {
            eprintln!("pingmesh controller: {e:#}");
        }
    }

    /// Runs [`Self::collect_once`] every `collector.interval_secs`, forever.
    pub async fn run_collector(self) {
        let mut tick = tokio::time::interval(Duration::from_secs(
            self.inner.config.collector.interval_secs.max(1),
        ));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            self.collect_once().await;
            // Traces take seconds each: run them beside the next rounds
            // (not inside `collect_once`, which stays quick and exact).
            let this = self.clone();
            tokio::spawn(async move {
                let scope = query::QueryScope::background(query::QueryOrigin::Collector, None);
                query::in_scope(scope, this.trace_round()).await;
            });
            let this = self.clone();
            tokio::spawn(async move {
                let scope = query::QueryScope::background(query::QueryOrigin::Warm, None);
                query::in_scope(scope, this.warm_current_views()).await;
            });
        }
    }

    /// The arrival grace, in seconds: how long after a Window ends the
    /// Matrix waits before showing it: `collector.interval_secs` +
    /// `ssh.command_timeout_secs` + [`ARRIVAL_GRACE_EXTRA_SECS`] (30 s by
    /// default). A round starts at most one interval after the Window ends,
    /// and a pull that succeeds finishes within the command timeout (a
    /// longer one is killed and counts as a failure), so by then a Probe
    /// whose pulls work has delivered it and only a Probe that really went
    /// silent shows Stale. (A grace shorter than the timeout would show
    /// Stale for a slow pull that then succeeds.)
    /// Without it, every row would be Stale for up to one collector
    /// interval after each minute boundary.
    pub fn arrival_grace_secs(&self) -> i64 {
        (self.inner.config.collector.interval_secs + self.inner.config.ssh.command_timeout_secs)
            as i64
            + ARRIVAL_GRACE_EXTRA_SECS
    }

    /// Start of the current Window: the latest Window that ended at least
    /// the arrival grace ([`Self::arrival_grace_secs`]) ago by the Clock.
    pub fn current_window(&self) -> i64 {
        let settled = self.inner.clock.now() - self.arrival_grace_secs();
        settled.div_euclid(WINDOW_SECS) * WINDOW_SECS - WINDOW_SECS
    }

    /// The Matrix of one Mesh and protocol in the current Window.
    pub async fn matrix(&self, family: Family, protocol: Protocol) -> anyhow::Result<Matrix> {
        self.matrix_at(family, protocol, self.current_window())
            .await
    }

    /// The Matrix of one Mesh and protocol in the Window at `window_start`.
    ///
    /// Cached until the data epoch changes (see [`cache`]) and coalesced
    /// with concurrent requests for the same Mesh, protocol and Window. A
    /// stored Window, Rebuild, fleet or rollup change clears it at once.
    pub async fn matrix_at(
        &self,
        family: Family,
        protocol: Protocol,
        window_start: i64,
    ) -> anyhow::Result<Matrix> {
        let key = cache::ReadKey::Matrix {
            family,
            protocol,
            window: window_start,
        };
        let cached = self
            .inner
            .read_cache
            .get_or_load(key, self.inner.clock.as_ref(), || async {
                Ok(cache::Cached::Matrix(Arc::new(
                    self.matrix_at_uncached(family, protocol, window_start)
                        .await?,
                )))
            })
            .await?;
        match cached {
            cache::Cached::Matrix(matrix) => Ok((*matrix).clone()),
            _ => unreachable!("a Matrix key holds a Matrix"),
        }
    }

    async fn matrix_at_uncached(
        &self,
        family: Family,
        protocol: Protocol,
        window_start: i64,
    ) -> anyhow::Result<Matrix> {
        self.matrix_at_uncached_bounded(family, protocol, window_start, None)
            .await
    }

    /// The Probe order and the ordered in-Mesh Pairs of one family's Mesh:
    /// what every view derives from the Probe list without reading stored
    /// data. A day read needs only this, not the shown Window's Matrix.
    pub(crate) fn mesh_axis(&self, family: Family) -> MeshAxis {
        mesh_axis_from(&self.probes(), family)
    }

    /// [`Self::matrix_at_uncached`], optionally excluding Windows before
    /// each Metro's automatic-Silence release boundary from loss spans for
    /// Pairs touching it (alert evaluation only; the public Matrix keeps
    /// showing raw measured state).
    pub(crate) async fn matrix_at_uncached_bounded(
        &self,
        family: Family,
        protocol: Protocol,
        window_start: i64,
        boundaries: Option<&BTreeMap<String, i64>>,
    ) -> anyhow::Result<Matrix> {
        let stored = self
            .inner
            .store
            .pairs_in_window(family, protocol, window_start)
            .await?;
        let fresh: HashSet<String> = self
            .inner
            .store
            .sources_with_window(window_start)
            .await?
            .into_iter()
            .collect();
        let by_pair: HashMap<(&str, &str), _> = stored
            .iter()
            .map(|p| ((p.source.as_str(), p.destination.as_str()), p))
            .collect();
        let thresholds = &self.inner.config.thresholds;
        // Each Pair's Baseline restarts at its Probes' last Rebuild.
        let baselines = self.baselines(family, protocol, window_start).await?;
        // Loss is judged over a trailing span of Windows (1 except Payload).
        let loss_windows = i64::from(thresholds.loss_windows(protocol));
        let normal_first = window_start - (loss_windows - 1) * WINDOW_SECS;
        let recent_first = window_start
            - (i64::from(thresholds.loss_recent_windows_for(protocol)).max(1) - 1)
                * WINDOW_SECS;
        let mut loss_sums: HashMap<(String, String), LossSpan> = if loss_windows > 1 {
            self.inner
                .store
                .loss_sums(
                    family,
                    protocol,
                    normal_first,
                    window_start,
                    recent_first,
                )
                .await?
                .into_iter()
                .map(|s| {
                    let span = LossSpan {
                        sent: s.sent,
                        answered: s.answered,
                        windows: s.windows as u32,
                        recent_lost: s.recent_lost,
                    };
                    ((s.source, s.destination), span)
                })
                .collect()
        } else {
            HashMap::new()
        };
        if loss_windows > 1
            && let Some(bounds) = boundaries
        {
            let affected: HashSet<String> = bounds
                .iter()
                .filter(|entry| {
                    let b = *entry.1;
                    b > normal_first && b <= window_start
                })
                .map(|(m, _)| m.clone())
                .collect();
            if !affected.is_empty() {
                let metros: Vec<String> = affected.iter().cloned().collect();
                let rows = self
                    .inner
                    .store
                    .loss_rows_for_metros(
                        family,
                        protocol,
                        normal_first,
                        window_start,
                        &metros,
                    )
                    .await?;
                loss_sums.retain(|(s, d), _| !affected.contains(s) && !affected.contains(d));
                let mut grouped: HashMap<(String, String), Vec<store::LossWindowRow>> =
                    HashMap::new();
                for row in rows {
                    grouped
                        .entry((row.source.clone(), row.destination.clone()))
                        .or_default()
                        .push(row);
                }
                for ((source, destination), rows) in grouped {
                    let bound = [
                        bounds.get(&source).copied(),
                        bounds.get(&destination).copied(),
                    ]
                    .into_iter()
                    .flatten()
                    .max()
                    .unwrap_or(normal_first);
                    let from = bound.max(normal_first);
                    let recent_from = recent_first.max(from);
                    let (mut sent, mut answered, mut windows, mut recent_lost) =
                        (0u64, 0u64, 0u32, 0u64);
                    for row in rows {
                        if row.start < from {
                            continue;
                        }
                        sent += u64::from(row.sent);
                        answered += u64::from(row.answered);
                        windows += 1;
                        if row.start >= recent_from {
                            recent_lost +=
                                u64::from(row.sent.saturating_sub(row.answered.min(row.sent)));
                        }
                    }
                    if windows > 0 {
                        loss_sums.insert(
                            (source, destination),
                            LossSpan {
                                sent,
                                answered,
                                windows,
                                recent_lost,
                            },
                        );
                    }
                }
            }
        }
        let axis = self.mesh_axis(family);
        let groups = axis.groups;
        let probes = axis.probes;
        let in_mesh = axis.in_mesh;
        // Host-suspect and Clock-suspect Probes, in Matrix order, from one
        // read of probe_health for this Window.
        let (mut host_suspect, mut clock_suspect) = self.suspects_at(window_start).await?;
        host_suspect.sort_by_key(|h| probes.iter().position(|p| *p == h.probe));
        clock_suspect.sort_by_key(|c| probes.iter().position(|p| *p == c.probe));
        let rows = probes
            .iter()
            .map(|src| MatrixRow {
                source: src.clone(),
                cells: probes
                    .iter()
                    .map(|dst| {
                        if dst == src {
                            return MatrixCell::own(dst.clone());
                        }
                        if !(in_mesh.contains(src.as_str()) && in_mesh.contains(dst.as_str())) {
                            return MatrixCell::not_applicable(dst.clone());
                        }
                        let pair = (src.as_str(), dst.as_str());
                        MatrixCell::of_pair(
                            dst.clone(),
                            fresh.contains(src),
                            by_pair
                                .get(&pair)
                                .map(|p| (p.sent, p.answered, p.histogram.as_slice())),
                            baselines.of(pair.0, pair.1),
                            loss_sums.get(&(src.clone(), dst.clone())).copied(),
                            thresholds,
                            protocol,
                        )
                    })
                    .collect(),
            })
            .collect();
        Ok(Matrix {
            family,
            protocol,
            window_start,
            probes,
            groups,
            host_suspect,
            clock_suspect,
            rows,
        })
    }

    /// HTTP routes: `GET /` and `GET /matrix` (HTML Matrix), `GET /api/matrix`
    /// (JSON), `GET /map` and `GET /api/map` (the Map, see [`map`]),
    /// `GET /assets/logo` (the configured logo, if any). Other views add
    /// their routes to this.
    pub fn router(&self) -> Router {
        Router::new()
            .route("/", get(matrix_html))
            .route("/matrix", get(matrix_html))
            .route("/api/matrix", get(matrix_json))
            .route("/pair", get(pair_html::page))
            .route("/api/pair", get(pair_html::json))
            .route("/probes", get(probes_page::probes_html))
            .route("/api/probes", get(probes_page::probes_json))
            .route("/api/rebuilds", get(rebuild::rebuilds_json))
            .route("/api/alerts", get(alerts_page::alerts_json))
            .route(html::LOGO_URL, get(logo))
            .merge(map_html::routes())
            .merge(traces_html::routes())
            .merge(problems_html::routes())
            .merge(episodes_html::routes())
            .merge(silence_html::routes())
            .merge(alerts_page::routes())
            .layer(axum::middleware::from_fn_with_state(
                self.clone(),
                alerts_page::banner,
            ))
            .layer(axum::middleware::from_fn_with_state(
                self.config().http.allowed_hosts.clone(),
                origin::require_same_origin,
            ))
            .layer(axum::middleware::from_fn_with_state(
                self.clone(),
                timing::middleware,
            ))
            .layer(axum::middleware::from_fn_with_state(
                self.clone(),
                query::request_middleware,
            ))
            .with_state(self.clone())
    }

    /// Serves [`Self::router`] on `listener` until the task is dropped.
    pub async fn serve(self, listener: tokio::net::TcpListener) {
        if let Err(e) = axum::serve(listener, self.router()).await {
            eprintln!("pingmesh controller: HTTP server: {e}");
        }
    }
}

/// Query of the Matrix endpoints; defaults to the IPv4 Mesh over TCP.
#[derive(Deserialize, Debug, Clone)]
pub struct MatrixQuery {
    pub family: Option<Family>,
    #[serde(default, deserialize_with = "known_protocol::option")]
    pub protocol: Option<Protocol>,
    /// A past Window's start, Unix seconds (see [`navigation`]).
    pub window: Option<String>,
    /// A past Window by UTC time, `YYYY-MM-DDTHH:MM` (see [`navigation`]).
    pub at: Option<String>,
    /// The Pair history range to preserve in HTML navigation.
    pub range: Option<String>,
}

impl MatrixQuery {
    pub fn family(&self) -> Family {
        self.family.unwrap_or(Family::Ipv4)
    }
    pub fn protocol(&self) -> Protocol {
        self.protocol.unwrap_or(Protocol::Tcp)
    }
}

async fn matrix_json(State(c): State<Controller>, Query(q): Query<MatrixQuery>) -> Response {
    let shown = match c.shown_window(q.window.as_deref(), q.at.as_deref()) {
        Ok(shown) => shown,
        Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
    };
    match c
        .matrix_at(q.family(), q.protocol(), shown.window_start)
        .await
    {
        Ok(m) => timing::time_section(timing::Section::Serialize, || axum::Json(m).into_response()),
        Err(e) => read_error::json(&e),
    }
}

async fn matrix_html(State(c): State<Controller>, Query(q): Query<MatrixQuery>) -> Response {
    let history_range = match q.range.as_deref() {
        None => "",
        Some("2h") => "2h",
        Some("24h") => "24h",
        Some(other) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("range must be 2h or 24h, not {other:?}"),
            )
                .into_response();
        }
    };
    let shown = match c.shown_window(q.window.as_deref(), q.at.as_deref()) {
        Ok(shown) => shown,
        Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
    };
    match c
        .matrix_at(q.family(), q.protocol(), shown.window_start)
        .await
    {
        Ok(m) => {
            let page = timing::time_section(timing::Section::Render, || {
                html::render_matrix_page(
                    &m,
                    c.inner.config.web.logo_path.is_some(),
                    &c.inner.config.thresholds,
                    Some(&c.nav(shown)),
                    history_range,
                )
            });
            axum::response::Html(page).into_response()
        }
        Err(e) => read_error::html(&e),
    }
}

async fn logo(State(c): State<Controller>) -> Response {
    let Some(path) = &c.inner.config.web.logo_path else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let content_type = match path.extension().and_then(|e| e.to_str()) {
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        _ => "application/octet-stream",
    };
    match tokio::fs::read(path).await {
        Ok(bytes) => ([(axum::http::header::CONTENT_TYPE, content_type)], bytes).into_response(),
        Err(_) => {
            // Never include the configured path or OS error text.
            read_error::plain(&anyhow::anyhow!("logo unreadable"))
        }
    }
}

/// Parses an export stream from the Probe `metro`: Windows, then exactly
/// one cursor as the last line. Anything else rejects the whole stream,
/// with one exception: what an Agent says about a protocol this build does
/// not know (a Pair's Window, a lost-Ping record) is dropped, and the rest
/// of the stream is read as usual, so a protocol added later is no format
/// bump and no reason to refuse everything else (ADR-0005, ADR-0013).
fn parse_export(metro: &str, stream: &str) -> anyhow::Result<(Vec<Window>, String)> {
    let mut windows = Vec::new();
    let mut cursor = None;
    for (n, line) in stream
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
    {
        if cursor.is_some() {
            bail!("line {}: data after the cursor line", n + 1);
        }
        // Any version this Controller reads (the current one and the one
        // before it); any other rejects the whole stream, cursor unchanged.
        match pingmesh_export::decode_line(line).with_context(|| format!("line {}", n + 1))? {
            ExportLine::Window(mut w) => {
                w.pairs.retain(|p| p.protocol.is_known());
                w.lost_pings.retain(|l| l.protocol.is_known());
                check_window(metro, &mut w).with_context(|| format!("line {}", n + 1))?;
                windows.push(w);
            }
            ExportLine::Cursor { cursor: c } => cursor = Some(c),
        }
    }
    let cursor = cursor.context("export ended without a cursor line (truncated?)")?;
    Ok((windows, cursor))
}

fn check_window(metro: &str, w: &mut Window) -> anyhow::Result<()> {
    if w.metro != metro {
        bail!("Window from {:?} in the export of {metro:?}", w.metro);
    }
    if w.start % WINDOW_SECS != 0 {
        bail!("Window start {} is not minute-aligned", w.start);
    }
    for p in &mut w.pairs {
        if p.answered > p.sent {
            bail!(
                "{} answered Pings for {} sent to {}",
                p.answered,
                p.sent,
                p.dst
            );
        }
        check_sparse(&p.histogram, p.answered)
            .map_err(|e| anyhow::anyhow!("histogram for {}: {e}", p.dst))?;
        // reflected, the direction histograms and a lost Ping's direction
        // are STAMP-only fields; seeing them on another protocol is a
        // malformed export, not an empty value.
        if p.protocol != pingmesh_export::Protocol::Stamp && p.reflected.is_some() {
            bail!(
                "reflected count on a {} Pair to {}",
                p.protocol.as_str(),
                p.dst
            );
        }
        // The two direction histograms are read off the same Pings, so
        // they count the same number of them, and no more than were
        // answered (an answer whose timestamps cannot be read is in the
        // round-trip histogram alone). Refused whole, like a malformed
        // round-trip histogram: an Agent that writes one is broken.
        let readings = sparse_total(&p.forward_histogram);
        if p.protocol != pingmesh_export::Protocol::Stamp
            && (readings > 0 || !p.reverse_histogram.is_empty())
        {
            bail!(
                "one-way delay histograms on a {} Pair to {}",
                p.protocol.as_str(),
                p.dst
            );
        }
        check_sparse(&p.forward_histogram, readings as u32)
            .and_then(|()| check_sparse(&p.reverse_histogram, readings as u32))
            .and_then(|()| {
                if readings > u64::from(p.answered) {
                    Err(format!(
                        "{readings} direction readings for {} answered Pings",
                        p.answered
                    ))
                } else {
                    Ok(())
                }
            })
            .map_err(|e| anyhow::anyhow!("one-way delay histograms for {}: {e}", p.dst))?;
    }
    for l in &w.lost_pings {
        if l.protocol != pingmesh_export::Protocol::Stamp && l.direction.is_some() {
            bail!(
                "loss direction on a {} lost Ping to {}",
                l.protocol.as_str(),
                l.dst
            );
        }
    }
    // The far Probe cannot have reflected more of this session's Pings than
    // were sent, nor fewer than were answered. That count is untrusted
    // metadata, not a structural fault: it can be stale in a Window an Agent
    // buffered while its session's count was unbelievable (or, from an Agent
    // built before the Untrusted fix, in bounds after a duplicate or restart
    // that no longer shows). Drop just that field, log why, and ingest the
    // rest of the export rather than refusing the Probe's whole stream and
    // freezing its cursor. Done in a second pass, after every structural
    // check has passed, so a refused export is never partially rewritten or
    // logged as a recoverable drop on every retry.
    for p in &mut w.pairs {
        if p.protocol == pingmesh_export::Protocol::Stamp
            && let Some(reflected) = p.reflected
            && (reflected < p.answered || reflected > p.sent)
        {
            eprintln!(
                "pingmesh controller: dropping untrusted reflected count {reflected} \
                 for {metro} -> {} ({:?}, {:?}) in Window {}: {} sent, {} answered",
                p.dst, p.family, p.protocol, w.start, p.sent, p.answered
            );
            p.reflected = None;
        }
    }
    Ok(())
}

const USAGE: &str = "usage: pingmesh controller run --config FILE
       pingmesh controller seed-metros --config FILE
       pingmesh controller config-keygen --key-id ID --seed-file FILE
       pingmesh controller publish-config --config FILE --metro METRO --file FILE
       pingmesh controller delete-probe --config FILE --metro METRO
       pingmesh controller rebuild-probe --config FILE [--record-only] --metro METRO
       pingmesh controller upgrade-agents --config FILE [--metro METRO] [--jobs N] [--binary PATH] [--rollback]
       pingmesh controller silence --config FILE --metro METRO --for DURATION --reason TEXT
       pingmesh controller clear-automatic-silence --config FILE --metro METRO --id ID
       pingmesh controller test-alert --config FILE --webhook NAME
       pingmesh controller trace --config FILE --src METRO --dst METRO [--family 4|6]
       pingmesh controller loss-coincidence --config FILE [--since DURATION] [--min-peers N]";

/// Entry point for `pingmesh controller <args...>`; `args` excludes "pingmesh" and "controller".
pub fn cli_main(args: Vec<OsString>) -> ExitCode {
    let args: Vec<String> = match args.into_iter().map(OsString::into_string).collect() {
        Ok(a) => a,
        Err(_) => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let command = match args.as_slice() {
        ["run", "--config", path] => Command::Run(PathBuf::from(path)),
        ["seed-metros", "--config", path] => Command::SeedMetros(PathBuf::from(path)),
        ["config-keygen", rest @ ..] => match flags(rest, &["--key-id", "--seed-file"]) {
            Some(f) => Command::ConfigKeygen(f[0].clone(), PathBuf::from(&f[1])),
            None => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        },
        ["publish-config", rest @ ..] => match flags(rest, &["--config", "--metro", "--file"]) {
            Some(f) => {
                Command::PublishConfig(PathBuf::from(&f[0]), f[1].clone(), PathBuf::from(&f[2]))
            }
            None => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        },
        ["delete-probe", "--config", path, "--metro", metro] => {
            Command::DeleteProbe(PathBuf::from(path), metro.to_string())
        }
        ["rebuild-probe", "--config", path, "--metro", metro] => {
            Command::RebuildProbe(PathBuf::from(path), metro.to_string(), false)
        }
        [
            "rebuild-probe",
            "--config",
            path,
            "--record-only",
            "--metro",
            metro,
        ]
        | [
            "rebuild-probe",
            "--config",
            path,
            "--metro",
            metro,
            "--record-only",
        ]
        | [
            "rebuild-probe",
            "--record-only",
            "--config",
            path,
            "--metro",
            metro,
        ] => Command::RebuildProbe(PathBuf::from(path), metro.to_string(), true),
        ["upgrade-agents", rest @ ..] => match upgrade_agents_flags(rest) {
            Some(f) => Command::UpgradeAgents(f),
            None => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        },
        ["silence", rest @ ..] => {
            match flags(rest, &["--config", "--metro", "--for", "--reason"]) {
                Some(f) => Command::Silence(
                    PathBuf::from(&f[0]),
                    f[1].clone(),
                    f[2].clone(),
                    f[3].clone(),
                ),
                None => {
                    eprintln!("{USAGE}");
                    return ExitCode::from(2);
                }
            }
        }
        ["clear-automatic-silence", rest @ ..] => {
            match flags(rest, &["--config", "--metro", "--id"]) {
                Some(f) => {
                    Command::ClearAutomaticSilence(PathBuf::from(&f[0]), f[1].clone(), f[2].clone())
                }
                None => {
                    eprintln!("{USAGE}");
                    return ExitCode::from(2);
                }
            }
        }
        ["test-alert", rest @ ..] => match flags(rest, &["--config", "--webhook"]) {
            Some(f) => Command::TestAlert(PathBuf::from(&f[0]), f[1].clone()),
            None => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        },
        ["trace", rest @ ..] => {
            let with_family = flags(rest, &["--config", "--src", "--dst", "--family"]);
            let found = with_family
                .clone()
                .map(|f| (f, true))
                .or_else(|| flags(rest, &["--config", "--src", "--dst"]).map(|f| (f, false)));
            let family = match found.as_ref() {
                Some((f, true)) => match f[3].as_str() {
                    "4" => Some(Family::Ipv4),
                    "6" => Some(Family::Ipv6),
                    _ => {
                        eprintln!("{USAGE}");
                        return ExitCode::from(2);
                    }
                },
                _ => None,
            };
            match found {
                Some((f, _)) => {
                    Command::Trace(PathBuf::from(&f[0]), f[1].clone(), f[2].clone(), family)
                }
                None => {
                    eprintln!("{USAGE}");
                    return ExitCode::from(2);
                }
            }
        }
        ["loss-coincidence", rest @ ..] => {
            let mut path = None;
            let mut since = "1h".to_string();
            let mut min_peers = 3u64;
            let mut ok = rest.len() % 2 == 0;
            for pair in rest.chunks(2).filter(|p| p.len() == 2) {
                match pair[0] {
                    "--config" => path = Some(PathBuf::from(pair[1])),
                    "--since" => since = pair[1].to_string(),
                    "--min-peers" => match pair[1].parse() {
                        Ok(n) if n >= 1 => min_peers = n,
                        _ => ok = false,
                    },
                    _ => ok = false,
                }
            }
            match (ok, path) {
                (true, Some(p)) => Command::LossCoincidence(p, since, min_peers),
                _ => {
                    eprintln!("{USAGE}");
                    return ExitCode::from(2);
                }
            }
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let result = tokio::runtime::Runtime::new()
        .map_err(anyhow::Error::from)
        .and_then(|rt| {
            rt.block_on(async {
                match command {
                    Command::Run(path) => run(path).await,
                    Command::SeedMetros(path) => seed_metros(path).await,
                    Command::ConfigKeygen(key_id, seed_file) => config_keygen(&key_id, &seed_file),
                    Command::PublishConfig(path, metro, file) => {
                        publish_config(path, &metro, &file).await
                    }
                    Command::DeleteProbe(path, metro) => delete_probe(path, &metro).await,
                    Command::RebuildProbe(path, metro, false) => rebuild_probe(path, &metro).await,
                    Command::RebuildProbe(path, metro, true) => record_rebuild(path, &metro).await,
                    Command::UpgradeAgents(f) => {
                        upgrade_agents(
                            f.config,
                            f.metro.as_deref(),
                            f.jobs,
                            f.binary.as_deref(),
                            f.rollback,
                        )
                        .await
                    }
                    Command::Silence(path, metro, span, reason) => {
                        silence_probe(path, &metro, &span, &reason).await
                    }
                    Command::ClearAutomaticSilence(path, metro, id) => {
                        clear_automatic_silence_command(path, &metro, &id).await
                    }
                    Command::TestAlert(path, name) => test_alert(path, &name).await,
                    Command::Trace(path, src, dst, family) => {
                        trace_command(path, &src, &dst, family).await
                    }
                    Command::LossCoincidence(path, since, min_peers) => {
                        let span = alerts::parse_duration(&since).map_err(anyhow::Error::msg)?;
                        let config = ControllerConfig::load(&path)?;
                        let controller = start_from_config(config, false).await?;
                        let c = controller.coincidence(span, min_peers).await?;
                        print!("{}", coincidence::render_text(&c));
                        Ok(())
                    }
                }
            })
        });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("pingmesh controller: {e:#}");
            ExitCode::FAILURE
        }
    }
}

enum Command {
    Run(PathBuf),
    SeedMetros(PathBuf),
    /// Key id and path to write the 32-byte hex seed to.
    ConfigKeygen(String, PathBuf),
    /// Config, Metro, input AgentConfig JSON file.
    PublishConfig(PathBuf, String, PathBuf),
    DeleteProbe(PathBuf, String),
    /// The Metro, and whether only to record the Rebuild (`--record-only`).
    RebuildProbe(PathBuf, String, bool),
    UpgradeAgents(UpgradeAgentsFlags),
    /// Config, Metro, duration text, reason.
    Silence(PathBuf, String, String, String),
    /// Config, Metro, exact Silence id.
    ClearAutomaticSilence(PathBuf, String, String),
    /// Config, webhook name.
    TestAlert(PathBuf, String),
    /// Config, the two Metros, and a Mesh to limit it to.
    Trace(PathBuf, String, String, Option<Family>),
    /// Config, how far back, and the least destinations for a host burst.
    LossCoincidence(PathBuf, String, u64),
}

/// Parsed `upgrade-agents` flags.
#[derive(Debug, PartialEq)]
struct UpgradeAgentsFlags {
    config: PathBuf,
    metro: Option<String>,
    jobs: usize,
    /// A binary path on the Controller to install instead of `fleet.agent_binary`
    /// or this Controller's own executable (used by an operator rollback).
    binary: Option<PathBuf>,
    /// Probe-first rollback: clear each Probe's buffered Windows before
    /// installing the older Agent, preserving its config and cursor.
    rollback: bool,
}

/// Parse `upgrade-agents --config FILE [--metro METRO] [--jobs N] [--binary PATH] [--rollback]`
/// in any flag order. Four concurrent Probe upgrades are the deployment default;
/// `--jobs 1` gives the original sequential rollout.
fn upgrade_agents_flags(args: &[&str]) -> Option<UpgradeAgentsFlags> {
    let mut path = None;
    let mut metro = None;
    let mut jobs = upgrade::DEFAULT_UPGRADE_JOBS;
    let mut jobs_seen = false;
    let mut binary = None;
    let mut rollback = false;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--rollback" if !rollback => {
                rollback = true;
                i += 1;
            }
            "--config" if path.is_none() => {
                path = Some(PathBuf::from(args.get(i + 1)?));
                i += 2;
            }
            "--metro" if metro.is_none() => {
                metro = Some(args.get(i + 1)?.to_string());
                i += 2;
            }
            "--binary" if binary.is_none() => {
                binary = Some(PathBuf::from(args.get(i + 1)?));
                i += 2;
            }
            "--jobs" if !jobs_seen => {
                jobs = match args.get(i + 1)?.parse::<usize>() {
                    Ok(n) if n > 0 => n,
                    _ => return None,
                };
                jobs_seen = true;
                i += 2;
            }
            _ => return None,
        }
    }
    Some(UpgradeAgentsFlags {
        config: path?,
        metro,
        jobs,
        binary,
        rollback,
    })
}

/// The values of exactly these `--flag value` pairs, in the order of
/// `names`, whatever order they were given in.
fn flags(args: &[&str], names: &[&str]) -> Option<Vec<String>> {
    if args.len() != names.len() * 2 {
        return None;
    }
    let mut values: Vec<Option<String>> = vec![None; names.len()];
    for pair in args.chunks(2) {
        let i = names.iter().position(|n| *n == pair[0])?;
        if values[i].replace(pair[1].to_string()).is_some() {
            return None;
        }
    }
    values.into_iter().collect()
}

/// Starts the Controller `config` describes: with the Vultr API as its
/// Cloud when its Inventory is the Vultr one and lists Metros (or
/// `with_cloud`). The CSV Inventory never has a Cloud.
async fn start_from_config(
    config: ControllerConfig,
    with_cloud: bool,
) -> anyhow::Result<Controller> {
    let transport = Arc::new(SshTransport::new(config.ssh.clone()));
    if config.fleet.inventory == config::InventorySource::Vultr
        && (with_cloud || config.fleet.is_active())
    {
        let cloud = Arc::new(VultrCloud::from_config(&config.fleet.vultr)?);
        Controller::start_with_cloud(config, transport, Arc::new(SystemClock), cloud).await
    } else {
        Controller::start(config, transport, Arc::new(SystemClock)).await
    }
}

/// `config-keygen`: creates a new Ed25519 signing seed file for
/// `[config_pull]` and prints the matching public key hex to put in
/// `trusted_keys` on both Controllers.
fn config_keygen(key_id: &str, seed_file: &Path) -> anyhow::Result<()> {
    let signer = pingmesh_export::ConfigSigner::generate(key_id)
        .map_err(|e| anyhow::anyhow!("generating signing key: {e}"))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    let mut file = options
        .open(seed_file)
        .with_context(|| format!("creating signing seed {}", seed_file.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(seed_file, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("restricting {}", seed_file.display()))?;
    }
    use std::io::Write;
    writeln!(file, "{}", signer.seed_hex())
        .with_context(|| format!("writing signing seed {}", seed_file.display()))?;
    file.sync_all().ok();
    println!("key_id = {key_id:?}");
    println!("public_key_hex = {:?}", signer.public_key_hex());
    println!(
        "seed_file = {} (keep secret; only the Primary holds it)",
        seed_file.display()
    );
    Ok(())
}

/// `publish-config`: sign one AgentConfig into the canonical config-pull store
/// as the next generation for a Metro. Primary only.
async fn publish_config(config_path: PathBuf, metro: &str, file: &Path) -> anyhow::Result<()> {
    let config = ControllerConfig::load(&config_path)?;
    anyhow::ensure!(
        config.primary,
        "only the Primary may publish a config generation"
    );
    anyhow::ensure!(
        config.config_pull.storage_dir.is_some(),
        "config_pull.storage_dir is not configured"
    );
    let bytes =
        std::fs::read(file).with_context(|| format!("reading AgentConfig {}", file.display()))?;
    let agent_config: pingmesh_export::AgentConfig = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing AgentConfig {}", file.display()))?;
    anyhow::ensure!(
        agent_config.metro == metro,
        "AgentConfig.metro is {:?}, but --metro is {metro:?}",
        agent_config.metro
    );
    let now = SystemClock.now();
    let env = config_pull::publish_from_config(&config, metro, &agent_config, now)
        .map_err(anyhow::Error::msg)?;
    println!(
        "published {} generation {} ({})",
        metro, env.generation, env.payload_sha256
    );
    Ok(())
}

async fn run(config_path: PathBuf) -> anyhow::Result<()> {
    let config = ControllerConfig::load(&config_path)?;
    let bind = config.http.bind;
    let controller = start_from_config(config, false).await?;
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding {bind}"))?;
    eprintln!(
        "pingmesh controller: serving on http://{}",
        listener.local_addr()?
    );
    eprintln!(
        "pingmesh controller: {}",
        if controller.primary_role().is_some() {
            "this is the Primary: it records Transitions and manages the fleet"
        } else {
            "not the Primary: collecting and serving only"
        }
    );
    let pull = controller.config().config_pull.clone();
    if pull.is_enabled() {
        let serves_with_signer = pull.signing_key_file.is_some();
        let signing_key_id = pull.signing_key_id.clone();
        let (addr, task) = config_pull::spawn_configured(pull)
            .await
            .map_err(|e| anyhow::anyhow!("starting config pull HTTPS listener: {e}"))?;
        eprintln!("pingmesh controller: serving signed config pull on https://{addr}");
        if serves_with_signer {
            eprintln!(
                "pingmesh controller: config pull signing enabled (key_id = {:?})",
                signing_key_id.as_deref().unwrap_or("")
            );
        } else {
            eprintln!(
                "pingmesh controller: config pull serving the shared store read-only (no signing key)"
            );
        }
        tokio::spawn(task);
    }
    tokio::spawn(controller.clone().run_collector());
    // Warm the small default working set once after startup, then after
    // each collection round. A cold request during startup still computes
    // its own answer through the same single-flight cache.
    let warmer = controller.clone();
    tokio::spawn(async move { warmer.warm_current_views().await });
    if controller.config().fleet.is_active() {
        tokio::spawn(controller.clone().run_fleet());
    }
    let serving = controller.clone();
    let result = tokio::select! {
        () = serving.serve(listener) => Ok(()),
        r = shutdown_signal() => r.context("waiting for shutdown signal"),
    };
    if let Err(e) = controller.checkpoint_ingest().await {
        eprintln!("pingmesh controller: final ingest checkpoint: {e:#}");
    }
    result
}

/// Waits for the shutdown signal: SIGTERM (systemd's `systemctl stop` and
/// `restart`) or Ctrl-C (SIGINT from a terminal). Both take the same graceful
/// path, checkpointing the in-memory ingest state before exiting.
#[cfg(unix)]
async fn shutdown_signal() -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        r = tokio::signal::ctrl_c() => r,
        _ = terminate.recv() => Ok(()),
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() -> std::io::Result<()> {
    tokio::signal::ctrl_c().await
}

/// `seed-metros`: fills `fleet.metros` from Vultr's public region list
/// (no API key needed).
async fn seed_metros(config_path: PathBuf) -> anyhow::Result<()> {
    let config = ControllerConfig::load(&config_path)?;
    if config.fleet.inventory != config::InventorySource::Vultr {
        bail!(
            "seed-metros fills fleet.metros, which only the Vultr Inventory uses;              set fleet.inventory = \"vultr\" first (the CSV Inventory lists its Metros in {})",
            config.fleet.inventory_csv.display()
        );
    }
    let cloud = VultrCloud::from_config(&config.fleet.vultr)?;
    let n = fleet::seed_metros_file(&cloud, &config_path).await?;
    eprintln!(
        "pingmesh controller: wrote {n} Metros into {}",
        config_path.display()
    );
    Ok(())
}

/// `delete-probe`: the explicit command that deletes an extra Probe.
async fn delete_probe(config_path: PathBuf, metro: &str) -> anyhow::Result<()> {
    let config = ControllerConfig::load(&config_path)?;
    if config.fleet.inventory == config::InventorySource::Csv {
        bail!(
            "the CSV Inventory does not delete VMs: remove {metro}'s row from {} and \
             delete its VM by hand",
            config.fleet.inventory_csv.display()
        );
    }
    let controller = start_from_config(config, true).await?;
    let role = controller
        .primary_role()
        .context("only the Primary deletes Probes (set `primary = true` on it)")?;
    let id = controller.delete_probe(&role, metro).await?;
    eprintln!("pingmesh controller: deleted Probe {id} in {metro}");
    Ok(())
}

/// `rebuild-probe`: the explicit Rebuild command (see [`rebuild`]).
async fn rebuild_probe(config_path: PathBuf, metro: &str) -> anyhow::Result<()> {
    let config = ControllerConfig::load(&config_path)?;
    if config.fleet.inventory == config::InventorySource::Csv {
        bail!(
            "the CSV Inventory does not replace VMs: rebuild {metro}'s VM by hand, then put \
             its new address in {} (a new address counts as a Rebuild), or run \
             `rebuild-probe --record-only --metro {metro}` if it kept its address",
            config.fleet.inventory_csv.display()
        );
    }
    let controller = start_from_config(config, true).await?;
    let role = controller
        .primary_role()
        .context("only the Primary rebuilds Probes (set `primary = true` on it)")?;
    let done = controller.rebuild_probe(&role, metro).await?;
    eprintln!(
        "pingmesh controller: rebuilt the Probe in {metro}: instance {} replaced by {}",
        done.old_instance_id, done.new_instance_id
    );
    for n in &done.notes {
        if n.kind != fleet::NoteKind::Rebuilt {
            eprintln!(
                "pingmesh controller: {}: {} (the running Controller retries this)",
                n.metro, n.message
            );
        }
    }
    Ok(())
}

/// `rebuild-probe --record-only`: records a Rebuild of a VM rebuilt behind
/// the same address, without any Cloud call (see
/// [`Controller::record_rebuild`]).
async fn record_rebuild(config_path: PathBuf, metro: &str) -> anyhow::Result<()> {
    let config = ControllerConfig::load(&config_path)?;
    let csv = config.fleet.inventory == config::InventorySource::Csv;
    let controller = start_from_config(config, false).await?;
    let role = controller
        .primary_role()
        .context("only the Primary records Rebuilds (set `primary = true` on it)")?;
    if csv {
        // The CSV as it is now (reading it is no Cloud call). The Vultr
        // Inventory uses the fleet last stored.
        for n in controller.refresh_fleet().await {
            eprintln!("pingmesh controller: {}", n.message);
        }
    }
    let done = controller.record_rebuild(&role, metro).await?;
    eprintln!(
        "pingmesh controller: recorded a Rebuild of the Probe in {metro} ({})",
        done.old_instance_id
    );
    for n in &done.notes {
        if n.kind != fleet::NoteKind::Rebuilt {
            eprintln!(
                "pingmesh controller: {}: {} (the running Controller retries this)",
                n.metro, n.message
            );
        }
    }
    Ok(())
}

/// `upgrade-agents`: rolls `--binary` (or this Controller's configured
/// `fleet.agent_binary`, or this binary) out to every Probe, or to one, with
/// at most `jobs` Probes in flight; see [`upgrade`]. With `--rollback` it
/// first clears each Probe's buffered Windows, keeping its config and cursor.
/// Fails if a batch has a failed Probe.
async fn upgrade_agents(
    config_path: PathBuf,
    metro: Option<&str>,
    jobs: usize,
    binary: Option<&std::path::Path>,
    rollback: bool,
) -> anyhow::Result<()> {
    let config = ControllerConfig::load(&config_path)?;
    if !config.primary {
        bail!("only the Primary upgrades Agents (set `primary = true` on it)");
    }
    let binary = match binary {
        Some(b) => b.to_path_buf(),
        None => match &config.fleet.agent_binary {
            Some(b) => b.clone(),
            None => std::env::current_exe().context("finding this binary")?,
        },
    };
    let release = upgrade::AgentRelease::of_binary(&binary).await?;
    let controller = start_from_config(config, false).await?;
    // The fleet as the Cloud has it now (the last stored one if it is down).
    controller.refresh_fleet().await;
    eprintln!(
        "pingmesh controller: rolling out {:?} from {}",
        release.version,
        binary.display()
    );
    let rollout = controller
        .upgrade_agents_with_options(&release, metro, jobs, rollback)
        .await?;
    for metro in &rollout.upgraded {
        eprintln!("pingmesh controller: upgraded {metro}");
    }
    for failure in &rollout.additional_failures {
        eprintln!(
            "pingmesh controller: upgrading {} also failed: {}",
            failure.metro, failure.reason
        );
    }
    match &rollout.failed {
        None => Ok(()),
        Some(f) => bail!(
            "upgrading {} failed: {}; stopped, not attempted: {}",
            f.metro,
            f.reason,
            if rollout.not_attempted.is_empty() {
                "none".to_string()
            } else {
                rollout.not_attempted.join(", ")
            }
        ),
    }
}

/// `silence`: holds back a Probe's Alerts for a while (see [`silence`]).
async fn silence_probe(
    config_path: PathBuf,
    metro: &str,
    span: &str,
    reason: &str,
) -> anyhow::Result<()> {
    let secs = alerts::parse_duration(span).map_err(anyhow::Error::msg)?;
    let config = ControllerConfig::load(&config_path)?;
    let controller = start_from_config(config, false).await?;
    let role = controller
        .primary_role()
        .context("only the Primary alerts, so only it is silenced (set `primary = true` on it)")?;
    let s = controller.silence(&role, metro, secs, reason).await?;
    eprintln!(
        "pingmesh controller: silenced the Probe in {metro} for {span} ({})",
        s.id
    );
    Ok(())
}

/// `clear-automatic-silence`: ends one stored automatic rebuild/upgrade
/// Silence early, by its exact id (see [`silence`]).
async fn clear_automatic_silence_command(
    config_path: PathBuf,
    metro: &str,
    id: &str,
) -> anyhow::Result<()> {
    let config = ControllerConfig::load(&config_path)?;
    let controller = start_from_config(config, false).await?;
    let role = controller
        .primary_role()
        .context("only the Primary has automatic Silences to clear (set `primary = true` on it)")?;
    let s = controller.clear_automatic_silence(&role, metro, id).await?;
    eprintln!(
        "pingmesh controller: cleared automatic Silence {} for {metro} (released_at={})",
        s.id,
        s.released_at.unwrap_or(0)
    );
    Ok(())
}

/// `test-alert`: sends a marked test firing and resolved message to one
/// webhook and reports what it answered. Fails if either was not accepted.
async fn test_alert(config_path: PathBuf, name: &str) -> anyhow::Result<()> {
    let config = ControllerConfig::load(&config_path)?;
    let sent = webhook::test_alert(&config.alerts, name).await?;
    let mut failed = false;
    for s in &sent {
        match &s.result {
            Ok(code) => {
                println!("webhook {name}: {} message: HTTP {code}", s.status);
                failed |= !(200..300).contains(code);
            }
            Err(why) => {
                println!("webhook {name}: {} message: failed: {why}", s.status);
                failed = true;
            }
        }
    }
    anyhow::ensure!(!failed, "webhook {name} did not accept the test messages");
    Ok(())
}

/// `pingmesh controller trace`: a manual trace of a Pair, printed as hop
/// tables. Stored like the button's (reason `manual`).
async fn trace_command(
    config_path: PathBuf,
    src: &str,
    dst: &str,
    family: Option<Family>,
) -> anyhow::Result<()> {
    let config = ControllerConfig::load(&config_path)?;
    if !config.primary {
        bail!("only the Primary traces (set `primary = true` on it): traces are kept there");
    }
    let controller = start_from_config(config, false).await?;
    let role = controller
        .primary_role()
        .context("this Controller is not the Primary")?;
    let results = controller
        .trace_pair_everything(&role, src, dst, family)
        .await?;
    let mut failed = 0;
    for r in &results {
        match r {
            Ok(t) => print!("{}", traces::render_text(t)),
            Err(e) => {
                failed += 1;
                println!("trace failed: {e}");
            }
        }
    }
    anyhow::ensure!(failed == 0, "{failed} of {} traces failed", results.len());
    Ok(())
}

#[cfg(test)]
mod export_validation_tests {
    use super::*;
    use pingmesh_export::{LostCause, LostPing, PairWindow};

    fn pair(protocol: Protocol, sent: u32, answered: u32) -> PairWindow {
        PairWindow {
            dst: "fra".into(),
            family: Family::Ipv4,
            protocol,
            sent,
            answered,
            histogram: vec![(100, answered)],
            reflected: None,
            forward_histogram: Vec::new(),
            reverse_histogram: Vec::new(),
        }
    }

    fn window(pair: PairWindow) -> Window {
        Window {
            version: pingmesh_export::FORMAT_VERSION,
            metro: "ams".into(),
            start: 1_786_000_020,
            pairs: vec![pair],
            lost_pings: Vec::new(),
            health: None,
        }
    }

    /// A Pair cannot answer more Pings than it sent, whoever wrote the export
    /// (a TCP Pair here): accepted before this check, which stored counts no
    /// other part of the Controller could make sense of.
    #[test]
    fn answered_more_than_sent_is_refused() {
        let w = window(pair(Protocol::Tcp, 0, 1));
        let err = check_window("ams", &mut w.clone()).unwrap_err();
        assert!(
            format!("{err:#}").contains("answered"),
            "expected an answered/sent refusal, got: {err:#}"
        );
    }

    /// Structural validation runs to completion before any recoverable field
    /// (the untrusted STAMP reflected count) is dropped: a refused export is
    /// rejected whole, with the Window left untouched, not logged as a
    /// recoverable drop for a stream that will be retried every pull.
    #[test]
    fn a_structural_fault_does_not_mutate_the_untrusted_reflected_count_first() {
        let mut w = window(pair(Protocol::Stamp, 2, 1));
        w.pairs[0].reflected = Some(9);
        w.lost_pings.push(LostPing {
            at_ms: 1_786_000_025_000,
            dst: "fra".into(),
            family: Family::Ipv4,
            protocol: Protocol::Tcp,
            src_port: Some(40001),
            cause: Some(LostCause::Timeout),
            direction: Some(pingmesh_export::LossDirection::Forward),
        });
        let err = check_window("ams", &mut w).unwrap_err();
        assert!(
            format!("{err:#}").contains("loss direction"),
            "the structural fault wins: {err:#}"
        );
        assert_eq!(
            w.pairs[0].reflected,
            Some(9),
            "a refused Window must not be partially rewritten"
        );
    }
}

#[cfg(test)]
mod warm_cancellation_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Dropped(Arc<AtomicBool>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn matrix_key(window: i64) -> cache::ReadKey {
        cache::ReadKey::Matrix {
            family: pingmesh_export::Family::Ipv4,
            protocol: pingmesh_export::Protocol::Tcp,
            window,
        }
    }

    /// The background warmer must not leave an in-flight load running after
    /// a change that can affect its own key: the selected item future is
    /// dropped (and with it the cache leader, its ClickHouse read and any
    /// chunk tasks). An unrelated newer Window is ignored.
    #[tokio::test]
    async fn a_warm_item_is_dropped_only_when_the_change_affects_its_key() {
        let (change_tx, _) = tokio::sync::broadcast::channel(16);
        let key = matrix_key(1000);

        // A newer Window at 1060 cannot change Matrix 1000: the warm item
        // keeps running and its future is not dropped.
        let started = Arc::new(tokio::sync::Notify::new());
        let dropped = Arc::new(AtomicBool::new(false));
        let task = {
            let change_tx = change_tx.clone();
            let started = Arc::clone(&started);
            let dropped = Arc::clone(&dropped);
            let key = key.clone();
            tokio::spawn(async move {
                let mut rx = change_tx.subscribe();
                warm_item(&mut rx, &key, async move {
                    let _guard = Dropped(dropped);
                    started.notify_one();
                    std::future::pending::<()>().await;
                    ()
                })
                .await
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
            .await
            .expect("the warm item started");
        change_tx
            .send(cache::DataChange::Windows { from_start: 1060 })
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!task.is_finished(), "an unrelated change does not cancel");
        assert!(!dropped.load(Ordering::SeqCst));
        task.abort();

        // A Window at exactly 1000 can change Matrix 1000: the item is
        // dropped and its future cleaned up.
        let started = Arc::new(tokio::sync::Notify::new());
        let dropped = Arc::new(AtomicBool::new(false));
        let task = {
            let change_tx = change_tx.clone();
            let started = Arc::clone(&started);
            let dropped = Arc::clone(&dropped);
            let key = key.clone();
            tokio::spawn(async move {
                let mut rx = change_tx.subscribe();
                warm_item(&mut rx, &key, async move {
                    let _guard = Dropped(dropped);
                    started.notify_one();
                    std::future::pending::<()>().await;
                    ()
                })
                .await
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
            .await
            .expect("the warm item started");
        change_tx
            .send(cache::DataChange::Windows { from_start: 1000 })
            .unwrap();
        let out = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("the warm item wakes on an affecting change")
            .unwrap();
        assert!(out.is_none(), "the affected warm item was cancelled");
        assert!(
            dropped.load(Ordering::SeqCst),
            "dropping the warm item drops its in-flight load future"
        );
    }

    #[test]
    fn day_warm_combos_rotate_least_recently_warmed_first() {
        let cache = episodes::DayCache::default();
        cache.mark_warm(Family::Ipv4, Protocol::Tcp, 100);
        cache.mark_warm(Family::Ipv4, Protocol::Stamp, 110);
        // Never warmed: the most recent viewer request goes first.
        assert_eq!(
            cache.warm_combos(115, 600),
            vec![
                (Family::Ipv4, Protocol::Stamp),
                (Family::Ipv4, Protocol::Tcp)
            ]
        );
        // Once STAMP has been warmed, the never-warmed TCP goes first: a
        // frequently viewed combination cannot starve the other.
        cache.mark_warmed(Family::Ipv4, Protocol::Stamp, 120);
        assert_eq!(
            cache.warm_combos(125, 600),
            vec![
                (Family::Ipv4, Protocol::Tcp),
                (Family::Ipv4, Protocol::Stamp)
            ]
        );
        // Both warmed: the least recently warmed one goes first.
        cache.mark_warmed(Family::Ipv4, Protocol::Tcp, 130);
        assert_eq!(
            cache.warm_combos(135, 600),
            vec![
                (Family::Ipv4, Protocol::Stamp),
                (Family::Ipv4, Protocol::Tcp)
            ]
        );
        // A viewer request does not reset the last-warmed time.
        cache.mark_warm(Family::Ipv4, Protocol::Stamp, 140);
        assert_eq!(
            cache.warm_combos(145, 600),
            vec![
                (Family::Ipv4, Protocol::Stamp),
                (Family::Ipv4, Protocol::Tcp)
            ]
        );
        // Combinations nobody has viewed recently are dropped.
        assert!(cache.warm_combos(1000, 600).is_empty());
    }

    #[test]
    fn day_warm_waits_four_times_the_last_load_duration() {
        let mut state = DayWarmState::default();
        assert!(state.may_start(1000));
        state.record(1000, 1020);
        assert_eq!(state.last_duration_secs, 20);
        assert!(!state.may_start(1079));
        assert!(state.may_start(1100));
        // Even a sub-second load (same ManualClock second) leaves a floor.
        state.record(1100, 1100);
        assert_eq!(state.last_duration_secs, 1);
        assert!(!state.may_start(1103));
        assert!(state.may_start(1104));
    }
}

#[cfg(test)]
mod mesh_axis_tests {
    use super::*;
    use std::net::Ipv6Addr;

    fn probe(metro: &str, continent: &str, ipv6: u16) -> ProbeConfig {
        ProbeConfig {
            metro: metro.to_string(),
            address: format!("root@{metro}.test"),
            state_dir: None,
            ipv6: (ipv6 != 0).then(|| Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, ipv6)),
            continent: (!continent.is_empty()).then(|| continent.to_string()),
        }
    }

    #[test]
    fn mesh_axis_orders_probes_and_pairs_and_keeps_non_mesh_probes_in_bookkeeping() {
        // Configured Probes, then a fleet-added Probe: "lab1" was added to
        // the fleet later and lacks IPv6, like "fra".
        let probes = vec![
            probe("ams", "Europe", 1),
            probe("fra", "Europe", 0),
            probe("sjc", "North America", 2),
            probe("ewr", "North America", 3),
            probe("lab1", "Asia", 0),
        ];

        let v4 = mesh_axis_from(&probes, Family::Ipv4);
        assert_eq!(v4.groups.iter().flat_map(|g| g.probes.clone()).collect::<Vec<_>>(), v4.probes);
        assert_eq!(
            v4.probes,
            vec!["ewr", "sjc", "ams", "fra", "lab1"],
            "display order: North America, Europe, Asia"
        );
        let (v4_ends, v4_names) = v4.pairs();
        assert_eq!(v4_names.len(), 20);
        assert_eq!(v4_ends.len(), 20);
        assert_eq!(
            v4_names[..4],
            [
                ("ewr".to_string(), "sjc".to_string()),
                ("ewr".to_string(), "ams".to_string()),
                ("ewr".to_string(), "fra".to_string()),
                ("ewr".to_string(), "lab1".to_string()),
            ]
        );
        for ((i, j), name) in v4_ends.iter().zip(&v4_names) {
            assert_ne!(i, j);
            assert_eq!((v4.probes[*i].clone(), v4.probes[*j].clone()), *name);
        }

        let v6 = mesh_axis_from(&probes, Family::Ipv6);
        // Every Probe, including those without IPv6, stays in the Probe
        // order used by Stale/Probe bookkeeping.
        assert_eq!(v6.probes, v4.probes);
        assert_eq!(v6.groups, v4.groups);
        assert_eq!(
            v6.in_mesh,
            ["ams", "ewr", "sjc"]
                .into_iter()
                .map(str::to_string)
                .collect::<HashSet<_>>()
        );
        // Only Pairs whose two endpoints have IPv6 are in the IPv6 Mesh,
        // in the same row-major order.
        let (v6_ends, v6_names) = v6.pairs();
        assert_eq!(
            v6_names,
            [
                ("ewr".to_string(), "sjc".to_string()),
                ("ewr".to_string(), "ams".to_string()),
                ("sjc".to_string(), "ewr".to_string()),
                ("sjc".to_string(), "ams".to_string()),
                ("ams".to_string(), "ewr".to_string()),
                ("ams".to_string(), "sjc".to_string()),
            ]
        );
        assert_eq!(v6_ends, vec![(0, 1), (0, 2), (1, 0), (1, 2), (2, 0), (2, 1)]);
        assert!(
            v6_names
                .iter()
                .all(|(s, d)| s != "fra" && d != "fra" && s != "lab1" && d != "lab1")
        );
    }
}

#[cfg(test)]
mod upgrade_agents_cli_tests {
    use super::*;

    fn parse(args: &[&str]) -> Option<UpgradeAgentsFlags> {
        super::upgrade_agents_flags(args)
    }

    #[test]
    fn upgrade_agents_flags_default_to_four_and_accept_explicit_jobs() {
        let f = parse(&["--config", "/etc/pingmesh.toml"]).expect("config-only command");
        assert_eq!(f.config, std::path::PathBuf::from("/etc/pingmesh.toml"));
        assert_eq!(f.metro, None);
        assert_eq!(f.jobs, 4);
        assert_eq!(f.binary, None);
        assert!(!f.rollback);

        let f = parse(&[
            "--rollback",
            "--jobs",
            "1",
            "--metro",
            "ams",
            "--config",
            "/etc/pingmesh.toml",
            "--binary",
            "/usr/local/bin/pingmesh.old",
        ])
        .expect("flags in any order");
        assert_eq!(f.metro.as_deref(), Some("ams"));
        assert_eq!(f.jobs, 1);
        assert_eq!(
            f.binary.as_deref(),
            Some(std::path::Path::new("/usr/local/bin/pingmesh.old"))
        );
        assert!(f.rollback);
    }

    #[test]
    fn upgrade_agents_flags_refuse_zero_unknown_and_duplicate_flags() {
        for args in [
            vec!["--config", "/etc/pingmesh.toml", "--jobs", "0"],
            vec!["--config", "/etc/pingmesh.toml", "--jobs", "many"],
            vec!["--config", "/etc/pingmesh.toml", "--unknown", "x"],
            vec!["--config", "a", "--config", "b"],
            vec!["--config", "/etc/pingmesh.toml", "--jobs"],
            vec!["--config", "/etc/pingmesh.toml", "--rollback", "--rollback"],
            vec!["--config", "/etc/pingmesh.toml", "--binary"],
            vec!["--metro", "ams"],
        ] {
            assert!(parse(&args).is_none(), "{args:?}");
        }
    }
}

#[cfg(all(test, unix))]
mod shutdown_signal_tests {
    use super::*;
    use std::future::Future;

    fn send(sig: &str) {
        let status = std::process::Command::new("kill")
            .args([sig, &std::process::id().to_string()])
            .status()
            .expect("run kill");
        assert!(status.success(), "kill {sig} failed");
    }

    /// `systemctl stop`/`restart` sends SIGTERM and a terminal sends SIGINT;
    /// both must resolve the shutdown signal so `run` checkpoints ingest
    /// state before exiting.
    #[tokio::test]
    async fn sigterm_and_sigint_both_take_the_shutdown_path() {
        for sig in ["-TERM", "-INT"] {
            let mut waiting = Box::pin(shutdown_signal());
            // Poll once so the OS handler is installed before delivery.
            std::future::poll_fn(|cx| {
                assert!(waiting.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            send(sig);
            tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
                .await
                .unwrap_or_else(|_| panic!("{sig} did not take the shutdown path"))
                .unwrap();
        }
    }
}
