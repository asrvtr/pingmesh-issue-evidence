//! Per-request latency breakdown for operators and the page-latency
//! benchmark (GitHub issue #38).
//!
//! When `http.server_timing = true`, a middleware wraps each HTTP request in
//! a timing scope. The read cache reports cache outcomes and the outer model
//! load duration, [`crate::store::Store`] reports ClickHouse query time and
//! count, and the view handlers report HTML render and JSON serialise time.
//! The middleware then adds a `Server-Timing` response header and writes one
//! structured JSON line to stderr with the same fields plus the response
//! size and status.
//!
//! With `http.server_timing` off (the default), the middleware passes the
//! request through and none of the per-request recording runs. The
//! breakdown is diagnostic only: it never changes the model, the cache keys
//! or cache lifetimes.

use std::future::Future;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::HttpBody;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, header};
use axum::middleware::Next;
use axum::response::Response;

use crate::Controller;

tokio::task_local! {
    static CURRENT: RequestTiming;
}

/// A cheap handle to the current request's timing bucket.
#[derive(Clone)]
pub(crate) struct RequestTiming {
    inner: Arc<Inner>,
}

struct Inner {
    fields: Mutex<Fields>,
    load_depth: AtomicU32,
}

#[derive(Default)]
struct Fields {
    cache: Vec<(&'static str, &'static str)>,
    model_ms: f64,
    db_ms: f64,
    db_queries: u64,
    render_ms: f64,
    serialize_ms: f64,
}

impl RequestTiming {
    fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                fields: Mutex::new(Fields::default()),
                load_depth: AtomicU32::new(0),
            }),
        }
    }

    fn record_cache(&self, key: &'static str, outcome: &'static str) {
        self.inner.fields.lock().unwrap().cache.push((key, outcome));
    }

    fn add_model(&self, elapsed: Duration) {
        self.inner.fields.lock().unwrap().model_ms += elapsed.as_secs_f64() * 1000.0;
    }

    fn add_db(&self, elapsed: Duration) {
        let mut f = self.inner.fields.lock().unwrap();
        f.db_ms += elapsed.as_secs_f64() * 1000.0;
        f.db_queries += 1;
    }

    fn add_section(&self, section: Section, elapsed: Duration) {
        let mut f = self.inner.fields.lock().unwrap();
        let ms = elapsed.as_secs_f64() * 1000.0;
        match section {
            Section::Render => f.render_ms += ms,
            Section::Serialize => f.serialize_ms += ms,
        }
    }

    fn snapshot(&self, total: Duration, bytes: u64) -> Snapshot {
        let f = self.inner.fields.lock().unwrap();
        Snapshot {
            total_ms: round3(total.as_secs_f64() * 1000.0),
            cache: f
                .cache
                .iter()
                .map(|(key, outcome)| format!("{key}={outcome}"))
                .collect::<Vec<_>>()
                .join(","),
            model_ms: round3(f.model_ms),
            db_ms: round3(f.db_ms),
            db_queries: f.db_queries,
            render_ms: round3(f.render_ms),
            serialize_ms: round3(f.serialize_ms),
            bytes,
        }
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn ms(v: f64) -> String {
    format!("{v:.3}")
}

/// What one request spent, as exposed in `Server-Timing` and the log line.
#[derive(Debug, PartialEq)]
struct Snapshot {
    total_ms: f64,
    cache: String,
    model_ms: f64,
    db_ms: f64,
    db_queries: u64,
    render_ms: f64,
    serialize_ms: f64,
    bytes: u64,
}

impl Snapshot {
    fn server_timing_header(&self) -> String {
        let mut parts = vec![format!("total;dur={}", ms(self.total_ms))];
        if !self.cache.is_empty() {
            let desc = self.cache.replace('"', "'");
            parts.push(format!("cache;desc=\"{desc}\""));
        }
        parts.push(format!("model;dur={}", ms(self.model_ms)));
        parts.push(format!(
            "db;dur={};desc=\"{} queries\"",
            ms(self.db_ms),
            self.db_queries
        ));
        parts.push(format!("render;dur={}", ms(self.render_ms)));
        parts.push(format!("serialize;dur={}", ms(self.serialize_ms)));
        parts.push(format!("bytes;desc=\"{}\"", self.bytes));
        parts.join(", ")
    }

    fn log_line(&self, method: &str, path: &str, status: u16) -> String {
        serde_json::json!({
            "event": "http_request",
            "method": method,
            "path": path,
            "status": status,
            "bytes": self.bytes,
            "total_ms": self.total_ms,
            "cache": self.cache,
            "model_ms": self.model_ms,
            "db_ms": self.db_ms,
            "db_queries": self.db_queries,
            "render_ms": self.render_ms,
            "serialize_ms": self.serialize_ms,
        })
        .to_string()
    }
}

/// Which serialisable part of the response a handler is timing.
#[derive(Clone, Copy)]
pub(crate) enum Section {
    Render,
    Serialize,
}

/// Stable stage labels for latency breakdowns and structured lifecycle
/// logs. Handlers and read-path stages use these names so slow/timeout
/// events can be correlated without exposing SQL or parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum Stage {
    Request,
    Read,
    ChunkHourly,
    ChunkMinute,
    Decode,
    Judge,
    Model,
    Claims,
    Hydration,
    Render,
    Serialize,
    Rollup,
    Pending,
    Housekeeping,
}

