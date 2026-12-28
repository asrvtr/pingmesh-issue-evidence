//! Bounded, safe HTTP error responses for read handlers.
//!
//! Timeouts become 504, overloaded/unavailable storage 503, invalid client
//! input 400 (kept from the handler's own validation) and anything else
//! 500. Responses never include a ClickHouse URL, SQL, query id, response
//! body, exception text or credentials: HTML pages are escaped and themed
//! with a safe retry link and the generated request id; JSON envelopes carry
//! `request_id` and `retry_after`. Every response sets `Cache-Control:
//! no-store` and a `Retry-After` header when retryable.

use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use serde_json::json;

use crate::html::esc;
use crate::query::{QueryScope, StoreError, StoreErrorKind};

/// Safe classification of a handler error.
pub(crate) fn classify(err: &anyhow::Error) -> StoreError {
    StoreError::from_anyhow(err)
}

pub(crate) fn status_for(kind: StoreErrorKind) -> StatusCode {
    StatusCode::from_u16(kind.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

fn retry_after_secs(kind: StoreErrorKind) -> Option<u64> {
    match kind {
        StoreErrorKind::Timeout => Some(2),
        StoreErrorKind::Overloaded | StoreErrorKind::Unavailable => Some(5),
        _ => None,
    }
}

fn title_and_message(kind: StoreErrorKind) -> (&'static str, &'static str) {
    match kind {
        StoreErrorKind::Timeout => (
            "Request timed out",
            "The request took too long and was stopped. Please try again.",
        ),
        StoreErrorKind::Overloaded => (
            "Query service is busy",
            "The data store is busy right now. Please try again shortly.",
        ),
        StoreErrorKind::Unavailable => (
            "Query service unavailable",
            "The data store is unavailable right now. Please try again shortly.",
        ),
        StoreErrorKind::BadRequest => {
            ("Invalid request", "Please check the request and try again.")
        }
        StoreErrorKind::Cancelled => (
            "Request cancelled",
            "The request was cancelled before it finished. Please try again.",
        ),
        StoreErrorKind::Protocol => (
            "Could not read the answer",
            "The data store returned an answer that could not be read. Please try again.",
        ),
        StoreErrorKind::Internal => (
            "Could not build the page",
            "Something went wrong while building this page. Please try again.",
        ),
    }
}

fn fallback_scope() -> QueryScope {
    QueryScope::background(crate::query::QueryOrigin::HttpGet, None)
}

fn scope_or_fallback(scope: Option<&QueryScope>) -> QueryScope {
    scope.cloned().unwrap_or_else(fallback_scope)
}

fn retry_link(scope: &QueryScope) -> String {
    let route = scope.route();
    let path = if route.starts_with('/') && !route.contains('?') {
        route.to_string()
    } else {
        "/".to_string()
    };
    let params: Vec<String> = scope
        .params()
        .iter()
        .filter(|(k, _)| {
            matches!(
                k.as_str(),
                "family" | "protocol" | "range" | "window" | "at" | "read"
            )
        })
        .map(|(k, v)| format!("{}={}", esc(k), esc(v)))
        .collect();
    if params.is_empty() {
        path
    } else {
        format!("{path}?{}", params.join("&"))
    }
}

/// Safe HTML error response for a typed error under the request scope.
fn log_request_error(scope: &QueryScope, error: &StoreError) {
    crate::query_log::request_error(
        scope.request_id(),
        scope.origin(),
        scope.route(),
        scope.params(),
        error.kind().as_str(),
        error.kind().http_status(),
        error.code(),
    );
}

pub(crate) fn html_response_for(scope: &QueryScope, error: &StoreError) -> Response {
    log_request_error(scope, error);
    let kind = error.kind();
    let (title, message) = title_and_message(kind);
    let request_id = scope.request_id();
    let retry_after = retry_after_secs(kind);
    let href = retry_link(scope);
    let body = format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Pingmesh: {title}</title>
<style>{css}</style></head><body>
<header class="top"><div class="brand"><span class="wm">VULTR</span><span class="prod">Pingmesh</span></div></header>
<main><h1 class="page">{title}</h1>
<p class="notice" id="error-message">{message}</p>
<p class="prob-links"><a id="retry-link" href="{href}">Try again</a></p>
<p class="req-id" data-request-id="{request_id}">Request id: {request_id}</p>
</main></body></html>
"#,
        title = esc(title),
        message = esc(message),
        href = href,
        request_id = esc(request_id),
        css = crate::html::CSS,
    );
    let mut resp = Html(body).into_response();
    *resp.status_mut() = status_for(kind);
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    if let Some(secs) = retry_after {
        resp.headers_mut().insert(
            header::RETRY_AFTER,
            header::HeaderValue::from_str(&secs.to_string()).unwrap(),
        );
    }
    resp
}

/// Safe JSON error response for a typed error under the request scope.
pub(crate) fn json_response_for(scope: &QueryScope, error: &StoreError) -> Response {
    log_request_error(scope, error);
    let kind = error.kind();
    let (_, message) = title_and_message(kind);
    let retry_after = retry_after_secs(kind);
    let mut resp = axum::Json(json!({
        "error": message,
        "kind": kind.as_str(),
        "request_id": scope.request_id(),
        "retry_after": retry_after,
    }))
    .into_response();
    *resp.status_mut() = status_for(kind);
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    if let Some(secs) = retry_after {
        resp.headers_mut().insert(
            header::RETRY_AFTER,
            header::HeaderValue::from_str(&secs.to_string()).unwrap(),
        );
    }
    resp
}

/// Safe HTML error response for a handler error, using the current
/// request's scope (or a background fallback outside one).
pub(crate) fn html(err: &anyhow::Error) -> Response {
    let scope = scope_or_fallback(QueryScope::current().as_ref());
    html_response_for(&scope, &classify(err))
}

/// Safe JSON error response for a handler error.
pub(crate) fn json(err: &anyhow::Error) -> Response {
    let scope = scope_or_fallback(QueryScope::current().as_ref());
    json_response_for(&scope, &classify(err))
}

/// A handler error response in the requested content format.
#[allow(dead_code)]
pub(crate) fn html_err(error: StoreError) -> Response {
    let scope = scope_or_fallback(QueryScope::current().as_ref());
    html_response_for(&scope, &error)
}

#[allow(dead_code)]
pub(crate) fn json_err(error: StoreError) -> Response {
    let scope = scope_or_fallback(QueryScope::current().as_ref());
    json_response_for(&scope, &error)
}

/// A timeout response synthesized by request middleware when a handler did
/// not finish within its grace period after its deadline.
pub(crate) fn timeout_response(scope: &QueryScope) -> Response {
    html_response_for(scope, &StoreError::timeout())
}

/// A safe timeout response with an explicit JSON/HTML choice.
pub(crate) fn timeout_json_response(scope: &QueryScope) -> Response {
    json_response_for(scope, &StoreError::timeout())
}

/// A safe themed HTML notice with an explicit status, message and link
/// (used for e.g. a busy trace POST); no internal error text is exposed.
pub(crate) fn html_notice(status: StatusCode, title: &str, message: &str, link: &str) -> Response {
    let request_id = crate::query::current_request_id();
    let body = format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Pingmesh: {title}</title>
<style>{css}</style></head><body>
<header class="top"><div class="brand"><span class="wm">VULTR</span><span class="prod">Pingmesh</span></div></header>
<main><h1 class="page">{title}</h1>
<p class="notice">{message}</p>
<p class="prob-links"><a href="{link}">Back to the Pair</a></p>
<p class="req-id" data-request-id="{rid}">Request id: {rid}</p>
</main></body></html>
"#,
        title = esc(title),
        message = esc(message),
        link = esc(link),
        rid = esc(&request_id),
        css = crate::html::CSS,
    );
    let mut resp = Html(body).into_response();
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    resp
}

