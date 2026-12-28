//! Always-on structured JSON logs for request/query lifecycle events.
//!
//! Every log line is built by a pure function here and emitted as one JSON
//! object to stderr; a bounded in-memory ring keeps recent events for
//! tests and diagnostics. The schema is safe by construction: request ids,
//! origins, route paths, allowlisted query parameters, stage names,
//! generated query ids, timings and numeric HTTP/ClickHouse codes only.
//! SQL, raw response bodies, headers, credentials, webhook URLs and raw
//! query strings are never accepted by these builders.

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::query::{QueryKind, QueryOrigin};

const CAPTURE_LIMIT: usize = 8192;

fn capture() -> &'static Mutex<VecDeque<Value>> {
    static RING: OnceLock<Mutex<VecDeque<Value>>> = OnceLock::new();
    RING.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(0)
}

fn emit(value: Value) {
    {
        let mut ring = capture().lock().unwrap();
        if ring.len() >= CAPTURE_LIMIT {
            ring.pop_front();
        }
        ring.push_back(value.clone());
    }
    eprintln!("{value}");
}

/// All captured structured events since the last clear (bounded ring).
pub fn captured_events() -> Vec<Value> {
    capture().lock().unwrap().iter().cloned().collect()
}

/// Clears the captured event ring (tests).
pub fn clear_captured_events() {
    capture().lock().unwrap().clear();
}

/// Serializes unit tests that clear or assert on the process-wide capture
/// ring, so parallel tests in the same binary cannot erase each other's
/// events between emission and assertion.
#[cfg(test)]
pub(crate) fn test_serial_lock() -> std::sync::MutexGuard<'static, ()> {
    use std::sync::OnceLock;
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn params_value(params: &[(String, String)]) -> Value {
    let mut map = serde_json::Map::new();
    for (k, v) in params {
        let allow = matches!(
            k.as_str(),
            "family" | "protocol" | "range" | "window" | "at" | "read"
        );
        if allow {
            let clean: String = v.chars().filter(|c| !c.is_control()).take(64).collect();
            map.insert(k.clone(), Value::String(clean));
        }
    }
    Value::Object(map)
}

/// One completed or failed HTTP request (always emitted, safe fields only).
#[allow(clippy::too_many_arguments)]
pub fn http_request(
    request_id: &str,
    origin: QueryOrigin,
    method: &str,
    route: &str,
    params: &[(String, String)],
    status: u16,
    bytes: u64,
    total_ms: f64,
    slow: bool,
) -> String {
    let value = json!({
        "event": "http_request",
        "ts_ms": now_ms(),
        "request_id": request_id,
        "origin": origin.as_str(),
        "method": method,
        "route": route,
        "params": params_value(params),
        "status": status,
        "bytes": bytes,
        "total_ms": round3(total_ms),
        "slow": slow,
    });
    let line = value.to_string();
    emit(value);
    line
}

/// A slow request (emitted in addition to `http_request`).
#[allow(clippy::too_many_arguments)]
pub fn slow_request(
    request_id: &str,
    origin: QueryOrigin,
    method: &str,
    route: &str,
    params: &[(String, String)],
    status: u16,
    total_ms: f64,
    threshold_ms: u64,
) -> String {
    let value = json!({
        "event": "slow_request",
        "ts_ms": now_ms(),
        "request_id": request_id,
        "origin": origin.as_str(),
        "method": method,
        "route": route,
        "params": params_value(params),
        "status": status,
        "total_ms": round3(total_ms),
        "threshold_ms": threshold_ms,
    });
    let line = value.to_string();
    emit(value);
    line
}

/// The client disconnected before a response was written.
pub fn client_disconnected(
    request_id: &str,
    origin: QueryOrigin,
    route: &str,
    params: &[(String, String)],
    elapsed_ms: f64,
) -> String {
    let value = json!({
        "event": "client_disconnected",
        "ts_ms": now_ms(),
        "request_id": request_id,
        "origin": origin.as_str(),
        "route": route,
        "params": params_value(params),
        "elapsed_ms": round3(elapsed_ms),
    });
    let line = value.to_string();
    emit(value);
    line
}

