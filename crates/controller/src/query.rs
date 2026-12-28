//! Query lifecycle primitives: typed origins, kinds, budgets, the always-on
//! task-local request scope, generated ids and typed safe errors.
//!
//! Every ClickHouse HTTP request the Controller sends carries a generated
//! `query_id`, a server execution deadline (`max_execution_time` with
//! `timeout_overflow_mode=throw`) derived from the caller's remaining
//! absolute budget, and a client total timeout bounded by the same budget.
//! Interactive GET handlers run inside a [`QueryScope`] with the request's
//! deadline and a cancellation token; background work runs in a background
//! scope. Errors are [`StoreError`]s whose `Display` never includes a URL,
//! SQL, response body or credentials.

use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::watch;

use crate::store::Store;

/// A request whose remaining budget is at or below the execution margin
/// (250 ms) is exhausted and no ClickHouse statement is sent.
pub const MIN_SEND_REMAINING_MS: u128 = 250;
/// The margin kept between the client boundary and the server execution
/// deadline (`effective_statement_timeout_ms = remaining - 250`). Because
/// a budget of 250 ms or less is refused, a sent statement has an effective
/// server timeout of at least 1 ms.
pub const EXECUTION_MARGIN_MS: u128 = 250;

/// Where a query came from (structured log field `origin`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryOrigin {
    HttpGet,
    HttpPost,
    Collector,
    Alert,
    Transition,
    Warm,
    Cli,
    Test,
}

impl QueryOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            QueryOrigin::HttpGet => "http_get",
            QueryOrigin::HttpPost => "http_post",
            QueryOrigin::Collector => "collector",
            QueryOrigin::Alert => "alert",
            QueryOrigin::Transition => "transition",
            QueryOrigin::Warm => "warm",
            QueryOrigin::Cli => "cli",
            QueryOrigin::Test => "test",
        }
    }
}

/// What a ClickHouse statement is for; selects its default budget and
/// whether disconnect/timeout cleanup may KILL it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryKind {
    /// Read-only SELECT; interactive/background reads, cancel on close.
    Read,
    /// Ordinary INSERT (including rollup INSERT...SELECT).
    Write,
    /// DDL statement.
    Ddl,
    /// Partition table-copy migration (finite, never KILLed).
    Migration,
    /// KILL cleanup statement with its own query_id and deadline.
    Kill,
}

impl QueryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            QueryKind::Read => "read",
            QueryKind::Write => "write",
            QueryKind::Ddl => "ddl",
            QueryKind::Migration => "migration",
            QueryKind::Kill => "kill",
        }
    }

    /// Reads carry `readonly=2` + cancel-on-close and are the only queries
    /// a dropped/timed-out request may KILL. Writes, DDL, migrations and
    /// KILL itself are bounded by their server deadline and never killed
    /// on disconnect.
    pub fn kills_on_drop(self) -> bool {
        matches!(self, QueryKind::Read)
    }
}

/// A statement's absolute deadline. The remaining time drives both the
/// server `max_execution_time` (after [`EXECUTION_MARGIN_MS`]) and the
/// client total timeout (connect included), so a request is never sent with
/// an exhausted budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueryBudget {
    deadline: Instant,
}

impl QueryBudget {
    pub fn after(timeout: Duration) -> Self {
        Self {
            deadline: Instant::now() + timeout,
        }
    }

    pub fn from_millis(ms: u64) -> Self {
        Self::after(Duration::from_millis(ms))
    }

    pub fn from_deadline(deadline: Instant) -> Self {
        Self { deadline }
    }

    #[allow(dead_code)]
    pub fn deadline(self) -> Instant {
        self.deadline
    }

