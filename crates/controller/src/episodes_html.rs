//! The Triage view's day range: `GET /triage?range=24h` (HTML) and
//! `GET /api/episodes` (the [`Episodes`] model as JSON).
//!
//! Query: `family`, `protocol`, `window` / `at` as for the Matrix. The
//! range is the 24 hours ending with the Window shown, so the Window bar
//! moves the day as it moves the Now range's Window.
//!
//! The page lists the same Episodes in the same order as the JSON. As on
//! the Now range there is no script and no external URL, and nothing is
//! said by colour alone: every state carries its word and a glyph, and
//! whether an Episode is still going is written out.

use std::fmt::Write;

use axum::Router;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use pingmesh_export::{Family, Protocol, WINDOW_SECS};

use crate::Controller;
use crate::episodes::{DayRead, Episode, EpisodeKind, Episodes, Range, Slot, SlotState};
use crate::html::{esc, format_utc, switch, version_banner};
use crate::map::Tone;
use crate::navigation::{self, Nav};
use crate::page;
use crate::pair::pair_url;
use crate::problems::Flow;
use crate::problems_html::{
    ProblemsQuery, TRIAGE_PATH, classes, family_name, family_text, pair_table, plural,
    protocol_name, protocol_text, range_switch, severity_text, tone_look, tone_name,
};
use crate::read_error;
use crate::timing;

pub(crate) fn routes() -> Router<Controller> {
    Router::new().route("/api/episodes", get(episodes_json))
}

/// `/api/episodes`: the Triage query, plus how the day is read.
#[derive(serde::Deserialize)]
pub(crate) struct EpisodesQuery {
    family: Option<Family>,
    #[serde(default, deserialize_with = "crate::known_protocol::option")]
    protocol: Option<Protocol>,
    window: Option<String>,
    at: Option<String>,
    range: Option<String>,
    /// `narrowed` (or absent) for the two-pass read, `every-pair` for the
    /// slow one the narrowed read is compared against (see
    /// [`crate::narrowing`]).
    read: Option<String>,
}

enum BuildError {
    BadRequest(String),
    Internal(anyhow::Error),
}

async fn build(
    c: &Controller,
    q: &ProblemsQuery,
    read: DayRead,
) -> Result<(Episodes, navigation::Shown), BuildError> {
    crate::triage_profile::begin_current();
    let shown = c
        .shown_window(q.window.as_deref(), q.at.as_deref())
        .map_err(BuildError::BadRequest)?;
    let episodes = c
        .episodes_over_day(
            q.family.unwrap_or(Family::Ipv4),
            q.protocol.unwrap_or(Protocol::Tcp),
            shown.window_start,
            read,
        )
        .await
        .map_err(BuildError::Internal)?;
    crate::query::check_current_deadline()
        .map_err(|e| BuildError::Internal(anyhow::Error::new(e)))?;
    tokio::task::yield_now().await;
    Ok((episodes, shown))
}

async fn episodes_json(State(c): State<Controller>, Query(q): Query<EpisodesQuery>) -> Response {
    let read = match DayRead::parse(q.read.as_deref()) {
        Ok(read) => read,
        Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
    };
    let q = ProblemsQuery {
        family: q.family,
        protocol: q.protocol,
        window: q.window,
        at: q.at,
        range: q.range,
        ongoing: None,
    };
    match build(&c, &q, read).await {
        Ok((episodes, _)) => timing::time_section(timing::Section::Serialize, || {
            axum::Json(episodes).into_response()
        }),
        Err(BuildError::BadRequest(e)) => (StatusCode::BAD_REQUEST, e).into_response(),
        Err(BuildError::Internal(e)) => read_error::json(&e),
    }
}

