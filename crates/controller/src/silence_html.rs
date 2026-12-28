//! The Probes page's Silence controls: `POST /silence` (create a fixed
//! 24-hour manual Silence), `POST /silence/lift` (lift a manual Silence
//! early), and `POST /silence/clear` (clear one exact stored automatic
//! rebuild/upgrade operation Silence early; manual Silences are refused).
//! All are POST-only, same-origin (checked by the router's middleware) and
//! Primary-only (ADR-0003). No JavaScript and no external resources: they
//! are ordinary forms with `303 See Other` redirects.

use std::fmt::Write;

use axum::Form;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use crate::Controller;
use crate::html::{CSS, esc, format_utc, version_banner};
use crate::primary::PrimaryRole;
use crate::read_error;
use crate::silence::{AlreadySilenced, ClearSilenceError, MAX_REASON_CHARS, WEB_SILENCE_SECS};

pub(crate) fn routes() -> axum::Router<Controller> {
    axum::Router::new()
        .route("/silence", axum::routing::post(create))
        .route("/silence/lift", axum::routing::post(lift))
        .route("/silence/clear", axum::routing::post(clear_automatic))
}

#[derive(Deserialize)]
struct SilenceForm {
    metro: Option<String>,
    reason: Option<String>,
}

#[derive(Deserialize)]
struct LiftForm {
    metro: Option<String>,
}

#[derive(Deserialize)]
struct ClearForm {
    metro: Option<String>,
    id: Option<String>,
}

fn redirect_to_silences() -> Response {
    (
        StatusCode::SEE_OTHER,
        [(header::LOCATION, "/probes#silences")],
    )
        .into_response()
}

/// An escaped HTML error page with the shared theme and a link back to the
/// Probes page, so an invalid form or a refused duplicate does not leave a
/// bare `text/plain` dead end in the browser.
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
<p class="prob-links"><a href="/probes#silences">Back to Probes</a></p>
</main>{banner}</body></html>
"#,
        banner = version_banner()
    );
    (
        status,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        out,
    )
        .into_response()
}

fn primary(c: &Controller) -> Result<PrimaryRole, Response> {
    c.primary_role().ok_or_else(|| {
        error_page(
            StatusCode::FORBIDDEN,
            "Primary Controller only",
            "Silences are set on the Primary Controller only (ADR-0003).",
        )
    })
}

fn metro_field(raw: Option<String>) -> Result<String, Response> {
    let metro = raw.unwrap_or_default().trim().to_string();
    if metro.is_empty() {
        return Err(error_page(
            StatusCode::BAD_REQUEST,
            "Invalid Silence request",
            "a Silence needs a Metro",
        ));
    }
    Ok(metro)
}

/// `POST /silence`: create a manual Silence of exactly 24 hours.
async fn create(State(c): State<Controller>, Form(f): Form<SilenceForm>) -> Response {
    let role = match primary(&c) {
        Ok(role) => role,
        Err(resp) => return resp,
    };
    let metro = match metro_field(f.metro) {
        Ok(metro) => metro,
        Err(resp) => return resp,
    };
    if !c.has_probe(&metro) {
        return error_page(
            StatusCode::NOT_FOUND,
            "No such Probe",
            &format!("no Probe in {metro}"),
        );
    }
    let reason = f.reason.unwrap_or_default();
    let reason = reason.trim();
    if reason.is_empty() {
        return error_page(
            StatusCode::BAD_REQUEST,
            "Invalid Silence request",
            "a Silence needs a reason",
        );
    }
    if reason.chars().count() > MAX_REASON_CHARS {
        return error_page(
            StatusCode::BAD_REQUEST,
            "Invalid Silence request",
            &format!("a Silence reason is at most {MAX_REASON_CHARS} characters"),
        );
    }
    match c.silence(&role, &metro, WEB_SILENCE_SECS, reason).await {
        Ok(_) => redirect_to_silences(),
        Err(e) => {
            if let Some(conflict) = e.downcast_ref::<AlreadySilenced>() {
                return error_page(
                    StatusCode::CONFLICT,
                    "Silence refused",
                    &format!(
                        "Probe {} is already silenced until {} ({}); lift that Silence first",
                        conflict.silence.metro,
                        format_utc(conflict.silence.until),
                        conflict.silence.reason
                    ),
                );
            }
            read_error::html_with_fallback_link(&e, "/probes#silences")
        }
    }
}

/// `POST /silence/lift`: lift every manual Silence in force for a Metro
/// early. Automatic Silences are never touched; lifting nothing is an
/// idempotent `303`.
async fn lift(State(c): State<Controller>, Form(f): Form<LiftForm>) -> Response {
    let role = match primary(&c) {
        Ok(role) => role,
        Err(resp) => return resp,
    };
    let metro = match metro_field(f.metro) {
        Ok(metro) => metro,
        Err(resp) => return resp,
    };
    if !c.has_probe(&metro) {
        return error_page(
            StatusCode::NOT_FOUND,
            "No such Probe",
            &format!("no Probe in {metro}"),
        );
    }
    match c.lift_manual_silence(&role, &metro).await {
        Ok(_) => redirect_to_silences(),
        Err(e) => read_error::html_with_fallback_link(&e, "/probes#silences"),
    }
}

/// `POST /silence/clear`: clear one exact stored automatic operation
/// Silence early. Manual Silences are refused; no other automatic Silence
/// is touched.
async fn clear_automatic(State(c): State<Controller>, Form(f): Form<ClearForm>) -> Response {
    let role = match primary(&c) {
        Ok(role) => role,
        Err(resp) => return resp,
    };
    let metro = match metro_field(f.metro) {
        Ok(metro) => metro,
        Err(resp) => return resp,
    };
    if !c.has_probe(&metro) {
        return error_page(
            StatusCode::NOT_FOUND,
            "No such Probe",
            &format!("no Probe in {metro}"),
        );
    }
    let id = f.id.unwrap_or_default().trim().to_string();
    if id.is_empty() {
        return error_page(
            StatusCode::BAD_REQUEST,
            "Invalid automatic Silence request",
            "an automatic Silence needs its id",
        );
    }
    match c.clear_automatic_silence(&role, &metro, &id).await {
        Ok(_) => redirect_to_silences(),
        Err(e) => {
            if let Some(err) = e.downcast_ref::<ClearSilenceError>() {
                let (status, title) = match err {
                    ClearSilenceError::NotFound { .. } => {
                        (StatusCode::NOT_FOUND, "No such Silence")
                    }
                    ClearSilenceError::NotAutomatic { .. } => {
                        (StatusCode::BAD_REQUEST, "Automatic Silence only")
                    }
                };
                return error_page(status, title, &err.to_string());
            }
            read_error::html_with_fallback_link(&e, "/probes#silences")
        }
    }
}
