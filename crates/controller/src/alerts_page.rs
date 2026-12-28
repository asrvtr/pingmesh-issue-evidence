//! How Alerts show in the UI.
//!
//! - **Banner on every page:** when an alert webhook is failing, a line
//!   under the header names it (never its URL) and links to the Probe
//!   list's Alerts section. Added by [`banner`], a layer over the whole
//!   router, to every HTML page that has a header.
//! - **Probe list:** each Probe's Silence, the webhooks and their health,
//!   and the Silences (see [`crate::probes_page`]).
//! - **`GET /api/alerts`:** [`crate::alerts::AlertsView`].

use std::fmt::Write;

use axum::Form;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use crate::Controller;
use crate::html::{CSS, esc};
use crate::query::{self, QueryOrigin, QueryScope};
use crate::read_error;

pub(crate) fn routes() -> axum::Router<Controller> {
    axum::Router::new().route("/alerts/threshold", axum::routing::post(set_threshold))
}

#[derive(Deserialize)]
struct ThresholdForm {
    #[serde(default)]
    min_firing_alerts_per_metro: Option<String>,
    /// Accepted aliases for simpler non-browser callers.
    #[serde(default)]
    threshold: Option<String>,
    #[serde(default)]
    n: Option<String>,
}

/// An escaped HTML error page with the shared theme and a link back to the
/// Alerts section of the Probes page.
fn error_page(status: StatusCode, title: &str, message: &str) -> Response {
    let title = esc(title);
    let message = esc(message);
    let mut out = String::new();
    let _ = write!(
        out,
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Pingmesh: {title}</title>
<style>{CSS}</style></head><body>
<header class="top"><div class="brand"><span class="wm">VULTR</span><span class="prod">Pingmesh</span></div></header>
<main><h1 class="page">{title}</h1>
<p class="notice">{message}</p>
<p class="prob-links"><a href="/probes#alerts">Back to Probes</a></p>
</main></body></html>
"#
    );
    (
        status,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        out,
    )
        .into_response()
}

fn parse_positive(raw: Option<String>) -> Result<u32, String> {
    let s = raw.unwrap_or_default();
    let s = s.trim();
    if s.is_empty() {
        return Err("the threshold needs a positive whole number".into());
    }
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "the threshold must be a positive whole number, not {s:?}"
        ));
    }
    let n: u32 = s
        .parse()
        .map_err(|_| format!("the threshold {s:?} is too large"))?;
    if n == 0 {
        return Err("the threshold must be at least 1".into());
    }
    Ok(n)
}

/// `POST /alerts/threshold`: change the global webhook delivery threshold.
/// Primary-only and same-origin, like the Silence controls (ADR-0003,
/// ADR-0012). Validation happens before anything is stored.
async fn set_threshold(State(c): State<Controller>, Form(f): Form<ThresholdForm>) -> Response {
    let Some(role) = c.primary_role() else {
        return error_page(
            StatusCode::FORBIDDEN,
            "Primary Controller only",
            "The Alert delivery threshold is set on the Primary Controller only (ADR-0003).",
        );
    };
    let raw = f.min_firing_alerts_per_metro.or(f.threshold).or(f.n);
    let n = match parse_positive(raw) {
        Ok(n) => n,
        Err(msg) => {
            return error_page(StatusCode::BAD_REQUEST, "Invalid threshold", &msg);
        }
    };
    match c.set_min_firing_alerts_per_metro(&role, n).await {
        Ok(_) => (
            StatusCode::SEE_OTHER,
            [(header::LOCATION, "/probes#alerts")],
        )
            .into_response(),
        Err(e) => read_error::html_with_fallback_link(&e, "/probes#alerts"),
    }
}

pub(crate) async fn alerts_json(State(c): State<Controller>) -> Response {
    match c.alerts_view().await {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => read_error::json(&e),
    }
}

/// Puts the failing-webhook banner under the header of HTML pages.
pub(crate) async fn banner(State(c): State<Controller>, req: Request, next: Next) -> Response {
    let is_get = matches!(
        req.method(),
        &axum::http::Method::GET | &axum::http::Method::HEAD
    );
    let resp = next.run(req).await;
    let is_html = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/html"));
    if !is_html || !resp.status().is_success() || c.config().alerts.webhooks.is_empty() {
        return resp;
    }
    // The banner read is bounded: on a GET it sits inside the request scope
    // and is capped by the remaining request deadline, skipping the banner
    // if expired so a built page is never turned into a 504. After a POST
    // (whose mutation response must not change) it uses a short bounded
    // budget of its own.
    let log_skipped = |started: std::time::Instant| {
        let rid = query::current_request_id();
        let route = QueryScope::current()
            .map(|s| s.route().to_string())
            .unwrap_or_else(|| "/".to_string());
        crate::query_log::banner_skipped(&rid, &route, started.elapsed().as_secs_f64() * 1000.0);
    };
    let statuses = if is_get {
        let started = std::time::Instant::now();
        let Some(deadline) = QueryScope::current().and_then(|s| s.deadline()) else {
            log_skipped(started);
            return resp;
        };
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining <= std::time::Duration::from_millis(query::MIN_SEND_REMAINING_MS as u64 + 20) {
            log_skipped(started);
            return resp;
        }
        match tokio::time::timeout(remaining, c.webhook_statuses()).await {
            Ok(Ok(statuses)) => statuses,
            _ => {
                log_skipped(started);
                return resp;
            }
        }
    } else {
        let started = std::time::Instant::now();
        let short = std::time::Duration::from_millis(
            c.config()
                .http
                .read_timeout_ms
                .min(c.config().clickhouse.read_timeout_ms)
                .min(5_000),
        );
        let scope =
            QueryScope::background(QueryOrigin::HttpPost, Some(std::time::Instant::now() + short));
        let c2 = c.clone();
        match query::in_scope(scope, async move {
            tokio::time::timeout(short, c2.webhook_statuses())
                .await
                .ok()
                .and_then(Result::ok)
        })
        .await
        {
            Some(statuses) => statuses,
            None => {
                log_skipped(started);
                return resp;
            }
        }
    };
    let failing: Vec<_> = statuses.iter().filter(|w| w.failing).collect();
    if failing.is_empty() {
        return resp;
    }
    let (mut parts, body) = resp.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 32 * 1024 * 1024).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut html = String::from_utf8_lossy(&bytes).into_owned();
    if let Some(i) = html.find("</header>") {
        let names: Vec<String> = failing
            .iter()
            .map(|w| {
                format!(
                    "{} ({})",
                    esc(&w.name),
                    esc(&read_error::safe_webhook_error(w.last_error.as_deref()))
                )
            })
            .collect();
        let banner = format!(
            r#"<div class="alert-banner" id="webhook-banner" role="alert"><span class="ico" aria-hidden="true">&#10005;</span>Alert webhook failing: {}. Alerts are queued/held and retried. <a href="/probes#alerts">Details</a></div>"#,
            names.join(", ")
        );
        html.insert_str(i + "</header>".len(), &banner);
    }
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(html))
}