/// `GET /triage?range=24h`, dispatched from the Triage route.
pub(crate) async fn triage_day(
    c: &Controller,
    q: &ProblemsQuery,
    show_all_ongoing: bool,
) -> Response {
    match build(c, q, DayRead::default()).await {
        Ok((episodes, shown)) => {
            let page = timing::time_section(timing::Section::Render, || {
                render(
                    &episodes,
                    c.config().web.logo_path.is_some(),
                    &c.nav(shown),
                    show_all_ongoing,
                )
            });
            Html(page).into_response()
        }
        Err(BuildError::BadRequest(e)) => (StatusCode::BAD_REQUEST, e).into_response(),
        Err(BuildError::Internal(e)) => read_error::html(&e),
    }
}

/// "1 min", "42 min", "2 h 15 min".
fn duration(windows: u32) -> String {
    let (h, m) = (windows / 60, windows % 60);
    if h == 0 {
        format!("{m} min")
    } else {
        format!("{h} h {m} min")
    }
}

/// The full page.
pub(crate) fn render(
    model: &Episodes,
    has_logo: bool,
    nav: &Nav,
    show_all_ongoing: bool,
) -> String {
    let keep_window = navigation::keep_window(Some(nav));
    let query = format!(
        "family={}&protocol={}{keep_window}",
        family_name(model.family),
        protocol_name(model.protocol),
    );
    let to = |family: Family, protocol: Protocol| {
        format!(
            "{TRIAGE_PATH}?family={}&protocol={}{keep_window}&range=24h",
            family_name(family),
            protocol_name(protocol),
        )
    };
    // The day range is a historical view: it never auto-refreshes, even
    // when it ends at the current Window. Only the live views reload, so
    // the navigation's status must not promise a refresh either.
    let mut nav = nav.clone();
    nav.refresh_secs = None;
    let mut out = page::open("Pingmesh: Triage, past 24 hours", has_logo, None);
    crate::probes_page::view_switch_for(&mut out, "triage", &query);
    let fams = [Family::Ipv4, Family::Ipv6]
        .map(|f| (family_text(f), to(f, model.protocol), f == model.family));
    switch(&mut out, "Mesh", &fams);
    let protos =
        Protocol::KNOWN.map(|p| (protocol_text(p), to(model.family, p), p == model.protocol));
    switch(&mut out, "Protocol", &protos);
    range_switch(
        &mut out,
        Range::Day,
        &keep_window,
        model.family,
        model.protocol,
    );
    page::close_header(&mut out);

    let _ = write!(
        out,
        r#"<main class="triage day"><p class="window">The 24 hours ending with the Window <time datetime="{}">{}</time>, from <time datetime="{}">{}</time></p>"#,
        model.window_start,
        format_utc(model.window_start),
        model.range_start,
        format_utc(model.range_start),
    );
    navigation::render_at(
        &mut out,
        &nav,
        TRIAGE_PATH,
        &[
            ("family", family_name(model.family)),
            ("protocol", protocol_name(model.protocol)),
            ("range", "24h"),
        ],
        esc,
    );
    let _ = write!(
        out,
        r#"<section class="tri-right" aria-label="Episodes"><h2 class="page">What went wrong in the past 24 hours</h2>
<p class="how">An Episode is a run of Windows in which a Pair was not Healthy, recovered ones included. Worst first: each Window scores its state and the Episode scores the sum, so a short severe Episode can outrank a long mild one.</p>
<p class="how" id="triage-day-key">A Probe Episode starts when its Probe first claimed 30% or more of its Pairs. A Metro alert may start earlier when fewer than 30% of its Pairs are bad, including pooled low-loss paths that can still be yellow on the Matrix.</p>
<p class="how" id="strip-key">Each Episode draws the whole day in slots of {slot} minutes and shows the worst state in each one, so one bad Window is never lost. A filled mark means the Episode held the whole slot; an outlined mark means it held only part of it. A dash is a slot nothing was measured in, which is not the same as Healthy. A dotted-arrow Elsewhere mark is a member Pair's bad Window claimed by another Episode (older or separate history): it does not set this Episode's Start or add claimed Windows, while quiet Windows inside a merged run still count toward this Episode's duration.</p>
<p class="tri-sub" id="episode-count" data-count="{count}" data-listed="{listed}" data-more="{more}"><b>{count}</b> {word} in {fam} {proto}.</p>"#,
        slot = model.slot_windows,
        count = model.count,
        listed = model.listed,
        more = model.more,
        word = if model.count == 1 {
            "Episode"
        } else {
            "Episodes"
        },
        fam = family_text(model.family),
        proto = protocol_text(model.protocol),
    );
    if !model.ongoing_probes.is_empty() {
        out.push_str(
            r#"<section id="ongoing-probes" aria-labelledby="ongoing-probes-heading"><h2 class="page" id="ongoing-probes-heading">Ongoing Probe Episodes</h2>
<p class="how">These ongoing Probe and Host-suspect Episodes are outside the top list (below the <code>triage.episode_limit</code> cutoff), worst first. Ended Probe, ongoing Pair and ongoing Stale Episodes are not listed here.</p>"#,
        );
        for e in &model.ongoing_probes {
            episode(&mut out, e, model);
        }
        if !model.ongoing_probes_more.is_empty() {
            let more = model.ongoing_probes_more.len();
            if show_all_ongoing {
                let _ = write!(
                    out,
                    r#"<section id="ongoing-probes-omitted" aria-labelledby="ongoing-probes-omitted-heading"><h3 id="ongoing-probes-omitted-heading">More hidden ongoing Probe Episodes</h3>
<p class="how">These {} hidden ongoing Probe/Host-suspect Episodes are beyond the {} full cards above; raising <code>triage.episode_limit</code> exposes full cards for them.</p>
<ul class="ongoing-summaries">"#,
                    more,
                    model.ongoing_probes.len(),
                );
                for s in &model.ongoing_probes_more {
                    let id = esc(&s.id);
                    let probe = esc(s.probe.as_deref().unwrap_or_default());
                    let _ = write!(
                        out,
                        r#"<li data-id="{id}" data-kind="{kind}" data-probe="{probe}" data-score="{score}" data-pairs="{pairs}" data-start="{start}" data-worst="{worst}"><b>{id}</b> &#183; {kind}{probe_note} &#183; Started <time datetime="{start}">{start_utc}</time> &#183; Worst <time datetime="{worst}">{worst_utc}</time> &#183; Score {score} &#183; {pairs} Pairs</li>"#,
                        kind = kind_name(s.kind),
                        probe_note = if probe.is_empty() {
                            String::new()
                        } else {
                            format!(" ({probe})")
                        },
                        start = s.start,
                        start_utc = format_utc(s.start),
                        worst = s.worst,
                        worst_utc = format_utc(s.worst),
                        score = s.score,
                        pairs = plural(s.pairs as usize, "Pair", "Pairs"),
                    );
                }
                out.push_str("</ul></section>");
            } else {
                let href = format!(
                    "{TRIAGE_PATH}?range=24h&family={}&protocol={}&window={}&ongoing=all#ongoing-probes-omitted",
                    family_name(model.family),
                    protocol_name(model.protocol),
                    model.window_start,
                );
                let _ = write!(
                    out,
                    r#"<p class="how" id="ongoing-probes-omitted">Showing {} of {} hidden ongoing Probe Episodes; {} more are available through <a href="{}">this link</a>.</p>"#,
                    model.ongoing_probes.len(),
                    model.ongoing_probes_total,
                    more,
                    esc(&href),
                );
            }
        }
        out.push_str("</section>");
    }
    out.push_str(r#"<h2 class="page" id="episode-list">Episodes in the top list</h2>"#);
    if model.episodes.is_empty() {
        out.push_str(
            r#"<p class="notice ok" id="no-episodes"><span class="ico" aria-hidden="true">&#10003;</span>No Episodes: every Pair was Healthy all day.</p>"#,
        );
    }
    for e in &model.episodes {
        episode(&mut out, e, model);
    }
    if model.more > 0 {
        let _ = write!(
            out,
            r#"<p class="how" id="more-episodes" data-more="{}">{} outside the top list; some ongoing ones may be shown above. Raise <code>triage.episode_limit</code> to list more.</p>"#,
            model.more,
            plural(model.more, "Episode is", "Episodes are"),
        );
    }
    out.push_str("</section></main>");
    out.push_str(&version_banner());
    out.push_str("</body></html>\n");
    out
}

/// The subject of an Episode in words: its title and the line under it.
fn words(e: &Episode) -> (String, String) {
    // The titles carry Metro names and a Pair's arrow, so they are escaped
    // here rather than by the caller.
    let probe = esc(e.probe.as_deref().unwrap_or_default());
    match e.kind {
        EpisodeKind::Probe => {
            let flow = match e.flow {
                Some(Flow::Inbound) => "inbound only",
                Some(Flow::Outbound) => "outbound only",
                _ => "inbound and outbound",
            };
            (
                format!(
                    "{probe}: {} bad",
                    plural(e.pairs as usize, "Pair", "Pairs")
                ),
                format!(
                    "{flow} \u{b7} 30% or more of this Probe's Pairs were bad, so they are one Episode rather than one each"
                ),
            )
        }
        EpisodeKind::HostSuspect => (
            format!(
                "{probe}: {} bad, Host-suspect",
                plural(e.pairs as usize, "outbound Pair", "outbound Pairs")
            ),
            "outbound only \u{b7} this Probe's CPU steal was over the threshold, so this may be its host rather than the network".to_string(),
        ),
        EpisodeKind::Stale => (
            format!("{probe} is Stale"),
            format!(
                "No Window from {probe}: its row ({}) is unknown. This is a Controller-side gap, not evidence of a network fault, and its Pairs are not counted as bad. Its column still shows what the other Probes measured.",
                plural(e.pairs as usize, "Pair", "Pairs")
            ),
        ),
        EpisodeKind::Pair => (
            format!(
                "{} &#8594; {}",
                esc(e.source.as_deref().unwrap_or_default()),
                esc(e.destination.as_deref().unwrap_or_default())
            ),
            "one Pair, bad on its own: no Probe-wide event claimed it in these Windows".to_string(),
        ),
    }
}

fn kind_name(k: EpisodeKind) -> &'static str {
    match k {
        EpisodeKind::Probe => "probe",
        EpisodeKind::HostSuspect => "host_suspect",
        EpisodeKind::Pair => "pair",
        EpisodeKind::Stale => "stale",
    }
}

