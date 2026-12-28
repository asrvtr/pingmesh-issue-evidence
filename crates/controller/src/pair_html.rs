//! The Pair drill-down dialog (HTML) and the Pair endpoints.
//!
//! `GET /pair?src=..&dst=..` is the Matrix page with the Pair's information
//! in a viewport-constrained dialog. Every Matrix cell links there, so
//! opening a dialog needs no script. `GET /api/pair` returns the same model
//! as JSON (see [`crate::pair`]).
//!
//! The dialog keeps the category controls and the Pair header fixed while
//! each category scrolls inside itself: **Summary Health** (the initial tab:
//! state, p50, Baseline, drift, loss and both Probes' health), **Graphs**
//! (forward charts per protocol against the Baseline), **History** (lost
//! Pings and Rebuilds), **Reverse Pair** (the reverse direction's charts and
//! lost Pings) and **Traces**. STAMP's loss bars split by named physical
//! endpoint direction and unknown/unattributable loss (issue #34). Links
//! swap the direction, open the same Pair in the other Mesh, and close the
//! dialog back to the Matrix. A shared control selects 2h or 24h for the
//! whole dialog and is kept in navigation URLs. Each chart also has an
//! accessible enlarged view with the same range control. State is always
//! spelled out, never by colour alone.
//!
//! Tabs are ARIA tabs with arrow-key movement; the dialog moves focus into
//! itself, traps Tab, and returns to the Matrix on Escape. Hashes
//! (`#graph-..`, `#trace-..`, `#traces`) select the category that contains
//! that detail so existing deep links keep working.

use std::fmt::Write;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use pingmesh_export::{Family, Protocol, WINDOW_SECS};
use serde::Deserialize;

use crate::Controller;
use crate::config::Thresholds;
use crate::health::ProbeHealthView;
use crate::html::{self, SidePanel, esc, look};
use crate::navigation::{self, format_input};
use crate::pair::{
    DAY_HISTORY_WINDOWS, Direction, HISTORY_WINDOWS, HistoryPoint, LostPings, PairOptions,
    PairView, ProtocolHistory, family_name, pair_url, protocol_name,
};
use crate::pair_graph::{self, COMPACT, ChartGeom, LARGE};
use crate::read_error;
use crate::timing;

/// Query of the Pair endpoints.
#[derive(Deserialize, Debug, Clone)]
pub struct PairQuery {
    pub src: String,
    pub dst: String,
    pub family: Option<Family>,
    #[serde(default, deserialize_with = "crate::known_protocol::option")]
    pub protocol: Option<Protocol>,
    pub window: Option<String>,
    pub at: Option<String>,
    pub range: Option<String>,
}

enum ViewError {
    NotFound(String),
    BadRequest(String),
    Internal(anyhow::Error),
}

impl ViewError {
    fn into_response(self, json: bool) -> Response {
        match self {
            ViewError::NotFound(msg) => (StatusCode::NOT_FOUND, msg).into_response(),
            ViewError::BadRequest(e) => (StatusCode::BAD_REQUEST, e).into_response(),
            ViewError::Internal(e) => {
                if json {
                    read_error::json(&e)
                } else {
                    read_error::html(&e)
                }
            }
        }
    }
}

/// The model for a query, with the Window shown, or the error.
async fn view(c: &Controller, q: &PairQuery) -> Result<(PairView, navigation::Shown), ViewError> {
    if q.src == q.dst || !c.has_probe(&q.src) || !c.has_probe(&q.dst) {
        return Err(ViewError::NotFound(format!(
            "no Pair {} -> {}: give two configured Probes",
            q.src, q.dst
        )));
    }
    let shown = c
        .shown_window(q.window.as_deref(), q.at.as_deref())
        .map_err(ViewError::BadRequest)?;
    let mut keep = if shown.live {
        String::new()
    } else {
        format!("&window={}", shown.window_start)
    };
    let history_windows = match q.range.as_deref() {
        None | Some("2h") => HISTORY_WINDOWS,
        Some("24h") => DAY_HISTORY_WINDOWS,
        Some(other) => {
            return Err(ViewError::BadRequest(format!(
                "range must be 2h or 24h, not {other:?}"
            )));
        }
    };
    match q.range.as_deref() {
        Some("24h") => keep += "&range=24h",
        Some("2h") => keep += "&range=2h",
        _ => {}
    }
    let family = q.family.unwrap_or(Family::Ipv4);
    let protocol = q.protocol.unwrap_or(Protocol::Tcp);
    match c
        .pair_at(
            &q.src,
            &q.dst,
            family,
            protocol,
            PairOptions {
                window_start: shown.window_start,
                history_windows,
                keep,
            },
        )
        .await
    {
        Ok(v) => {
            crate::query::check_current_deadline()
                .map_err(|e| ViewError::Internal(anyhow::Error::new(e)))?;
            tokio::task::yield_now().await;
            Ok((v, shown))
        }
        Err(e) => Err(ViewError::Internal(e)),
    }
}

pub(crate) async fn json(State(c): State<Controller>, Query(q): Query<PairQuery>) -> Response {
    match view(&c, &q).await {
        Ok((v, _)) => {
            timing::time_section(timing::Section::Serialize, || axum::Json(v).into_response())
        }
        Err(e) => e.into_response(true),
    }
}

pub(crate) async fn page(State(c): State<Controller>, Query(q): Query<PairQuery>) -> Response {
    let (v, shown) = match view(&c, &q).await {
        Ok(v) => v,
        Err(e) => return e.into_response(false),
    };
    let matrix = match c.matrix_at(v.family, v.protocol, v.window_start).await {
        Ok(m) => m,
        Err(e) => return read_error::html(&e),
    };
    let keep = if shown.live {
        String::new()
    } else {
        format!("&window={}", shown.window_start)
    };
    let history_range = q.range.as_deref().unwrap_or("");
    let traces = crate::traces_html::section(&c, &v.source, &v.destination, v.family).await;
    let archive = if shown.live {
        None
    } else {
        let current = c.current_window();
        Some(ArchiveNav {
            current,
            window_start: shown.window_start,
            oldest: pair_graph::oldest_archived_window(current, c.arrival_grace_secs()),
        })
    };
    let panel = timing::time_section(timing::Section::Render, || {
        render_panel(
            &v,
            &keep,
            history_range,
            &c.config().thresholds,
            &traces,
            archive,
        )
    });
    let side = SidePanel {
        src: &v.source,
        dst: &v.destination,
        html: panel,
    };
    let page = timing::time_section(timing::Section::Render, || {
        html::render_matrix_page_with(
            &matrix,
            c.config().web.logo_path.is_some(),
            &c.config().thresholds,
            Some(&c.nav(shown)),
            Some(&side),
            history_range,
        )
    });
    Html(page).into_response()
}

fn mesh_name(f: Family) -> &'static str {
    match f {
        Family::Ipv4 => "IPv4",
        Family::Ipv6 => "IPv6",
    }
}

fn proto_label(p: Protocol) -> &'static str {
    p.label()
}

fn ms(v: Option<f64>) -> String {
    v.map_or("\u{2013}".to_string(), |v| format!("{v:.1} ms"))
}

/// `YYYY-MM-DD HH:MM:SS.mmm` UTC.
fn format_ms(at_ms: i64) -> String {
    let secs = at_ms.div_euclid(1000);
    format!(
        "{}:{:02}.{:03}",
        format_input(secs).replace('T', " "),
        secs.rem_euclid(60),
        at_ms.rem_euclid(1000)
    )
}

/// A state chip, with icon and words.
fn chip(out: &mut String, d: &Direction) {
    let l = look(d.cell.state, d.cell.level);
    let class = match l.level {
        Some(level) => format!("{} {level}", l.state),
        None => l.state.to_string(),
    };
    let _ = write!(
        out,
        r#"<span class="chip {class}" data-state="{}"><span class="ico" aria-hidden="true">{}</span>{}</span>"#,
        l.state, l.icon, l.label
    );
}

fn history_words(v: &PairView) -> String {
    format!("{} hours", v.history.windows / 60)
}

fn history_short(v: &PairView) -> String {
    format!("{} h", v.history.windows / 60)
}

fn metrics_dl(out: &mut String, d: &Direction) {
    let c = &d.cell;
    let drift = match (c.p50_ms, c.baseline_ms) {
        (Some(p), Some(b)) => {
            let d = p - b;
            format!("{:+.1} ms", if d.abs() < 0.05 { 0.0 } else { d })
        }
        _ => "\u{2013}".to_string(),
    };
    let loss = if c.sent > 0 {
        format!(
            "{:.1}%",
            f64::from(c.sent - c.answered.min(c.sent)) * 100.0 / f64::from(c.sent)
        )
    } else {
        "\u{2013}".to_string()
    };
    let _ = write!(
        out,
        r#"<dl class="kv"><div><dt>p50</dt><dd>{}</dd></div><div><dt>Baseline</dt><dd>{}</dd></div><div><dt>Drift</dt><dd>{drift}</dd></div><div><dt>Loss</dt><dd>{loss}</dd></div></dl>"#,
        ms(c.p50_ms),
        ms(c.baseline_ms),
    );
}

fn direction_heading(out: &mut String, d: &Direction, title: &str) {
    let _ = write!(
        out,
        r#"<h3>{title}: {} &#x2192; {} "#,
        esc(&d.source),
        esc(&d.destination)
    );
    chip(out, d);
    out.push_str("</h3>");
}

#[derive(Clone, Copy)]
struct ArchiveNav {
    current: i64,
    window_start: i64,
    oldest: i64,
}

#[derive(Clone, Copy)]
struct PanelCtx<'a> {
    keep_window: &'a str,
    thresholds: &'a Thresholds,
    archive: Option<ArchiveNav>,
}

fn placeholder_history(v: &PairView, d: &Direction) -> ProtocolHistory {
    let windows = (0..v.history.windows)
        .map(|i| HistoryPoint {
            window_start: v.history.from + i * WINDOW_SECS,
            stale: !d.received_windows.get(i as usize).copied().unwrap_or(false),
            sent: 0,
            answered: 0,
            loss_pct: None,
            p50_ms: None,
            reflected: None,
            loss_directions: None,
            one_way: None,
            one_way_absolute: None,
        })
        .collect();
    ProtocolHistory {
        protocol: v.protocol,
        baseline_ms: None,
        windows,
    }
}

fn charts(out: &mut String, v: &PairView, d: &Direction, key: &str, ctx: PanelCtx) {
    if d.protocols.is_empty() {
        let _ = write!(
            out,
            r#"<p class="sample">No Pings measured in the last {}.</p>"#,
            history_words(v),
        );
    }
    for p in &d.protocols {
        chart(out, v, d, p, key, ctx, false);
        // STAMP alone reads a direction: how each has moved, beside the
        // round trip it is part of (ticket 29). In an archived view keep
        // the delay viewer even if every Window lacks direction readings,
        // so stepping Windows never drops the selected graph.
        if p.protocol == Protocol::Stamp {
            one_way_chart(out, v, d, p, key, ctx, ctx.archive.is_some(), false);
        }
    }
    // In an archived enlarged view the user can step into a Window whose
    // selected range has no rows for the selected protocol. Keep the
    // selected chart (an honest empty/stale chart) so the viewer stays
    // open and navigation never dead-ends.
    if ctx.archive.is_some() && !d.protocols.iter().any(|p| p.protocol == v.protocol) {
        let empty = placeholder_history(v, d);
        chart(out, v, d, &empty, key, ctx, true);
        if empty.protocol == Protocol::Stamp {
            one_way_chart(out, v, d, &empty, key, ctx, true, true);
        }
    }
}

