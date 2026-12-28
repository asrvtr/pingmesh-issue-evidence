//! The Probe list: `GET /probes` (HTML) and `GET /api/probes` (JSON, the
//! [`ProbeList`] model). Every Probe with its Metro, addresses, plan, last
//! successful pull and cursor lag, then the last fleet round's notes.

use std::fmt::Write;

use axum::extract::State;
use axum::response::{Html, IntoResponse, Response};

use crate::Controller;
use crate::fleet::{NoteKind, ProbeList};
use crate::html::{CSS, LOGO_URL, esc, format_utc, switch, version_banner};
use crate::read_error;

/// A cursor lag above this many seconds is flagged "behind": more than
/// three Windows past the arrival of the newest one.
const BEHIND_SECS: i64 = 4 * 60;

/// The view switch in every page header.
pub(crate) fn view_switch(out: &mut String, current: &str) {
    view_switch_for(out, current, "");
}

/// [`view_switch`] whose Matrix and Map links carry `query` (the Mesh,
/// protocol and Window of the page being shown, `family=..&protocol=..`).
pub(crate) fn view_switch_for(out: &mut String, current: &str, query: &str) {
    let with = |path: &str| {
        if query.is_empty() {
            path.to_string()
        } else {
            format!("{path}?{query}")
        }
    };
    let views = [
        ("Matrix", with("/"), "matrix"),
        ("Map", with(crate::map_html::MAP_PATH), "map"),
        ("Triage", with(crate::problems_html::TRIAGE_PATH), "triage"),
        ("Probes", "/probes".to_string(), "probes"),
    ]
    .map(|(text, href, id)| (text, href, id == current));
    switch(out, "View", &views);
}

pub(crate) async fn probes_json(State(c): State<Controller>) -> Response {
    match c.probe_list().await {
        Ok(list) => axum::Json(list).into_response(),
        Err(e) => read_error::json(&e),
    }
}

pub(crate) async fn probes_html(State(c): State<Controller>) -> Response {
    match c.probe_list().await {
        Ok(list) => Html(render(
            &list,
            c.config().web.logo_path.is_some(),
            c.primary_role().is_some(),
        ))
        .into_response(),
        Err(e) => read_error::html(&e),
    }
}

fn ago(secs: i64) -> String {
    match secs {
        s if s < 120 => format!("{s} s"),
        s if s < 7200 => format!("{} min", s / 60),
        s => format!("{} h", s / 3600),
    }
}

fn note_look(kind: NoteKind) -> (&'static str, &'static str, &'static str) {
    match kind {
        NoteKind::Created => ("created", "+", "Created"),
        NoteKind::Skipped => ("skipped", "!", "Skipped"),
        NoteKind::Extra => ("extra", "?", "Extra Probe"),
        NoteKind::InstallFailed => ("install_failed", "\u{2715}", "Install failed"),
        NoteKind::PushFailed => ("push_failed", "\u{2715}", "Push failed"),
        NoteKind::CloudError => ("cloud_error", "\u{2715}", "Cloud error"),
        NoteKind::Rebuilt => ("rebuilt", "\u{21bb}", "Rebuilt"),
        NoteKind::FirewallFailed => ("firewall_failed", "\u{2715}", "Firewall failed"),
        NoteKind::FirewallNotPushed => ("firewall_not_pushed", "!", "Firewall not pushed"),
        NoteKind::InventoryError => ("inventory_error", "\u{2715}", "Inventory error"),
    }
}