    pub fn remaining(self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    pub fn remaining_ms(self) -> u64 {
        u64::try_from(self.remaining().as_millis()).unwrap_or(u64::MAX)
    }

    /// An exhausted budget (remaining <= 250 ms) never sends a request.
    pub fn is_exhausted(self) -> bool {
        self.remaining().as_millis() <= MIN_SEND_REMAINING_MS
    }

    /// Synchronous deadline check for stage boundaries.
    pub fn check_deadline(self) -> Result<(), StoreError> {
        if self.is_exhausted() {
            Err(StoreError::timeout())
        } else {
            Ok(())
        }
    }

    /// Remaining budget minus the execution margin, at least 1 ms. Only
    /// meaningful after `check_deadline` passed; at 251 ms remaining this
    /// is 1 ms and at 250 ms it is refused.
    pub fn effective_statement_timeout_ms(self) -> u64 {
        u64::try_from(
            self.remaining()
                .as_millis()
                .saturating_sub(EXECUTION_MARGIN_MS),
        )
        .unwrap_or(u64::MAX)
        .max(1)
    }

    /// The ClickHouse `max_execution_time` URL value in seconds, with
    /// millisecond precision (ClickHouse's `Seconds` setting accepts
    /// fractions; verified on 26.11.25.11).
    pub fn max_execution_time_setting(self) -> String {
        let ms = self.effective_statement_timeout_ms();
        format!("{:.3}", ms as f64 / 1000.0)
    }

    #[allow(dead_code)]
    pub fn capped_by(self, deadline: Instant) -> Self {
        Self {
            deadline: self.deadline.min(deadline),
        }
    }

    #[allow(dead_code)]
    pub fn capped_by_timeout(self, timeout: Duration) -> Self {
        self.capped_by(Instant::now() + timeout)
    }

}

/// A safe, cloneable error from the storage/lifecycle layer. It carries the
/// typed classification, optional ClickHouse/HTTP numeric codes and the
/// generated query id for logs, but never a URL, SQL, response body or
/// credentials; its `Display` is safe to print anywhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreErrorKind {
    Timeout,
    Cancelled,
    Overloaded,
    Unavailable,
    Protocol,
    Internal,
    BadRequest,
}

