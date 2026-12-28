//! The Traces section of the Pair panel, `GET /api/traces` and `POST /trace`
//! (see [`crate::traces`]).

use std::fmt::Write;

use axum::Form;
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use pingmesh_export::Family;
use serde::Deserialize;

use crate::Controller;
use crate::edges::TraceProtocol;
use crate::html::esc;
use crate::navigation::format_input;
use crate::read_error;
use crate::traces::{LIST_LIMIT, Reason, Trace, dest_probe_inconclusive};

pub(crate) fn routes() -> axum::Router<Controller> {
    axum::Router::new()
        .route("/api/traces", axum::routing::get(json))
        .route("/trace", axum::routing::post(trace_now))
        .route("/api/coincidence", axum::routing::get(coincidence))
}

#[derive(Deserialize)]
struct CoincidenceQuery {
    since: Option<String>,
    min_peers: Option<u64>,
}

/// `GET /api/coincidence?since=1h&min_peers=3` (ADR-0009).
async fn coincidence(State(c): State<Controller>, Query(q): Query<CoincidenceQuery>) -> Response {
    let span = match crate::alerts::parse_duration(q.since.as_deref().unwrap_or("1h")) {
        Ok(s) => s,
        Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
    };
    match c.coincidence(span, q.min_peers.unwrap_or(3).max(1)).await {
        Ok(r) => axum::Json(r).into_response(),
        Err(e) => read_error::json(&e),
    }
}

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    src: String,
    dst: String,
    family: Option<Family>,
}

async fn json(State(c): State<Controller>, Query(q): Query<ListQuery>) -> Response {
    if q.src == q.dst || !c.has_probe(&q.src) || !c.has_probe(&q.dst) {
        return (
            StatusCode::NOT_FOUND,
            "give two different configured Probes",
        )
            .into_response();
    }
    match c.traces_of(&q.src, &q.dst, q.family, LIST_LIMIT).await {
        Ok(t) => axum::Json(t).into_response(),
        Err(e) => read_error::json(&e),
    }
}

#[derive(Deserialize)]
struct TraceForm {
    src: String,
    dst: String,
    family: Option<Family>,
}

async fn trace_now(State(c): State<Controller>, Form(f): Form<TraceForm>) -> Response {
    let Some(role) = c.primary_role() else {
        return (
            StatusCode::FORBIDDEN,
            "Traces run from the Primary Controller only (ADR-0003).",
        )
            .into_response();
    };
    if f.src == f.dst || !c.has_probe(&f.src) || !c.has_probe(&f.dst) {
        return (
            StatusCode::NOT_FOUND,
            "give two different configured Probes",
        )
            .into_response();
    }
    let results = match c.trace_pair_everything(&role, &f.src, &f.dst, None).await {
        Ok(r) => r,
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("already running")
                || msg.contains("busy:")
                || msg.contains("already tracing")
                || msg.contains("trace lock held")
            {
                return trace_still_running(&f);
            }
            return read_error::html(&e);
        }
    };
    let succeeded = results.iter().filter(|r| r.is_ok()).count();
    let errors: Vec<&String> = results.iter().filter_map(|r| r.as_ref().err()).collect();
    let any_busy = errors.iter().any(|e| {
        e.contains("already running")
            || e.contains("busy:")
            || e.contains("already tracing")
            || e.contains("trace lock held")
    });
    if succeeded == 0 && any_busy {
        return trace_still_running(&f);
    }
    if !results.is_empty() && succeeded == 0 {
        let body = errors
            .iter()
            .map(|e| bounded_error_text(e))
            .collect::<Vec<_>>()
            .join("\n");
        return (StatusCode::BAD_GATEWAY, format!("No trace worked:\n{body}")).into_response();
    }
    let family = match f.family.unwrap_or(Family::Ipv4) {
        Family::Ipv4 => "ipv4",
        Family::Ipv6 => "ipv6",
    };
    (
        StatusCode::SEE_OTHER,
        [(
            header::LOCATION,
            format!("/pair?src={}&dst={}&family={family}#traces", f.src, f.dst),
        )],
    )
        .into_response()
}

fn trace_still_running(f: &TraceForm) -> Response {
    let family = match f.family.unwrap_or(Family::Ipv4) {
        Family::Ipv4 => "ipv4",
        Family::Ipv6 => "ipv6",
    };
    let link = format!(
        "/pair?src={}&dst={}&family={family}#traces",
        crate::html::esc(&crate::pair::url_part(&f.src)),
        crate::html::esc(&crate::pair::url_part(&f.dst)),
    );
    read_error::html_notice(
        StatusCode::CONFLICT,
        "Trace still running",
        "A trace for this Pair is still running. Its result will appear on the Pair page when it finishes; this request did not start another trace.",
        &link,
    )
}