/// The full page. `can_silence`: this Controller is the Primary, so the
/// Silence controls are shown (see [`crate::silence_html`]).
pub(crate) fn render(list: &ProbeList, has_logo: bool, can_silence: bool) -> String {
    let mut out = String::new();
    let _ = write!(
        out,
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Pingmesh: Probes</title>
<style>{CSS}</style></head><body>
<header class="top"><div class="brand">"#
    );
    if has_logo {
        let _ = write!(out, r#"<img src="{LOGO_URL}" alt="VULTR">"#);
    } else {
        out.push_str(r#"<span class="wm">VULTR</span>"#);
    }
    out.push_str(r#"<span class="prod">Pingmesh</span></div><div class="controls">"#);
    view_switch(&mut out, "probes");
    let _ = write!(
        out,
        r#"</div></header>
<main><h1 class="page">Probes</h1>
<p class="window">As of <time datetime="{}">{}</time>, {} Probes</p>
<div class="scroll"><table class="ptab" id="probes">
<thead><tr><th scope="col">Metro</th><th scope="col">Name</th><th scope="col">Continent</th><th scope="col">IPv4</th><th scope="col">IPv6</th><th scope="col">Plan</th><th scope="col">Instance</th><th scope="col">Last pull</th><th scope="col">Cursor lag</th><th scope="col">Rebuilds</th><th scope="col">Alerts</th></tr></thead><tbody>"#,
        list.now,
        format_utc(list.now),
        list.probes.len(),
    );
    let dash = r#"<span aria-label="none">&#8211;</span>"#;
    let opt = |v: Option<String>| v.map(|s| esc(&s)).unwrap_or_else(|| dash.to_string());
    for p in &list.probes {
        let _ = write!(
            out,
            r#"<tr data-metro="{m}" data-source="{src}"><th scope="row" data-col="metro">{m}</th><td data-col="name">{name}</td><td data-col="continent">{cont}</td><td data-col="ipv4">{v4}</td><td data-col="ipv6">{v6}</td><td data-col="plan">{plan}</td><td data-col="instance">{inst}</td>"#,
            m = esc(&p.metro),
            src = p.source,
            name = opt(p.name.clone()),
            cont = opt(p.continent.clone()),
            v4 = opt(p
                .ipv4
                .map(|a| a.to_string())
                .or_else(|| Some(p.address.clone()))),
            v6 = opt(p.ipv6.map(|a| a.to_string())),
            plan = opt(p.plan.clone()),
            inst = opt(p.instance_id.clone()),
        );
        match p.last_pull {
            Some(t) => {
                let _ = write!(
                    out,
                    r#"<td data-col="last_pull" data-value="{t}"><time datetime="{t}">{}</time> ({} ago)</td>"#,
                    format_utc(t),
                    ago(list.now - t)
                );
            }
            None => out.push_str(
                r#"<td data-col="last_pull" data-value=""><span class="ico" aria-hidden="true">?</span>never</td>"#,
            ),
        }
        match p.cursor_lag_secs {
            Some(lag) if lag > BEHIND_SECS => {
                let _ = write!(
                    out,
                    r#"<td data-col="cursor_lag" data-value="{lag}" class="behind"><span class="ico" aria-hidden="true">!</span>{} behind</td>"#,
                    ago(lag)
                );
            }
            Some(lag) => {
                let _ = write!(
                    out,
                    r#"<td data-col="cursor_lag" data-value="{lag}">{}</td>"#,
                    ago(lag)
                );
            }
            None => out.push_str(r#"<td data-col="cursor_lag" data-value="">no Window yet</td>"#),
        }
        out.push_str(r#"<td data-col="rebuilds">"#);
        if p.rebuilds.is_empty() {
            out.push_str(dash);
        }
        for (i, r) in p.rebuilds.iter().enumerate() {
            if i > 0 {
                out.push_str("<br>");
            }
            let _ = write!(
                out,
                r#"<span class="rebuild" data-at="{t}"><span class="ico" aria-hidden="true">&#8635;</span>Rebuilt <time datetime="{t}">{}</time>{}</span>"#,
                format_utc(r.at),
                if r.observed { " (noticed)" } else { "" },
                t = r.at,
            );
        }
        out.push_str("</td>");
        match (p.silenced_until, &p.silence_reason) {
            (Some(until), reason) => {
                let _ = write!(
                    out,
                    r#"<td data-col="alerts" data-silenced="true"><span class="ico" aria-hidden="true">&#9208;</span>Silenced until <time datetime="{until}">{}</time> ({})</td>"#,
                    format_utc(until),
                    esc(reason.as_deref().unwrap_or("no reason given")),
                );
            }
            _ => {
                let _ = write!(
                    out,
                    r#"<td data-col="alerts" data-silenced="false">{dash}</td>"#
                );
            }
        }
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table></div>");
    out.push_str(r#"<h2 class="page" id="alerts">Alerts</h2>"#);
    render_threshold(&mut out, list, can_silence);
    if list.webhooks.is_empty() {
        out.push_str(r#"<p class="window" id="webhooks">No alert webhooks are configured.</p>"#);
    } else {
        out.push_str(r#"<ul class="notes" id="webhooks">"#);
        for w in &list.webhooks {
            if w.failing {
                let _ = write!(
                    out,
                    r#"<li class="note webhook_failing" data-webhook="{n}" data-failing="true"><span class="ico" aria-hidden="true">&#10005;</span><strong>Webhook {n} is failing</strong>: {err}, {q} queued/held, since <time datetime="{s}">{since}</time></li>"#,
                    n = esc(&w.name),
                    err = esc(&read_error::safe_webhook_error(w.last_error.as_deref())),
                    q = w.queued,
                    s = w.failing_since.unwrap_or(0),
                    since = format_utc(w.failing_since.unwrap_or(0)),
                );
            } else {
                let _ = write!(
                    out,
                    r#"<li class="note" data-webhook="{n}" data-failing="false"><span class="ico" aria-hidden="true">&#10003;</span>Webhook {n} is working, {q} queued/held</li>"#,
                    n = esc(&w.name),
                    q = w.queued,
                );
            }
        }
        out.push_str("</ul>");
    }
    render_silences(&mut out, list, can_silence);
    out.push_str(r#"<h2 class="page">Last fleet round</h2>"#);
    if list.report.is_empty() {
        out.push_str(r#"<p class="window" id="report">Nothing to report.</p>"#);
    } else {
        out.push_str(r#"<ul class="notes" id="report">"#);
        for n in &list.report {
            let (class, icon, label) = note_look(n.kind);
            let _ = write!(
                out,
                r#"<li class="note {class}" data-metro="{m}" data-kind="{class}"><span class="ico" aria-hidden="true">{icon}</span><strong>{label}</strong> {m}: {msg}</li>"#,
                m = esc(&n.metro),
                msg = esc(&n.message),
            );
        }
        out.push_str("</ul>");
    }
    out.push_str("</main>");
    out.push_str(&version_banner());
    out.push_str("</body></html>\n");
    out
}

/// The global webhook delivery threshold. Primary only can edit it; a
/// Secondary shows the value it has stored and why it cannot change it.
fn render_threshold(out: &mut String, list: &ProbeList, can_silence: bool) {
    let n = list.min_firing_alerts_per_metro;
    let max_paths = list.probes.len().saturating_sub(1) as u32;
    let warning = if n > 1 && max_paths > 0 && n > max_paths {
        format!(
            r#"<p class="notice" id="threshold-small-mesh">This Mesh has only {max_paths} peer path(s) per Metro, fewer than N = {n}: no Metro incident can open. Lower the threshold to 1 for individual alerts or to at most {max_paths}.</p>"#
        )
    } else {
        String::new()
    };
    let _ = write!(
        out,
        r#"<div class="silence-probe threshold" id="alert-threshold" data-min-firing-alerts-per-metro="{n}"><h3>Webhook delivery threshold</h3><p class="sample">When N = <strong>{n}</strong> is 1, every Alert delivers individually as before. When N is greater than 1, deliver one Metro incident once at least that many distinct impaired paths at one Metro are red or unreachable (a path is an unordered Metro pair, counted once across IPv4, IPv6 and both directions; yellow never counts). Individual Alerts stay open and visible in the UI and API as the audit trail, but their own notifications are held while N &gt; 1. Lost-Probe Alerts (a single lost Probe too), widespread and fleet-collapse Alerts bypass N. Silences take precedence; an open incident that worsens from red to unreachable sends one escalation.</p>{warning}"#
    );
    if can_silence {
        let _ = write!(
            out,
            r#"<form method="post" action="/alerts/threshold" class="silence-form"><label>Minimum impaired paths per Metro <input name="min_firing_alerts_per_metro" type="number" min="1" step="1" value="{n}" required autocomplete="off"></label><button type="submit">Save threshold</button></form>"#
        );
    } else {
        out.push_str(
            r#"<p class="sample" id="threshold-unavailable">The threshold is set on the Primary Controller only (ADR-0003). This Secondary shows the current value but cannot change it.</p>"#,
        );
    }
    out.push_str("</div>");
}

/// The Silences section: active Silences, then (on the Primary) a per-Probe
/// 24-hour manual Silence form, or the lift form when a manual Silence is
/// already in force, and a clear control only for a finished or stale-lease
/// stored automatic operation Silence (a live fresh lease shows its state and
/// age without one-click clear). On a Secondary no control is rendered, only why.
fn render_silences(out: &mut String, list: &ProbeList, can_silence: bool) {
    out.push_str(
        r#"<h2 class="page" id="silences">Silences</h2>
<p class="sample">A Silence holds back a Probe's Alert notifications; the Probe still shows its state in every view and fresh-loss MTR triggers still run. Automatic Silences (rebuild, upgrade) end after operation success plus two complete post-finish Windows, or at their cap (300 s after an upgrade finishes; one hour for a Rebuild), never waiting for Pair health; a failed operation ends at once. A manual Silence from this page lasts 24 hours; lifting it does not cancel an automatic Silence. On the Primary, a stale automatic operation Silence can be cleared individually without touching a manual or another automatic Silence.</p>"#,
    );
    if !list.silences.is_empty() {
        out.push_str(r#"<ul class="notes" id="silence-list">"#);
        for s in &list.silences {
            let _ = write!(
                out,
                r#"<li class="note silenced" data-metro="{m}" data-source="{src}" data-id="{id}"><span class="ico" aria-hidden="true">&#9208;</span><strong>{m}</strong> silenced from <time datetime="{f}">{from}</time> until <time datetime="{u}">{until}</time> ({src}): {why}</li>"#,
                m = esc(&s.metro),
                src = esc(&s.source),
                id = esc(&s.id),
                f = s.from,
                from = format_utc(s.from),
                u = s.until,
                until = format_utc(s.until),
                why = esc(&s.reason),
            );
        }
        out.push_str("</ul>");
    }
    if !can_silence {
        out.push_str(
            r#"<p class="sample" id="silence-unavailable">Silences are set and lifted on the Primary Controller only (ADR-0003). This Controller is a Secondary, so it shows Silence state but cannot change it.</p>"#,
        );
        return;
    }
    out.push_str(
        r#"<div class="silence-controls" id="silence-controls"><p class="sample">Silence a Probe for 24 hours from now (a reason is required), or lift a manual Silence early. Alerts resume from the next Window after a lift.</p>"#,
    );
    for p in &list.probes {
        let m = esc(&p.metro);
        let manual = list.silences.iter().find(|s| {
            s.metro == p.metro
                && s.source == "manual"
                && s.from <= list.now
                && s.is_active_at(list.now)
        });
        let automatics: Vec<_> = list
            .silences
            .iter()
            .filter(|s| {
                s.metro == p.metro
                    && s.source != "manual"
                    && s.from <= list.now
                    && s.is_active_at(list.now)
            })
            .collect();
        let _ = write!(
            out,
            r#"<section class="silence-probe" id="silence-{m}" data-metro="{m}" aria-labelledby="silence-{m}-title"><h3 id="silence-{m}-title">{m}</h3>"#,
            m = m,
        );
        for s in &automatics {
            let stored = s.is_stored_operation();
            let last_seen = s.lease_last_seen().unwrap_or(s.from);
            let heartbeat_age = list.now.saturating_sub(last_seen);
            let live = s.has_live_lease_at(list.now);
            let (state, status) = if !stored {
                (
                    "derived",
                    format!(
                        "Rebuild recorded {} ago; waiting for two complete post-rebuild Windows or the one-hour cap.",
                        ago(list.now.saturating_sub(s.from))
                    ),
                )
            } else if let Some(finished) = s.finished_at {
                (
                    "finished",
                    format!(
                        "Operation finished {} ago; waiting for two complete post-finish Windows or the release cap. Clearing ends this stale automatic Silence now.",
                        ago(list.now.saturating_sub(finished))
                    ),
                )
            } else if live {
                (
                    "running",
                    format!(
                        "Operation running; last lease heartbeat {} ago (automatic expiry after {} min without renewal).",
                        ago(heartbeat_age),
                        crate::silence::OPERATION_LEASE_SECS / 60
                    ),
                )
            } else {
                (
                    "stale",
                    format!(
                        "Operation lease stale; last heartbeat {} ago (older than {} min). Clearing ends this stale automatic Silence now.",
                        ago(heartbeat_age),
                        crate::silence::OPERATION_LEASE_SECS / 60
                    ),
                )
            };
            let _ = write!(
                out,
                r#"<p class="sample silence-auto" data-source="{src}" data-id="{id}" data-state="{state}">Also silenced automatically ({src}) until <time datetime="{u}">{until}</time>: {why}. <span class="silence-lease" data-heartbeat="{last_seen}" data-age="{heartbeat_age}">{status}</span> Lifting a manual Silence does not cancel this automatic protection.</p>"#,
                src = esc(&s.source),
                id = esc(&s.id),
                state = state,
                u = s.until,
                until = format_utc(s.until),
                why = esc(&s.reason),
                last_seen = last_seen,
                heartbeat_age = heartbeat_age,
                status = esc(&status),
            );
            if stored && (s.finished_at.is_some() || !live) {
                let _ = write!(
                    out,
                    r#"<form method="post" action="/silence/clear" class="silence-form" data-state="{state}"><input type="hidden" name="metro" value="{m}"><input type="hidden" name="id" value="{id}"><button type="submit" aria-label="Clear stale {src} Silence for {m}">Clear stale {src} Silence</button><span class="sample">Clears only this stale automatic Silence; manual, live and other automatic Silences stay.</span></form>"#,
                    m = m,
                    id = esc(&s.id),
                    src = esc(&s.source),
                    state = state,
                );
            }
        }
        if let Some(s) = manual {
            let _ = write!(
                out,
                r#"<p class="sample" data-silenced="true">Manual Silence until <time datetime="{u}">{until}</time>: {why}</p>
<form method="post" action="/silence/lift" class="silence-form"><input type="hidden" name="metro" value="{m}"><button type="submit" aria-label="Lift Silence for {m}">Lift Silence</button><span class="sample">Alerts resume from the next Window.</span></form>"#,
                u = s.until,
                until = format_utc(s.until),
                why = esc(&s.reason),
                m = m,
            );
        } else {
            let _ = write!(
                out,
                r#"<form method="post" action="/silence" class="silence-form"><input type="hidden" name="metro" value="{m}"><label>Reason <input name="reason" type="text" required pattern=".*\S.*" title="Enter a non-blank reason" maxlength="{max}" autocomplete="off" placeholder="planned work"></label><button type="submit" aria-label="Silence {m} for 24 hours">Silence 24 h</button></form>"#,
                m = m,
                max = crate::silence::MAX_REASON_CHARS,
            );
        }
        out.push_str("</section>");
    }
    out.push_str("</div>");
}