impl StoreErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            StoreErrorKind::Timeout => "timeout",
            StoreErrorKind::Cancelled => "cancelled",
            StoreErrorKind::Overloaded => "overloaded",
            StoreErrorKind::Unavailable => "unavailable",
            StoreErrorKind::Protocol => "protocol",
            StoreErrorKind::Internal => "internal",
            StoreErrorKind::BadRequest => "bad_request",
        }
    }

    pub fn http_status(self) -> u16 {
        match self {
            StoreErrorKind::Timeout => 504,
            StoreErrorKind::Overloaded | StoreErrorKind::Unavailable => 503,
            StoreErrorKind::BadRequest => 400,
            StoreErrorKind::Cancelled | StoreErrorKind::Protocol | StoreErrorKind::Internal => 500,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreError {
    kind: StoreErrorKind,
    message: &'static str,
    code: Option<u16>,
    http_status: Option<u16>,
    query_id: Option<String>,
}

impl StoreError {
    fn new(kind: StoreErrorKind, message: &'static str) -> Self {
        Self {
            kind,
            message,
            code: None,
            http_status: None,
            query_id: None,
        }
    }

    pub fn timeout() -> Self {
        Self::new(StoreErrorKind::Timeout, "query timed out")
    }

    pub fn cancelled() -> Self {
        Self::new(StoreErrorKind::Cancelled, "query cancelled")
    }

    pub fn overloaded(code: Option<u16>) -> Self {
        let mut e = Self::new(StoreErrorKind::Overloaded, "storage is overloaded");
        e.code = code;
        e
    }

    pub fn unavailable(code: Option<u16>) -> Self {
        let mut e = Self::new(StoreErrorKind::Unavailable, "storage is unavailable");
        e.code = code;
        e
    }

    pub fn protocol() -> Self {
        Self::new(StoreErrorKind::Protocol, "invalid storage response")
    }

    pub fn internal() -> Self {
        Self::new(StoreErrorKind::Internal, "storage request failed")
    }

    pub fn bad_request() -> Self {
        Self::new(StoreErrorKind::BadRequest, "invalid storage request")
    }

    pub fn from_clickhouse_code(code: u16) -> Self {
        match code {
            159 | 408 => {
                let mut e = Self::timeout();
                e.code = Some(code);
                e
            }
            394 => {
                let mut e = Self::cancelled();
                e.code = Some(code);
                e
            }
            202 | 241 => Self::overloaded(Some(code)),
            210 | 403 | 497 => Self::unavailable(Some(code)),
            785 => {
                // QUERY_WITH_SAME_ID_IS_ALREADY_RUNNING / already gone:
                // benign in KILL cleanup.
                let mut e = Self::new(StoreErrorKind::Cancelled, "query already finished");
                e.code = Some(code);
                e
            }
            _ => {
                let mut e = Self::new(StoreErrorKind::Internal, "storage returned an error");
                e.code = Some(code);
                e
            }
        }
    }

    pub fn from_http_status(status: u16, code: Option<u16>) -> Self {
        if let Some(code) = code {
            let mut e = Self::from_clickhouse_code(code);
            e.http_status = Some(status);
            if status == 408 && e.kind != StoreErrorKind::Timeout {
                e = Self::timeout();
                e.code = Some(code);
                e.http_status = Some(status);
            }
            return e;
        }
        let kind = match status {
            408 => StoreErrorKind::Timeout,
            202 | 429 | 503 => StoreErrorKind::Overloaded,
            502 => StoreErrorKind::Unavailable,
            401 | 403 | 497 => StoreErrorKind::Unavailable,
            400 | 404 => StoreErrorKind::BadRequest,
            _ if status >= 500 => StoreErrorKind::Internal,
            _ => StoreErrorKind::BadRequest,
        };
        let mut e = Self::new(
            kind,
            match kind {
                StoreErrorKind::Timeout => "query timed out",
                StoreErrorKind::Overloaded => "storage is overloaded",
                StoreErrorKind::Unavailable => "storage is unavailable",
                StoreErrorKind::Protocol => "invalid storage response",
                StoreErrorKind::BadRequest => "invalid storage request",
                StoreErrorKind::Cancelled => "query cancelled",
                StoreErrorKind::Internal => "storage request failed",
            },
        );
        e.http_status = Some(status);
        e
    }

    /// The kind of an arbitrary `anyhow::Error` from the storage path.
    /// Anything not carrying a [`StoreError`] becomes a generic internal
    /// error so raw context strings never reach a client or a log.
    pub fn from_anyhow(err: &anyhow::Error) -> Self {
        if let Some(e) = err.downcast_ref::<StoreError>() {
            return e.clone();
        }
        for cause in err.chain() {
            if let Some(e) = cause.downcast_ref::<StoreError>() {
                return e.clone();
            }
        }
        Self::internal()
    }

    pub fn kind(&self) -> StoreErrorKind {
        self.kind
    }
    pub fn code(&self) -> Option<u16> {
        self.code
    }
    pub fn http_status(&self) -> Option<u16> {
        self.http_status
    }
    #[allow(dead_code)]
    pub fn query_id(&self) -> Option<&str> {
        self.query_id.as_deref()
    }
    #[allow(dead_code)]
    pub fn safe_message(&self) -> &'static str {
        self.message
    }

    pub fn with_query_id(mut self, id: &str) -> Self {
        self.query_id = Some(id.to_string());
        self
    }

    pub fn is_timeout(&self) -> bool {
        self.kind == StoreErrorKind::Timeout
    }
    pub fn is_cancelled(&self) -> bool {
        self.kind == StoreErrorKind::Cancelled
    }
    #[allow(dead_code)]
    pub fn is_overloaded(&self) -> bool {
        self.kind == StoreErrorKind::Overloaded
    }
    #[allow(dead_code)]
    pub fn is_benign_kill(&self) -> bool {
        matches!(self.kind, StoreErrorKind::Cancelled) && self.code == Some(785)
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.kind, self.code, self.http_status) {
            (StoreErrorKind::Timeout, Some(c), _) => {
                write!(f, "ClickHouse query timed out (code {c})")
            }
            (StoreErrorKind::Timeout, None, _) => write!(f, "ClickHouse query timed out"),
            (StoreErrorKind::Cancelled, Some(785), _) => {
                write!(f, "ClickHouse query already finished")
            }
            (StoreErrorKind::Cancelled, _, _) => write!(f, "ClickHouse query cancelled"),
            (StoreErrorKind::Overloaded, Some(c), _) => {
                write!(f, "ClickHouse overloaded (code {c})")
            }
            (StoreErrorKind::Overloaded, None, _) => write!(f, "ClickHouse overloaded"),
            (StoreErrorKind::Unavailable, Some(c), _) => {
                write!(f, "ClickHouse unavailable (code {c})")
            }
            (StoreErrorKind::Unavailable, None, _) => write!(f, "ClickHouse unavailable"),
            (StoreErrorKind::Protocol, _, _) => {
                write!(f, "ClickHouse returned an invalid response")
            }
            (StoreErrorKind::BadRequest, _, _) => write!(f, "invalid ClickHouse request"),
            (StoreErrorKind::Internal, Some(c), _) => {
                write!(f, "ClickHouse request failed (code {c})")
            }
            (StoreErrorKind::Internal, None, _) => write!(f, "ClickHouse request failed"),
        }
    }
}

impl std::error::Error for StoreError {}

/// Why a request scope was cancelled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelReason {
    /// The request's deadline elapsed.
    Deadline,
    /// The caller aborted siblings or cancelled explicitly.
    Cancelled,
}

impl CancelReason {
    pub fn as_str(self) -> &'static str {
        match self {
            CancelReason::Deadline => "deadline",
            CancelReason::Cancelled => "cancelled",
        }
    }
}

static REQUEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_suffix() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let seq = REQUEST_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{now:x}-{:x}-{seq:x}", std::process::id())
}