fn render_panel(
    v: &PairView,
    keep_window: &str,
    history_range: &str,
    thresholds: &Thresholds,
    traces: &str,
    archive: Option<ArchiveNav>,
) -> String {
    let mut out = String::new();
    let ctx = PanelCtx {
        keep_window,
        thresholds,
        archive,
    };
    let range_param = if v.history.windows == DAY_HISTORY_WINDOWS {
        "24h"
    } else {
        "2h"
    };
    let api_url = format!(
        "/api{}&window={}&range={range_param}",
        pair_url(&v.source, &v.destination, v.family, v.protocol, ""),
        v.history.to
    );
    let keep = if history_range.is_empty() {
        keep_window.to_string()
    } else {
        format!("{keep_window}&range={history_range}")
    };
    let (src, dst) = (esc(&v.source), esc(&v.destination));
    let close_href = format!(
        "/?family={}&protocol={}{keep}",
        family_name(v.family),
        protocol_name(v.protocol)
    );
    let other = &v.other_mesh;
    let other_label = look(other.state, other.level).label;
    let _ = write!(
        out,
        r#"<aside class="pair-dialog" role="dialog" aria-modal="true" aria-labelledby="pair-title" data-api-url="{}"><a class="pair-backdrop" href="{}" tabindex="-1" aria-label="Close Pair dialog"></a><div class="pair-box" tabindex="-1" data-close-href="{}"><div class="pair-head"><div class="pair-heading"><p class="sample">Selected Pair &#xb7; {} &#xb7; {}</p><h2 id="pair-title">{src} &#x2192; {dst}</h2><p class="pair-state">"#,
        esc(&api_url),
        esc(&close_href),
        esc(&close_href),
        mesh_name(v.family),
        proto_label(v.protocol),
    );
    chip(&mut out, &v.forward);
    out.push_str(r#"</p></div><div class="pair-actions"><nav class="btns" aria-label="Pair">"#);
    let _ = write!(
        out,
        r#"<a class="swap" href="{}">Swap direction</a><a class="other-mesh" href="{}" data-state="{}">Same Pair in {}: {}</a><a class="close" href="{}">Close</a></nav>"#,
        esc(&pair_url(
            &v.destination,
            &v.source,
            v.family,
            v.protocol,
            &keep
        )),
        esc(&other.url),
        look(other.state, other.level).state,
        mesh_name(other.family),
        other_label,
        esc(&close_href),
    );
    html::switch(
        &mut out,
        "Pair history range",
        &[
            (
                "2h",
                pair_url(
                    &v.source,
                    &v.destination,
                    v.family,
                    v.protocol,
                    &format!("{keep_window}&range=2h"),
                ),
                v.history.windows == HISTORY_WINDOWS,
            ),
            (
                "24h",
                pair_url(
                    &v.source,
                    &v.destination,
                    v.family,
                    v.protocol,
                    &format!("{keep_window}&range=24h"),
                ),
                v.history.windows == DAY_HISTORY_WINDOWS,
            ),
        ],
    );
    out.push_str("</div></div>");

    // The category switcher stays at the top of the dialog; each panel
    // scrolls inside itself.
    out.push_str(r#"<div class="pair-tabs" role="tablist" aria-label="Pair detail categories">"#);
    for (name, label, selected) in [
        ("summary", "Summary Health", true),
        ("graphs", "Graphs", false),
        ("history", "History", false),
        ("reverse", "Reverse Pair", false),
        ("traces", "Traces", false),
    ] {
        let _ = write!(
            out,
            r#"<button type="button" role="tab" id="tab-{name}" aria-controls="panel-{name}" aria-selected="{}" tabindex="{}" data-tab="{name}">{label}</button>"#,
            if selected { "true" } else { "false" },
            if selected { "0" } else { "-1" }
        );
    }
    out.push_str(r#"</div><div class="pair-panels">"#);

    // Summary Health: the answer to "is it bad, which direction, and why?"
    // without scrolling through any other category.
    out.push_str(r#"<section class="pair-panel" id="panel-summary" role="tabpanel" aria-labelledby="tab-summary" data-panel="summary" tabindex="0"><div class="summary-grid"><div class="summary-forward"><div class="summary-head"><span class="label">This Pair</span>"#);
    chip(&mut out, &v.forward);
    out.push_str("</div>");
    metrics_dl(&mut out, &v.forward);
    out.push_str(r#"</div><div class="summary-reverse"><div class="summary-head"><span class="label">Reverse Pair</span>"#);
    chip(&mut out, &v.reverse);
    out.push_str("</div>");
    metrics_dl(&mut out, &v.reverse);
    out.push_str(r#"</div></div><div class="pair-health">"#);
    health(
        &mut out,
        &v.health.source,
        "source",
        "Source",
        &history_words(v),
    );
    health(
        &mut out,
        &v.health.destination,
        "destination",
        "Destination",
        &history_words(v),
    );
    out.push_str(r#"</div><p class="pair-note">Stale means the source Probe sent no results for this Window (the state is unknown, not a network fault). Host-suspect and Clock-suspect flag readings you cannot trust, never the Pair state.</p><details class="pair-key"><summary>How to read this</summary><ul><li>STAMP loss bars split by physical leg; unknown/unattributable loss is never assigned a direction.</li><li>Drift is p50 against the Baseline; the colour is judged over a span of Windows.</li><li>Trace caveats and per-TTL mtr reports are in the Traces tab.</li></ul></details></section>"#);

    // Graphs: forward charts, with the full range control shared above.
    out.push_str(r#"<section class="pair-panel" id="panel-graphs" role="tabpanel" aria-labelledby="tab-graphs" data-panel="graphs" tabindex="0" hidden><p class="pair-note">p50 (solid), Baseline (dashed), loss bars and hatched Stale Windows. Tap the magnifier to enlarge any graph.</p>"#);
    out.push_str(r#"<section class="dir" data-direction="forward">"#);
    direction_heading(&mut out, &v.forward, "This Pair");
    charts(&mut out, v, &v.forward, "forward", ctx);
    out.push_str("</section></section>");

    // History: forward lost Pings and Rebuilds, contained in this category.
    out.push_str(r#"<section class="pair-panel" id="panel-history" role="tabpanel" aria-labelledby="tab-history" data-panel="history" tabindex="0" hidden>"#);
    out.push_str(r#"<section class="dir history-dir" data-direction="forward">"#);
    direction_heading(&mut out, &v.forward, "History");
    lost_table(&mut out, &v.forward.lost_pings, &history_words(v));
    rebuilds(&mut out, v);
    out.push_str("</section></section>");

    // Reverse Pair: its own state, charts and lost Pings.
    out.push_str(r#"<section class="pair-panel" id="panel-reverse" role="tabpanel" aria-labelledby="tab-reverse" data-panel="reverse" tabindex="0" hidden>"#);
    out.push_str(r#"<section class="dir" data-direction="reverse">"#);
    direction_heading(&mut out, &v.reverse, "Reverse Pair");
    metrics_dl(&mut out, &v.reverse);
    charts(&mut out, v, &v.reverse, "reverse", ctx);
    lost_table(&mut out, &v.reverse.lost_pings, &history_words(v));
    out.push_str("</section></section>");

    // Traces: the trace list, Trace now form and full-screen trace viewer.
    out.push_str(r#"<section class="pair-panel" id="panel-traces" role="tabpanel" aria-labelledby="tab-traces" data-panel="traces" tabindex="0" hidden>"#);
    out.push_str(traces);
    out.push_str("</section>");

    out.push_str("</div>");
    hover_script(&mut out);
    graph_script(&mut out);
    pair_script(&mut out);
    out.push_str("</div></aside>");
    out
}

/// Tab switching, focus management and Escape for the Pair dialog. Tabs
/// are ARIA tabs with roving tabindex; arrows, Home and End move between
/// them. The hash selects a category so `#traces` and detail links still
/// open the category that holds them.
fn pair_script(out: &mut String) {
    out.push_str(r##"<script>(() => {
        const dialog = document.querySelector('.pair-dialog');
        if (!dialog) return;
        const box = dialog.querySelector('.pair-box');
        const tabs = [...dialog.querySelectorAll('[role="tab"]')];
        const panels = [...dialog.querySelectorAll('[role="tabpanel"]')];
        const setTab = (name, focusTab) => {
            let found = false;
            for (const tab of tabs) {
                const selected = tab.dataset.tab === name;
                tab.setAttribute('aria-selected', selected ? 'true' : 'false');
                tab.tabIndex = selected ? 0 : -1;
                if (selected) {
                    found = true;
                    if (focusTab) tab.focus();
                }
            }
            for (const panel of panels) {
                panel.hidden = panel.dataset.panel !== name;
            }
            return found;
        };
        const tabFromHash = () => {
            const h = location.hash;
            if (/^#(summary|graphs|history|reverse|traces)$/.test(h)) return h.slice(1);
            if (!h || h === '#') return null;
            // A detail hash belongs to the category that holds it: reverse
            // charts live in Reverse Pair, not Graphs.
            const target = document.getElementById(h.slice(1));
            const panel = target?.closest('[role="tabpanel"]');
            if (panel?.dataset.panel) return panel.dataset.panel;
            if (h.startsWith('#graph-reverse-')) return 'reverse';
            if (h.startsWith('#graph-')) return 'graphs';
            if (h.startsWith('#trace-')) return 'traces';
            return null;
        };
        const syncHash = () => {
            const name = tabFromHash();
            if (name) setTab(name, false);
        };
        const activateTab = (name, focusTab) => {
            setTab(name, focusTab);
            const want = '#' + name;
            if (location.hash !== want) history.replaceState(null, '', want);
        };
        for (const tab of tabs) {
            tab.addEventListener('click', () => activateTab(tab.dataset.tab, false));
            tab.addEventListener('keydown', (event) => {
                const i = tabs.indexOf(tab);
                let next = null;
                if (event.key === 'ArrowRight') next = (i + 1) % tabs.length;
                else if (event.key === 'ArrowLeft') next = (i - 1 + tabs.length) % tabs.length;
                else if (event.key === 'Home') next = 0;
                else if (event.key === 'End') next = tabs.length - 1;
                else if (event.key === ' ' || event.key === 'Enter') {
                    event.preventDefault();
                    activateTab(tab.dataset.tab, true);
                    return;
                }
                if (next !== null) {
                    event.preventDefault();
                    activateTab(tabs[next].dataset.tab, true);
                }
            });
        }
        addEventListener('hashchange', syncHash);
        setTab(tabFromHash() || 'summary', false);
        let pairFocus = null;
        try {
            pairFocus = sessionStorage.getItem('pm-pair-focus');
            if (pairFocus) sessionStorage.removeItem('pm-pair-focus');
        } catch (_) {}
        requestAnimationFrame(() => {
            if (document.querySelector('.graph-viewer:target, .viewer:target')) return;
            const target = pairFocus && document.getElementById(pairFocus);
            if (target && box.contains(target) && target.getClientRects().length) {
                target.focus({ preventScroll: true });
                return;
            }
            box.focus({ preventScroll: true });
        });
        addEventListener('keydown', (event) => {
            if (event.defaultPrevented) return;
            if (document.querySelector('.graph-viewer:target, .viewer:target')) return;
            if (event.key === 'Escape') {
                event.preventDefault();
                location.href = box.dataset.closeHref;
                return;
            }
            if (event.key !== 'Tab') return;
            const items = [...box.querySelectorAll('a[href], button, input, select, textarea, [tabindex]:not([tabindex="-1"])')]
                .filter((el) => !el.disabled && el.tabIndex >= 0 && !el.closest('[hidden]') && el.offsetParent !== null);
            if (!items.length) return;
            const first = items[0];
            const last = items[items.length - 1];
            const active = document.activeElement;
            if (!box.contains(active)) {
                event.preventDefault();
                first.focus();
            } else if (event.shiftKey && (active === first || active === box)) {
                event.preventDefault();
                last.focus();
            } else if (!event.shiftKey && active === last) {
                event.preventDefault();
                first.focus();
            }
        });
        // Live Pair refresh is script-managed (the Pair page emits no
        // meta refresh) so an open enlarged graph or trace viewer suspends
        // it instead of reloading the document out from under the dialog.
        const refreshMeta = document.querySelector('meta[name="pingmesh-refresh"]');
        let refreshTimer = null;
        const overlayOpen = () => !!document.querySelector('.graph-viewer:target, .viewer:target');
        const scheduleRefresh = () => {
            clearTimeout(refreshTimer);
            refreshTimer = null;
            if (!refreshMeta || overlayOpen()) return;
            const secs = parseInt(refreshMeta.getAttribute('content') || '', 10);
            if (!Number.isFinite(secs) || secs <= 0) return;
            refreshTimer = setTimeout(() => {
                if (overlayOpen()) return;
                const active = document.activeElement;
                if (active && box.contains(active) && active !== box) {
                    const id = active.id || (active.dataset?.tab ? 'tab-' + active.dataset.tab : '');
                    if (id) {
                        try { sessionStorage.setItem('pm-pair-focus', id); } catch (_) {}
                    }
                }
                location.reload();
            }, secs * 1000);
        };
        addEventListener('hashchange', scheduleRefresh);
        addEventListener('load', scheduleRefresh);
        addEventListener('pageshow', scheduleRefresh);
        if (document.readyState === 'complete') scheduleRefresh();
    })()</script>"##);
}

/// The Rebuilds in the history, in words. The charts draw them too.
fn rebuilds(out: &mut String, v: &PairView) {
    if v.rebuilds.is_empty() {
        return;
    }
    let _ = write!(
        out,
        r#"<p class="sample rebuild-caption">Rebuilds, last {} (marked on charts; Baseline restarts at each)</p><ul class="rebuilds">"#,
        history_words(v),
    );
    for r in &v.rebuilds {
        let _ = write!(
            out,
            r#"<li data-metro="{0}"><span class="ico" aria-hidden="true">&#x21bb;</span>{0} Rebuilt <time datetime="{1}">{2}</time>{3}</li>"#,
            esc(&r.metro),
            r.at,
            html::format_utc(r.at),
            if r.observed { " (noticed)" } else { "" },
        );
    }
    out.push_str("</ul>");
}

/// One Probe's health: the readings in the Window shown, then the selected
/// history in words and as steal bars against the threshold.
fn health(out: &mut String, h: &ProbeHealthView, role: &str, title: &str, history: &str) {
    let _ = write!(
        out,
        r#"<section class="health" data-role="{role}" data-probe="{0}"><h3>{title}: {0}"#,
        esc(&h.probe)
    );
    if let (true, Some(steal)) = (h.host_suspect, h.now.and_then(|r| r.steal_pct)) {
        out.push(' ');
        out.push_str(&html::host_suspect_flag(steal, h.threshold_pct, true));
    }
    if let (true, Some(offset)) = (h.clock_suspect, h.now.and_then(|r| r.clock_offset_ms)) {
        out.push(' ');
        out.push_str(&html::clock_suspect_flag(
            offset,
            h.clock_threshold_ms,
            true,
        ));
    }
    out.push_str("</h3>");
    let Some(now) = h.now else {
        out.push_str(r#"<p class="sample no-health">No health readings from this Probe for this Window.</p>"#);
        return history_note(out, h, history);
    };
    let steal = now
        .steal_pct
        .map_or("\u{2013}".to_string(), |v| format!("{v:.1} %"));
    let load = now
        .load1
        .map_or("\u{2013}".to_string(), |v| format!("{v:.2}"));
    let offset = now
        .clock_offset_ms
        .map_or("not synchronised".to_string(), |v| format!("{v:.2} ms"));
    let _ = write!(
        out,
        r#"<dl class="kv"><div><dt>CPU steal</dt><dd data-reading="steal">{steal}</dd></div><div><dt>Load (1 min)</dt><dd data-reading="load">{load}</dd></div><div><dt>Clock offset</dt><dd data-reading="clock-offset">{offset}</dd></div></dl>"#,
    );
    history_note(out, h, history);
}

fn history_note(out: &mut String, h: &ProbeHealthView, history: &str) {
    if h.history.is_empty() {
        return out.push_str("</section>");
    }
    let max = h
        .max_steal_pct
        .map_or("\u{2013}".to_string(), |v| format!("{v:.1} %"));
    let _ = write!(
        out,
        r#"<p class="sample" data-reading="steal-history">Last {history}: highest steal {max}; over {}% in {} of {} Windows with readings.</p></section>"#,
        h.threshold_pct,
        h.windows_over_threshold,
        h.history.len()
    );
}

/// The compact chart's X labels (the small side panel keeps its old
/// two-label 2h / three-label 24h appearance; the enlarged chart below uses
/// adaptive UTC ticks instead).
fn time_labels(out: &mut String, v: &PairView) {
    let g = COMPACT;
    if v.history.windows == DAY_HISTORY_WINDOWS {
        let midpoint = (v.history.from + v.history.to + WINDOW_SECS) / 2;
        for (class, at, x, anchor) in [
            ("start", v.history.from, g.pad_l, "start"),
            ("mid", midpoint, (g.pad_l + g.w - g.pad_r) / 2.0, "middle"),
            ("end", v.history.to + WINDOW_SECS, g.w - g.pad_r, "end"),
        ] {
            let formatted = format_input(at);
            let (date, time) = formatted.split_once('T').expect("formatted UTC");
            let _ = write!(
                out,
                r#"<text class="time {class}" x="{x}" y="{}" text-anchor="{anchor}"><tspan x="{x}">{date}</tspan><tspan x="{x}" dy="10">{time} UTC</tspan></text>"#,
                g.h - 13.0,
            );
        }
        return;
    }
    let hhmm = |t: i64| format_input(t)[11..].to_string();
    let _ = write!(
        out,
        r#"<text class="time start" x="{}" y="{}">{} UTC</text><text class="time end" x="{}" y="{}" text-anchor="end">{}</text>"#,
        g.pad_l,
        g.h - 3.0,
        hhmm(v.history.from),
        g.w - g.pad_r,
        g.h - 3.0,
        hhmm(v.history.to + WINDOW_SECS)
    );
}

/// Adaptive single-line UTC X ticks for the enlarged SVGs: clock-aligned
/// intermediate ticks, with dates whenever the range crosses a day.
fn large_time_ticks(out: &mut String, v: &PairView, geom: &ChartGeom) {
    let to_end = v.history.to + WINDOW_SECS;
    let span_secs = v.history.windows.max(1) as f64 * WINDOW_SECS as f64;
    let plot_w = geom.plot_w();
    let plot_bottom = geom.plot_bottom();
    // Four-hour ticks for 24h and twenty-minute ticks for 2h: six to eight
    // evenly spaced candidates including the clock boundaries (midnight),
    // with narrow two-line date/time labels so they fit at laptop widths.
    let ticks = pair_graph::time_ticks(v.history.from, to_end, 8);
    let n = ticks.len();
    for (j, &t) in ticks.iter().enumerate() {
        let x = geom.pad_l + (t - v.history.from) as f64 / span_secs * plot_w;
        if j > 0 && j + 1 < n {
            let _ = write!(
                out,
                r#"<line class="grid vgrid" x1="{x:.2}" x2="{x:.2}" y1="{:.1}" y2="{plot_bottom:.1}"/>"#,
                geom.pad_t,
            );
        }
        let anchor = if j == 0 {
            "start"
        } else if j + 1 == n {
            "end"
        } else {
            "middle"
        };
        let class = if j == 0 {
            "time start"
        } else if j + 1 == n {
            "time end"
        } else {
            "time"
        };
        let label = pair_graph::time_tick_label(t, v.history.from, to_end);
        // Cross-day labels are drawn on two lines so full dates and times
        // fit without colliding at 6-10 ticks on a 24-hour axis.
        let date_time = label.split_once(' ').filter(|(date, time)| {
            date.chars().all(|c| c.is_ascii_digit() || c == '-') && time.ends_with(" UTC")
        });
        if let Some((date, time)) = date_time {
            let _ = write!(
                out,
                r#"<text class="{class}" data-at="{t}" x="{x:.2}" y="{:.1}" text-anchor="{anchor}"><tspan x="{x:.2}">{date} </tspan><tspan x="{x:.2}" dy="11">{time}</tspan></text>"#,
                plot_bottom + 12.0,
                date = esc(date),
                time = esc(time),
            );
        } else {
            let _ = write!(
                out,
                r#"<text class="{class}" data-at="{t}" x="{x:.2}" y="{:.1}" text-anchor="{anchor}">{}</text>"#,
                plot_bottom + 12.0,
                esc(&label),
            );
        }
    }
}

/// A Stale hatch pattern unique to this SVG (compact and enlarged copies of
/// the same chart are both in the DOM, so their ids must not collide).
fn stale_pattern(out: &mut String, id: &str, variant: &str) -> String {
    let pat = format!("stale-hatch-{id}-{variant}");
    let (tile, stripe) = if variant == "compact" {
        (7.0, 3.5)
    } else {
        // Fine enough that a narrow 24h Stale run still shows a stripe
        // inside its non-scaling outline.
        (2.5, 1.25)
    };
    let _ = write!(
        out,
        r#"<defs><pattern id="{pat}" width="{tile}" height="{tile}" patternUnits="userSpaceOnUse" patternTransform="rotate(45)"><rect width="{tile}" height="{tile}" style="fill:var(--staleA)"/><rect width="{stripe}" height="{tile}" style="fill:var(--staleB)"/></pattern></defs>"#
    );
    pat
}

/// Stale Window bands, merged across consecutive Stale Windows so a dense
/// 24h chart has no seams.
fn stale_runs(out: &mut String, h: &ProtocolHistory, geom: &ChartGeom, slot: f64, pat: &str) {
    let plot_h = geom.plot_h();
    let mut i = 0usize;
    while i < h.windows.len() {
        if !h.windows[i].stale {
            i += 1;
            continue;
        }
        let start_i = i;
        while i < h.windows.len() && h.windows[i].stale {
            i += 1;
        }
        let run = (i - start_i) as f64;
        // True time extent: a narrow Stale run stays narrow (the enlarged
        // chart outlines it with a non-scaling stroke so it stays visible).
        let x0 = geom.pad_l + start_i as f64 * slot;
        let width = run * slot;
        let crisp = if geom.compact {
            ""
        } else {
            r#" shape-rendering="crispEdges""#
        };
        let _ = write!(
            out,
            r#"<rect class="stale" x="{x0:.2}" y="{:.1}" width="{width:.2}" height="{plot_h:.1}" fill="url(#{pat})"{crisp}/>"#,
            geom.pad_t,
        );
    }
}

/// The STAMP loss-by-physical-direction legend (exact wording preserved).
fn stamp_loss_legend(out: &mut String, v: &PairView, d: &Direction, h: &ProtocolHistory) {
    let span = history_short(v);
    let mut totals = crate::pair::LossDirections::default();
    for p in &h.windows {
        if p.stale {
            continue;
        }
        let loss = p
            .loss_directions
            .unwrap_or_else(|| crate::pair::LossDirections {
                forward: 0,
                reverse: 0,
                unknown: p.sent.saturating_sub(p.answered),
            });
        totals.forward += loss.forward;
        totals.reverse += loss.reverse;
        totals.unknown += loss.unknown;
    }
    let (src, dst) = (esc(&d.source), esc(&d.destination));
    let _ = write!(
        out,
        r#"<p class="loss-legend" data-scope="stamp-loss-by-direction"><b>Loss by physical direction</b> (stacked bars; the total is request-or-reply transaction loss): <span class="key" data-legend="forward"><span class="swatch loss-forward"></span>Forward leg {src} &#x2192; {dst} (request lost): {} lost in {span}</span>; <span class="key" data-legend="reverse"><span class="swatch loss-reverse"></span>Reverse leg {dst} &#x2192; {src} (reply lost): {} lost in {span}</span>; <span class="key" data-legend="unknown"><span class="swatch loss-unknown"></span>unknown/unattributable: {} lost in {span}</span>.</p>"#,
        totals.forward, totals.reverse, totals.unknown
    );
}

fn rtt_large_legend(out: &mut String) {
    out.push_str(r#"<p class="chart-legend" data-legend="rtt"><span class="key"><span class="swatch p50"></span>p50 (solid)</span><span class="key"><span class="swatch baseline"></span>Baseline (dashed)</span><span class="key"><span class="swatch loss"></span>loss</span><span class="key"><span class="swatch stale"></span>Stale (hatched)</span><span class="key"><span class="swatch rebuild"></span>Rebuild</span><span class="key" data-axis-unit="ms">Y axis in ms</span></p>"#);
}

/// One RTT/loss chart SVG in either the compact side-panel geometry or the
/// wide enlarged geometry.
fn chart_svg(
    out: &mut String,
    v: &PairView,
    d: &Direction,
    h: &ProtocolHistory,
    geom: &ChartGeom,
    variant: &str,
    id: &str,
    direction_key: &str,
    placeholder: bool,
) {
    let label = proto_label(h.protocol);
    let is_stamp = h.protocol == Protocol::Stamp;
    let loss_label = if is_stamp {
        "loss by physical direction"
    } else {
        "loss"
    };
    let aria = if placeholder {
        format!(
            "{label} p50 and {loss_label} of {} to {}, no Pings measured in the last {}",
            d.source,
            d.destination,
            history_words(v)
        )
    } else {
        format!(
            "{label} p50 and {loss_label} of {} to {}, last {}",
            d.source,
            d.destination,
            history_words(v)
        )
    };
    let plot_w = geom.plot_w();
    let plot_h = geom.plot_h();
    let plot_right = geom.plot_right();
    let plot_bottom = geom.plot_bottom();
    let n = h.windows.len().max(1) as f64;
    let slot = plot_w / n;
    let span_secs = v.history.windows.max(1) as f64 * WINDOW_SECS as f64;
    let x_slot = |i: usize| geom.pad_l + (i as f64 + 0.5) * slot;
    let x_time = |t: i64| geom.pad_l + (t - v.history.from) as f64 / span_secs * plot_w;
    let raw_max = h
        .windows
        .iter()
        .filter_map(|p| p.p50_ms)
        .chain(h.baseline_ms)
        .fold(0.0_f64, f64::max);
    let compact_top = raw_max.max(1.0) * 1.1;
    let axis = pair_graph::nice_value_axis(if raw_max > 0.0 { raw_max * 1.02 } else { 0.0 }, 6);
    let axis_max = if geom.compact {
        compact_top
    } else {
        axis.max_ms
    };
    let y = |ms: f64| geom.pad_t + (1.0 - ms / axis_max) * plot_h;
    let to_end = v.history.to + WINDOW_SECS;
    let placeholder_attrs = if placeholder {
        let bits: String = h
            .windows
            .iter()
            .map(|p| if p.stale { '0' } else { '1' })
            .collect();
        format!(r#" data-placeholder="true" data-received-windows="{bits}""#)
    } else {
        String::new()
    };
    let _ = write!(
        out,
        r#"<svg viewBox="0 0 {w} {h}" role="img" aria-label="{aria}" class="chart-svg" data-variant="{variant}" data-chart-id="{id}" data-chart-kind="rtt" data-protocol="{proto}" data-direction="{dir}" data-source="{src}" data-destination="{dst}" data-from="{from}" data-to="{to_end}" data-windows="{windows}" data-window-secs="{WINDOW_SECS}" data-plot-left="{pl}" data-plot-right="{pr}" data-plot-top="{pt}" data-plot-bottom="{pb}" data-plot-width="{pw}" data-plot-height="{ph}" data-axis-max="{axis_max}"{placeholder_attrs}>"#,
        w = geom.w,
        h = geom.h,
        aria = esc(&aria),
        proto = protocol_name(h.protocol),
        dir = direction_key,
        src = esc(&d.source),
        dst = esc(&d.destination),
        from = v.history.from,
        windows = v.history.windows,
        pl = geom.pad_l,
        pr = plot_right,
        pt = geom.pad_t,
        pb = plot_bottom,
        pw = plot_w,
        ph = plot_h,
    );
    let pat = stale_pattern(out, id, variant);
    // Grid and Y axis.
    if geom.compact {
        let legacy_max = raw_max.max(1.0);
        for k in [0.0, 0.5, 1.0] {
            let val = legacy_max * k;
            let yy = y(val);
            let _ = write!(
                out,
                r#"<line class="grid" x1="{:.1}" x2="{plot_right:.1}" y1="{yy:.1}" y2="{yy:.1}"/><text class="y" x="{:.1}" y="{:.1}" text-anchor="end">{:.0}</text>"#,
                geom.pad_l,
                geom.pad_l - 4.0,
                yy + 4.0,
                val
            );
        }
        time_labels(out, v);
    } else {
        for tick in &axis.ticks {
            let yy = y(*tick);
            let _ = write!(
                out,
                r#"<line class="grid" x1="{:.1}" x2="{plot_right:.1}" y1="{yy:.1}" y2="{yy:.1}"/><text class="y" x="{:.1}" y="{:.1}" text-anchor="end">{}</text>"#,
                geom.pad_l,
                geom.pad_l - 6.0,
                yy + 4.0,
                pair_graph::format_tick(*tick, axis.step_ms),
            );
        }
        large_time_ticks(out, v, geom);
    }
    // Stale Windows.
    stale_runs(out, h, geom, slot, &pat);
    // Loss bars.
    let bar_min = if geom.compact { 1.5 } else { 2.5 };
    let bar_w = if geom.compact { slot } else { slot.max(1.5) };
    let crisp = if geom.compact {
        ""
    } else {
        r#" shape-rendering="crispEdges""#
    };
    for (i, p) in h.windows.iter().enumerate() {
        if p.stale {
            continue;
        }
        // Centre a minimum-width bar on the true Window slot centre, even at
        // the plot edges: the right margin has room and the x stays honest.
        let x0 = if geom.compact {
            geom.pad_l + i as f64 * slot
        } else {
            geom.pad_l + i as f64 * slot + (slot - bar_w) * 0.5
        };
        if is_stamp {
            let loss = p
                .loss_directions
                .unwrap_or_else(|| crate::pair::LossDirections {
                    forward: 0,
                    reverse: 0,
                    unknown: p.sent.saturating_sub(p.answered),
                });
            if loss.forward + loss.reverse + loss.unknown > 0 && p.sent > 0 {
                let mut bottom = plot_bottom;
                let segments = [
                    (
                        "forward",
                        loss.forward,
                        format!("{}->{}", d.source, d.destination),
                        format!(
                            "Forward loss on {} \u{2192} {} (request lost): {:.1}% ({} of {})",
                            d.source,
                            d.destination,
                            f64::from(loss.forward) * 100.0 / f64::from(p.sent),
                            loss.forward,
                            p.sent
                        ),
                    ),
                    (
                        "reverse",
                        loss.reverse,
                        format!("{}->{}", d.destination, d.source),
                        format!(
                            "Reverse loss on {} \u{2192} {} (reply lost): {:.1}% ({} of {})",
                            d.destination,
                            d.source,
                            f64::from(loss.reverse) * 100.0 / f64::from(p.sent),
                            loss.reverse,
                            p.sent
                        ),
                    ),
                    (
                        "unknown",
                        loss.unknown,
                        String::new(),
                        format!(
                            "Unknown/unattributable loss: {:.1}% ({} of {})",
                            f64::from(loss.unknown) * 100.0 / f64::from(p.sent),
                            loss.unknown,
                            p.sent
                        ),
                    ),
                ];
                for (kind, count, leg, title) in segments {
                    if count == 0 {
                        continue;
                    }
                    let pct = f64::from(count) * 100.0 / f64::from(p.sent);
                    let bh = (pct / 100.0 * geom.loss_h).max(bar_min);
                    let y = bottom - bh;
                    bottom = y;
                    let leg_attr = if leg.is_empty() {
                        String::new()
                    } else {
                        format!(r#" data-leg="{}""#, esc(&leg))
                    };
                    let _ = write!(
                        out,
                        r#"<rect class="loss loss-{kind}" data-loss="{kind}"{leg_attr} x="{x0:.2}" y="{y:.1}" width="{bar_w:.2}" height="{bh:.1}"{crisp}><title>{}</title></rect>"#,
                        esc(&title)
                    );
                }
            }
        } else if let Some(l) = p.loss_pct.filter(|l| *l > 0.0) {
            let bh = (l / 100.0 * geom.loss_h).max(bar_min);
            let _ = write!(
                out,
                r#"<rect class="loss" x="{x0:.2}" y="{:.1}" width="{bar_w:.2}" height="{bh:.1}"{crisp}><title>loss {l:.1}%</title></rect>"#,
                plot_bottom - bh
            );
        }
    }
    // Rebuilds of either Probe: a dotted line at their time and the Metro.
    let mut lanes = [f64::NEG_INFINITY; 3];
    for r in &v.rebuilds {
        if r.at < v.history.from || r.at > to_end {
            continue;
        }
        let at_x = x_time(r.at);
        let _ = write!(
            out,
            r#"<line class="rebuild" data-metro="{0}" x1="{at_x:.2}" x2="{at_x:.2}" y1="{1}" y2="{2:.1}"><title>{0} Rebuilt {3}</title></line>"#,
            esc(&r.metro),
            geom.pad_t,
            plot_bottom,
            html::format_utc(r.at),
        );
        if geom.compact {
            let _ = write!(
                out,
                r#"<text class="rebuild-label" x="{:.2}" y="{:.1}">&#x21bb; {}</text>"#,
                at_x + 2.0,
                geom.pad_t + 8.0,
                esc(&r.metro),
            );
        } else {
            let mut lane = 0usize;
            let mut best = lanes[0];
            for (l, x) in lanes.iter().enumerate().skip(1) {
                if *x < best {
                    best = *x;
                    lane = l;
                }
            }
            lanes[lane] = at_x;
            let y_label = geom.pad_t + 14.0 + lane as f64 * 14.0;
            let (lx, anchor) = if at_x > plot_right - 90.0 {
                (at_x - 2.0, "end")
            } else {
                (at_x + 2.0, "start")
            };
            let _ = write!(
                out,
                r#"<text class="rebuild-label" x="{lx:.2}" y="{y_label:.1}" text-anchor="{anchor}">&#x21bb; {}</text>"#,
                esc(&r.metro),
            );
        }
    }
    if let Some(b) = h.baseline_ms {
        let _ = write!(
            out,
            r#"<line class="baseline" x1="{:.1}" x2="{plot_right:.1}" y1="{:.1}" y2="{:.1}"/>"#,
            geom.pad_l,
            y(b),
            y(b)
        );
    }
    // p50 line, breaking (never interpolating) across missing Windows.
    let prec = if geom.compact { 1 } else { 2 };
    let mut path = String::new();
    let mut pen = false;
    let mut run: Vec<(f64, f64)> = Vec::new();
    let mut singles: Vec<(f64, f64)> = Vec::new();
    for (i, p) in h.windows.iter().enumerate() {
        match p.p50_ms {
            Some(ms) => {
                let xi = x_slot(i);
                let yi = y(ms);
                if pen {
                    let _ = write!(path, "L{xi:.prec$} {yi:.prec$}");
                } else {
                    let _ = write!(path, "M{xi:.prec$} {yi:.prec$}");
                    run.clear();
                }
                run.push((xi, yi));
                pen = true;
            }
            None => {
                pen = false;
                if run.len() == 1 {
                    singles.push(run[0]);
                }
                run.clear();
            }
        }
    }
    if run.len() == 1 {
        singles.push(run[0]);
    }
    if !path.is_empty() {
        let _ = write!(out, r#"<path class="p50" d="{path}"/>"#);
    }
    if !geom.compact {
        for (cx, cy) in singles {
            let _ = write!(
                out,
                r#"<circle class="p50-point" cx="{cx:.2}" cy="{cy:.2}" r="2"/>"#
            );
        }
    }
    out.push_str("</svg>");
}

fn chart(
    out: &mut String,
    v: &PairView,
    d: &Direction,
    h: &ProtocolHistory,
    key: &str,
    ctx: PanelCtx,
    placeholder: bool,
) {
    let id = format!("{key}-{}", protocol_name(h.protocol));
    let graph_label = format!(
        "{} graph of {} to {}",
        proto_label(h.protocol),
        d.source,
        d.destination
    );
    let zoom = format!(
        r##"<a class="chart-zoom" href="#graph-{id}" aria-label="Enlarge {}" title="Enlarge graph"><span aria-hidden="true">&#x1F50D;</span></a>"##,
        esc(&graph_label),
    );
    let label = proto_label(h.protocol);
    let is_stamp = h.protocol == Protocol::Stamp;
    let latest = h.windows.last();
    let (loss_now, p50_now) = latest.map_or((None, None), |p| (p.loss_pct, p.p50_ms));
    let lost_total: u32 = h
        .windows
        .iter()
        .map(|p| p.sent - p.answered.min(p.sent))
        .sum();
    let stale_n = h.windows.iter().filter(|p| p.stale).count();
    let measured = h.windows.iter().any(|p| p.sent > 0);
    let loss_now = loss_now.map_or("\u{2013}".to_string(), |l| format!("{l:.1}%"));
    let span = history_short(v);
    let loss_words = if !measured {
        format!("no Pings measured in {span}")
    } else if is_stamp {
        format!("transaction loss (request or reply) {loss_now} now, {lost_total} lost in {span}")
    } else {
        format!("loss {loss_now} now, {lost_total} lost in {span}")
    };
    let receipt = if measured {
        match latest.and_then(|p| p.reflected.map(|r| (r, p.sent))) {
            Some((reflected, sent)) => format!("; far Probe received {reflected} of {sent} now"),
            None => String::new(),
        }
    } else {
        String::new()
    };
    let caption = format!(
        r#"<b>{label}</b>: p50 {} now, Baseline {} (dashed); {loss_words}{receipt}{}"#,
        ms(p50_now),
        ms(h.baseline_ms),
        if stale_n > 0 {
            format!("; {stale_n} Stale Windows (hatched)")
        } else {
            String::new()
        },
    );
    let _ = write!(
        out,
        r#"<figure class="chart" id="chart-{id}" data-protocol="{}" data-chart-id="{id}" data-chart-kind="rtt">{zoom}<figcaption>{caption}</figcaption>"#,
        protocol_name(h.protocol),
    );
    // compact SVG
    chart_svg(out, v, d, h, &COMPACT, "compact", &id, key, placeholder);
    if is_stamp {
        stamp_loss_legend(out, v, d, h);
    }
    out.push_str("</figure>");

    // enlarged body, server-rendered inside the viewer
    let mut body = String::new();
    let _ = write!(
        body,
        r#"<div class="chart-large" data-chart-id="{id}" data-protocol="{}" data-chart-kind="rtt"><p class="graph-caption">{caption}</p>"#,
        protocol_name(h.protocol),
    );
    chart_svg(&mut body, v, d, h, &LARGE, "large", &id, key, placeholder);
    rtt_large_legend(&mut body);
    if is_stamp {
        stamp_loss_legend(&mut body, v, d, h);
    }
    body.push_str("</div>");
    graph_viewer(out, v, &id, &graph_label, ctx, &body);
}

fn graph_viewer(out: &mut String, v: &PairView, id: &str, label: &str, ctx: PanelCtx, body: &str) {
    let range_param = if v.history.windows == DAY_HISTORY_WINDOWS {
        "24h"
    } else {
        "2h"
    };
    let range_url = |range: &str| {
        format!(
            "{}#graph-{id}",
            pair_url(
                &v.source,
                &v.destination,
                v.family,
                v.protocol,
                &format!("{}&range={range}", ctx.keep_window),
            )
        )
    };
    let archived = ctx.archive;
    let described = if archived.is_some() {
        format!(r#" aria-describedby="graph-when-{id}""#)
    } else {
        String::new()
    };
    let _ = write!(
        out,
        r##"<div class="graph-viewer" id="graph-{id}" role="dialog" aria-modal="true" aria-labelledby="graph-title-{id}"{described} data-archived="{}"{}><a class="graph-backdrop" href="#chart-{id}" aria-hidden="true" tabindex="-1"></a><div class="graph-modal" tabindex="-1"><div class="graph-viewer-bar"><h3 id="graph-title-{id}">{}</h3><a class="graph-close" href="#chart-{id}" aria-label="Close enlarged graph"><span aria-hidden="true">&#x2715;</span></a></div>"##,
        if archived.is_some() { "true" } else { "false" },
        archived
            .map(|a| format!(r#" data-window-start="{}""#, a.window_start))
            .unwrap_or_default(),
        esc(label),
    );
    html::switch(
        out,
        "Enlarged graph history range",
        &[
            ("2h", range_url("2h"), v.history.windows == HISTORY_WINDOWS),
            (
                "24h",
                range_url("24h"),
                v.history.windows == DAY_HISTORY_WINDOWS,
            ),
        ],
    );
    if let Some(a) = archived {
        let step_url = |target: i64| {
            let keep = format!("&window={target}&range={range_param}");
            format!(
                "{}#graph-{id}",
                pair_url(&v.source, &v.destination, v.family, v.protocol, &keep)
            )
        };
        out.push_str(r#"<nav class="graph-window-nav" aria-label="Archived Window">"#);
        if a.window_start - WINDOW_SECS >= a.oldest {
            let _ = write!(
                out,
                r#"<a class="graph-step older" data-dir="older" rel="prev" href="{}" aria-label="Older Window (Left Arrow)">&#x2190; Older Window</a>"#,
                esc(&step_url(a.window_start - WINDOW_SECS)),
            );
        } else {
            out.push_str(r#"<span class="graph-step older is-boundary" data-dir="older" role="link" aria-disabled="true">&#x2190; Oldest archived Window</span>"#);
        }
        if a.window_start + WINDOW_SECS <= a.current {
            let _ = write!(
                out,
                r#"<a class="graph-step newer" data-dir="newer" rel="next" href="{}" aria-label="Newer Window (Right Arrow)">Newer Window &#x2192;</a>"#,
                esc(&step_url(a.window_start + WINDOW_SECS)),
            );
        } else {
            out.push_str(r#"<span class="graph-step newer is-boundary" data-dir="newer" role="link" aria-disabled="true">Newest archived Window &#x2192;</span>"#);
        }
        let iso = pair_graph::format_utc_minute(a.window_start)
            .replace(' ', "T")
            .replace(" UTC", "Z");
        let _ = write!(
            out,
            r#"<span class="graph-window-when" id="graph-when-{id}">Window <time datetime="{iso}">{}</time></span></nav>"#,
            pair_graph::format_utc_minute(a.window_start),
        );
    }
    let _ = write!(
        out,
        r#"<div class="graph-viewer-body">{body}</div></div></div>"#
    );
}

fn graph_script(out: &mut String) {
    out.push_str(r##"<script>(() => {
        let trigger = null;
        let openId = null;
        const current = () => document.querySelector('.graph-viewer:target');
        const layoutCompact = () => {
            for (const svg of document.querySelectorAll('.chart > svg, .one-way > svg')) {
                const scale = Math.abs(svg.getScreenCTM()?.d || 0);
                if (!Number.isFinite(scale) || scale <= 0) continue;
                for (const text of svg.querySelectorAll('text')) {
                    text.style.fontSize = `${12 / scale}px`;
                }
            }
        };
        const layout = (dialog) => {
            if (!dialog) return;
            const svg = dialog.querySelector('.graph-viewer-body svg');
            if (!svg) return;
            const ctm = svg.getScreenCTM();
            const scale = Math.abs(ctm?.d || 0);
            if (!Number.isFinite(scale) || scale <= 0) return;
            const target = 12.5;
            const fontUser = target / scale;
            for (const text of svg.querySelectorAll('text')) {
                text.style.fontSize = `${fontUser}px`;
            }
            const plotBottom = Number(svg.dataset.plotBottom) || 0;
            const viewH = svg.viewBox?.baseVal?.height || 0;
            const padBottom = Math.max(0, viewH - plotBottom);
            for (const text of svg.querySelectorAll('text.time')) {
                const twoLine = !!text.querySelector('tspan[dy]');
                const y = twoLine
                    ? plotBottom + padBottom / 2 - fontUser * 0.26
                    : plotBottom + padBottom / 2 + fontUser * 0.3;
                text.setAttribute('y', y.toFixed(2));
                for (const span of text.querySelectorAll('tspan[dy]')) {
                    span.setAttribute('dy', (fontUser * 1.12).toFixed(2));
                }
            }
            const fit = (nodes, horizontal, gap) => {
                for (const n of nodes) n.style.display = '';
                let boxes = nodes.map((n) => ({ n, r: n.getBoundingClientRect() }))
                    .filter((b) => b.r.width > 0 || b.r.height > 0);
                // X ticks arrive in time order (first/last are the endpoints);
                // Y ticks arrive 0..max, so order them top-to-bottom while
                // keeping the topmost and bottommost as the endpoints.
                if (!horizontal) boxes = [...boxes].sort((a, b) => a.r.top - b.r.top);
                if (boxes.length <= 1) return boxes.length;
                let keep = boxes.map(() => true);
                if (horizontal && boxes.length <= 16) {
                    // Choose the largest non-colliding subset; on a tie prefer
                    // the clock-aligned interior ticks (e.g. UTC midnight) over
                    // an endpoint that sits too close to them, and spread evenly.
                    const n = boxes.length;
                    let bestScore = -Infinity, bestMask = 0;
                    for (let mask = 1; mask < (1 << n); mask++) {
                        const sel = [];
                        for (let i = 0; i < n; i++) if (mask & (1 << i)) sel.push(i);
                        let ok = true;
                        for (let j = 1; j < sel.length; j++) {
                            if (boxes[sel[j]].r.left < boxes[sel[j - 1]].r.right + gap) { ok = false; break; }
                        }
                        if (!ok) continue;
                        const interior = sel.filter((i) => i > 0 && i < n - 1).length;
                        const endpoints = sel.length - interior;
                        let maxGap = 0;
                        for (let j = 1; j < sel.length; j++) {
                            const a = boxes[sel[j - 1]].r, b = boxes[sel[j]].r;
                            maxGap = Math.max(maxGap, b.left - a.right);
                        }
                        const score = sel.length * 1e6 + interior * 10000 + endpoints * 100 - maxGap;
                        if (score > bestScore) { bestScore = score; bestMask = mask; }
                    }
                    keep = boxes.map((_, i) => !!(bestMask & (1 << i)));
                } else {
                    const firstR = boxes[0].r, lastR = boxes[boxes.length - 1].r;
                    let prev = firstR;
                    for (let i = 1; i < boxes.length - 1; i++) {
                        const r = boxes[i].r;
                        const afterPrev = horizontal ? r.left >= prev.right + gap : r.top >= prev.bottom + gap;
                        const beforeLast = horizontal ? r.right <= lastR.left - gap : r.bottom <= lastR.top - gap;
                        if (afterPrev && beforeLast) prev = r;
                        else keep[i] = false;
                    }
                }
                boxes.forEach((b, i) => { if (!keep[i]) b.n.style.display = 'none'; });
                return keep.filter(Boolean).length;
            };
            const xs = fit([...svg.querySelectorAll('text.time')], true, 1);
            const ys = fit([...svg.querySelectorAll('text.y')], false, 3);
            svg.dataset.visibleX = String(xs);
            svg.dataset.visibleY = String(ys);
        };
        const releaseBackground = (box) => {
            if (!box) return;
            for (const el of box.querySelectorAll('[data-graph-inert]')) {
                el.inert = false;
                el.removeAttribute('aria-hidden');
                el.removeAttribute('data-graph-inert');
            }
        };
        const inertBackground = (dialog) => {
            const box = dialog.closest('.pair-box');
            if (!box) return;
            const mark = (el) => {
                el.inert = true;
                el.setAttribute('aria-hidden', 'true');
                el.dataset.graphInert = '1';
            };
            let node = dialog;
            while (node && node !== box) {
                const parent = node.parentElement;
                if (!parent) break;
                for (const sib of parent.children) {
                    if (sib !== node && !sib.contains(dialog)) mark(sib);
                }
                node = parent;
            }
        };
        const restoreFocus = (dialog) => {
            const stepToken = sessionStorage.getItem('pm-graph-step');
            if (stepToken && stepToken.startsWith(dialog.id + '|')) {
                const dir = stepToken.slice(dialog.id.length + 1);
                sessionStorage.removeItem('pm-graph-step');
                const link = dialog.querySelector(`.graph-step.${dir}[href]`);
                if (link) { link.focus({ preventScroll: true }); return; }
            }
            const token = sessionStorage.getItem('pm-graph-focus');
            if (token && token.startsWith(dialog.id + '|')) {
                const range = token.slice(dialog.id.length + 1);
                sessionStorage.removeItem('pm-graph-focus');
                const link = [...dialog.querySelectorAll('nav[aria-label="Enlarged graph history range"] a')]
                    .find((a) => a.textContent.trim() === range);
                if (link) { link.focus(); return; }
            }
            dialog.querySelector('.graph-close')?.focus();
        };
        const sync = () => {
            layoutCompact();
            const dialog = current();
            const box = document.querySelector('.pair-box');
            releaseBackground(box);
            document.body.classList.toggle('graph-open', !!dialog);
            if (dialog) {
                inertBackground(dialog);
                if (!trigger) {
                    trigger = document.querySelector('a.chart-zoom[href="#' + dialog.id + '"]');
                }
                layout(dialog);
                const newlyOpened = openId !== dialog.id;
                openId = dialog.id;
                if (newlyOpened) {
                    requestAnimationFrame(() => {
                        if (current() !== dialog) return;
                        layout(dialog);
                        restoreFocus(dialog);
                    });
                }
            } else {
                openId = null;
                window.PMChartHover?.hide?.();
                if (trigger) {
                    const back = trigger;
                    trigger = null;
                    if (document.contains(back) && back.getClientRects().length) back.focus();
                    else document.querySelector('.pair-tabs [role=tab][aria-selected=true]')?.focus();
                }
            }
        };
        let navigating = false;
        const CONTROL = 'input,textarea,select,audio,video,[contenteditable]:not([contenteditable="false"]),[role="textbox"],[role="searchbox"],[role="combobox"],[role="listbox"],[role="menu"],[role="menubar"],[role="menuitem"],[role="radiogroup"],[role="radio"],[role="slider"],[role="spinbutton"],[role="tablist"],[role="tab"],[role="scrollbar"],[role="toolbar"],[role="tree"],[role="treeitem"],[role="treegrid"],[role="grid"],[role="row"],[role="option"]';
        document.addEventListener('click', (event) => {
            const zoom = event.target.closest?.('a.chart-zoom');
            if (zoom) trigger = zoom;
            const closer = event.target.closest?.('.graph-viewer:target .graph-close, .graph-viewer:target .graph-backdrop');
            if (closer) {
                const d = closer.closest('.graph-viewer');
                if (d) {
                    event.preventDefault();
                    location.replace('#chart-' + d.id.slice(6));
                    return;
                }
            }
            const rangeLink = event.target.closest?.('.graph-viewer nav[aria-label="Enlarged graph history range"] a');
            if (rangeLink) {
                const d = rangeLink.closest('.graph-viewer');
                if (d) sessionStorage.setItem('pm-graph-focus', d.id + '|' + rangeLink.textContent.trim());
            }
            const stepLink = event.target.closest?.('.graph-viewer .graph-step[href]');
            if (stepLink) {
                const d = stepLink.closest('.graph-viewer');
                if (d) sessionStorage.setItem('pm-graph-step', d.id + '|' + stepLink.dataset.dir);
            }
        });
        document.addEventListener('focusin', (event) => {
            const dialog = current();
            if (!dialog || dialog.contains(event.target)) return;
            dialog.querySelector('.graph-modal')?.focus({ preventScroll: true });
        });
        addEventListener('hashchange', sync);
        // A full navigation with a fragment can resolve :target after this
        // inline script has run. Initialize again once loading finishes.
        addEventListener('load', sync);
        addEventListener('pageshow', sync);
        let raf = 0;
        const relayout = () => {
            if (raf) return;
            raf = requestAnimationFrame(() => {
                raf = 0;
                layoutCompact();
                const dialog = current();
                if (dialog) layout(dialog);
            });
        };
        addEventListener('resize', relayout);
        if (window.ResizeObserver) {
            const ro = new ResizeObserver((entries) => {
                let changed = false;
                for (const entry of entries) {
                    const r = entry.target.getBoundingClientRect();
                    const key = Math.round(r.width) + 'x' + Math.round(r.height);
                    if (entry.target.dataset.pmSize !== key) {
                        entry.target.dataset.pmSize = key;
                        changed = true;
                    }
                }
                if (changed) relayout();
            });
            for (const box of document.querySelectorAll('.graph-modal, .chart, .one-way')) {
                const r = box.getBoundingClientRect();
                box.dataset.pmSize = Math.round(r.width) + 'x' + Math.round(r.height);
                ro.observe(box);
            }
        }
        addEventListener('keydown', (event) => {
            const dialog = current();
            if (!dialog) return;
            if (event.defaultPrevented || event.isComposing) return;
            if (event.key === 'Escape') {
                event.preventDefault();
                location.replace('#chart-' + dialog.id.slice(6));
                return;
            }
            if (event.key === 'ArrowLeft' || event.key === 'ArrowRight') {
                if (event.defaultPrevented || event.isComposing || event.repeat) return;
                if (event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
                if (dialog.dataset.archived !== 'true') return;
                const inControl = (el) => el && typeof el.closest === 'function' && !!el.closest(CONTROL);
                if (inControl(event.target) || inControl(document.activeElement)) return;
                if (document.activeElement?.isContentEditable) return;
                event.preventDefault();
                if (navigating) return;
                const dir = event.key === 'ArrowLeft' ? 'older' : 'newer';
                const link = dialog.querySelector(`.graph-step.${dir}[href]`);
                if (!link) return;
                navigating = true;
                sessionStorage.setItem('pm-graph-step', dialog.id + '|' + dir);
                setTimeout(() => { navigating = false; }, 1500);
                location.assign(link.href);
                return;
            }
            if (event.key === 'Tab') {
                const items = [...dialog.querySelectorAll('a[href], button, input, select, textarea, [tabindex]:not([tabindex="-1"])')]
                    .filter((element) => !element.disabled && element.tabIndex >= 0 && element.getClientRects().length > 0);
                if (!items.length) return;
                const first = items[0];
                const last = items[items.length - 1];
                const outside = !dialog.contains(document.activeElement);
                if (event.shiftKey && (document.activeElement === first || outside)) {
                    event.preventDefault();
                    last.focus();
                } else if (!event.shiftKey && (document.activeElement === last || outside)) {
                    event.preventDefault();
                    first.focus();
                }
            }
        });
        sync();
        requestAnimationFrame(layoutCompact);
    })()</script>"##);
}

/// Hover inspection for every charted time Window (issue #50): snap to the
/// nearest Window, draw a crosshair and measured p50 marker, and show a
/// viewport-clamped tooltip with the full Window metrics. Data comes from
/// the same pinned `/api/pair` model the chart was rendered from, fetched
/// once per charted Window range and cached.
fn hover_script(out: &mut String) {
    out.push_str(r##"<script>(() => {
        const doc = document;
        const svgNs = 'http://www.w3.org/2000/svg';
        doc.documentElement.classList.add('chart-hover-ready');
        let tip = null;
        let active = null;
        let token = 0;
        const cache = new Map();
        const ensureTip = () => {
            if (tip) return tip;
            tip = doc.createElement('div');
            tip.className = 'chart-tip';
            tip.id = 'chart-tip';
            tip.setAttribute('role', 'tooltip');
            tip.hidden = true;
            doc.body.appendChild(tip);
            return tip;
        };
        const fmtMs = (v) => `${v.toFixed(1)} ms`;
        const fmtSigned = (v) => {
            const x = Math.abs(v) < 0.05 ? 0 : v;
            return `${x < 0 ? '\u2212' : '+'}${Math.abs(x).toFixed(1)} ms`;
        };
        const utc = (secs) => new Date(secs * 1000).toISOString().slice(0, 19).replace('T', ' ') + ' UTC';
        const protocolLabel = (p) => p === 'stamp' ? 'STAMP' : String(p || '').toUpperCase();
        const apiUrl = () => doc.querySelector('.pair-dialog')?.dataset.apiUrl || null;
        const payloadFor = (url) => {
            if (!url) return null;
            if (!cache.has(url)) {
                const entry = { data: null, promise: null };
                entry.promise = fetch(url, { headers: { accept: 'application/json' } })
                    .then((r) => { if (!r.ok) throw new Error('HTTP ' + r.status); return r.json(); })
                    .then((json) => { entry.data = json; return json; })
                    .catch(() => null);
                cache.set(url, entry);
            }
            return cache.get(url);
        };
        const geomOf = (svg) => {
            const n = (k) => Number(svg.dataset[k]);
            const left = n('plotLeft'), right = n('plotRight'), top = n('plotTop'), bottom = n('plotBottom');
            const count = n('windows'), from = n('from'), secs = n('windowSecs') || 60;
            return {
                left, right, top, bottom, count, from, secs,
                slot: (right - left) / Math.max(1, count),
                kind: svg.dataset.chartKind,
                protocol: svg.dataset.protocol,
                direction: svg.dataset.direction,
                source: svg.dataset.source,
                destination: svg.dataset.destination,
                axisMax: n('axisMax'),
                yReach: n('yReach'),
            };
        };
        const layerFor = (svg) => {
            let g = svg.querySelector('g.hover-layer');
            if (!g) {
                g = doc.createElementNS(svgNs, 'g');
                g.setAttribute('class', 'hover-layer');
                g.setAttribute('aria-hidden', 'true');
                g.setAttribute('pointer-events', 'none');
                const line = doc.createElementNS(svgNs, 'line');
                line.setAttribute('class', 'crosshair');
                g.appendChild(line);
                for (const series of ['p50', 'forward', 'reverse']) {
                    const c = doc.createElementNS(svgNs, 'circle');
                    c.setAttribute('class', 'point-marker');
                    c.setAttribute('data-series', series);
                    c.style.display = 'none';
                    g.appendChild(c);
                }
                svg.appendChild(g);
            }
            g.style.display = '';
            for (const c of g.querySelectorAll('.point-marker')) c.style.display = 'none';
            return g;
        };
        const hide = () => {
            token++;
            if (active?.svg) {
                const layer = active.svg.querySelector('g.hover-layer');
                if (layer) layer.style.display = 'none';
            }
            if (tip) {
                tip.hidden = true;
                tip.removeAttribute('data-window-start');
            }
            active = null;
        };
        const reset = () => { hide(); cache.clear(); };
        window.PMChartHover = { hide, reset };
        const placeTip = (x, y) => {
            const pad = 8;
            const w = tip.offsetWidth, h = tip.offsetHeight;
            let left = x + 14;
            if (left + w + pad > innerWidth) left = x - 14 - w;
            left = Math.max(pad, Math.min(left, innerWidth - w - pad));
            let top = y - h - 12;
            if (top < pad) top = y + 16;
            top = Math.max(pad, Math.min(top, innerHeight - h - pad));
            tip.style.left = `${Math.round(left)}px`;
            tip.style.top = `${Math.round(top)}px`;
        };
        const row = (dl, label, value, key) => {
            const div = doc.createElement('div');
            const dt = doc.createElement('dt');
            const dd = doc.createElement('dd');
            dt.textContent = label;
            dd.textContent = value;
            div.dataset.tip = key;
            dd.dataset.tip = key;
            div.append(dt, dd);
            dl.append(div);
        };
        const render = async (my) => {
            const a = active;
            if (!a) return;
            const svg = a.svg;
            const g = geomOf(svg);
            const start = g.from + a.idx * g.secs;
            const ctm = svg.getScreenCTM();
            if (!ctm) return;
            const layer = layerFor(svg);
            const xUser = g.left + (a.idx + 0.5) * g.slot;
            const line = layer.querySelector('.crosshair');
            line.setAttribute('x1', xUser);
            line.setAttribute('x2', xUser);
            line.setAttribute('y1', g.top);
            line.setAttribute('y2', g.bottom);
            line.setAttribute('data-window-start', start);
            const tipEl = ensureTip();
            tipEl.hidden = false;
            tipEl.dataset.windowStart = String(start);
            tipEl.dataset.state = 'loading';
            tipEl.replaceChildren();
            const header = doc.createElement('p');
            header.className = 'tip-time';
            const t = doc.createElement('time');
            t.dateTime = new Date(start * 1000).toISOString();
            t.textContent = utc(start);
            header.append(t);
            tipEl.append(header);
            const stateLine = doc.createElement('p');
            stateLine.className = 'tip-state';
            stateLine.dataset.tip = 'state';
            stateLine.textContent = 'Loading Window metrics\u2026';
            tipEl.append(stateLine);
            const anchorPt = svg.createSVGPoint();
            anchorPt.x = xUser;
            anchorPt.y = g.top;
            const screen = anchorPt.matrixTransform(ctm);
            placeTip(screen.x, a.clientY);
            const url = apiUrl();
            if (!url) {
                stateLine.textContent = 'Window metrics unavailable';
                tipEl.dataset.state = 'unavailable';
                placeTip(screen.x, a.clientY);
                return;
            }
            const entry = payloadFor(url);
            let payload = entry?.data;
            if (!payload) {
                await entry?.promise;
                if (my !== token || !active || active.svg !== svg || active.idx !== a.idx) return;
                payload = entry?.data;
            }
            if (my !== token || !active || active.svg !== svg || active.idx !== a.idx) return;
            if (!payload || !payload.history) {
                stateLine.textContent = 'Window metrics unavailable';
                tipEl.dataset.state = 'unavailable';
                placeTip(screen.x, a.clientY);
                return;
            }
            const hist = (payload[g.direction]?.protocols || []).find((p) => p.protocol === g.protocol);
            let point = hist?.windows?.[a.idx];
            if (!hist || !point || Number(point.window_start) !== start) {
                const bits = svg.dataset.receivedWindows;
                if (svg.dataset.placeholder === 'true' && bits && a.idx < bits.length) {
                    point = {
                        window_start: start,
                        stale: bits[a.idx] !== '1',
                        sent: 0,
                        answered: 0,
                        loss_pct: null,
                        p50_ms: null,
                        reflected: null,
                        loss_directions: null,
                        one_way: null,
                        one_way_absolute: null,
                    };
                } else {
                    stateLine.textContent = 'Window metrics unavailable';
                    tipEl.dataset.state = 'unavailable';
                    placeTip(screen.x, a.clientY);
                    return;
                }
            }
            const baseline = hist?.baseline_ms ?? null;
            const scale = Math.abs(svg.getScreenCTM().d) || 1;
            const plotH = g.bottom - g.top;
            const showMarker = (series, value) => {
                const c = layer.querySelector(`.point-marker[data-series="${series}"]`);
                if (!c) return;
                let yUser = null;
                if (g.kind === 'rtt' && series === 'p50' && value != null && g.axisMax > 0) {
                    yUser = g.top + (1 - value / g.axisMax) * plotH;
                } else if (g.kind === 'delay-change' && series !== 'p50' && value != null && g.yReach > 0) {
                    yUser = g.top + (0.5 - value / (2 * g.yReach)) * plotH;
                }
                if (yUser == null) {
                    c.style.display = 'none';
                    return;
                }
                c.setAttribute('cx', xUser);
                c.setAttribute('cy', yUser);
                c.setAttribute('r', 4 / scale);
                c.setAttribute('data-window-start', start);
                c.style.display = '';
            };
            showMarker('p50', point.stale ? null : point.p50_ms);
            showMarker('forward', point.stale ? null : point.one_way?.forward_change_ms);
            showMarker('reverse', point.stale ? null : point.one_way?.reverse_change_ms);

            const missing = '\u2013';
            let state = 'ok';
            let stateText = '';
            if (point.stale) {
                state = 'stale';
                stateText = `Stale \u2014 no Window received from ${g.source} (unknown, not a network fault)`;
            } else if (point.sent === 0) {
                state = 'no-data';
                stateText = `No Pings measured for ${protocolLabel(g.protocol)} in this Window`;
            } else if (point.answered === 0) {
                state = 'all-lost';
                stateText = 'No answers \u2014 all Pings lost';
            }
            tipEl.dataset.state = state;
            tipEl.replaceChildren(header);
            const stateEl = doc.createElement('p');
            stateEl.className = 'tip-state';
            stateEl.dataset.tip = 'state';
            stateEl.textContent = stateText || 'Measured';
            tipEl.append(stateEl, doc.createElement('dl'));
            const dl = tipEl.querySelector('dl');
            const p50 = point.p50_ms;
            const p50Value = point.stale ? missing
                : (p50 != null
                    ? fmtMs(p50)
                    : (point.sent > 0 && point.answered === 0 ? 'no answers' : missing));
            row(dl, 'p50', p50Value, 'p50');
            row(dl, 'Baseline', point.stale ? missing : (baseline != null ? fmtMs(baseline) : 'not available'), 'baseline');
            row(dl, 'Drift', (!point.stale && p50 != null && baseline != null) ? fmtSigned(p50 - baseline) : missing, 'drift');
            const counts = point.stale || point.sent === 0;
            row(dl, 'Sent', counts ? missing : String(point.sent), 'sent');
            row(dl, 'Answered', counts ? missing : String(point.answered), 'answered');
            const lost = Math.max(0, Number(point.sent) - Number(point.answered));
            row(dl, g.protocol === 'stamp' ? 'Loss (request or reply)' : 'Loss', (!point.stale && point.sent > 0 && point.loss_pct != null) ? `${lost} lost (${Number(point.loss_pct).toFixed(1)}%)` : missing, 'loss');
            if (g.protocol === 'stamp') {
                const dirs = point.loss_directions || ((!point.stale && point.sent > 0)
                    ? { forward: 0, reverse: 0, unknown: lost }
                    : null);
                const pct = (n) => `${n} (${(point.sent > 0 ? Number(n) * 100 / Number(point.sent) : 0).toFixed(1)}%)`;
                const dirValue = (n) => (!dirs || point.stale || point.sent === 0) ? missing : pct(n);
                row(dl, `Forward loss ${g.source} \u2192 ${g.destination} (request lost)`, dirValue(dirs?.forward ?? 0), 'stamp-forward-loss');
                row(dl, `Reverse loss ${g.destination} \u2192 ${g.source} (reply lost)`, dirValue(dirs?.reverse ?? 0), 'stamp-reverse-loss');
                row(dl, 'Unknown/unattributable loss', dirValue(dirs?.unknown ?? 0), 'stamp-unknown-loss');
                const reflected = point.reflected;
                const reflectedValue = point.stale || point.sent === 0
                    ? missing
                    : (reflected != null
                        ? `${reflected} of ${point.sent} (at least)`
                        : 'Not reported (no reply came back to say)');
                row(dl, `Far Probe ${g.destination} received`, reflectedValue, 'stamp-reflected');
                const ow = point.one_way;
                const owValue = (k) => {
                    if (point.stale || point.sent === 0) return missing;
                    if (!ow) return missing + ' (no direction readings)';
                    return ow[k] != null ? fmtSigned(ow[k]) : missing + ' (no Baseline yet)';
                };
                row(dl, `Forward change ${g.source} \u2192 ${g.destination} vs own Baseline`, owValue('forward_change_ms'), 'stamp-forward-change');
                row(dl, `Reverse change ${g.destination} \u2192 ${g.source} vs own Baseline`, owValue('reverse_change_ms'), 'stamp-reverse-change');
                const abs = point.one_way_absolute;
                const reasons = {
                    clock_suspect: 'withheld: Clock-suspect',
                    clock_offset_unknown: 'withheld: clock offset unknown',
                    clock_error_too_large: 'withheld: clock error too large',
                };
                let absValue;
                if (point.stale || point.sent === 0) absValue = missing;
                else if (abs && abs.withheld) absValue = reasons[abs.withheld] || 'withheld';
                else if (abs && abs.forward_ms != null && abs.reverse_ms != null) {
                    absValue = `Forward ${Number(abs.forward_ms).toFixed(1)} ms; Reverse ${Number(abs.reverse_ms).toFixed(1)} ms (see clock error above)`;
                } else absValue = missing + ' (no direction readings)';
                row(dl, 'Absolute one-way delay (clock-corrected)', absValue, 'stamp-absolute');
            }
            placeTip(screen.x, a.clientY);
        };
        doc.addEventListener('pointermove', (event) => {
            if (event.pointerType === 'touch') return;
            if (event.target.closest?.('.chart-tip')) return;
            const svg = event.target.closest?.('svg[data-chart-kind]');
            if (!svg) { hide(); return; }
            const g = geomOf(svg);
            const pt = svg.createSVGPoint();
            pt.x = event.clientX;
            pt.y = event.clientY;
            const ctm = svg.getScreenCTM();
            if (!ctm) { hide(); return; }
            const vp = pt.matrixTransform(ctm.inverse());
            if (vp.x < g.left || vp.x > g.right || vp.y < g.top || vp.y > g.bottom) { hide(); return; }
            const idx = Math.min(g.count - 1, Math.max(0, Math.floor((vp.x - g.left) / g.slot)));
            active = { svg, idx, clientY: event.clientY };
            token++;
            render(token);
        });
        doc.documentElement.addEventListener('pointerleave', hide);
        doc.addEventListener('pointercancel', hide, true);
        window.addEventListener('blur', hide);
        doc.addEventListener('visibilitychange', () => { if (doc.hidden) hide(); });
        doc.addEventListener('scroll', (event) => {
            if (event.target?.closest?.('.chart-tip')) return;
            hide();
        }, true);
        addEventListener('resize', hide);
        addEventListener('hashchange', hide);
        addEventListener('popstate', hide);
    })()</script>"##);
}

/// What the one-way delay chart says these readings are, in the chart
/// itself where it cannot be missed. Criterion 5 of ticket 29: an engineer
/// must not read a Forward or Reverse figure as how long a packet takes to
/// get there, because neither is (ADR-0015).
const ONE_WAY_NOTE: &str = "These are relative movements, not absolute one-way latencies: each reading includes the two Probes\u{2019} unknown clock offset, so only change is meaningful. A step in one direction alone is that path changing; equal and opposite steps are the clocks. Negative readings clamp to the lowest bucket. Round-trip time, loss and loss direction are unaffected.";

/// A change in ms with its sign, or an en dash where there is none (no
/// Baseline to measure it from yet). "+0.0" is spelled so, never "-0.0".
fn change(v: Option<f64>) -> String {
    v.map_or("\u{2013}".to_string(), |v| {
        format!("{:+.1} ms", if v.abs() < 0.05 { 0.0 } else { v })
    })
}

/// A fraction such as `clock_error_fraction` as a percentage in prose,
/// without IEEE multiplication artifacts (`0.07 * 100.0` is
/// `7.000000000000001`): up to six decimal places, trailing zeros trimmed.
fn percent(fraction: f64) -> String {
    let mut s = format!("{:.6}", fraction * 100.0);
    while s.ends_with('0') {
        s.pop();
    }
    if s.ends_with('.') {
        s.pop();
    }
    s
}

/// STAMP's one-way delay as **change**: how far each direction's median in
/// each Window is from the median of its own Baseline. The two lines are
/// told apart by their dashes and by the words beside them, not by colour.
/// The change chart is never gated. Ticket 30's clock-corrected absolute
/// figure (or the reason it is withheld) is printed above it in the same
/// figure, separately from the chart, so the two cannot be confused.
/// The reason absolute one-way delay is withheld, in prose (ticket 30).
fn one_way_withheld_prose(reason: crate::pair::OneWayWithheld, thresholds: &Thresholds) -> String {
    match reason {
        crate::pair::OneWayWithheld::ClockSuspect => format!(
            "a Probe\u{2019}s clock offset is over the {} ms threshold in this Window (Clock-suspect)",
            thresholds.clock_suspect_offset_ms
        ),
        crate::pair::OneWayWithheld::ClockOffsetUnknown => {
            "a Probe did not report its clock offset for this Window (its clock may not be synchronised), so the figure cannot be corrected".to_string()
        }
        crate::pair::OneWayWithheld::ClockErrorTooLarge => format!(
            "the remaining clock error ({} ms) is over {}% of the delay being measured, or a corrected delay is not positive or its raw reading sits in the lowest histogram bucket, where negative readings are clamped to zero",
            thresholds.clock_error_ms,
            percent(thresholds.clock_error_fraction)
        ),
    }
}

/// The clock-corrected absolute one-way figure, or why it is withheld, above
/// the delay-change chart. Preserved unchanged in both compact and enlarged
/// views.
fn one_way_meta(out: &mut String, d: &Direction, h: &ProtocolHistory, thresholds: &Thresholds) {
    let (src, dst) = (esc(&d.source), esc(&d.destination));
    let Some(abs) = h.windows.last().and_then(|p| p.one_way_absolute) else {
        return;
    };
    if let Some(reason) = abs.withheld {
        let why = one_way_withheld_prose(reason, thresholds);
        let _ = write!(
            out,
            r#"<p class="one-way-withheld" data-withheld="{}">Absolute one-way delay withheld: {why}. Round-trip time, loss, delay variation and loss direction remain valid and are shown above.</p>"#,
            match reason {
                crate::pair::OneWayWithheld::ClockSuspect => "clock_suspect",
                crate::pair::OneWayWithheld::ClockOffsetUnknown => "clock_offset_unknown",
                crate::pair::OneWayWithheld::ClockErrorTooLarge => "clock_error_too_large",
            }
        );
    } else if let (Some(forward), Some(reverse)) = (abs.forward_ms, abs.reverse_ms) {
        let _ = write!(
            out,
            r#"<p class="one-way-absolute"><b>Clock-corrected absolute one-way delay now</b>: Forward {src} &#x2192; {dst} <span data-reading="one-way-forward">{forward:.1} ms</span>; Reverse {dst} &#x2192; {src} <span data-reading="one-way-reverse">{reverse:.1} ms</span>. Corrected by the two Probes&#x2019; reported clock offsets (combined error about {} ms, under {}% of the delay).</p>"#,
            thresholds.clock_error_ms,
            percent(thresholds.clock_error_fraction),
        );
    }
}

fn one_way_caption(d: &Direction, h: &ProtocolHistory) -> String {
    let now = h.windows.last().and_then(|p| p.one_way);
    let (src, dst) = (esc(&d.source), esc(&d.destination));
    format!(
        r#"<b>Delay change against each direction&#x2019;s own Baseline</b>: Forward {src} &#x2192; {dst} (solid) {} now; Reverse {dst} &#x2192; {src} (dashed) {} now"#,
        change(now.and_then(|o| o.forward_change_ms)),
        change(now.and_then(|o| o.reverse_change_ms)),
    )
}

/// One STAMP delay-change SVG in compact or enlarged geometry.
fn one_way_svg(
    out: &mut String,
    v: &PairView,
    d: &Direction,
    h: &ProtocolHistory,
    geom: &ChartGeom,
    variant: &str,
    id: &str,
    direction_key: &str,
    placeholder: bool,
) {
    let (src, dst) = (esc(&d.source), esc(&d.destination));
    let aria = format!(
        "Change in the Forward and Reverse delay of {} to {} against each one\u{2019}s own Baseline, last {}",
        d.source,
        d.destination,
        history_words(v)
    );
    let plot_w = geom.plot_w();
    let plot_h = geom.plot_h();
    let plot_right = geom.plot_right();
    let plot_bottom = geom.plot_bottom();
    let n = h.windows.len().max(1) as f64;
    let slot = plot_w / n;
    let x_slot = |i: usize| geom.pad_l + (i as f64 + 0.5) * slot;
    let max_abs = h
        .windows
        .iter()
        .filter_map(|p| p.one_way)
        .flat_map(|o| [o.forward_change_ms, o.reverse_change_ms])
        .flatten()
        .fold(0.0_f64, |a, c| a.max(c.abs()));
    let compact_reach = max_abs.max(1.0) * 1.1;
    let axis = pair_graph::nice_symmetric_axis(if max_abs > 0.0 { max_abs * 1.02 } else { 0.0 }, 6);
    let reach = if geom.compact {
        compact_reach
    } else {
        axis.max_ms
    };
    let y = |ms: f64| geom.pad_t + (0.5 - ms / (2.0 * reach)) * plot_h;
    let to_end = v.history.to + WINDOW_SECS;
    let placeholder_attrs = if placeholder {
        let bits: String = h
            .windows
            .iter()
            .map(|p| if p.stale { '0' } else { '1' })
            .collect();
        format!(r#" data-placeholder="true" data-received-windows="{bits}""#)
    } else {
        String::new()
    };
    let _ = write!(
        out,
        r#"<svg viewBox="0 0 {w} {h}" role="img" aria-label="{aria}" class="chart-svg" data-variant="{variant}" data-chart-id="{id}" data-chart-kind="delay-change" data-protocol="stamp" data-direction="{direction_key}" data-source="{src}" data-destination="{dst}" data-from="{from}" data-to="{to_end}" data-windows="{windows}" data-window-secs="{WINDOW_SECS}" data-plot-left="{pl}" data-plot-right="{pr}" data-plot-top="{pt}" data-plot-bottom="{pb}" data-plot-width="{pw}" data-plot-height="{ph}" data-axis-max="{reach}" data-y-reach="{reach}"{placeholder_attrs}>"#,
        w = geom.w,
        h = geom.h,
        aria = esc(&aria),
        from = v.history.from,
        windows = v.history.windows,
        pl = geom.pad_l,
        pr = plot_right,
        pt = geom.pad_t,
        pb = plot_bottom,
        pw = plot_w,
        ph = plot_h,
    );
    let pat = stale_pattern(out, id, variant);
    if geom.compact {
        let legacy_max = max_abs.max(1.0);
        for (ms, label) in [(legacy_max, "+"), (0.0, ""), (-legacy_max, "\u{2212}")] {
            let yy = y(ms);
            let _ = write!(
                out,
                r#"<line class="grid{}" x1="{:.1}" x2="{plot_right:.1}" y1="{yy:.1}" y2="{yy:.1}"/><text class="y" x="{:.1}" y="{:.1}" text-anchor="end">{label}{:.0}</text>"#,
                if ms == 0.0 { " zero" } else { "" },
                geom.pad_l,
                geom.pad_l - 4.0,
                yy + 4.0,
                ms.abs()
            );
        }
        time_labels(out, v);
    } else {
        for tick in &axis.ticks {
            let yy = y(*tick);
            let zero = tick.abs() < axis.step_ms * 1e-9;
            let _ = write!(
                out,
                r#"<line class="grid{}" x1="{:.1}" x2="{plot_right:.1}" y1="{yy:.1}" y2="{yy:.1}"/><text class="y" x="{:.1}" y="{:.1}" text-anchor="end">{}</text>"#,
                if zero { " zero" } else { "" },
                geom.pad_l,
                geom.pad_l - 6.0,
                yy + 4.0,
                pair_graph::format_signed_tick(*tick, axis.step_ms),
            );
        }
        large_time_ticks(out, v, geom);
    }
    stale_runs(out, h, geom, slot, &pat);
    let prec = if geom.compact { 1 } else { 2 };
    for (class, pick) in [
        (
            "one-way-forward",
            (|o: crate::pair::OneWayChange| o.forward_change_ms)
                as fn(crate::pair::OneWayChange) -> Option<f64>,
        ),
        ("one-way-reverse", |o| o.reverse_change_ms),
    ] {
        let mut path = String::new();
        let mut pen = false;
        for (i, p) in h.windows.iter().enumerate() {
            match p.one_way.and_then(pick) {
                Some(c) => {
                    let xi = x_slot(i);
                    let yi = y(c);
                    if pen {
                        let _ = write!(path, "L{xi:.prec$} {yi:.prec$}");
                    } else {
                        let _ = write!(path, "M{xi:.prec$} {yi:.prec$}");
                    }
                    pen = true;
                }
                None => pen = false,
            }
        }
        if !path.is_empty() {
            let _ = write!(out, r#"<path class="{class}" d="{path}"/>"#);
        }
    }
    out.push_str("</svg>");
}

/// STAMP's one-way delay as **change**: how far each direction's median in
/// each Window is from the median of its own Baseline. The two lines are
/// told apart by their dashes and by the words beside them, not by colour.
/// The change chart is never gated. Ticket 30's clock-corrected absolute
/// figure (or the reason it is withheld) is printed above it in the same
/// figure, separately from the chart, so the two cannot be confused.
fn one_way_chart(
    out: &mut String,
    v: &PairView,
    d: &Direction,
    h: &ProtocolHistory,
    key: &str,
    ctx: PanelCtx,
    render_empty: bool,
    placeholder: bool,
) {
    if !render_empty && h.windows.iter().all(|p| p.one_way.is_none()) {
        return;
    }
    let id = format!("{key}-stamp-delay");
    let label = format!(
        "STAMP delay change graph of {} to {}",
        d.source, d.destination
    );
    let zoom = format!(
        r##"<a class="chart-zoom" href="#graph-{id}" aria-label="Enlarge {}" title="Enlarge graph"><span aria-hidden="true">&#x1F50D;</span></a>"##,
        esc(&label),
    );
    let caption = one_way_caption(d, h);
    let _ = write!(
        out,
        r#"<figure class="one-way" id="chart-{id}" data-protocol="stamp" data-chart-id="{id}" data-chart-kind="delay-change">{zoom}<figcaption>{caption}</figcaption>"#,
    );
    one_way_meta(out, d, h, ctx.thresholds);
    one_way_svg(out, v, d, h, &COMPACT, "compact", &id, key, placeholder);
    let _ = write!(
        out,
        r#"<p class="one-way-note">{}</p></figure>"#,
        ONE_WAY_NOTE
    );

    let mut body = String::new();
    let _ = write!(
        body,
        r#"<div class="chart-large" data-chart-id="{id}" data-protocol="stamp" data-chart-kind="delay-change"><p class="graph-caption">{caption}</p>"#,
    );
    one_way_meta(&mut body, d, h, ctx.thresholds);
    one_way_svg(&mut body, v, d, h, &LARGE, "large", &id, key, placeholder);
    body.push_str(r#"<p class="chart-legend" data-legend="unit"><span class="key" data-axis-unit="ms">Y axis in ms</span></p>"#);
    let _ = write!(
        body,
        r#"<p class="one-way-note">{}</p></div>"#,
        ONE_WAY_NOTE
    );
    graph_viewer(out, v, &id, &label, ctx, &body);
}

/// A lost-Ping cause in words (never colour alone).
fn cause_words(c: &str) -> &'static str {
    match c {
        "timeout" => "timeout (no answer)",
        "refused" => "refused (peer host reset it)",
        "unreachable" => "unreachable (ICMP from the path)",
        "local" => "local (this Probe could not send)",
        _ => "unknown",
    }
}

/// Which direction a lost STAMP Ping went missing in, in words.
/// `unknown` stays "unknown": the Pair page must never show a direction
/// that was not told (ADR-0013).
fn direction_words(d: &str) -> &'static str {
    match d {
        "forward" => "Forward",
        "reverse" => "Reverse",
        _ => "unknown",
    }
}

fn lost_table(out: &mut String, lost: &LostPings, history: &str) {
    if lost.total == 0 {
        let _ = write!(
            out,
            r#"<p class="sample lost-none">No lost Pings in the last {history}.</p>"#,
        );
        return;
    }
    let summary: Vec<String> = lost
        .summary
        .iter()
        .map(|l| {
            let what = if l.protocol == Protocol::Icmp {
                "echo ids"
            } else {
                "source ports"
            };
            let mut line = format!(
                "{} {} over {} {what}",
                proto_label(l.protocol),
                l.lost,
                l.ports
            );
            // Which way they went missing, for the one protocol that can
            // tell. Unknown is listed as itself: it is an answer, and the
            // engineer reading this must not take it for a direction.
            if let Some(d) = l.directions {
                for (n, name) in [
                    (d.forward, "Forward"),
                    (d.reverse, "Reverse"),
                    (d.unknown, "unknown"),
                ] {
                    if n > 0 {
                        let _ = write!(line, ", {n} {name}");
                    }
                }
            }
            line
        })
        .collect();
    let shown = lost.recent.len() as u64;
    let _ = write!(
        out,
        r#"<p class="cap">Recent lost Pings: {}{} (all {}: {})</p><table class="lost"><thead><tr><th scope="col">Sent (UTC)</th><th scope="col">Protocol</th><th scope="col">Source port</th><th scope="col">Cause</th><th scope="col">Direction</th></tr></thead><tbody>"#,
        lost.total,
        if shown < lost.total {
            format!(", newest {shown} shown")
        } else {
            String::new()
        },
        lost.total,
        summary.join("; ")
    );
    for l in &lost.recent {
        let port = match (l.src_port, l.protocol) {
            (Some(p), Protocol::Icmp) => format!("{p} (echo id)"),
            (Some(p), _) => p.to_string(),
            (None, _) => "unknown".to_string(),
        };
        let _ = write!(
            out,
            r#"<tr><td>{}</td><td>{}</td><td class="port">{port}</td><td class="cause">{}</td><td class="direction">{}</td></tr>"#,
            format_ms(l.at_ms),
            proto_label(l.protocol),
            l.cause.as_deref().map_or("unknown", cause_words),
            // No direction at all is an en dash, not the word "unknown":
            // a TCP, ICMP or Payload Ping cannot be asked which way it
            // went missing, and only STAMP can answer "unknown".
            l.direction.as_deref().map_or("\u{2013}", direction_words),
        );
    }
    out.push_str("</tbody></table>");
}
