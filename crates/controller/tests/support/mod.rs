//! Seam 2 test support: the real Controller with fakes at its edges.
//!
//! - [`FakeTransport`]: a scripted Agent transport that records every pull.
//! - [`ManualClock`]: a Clock the test moves by hand.
//! - [`clickhouse`]: a real ClickHouse in Docker, one database per test.
//! - [`TestController`]: all of the above wired to a real [`Controller`]
//!   serving HTTP on 127.0.0.1:0. Tests observe it only over HTTP.
//!
//! Export streams are built from the contract types in `pingmesh_export`.
//!
//! Use from an integration test with `mod support;`.

#![allow(dead_code)]

pub use pingmesh_testkit::clickhouse;

pub mod alerts;
pub mod cloud;
pub mod inventory;
pub mod triage_production;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pingmesh_controller::config::{ClickHouseConfig, ControllerConfig, HttpConfig, ProbeConfig};
use pingmesh_controller::{AgentTransport, Clock, Controller, TransportError};
use pingmesh_export::{
    ExportLine, FORMAT_VERSION, Family, PairWindow, ProbeHealth, Protocol, Window, sparse_from_rtts,
};
use serde_json::Value;
use tokio::sync::Notify;

// ---------------------------------------------------------------- ClickHouse gate

/// A tiny reverse proxy in front of the test ClickHouse that can hold one
/// request matching a SQL substring until the test releases it. This makes
/// slow-read races deterministic regardless of how fast ClickHouse finishes
/// the real query.
pub struct ClickHouseGate {
    url: String,
    state: ProxyState,
    task: tokio::task::JoinHandle<()>,
}

#[derive(Clone)]
struct ProxyState {
    target: String,
    client: reqwest::Client,
    gate: Arc<Mutex<Option<QueryGate>>>,
}

struct QueryGate {
    needle: String,
    started: Arc<Notify>,
    release: Arc<Notify>,
}

impl ClickHouseGate {
    /// Starts a proxy in front of `clickhouse_url` on a free loopback port.
    pub async fn start(clickhouse_url: &str) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = ProxyState {
            target: clickhouse_url.trim_end_matches('/').to_string(),
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            gate: Arc::new(Mutex::new(None)),
        };
        let app = axum::Router::new()
            .fallback(proxy_request)
            .with_state(state.clone());
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self { url, state, task }
    }

    /// The proxy URL to give the Controller's `[clickhouse]` config.
    pub fn url(&self) -> String {
        self.url.clone()
    }

    /// Holds the next request whose body or query string contains `needle`.
    /// Returns `(started, release)` notifies: `started` fires when the
    /// matching request reaches the gate and `release` lets it proceed to
    /// ClickHouse.
    pub fn hold_next_containing(&self, needle: &str) -> (Arc<Notify>, Arc<Notify>) {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        *self.state.gate.lock().unwrap() = Some(QueryGate {
            needle: needle.to_string(),
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        });
        (started, release)
    }
}

impl Drop for ClickHouseGate {
    fn drop(&mut self) {
        self.task.abort();
    }
}

// ---------------------------------------------------------------- lifecycle proxy

/// One request seen by [`LifecycleProxy`].
#[derive(Clone, Debug)]
pub struct RecordedRequest {
    pub method: String,
    pub path_and_query: String,
    pub body: String,
}

impl RecordedRequest {
    /// The URL query string (without `?`).
    pub fn query_string(&self) -> &str {
        self.path_and_query
            .split_once('?')
            .map(|(_, q)| q)
            .unwrap_or("")
    }
    pub fn contains(&self, needle: &str) -> bool {
        self.path_and_query.contains(needle) || self.body.contains(needle)
    }
    /// The decoded SQL body for a statement sent as body, or empty.
    pub fn sql(&self) -> &str {
        &self.body
    }
}

enum ProxyRuleAction {
    Fail {
        status: u16,
        body: String,
        fired: Option<Arc<Notify>>,
    },
    Hold {
        started: Arc<Notify>,
        release: Arc<Notify>,
    },
    RewriteAndStrip {
        body: String,
    },
    HoldAndStrip {
        body: String,
        started: Arc<Notify>,
        release: Arc<Notify>,
    },
}

struct ProxyRule {
    needle: String,
    action: ProxyRuleAction,
}

#[derive(Clone)]
struct LifecycleProxyState {
    target: String,
    client: reqwest::Client,
    recorded: Arc<Mutex<Vec<RecordedRequest>>>,
    rules: Arc<Mutex<Vec<ProxyRule>>>,
}

/// A recording, failing, holding and rewriting proxy for the query
/// lifecycle tests. Every request is recorded, one-shot rules can match a
/// request by a substring of its query string or body, and
/// `rewrite_and_strip` replaces the SQL with a controlled long query while
/// stripping `max_execution_time`, `timeout_overflow_mode`, `readonly` and
/// `cancel_http_readonly_queries_on_client_close` so a forced-KILL
/// fallback test leaves the upstream query running until the KILL arrives.
pub struct LifecycleProxy {
    url: String,
    state: LifecycleProxyState,
    task: tokio::task::JoinHandle<()>,
}

impl LifecycleProxy {
    pub async fn start(clickhouse_url: &str) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = LifecycleProxyState {
            target: clickhouse_url.trim_end_matches('/').to_string(),
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            recorded: Arc::new(Mutex::new(Vec::new())),
            rules: Arc::new(Mutex::new(Vec::new())),
        };
        let app = axum::Router::new()
            .fallback(lifecycle_proxy_request)
            .with_state(state.clone());
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self { url, state, task }
    }

    pub fn url(&self) -> String {
        self.url.clone()
    }

    pub fn recorded(&self) -> Vec<RecordedRequest> {
        self.state.recorded.lock().unwrap().clone()
    }

    pub fn clear_recorded(&self) {
        self.state.recorded.lock().unwrap().clear();
    }

    pub fn fail_next_containing(&self, needle: &str, status: u16, body: &str) {
        self.state.rules.lock().unwrap().push(ProxyRule {
            needle: needle.to_string(),
            action: ProxyRuleAction::Fail {
                status,
                body: body.to_string(),
                fired: None,
            },
        });
    }

    /// Like [`Self::fail_next_containing`], plus a notification fired when
    /// the one-shot rule is consumed (for deterministic race tests).
    pub fn fail_next_containing_with_notify(
        &self,
        needle: &str,
        status: u16,
        body: &str,
    ) -> Arc<Notify> {
        let fired = Arc::new(Notify::new());
        self.state.rules.lock().unwrap().push(ProxyRule {
            needle: needle.to_string(),
            action: ProxyRuleAction::Fail {
                status,
                body: body.to_string(),
                fired: Some(Arc::clone(&fired)),
            },
        });
        fired
    }

    /// Holds the matched request before forwarding it to ClickHouse, then
    /// forwards it with the rewritten body and stripped deadline/cancel
    /// query parameters. Used to start a read after a cleanup KILL.
    pub fn hold_and_strip_next_containing(
        &self,
        needle: &str,
        body: &str,
    ) -> (Arc<Notify>, Arc<Notify>) {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        self.state.rules.lock().unwrap().push(ProxyRule {
            needle: needle.to_string(),
            action: ProxyRuleAction::HoldAndStrip {
                body: body.to_string(),
                started: Arc::clone(&started),
                release: Arc::clone(&release),
            },
        });
        (started, release)
    }

    pub fn hold_next_containing(&self, needle: &str) -> (Arc<Notify>, Arc<Notify>) {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        self.state.rules.lock().unwrap().push(ProxyRule {
            needle: needle.to_string(),
            action: ProxyRuleAction::Hold {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
            },
        });
        (started, release)
    }

    pub fn rewrite_and_strip_next_containing(&self, needle: &str, body: &str) {
        self.state.rules.lock().unwrap().push(ProxyRule {
            needle: needle.to_string(),
            action: ProxyRuleAction::RewriteAndStrip {
                body: body.to_string(),
            },
        });
    }
}