/// A fresh interactive request id (`req-...`), strict `[A-Za-z0-9_-]`.
pub fn new_request_id() -> String {
    format!("req-{}", unique_suffix())
}

/// A fresh background operation id (`bg-...`), strict `[A-Za-z0-9_-]`.
pub fn new_background_id() -> String {
    format!("bg-{}", unique_suffix())
}

/// Whether `id` uses the strict charset accepted for generated ids.
pub fn is_strict_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 160
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

struct ScopeInner {
    request_id: String,
    origin: QueryOrigin,
    operation: &'static str,
    route: String,
    params: Vec<(String, String)>,
    deadline: Option<Instant>,
    cancel_grace_ms: u64,
    seq: AtomicU64,
    active: Mutex<HashSet<String>>,
    kill_enqueued: Mutex<HashSet<String>>,
    cancelled: AtomicBool,
    cancel_reason: Mutex<Option<CancelReason>>,
    cancel_tx: watch::Sender<Option<CancelReason>>,
    profile: std::sync::Arc<crate::triage_profile::Profile>,
}

/// The always-on task-local query scope of one request or background
/// operation. Cheap to clone; clones share the deadline, cancellation
/// token, active query-id registry and id sequence, so spawned chunk tasks
/// re-entered into the same scope keep the request's query ids and
/// cancellation semantics.
#[derive(Clone)]
pub struct QueryScope {
    inner: Arc<ScopeInner>,
}

impl QueryScope {
    /// Method form of [`QueryScope::in_scope`] for convenience.
    #[allow(dead_code)]
    pub async fn enter<F: Future>(&self, fut: F) -> F::Output {
        SCOPE.scope(self.clone(), fut).await
    }

    pub(crate) fn new(
        request_id: String,
        origin: QueryOrigin,
        deadline: Option<Instant>,
        route: impl Into<String>,
        params: Vec<(String, String)>,
        cancel_grace_ms: u64,
    ) -> Self {
        let (cancel_tx, _rx) = watch::channel(None);
        let route = route.into();
        let operation = operation_for(origin, &route, &params);
        Self {
            inner: Arc::new(ScopeInner {
                request_id,
                origin,
                operation,
                route,
                params,
                deadline,
                cancel_grace_ms: cancel_grace_ms.max(1),
                seq: AtomicU64::new(0),
                active: Mutex::new(HashSet::new()),
                kill_enqueued: Mutex::new(HashSet::new()),
                cancelled: AtomicBool::new(false),
                cancel_reason: Mutex::new(None),
                cancel_tx,
                profile: std::sync::Arc::new(crate::triage_profile::Profile::new()),
            }),
        }
    }

    /// A background scope with a fresh `bg-` request id and no request
    /// deadline (each statement uses its category's configured budget).
    pub fn background(origin: QueryOrigin, deadline: Option<Instant>) -> Self {
        Self::new(
            new_background_id(),
            origin,
            deadline,
            "background",
            Vec::new(),
            250,
        )
    }