fn flow_name(f: Flow) -> &'static str {
    match f {
        Flow::Inbound => "inbound",
        Flow::Outbound => "outbound",
        Flow::Both => "both",
    }
}

/// The state an ongoing Episode is in now, beside its worst: without it an
/// Episode that was Unreachable this morning and is red now reads as if it
/// disagreed with the Matrix (issue #64).
fn now_chip(e: &Episode) -> String {
    let Some(tone) = e.current else {
        return String::new();
    };
    let look = tone_look(Some(tone));
    format!(
        r#"<span class="chip {}" data-now="{}"><span class="ico" aria-hidden="true">{}</span>Now: {}</span>"#,
        classes(&look),
        tone_name(Some(tone)),
        look.icon,
        severity_text(tone),
    )
}

fn episode(out: &mut String, e: &Episode, model: &Episodes) {
    let sev = tone_look(Some(e.severity));
    let when = if e.ongoing {
        format!(
            "Started {} \u{b7} still going \u{b7} {}",
            format_utc(e.start),
            duration(e.windows)
        )
    } else {
        format!(
            "Started {} \u{b7} Ended {} \u{b7} {}",
            format_utc(e.start),
            format_utc(e.end.unwrap_or(e.start)),
            duration(e.windows)
        )
    };
    let c = &e.window_counts;
    let mut how = format!("Score {}", e.score);
    for (n, label) in [
        (c.unreachable, "Unreachable"),
        (c.red, "red"),
        (c.yellow, "yellow"),
        (c.stale, "Stale"),
        (c.quiet, "quiet"),
    ] {
        if n > 0 {
            let _ = write!(
                how,
                " \u{b7} {} {label}",
                plural(n as usize, "Window", "Windows")
            );
        }
    }
    // The title is built with its own escaping (a Pair's arrow is markup).
    let (title, why) = words(e);
    let _ = write!(
        out,
        r#"<details class="epi" id="{id}" data-id="{id}" data-kind="{kind}" data-probe="{probe}" data-pairs="{pairs}" data-flow="{flow}" data-severity="{sevname}" data-score="{score}" data-start="{start}" data-end="{end}" data-ongoing="{ongoing}" data-windows="{windows}" data-worst="{worst}"><summary><span class="chips"><span class="chip {cls}"><span class="ico" aria-hidden="true">{icon}</span>Worst: {sevtext}</span>{now}</span><h3>{title}</h3><span class="since">{when}</span><span class="meta">{how}</span><span class="how">{why}</span>"#,
        id = esc(&e.id),
        kind = kind_name(e.kind),
        probe = esc(e.probe.as_deref().unwrap_or_default()),
        pairs = e.pairs,
        flow = e.flow.map_or("", flow_name),
        sevname = tone_name(Some(e.severity)),
        score = e.score,
        start = e.start,
        end = e.end.map_or_else(|| "".to_string(), |t| t.to_string()),
        ongoing = e.ongoing,
        windows = e.windows,
        worst = e.worst,
        cls = classes(&sev),
        icon = sev.icon,
        sevtext = severity_text(e.severity),
        now = now_chip(e),
        when = esc(&when),
        how = esc(&how),
        why = esc(&why),
    );
    strip(out, e, model);
    out.push_str("</summary>");
    // Where the Episode was worst, which is where its links open.
    let worst = format!("&window={}", e.worst);
    match (&e.source, &e.destination) {
        (Some(src), Some(dst)) => {
            let _ = write!(
                out,
                r#"<p class="prob-links"><a href="{}">Open {} &#8594; {} at the Window it was worst in</a></p>"#,
                esc(&pair_url(src, dst, model.family, model.protocol, &worst)),
                esc(src),
                esc(dst),
            );
        }
        _ => {
            if let Some(probe) = &e.probe {
                let _ = write!(
                    out,
                    r#"<p class="prob-links"><a href="{}">Show {} on the Map at the Window it was worst in</a></p>"#,
                    esc(&format!(
                        "{}?family={}&protocol={}&metro={}{worst}",
                        crate::map_html::MAP_PATH,
                        family_name(model.family),
                        protocol_name(model.protocol),
                        crate::pair::url_part(probe),
                    )),
                    esc(probe),
                );
            }
        }
    }
    if e.members.is_empty() {
        out.push_str(
            r#"<p class="how">No Pairs are listed: this Probe's own Pairs are unknown, not bad.</p>"#,
        );
    } else {
        let _ = write!(
            out,
            r#"<p class="how" data-worst="{}">The Pairs it covers, as of the Window it was worst in, <time datetime="{}">{}</time>. Each link opens the Pair at that Window.</p>"#,
            e.worst,
            e.worst,
            format_utc(e.worst),
        );
        pair_table(out, &e.members, &|src, dst| {
            pair_url(src, dst, model.family, model.protocol, &worst)
        });
    }
    out.push_str("</details>");
}