impl Drop for LifecycleProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn url_decode(s: &str) -> String {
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
                let hex = |b: u8| match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                };
                if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    out.push(hi * 16 + lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn strip_query_params(query: &str, names: &[&str]) -> String {
    query
        .split('&')
        .filter(|part| {
            let key = part.split_once('=').map(|(k, _)| k).unwrap_or(part);
            !names.contains(&key)
        })
        .collect::<Vec<_>>()
        .join("&")
}

async fn lifecycle_proxy_request(
    axum::extract::State(state): axum::extract::State<LifecycleProxyState>,
    req: axum::extract::Request,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let (parts, body) = req.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX)
        .await
        .unwrap_or_default();
    let mut body_bytes = body.to_vec();
    let mut query_string = parts.uri.query().unwrap_or("").to_string();
    let path = parts.uri.path().to_string();
    let record = RecordedRequest {
        method: parts.method.to_string(),
        path_and_query: parts
            .uri
            .path_and_query()
            .map(|p| p.as_str().to_string())
            .unwrap_or_else(|| path.clone()),
        body: String::from_utf8_lossy(&body).into_owned(),
    };
    state.recorded.lock().unwrap().push(record.clone());
    let mut text = format!("{}\n{}", record.body, record.path_and_query);
    // INSERT/DDL statements travel in the URL `query` parameter (encoded),
    // so include its decoded form for substring rules.
    if let Some(q) = record.path_and_query.split_once('?').map(|(_, q)| q) {
        for part in q.split('&') {
            if let Some((k, v)) = part.split_once('=')
                && k == "query"
            {
                text.push_str(&format!("\n{}", url_decode(v)));
            }
        }
    }
    let action = {
        let mut rules = state.rules.lock().unwrap();
        let pos = rules.iter().position(|r| text.contains(&r.needle));
        pos.map(|i| rules.remove(i).action)
    };
    match action {
        Some(ProxyRuleAction::Fail { status, body, fired }) => {
            if let Some(fired) = fired {
                fired.notify_one();
            }
            let code = axum::http::StatusCode::from_u16(status)
                .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
            return (code, body).into_response();
        }
        Some(ProxyRuleAction::Hold { started, release }) => {
            started.notify_one();
            release.notified().await;
        }
        Some(ProxyRuleAction::RewriteAndStrip { body }) => {
            body_bytes = body.into_bytes();
            query_string = strip_query_params(
                &query_string,
                &[
                    "max_execution_time",
                    "timeout_overflow_mode",
                    "readonly",
                    "cancel_http_readonly_queries_on_client_close",
                ],
            );
        }
        Some(ProxyRuleAction::HoldAndStrip {
            body: rewrite_body,
            started,
            release,
        }) => {
            // Forward on a detached task once released, even if the
            // Controller has already closed its connection to the proxy
            // (as it does when the request deadline fires). This models an
            // upstream read that starts/continues after the client close and
            // after an early KILL observed it as not yet registered.
            let target = state.target.clone();
            let client = state.client.clone();
            let method = parts.method.clone();
            let path = path.clone();
            let forwarded_query = strip_query_params(
                &query_string,
                &[
                    "max_execution_time",
                    "timeout_overflow_mode",
                    "readonly",
                    "cancel_http_readonly_queries_on_client_close",
                ],
            );
            let forwarded_body = rewrite_body.into_bytes();
            let headers: Vec<(String, Vec<u8>)> = parts
                .headers
                .iter()
                .filter(|(name, _)| !skip_proxy_header(name.as_str()))
                .map(|(name, value)| {
                    (name.as_str().to_string(), value.as_bytes().to_vec())
                })
                .collect();
            tokio::spawn(async move {
                release.notified().await;
                let url = if forwarded_query.is_empty() {
                    format!("{target}{path}")
                } else {
                    format!("{target}{path}?{forwarded_query}")
                };
                let mut builder = client.request(
                    reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap(),
                    &url,
                );
                for (name, value) in &headers {
                    builder = builder.header(name.as_str(), value.as_slice());
                }
                let _ = builder.body(forwarded_body).send().await;
            });
            started.notify_one();
            return std::future::pending::<axum::response::Response>().await;
        }
        None => {}
    }
    let url = if query_string.is_empty() {
        format!("{}{}", state.target, path)
    } else {
        format!("{}{}?{}", state.target, path, query_string)
    };
    let mut builder = state.client.request(
        reqwest::Method::from_bytes(parts.method.as_str().as_bytes()).unwrap(),
        &url,
    );
    for (name, value) in &parts.headers {
        let lower = name.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "host" | "content-length" | "connection" | "transfer-encoding" | "accept-encoding"
        ) {
            continue;
        }
        builder = builder.header(name.as_str(), value.as_bytes());
    }
    let response = match builder.body(body_bytes).send().await {
        Ok(response) => response,
        Err(_) => {
            return (
                axum::http::StatusCode::BAD_GATEWAY,
                "ClickHouse gate upstream error",
            )
                .into_response();
        }
    };
    let status = axum::http::StatusCode::from_u16(response.status().as_u16())
        .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    let mut out = axum::response::Response::builder().status(status);
    for (name, value) in response.headers() {
        let lower = name.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "content-length" | "connection" | "transfer-encoding" | "accept-encoding"
        ) {
            continue;
        }
        out = out.header(name.as_str(), value.as_bytes());
    }
    let bytes = response.bytes().await.unwrap_or_default();
    out.body(axum::body::Body::from(bytes)).unwrap()
}

fn skip_proxy_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "host" | "content-length" | "connection" | "transfer-encoding" | "accept-encoding"
    )
}

async fn proxy_request(
    axum::extract::State(state): axum::extract::State<ProxyState>,
    req: axum::extract::Request,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    let (parts, body) = req.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX)
        .await
        .unwrap_or_default();
    let mut text = String::from_utf8_lossy(&body).into_owned();
    if let Some(query) = parts.uri.query() {
        text.push('\n');
        text.push_str(query);
    }
    let gate = {
        let mut slot = state.gate.lock().unwrap();
        match slot.as_ref() {
            Some(gate) if text.contains(&gate.needle) => slot.take(),
            _ => None,
        }
    };
    if let Some(gate) = gate {
        gate.started.notify_one();
        gate.release.notified().await;
    }

    let path = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let url = format!("{}{}", state.target, path);
    let method = match reqwest::Method::from_bytes(parts.method.as_str().as_bytes()) {
        Ok(method) => method,
        Err(e) => return (axum::http::StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let mut builder = state.client.request(method, &url);
    for (name, value) in &parts.headers {
        if skip_proxy_header(name.as_str()) {
            continue;
        }
        builder = builder.header(name.as_str(), value.as_bytes());
    }
    let response = match builder.body(body).send().await {
        Ok(response) => response,
        Err(e) => {
            return (
                axum::http::StatusCode::BAD_GATEWAY,
                format!("ClickHouse gate upstream error: {e}"),
            )
                .into_response();
        }
    };
    let status = match axum::http::StatusCode::from_u16(response.status().as_u16()) {
        Ok(status) => status,
        Err(e) => return (axum::http::StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
    };
    let mut builder = axum::http::Response::builder().status(status);
    for (name, value) in response.headers() {
        if skip_proxy_header(name.as_str()) {
            continue;
        }
        builder = builder.header(name.as_str(), value.as_bytes());
    }
    let bytes = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(e) => {
            return (
                axum::http::StatusCode::BAD_GATEWAY,
                format!("ClickHouse gate response error: {e}"),
            )
                .into_response();
        }
    };
    builder
        .body(axum::body::Body::from(bytes))
        .unwrap_or_else(|_| axum::http::StatusCode::BAD_GATEWAY.into_response())
}

// ---------------------------------------------------------------- transport

/// One pull the Controller made: which Probe, with which cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pull {
    pub metro: String,
    pub since: Option<String>,
}

/// An Agent transport that answers each Probe's pulls from a script, in
/// order, and records every pull. A pull with nothing scripted fails, unless
/// the transport is [`FakeTransport::over`] some [`FakeAgents`], which then
/// answer it.
#[derive(Clone, Default)]
pub struct FakeTransport {
    inner: Arc<Mutex<FakeInner>>,
    agents: Option<FakeAgents>,
}

#[derive(Default)]
struct FakeInner {
    scripts: HashMap<String, VecDeque<Result<String, String>>>,
    early_scripts: HashMap<String, VecDeque<Result<Option<String>, String>>>,
    pulls: Vec<Pull>,
    early_pulls: Vec<Pull>,
    cut_off: HashSet<String>,
    agent_calls: Vec<AgentCall>,
    install_fails: HashSet<String>,
    events: Vec<String>,
    binary_versions: HashMap<std::path::PathBuf, String>,
    agent_versions: HashMap<String, String>,
    installs_change_nothing: HashSet<String>,
    export_gates: HashMap<String, (Arc<Notify>, Arc<Notify>)>,
    trace_calls: Vec<TraceCall>,
    trace_hops: HashMap<(String, String), Vec<String>>,
    trace_losses: HashMap<(String, String), Vec<f64>>,
    trace_reports: HashMap<(String, String), String>,
    trace_docs: HashMap<(String, String), String>,
    hostnames: HashMap<String, String>,
    host_state_outputs: HashMap<String, String>,
    host_state_fails: HashMap<String, String>,
    host_state_calls: Vec<String>,
    trace_fails: HashMap<String, String>,
    trace_delay_ms: u64,
    virtual_trace: Option<VirtualTrace>,
    traces_in_flight: usize,
    max_traces_in_flight: usize,
    traces_in_flight_on: HashMap<String, usize>,
    max_traces_in_flight_on: HashMap<String, usize>,
    install_delay_ms: u64,
    installs_in_flight: usize,
    max_installs_in_flight: usize,
}