#[allow(dead_code)]
impl Stage {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Stage::Request => "request",
            Stage::Read => "read",
            Stage::ChunkHourly => "chunk_hourly",
            Stage::ChunkMinute => "chunk_minute",
            Stage::Decode => "decode",
            Stage::Judge => "judge",
            Stage::Model => "model",
            Stage::Claims => "claims",
            Stage::Hydration => "hydration",
            Stage::Render => "render",
            Stage::Serialize => "serialize",
            Stage::Rollup => "rollup",
            Stage::Pending => "pending",
            Stage::Housekeeping => "housekeeping",
        }
    }
}

/// Returns the current request's timing handle, if this request is being
/// timed. Spawned helper tasks must capture and re-scope this handle to
/// keep reporting under the request they belong to.
pub(crate) fn current() -> Option<RequestTiming> {
    CURRENT.try_with(Clone::clone).ok()
}

/// Runs `fut` inside `timing`'s scope when there is one.
pub(crate) async fn in_scope<F: Future>(timing: Option<RequestTiming>, fut: F) -> F::Output {
    match timing {
        Some(t) => CURRENT.scope(t, fut).await,
        None => fut.await,
    }
}

/// Records the outcome of one read-cache lookup for the current request.
pub(crate) fn cache_event(key: &'static str, outcome: &'static str) {
    if let Ok(t) = CURRENT.try_with(Clone::clone) {
        t.record_cache(key, outcome);
    }
}

/// Measures one synchronous render or serialise step for the current
/// request. Outside a timing scope this is a plain call.
pub(crate) fn time_section<T>(section: Section, f: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let out = f();
    if let Ok(t) = CURRENT.try_with(Clone::clone) {
        t.add_section(section, start.elapsed());
    }
    out
}

/// Times the outermost read-model load in the current request. Nested loads
/// (for example Problems loading the Matrix) do not double-count the model
/// time; their ClickHouse time is still counted separately in `db`.
#[must_use]
pub(crate) struct LoadClock {
    timing: Option<RequestTiming>,
    outer: bool,
    started: Instant,
}

impl Drop for LoadClock {
    fn drop(&mut self) {
        if let Some(t) = &self.timing {
            t.inner.load_depth.fetch_sub(1, Ordering::Relaxed);
            if self.outer {
                t.add_model(self.started.elapsed());
            }
        }
    }
}

pub(crate) fn begin_load() -> LoadClock {
    let timing = current();
    let outer = match &timing {
        Some(t) => t.inner.load_depth.fetch_add(1, Ordering::Relaxed) == 0,
        None => false,
    };
    LoadClock {
        timing,
        outer,
        started: Instant::now(),
    }
}

/// Times one ClickHouse HTTP call in the current request.
#[must_use]
pub(crate) struct DbClock {
    timing: Option<RequestTiming>,
    started: Instant,
}