/// How a slot looks: its classes, the words for its state and its glyph.
/// Every state has its own glyph and words, so none rests on colour.
fn slot_look(state: SlotState) -> (String, &'static str, &'static str, &'static str) {
    let tone = |t| {
        let l = tone_look(Some(t));
        (classes(&l), l.label, l.icon, tone_name(Some(t)))
    };
    match state {
        SlotState::Unreachable => tone(Tone::Unreachable),
        SlotState::Red => tone(Tone::Red),
        SlotState::Yellow => tone(Tone::Yellow),
        SlotState::Stale => tone(Tone::Stale),
        SlotState::Healthy => tone(Tone::Healthy),
        SlotState::Unmeasured => (
            "no_data".to_string(),
            "Not measured",
            "\u{2013}",
            "unmeasured",
        ),
        SlotState::Elsewhere => (
            "elsewhere".to_string(),
            "Bad, but counted in another Episode: a member Pair's bad Window claimed by another Episode, so it is not this Episode's claim and does not move its Start",
            "\u{2197}",
            "elsewhere",
        ),
    }
}

/// `whole`, `part` or `none`: how much of the slot the Episode held.
fn coverage(slot: &Slot, slot_windows: u32) -> &'static str {
    match slot.claimed {
        0 => "none",
        n if n >= slot_windows => "whole",
        _ => "part",
    }
}

