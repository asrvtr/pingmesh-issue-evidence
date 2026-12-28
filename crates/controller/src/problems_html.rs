//! The Triage page and its routes: `GET /triage` (HTML) and
//! `GET /api/problems` (the [`Problems`] model as JSON).
//!
//! Query: `family`, `protocol`, `window` / `at` as for the Matrix.

use std::fmt::Write;

use axum::Router;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use pingmesh_export::{Family, Protocol, WINDOW_SECS};
use serde::Deserialize;

use crate::Controller;
use crate::config::Thresholds;
use crate::episodes::Range;
use crate::html::{Look, esc, format_utc, host_suspect_flag, look, switch, version_banner};
use crate::map::Tone;
use crate::matrix::CellState;
use crate::navigation::{self, Nav};
use crate::page;
use crate::pair::{pair_url, url_part};
use crate::problems::{Cause, Flow, Problem, ProblemKind, ProblemPair, Problems};
use crate::read_error;
use crate::state::Level;
use crate::timing;

/// Where the Triage view is served.
pub(crate) const TRIAGE_PATH: &str = "/triage";

pub(crate) fn routes() -> Router<Controller> {
    Router::new()
        .route(TRIAGE_PATH, get(triage_html))
        .route("/api/problems", get(problems_json))
}

#[derive(Deserialize, Debug, Clone)]
pub(crate) struct ProblemsQuery {
    pub(crate) family: Option<Family>,
    #[serde(default, deserialize_with = "crate::known_protocol::option")]
    pub(crate) protocol: Option<Protocol>,
    pub(crate) window: Option<String>,
    pub(crate) at: Option<String>,
    /// `now` (or absent) for the Problems of the shown Window, `24h` for
    /// the day's Episodes (see [`crate::episodes`]).
    pub(crate) range: Option<String>,
    /// Presentation disclosure on the 24h HTML page only: absent/empty or
    /// `all` to list the compact omitted ongoing Probe summaries. Never part
    /// of the Episodes read or `ReadKey`.
    #[serde(default)]
    pub(crate) ongoing: Option<String>,
}

/// Parses the day page's `ongoing` disclosure flag; absent/empty and `all`
/// are valid, anything else is refused.
fn show_all_ongoing(value: Option<&str>) -> Result<bool, String> {
    match value.map(str::trim) {
        None | Some("") => Ok(false),
        Some("all") => Ok(true),
        Some(other) => Err(format!("ongoing must be all, not {other:?}")),
    }
}

fn reject_ongoing(value: Option<&str>, where_: &str) -> Result<(), Response> {
    if value.map(str::trim).is_some_and(|v| !v.is_empty()) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("ongoing is only accepted on the 24h Triage page, not {where_}"),
        )
            .into_response());
    }
    Ok(())
}

enum BuildError {
    BadRequest(String),
    Internal(anyhow::Error),
}

async fn build(
    c: &Controller,
    q: &ProblemsQuery,
) -> Result<(Problems, navigation::Shown), BuildError> {
    let shown = c
        .shown_window(q.window.as_deref(), q.at.as_deref())
        .map_err(BuildError::BadRequest)?;
    let problems = c
        .problems_at(
            q.family.unwrap_or(Family::Ipv4),
            q.protocol.unwrap_or(Protocol::Tcp),
            shown.window_start,
        )
        .await
        .map_err(BuildError::Internal)?;
    crate::query::check_current_deadline()
        .map_err(|e| BuildError::Internal(anyhow::Error::new(e)))?;
    tokio::task::yield_now().await;
    Ok((problems, shown))
}

async fn problems_json(State(c): State<Controller>, Query(q): Query<ProblemsQuery>) -> Response {
    if let Err(r) = reject_ongoing(q.ongoing.as_deref(), "on /api/problems") {
        return r;
    }
    // The Now range's model: the day has its own route.
    match Range::parse(q.range.as_deref()) {
        Ok(Range::Now) => {}
        Ok(Range::Day) => {
            return (
                StatusCode::BAD_REQUEST,
                "the 24h range is served by /api/episodes",
            )
                .into_response();
        }
        Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
    }
    match build(&c, &q).await {
        Ok((problems, _)) => timing::time_section(timing::Section::Serialize, || {
            axum::Json(problems).into_response()
        }),
        Err(BuildError::BadRequest(e)) => (StatusCode::BAD_REQUEST, e).into_response(),
        Err(BuildError::Internal(e)) => read_error::json(&e),
    }
}