/// A request deadline fired and cancellation was signalled.
pub fn request_cancel(
    request_id: &str,
    origin: QueryOrigin,
    route: &str,
    params: &[(String, String)],
    elapsed_ms: f64,
    reason: &str,
    grace_ms: u64,
) -> String {
    let value = json!({
        "event": "cancel_outcome",
        "ts_ms": now_ms(),
        "request_id": request_id,
        "origin": origin.as_str(),
        "route": route,
        "params": params_value(params),
        "elapsed_ms": round3(elapsed_ms),
        "reason": reason,
        "grace_ms": grace_ms,
    });
    let line = value.to_string();
    emit(value);
    line
}

/// One query slow/timeout/cancel/error event. `route`, `operation`,
/// `stage` and the allowlisted endpoint `params` correlate the generated
/// `query_id` back to the request/endpoint without ever logging SQL, raw
/// query strings, bodies or credentials.
#[allow(clippy::too_many_arguments)]
pub fn query_event(
    event: &'static str,
    request_id: &str,
    origin: QueryOrigin,
    kind: QueryKind,
    route: &str,
    operation: &str,
    stage: &str,
    params: &[(String, String)],
    query_id: &str,
    outcome: &str,
    elapsed_ms: f64,
    budget_ms: Option<u64>,
    http_status: Option<u16>,
    ch_code: Option<u16>,
) -> String {
    let value = json!({
        "event": event,
        "ts_ms": now_ms(),
        "request_id": request_id,
        "origin": origin.as_str(),
        "route": route,
        "operation": operation,
        "stage": stage,
        "params": params_value(params),
        "kind": kind.as_str(),
        "query_id": query_id,
        "outcome": outcome,
        "elapsed_ms": round3(elapsed_ms),
        "budget_ms": budget_ms,
        "http_status": http_status,
        "ch_code": ch_code,
    });
    let line = value.to_string();
    emit(value);
    line
}

/// The outcome of a bounded KILL cleanup batch, emitted once per exact
/// generated target id so every cancelled/sibling victim has its own
/// `query_id` and actual kill outcome (the batch's own generated id is
/// carried as `batch_query_id`).
#[allow(clippy::too_many_arguments)]
pub fn kill_outcome(
    request_id: &str,
    origin: QueryOrigin,
    route: &str,
    operation: &str,
    stage: &str,
    params: &[(String, String)],
    target_ids: &[String],
    batch_query_id: &str,
    outcome: &str,
    elapsed_ms: f64,
    http_status: Option<u16>,
    ch_code: Option<u16>,
) -> String {
    let mut last = String::new();
    let ids: Vec<&str> = if target_ids.is_empty() {
        vec![""]
    } else {
        target_ids.iter().map(String::as_str).collect()
    };
    for target in ids {
        let value = json!({
            "event": "kill_outcome",
            "ts_ms": now_ms(),
            "request_id": request_id,
            "origin": origin.as_str(),
            "route": route,
            "operation": operation,
            "stage": stage,
            "params": params_value(params),
            "query_id": target,
            "batch_query_id": batch_query_id,
            "count": target_ids.len(),
            "outcome": outcome,
            "elapsed_ms": round3(elapsed_ms),
            "http_status": http_status,
            "ch_code": ch_code,
        });
        last = value.to_string();
        emit(value);
    }
    last
}