#[derive(Clone)]
struct VirtualTrace {
    clock: ManualClock,
    secs: i64,
    state: Arc<Mutex<VirtualTraceState>>,
}

struct VirtualTraceState {
    next_id: u64,
    deadlines: Vec<(u64, i64)>,
    last_change: std::time::Instant,
}

impl Default for VirtualTraceState {
    fn default() -> Self {
        Self {
            next_id: 0,
            deadlines: Vec::new(),
            last_change: std::time::Instant::now(),
        }
    }
}

struct InFlightGuard {
    inner: Arc<Mutex<FakeInner>>,
    source: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut inner = self.inner.lock().unwrap();
        inner.traces_in_flight = inner.traces_in_flight.saturating_sub(1);
        if let Some(on) = inner.traces_in_flight_on.get_mut(&self.source) {
            *on = on.saturating_sub(1);
        }
    }
}

/// One `pingmesh agent trace` the Controller asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceCall {
    pub source: String,
    pub peer: String,
    pub family: u8,
    pub protocol: String,
    pub count: u32,
}

/// Agents that keep the Windows they finish and answer `export` from the
/// cursor like the real Agent does: every Window after the cursor, then a
/// cursor (the start of the last Window exported; the cursor given if there
/// are none). Share one between Controllers (each one's transport is
/// [`FakeTransport::over`] it) and each pulls with its own cursor.
#[derive(Clone, Default)]
pub struct FakeAgents {
    inner: Arc<Mutex<AgentsInner>>,
}

#[derive(Default)]
struct AgentsInner {
    windows: HashMap<String, Vec<Window>>,
    down: HashSet<String>,
    replay_everything: bool,
    cut_next: HashMap<String, usize>,
    early_streams: HashMap<String, Result<Option<String>, String>>,
}

impl FakeAgents {
    /// The Agent of `window.metro` finishes this Window.
    pub fn finish(&self, window: Window) {
        let mut inner = self.inner.lock().unwrap();
        let list = inner.windows.entry(window.metro.clone()).or_default();
        list.push(window);
        list.sort_by_key(|w| w.start);
    }

    /// While down, pulls of `metro` fail (e.g. SSH cannot connect). The
    /// Agent keeps pinging and finishing Windows meanwhile.
    pub fn set_down(&self, metro: &str, down: bool) {
        let mut inner = self.inner.lock().unwrap();
        if down {
            inner.down.insert(metro.to_string());
        } else {
            inner.down.remove(metro);
        }
    }

    /// While set, every export ignores the cursor and sends every Window
    /// again, as if the Controller had lost its place.
    pub fn replay_everything(&self, on: bool) {
        self.inner.lock().unwrap().replay_everything = on;
    }

    /// Makes `metro`'s early-trace outbox export always return this stream
    /// (or fail, or behave like an old Agent with `Ok(None)`). Shared across
    /// Controllers over the same Agents, so restart/takeover pulls replay it.
    pub fn early_stream(&self, metro: &str, stream: Result<Option<String>, String>) {
        self.inner
            .lock()
            .unwrap()
            .early_streams
            .insert(metro.to_string(), stream);
    }

    fn export_traces(&self, metro: &str) -> Result<Option<String>, String> {
        let inner = self.inner.lock().unwrap();
        if inner.down.contains(metro) {
            return Err(format!("ssh: connect to host {metro}.test: timed out"));
        }
        inner.early_streams.get(metro).cloned().unwrap_or(Ok(None))
    }

    /// The next export of `metro` stops after `lines` lines (Windows, then
    /// the cursor), as if the connection dropped part-way.
    pub fn cut_next_export_after(&self, metro: &str, lines: usize) {
        self.inner
            .lock()
            .unwrap()
            .cut_next
            .insert(metro.to_string(), lines);
    }

    fn export(&self, metro: &str, since: Option<&str>) -> Result<String, String> {
        let mut inner = self.inner.lock().unwrap();
        if inner.down.contains(metro) {
            return Err(format!("ssh: connect to host {metro}.test: timed out"));
        }
        let after = match since {
            None | Some("") => None,
            Some(c) => Some(
                c.parse::<i64>()
                    .expect("this fake's cursors are Unix seconds"),
            ),
        };
        let all = inner.windows.get(metro).cloned().unwrap_or_default();
        let sent: Vec<Window> = all
            .into_iter()
            .filter(|w| inner.replay_everything || after.is_none_or(|a| w.start > a))
            .collect();
        let cursor = sent
            .last()
            .map(|w| w.start.to_string())
            .unwrap_or_else(|| since.unwrap_or_default().to_string());
        let mut stream = export_stream(&sent, &cursor);
        if let Some(keep) = inner.cut_next.remove(metro) {
            stream = stream
                .lines()
                .take(keep)
                .map(|l| format!("{l}\n"))
                .collect();
        }
        Ok(stream)
    }
}

impl FakeTransport {
    /// The hops (addresses, the last being the peer's) a trace from `source`
    /// to `peer` finds from now on.
    pub fn set_trace_path(&self, source: &str, peer: &str, hops: &[&str]) {
        self.inner.lock().unwrap().trace_hops.insert(
            (source.into(), peer.into()),
            hops.iter().map(|h| h.to_string()).collect(),
        );
    }

    /// Reverse DNS: `addr` has this name from now on.
    pub fn set_hostname(&self, addr: &str, name: &str) {
        self.inner
            .lock()
            .unwrap()
            .hostnames
            .insert(addr.into(), name.into());
    }

    /// The loss (percent) each hop of a trace from `source` to `peer` shows.
    pub fn set_trace_loss(&self, source: &str, peer: &str, losses: &[f64]) {
        self.inner
            .lock()
            .unwrap()
            .trace_losses
            .insert((source.into(), peer.into()), losses.to_vec());
    }

    /// A raw `mtr --report` text a trace from `source` to `peer` prints from
    /// now on, instead of the synthetic hops. The Agent JSON is built from
    /// it with the shared report parser, as the real `pingmesh agent trace`
    /// would print it.
    pub fn set_trace_report(&self, source: &str, peer: &str, report: &str) {
        self.inner
            .lock()
            .unwrap()
            .trace_reports
            .insert((source.into(), peer.into()), report.to_string());
    }

    /// An exact Agent JSON document a trace from `source` to `peer` prints
    /// from now on; lets a test set `addr` and `count` independently of the
    /// report and of the Controller's config.
    pub fn set_trace_doc(&self, source: &str, peer: &str, doc: Value) {
        self.inner
            .lock()
            .unwrap()
            .trace_docs
            .insert((source.into(), peer.into()), doc.to_string());
    }

    /// Go back to the synthetic hops/report for traces from `source` to `peer`.
    pub fn clear_trace_doc(&self, source: &str, peer: &str) {
        self.inner
            .lock()
            .unwrap()
            .trace_docs
            .remove(&(source.into(), peer.into()));
    }

    /// The raw `h<TAB>key<TAB>value` host-state output a Probe answers from
    /// now on.
    pub fn set_host_state_output(&self, metro: &str, output: &str) {
        self.inner
            .lock()
            .unwrap()
            .host_state_outputs
            .insert(metro.into(), output.to_string());
    }

    /// Host-state capture from `metro` fails with `why`.
    pub fn fail_host_state_from(&self, metro: &str, why: &str) {
        self.inner
            .lock()
            .unwrap()
            .host_state_fails
            .insert(metro.into(), why.to_string());
    }

    /// Every host-state capture asked for, in order.
    pub fn host_state_calls(&self) -> Vec<String> {
        self.inner.lock().unwrap().host_state_calls.clone()
    }

    /// Traces from `source` fail with `why`.
    pub fn fail_traces_from(&self, source: &str, why: &str) {
        self.inner
            .lock()
            .unwrap()
            .trace_fails
            .insert(source.into(), why.into());
    }

    /// Every trace takes this long.
    pub fn slow_traces(&self, ms: u64) {
        self.inner.lock().unwrap().trace_delay_ms = ms;
    }