    pub fn request_id(&self) -> &str {
        &self.inner.request_id
    }
    pub fn origin(&self) -> QueryOrigin {
        self.inner.origin
    }
    /// Static operation/stage classification for structured query logs
    /// (route/origin based, never SQL or a user-supplied value).
    pub fn operation(&self) -> &'static str {
        self.inner.operation
    }
    pub fn profile(&self) -> std::sync::Arc<crate::triage_profile::Profile> {
        self.inner.profile.clone()
    }
    pub fn route(&self) -> &str {
        &self.inner.route
    }
    pub fn params(&self) -> &[(String, String)] {
        &self.inner.params
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.inner.deadline
    }
    #[allow(dead_code)]
    pub fn cancel_grace_ms(&self) -> u64 {
        self.inner.cancel_grace_ms
    }
    pub fn cancel_grace(&self) -> Duration {
        Duration::from_millis(self.inner.cancel_grace_ms)
    }

    #[allow(dead_code)]
    pub fn remaining(&self) -> Option<Duration> {
        self.inner
            .deadline
            .map(|d| d.saturating_duration_since(Instant::now()))
    }

    #[allow(dead_code)]
    pub fn request_budget(&self) -> Option<QueryBudget> {
        self.inner.deadline.map(QueryBudget::from_deadline)
    }

    /// A fresh generated query id in this scope: `pm-<request_id>-<seq>`.
    pub fn next_query_id(&self) -> String {
        let seq = self.inner.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let id = format!("pm-{}-{}", self.inner.request_id, seq);
        debug_assert!(is_strict_id(&id), "generated query id is strict: {id}");
        id
    }

    pub fn register_query(&self, id: &str) {
        self.inner.active.lock().unwrap().insert(id.to_string());
    }

    pub fn unregister_query(&self, id: &str) {
        self.inner.active.lock().unwrap().remove(id);
    }

    pub fn active_query_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.inner.active.lock().unwrap().iter().cloned().collect();
        ids.sort();
        ids
    }

    /// Removes `own_id` from the active registry and returns the exact ids
    /// to KILL in one batch: the own id plus every still-active sibling of
    /// this request, each at most once per scope.
    pub(crate) fn take_kill_batch(&self, own_id: &str) -> Vec<String> {
        let mut out = Vec::new();
        {
            let mut active = self.inner.active.lock().unwrap();
            active.remove(own_id);
            let mut enqueued = self.inner.kill_enqueued.lock().unwrap();
            if enqueued.insert(own_id.to_string()) {
                out.push(own_id.to_string());
            }
            for id in active.iter() {
                if enqueued.insert(id.clone()) {
                    out.push(id.clone());
                }
            }
        }
        out.sort();
        out
    }

    /// Cancels the scope's token, recording the first reason. Returns
    /// whether this call performed the cancellation.
    pub fn cancel(&self, reason: CancelReason) -> bool {
        if self.inner.cancelled.swap(true, Ordering::SeqCst) {
            return false;
        }
        *self.inner.cancel_reason.lock().unwrap() = Some(reason);
        let _ = self.inner.cancel_tx.send_replace(Some(reason));
        true
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    pub fn cancel_reason(&self) -> Option<CancelReason> {
        *self.inner.cancel_reason.lock().unwrap()
    }

    pub fn subscribe_cancel(&self) -> watch::Receiver<Option<CancelReason>> {
        self.inner.cancel_tx.subscribe()
    }

    /// Resolves when the scope is cancelled; returns the reason.
    pub async fn cancelled(&self) -> CancelReason {
        let mut rx = self.subscribe_cancel();
        loop {
            if let Some(reason) = *rx.borrow_and_update() {
                return reason;
            }
            if rx.changed().await.is_err() {
                return self.cancel_reason().unwrap_or(CancelReason::Cancelled);
            }
        }
    }

    /// The request's budget if it has a deadline and is not exhausted.
    #[allow(dead_code)]
    pub fn check_budget(&self) -> Result<Option<QueryBudget>, StoreError> {
        match self.inner.deadline {
            Some(deadline) => {
                let budget = QueryBudget::from_deadline(deadline);
                budget.check_deadline()?;
                Ok(Some(budget))
            }
            None => Ok(None),
        }
    }

    /// The current scope, if any.
    pub fn current() -> Option<QueryScope> {
        SCOPE.try_with(Clone::clone).ok()
    }

    /// Capture the current scope for a spawned task.
    #[allow(dead_code)]
    pub fn capture() -> Option<QueryScope> {
        Self::current()
    }

    /// Re-enter `scope` around `fut` (with the background fallback when no
    /// scope was captured, so every task still has a scope).
    #[allow(dead_code)]
    pub async fn in_scope<F: Future>(scope: QueryScope, fut: F) -> F::Output {
        SCOPE.scope(scope, fut).await
    }

    /// Runs `fut` inside the current scope if there is one, else inside a
    /// new background scope for `origin`.
    #[allow(dead_code)]
    pub async fn in_current_or_background<F: Future>(origin: QueryOrigin, fut: F) -> F::Output {
        match Self::current() {
            Some(scope) => Self::in_scope(scope, fut).await,
            None => Self::in_scope(Self::background(origin, None), fut).await,
        }
    }
}

tokio::task_local! {
    static SCOPE: QueryScope;
}

tokio::task_local! {
    static STAGE: &'static str;
}

/// Runs `fut` inside `scope`.
pub async fn in_scope<F: Future>(scope: QueryScope, fut: F) -> F::Output {
    SCOPE.scope(scope, fut).await
}

/// Runs `fut` with a static stage label that structured query logs attach
/// to the statements issued inside it (e.g. `chunks.minutes_select`).
pub(crate) async fn in_stage<F: Future>(stage: &'static str, fut: F) -> F::Output {
    STAGE.scope(stage, fut).await
}

/// The current static stage label, if any.
pub(crate) fn current_stage() -> Option<&'static str> {
    STAGE.try_with(|stage| *stage).ok()
}