/// Controller-side stage attribution for one Triage day request.
#[allow(clippy::too_many_arguments)]
pub(crate) fn triage_profile(
    request_id: &str,
    origin: QueryOrigin,
    route: &str,
    params: &[(String, String)],
    snapshot: &crate::triage_profile::Snapshot,
) -> String {
    let mut stages = serde_json::Map::new();
    for stage in &snapshot.stages {
        stages.insert(
            stage.stage.to_string(),
            json!({
                "count": stage.count,
                "total_ms": round3(stage.total_ms),
                "max_ms": round3(stage.max_ms),
            }),
        );
    }
    let value = json!({
        "event": "triage_profile",
        "ts_ms": now_ms(),
        "request_id": request_id,
        "origin": origin.as_str(),
        "route": route,
        "params": params_value(params),
        "total_ms": round3(snapshot.total_ms),
        "pre_chunk_ms": round3(snapshot.pre_chunk_ms),
        "chunk_ms": round3(snapshot.chunk_ms),
        "post_chunk_ms": round3(snapshot.post_chunk_ms),
        "stages": Value::Object(stages),
    });
    let line = value.to_string();
    emit(value);
    line
}

/// Sibling reads cancelled when a chunk read failed or the scope cancelled.
#[allow(clippy::too_many_arguments)]
pub fn sibling_cancelled(
    request_id: &str,
    origin: QueryOrigin,
    route: &str,
    operation: &str,
    stage: &str,
    params: &[(String, String)],
    count: usize,
    reason: &str,
) -> String {
    let value = json!({
        "event": "cancel_outcome",
        "ts_ms": now_ms(),
        "request_id": request_id,
        "origin": origin.as_str(),
        "route": route,
        "operation": operation,
        "stage": stage,
        "params": params_value(params),
        "siblings_cancelled": count,
        "reason": reason,
    });
    let line = value.to_string();
    emit(value);
    line
}

/// A request/handler error response was produced (safe classification only).
pub fn request_error(
    request_id: &str,
    origin: QueryOrigin,
    route: &str,
    params: &[(String, String)],
    kind: &str,
    status: u16,
    ch_code: Option<u16>,
) -> String {
    let value = json!({
        "event": "request_error",
        "ts_ms": now_ms(),
        "request_id": request_id,
        "origin": origin.as_str(),
        "route": route,
        "params": params_value(params),
        "kind": kind,
        "status": status,
        "ch_code": ch_code,
    });
    let line = value.to_string();
    emit(value);
    line
}

/// The failing-webhook banner was skipped because its bounded sub-budget
/// expired; the built page is returned without the banner.
pub fn banner_skipped(request_id: &str, route: &str, elapsed_ms: f64) -> String {
    let value = json!({
        "event": "banner_skipped",
        "ts_ms": now_ms(),
        "request_id": request_id,
        "route": route,
        "elapsed_ms": round3(elapsed_ms),
    });
    let line = value.to_string();
    emit(value);
    line
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builders_never_include_forbidden_fields_and_capture_events() {
        let _log_guard = test_serial_lock();
        clear_captured_events();
        let params = vec![
            ("family".to_string(), "ipv4".to_string()),
            ("secret".to_string(), "canary".to_string()),
        ];
        let line = http_request(
            "req-1",
            QueryOrigin::HttpGet,
            "GET",
            "/triage",
            &params,
            200,
            42,
            12.5,
            false,
        );
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["event"], "http_request");
        assert_eq!(v["request_id"], "req-1");
        assert_eq!(v["params"]["family"], "ipv4");
        assert!(v["params"].get("secret").is_none());
        assert!(!line.contains("canary"));
        let events = captured_events();
        assert!(events.iter().any(|e| e["event"] == "http_request"));
        let q = query_event(
            "query_slow",
            "req-1",
            QueryOrigin::HttpGet,
            QueryKind::Read,
            "/triage",
            "triage_day",
            "chunks.minutes_select",
            &params,
            "pm-req-1-1",
            "ok",
            1000.0,
            Some(25000),
            Some(200),
            None,
        );
        assert!(q.contains("pm-req-1-1"));
        assert!(q.contains("/triage"));
        assert!(q.contains("triage_day"));
        assert!(q.contains("chunks.minutes_select"));
        assert!(q.contains("ipv4"));
        assert!(!q.contains("canary"));
        assert!(!q.contains("SELECT"));
    }
}