    /// Simulates every trace taking `secs` seconds of the manual test
    /// clock: a wave of traces dispatched together starts at the current
    /// clock and completes when a background driver advances it by `secs`
    /// seconds, so scheduling and `started_at` timestamps can be checked
    /// without sleeping real seconds. The small real delay lets a wave's
    /// concurrent trace calls register before the clock advances.
    pub fn simulate_trace_duration(&self, clock: ManualClock, secs: i64) {
        let state = Arc::new(Mutex::new(VirtualTraceState::default()));
        let virtual_trace = VirtualTrace {
            clock: clock.clone(),
            secs,
            state: Arc::clone(&state),
        };
        self.inner.lock().unwrap().virtual_trace = Some(virtual_trace.clone());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                let mut st = state.lock().unwrap();
                // Wait until a whole wave has registered (and no completion
                // is still being processed) before advancing virtual time.
                if st.last_change.elapsed() < std::time::Duration::from_millis(300) {
                    continue;
                }
                if let Some(deadline) = st.deadlines.iter().map(|(_, at)| *at).min() {
                    if deadline > clock.now() {
                        clock.set(deadline);
                        st.last_change = std::time::Instant::now();
                    }
                }
            }
        });
    }

    /// Every Agent installation takes this long, allowing rollout tests to
    /// observe real overlap rather than instantaneous fake SSH calls.
    pub fn slow_installs(&self, ms: u64) {
        self.inner.lock().unwrap().install_delay_ms = ms;
    }

    /// The greatest number of fake Agent installations observed in flight.
    pub fn max_installs_in_flight(&self) -> usize {
        self.inner.lock().unwrap().max_installs_in_flight
    }

    /// The greatest number of fake traces observed in flight at once on one
    /// source Probe (a trace counted while it is running, i.e. its delay).
    pub fn max_traces_in_flight_on(&self, source: &str) -> usize {
        self.inner
            .lock()
            .unwrap()
            .max_traces_in_flight_on
            .get(source)
            .copied()
            .unwrap_or(0)
    }

    /// The greatest number of fake traces observed in flight at once in the
    /// fleet.
    pub fn max_traces_in_flight(&self) -> usize {
        self.inner.lock().unwrap().max_traces_in_flight
    }

    /// Every trace asked for, in order.
    pub fn trace_calls(&self) -> Vec<TraceCall> {
        self.inner.lock().unwrap().trace_calls.clone()
    }

    /// Queue an export stream for the next pull of `metro`.
    pub fn serve(&self, metro: &str, stream: String) {
        self.push(metro, Ok(stream));
    }

    /// Queue a separate early-trace outbox stream for the next early pull.
    pub fn serve_early(&self, metro: &str, stream: String) {
        self.inner
            .lock()
            .unwrap()
            .early_scripts
            .entry(metro.to_string())
            .or_default()
            .push_back(Ok(Some(stream)));
    }

    /// Make the next early-trace outbox pull of `metro` fail.
    pub fn fail_early(&self, metro: &str, why: &str) {
        self.inner
            .lock()
            .unwrap()
            .early_scripts
            .entry(metro.to_string())
            .or_default()
            .push_back(Err(why.to_string()));
    }

    /// Make the next early-trace outbox pull behave like an old Agent that
    /// does not know `export-traces` (capability-absent no-op).
    pub fn early_absent(&self, metro: &str) {
        self.inner
            .lock()
            .unwrap()
            .early_scripts
            .entry(metro.to_string())
            .or_default()
            .push_back(Ok(None));
    }

    /// Every separate early-trace outbox pull so far, in order.
    pub fn early_pulls(&self) -> Vec<Pull> {
        self.inner.lock().unwrap().early_pulls.clone()
    }

    /// The early-trace outbox cursors requested from `metro`, in order.
    pub fn early_pulls_of(&self, metro: &str) -> Vec<Option<String>> {
        self.early_pulls()
            .into_iter()
            .filter(|p| p.metro == metro)
            .map(|p| p.since)
            .collect()
    }

    /// Make the next pull of `metro` fail, e.g. SSH could not connect.
    pub fn fail(&self, metro: &str, why: &str) {
        self.push(metro, Err(why.to_string()));
    }

    /// Holds the next successful export of `metro` inside its `export` call
    /// until the returned release token is notified. The first token fires
    /// once the export has started (its pull recorded), letting a test
    /// observe a collection round paused between Probes.
    pub fn gate_export(&self, metro: &str) -> (Arc<Notify>, Arc<Notify>) {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        self.inner
            .lock()
            .unwrap()
            .export_gates
            .insert(metro.to_string(), (started.clone(), release.clone()));
        (started, release)
    }

    /// A transport that answers every pull the script does not cover from
    /// these Agents.
    pub fn over(agents: FakeAgents) -> Self {
        Self {
            agents: Some(agents),
            ..Self::default()
        }
    }

    /// Every pull so far, in order.
    pub fn pulls(&self) -> Vec<Pull> {
        self.inner.lock().unwrap().pulls.clone()
    }

    /// The pulls of one Probe, in order.
    pub fn pulls_of(&self, metro: &str) -> Vec<Option<String>> {
        self.pulls()
            .into_iter()
            .filter(|p| p.metro == metro)
            .map(|p| p.since)
            .collect()
    }

    fn push(&self, metro: &str, r: Result<String, String>) {
        self.inner
            .lock()
            .unwrap()
            .scripts
            .entry(metro.to_string())
            .or_default()
            .push_back(r);
    }
}

#[async_trait]
impl AgentTransport for FakeTransport {
    async fn export(
        &self,
        probe: &ProbeConfig,
        since: Option<&str>,
    ) -> Result<String, TransportError> {
        let (gate, result) = {
            let mut inner = self.inner.lock().unwrap();
            inner.events.push(format!("export {}", probe.metro));
            inner.pulls.push(Pull {
                metro: probe.metro.clone(),
                since: since.map(str::to_string),
            });
            if inner.cut_off.contains(&probe.metro) {
                return Err(TransportError::new(format!(
                    "ssh: connect to host {}.test: no route to host",
                    probe.metro
                )));
            }
            let result = match inner
                .scripts
                .get_mut(&probe.metro)
                .and_then(VecDeque::pop_front)
            {
                Some(Ok(stream)) => Ok(stream),
                Some(Err(why)) => Err(TransportError::new(why)),
                None => match &self.agents {
                    Some(agents) => agents
                        .export(&probe.metro, since)
                        .map_err(TransportError::new),
                    None => Err(TransportError::new(format!(
                        "nothing scripted for {}",
                        probe.metro
                    ))),
                },
            };
            (inner.export_gates.remove(&probe.metro), result)
        };
        if let Some((started, release)) = gate {
            started.notify_one();
            release.notified().await;
        }
        result
    }

    async fn export_traces(
        &self,
        probe: &ProbeConfig,
        cursor: Option<&str>,
    ) -> Result<Option<String>, TransportError> {
        let mut inner = self.inner.lock().unwrap();
        inner.early_pulls.push(Pull {
            metro: probe.metro.clone(),
            since: cursor.map(str::to_string),
        });
        if inner.cut_off.contains(&probe.metro) {
            return Err(TransportError::new(format!(
                "ssh: connect to host {}.test: no route to host",
                probe.metro
            )));
        }
        match inner
            .early_scripts
            .get_mut(&probe.metro)
            .and_then(VecDeque::pop_front)
        {
            Some(Ok(stream)) => Ok(stream),
            Some(Err(why)) => Err(TransportError::new(why)),
            None => {
                let agents = self.agents.clone();
                drop(inner);
                match agents {
                    Some(agents) => agents
                        .export_traces(&probe.metro)
                        .map_err(TransportError::new),
                    None => Ok(None),
                }
            }
        }
    }

    async fn apply_config(
        &self,
        _role: &pingmesh_controller::primary::PrimaryRole,
        probe: &ProbeConfig,
        config: &pingmesh_export::AgentConfig,
    ) -> Result<(), TransportError> {
        let mut inner = self.inner.lock().unwrap();
        inner.events.push(format!("apply-config {}", probe.metro));
        inner.agent_calls.push(AgentCall::ApplyConfig {
            metro: probe.metro.clone(),
            address: probe.address.clone(),
            config: config.clone(),
        });
        if inner.cut_off.contains(&probe.metro) {
            return Err(TransportError::new("ssh: no route to host"));
        }
        Ok(())
    }