/// Static operation/stage classification derived only from the allowlisted
/// route/origin/params.
fn operation_for(
    origin: QueryOrigin,
    route: &str,
    params: &[(String, String)],
) -> &'static str {
    match origin {
        QueryOrigin::HttpGet => match route {
            "/api/episodes" => "episodes_day",
            "/triage" => {
                if params
                    .iter()
                    .any(|(k, v)| k == "range" && v == "24h")
                {
                    "triage_day"
                } else {
                    "triage_now"
                }
            }
            "/api/matrix" => "matrix_read",
            "/" => "matrix_page",
            "/api/problems" => "problems_read",
            "/api/rebuilds" => "rebuilds_read",
            _ => "http_get",
        },
        QueryOrigin::HttpPost => "http_post",
        QueryOrigin::Collector => "collector",
        QueryOrigin::Alert => "alert",
        QueryOrigin::Transition => "transition",
        QueryOrigin::Warm => "warm",
        QueryOrigin::Cli => "cli",
        QueryOrigin::Test => "test",
    }
}

/// The current scope's request id for logs (background fallback when
/// called outside any scope).
pub fn current_request_id() -> String {
    QueryScope::current()
        .map(|s| s.request_id().to_string())
        .unwrap_or_else(new_background_id)
}

/// Resolves a per-kind statement budget for `store`, using the current
/// scope deadline when it is an interactive/read request and each
/// category's configured timeout otherwise.
pub(crate) fn resolve_statement_budget(
    store: &Store,
    kind: QueryKind,
) -> Result<QueryBudget, StoreError> {
    let cfg = store.config();
    let timeout = match kind {
        QueryKind::Read => {
            if let Some(scope) = QueryScope::current() {
                if let Some(deadline) = scope.deadline() {
                    let b = QueryBudget::from_deadline(deadline);
                    b.check_deadline()?;
                    return Ok(b);
                }
            }
            return budget_for(timeout_ms_read(cfg));
        }
        QueryKind::Write => timeout_ms_write(cfg),
        QueryKind::Ddl => cfg.ddl_timeout_ms,
        QueryKind::Migration => cfg.migration_timeout_ms,
        QueryKind::Kill => cfg.cancel_timeout_ms,
    };
    budget_for(timeout)
}

fn timeout_ms_read(cfg: &crate::config::ClickHouseConfig) -> u64 {
    cfg.read_timeout_ms
}
fn timeout_ms_write(cfg: &crate::config::ClickHouseConfig) -> u64 {
    cfg.write_timeout_ms
}
fn budget_for(ms: u64) -> Result<QueryBudget, StoreError> {
    let budget = QueryBudget::from_millis(ms);
    budget.check_deadline()?;
    Ok(budget)
}

/// A safe bounded background scope for direct Store callers that have no
/// ambient request scope. It uses a fresh `pm-bg-<id>` query-id prefix and
/// category-default statement budgets.
pub(crate) fn fallback_scope() -> QueryScope {
    QueryScope::background(QueryOrigin::Collector, None)
}

/// Checks the current request scope's absolute deadline (if any) at a
/// handler/model/render stage boundary.
pub(crate) fn check_current_deadline() -> Result<(), StoreError> {
    match QueryScope::current() {
        Some(scope) => match scope.deadline() {
            Some(deadline) => QueryBudget::from_deadline(deadline).check_deadline(),
            None => Ok(()),
        },
        None => Ok(()),
    }
}