/// A safe plain-text error for endpoints that do not return HTML/JSON (the
/// logo asset): status is classified, body carries no path, URL or body.
pub(crate) fn plain(err: &anyhow::Error) -> Response {
    let error = classify(err);
    let mut resp = (status_for(error.kind()), "Could not build the response").into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    resp
}

/// A bounded error page for mutating POST handlers that must keep their
/// existing validation responses; internal errors use the safe mapping.
pub(crate) fn html_with_fallback_link(err: &anyhow::Error, link: &str) -> Response {
    let error = classify(err);
    let kind = error.kind();
    let (title, message) = title_and_message(kind);
    let request_id = crate::query::current_request_id();
    let body = format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Pingmesh: {title}</title>
<style>{css}</style></head><body>
<header class="top"><div class="brand"><span class="wm">VULTR</span><span class="prod">Pingmesh</span></div></header>
<main><h1 class="page">{title}</h1>
<p class="notice">{message}</p>
<p class="prob-links"><a href="{link}">Back</a></p>
<p class="req-id" data-request-id="{rid}">Request id: {rid}</p>
</main></body></html>
"#,
        title = esc(title),
        message = esc(message),
        link = esc(link),
        rid = esc(&request_id),
        css = crate::html::CSS,
    );
    let mut resp = Html(body).into_response();
    *resp.status_mut() = status_for(kind);
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    if let Some(secs) = retry_after_secs(kind) {
        resp.headers_mut().insert(
            header::RETRY_AFTER,
            header::HeaderValue::from_str(&secs.to_string()).unwrap(),
        );
    }
    resp
}