    async fn clear_agent_windows(
        &self,
        _role: &pingmesh_controller::primary::PrimaryRole,
        probe: &ProbeConfig,
    ) -> Result<(), TransportError> {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.events.push(format!("clear-windows {}", probe.metro));
            if inner.cut_off.contains(&probe.metro) {
                return Err(TransportError::new("ssh: no route to host"));
            }
        }
        if let Some(agents) = &self.agents {
            agents.inner.lock().unwrap().windows.remove(&probe.metro);
        }
        Ok(())
    }

    async fn install_agent(
        &self,
        _role: &pingmesh_controller::primary::PrimaryRole,
        probe: &ProbeConfig,
        binary: &std::path::Path,
    ) -> Result<(), TransportError> {
        let delay = {
            let mut inner = self.inner.lock().unwrap();
            inner.events.push(format!("install {}", probe.metro));
            inner.agent_calls.push(AgentCall::Install {
                metro: probe.metro.clone(),
                address: probe.address.clone(),
                binary: binary.to_path_buf(),
            });
            inner.installs_in_flight += 1;
            inner.max_installs_in_flight =
                inner.max_installs_in_flight.max(inner.installs_in_flight);
            inner.install_delay_ms
        };
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
        let mut inner = self.inner.lock().unwrap();
        inner.installs_in_flight -= 1;
        if inner.cut_off.contains(&probe.metro) || inner.install_fails.contains(&probe.metro) {
            return Err(TransportError::new("ssh: connection refused"));
        }
        if !inner.installs_change_nothing.contains(&probe.metro) {
            let version = inner
                .binary_versions
                .get(binary)
                .cloned()
                .unwrap_or_else(|| format!("unknown binary {}", binary.display()));
            inner.agent_versions.insert(probe.metro.clone(), version);
        }
        Ok(())
    }

    async fn reverse_dns(&self, addrs: &[String]) -> HashMap<String, String> {
        let inner = self.inner.lock().unwrap();
        addrs
            .iter()
            .filter_map(|a| inner.hostnames.get(a).map(|n| (a.clone(), n.clone())))
            .collect()
    }

    async fn trace(
        &self,
        probe: &ProbeConfig,
        peer: &str,
        family: u8,
        protocol: pingmesh_controller::TraceProtocol,
        count: u32,
    ) -> Result<String, TransportError> {
        let (hops, losses, report, doc, delay, virtual_trace) = {
            let mut inner = self.inner.lock().unwrap();
            inner.trace_calls.push(TraceCall {
                source: probe.metro.clone(),
                peer: peer.to_string(),
                family,
                protocol: protocol.as_str().to_string(),
                count,
            });
            if let Some(why) = inner.trace_fails.get(&probe.metro) {
                return Err(TransportError::new(why.clone()));
            }
            let key = (probe.metro.clone(), peer.to_string());
            let hops = inner
                .trace_hops
                .get(&key)
                .cloned()
                .unwrap_or_else(|| vec!["10.0.0.1".into(), format!("192.0.2.{}", peer.len())]);
            let losses = inner.trace_losses.get(&key).cloned().unwrap_or_default();
            let report = inner.trace_reports.get(&key).cloned();
            let doc = inner.trace_docs.get(&key).cloned();
            (
                hops,
                losses,
                report,
                doc,
                inner.trace_delay_ms,
                inner.virtual_trace.clone(),
            )
        };
        let in_flight = if delay > 0 || virtual_trace.is_some() {
            {
                let mut inner = self.inner.lock().unwrap();
                inner.traces_in_flight += 1;
                inner.max_traces_in_flight = inner.max_traces_in_flight.max(inner.traces_in_flight);
                let on = inner
                    .traces_in_flight_on
                    .entry(probe.metro.clone())
                    .or_default();
                *on += 1;
                let on_now = *on;
                let max = inner
                    .max_traces_in_flight_on
                    .entry(probe.metro.clone())
                    .or_default();
                *max = (*max).max(on_now);
            }
            let guard = InFlightGuard {
                inner: self.inner.clone(),
                source: probe.metro.clone(),
            };
            if let Some(vt) = virtual_trace {
                let (id, deadline) = {
                    let mut st = vt.state.lock().unwrap();
                    st.next_id += 1;
                    let id = st.next_id;
                    let deadline = vt.clock.now() + vt.secs;
                    st.deadlines.push((id, deadline));
                    st.last_change = std::time::Instant::now();
                    (id, deadline)
                };
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    if vt.clock.now() >= deadline {
                        break;
                    }
                }
                {
                    let mut st = vt.state.lock().unwrap();
                    st.deadlines.retain(|(other, _)| *other != id);
                    st.last_change = std::time::Instant::now();
                }
            } else {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            }
            Some(guard)
        } else {
            None
        };
        if let Some(doc) = doc {
            drop(in_flight);
            return Ok(doc);
        }
        if let Some(raw) = report {
            let parsed = pingmesh_export::mtr::parse_report(&raw);
            let dest = parsed
                .last()
                .and_then(|h| h.addr.clone())
                .unwrap_or_default();
            let hops_json: Vec<Value> = parsed
                .iter()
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
            drop(in_flight);
            return Ok(serde_json::json!({"format": 1, "peer": peer, "addr": dest,
                "family": family, "protocol": protocol.as_str(), "count": count,
                "hops": hops_json, "raw": raw})
            .to_string());
        }
        drop(in_flight);
        let dest = hops.last().cloned().unwrap_or_default();
        let loss = |i: usize| losses.get(i).copied().unwrap_or(0.0);
        let hops_json: Vec<Value> = hops
            .iter()
            .enumerate()
            .map(|(i, a)| {
                serde_json::json!({"ttl": i + 1, "addr": a, "addrs": [a.clone()], "loss_pct": loss(i), "sent": count,
                    "last_ms": 1.0, "avg_ms": 1.0, "best_ms": 1.0, "worst_ms": 1.0, "stdev_ms": 0.0})
            })
            .collect();
        // The report as `mtr --report --report-wide -n` prints it.
        let mut raw = format!(
            "Start: 2026-01-01T00:00:00+0000\nHOST: {:<40} Loss%   Snt   Last   Avg  Best  Wrst StDev\n",
            probe.metro
        );
        for (i, a) in hops.iter().enumerate() {
            raw += &format!(
                "{:>3}.|-- {:<40} {:>5.1}% {:>5}   {:>4.1} {:>4.1} {:>5.1} {:>5.1} {:>5.1}\n",
                i + 1,
                a,
                loss(i),
                count,
                1.0,
                1.0,
                1.0,
                1.0,
                0.0
            );
        }
        Ok(
            serde_json::json!({"format": 1, "peer": peer, "addr": dest, "family": family,
            "protocol": protocol.as_str(), "count": count, "hops": hops_json,
            "raw": raw})
            .to_string(),
        )
    }

    async fn host_state(&self, probe: &ProbeConfig) -> Result<String, TransportError> {
        let mut inner = self.inner.lock().unwrap();
        inner.host_state_calls.push(probe.metro.clone());
        if let Some(why) = inner.host_state_fails.get(&probe.metro) {
            return Err(TransportError::new(why.clone()));
        }
        Ok(inner
            .host_state_outputs
            .get(&probe.metro)
            .cloned()
            .unwrap_or_default())
    }

    async fn agent_version(&self, probe: &ProbeConfig) -> Result<String, TransportError> {
        let mut inner = self.inner.lock().unwrap();
        inner.events.push(format!("version {}", probe.metro));
        if inner.cut_off.contains(&probe.metro) {
            return Err(TransportError::new("ssh: no route to host"));
        }
        Ok(inner
            .agent_versions
            .get(&probe.metro)
            .cloned()
            .unwrap_or_else(|| OLD_AGENT_VERSION.to_string()))
    }
}

// ---------------------------------------------------------------- clock

/// A Clock that only moves when the test says so. Unix seconds.
#[derive(Clone)]
pub struct ManualClock(Arc<AtomicI64>);