/// Bounds an Agent/trace failure for the POST /trace response: single line,
/// no control characters, at most 240 characters. It never includes
/// ClickHouse URL/SQL/body (traces are Agent-side); callers that hit storage
/// use `read_error` instead.
fn bounded_error_text(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let clean = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= 240 {
        clean
    } else {
        let mut out: String = clean.chars().take(239).collect();
        out.push('\u{2026}');
        out
    }
}

fn reason_text(r: Reason) -> &'static str {
    match r {
        Reason::Manual => "asked for",
        Reason::Transition => "Pair went red",
        Reason::Periodic => "baseline",
    }
}

fn when(secs: i64) -> String {
    format!("{} UTC", format_input(secs).replace('T', " "))
}

/// The section, to go at the end of the Pair panel.
pub(crate) async fn section(c: &Controller, a: &str, b: &str, family: Family) -> String {
    let mut out = String::new();
    out.push_str(r#"<section class="traces" id="traces"><h3>Traces</h3>"#);
    if c.primary_role().is_none() {
        out.push_str(
            r#"<p class="sample">Traces are recorded and shown on the Primary Controller only.</p></section>"#,
        );
        return out;
    }
    let _ = write!(
        out,
        r#"<form method="post" action="/trace"><input type="hidden" name="src" value="{0}"><input type="hidden" name="dst" value="{1}"><input type="hidden" name="family" value="{2}"><button type="submit">Trace now</button> <span class="sample">ICMP mtr, both directions, every Mesh both Probes have (the standard vendor-report form)</span></form>"#,
        esc(a),
        esc(b),
        match family {
            Family::Ipv4 => "ipv4",
            Family::Ipv6 => "ipv6",
        },
    );
    let traces = match c.traces_of(a, b, Some(family), LIST_LIMIT).await {
        Ok(t) => t,
        Err(_e) => {
            let _ = write!(
                out,
                r#"<p class="sample">Could not read traces; check the Controller logs for details.</p></section>"#
            );
            return out;
        }
    };
    out.push_str(
        r#"<p class="sample coverage-caveat">ICMP mtr cannot directly measure TCP- or STAMP-only loss. A clean ICMP trace does not prove that a TCP or STAMP loss alarm was false.</p>"#,
    );
    let statuses = c.trace_coverage(a, b, family);
    if !statuses.is_empty() {
        out.push_str(r#"<ul class="trace-coverage" aria-label="Current trace coverage">"#);
        for s in &statuses {
            let dir = format!("{} &#x2192; {}", esc(&s.source), esc(&s.destination));
            match s.state.as_str() {
                "traced" => {
                    let _ = write!(
                        out,
                        r#"<li data-state="traced"><strong>{dir}</strong>: <strong>Traced at {}</strong> ({}, {})</li>"#,
                        esc(&when(s.at.unwrap_or(s.onset))),
                        esc(s.origin.as_deref().unwrap_or("Controller")),
                        esc(s
                            .protocol
                            .as_deref()
                            .unwrap_or("icmp")
                            .to_uppercase()
                            .as_str()),
                    );
                }
                "running" => {
                    let _ = write!(
                        out,
                        r#"<li data-state="running"><strong>{dir}</strong>: <strong>Running since {}</strong></li>"#,
                        esc(&when(s.at.unwrap_or(s.onset))),
                    );
                }
                "queued" => {
                    let _ = write!(
                        out,
                        r#"<li data-state="queued" data-reason="{}"><strong>{dir}</strong>: <strong>Queued since {}</strong> ({})</li>"#,
                        esc(s.reason.as_deref().unwrap_or("waiting")),
                        esc(&when(s.at.unwrap_or(s.onset))),
                        esc(s.reason.as_deref().unwrap_or("waiting")),
                    );
                }
                _ => {
                    let reason = s.reason.as_deref().unwrap_or("waiting");
                    let mut shown = reason.to_string();
                    if let Some(first) = shown.get_mut(0..1) {
                        first.make_ascii_uppercase();
                    }
                    let _ = write!(
                        out,
                        r#"<li data-state="not-traced" data-reason="{}"><strong>{dir}</strong>: <strong>Not traced since loss began at {}</strong>: {}</li>"#,
                        esc(reason),
                        esc(&when(s.onset)),
                        esc(&shown),
                    );
                }
            }
        }
        out.push_str("</ul>");
    }
    if traces.is_empty() {
        out.push_str(r#"<p class="sample">No traces of this Pair in this Mesh yet.</p></section>"#);
        return out;
    }
    out.push_str(
        r#"<p class="sample">Final-host loss uses a separate fixed-TTL run covering every requested destination probe. Older path-only traces are <strong>inconclusive</strong> on a partial sample, multi-TTL destination replies or several last-hop responders. Routers rate-limit replies, so intermediate loss alone is ignored. Tap a trace for its per-TTL <code>mtr --report</code>.</p><ul class="trace-list">"#,
    );
    for t in &traces {
        let predates = c
            .coverage_onset(&t.source, &t.destination, t.family)
            .is_some_and(|onset| t.started_at < onset);
        trace_item(&mut out, t, predates);
    }
    out.push_str("</ul>");
    for (i, t) in traces.iter().enumerate() {
        let older = traces[i + 1..]
            .iter()
            .find(|candidate| same_series(t, candidate));
        let newer = traces[..i]
            .iter()
            .rev()
            .find(|candidate| same_series(t, candidate));
        viewer(&mut out, t, older, newer);
    }
    // Escape closes the viewer. Left/Right follow the explicit Older/Newer
    // sample links without wrapping or changing direction/protocol.
    out.push_str(
        r##"<script>(() => {
        const current = () => document.querySelector('.viewer:target');
        const CONTROL = 'input,textarea,select,audio,video,[contenteditable]:not([contenteditable="false"]),[role="textbox"],[role="searchbox"],[role="combobox"],[role="listbox"],[role="menu"],[role="menubar"],[role="menuitem"],[role="radiogroup"],[role="radio"],[role="slider"],[role="spinbutton"],[role="tablist"],[role="tab"],[role="scrollbar"],[role="toolbar"],[role="tree"],[role="treeitem"],[role="treegrid"],[role="grid"],[role="row"],[role="option"]';
        let navigating = false;
        addEventListener('hashchange', () => {
            if (!navigating) return;
            navigating = false;
            current()?.querySelector('.viewer-close')?.focus({ preventScroll: true });
        });
        addEventListener('keydown', (event) => {
            const viewer = current();
            if (!viewer || event.defaultPrevented || event.isComposing) return;
            if (event.key === 'Escape') {
                event.preventDefault();
                event.stopImmediatePropagation();
                location.hash = '#traces';
                return;
            }
            if (event.key !== 'ArrowLeft' && event.key !== 'ArrowRight') return;
            if (event.repeat || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
            const inControl = (el) => el && typeof el.closest === 'function' && !!el.closest(CONTROL);
            if (inControl(event.target) || inControl(document.activeElement) || document.activeElement?.isContentEditable) return;
            event.preventDefault();
            if (navigating) return;
            const dir = event.key === 'ArrowLeft' ? 'older' : 'newer';
            const link = viewer.querySelector(`.trace-step.${dir}[href]`);
            if (!link) return;
            navigating = true;
            location.assign(link.href);
            setTimeout(() => { navigating = false; }, 1500);
        });
        })()</script></section>"##,
    );
    out
}

fn proto_text(t: &Trace) -> &'static str {
    match t.protocol {
        TraceProtocol::Tcp => "TCP",
        TraceProtocol::Icmp => "ICMP",
    }
}

/// The element id of a trace's viewer.
fn viewer_id(t: &Trace) -> String {
    format!(
        "trace-{}-{}-{}-{}",
        t.started_at,
        t.source,
        t.destination,
        t.protocol.as_str()
    )
    .chars()
    .map(|c| {
        if c.is_ascii_alphanumeric() || c == '-' {
            c
        } else {
            '_'
        }
    })
    .collect()
}

fn same_series(a: &Trace, b: &Trace) -> bool {
    a.source == b.source
        && a.destination == b.destination
        && a.family == b.family
        && a.protocol == b.protocol
}

/// One line in the list; it opens the viewer.
fn trace_item(out: &mut String, t: &Trace, predates_loss: bool) {
    let path_label = if t.path_error.is_some() {
        "path report failed".to_string()
    } else {
        format!(
            "{} hops{}",
            t.hop_count,
            if t.reached {
                ""
            } else {
                " (did not reach the peer)"
            }
        )
    };
    let _ = write!(
        out,
        r##"<li class="trace" data-source="{src}" data-destination="{dst}" data-protocol="{p}" data-path="{hash}" data-path-changed="{changed}"><a class="trace-open" href="#{id}"><span class="t-when">{when}</span><span class="t-what">{src} &#x2192; {dst} &#xb7; {proto}</span><span class="t-why">{reason} &#xb7; {path}</span>"##,
        id = viewer_id(t),
        src = esc(&t.source),
        dst = esc(&t.destination),
        p = t.protocol.as_str(),
        hash = t.path_hash,
        changed = t.path_changed,
        when = when(t.started_at),
        proto = proto_text(t),
        reason = reason_text(t.reason),
        path = esc(&path_label),
    );
    let inconclusive = match &t.dest_probe {
        Some(p) => dest_probe_inconclusive(p),
        None => t.verdict.starts_with("Inconclusive"),
    };
    if t.first_lossy_ttl.is_some() || t.verdict.contains("a real loss signal") {
        out.push_str(r#"<strong class="t-loss">loss to destination</strong>"#);
    } else if inconclusive {
        out.push_str(r#"<strong class="t-inconclusive">inconclusive</strong>"#);
    }
    if t.path_error.is_some() {
        out.push_str(r#"<strong class="path-error">path report failed</strong>"#);
    }
    if predates_loss {
        out.push_str(r#"<strong class="trace-predates">predates this loss</strong>"#);
    }
    if t.path_changed {
        out.push_str(r#"<strong class="path-changed">path changed</strong>"#);
    }
    out.push_str("</a></li>");
}

/// The full-screen viewer for one trace, opened by the `:target` of its id
/// (no script needed; the back button closes it too). The report is laid out
/// like `mtr --report`, as addresses or as hostnames (a radio toggle in CSS).
fn viewer(out: &mut String, t: &Trace, older: Option<&Trace>, newer: Option<&Trace>) {
    let _ = write!(
        out,
        r##"<div class="viewer" id="{id}" role="dialog" aria-modal="true" aria-label="mtr report {src} to {dst}"><div class="viewer-bar"><div class="viewer-title"><b>{src} &#x2192; {dst}</b><span>{proto} &#xb7; IPv{fam} &#xb7; {when}</span></div><a class="viewer-close" href="#traces" aria-label="Close">&#x2715;</a></div><div class="viewer-body"><p class="verdict">{verdict}</p>"##,
        id = viewer_id(t),
        src = esc(&t.source),
        dst = esc(&t.destination),
        proto = proto_text(t),
        fam = if t.family == Family::Ipv4 { 4 } else { 6 },
        when = when(t.started_at),
        verdict = esc(&t.verdict),
    );
    out.push_str(
        r#"<nav class="graph-window-nav trace-window-nav" aria-label="Traceroute sample history">"#,
    );
    if let Some(older) = older {
        let _ = write!(
            out,
            r##"<a class="graph-step trace-step older" data-dir="older" rel="prev" href="#{id}" aria-label="Older traceroute sample (Left Arrow)">&#x2190; Older sample</a>"##,
            id = viewer_id(older),
        );
    } else {
        out.push_str(r#"<span class="graph-step trace-step older is-boundary" role="link" aria-disabled="true">&#x2190; Oldest sample</span>"#);
    }
    if let Some(newer) = newer {
        let _ = write!(
            out,
            r##"<a class="graph-step trace-step newer" data-dir="newer" rel="next" href="#{id}" aria-label="Newer traceroute sample (Right Arrow)">Newer sample &#x2192;</a>"##,
            id = viewer_id(newer),
        );
    } else {
        out.push_str(r#"<span class="graph-step trace-step newer is-boundary" role="link" aria-disabled="true">Newest sample &#x2192;</span>"#);
    }
    out.push_str("</nav>");
    if t.path_changed {
        out.push_str(r#"<p class="verdict path-changed">The path differs from the trace before this one.</p>"#);
    }
    if let Some(timing) = &t.timing {
        let _ = write!(
            out,
            r#"<p class="sample trace-timing" data-measurement-order="{}">Order: {} (destination probe {}–{} ms, path report {}–{} ms after trace start)</p>"#,
            esc(&timing.measurement_order),
            esc(&timing.measurement_order),
            timing.dest_probe_start_ms,
            timing.dest_probe_end_ms,
            timing.path_report_start_ms,
            timing.path_report_end_ms,
        );
    }
    let id = viewer_id(t);
    let any_names = t
        .hops
        .iter()
        .any(|h| h.host.is_some() || !h.hosts.is_empty());
    let _ = write!(
        out,
        r##"<div class="names" role="radiogroup" aria-label="Show hops as"><input type="radio" class="ip" name="n-{id}" id="ip-{id}" checked><label for="ip-{id}">IP addresses</label><input type="radio" class="host" name="n-{id}" id="host-{id}"><label for="host-{id}">Hostnames</label></div>"##,
    );
    if !any_names {
        out.push_str(r#"<p class="sample names-note">No hostnames were found for this trace's hops (no reverse DNS, or it was stored before names were kept), so the hostname view shows the addresses.</p>"#);
    }
    let _ = write!(
        out,
        r#"<p class="sample">Raw per-TTL diagnostics: a row's Loss% uses only probes sent at that TTL and is not whole-run destination loss. Use the verdict above for the final-host result.</p><pre class="mtr ip" aria-label="mtr report with addresses">{}</pre><pre class="mtr host" aria-label="mtr report with hostnames">{}</pre></div></div>"#,
        esc(&crate::traces::report_text(t, false)),
        esc(&crate::traces::report_text(t, true)),
    );
}