async fn triage_html(State(c): State<Controller>, Query(q): Query<ProblemsQuery>) -> Response {
    let range = match Range::parse(q.range.as_deref()) {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
    };
    if range == Range::Day {
        let show_all = match show_all_ongoing(q.ongoing.as_deref()) {
            Ok(show_all) => show_all,
            Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
        };
        return crate::episodes_html::triage_day(&c, &q, show_all).await;
    }
    if let Err(r) = reject_ongoing(q.ongoing.as_deref(), "on the Now Triage page") {
        return r;
    }
    match build(&c, &q).await {
        Ok((problems, shown)) => {
            let page = timing::time_section(timing::Section::Render, || {
                render(
                    &problems,
                    c.config().web.logo_path.is_some(),
                    &c.config().thresholds,
                    &c.nav(shown),
                )
            });
            Html(page).into_response()
        }
        Err(BuildError::BadRequest(e)) => (StatusCode::BAD_REQUEST, e).into_response(),
        Err(BuildError::Internal(e)) => read_error::html(&e),
    }
}

// ------------------------------------------------------------ small helpers

pub(crate) fn family_name(f: Family) -> &'static str {
    match f {
        Family::Ipv4 => "ipv4",
        Family::Ipv6 => "ipv6",
    }
}

pub(crate) fn protocol_name(p: Protocol) -> &'static str {
    p.as_str()
}

pub(crate) fn family_text(f: Family) -> &'static str {
    match f {
        Family::Ipv4 => "IPv4",
        Family::Ipv6 => "IPv6",
    }
}

pub(crate) fn protocol_text(p: Protocol) -> &'static str {
    p.label()
}

/// How a tone is shown: the words, the glyph and the CSS classes.
pub(crate) fn tone_look(t: Option<Tone>) -> Look {
    match t {
        Some(Tone::Healthy) => look(CellState::Healthy, None),
        Some(Tone::Stale) => look(CellState::Stale, None),
        Some(Tone::Yellow) => look(CellState::Degraded, Some(Level::Yellow)),
        Some(Tone::Red) => look(CellState::Degraded, Some(Level::Red)),
        Some(Tone::Unreachable) => look(CellState::Unreachable, None),
        None => look(CellState::NoData, None),
    }
}

pub(crate) fn classes(l: &Look) -> String {
    match l.level {
        Some(level) => format!("{} {level}", l.state),
        None => l.state.to_string(),
    }
}

pub(crate) fn tone_name(t: Option<Tone>) -> &'static str {
    match t {
        Some(Tone::Healthy) => "healthy",
        Some(Tone::Stale) => "stale",
        Some(Tone::Yellow) => "yellow",
        Some(Tone::Red) => "red",
        Some(Tone::Unreachable) => "unreachable",
        None => "none",
    }
}

/// The word for a severity in a Problem's chip.
pub(crate) fn severity_text(t: Tone) -> &'static str {
    match t {
        Tone::Unreachable => "Unreachable",
        Tone::Red => "Red",
        Tone::Yellow => "Yellow",
        Tone::Stale => "Stale",
        Tone::Healthy => "Healthy",
    }
}

fn cause_text(c: Cause) -> &'static str {
    match c {
        Cause::Unreachable => "Unreachable",
        Cause::Loss => "Loss",
        Cause::LatencyDrift => "Latency drift",
        Cause::LossAndLatencyDrift => "Loss and latency drift",
    }
}

fn ms(v: Option<f64>) -> String {
    v.map_or_else(|| "&#8211;".to_string(), |v| format!("{v:.1}"))
}

pub(crate) fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// "for 12 min", or "for more than 60 min" when it fills the timeline.
fn lasted(p: &Problem) -> String {
    if p.lasted_at_least {
        format!("for more than {} min", p.lasted_windows)
    } else if p.lasted_windows == 0 {
        "just changed".to_string()
    } else {
        format!("for {} min", p.lasted_windows)
    }
}