impl ManualClock {
    pub fn at(unix_secs: i64) -> Self {
        Self(Arc::new(AtomicI64::new(unix_secs)))
    }
    pub fn set(&self, unix_secs: i64) {
        self.0.store(unix_secs, Ordering::SeqCst);
    }
    pub fn advance(&self, secs: i64) {
        self.0.fetch_add(secs, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------- export builders

/// A Window from `metro` starting at `start` (Unix seconds).
pub fn window(metro: &str, start: i64, pairs: Vec<PairWindow>) -> Window {
    Window {
        version: FORMAT_VERSION,
        metro: metro.into(),
        start,
        pairs,
        lost_pings: Vec::new(),
        health: None,
    }
}

/// The Window with these Probe health readings: `steal_pct` is the CPU
/// steal, the load is a quiet 0.2 and the clock is 1.5 ms ahead.
pub fn with_steal(mut w: Window, steal_pct: f64) -> Window {
    w.health = Some(ProbeHealth {
        steal_pct: Some(steal_pct),
        load1: Some(0.2),
        clock_offset_ms: Some(1.5),
    });
    w
}

/// IPv4 TCP Pings to `dst`, every one answered, with these RTTs in ms.
pub fn answered(dst: &str, rtts_ms: &[f64]) -> PairWindow {
    let histogram = sparse_from_rtts(rtts_ms.iter().map(|ms| (ms * 1000.0).round() as u64));
    let n = rtts_ms.len() as u32;
    PairWindow {
        dst: dst.into(),
        family: Family::Ipv4,
        protocol: Protocol::Tcp,
        sent: n,
        answered: n,
        histogram,
        reflected: None,
        forward_histogram: Vec::new(),
        reverse_histogram: Vec::new(),
    }
}

/// The same Pings plus `lost` more that were sent and never answered.
pub fn with_lost(mut pair: PairWindow, lost: u32) -> PairWindow {
    pair.sent += lost;
    pair
}

/// IPv4 TCP Pings to `dst`: `sent` of them, none answered.
pub fn unanswered(dst: &str, sent: u32) -> PairWindow {
    PairWindow {
        dst: dst.into(),
        family: Family::Ipv4,
        protocol: Protocol::Tcp,
        sent,
        answered: 0,
        histogram: Vec::new(),
        reflected: None,
        forward_histogram: Vec::new(),
        reverse_histogram: Vec::new(),
    }
}

/// `n` copies of `ms`, for building RTT lists.
pub fn times(n: usize, ms: f64) -> Vec<f64> {
    vec![ms; n]
}

/// What `pingmesh agent export` prints: the Windows, then the cursor.
pub fn export_stream(windows: &[Window], cursor: &str) -> String {
    let mut out = String::new();
    for w in windows {
        out += &serde_json::to_string(&ExportLine::Window(w.clone())).unwrap();
        out.push('\n');
    }
    out += &serde_json::to_string(&ExportLine::Cursor {
        cursor: cursor.into(),
    })
    .unwrap();
    out.push('\n');
    out
}

// ---------------------------------------------------------------- the Controller

/// Seconds after a Window ends before the Matrix shows it: the Controller's
/// arrival grace with the default config: `collector.interval_secs` (15) +
/// `ssh.command_timeout_secs` (10) + 5 s.
pub const ARRIVAL_GRACE_SECS: i64 = 15 + 10 + 5;

/// The first second at which the Window starting at `w` is the Matrix's
/// current Window (with the default collector interval).
pub fn shown_from(w: i64) -> i64 {
    w + 60 + ARRIVAL_GRACE_SECS
}

/// A Window start well inside the 90-day TTL so ClickHouse keeps the rows.
pub fn recent_window_start() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    now - now % 60 - 3600
}

/// A real Controller over a fake transport, a manual clock and its own
/// database in the test ClickHouse, serving HTTP on a free loopback port.
pub struct TestController {
    pub transport: FakeTransport,
    pub clock: ManualClock,
    pub controller: Controller,
    pub config: ControllerConfig,
    pub base_url: String,
    http: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
}

impl TestController {
    /// Probes in this order, one per Metro, each with an IPv4 and an IPv6
    /// address; a fresh database.
    pub async fn start(metros: &[&str], clock: ManualClock) -> Self {
        Self::start_web(metros, clock, Default::default()).await
    }

    /// Like [`Self::start`], with the `[web]` settings given.
    pub async fn start_web(
        metros: &[&str],
        clock: ManualClock,
        web: pingmesh_controller::config::WebConfig,
    ) -> Self {
        let config = Self::config_for(metros, web);
        Self::start_with(config, FakeTransport::default(), clock).await
    }

    /// Like [`Self::start`], but pointing the Controller at a ClickHouse HTTP
    /// URL other than the shared container's (for example a
    /// [`ClickHouseGate`] proxy).
    pub async fn start_with_clickhouse_url(
        metros: &[&str],
        clock: ManualClock,
        clickhouse_url: String,
    ) -> Self {
        let mut config = Self::config_for(metros, Default::default());
        config.clickhouse.url = clickhouse_url;
        Self::start_with(config, FakeTransport::default(), clock).await
    }

    /// Like [`Self::start`], pulling these Agents (shared with other
    /// Controllers, if any) with a cursor of its own.
    pub async fn start_over(metros: &[&str], clock: ManualClock, agents: &FakeAgents) -> Self {
        let config = Self::config_for(metros, Default::default());
        Self::start_with(config, FakeTransport::over(agents.clone()), clock).await
    }

    /// Like [`Self::start`], but the Probes in `without_ipv6` have no IPv6
    /// address, so they are in the IPv4 Mesh only.
    pub async fn start_without_ipv6(
        metros: &[&str],
        without_ipv6: &[&str],
        clock: ManualClock,
    ) -> Self {
        let mut config = Self::config_for(metros, Default::default());
        for p in &mut config.probes {
            if without_ipv6.contains(&p.metro.as_str()) {
                p.ipv6 = None;
            }
        }
        Self::start_with(config, FakeTransport::default(), clock).await
    }

    pub fn config_for(
        metros: &[&str],
        web: pingmesh_controller::config::WebConfig,
    ) -> ControllerConfig {
        let ch = clickhouse::clickhouse();
        ControllerConfig {
            primary: false,
            http: HttpConfig {
                bind: "127.0.0.1:0".parse().unwrap(),
                allowed_hosts: Vec::new(),
                server_timing: false,
                read_timeout_ms: 30_000,
                slow_request_ms: 5_000,
                cancel_grace_ms: 250,
            },
            clickhouse: ClickHouseConfig {
                url: ch.url,
                database: clickhouse::fresh_database(),
                user: Some(clickhouse::USER.into()),
                password: Some(clickhouse::PASSWORD.into()),
                connect_timeout_ms: 2_000,
                read_timeout_ms: 120_000,
                write_timeout_ms: 120_000,
                ddl_timeout_ms: 300_000,
                migration_timeout_ms: 21_600_000,
                slow_query_ms: 1_000,
                cancel_timeout_ms: 2_000,
            },
            collector: Default::default(),
            thresholds: fixture_thresholds(),
            web,
            ssh: Default::default(),
            fleet: Default::default(),
            alerts: Default::default(),
            traces: Default::default(),
            triage: Default::default(),
            config_pull: Default::default(),
            probes: metros
                .iter()
                .zip(1u16..)
                .map(|(m, i)| ProbeConfig {
                    metro: m.to_string(),
                    address: format!("root@{m}.test"),
                    state_dir: None,
                    ipv6: Some(std::net::Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, i)),
                    continent: None,
                })
                .collect(),
        }
    }

    /// Start another Controller process on the same config and database,
    /// e.g. to check what survives a graceful restart.
    pub async fn restart(self) -> Self {
        self.controller
            .checkpoint_ingest()
            .await
            .expect("graceful shutdown checkpoints ingest state");
        self.server.abort();
        let (config, clock) = (self.config.clone(), self.clock.clone());
        Self::start_with(config, FakeTransport::default(), clock).await
    }

    /// Restart on the same database with the config file changed: this
    /// Controller's config as TOML, plus `extra_toml` (whole sections, e.g.
    /// `[thresholds]`), read through [`ControllerConfig::from_toml`] like
    /// `pingmesh controller run --config` does.
    pub async fn restart_with_toml(self, extra_toml: &str) -> Self {
        self.controller
            .checkpoint_ingest()
            .await
            .expect("graceful shutdown checkpoints ingest state");
        self.server.abort();
        let c = &self.config;
        let mut text = format!(
            "[http]\nbind = \"{}\"\n\n[clickhouse]\nurl = \"{}\"\ndatabase = \"{}\"\nuser = \"{}\"\npassword = \"{}\"\n\n",
            c.http.bind,
            c.clickhouse.url,
            c.clickhouse.database,
            c.clickhouse.user.as_deref().unwrap_or_default(),
            c.clickhouse.password.as_deref().unwrap_or_default(),
        );
        for p in &c.probes {
            text += &format!(
                "[[probes]]\nmetro = \"{}\"\naddress = \"{}\"\n\n",
                p.metro, p.address
            );
        }
        text += extra_toml;
        let config = ControllerConfig::from_toml(&text)
            .unwrap_or_else(|e| panic!("config does not parse: {e}\n{text}"));
        Self::start_with(config, FakeTransport::default(), self.clock.clone()).await
    }

    pub async fn start_on_config(config: ControllerConfig, clock: ManualClock) -> Self {
        Self::start_with(config, FakeTransport::default(), clock).await
    }

    async fn start_with(
        config: ControllerConfig,
        transport: FakeTransport,
        clock: ManualClock,
    ) -> Self {
        let controller = Controller::start(
            config.clone(),
            Arc::new(transport.clone()),
            Arc::new(clock.clone()),
        )
        .await
        .expect("controller starts");
        let listener = tokio::net::TcpListener::bind(config.http.bind)
            .await
            .unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(controller.clone().serve(listener));
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap();
        Self {
            transport,
            clock,
            controller,
            config,
            base_url,
            http,
            server,
        }
    }

    /// One collection round over every Probe, as the timer loop would run it.
    pub async fn collect(&self) {
        self.controller.collect_once().await;
    }

    /// `GET /api/matrix` with the defaults (IPv4, TCP).
    pub async fn matrix(&self) -> Value {
        self.get_json("/api/matrix").await
    }

    /// A text page (HTML, SVG, ...) and its Content-Type.
    pub async fn get_text(&self, path_and_query: &str) -> (String, String) {
        let resp = self
            .http
            .get(format!("{}{}", self.base_url, path_and_query))
            .send()
            .await
            .unwrap();
        assert!(
            resp.status().is_success(),
            "GET {path_and_query}: {}",
            resp.status()
        );
        let content_type = resp
            .headers()
            .get("content-type")
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default();
        (resp.text().await.unwrap(), content_type)
    }

    pub async fn get_json(&self, path_and_query: &str) -> Value {
        let resp = self
            .http
            .get(format!("{}{}", self.base_url, path_and_query))
            .send()
            .await
            .unwrap();
        assert!(
            resp.status().is_success(),
            "GET {path_and_query}: {}",
            resp.status()
        );
        resp.json().await.unwrap()
    }
}

impl Drop for TestController {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// The Matrix cell for `src` → `dst`, found by Probe names, not positions.
pub fn cell<'a>(matrix: &'a Value, src: &str, dst: &str) -> &'a Value {
    let row = matrix["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .find(|r| r["source"] == src)
        .unwrap_or_else(|| panic!("no row for {src} in {matrix}"));
    row["cells"]
        .as_array()
        .expect("cells")
        .iter()
        .find(|c| c["destination"] == dst)
        .unwrap_or_else(|| panic!("no cell {src}->{dst} in {matrix}"))
}

/// Asserts `actual_ms` is within `pct` percent of `expected_ms`.
pub fn assert_close(actual: &Value, expected_ms: f64, pct: f64) {
    let a = actual
        .as_f64()
        .unwrap_or_else(|| panic!("p50_ms is not a number: {actual}"));
    let tol = expected_ms * pct / 100.0;
    assert!(
        (a - expected_ms).abs() <= tol,
        "p50 {a} ms not within {pct}% of {expected_ms} ms"
    );
}

/// Re-label a Pair Window's Mesh and protocol.
pub trait PairWindowExt {
    fn with(self, family: Family, protocol: Protocol) -> Self;
}

impl PairWindowExt for PairWindow {
    fn with(mut self, family: Family, protocol: Protocol) -> Self {
        self.family = family;
        self.protocol = protocol;
        self
    }
}

// ---------------------------------------------------------------- Primary and Transitions

impl FakeTransport {
    /// While set, every pull of `metro` through this transport fails, as if
    /// this Controller alone were cut off from the Probe; other Controllers'
    /// transports over the same [`FakeAgents`] still reach it.
    pub fn cut_off(&self, metro: &str, cut: bool) {
        let mut inner = self.inner.lock().unwrap();
        if cut {
            inner.cut_off.insert(metro.to_string());
        } else {
            inner.cut_off.remove(metro);
        }
    }
}

/// One row of the `transitions` table, as the test reads it back.
#[derive(serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Transition {
    pub source: String,
    pub destination: String,
    pub family: String,
    pub protocol: String,
    pub previous_state: String,
    pub new_state: String,
    /// The Window the Pair entered `new_state` in, Unix seconds.
    pub window_start: i64,
}