/// Parses the allowlisted request parameters from a raw query string for
/// logging and safe retry links: only `family`, `protocol`, `range`,
/// `window`, `at` and `read`, with bounded printable values.
pub(crate) fn allowlisted_params(query: Option<&str>) -> Vec<(String, String)> {
    const ALLOWED: [&str; 6] = ["family", "protocol", "range", "window", "at", "read"];
    let Some(query) = query else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        let key = percent_decode(k);
        if !ALLOWED.contains(&key.as_str()) {
            continue;
        }
        let value = percent_decode(v);
        let clean: String = value.chars().filter(|c| !c.is_control()).take(64).collect();
        out.push((key, clean));
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = |b: u8| -> Option<u8> {
                    match b {
                        b'0'..=b'9' => Some(b - b'0'),
                        b'a'..=b'f' => Some(b - b'a' + 10),
                        b'A'..=b'F' => Some(b - b'A' + 10),
                        _ => None,
                    }
                };
                if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    out.push(hi * 16 + lo);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn get_budget_ms(
    config: &crate::config::ControllerConfig,
    method: &str,
    path: &str,
    params: &[(String, String)],
) -> Option<u64> {
    if !matches!(method, "GET" | "HEAD") {
        return None;
    }
    let value = |name: &str| {
        params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    let day = path == "/api/episodes" || (path == "/triage" && value("range") == Some("24h"));
    if day {
        if value("read") == Some("every-pair") {
            Some(config.triage.every_pair_timeout_ms)
        } else {
            Some(config.triage.day_timeout_ms)
        }
    } else {
        Some(config.http.read_timeout_ms)
    }
}

struct DisconnectGuard {
    request_id: String,
    origin: QueryOrigin,
    route: String,
    params: Vec<(String, String)>,
    started: Instant,
    done: bool,
}

impl Drop for DisconnectGuard {
    fn drop(&mut self) {
        if !self.done {
            crate::query_log::client_disconnected(
                &self.request_id,
                self.origin,
                &self.route,
                &self.params,
                self.started.elapsed().as_secs_f64() * 1000.0,
            );
        }
    }
}

fn response_bytes(resp: &axum::response::Response) -> u64 {
    use axum::body::HttpBody;
    resp.body()
        .size_hint()
        .exact()
        .or_else(|| {
            resp.headers()
                .get(axum::http::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
        })
        .unwrap_or(0)
}

/// HTTP middleware: establishes the always-on [`QueryScope`] for every
/// request (request id, origin, route, allowlisted params, deadline and
/// cancellation token), enforces the GET-only request deadline, logs safe
/// `http_request`/`slow_request`/`client_disconnected`/`cancel_outcome`
/// events and synthesizes a safe 504 if a handler does not finish within
/// `http.cancel_grace_ms` after its deadline. Mutating POSTs have no
/// request deadline; their reads/writes keep per-statement deadlines.
pub(crate) async fn request_middleware(
    axum::extract::State(c): axum::extract::State<crate::Controller>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let method = req.method().as_str().to_string();
    let route = req.uri().path().to_string();
    let params = allowlisted_params(req.uri().query());
    let origin = if matches!(method.as_str(), "GET" | "HEAD") {
        QueryOrigin::HttpGet
    } else {
        QueryOrigin::HttpPost
    };
    let budget_ms = get_budget_ms(c.config(), &method, &route, &params);
    let deadline = budget_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
    let request_id = new_request_id();
    let scope = QueryScope::new(
        request_id.clone(),
        origin,
        deadline,
        route.clone(),
        params.clone(),
        c.config().http.cancel_grace_ms,
    );
    let mut disconnect = DisconnectGuard {
        request_id: request_id.clone(),
        origin,
        route: route.clone(),
        params: params.clone(),
        started: Instant::now(),
        done: false,
    };
    let started = Instant::now();
    let mut fut = Box::pin(in_scope(scope.clone(), next.run(req)));
    let result = if let Some(deadline) = deadline {
        let sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
        tokio::pin!(sleep);
        tokio::select! {
            resp = &mut fut => Some(resp),
            _ = &mut sleep => None,
        }
    } else {
        Some((&mut fut).await)
    };
    let deadline_hit =
        |scope: &QueryScope, request_id: &str, origin: QueryOrigin, route: &str, params: &[(String, String)]| {
            if scope.cancel(CancelReason::Deadline) {
                crate::query_log::request_cancel(
                    request_id,
                    origin,
                    route,
                    params,
                    started.elapsed().as_secs_f64() * 1000.0,
                    CancelReason::Deadline.as_str(),
                    c.config().http.cancel_grace_ms,
                );
            }
        };
    let mut resp = match result {
        Some(resp) => resp,
        None => {
            deadline_hit(&scope, &request_id, origin, &route, &params);
            let grace = scope.cancel_grace();
            match tokio::time::timeout(grace, &mut fut).await {
                Ok(resp) => resp,
                Err(_) => {
                    drop(fut);
                    if route.starts_with("/api/") {
                        crate::read_error::timeout_json_response(&scope)
                    } else {
                        crate::read_error::timeout_response(&scope)
                    }
                }
            }
        }
    };
    // A handler may finish its own typed Timeout 504 just as the request
    // deadline elapses (for example the client timeout fires first); log
    // the cancellation outcome once either way.
    if deadline.is_some_and(|d| Instant::now() >= d)
        && resp.status() == axum::http::StatusCode::GATEWAY_TIMEOUT
    {
        deadline_hit(&scope, &request_id, origin, &route, &params);
    }
    disconnect.done = true;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let status = resp.status().as_u16();
    let bytes = response_bytes(&resp);
    let slow = elapsed_ms >= c.config().http.slow_request_ms as f64;
    if let Some(snapshot) = scope.profile().snapshot(Instant::now()) {
        crate::query_log::triage_profile(
            &request_id,
            origin,
            &route,
            &params,
            &snapshot,
        );
    }
    crate::query_log::http_request(
        &request_id,
        origin,
        &method,
        &route,
        &params,
        status,
        bytes,
        elapsed_ms,
        slow,
    );
    if slow {
        crate::query_log::slow_request(
            &request_id,
            origin,
            &method,
            &route,
            &params,
            status,
            elapsed_ms,
            c.config().http.slow_request_ms,
        );
    }
    // Keep the unused mut warning away if future edits remove mutation.
    let _ = &mut resp;
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_ids_are_strict_and_unique() {
        let a = new_request_id();
        let b = new_request_id();
        assert_ne!(a, b);
        assert!(is_strict_id(&a) && a.starts_with("req-"), "{a}");
        assert!(is_strict_id(&b), "{b}");
        let scope = QueryScope::background(QueryOrigin::Collector, None);
        let q1 = scope.next_query_id();
        let q2 = scope.next_query_id();
        assert!(is_strict_id(&q1) && q1.starts_with("pm-bg-"), "{q1}");
        assert_ne!(q1, q2);
        assert!(q1.ends_with("-1") && q2.ends_with("-2"), "{q1} {q2}");
    }

    #[test]
    fn budget_rules_bound_admission_and_effective_statement_timeout() {
        assert_eq!(MIN_SEND_REMAINING_MS, 250);
        assert_eq!(EXECUTION_MARGIN_MS, 250);
        let exhausted = QueryBudget::from_millis(250);
        assert!(exhausted.is_exhausted());
        assert!(exhausted.check_deadline().is_err());
        let below = QueryBudget::from_millis(249);
        assert!(below.is_exhausted());
        let expired = QueryBudget::from_millis(0);
        assert!(expired.is_exhausted());
        assert_eq!(expired.effective_statement_timeout_ms(), 1);
        let just = QueryBudget::from_millis(300);
        assert!(!just.is_exhausted());
        assert!(just.check_deadline().is_ok());
        assert!(
            just.effective_statement_timeout_ms() >= 1
                && just.effective_statement_timeout_ms() <= 51
        );
        let party = QueryBudget::from_millis(60_000);
        let max = party.effective_statement_timeout_ms();
        assert!(max > 59_000 && max <= 59_800, "{max}");
        let secs = party.max_execution_time_setting();
        let parsed: f64 = secs.parse().unwrap();
        assert!(parsed > 59.0 && parsed < 60.0, "{secs}");
    }

    #[test]
    fn store_error_display_is_safe_and_classifies_codes() {
        assert_eq!(
            StoreError::from_clickhouse_code(159).kind(),
            StoreErrorKind::Timeout
        );
        assert_eq!(
            StoreError::from_clickhouse_code(394).kind(),
            StoreErrorKind::Cancelled
        );
        assert_eq!(
            StoreError::from_clickhouse_code(202).kind(),
            StoreErrorKind::Overloaded
        );
        assert_eq!(
            StoreError::from_clickhouse_code(241).kind(),
            StoreErrorKind::Overloaded
        );
        assert_eq!(
            StoreError::from_clickhouse_code(497).kind(),
            StoreErrorKind::Unavailable
        );
        assert_eq!(
            StoreError::from_clickhouse_code(403).kind(),
            StoreErrorKind::Unavailable
        );
        assert_eq!(
            StoreError::from_http_status(408, None).kind(),
            StoreErrorKind::Timeout
        );
        assert_eq!(
            StoreError::from_http_status(408, Some(159)).kind(),
            StoreErrorKind::Timeout
        );
        assert_eq!(
            StoreError::from_clickhouse_code(394).kind(),
            StoreErrorKind::Cancelled
        );
        assert_eq!(
            StoreError::from_clickhouse_code(202).kind(),
            StoreErrorKind::Overloaded
        );
        assert!(StoreError::from_clickhouse_code(785).is_benign_kill());
        let e = StoreError::from_http_status(500, Some(241)).with_query_id("pm-req-1-1");
        let d = e.to_string();
        assert!(!d.contains("http://") && !d.contains("SELECT"), "{d}");
        assert!(!d.contains("pm-req"), "{d}");
        assert_eq!(e.code(), Some(241));
        assert_eq!(e.query_id(), Some("pm-req-1-1"));
    }

    #[test]
    fn allowlisted_params_ignore_unknown_and_bound_values() {
        let p = allowlisted_params(Some(
            "family=ipv4&protocol=stamp&range=24h&secret=leak&window=1700000000&at=2026-01-01T00:00&read=every-pair&x=%0A",
        ));
        let keys: Vec<&str> = p.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            ["family", "protocol", "range", "window", "at", "read"]
        );
        assert!(!p.iter().any(|(k, _)| k == "secret" || k == "x"));
        let long = allowlisted_params(Some(&format!("family={}", "a".repeat(100))));
        assert_eq!(long[0].1.len(), 64);
    }
}