/// The links of one page keep the Mesh, protocol and a past Window.
struct Links {
    family: Family,
    protocol: Protocol,
    keep_window: String,
}

impl Links {
    fn to(&self, family: Family, protocol: Protocol) -> String {
        format!(
            "{TRIAGE_PATH}?family={}&protocol={}{}",
            family_name(family),
            protocol_name(protocol),
            self.keep_window
        )
    }
    fn pair(&self, src: &str, dst: &str) -> String {
        pair_url(src, dst, self.family, self.protocol, &self.keep_window)
    }
    fn map(&self, metro: &str) -> String {
        format!(
            "{}?family={}&protocol={}&metro={}{}",
            crate::map_html::MAP_PATH,
            family_name(self.family),
            protocol_name(self.protocol),
            url_part(metro),
            self.keep_window
        )
    }
    fn matrix(&self) -> String {
        format!(
            "/?family={}&protocol={}{}",
            family_name(self.family),
            protocol_name(self.protocol),
            self.keep_window
        )
    }
}

/// The Range switch: the Now view and the day's Episodes, each keeping the
/// Mesh, the protocol and the Window.
pub(crate) fn range_switch(
    out: &mut String,
    current: Range,
    keep_window: &str,
    family: Family,
    protocol: Protocol,
) {
    let base = format!(
        "{TRIAGE_PATH}?family={}&protocol={}{keep_window}",
        family_name(family),
        protocol_name(protocol),
    );
    let items = [
        ("Now", base.clone(), current == Range::Now),
        ("24h", format!("{base}&range=24h"), current == Range::Day),
    ];
    switch(out, "Range", &items);
}

// ------------------------------------------------------------ the page