impl Transition {
    /// An IPv4 TCP Transition of `src` -> `dst` into `new` in Window `w`.
    pub fn tcp4(src: &str, dst: &str, previous: &str, new: &str, w: i64) -> Self {
        Self {
            source: src.into(),
            destination: dst.into(),
            family: "ipv4".into(),
            protocol: "tcp".into(),
            previous_state: previous.into(),
            new_state: new.into(),
            window_start: w,
        }
    }
}

impl TestController {
    /// Like [`Self::start_over`], with the config changed by `edit` first
    /// (e.g. `|c| c.primary = true`).
    pub async fn start_over_with(
        metros: &[&str],
        clock: ManualClock,
        agents: &FakeAgents,
        edit: impl FnOnce(&mut ControllerConfig),
    ) -> Self {
        let mut config = Self::config_for(metros, Default::default());
        edit(&mut config);
        Self::start_with(config, FakeTransport::over(agents.clone()), clock).await
    }

    /// Stop this Controller and start it again on the same database and
    /// clock, pulling `agents` (its cursors carry on), with its config
    /// changed by `edit`: e.g. the `primary` flag moved.
    pub async fn restart_over_with(
        self,
        agents: &FakeAgents,
        edit: impl FnOnce(&mut ControllerConfig),
    ) -> Self {
        self.controller
            .checkpoint_ingest()
            .await
            .expect("graceful shutdown checkpoints ingest state");
        self.server.abort();
        let (mut config, clock) = (self.config.clone(), self.clock.clone());
        edit(&mut config);
        Self::start_with(config, FakeTransport::over(agents.clone()), clock).await
    }

    /// Abrupt restart: stop this Controller without flushing its in-memory
    /// ingest checkpoints, as a crash would, and start again on the same
    /// database and clock pulling `agents`. The next pulls must refetch
    /// everything after the last checkpoint.
    pub async fn crash_restart_over(self, agents: &FakeAgents) -> Self {
        self.server.abort();
        let (config, clock) = (self.config.clone(), self.clock.clone());
        Self::start_with(config, FakeTransport::over(agents.clone()), clock).await
    }

    /// Like [`Self::crash_restart_over`], with the config changed by `edit`.
    pub async fn crash_restart_over_with(
        self,
        agents: &FakeAgents,
        edit: impl FnOnce(&mut ControllerConfig),
    ) -> Self {
        self.server.abort();
        let (mut config, clock) = (self.config.clone(), self.clock.clone());
        edit(&mut config);
        Self::start_with(config, FakeTransport::over(agents.clone()), clock).await
    }

    /// Every row in this Controller's `transitions` table, read straight
    /// from ClickHouse without `FINAL`, so a row written twice shows twice.
    /// Ordered by Window, then Pair.
    pub async fn transitions(&self) -> Vec<Transition> {
        let ch = &self.config.clickhouse;
        let resp = self
            .http
            .post(&ch.url)
            .query(&[("database", ch.database.as_str())])
            .header("X-ClickHouse-User", ch.user.as_deref().unwrap_or_default())
            .header(
                "X-ClickHouse-Key",
                ch.password.as_deref().unwrap_or_default(),
            )
            .body(
                "SELECT source, destination, toString(family) AS family,
                        toString(protocol) AS protocol,
                        toString(previous_state) AS previous_state,
                        toString(new_state) AS new_state,
                        toInt64(toUnixTimestamp(window_start)) AS window_start
                 FROM transitions
                 ORDER BY window_start, family, protocol, source, destination
                 SETTINGS output_format_json_quote_64bit_integers = 0
                 FORMAT JSONEachRow",
            )
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        assert!(status.is_success(), "reading transitions: {status}: {text}");
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
            .collect()
    }
}

// ---------------------------------------------------------------- history and navigation

/// The start of the hour holding `t` (Unix seconds).
pub fn hour_of(t: i64) -> i64 {
    t - t.rem_euclid(3600)
}

impl TestController {
    /// Runs one SELECT on this Controller's ClickHouse database, as an
    /// operator doing ad-hoc analysis would, and returns its rows as JSON
    /// objects (64-bit integers unquoted).
    pub async fn sql(&self, query: &str) -> Vec<Value> {
        let ch = &self.config.clickhouse;
        let resp = self
            .http
            .post(&ch.url)
            .query(&[("database", ch.database.as_str())])
            .header("X-ClickHouse-User", ch.user.as_deref().unwrap_or_default())
            .header(
                "X-ClickHouse-Key",
                ch.password.as_deref().unwrap_or_default(),
            )
            .body(format!(
                "{query} SETTINGS output_format_json_quote_64bit_integers = 0 FORMAT JSONEachRow"
            ))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        assert!(status.is_success(), "{query}: {status}: {text}");
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
            .collect()
    }

    /// Runs one statement that returns no rows (DDL, e.g.) on this
    /// Controller's ClickHouse database, as an operator would.
    pub async fn exec_sql(&self, statement: &str) {
        let ch = &self.config.clickhouse;
        let resp = self
            .http
            .post(&ch.url)
            .query(&[("database", ch.database.as_str())])
            .header("X-ClickHouse-User", ch.user.as_deref().unwrap_or_default())
            .header(
                "X-ClickHouse-Key",
                ch.password.as_deref().unwrap_or_default(),
            )
            .body(statement.to_string())
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        assert!(status.is_success(), "{statement}: {status}: {text}");
    }

    /// `POST path` with a form body from the page's own origin; returns the
    /// status, the `Location` header (redirects are not followed) and the
    /// body. Like a browser's same-origin form, it sends `Origin`.
    pub async fn post_form(&self, path: &str, body: &str) -> (u16, Option<String>, String) {
        self.post_form_with_headers(path, body, &[("origin", self.base_url.as_str())])
            .await
    }

    /// `POST path` with a form body and the given request headers (no
    /// automatic `Origin`). Used to exercise the same-origin guard.
    pub async fn post_form_with_headers(
        &self,
        path: &str,
        body: &str,
        headers: &[(&str, &str)],
    ) -> (u16, Option<String>, String) {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .unwrap();
        let mut req = client
            .post(format!("{}{path}", self.base_url))
            .header("content-type", "application/x-www-form-urlencoded");
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        let resp = req.body(body.to_string()).send().await.unwrap();
        let status = resp.status().as_u16();
        let location = resp
            .headers()
            .get("location")
            .map(|v| v.to_str().unwrap().to_string());
        (status, location, resp.text().await.unwrap())
    }