/// The day strip: one mark per slot, with a glyph and a title as well as its
/// colour and its fill, and the same in words for a screen reader.
fn strip(out: &mut String, e: &Episode, model: &Episodes) {
    let n = model.slot_windows;
    let slot_secs = i64::from(n) * WINDOW_SECS;
    let _ = write!(
        out,
        r#"<ol class="strip day" aria-label="Worst state in each of the {} slots of {} minutes over the past 24 hours, oldest first">"#,
        e.strip.len(),
        n
    );
    for (i, slot) in e.strip.iter().enumerate() {
        let (cls, label, icon, name) = slot_look(slot.state);
        let cover = coverage(slot, n);
        let at = model.range_start + i as i64 * slot_secs;
        let held = match cover {
            "whole" => format!("{label} throughout"),
            "part" => format!("{label} in {} of {n} Windows", slot.claimed),
            _ => label.to_string(),
        };
        let _ = write!(
            out,
            r#"<li class="{cls} {cover}" data-state="{name}" data-coverage="{cover}" data-claimed="{}" data-windows="{n}" data-at="{at}" title="{}, {n} min: {}"><span aria-hidden="true">{icon}</span></li>"#,
            slot.claimed,
            format_utc(at),
            esc(&held),
        );
    }
    out.push_str("</ol>");
    let _ = write!(
        out,
        r#"<span class="strip-ax"><span>{}</span><span>{}</span></span><span class="sr">{}</span>"#,
        format_utc(model.range_start),
        format_utc(model.window_start),
        esc(&runs(&e.strip, n, e.window_counts)),
    );
}