impl Drop for DbClock {
    fn drop(&mut self) {
        if let Some(t) = &self.timing {
            t.add_db(self.started.elapsed());
        }
    }
}

pub(crate) fn begin_db() -> DbClock {
    DbClock {
        timing: current(),
        started: Instant::now(),
    }
}

/// HTTP middleware: adds `Server-Timing` and a structured request log when
/// `http.server_timing` is enabled. It is a pass-through otherwise.
pub(crate) async fn middleware(State(c): State<Controller>, req: Request, next: Next) -> Response {
    if !c.config().http.server_timing {
        return next.run(req).await;
    }
    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();
    let timing = RequestTiming::new();
    let started = Instant::now();
    let mut resp = CURRENT.scope(timing.clone(), next.run(req)).await;
    let elapsed = started.elapsed();
    let bytes = resp
        .body()
        .size_hint()
        .exact()
        .or_else(|| {
            resp.headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<usize>().ok())
                .map(|n| n as u64)
        })
        .unwrap_or(0);
    let snapshot = timing.snapshot(elapsed, bytes);
    let header_value = snapshot.server_timing_header();
    if let Ok(value) = HeaderValue::from_str(&header_value) {
        resp.headers_mut().insert("server-timing", value);
    }
    eprintln!(
        "{}",
        snapshot.log_line(&method, &path, resp.status().as_u16())
    );
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_breakdown_reports_cache_model_db_render_and_bytes() {
        let timing = RequestTiming::new();
        let snapshot = CURRENT
            .scope(timing.clone(), async {
                timing.record_cache("matrix", "miss");
                timing.record_cache("baselines", "miss");
                {
                    let _load = begin_load();
                    {
                        let _db = begin_db();
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                    let _ = time_section(Section::Serialize, || {
                        std::thread::sleep(Duration::from_millis(1));
                        1
                    });
                }
                let _ = time_section(Section::Render, || 2);
                timing.snapshot(Duration::from_millis(5), 1234)
            })
            .await;
        assert_eq!(snapshot.cache, "matrix=miss,baselines=miss");
        assert_eq!(snapshot.bytes, 1234);
        assert!(snapshot.model_ms >= 1.5, "{snapshot:?}");
        assert!(snapshot.db_ms >= 1.5, "{snapshot:?}");
        assert_eq!(snapshot.db_queries, 1);
        assert!(snapshot.serialize_ms >= 0.5, "{snapshot:?}");
        let header = snapshot.server_timing_header();
        assert!(header.contains("total;dur=5.000"), "{header}");
        assert!(
            header.contains("cache;desc=\"matrix=miss,baselines=miss\""),
            "{header}"
        );
        assert!(header.contains("db;dur="), "{header}");
        assert!(header.contains("render;dur="), "{header}");
        assert!(header.contains("serialize;dur="), "{header}");
        assert!(header.contains("bytes;desc=\"1234\""), "{header}");
        let log = snapshot.log_line("GET", "/api/matrix", 200);
        for field in [
            "\"event\":\"http_request\"",
            "\"path\":\"/api/matrix\"",
            "\"status\":200",
            "\"bytes\":1234",
            "\"db_queries\":1",
            "\"render_ms\"",
            "\"serialize_ms\"",
            "\"model_ms\"",
        ] {
            assert!(log.contains(field), "{field} missing from {log}");
        }
    }

    #[tokio::test]
    async fn a_nested_load_counts_model_time_once_and_db_time_separately() {
        let timing = RequestTiming::new();
        let snapshot = CURRENT
            .scope(timing.clone(), async {
                {
                    let _outer = begin_load();
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    {
                        let _inner = begin_load();
                        let _db = begin_db();
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                }
                timing.snapshot(Duration::from_millis(50), 0)
            })
            .await;
        // Outer load included the inner 25 ms, so model is ~50 ms, not the
        // ~75 ms a nested double count would produce.
        assert!(
            snapshot.model_ms >= 30.0 && snapshot.model_ms < 70.0,
            "nested model time double counted: {snapshot:?}"
        );
        assert_eq!(snapshot.db_queries, 1);
        assert!(snapshot.db_ms >= 20.0, "{snapshot:?}");
    }
}