    /// The HTTP status of `GET path_and_query`, with its body.
    pub async fn get_status(&self, path_and_query: &str) -> (u16, String) {
        let resp = self
            .http
            .get(format!("{}{}", self.base_url, path_and_query))
            .send()
            .await
            .unwrap();
        (resp.status().as_u16(), resp.text().await.unwrap())
    }
}

// ---------------------------------------------------------------- fleet

/// A changing call the Controller made to an Agent.
#[derive(Clone, Debug, PartialEq)]
pub enum AgentCall {
    Install {
        metro: String,
        address: String,
        binary: std::path::PathBuf,
    },
    ApplyConfig {
        metro: String,
        address: String,
        config: pingmesh_export::AgentConfig,
    },
}

impl FakeTransport {
    /// Every install and config push, in order.
    pub fn agent_calls(&self) -> Vec<AgentCall> {
        self.inner.lock().unwrap().agent_calls.clone()
    }

    /// The Metros an Agent was installed on, in order.
    pub fn installs(&self) -> Vec<String> {
        self.agent_calls()
            .into_iter()
            .filter_map(|c| match c {
                AgentCall::Install { metro, .. } => Some(metro),
                _ => None,
            })
            .collect()
    }

    /// Every config pushed, as (Metro, config), in order.
    pub fn pushes(&self) -> Vec<(String, pingmesh_export::AgentConfig)> {
        self.agent_calls()
            .into_iter()
            .filter_map(|c| match c {
                AgentCall::ApplyConfig { metro, config, .. } => Some((metro, config)),
                _ => None,
            })
            .collect()
    }

    /// The last config pushed to `metro`'s Agent.
    pub fn last_push_to(&self, metro: &str) -> Option<pingmesh_export::AgentConfig> {
        self.pushes()
            .into_iter()
            .rev()
            .find(|(m, _)| m == metro)
            .map(|(_, c)| c)
    }

    /// While set, installing the Agent on `metro` fails (e.g. the VM is
    /// still booting and refuses SSH).
    pub fn fail_installs(&self, metro: &str, fail: bool) {
        let mut inner = self.inner.lock().unwrap();
        if fail {
            inner.install_fails.insert(metro.to_string());
        } else {
            inner.install_fails.remove(metro);
        }
    }
}

/// A wanted Metro.
pub fn metro(id: &str, name: &str, continent: &str) -> pingmesh_controller::config::MetroConfig {
    pingmesh_controller::config::MetroConfig {
        id: id.into(),
        name: name.into(),
        continent: continent.into(),
        latitude: None,
        longitude: None,
        plan: None,
    }
}

/// Thresholds for the fixtures built in code: the limits of ADR-0004 (loss judged in the shown
/// Window alone, red over 2%). Most tests build a Pair's story one Window at a time, so they keep
/// that rule and test what they are about. The defaults of ADR-0008 (loss over 15 Windows, red
/// over 1%) are tested in `loss_span.rs` and by tests that read a `[thresholds]` section.
pub fn fixture_thresholds() -> pingmesh_controller::config::Thresholds {
    pingmesh_controller::config::Thresholds {
        loss_windows: 1,
        red_loss_pct: 2.0,
        ..Default::default()
    }
}

/// The Controllers' SSH public keys in [`TestController::start_fleet`]'s config.
pub const CONTROLLER_KEYS: [&str; 2] = [
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFakeKeyOfTheControllerInEwr0000000000 controller-ewr",
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFakeKeyOfTheControllerInFra0000000000 controller-fra",
];

/// The OS image in [`TestController::start_fleet`]'s config.
pub const OS_ID: u32 = 2284;

/// The Agent binary path in [`TestController::start_fleet`]'s config.
pub const AGENT_BINARY: &str = "/opt/pingmesh/pingmesh";

impl TestController {
    /// A Controller that manages a fleet of `metros` through `cloud` (the
    /// Vultr Inventory), pulling `agents`. No `[[probes]]`: every Probe
    /// comes from the Cloud. Not the Primary unless `edit` makes it one.
    pub async fn start_fleet(
        metros: Vec<pingmesh_controller::config::MetroConfig>,
        clock: ManualClock,
        agents: &FakeAgents,
        cloud: Arc<dyn pingmesh_controller::cloud::Cloud>,
        edit: impl FnOnce(&mut ControllerConfig),
    ) -> Self {
        let mut config = Self::config_for(&[], Default::default());
        config.fleet = pingmesh_controller::config::FleetConfig {
            inventory: pingmesh_controller::config::InventorySource::Vultr,
            os_id: Some(OS_ID),
            controller_ssh_keys: CONTROLLER_KEYS.map(str::to_string).to_vec(),
            agent_binary: Some(AGENT_BINARY.into()),
            metros,
            ..Default::default()
        };
        edit(&mut config);
        Self::start_with_cloud(config, FakeTransport::over(agents.clone()), clock, cloud).await
    }

    /// Stop this Controller and start it again on the same database and
    /// clock, with the config changed by `edit` (e.g. a Metro added), a
    /// fresh transport over `agents` and `cloud`.
    pub async fn restart_fleet(
        self,
        agents: &FakeAgents,
        cloud: Arc<dyn pingmesh_controller::cloud::Cloud>,
        edit: impl FnOnce(&mut ControllerConfig),
    ) -> Self {
        self.controller
            .checkpoint_ingest()
            .await
            .expect("graceful shutdown checkpoints ingest state");
        self.server.abort();
        let (mut config, clock) = (self.config.clone(), self.clock.clone());
        edit(&mut config);
        Self::start_with_cloud(config, FakeTransport::over(agents.clone()), clock, cloud).await
    }

    async fn start_with_cloud(
        config: ControllerConfig,
        transport: FakeTransport,
        clock: ManualClock,
        cloud: Arc<dyn pingmesh_controller::cloud::Cloud>,
    ) -> Self {
        let controller = Controller::start_with_cloud(
            config.clone(),
            Arc::new(transport.clone()),
            Arc::new(clock.clone()),
            cloud,
        )
        .await
        .expect("controller starts");
        let listener = tokio::net::TcpListener::bind(config.http.bind)
            .await
            .unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(controller.clone().serve(listener));
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap();
        Self {
            transport,
            clock,
            controller,
            config,
            base_url,
            http,
            server,
        }
    }

    /// One fleet reconciliation round, as the timer loop would run it.
    pub async fn reconcile(&self) {
        self.controller.reconcile_fleet().await;
    }

    /// Learn the fleet from the Cloud without changing anything, as a
    /// starting Controller does before its first collection round.
    pub async fn refresh(&self) {
        self.controller.refresh_fleet().await;
    }

    /// `GET /api/probes`.
    pub async fn probe_list(&self) -> Value {
        self.get_json("/api/probes").await
    }
}

/// The Probe list entry for `metro`.
pub fn probe_row<'a>(list: &'a Value, metro: &str) -> &'a Value {
    list["probes"]
        .as_array()
        .expect("probes")
        .iter()
        .find(|p| p["metro"] == metro)
        .unwrap_or_else(|| panic!("no Probe {metro} in {list}"))
}

/// The Metros in the Probe list, in order.
pub fn probe_metros(list: &Value) -> Vec<String> {
    list["probes"]
        .as_array()
        .expect("probes")
        .iter()
        .map(|p| p["metro"].as_str().unwrap().to_string())
        .collect()
}

/// The fleet report's notes of one kind, as (Metro, message).
pub fn notes_of(list: &Value, kind: &str) -> Vec<(String, String)> {
    list["report"]
        .as_array()
        .expect("report")
        .iter()
        .filter(|n| n["kind"] == kind)
        .map(|n| {
            (
                n["metro"].as_str().unwrap().to_string(),
                n["message"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

// ---------------------------------------------------------------- upgrades

/// What `pingmesh agent version` answers on a Probe nothing was installed on
/// through this transport.
pub const OLD_AGENT_VERSION: &str = "pingmesh 0.2.0 (export format 1)";

impl FakeTransport {
    /// Every call made through this transport, in order, as "<what>
    /// <Metro>": `export`, `install`, `version`, `apply-config`.
    pub fn events(&self) -> Vec<String> {
        self.inner.lock().unwrap().events.clone()
    }

    /// From now on, a Probe the binary at `path` is installed on answers
    /// `version` when asked its Agent's version.
    pub fn installing_gives_version(&self, path: &str, version: &str) {
        self.inner
            .lock()
            .unwrap()
            .binary_versions
            .insert(path.into(), version.to_string());
    }

    /// Installs on `metro` report success but leave its Agent as it was
    /// (e.g. the binary went somewhere the service does not run from).
    pub fn installs_change_nothing_on(&self, metro: &str) {
        self.inner
            .lock()
            .unwrap()
            .installs_change_nothing
            .insert(metro.to_string());
    }
}