/// The strip in words, newest run first: "Healthy for the last 20 slots,
/// before that Yellow in part of each slot for 12 slots, ...".
fn runs(strip: &[Slot], slot_windows: u32, counts: crate::episodes::WindowCounts) -> String {
    let mut runs: Vec<(SlotState, &'static str, usize)> = Vec::new();
    for slot in strip.iter().rev() {
        let key = (slot.state, coverage(slot, slot_windows));
        match runs.last_mut() {
            Some((state, cover, n)) if (*state, *cover) == key => *n += 1,
            _ => runs.push((key.0, key.1, 1)),
        }
    }
    let parts: Vec<String> = runs
        .iter()
        .enumerate()
        .map(|(i, (state, cover, n))| {
            let label = slot_look(*state).1;
            let what = match *cover {
                "whole" => format!("{label} throughout"),
                "part" => format!("{label} in part of each slot"),
                _ => label.to_string(),
            };
            let slots = plural(*n, "slot", "slots");
            if i == 0 {
                format!("{what} for the last {slots}")
            } else {
                format!("{what} for {slots}")
            }
        })
        .collect();
    let held = counts.unreachable + counts.red + counts.yellow + counts.stale;
    format!(
        "Past 24 hours in slots of {slot_windows} minutes, the worst state in each: {}. The Episode holds {} of {} Windows.",
        parts.join(", before that "),
        held,
        crate::episodes::RANGE_WINDOWS,
    )
}