/// A bounded, safe rendering of a stored webhook `last_error` for the HTML
/// banner/probes page. Only known static messages and `HTTP NNN` are shown;
/// anything else (including a legacy value that may contain a URL) becomes
/// `"failing"`.
pub(crate) fn safe_webhook_error(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return "failing".into();
    };
    let text = raw.trim();
    if text.is_empty() || text.len() > 120 {
        return "failing".into();
    }
    const SAFE: [&str; 4] = [
        "timed out",
        "connection failed",
        "bad request",
        "request failed",
    ];
    if SAFE.contains(&text) {
        return text.to_string();
    }
    if let Some(code) = text.strip_prefix("HTTP ") {
        if code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit()) {
            return text.to_string();
        }
    }
    "failing".into()
}

// Keep the unused helper honest under cfg(test).
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_responses_are_safe_and_mapped() {
        let scope = QueryScope::new(
            "req-test-1".into(),
            crate::query::QueryOrigin::HttpGet,
            Some(std::time::Instant::now() + std::time::Duration::from_secs(1)),
            "/api/episodes",
            vec![
                ("family".into(), "ipv4".into()),
                ("secret".into(), "canary".into()),
            ],
            250,
        );
        let e = StoreError::from_http_status(500, Some(241)).with_query_id("pm-req-test-1-1");
        let resp = html_response_for(&scope, &e);
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let json_resp = json_response_for(&scope, &e);
        assert_eq!(json_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let timeout = html_response_for(&scope, &StoreError::timeout());
        assert_eq!(timeout.status(), StatusCode::GATEWAY_TIMEOUT);
        // Build the body text to check no forbidden field leaked.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (html_body, json_body) = rt.block_on(async {
            let html = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let json = axum::body::to_bytes(json_resp.into_body(), 1024 * 1024)
                .await
                .unwrap();
            (
                String::from_utf8_lossy(&html).into_owned(),
                String::from_utf8_lossy(&json).into_owned(),
            )
        });
        for body in [&html_body, &json_body] {
            assert!(body.contains("req-test-1"), "{body}");
            assert!(!body.contains("pm-req-test-1-1"), "{body}");
            assert!(!body.contains("canary"), "{body}");
            assert!(!body.contains("SELECT"), "{body}");
            assert!(!body.contains("http://"), "{body}");
        }
        assert!(html_body.contains("family=ipv4"), "{html_body}");
        assert!(!html_body.contains("secret"), "{html_body}");
        assert_eq!(safe_webhook_error(Some("HTTP 500")), "HTTP 500");
        assert_eq!(safe_webhook_error(Some("timed out")), "timed out");
        assert_eq!(
            safe_webhook_error(Some("https://hooks.example/secret-token")),
            "failing"
        );
        assert_eq!(safe_webhook_error(None), "failing");
        assert_eq!(safe_webhook_error(Some(&"x".repeat(200))), "failing");
    }
}