/// The full page.
pub(crate) fn render(
    model: &Problems,
    has_logo: bool,
    thresholds: &Thresholds,
    nav: &Nav,
) -> String {
    let links = Links {
        family: model.family,
        protocol: model.protocol,
        keep_window: navigation::keep_window(Some(nav)),
    };
    let mut out = page::open("Pingmesh: Triage", has_logo, nav.refresh_secs);
    crate::probes_page::view_switch_for(
        &mut out,
        "triage",
        &format!(
            "family={}&protocol={}{}",
            family_name(model.family),
            protocol_name(model.protocol),
            links.keep_window
        ),
    );
    let fams = [Family::Ipv4, Family::Ipv6].map(|f| {
        (
            family_text(f),
            links.to(f, model.protocol),
            f == model.family,
        )
    });
    switch(&mut out, "Mesh", &fams);
    let protos = Protocol::KNOWN.map(|p| {
        (
            protocol_text(p),
            links.to(model.family, p),
            p == model.protocol,
        )
    });
    switch(&mut out, "Protocol", &protos);
    range_switch(
        &mut out,
        Range::Now,
        &links.keep_window,
        model.family,
        model.protocol,
    );
    page::close_header(&mut out);

    let _ = write!(
        out,
        r#"<main class="triage"><p class="window">Window <time datetime="{}">{}</time></p>"#,
        model.window_start,
        format_utc(model.window_start),
    );
    navigation::render_at(
        &mut out,
        nav,
        TRIAGE_PATH,
        &[
            ("family", family_name(model.family)),
            ("protocol", protocol_name(model.protocol)),
        ],
        esc,
    );
    out.push_str(r#"<div class="tri-main">"#);
    left(&mut out, model, &links);
    right(&mut out, model, &links, thresholds);
    out.push_str("</div></main>");
    out.push_str(&version_banner());
    out.push_str("</body></html>\n");
    out
}

/// The big count, the Pair counts and the Matrix thumbnail.
fn left(out: &mut String, m: &Problems, links: &Links) {
    let c = &m.pair_counts;
    let _ = write!(
        out,
        r#"<section class="tri-left" aria-label="Summary"><div class="tri-big" id="problem-count" data-count="{n}"><b>{n}</b> {word}</div>
<p class="tri-sub">{bad} of {pairs} Pairs are Degraded or Unreachable in {fam} {proto}.</p>
<ul class="tri-counts" id="pair-counts">"#,
        n = m.count,
        word = if m.count == 1 { "Problem" } else { "Problems" },
        bad = c.bad,
        pairs = c.pairs,
        fam = family_text(m.family),
        proto = protocol_text(m.protocol),
    );
    for (key, label, n, tone) in [
        ("healthy", "Healthy", c.healthy, Tone::Healthy),
        ("yellow", "Degraded (yellow)", c.yellow, Tone::Yellow),
        ("red", "Degraded (red)", c.red, Tone::Red),
        (
            "unreachable",
            "Unreachable",
            c.unreachable,
            Tone::Unreachable,
        ),
        ("stale", "Stale", c.stale, Tone::Stale),
    ] {
        let l = tone_look(Some(tone));
        let _ = write!(
            out,
            r#"<li data-state="{key}" data-count="{n}"><span class="chip {}"><span class="ico" aria-hidden="true">{}</span>{label}</span><b>{n}</b></li>"#,
            classes(&l),
            l.icon
        );
    }
    out.push_str("</ul>");
    thumbnail(out, m, links);
    out.push_str("</section>");
}

fn thumbnail(out: &mut String, m: &Problems, links: &Links) {
    let t = &m.thumbnail;
    let _ = write!(
        out,
        r#"<p class="tri-cap">The whole Matrix at a glance (rows are source Probes) <a href="{}">Open the Matrix</a></p>
<div class="thumb" id="thumbnail" style="--n:{}" role="group" aria-label="Matrix thumbnail: {} Probes, each cell one Pair">"#,
        esc(&links.matrix()),
        t.probes.len(),
        t.probes.len()
    );
    for (i, row) in t.rows.iter().enumerate() {
        for (j, tone) in row.iter().enumerate() {
            let (src, dst) = (&t.probes[i], &t.probes[j]);
            let Some(tone) = tone else {
                out.push_str(r#"<i class="none"></i>"#);
                continue;
            };
            let l = tone_look(Some(*tone));
            let title = format!("{src} to {dst}: {}", l.label);
            // A Pair that is not Healthy links to its page.
            if *tone == Tone::Healthy {
                let _ = write!(
                    out,
                    r#"<i class="{}" data-src="{}" data-dst="{}" data-tone="healthy" title="{}"></i>"#,
                    classes(&l),
                    esc(src),
                    esc(dst),
                    esc(&title)
                );
            } else {
                let _ = write!(
                    out,
                    r#"<a class="{}" href="{}" data-src="{}" data-dst="{}" data-tone="{}" title="{}"><span class="sr">{}</span></a>"#,
                    classes(&l),
                    esc(&links.pair(src, dst)),
                    esc(src),
                    esc(dst),
                    tone_name(Some(*tone)),
                    esc(&title),
                    esc(&title)
                );
            }
        }
    }
    out.push_str("</div>");
}

fn right(out: &mut String, m: &Problems, links: &Links, thresholds: &Thresholds) {
    out.push_str(
        r#"<section class="tri-right" aria-label="Problems"><h2 class="page">What's wrong now</h2>
<p class="how">Problems group the Pairs they affect, worst first. Open one to see its Pairs.</p>"#,
    );
    if m.problems.is_empty() {
        out.push_str(
            r#"<p class="notice ok" id="no-problems"><span class="ico" aria-hidden="true">&#10003;</span>No Problems: every Pair is Healthy.</p>"#,
        );
    }
    for p in &m.problems {
        problem(out, m, p, links, thresholds);
    }
    let _ = write!(
        out,
        r#"<p class="ok-line">{} Healthy.</p></section>"#,
        plural(m.pair_counts.healthy as usize, "Pair is", "Pairs are")
    );
}

/// The title and the line under it, from the Problem's fields.
fn words(p: &Problem, thresholds: &Thresholds) -> (String, String) {
    let probe = p.probe.as_deref().unwrap_or_default();
    match p.kind {
        ProblemKind::Probe => {
            let c = p.counts.unwrap_or(crate::problems::ProbeCounts {
                outbound: 0,
                outbound_bad: 0,
                inbound: 0,
                inbound_bad: 0,
            });
            let flow = match p.flow {
                Some(Flow::Inbound) => "inbound only",
                Some(Flow::Outbound) => "outbound only",
                _ => "inbound and outbound",
            };
            let mut meta = format!(
                "{flow} \u{b7} {} of {} outbound and {} of {} inbound Pairs are bad",
                c.outbound_bad, c.outbound, c.inbound_bad, c.inbound
            );
            if let Some(steal) = p.host_suspect {
                let _ = write!(
                    meta,
                    " \u{b7} CPU steal {steal:.1}% is over {}%: this may be the Probe's host rather than the network",
                    thresholds.host_suspect_steal_pct
                );
            }
            (
                format!("{probe}: {} bad", plural(p.pairs.len(), "Pair", "Pairs")),
                meta,
            )
        }
        ProblemKind::HostSuspect => (
            format!(
                "{probe}: {} bad, Host-suspect",
                plural(p.pairs.len(), "outbound Pair", "outbound Pairs")
            ),
            format!(
                "outbound only \u{b7} CPU steal {:.1}% this Window, so this may be the Probe's host rather than the network",
                p.host_suspect.unwrap_or_default()
            ),
        ),
        ProblemKind::Pair => {
            let (a, b) =
                p.id.strip_prefix("pair:")
                    .and_then(|r| r.split_once('>'))
                    .unwrap_or_default();
            let both = p.one_way == Some(false);
            let cause = p.cause.map_or("", cause_text);
            (
                format!("{a} {} {b}", if both { "\u{2194}" } else { "\u{2192}" }),
                format!(
                    "{cause} \u{b7} {}",
                    if both {
                        "both directions"
                    } else {
                        "one-way, the reverse Pair is not bad"
                    }
                ),
            )
        }
        ProblemKind::Stale => (
            format!("{probe} is Stale"),
            format!(
                "No Window from {probe}: its row ({}) is unknown. This is a Controller-side gap, not evidence of a network fault. Its column still shows what the other Probes measured.",
                plural(p.unknown_pairs as usize, "Pair", "Pairs")
            ),
        ),
    }
}

fn kind_name(k: ProblemKind) -> &'static str {
    match k {
        ProblemKind::Probe => "probe",
        ProblemKind::HostSuspect => "host_suspect",
        ProblemKind::Pair => "pair",
        ProblemKind::Stale => "stale",
    }
}

fn problem(out: &mut String, m: &Problems, p: &Problem, links: &Links, thresholds: &Thresholds) {
    let sev = tone_look(Some(p.severity));
    let (title, meta) = words(p, thresholds);
    let _ = write!(
        out,
        r#"<details class="prob" id="{id}" data-id="{id}" data-kind="{kind}" data-severity="{sevname}" data-pairs="{n}" data-lasted="{lasted}"><summary><span class="chip {cls}"><span class="ico" aria-hidden="true">{icon}</span>{sevtext}</span><h3>{title}"#,
        id = esc(&p.id),
        kind = kind_name(p.kind),
        sevname = tone_name(Some(p.severity)),
        n = p.pairs.len(),
        lasted = p.lasted_windows,
        cls = classes(&sev),
        icon = sev.icon,
        sevtext = severity_text(p.severity),
        title = esc(&title),
    );
    if let Some(steal) = p.host_suspect {
        out.push(' ');
        out.push_str(&host_suspect_flag(
            steal,
            thresholds.host_suspect_steal_pct,
            true,
        ));
    }
    let _ = write!(
        out,
        r#"</h3><span class="since">{}</span><span class="meta">{}</span>"#,
        esc(&lasted(p)),
        esc(&meta)
    );
    strip(out, m, p);
    out.push_str("</summary>");
    if let Some(probe) = &p.probe {
        let _ = write!(
            out,
            r#"<p class="prob-links"><a href="{}">Show {} on the Map</a></p>"#,
            esc(&links.map(probe)),
            esc(probe)
        );
    }
    if p.pairs.is_empty() {
        out.push_str(r#"<p class="how">No Pairs are listed: this Probe's own Pairs are unknown, not bad.</p>"#);
    } else {
        pair_table(out, &p.pairs, &|src, dst| links.pair(src, dst));
    }
    out.push_str("</details>");
}

/// The 60-Window timeline: one cell per Window, with a glyph and a title as
/// well as its colour, and the same in words for a screen reader.
fn strip(out: &mut String, m: &Problems, p: &Problem) {
    out.push_str(
        r#"<ol class="strip" aria-label="Worst state in each of the last 60 Windows, oldest first">"#,
    );
    for (i, t) in p.timeline.iter().enumerate() {
        let l = tone_look(*t);
        let at = m.timeline_start + i as i64 * WINDOW_SECS;
        let glyph = if t.is_some() { l.icon } else { "" };
        let _ = write!(
            out,
            r#"<li class="{}" data-tone="{}" data-at="{at}" title="{}: {}"><span aria-hidden="true">{glyph}</span></li>"#,
            classes(&l),
            tone_name(*t),
            format_utc(at),
            l.label
        );
    }
    out.push_str("</ol>");
    let _ = write!(
        out,
        r#"<span class="strip-ax"><span>{}</span><span>{}</span></span><span class="sr">{}</span>"#,
        format_utc(m.timeline_start),
        format_utc(m.window_start),
        esc(&runs(&p.timeline))
    );
}

/// The timeline in words, newest run first: "Red for the last 12 Windows,
/// then Healthy for 40, ...".
fn runs(timeline: &[Option<Tone>]) -> String {
    let mut runs: Vec<(Option<Tone>, usize)> = Vec::new();
    for t in timeline.iter().rev() {
        match runs.last_mut() {
            Some((last, n)) if last == t => *n += 1,
            _ => runs.push((*t, 1)),
        }
    }
    let parts: Vec<String> = runs
        .iter()
        .enumerate()
        .map(|(i, (t, n))| {
            let label = tone_look(*t).label;
            let windows = plural(*n, "Window", "Windows");
            if i == 0 {
                format!("{label} for the last {windows}")
            } else {
                format!("{label} for {windows}")
            }
        })
        .collect();
    format!("Last 60 Windows: {}.", parts.join(", before that "))
}

/// A Problem's Pairs, or an Episode's: the same table, `href` saying where a
/// Pair's link goes.
pub(crate) fn pair_table(
    out: &mut String,
    pairs: &[ProblemPair],
    href: &dyn Fn(&str, &str) -> String,
) {
    out.push_str(
        r#"<div class="scroll"><table class="ptab pairs"><thead><tr><th scope="col">Pair</th><th scope="col">p50 ms</th><th scope="col">Baseline</th><th scope="col">Drift</th><th scope="col">Loss</th><th scope="col">State</th></tr></thead><tbody>"#,
    );
    for c in pairs {
        let l = look(c.state, c.level);
        let level = c.level.map_or(String::new(), |lv| match lv {
            Level::Red => r#" data-level="red""#.to_string(),
            Level::Yellow => r#" data-level="yellow""#.to_string(),
        });
        let drift = c.drift_ms.map_or_else(
            || "&#8211;".to_string(),
            |d| format!("{}{:.1}", if d >= 0.0 { "+" } else { "&#8722;" }, d.abs()),
        );
        let loss = c
            .loss_pct
            .map_or_else(|| "&#8211;".to_string(), |v| format!("{v:.1}%"));
        let _ = write!(
            out,
            r#"<tr data-src="{src}" data-dst="{dst}" data-state="{state}"{level}><td><a href="{href}">{src} &#8594; {dst}</a></td><td>{p50}</td><td>{base}</td><td>{drift}</td><td>{loss}</td><td><span class="chip {cls}"><span class="ico" aria-hidden="true">{icon}</span>{label}</span></td></tr>"#,
            src = esc(&c.source),
            dst = esc(&c.destination),
            state = l.state,
            href = esc(&href(&c.source, &c.destination)),
            p50 = ms(c.p50_ms),
            base = ms(c.baseline_ms),
            cls = classes(&l),
            icon = l.icon,
            label = l.label,
        );
    }
    out.push_str("</tbody></table></div>");
}
