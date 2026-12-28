//! The server-rendered HTML Matrix: the same [`Matrix`] model the JSON
//! endpoint returns, as a page. Plain HTML and CSS, no scripts, no external
//! requests. State is always shown as an icon and a word as well as colour.

use std::fmt::Write;

use pingmesh_buildinfo::{COMMIT, DIRTY, VERSION, dirty_state, short_commit};
use pingmesh_export::{Family, Protocol};

use crate::config::Thresholds;
use crate::matrix::{CellState, Matrix, MatrixCell};
use crate::navigation::{self, Nav};
use crate::state::Level;

/// Where the configured logo is served.
pub const LOGO_URL: &str = "/assets/logo";

pub(crate) const CSS: &str = include_str!("theme.css");

/// The small footer at the bottom of every HTML page: the running Pingmesh
/// version and an abbreviated commit hash, embedded at build time by
/// `pingmesh-buildinfo`. Every dynamic part is escaped.
pub(crate) fn version_banner() -> String {
    version_banner_for(VERSION, COMMIT, dirty_state(DIRTY))
}

/// [`version_banner`] for explicit build metadata, so escaping and the
/// dirty/unknown cases can be tested without rebuilding.
pub(crate) fn version_banner_for(version: &str, commit: &str, dirty: Option<bool>) -> String {
    let commit_trimmed = commit.trim();
    let missing_commit =
        commit_trimmed.is_empty() || commit_trimmed.eq_ignore_ascii_case("unknown");
    let shown_commit = if missing_commit {
        "unknown".to_string()
    } else {
        short_commit(commit_trimmed, dirty)
    };
    let note = if missing_commit {
        "commit unavailable at build time".to_string()
    } else {
        let state = match dirty {
            Some(true) => " (uncommitted changes)",
            Some(false) => "",
            None => " (working tree state unknown)",
        };
        format!("commit {commit_trimmed}{state}")
    };
    let dirty_attr = match dirty {
        Some(true) => "true",
        Some(false) => "false",
        None => "unknown",
    };
    let data_commit = if missing_commit {
        "unknown"
    } else {
        commit_trimmed
    };
    format!(
        r#"<footer class="version-banner" id="version-banner" role="contentinfo" data-version="{}" data-commit="{}" data-dirty="{}"><span class="vb-name">Pingmesh</span> <span class="vb-version">{}</span> <span class="vb-sep" aria-hidden="true">&#183;</span> <span class="vb-commit" title="{}">{}</span></footer>"#,
        esc(version),
        esc(data_commit),
        dirty_attr,
        esc(version),
        esc(&note),
        esc(&shown_commit),
    )
}

/// Escapes text for HTML element content and quoted attribute values.
pub(crate) fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn family_name(f: Family) -> &'static str {
    match f {
        Family::Ipv4 => "ipv4",
        Family::Ipv6 => "ipv6",
    }
}

fn protocol_name(p: Protocol) -> &'static str {
    p.as_str()
}

/// How a state (and Degraded level) is shown.
pub(crate) struct Look {
    /// `data-state` value and CSS class.
    pub(crate) state: &'static str,
    /// `data-level` value and extra CSS class, for Degraded.
    pub(crate) level: Option<&'static str>,
    pub(crate) label: &'static str,
    pub(crate) icon: &'static str,
}

pub(crate) fn look(s: CellState, level: Option<Level>) -> Look {
    let plain = |state, label, icon| Look {
        state,
        level: None,
        label,
        icon,
    };
    match (s, level) {
        (CellState::Stale, _) => plain("stale", "Stale", "?"),
        (CellState::Unreachable, _) => plain("unreachable", "Unreachable", "\u{2715}"),
        (CellState::Degraded, Some(Level::Red)) => Look {
            state: "degraded",
            level: Some("red"),
            label: "Degraded (red)",
            icon: "\u{203c}",
        },
        (CellState::Degraded, _) => Look {
            state: "degraded",
            level: Some("yellow"),
            label: "Degraded (yellow)",
            icon: "!",
        },
        (CellState::Healthy, _) => plain("healthy", "Healthy", "\u{2713}"),
        (CellState::NoData, _) => plain("no_data", "No data", "\u{2013}"),
        (CellState::NotApplicable, _) => plain("not_applicable", "N/A", "\u{2205}"),
    }
}

pub(crate) fn switch(out: &mut String, label: &str, items: &[(&str, String, bool)]) {
    let _ = write!(out, r#"<nav class="seg" aria-label="{}">"#, esc(label));
    for (text, href, current) in items {
        let cur = if *current {
            r#" aria-current="page""#
        } else {
            ""
        };
        let _ = write!(out, r#"<a href="{}"{cur}>{}</a>"#, esc(href), esc(text));
    }
    out.push_str("</nav>");
}

pub(crate) fn format_utc(unix: i64) -> String {
    // Days since epoch to civil date (Howard Hinnant's algorithm).
    let days = unix.div_euclid(86_400);
    let secs = unix.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        secs / 3600,
        secs % 3600 / 60
    )
}

/// One Matrix cell. `open`: the Pair page it links to (none for a Probe's
/// own cell). `selected`: its Pair's side panel is open.
/// Matrices with more Probes than this use the compact layout (see `table.mx.dense` in
/// theme.css): columns share the page width instead of each being 84 px, so a whole Mesh
/// of 30+ Probes fits a maximised window without scrolling sideways.
const DENSE_ABOVE: usize = 12;

fn density_class(probes: usize) -> &'static str {
    if probes > DENSE_ABOVE { " dense" } else { "" }
}

fn cell(
    out: &mut String,
    src: &str,
    c: &MatrixCell,
    group_start: bool,
    open: Option<&str>,
    selected: bool,
) {
    let Look {
        state,
        level,
        label,
        icon,
    } = look(c.state, c.level);
    let mut title = format!(
        "{} to {}: {label}, {}/{} answered",
        src, c.destination, c.answered, c.sent
    );
    if c.sent > 0 {
        let loss = f64::from(c.sent - c.answered.min(c.sent)) * 100.0 / f64::from(c.sent);
        let _ = write!(title, ", loss {loss:.1}%");
    }
    // The colour is judged over a span of Windows (ADR-0008): say what the span saw.
    if c.loss_windows > 1 && c.loss_sent > 0 {
        let lost = c.loss_sent.saturating_sub(c.loss_answered);
        let _ = write!(
            title,
            "; the colour is judged over the last {} Windows: {lost} of {} Pings lost, {:.2}%",
            c.loss_windows,
            c.loss_sent,
            lost as f64 * 100.0 / c.loss_sent as f64
        );
    }
    if !c.loss_recent {
        title.push_str("; the span's loss is over the limit but no Ping was lost in the last few Windows: the burst is over, so it no longer colours the cell");
    }
    if !c.loss_judged {
        let _ = write!(
            title,
            "; loss is not judged yet: only {} Pings so far, it needs more (a few lost Pings in so few say nothing)",
            c.loss_sent
        );
    }
    if let Some(b) = c.baseline_ms {
        let _ = write!(title, ", Baseline {b:.1} ms");
    }
    let (mut class, data_level) = match level {
        Some(l) => (format!("{state} {l}"), format!(r#" data-level="{l}""#)),
        None => (state.to_string(), String::new()),
    };
    if group_start {
        class.push_str(" gs");
    }
    if selected {
        class.push_str(" sel");
    }
    let _ = write!(
        out,
        r#"<td class="cell {class}" data-src="{}" data-dst="{}" data-state="{state}"{data_level} title="{}">"#,
        esc(src),
        esc(&c.destination),
        esc(&title),
    );
    if let Some(href) = open {
        let current = if selected {
            r#" aria-current="true""#
        } else {
            ""
        };
        let _ = write!(out, r#"<a class="open" href="{}"{current}>"#, esc(href));
    }
    // No glyph on the square: its colour and its state word (hidden visually in the dense layout,
    // always in the tooltip and for screen readers) say the state.
    let _ = icon;
    if let Some(ms) = c.p50_ms {
        let _ = write!(
            out,
            r#"<span class="p50">{ms:.1}</span><span class="u">ms</span>"#
        );
    }
    let _ = write!(out, r#"<span class="state">{label}</span>"#);
    if open.is_some() {
        out.push_str("</a>");
    }
    out.push_str("</td>");
}

/// The Pair drill-down dialog shown over the Matrix (see [`crate::pair_html`]).
pub(crate) struct SidePanel<'a> {
    pub src: &'a str,
    pub dst: &'a str,
    /// The `<aside>`.
    pub html: String,
}

/// The Host-suspect flag: an icon and the words, never colour alone. With
/// `words` the label is visible; without it (a narrow Matrix header) it is
/// there for screen readers and as the tooltip, next to the icon.
pub(crate) fn host_suspect_flag(steal_pct: f64, threshold_pct: f64, words: bool) -> String {
    let label = if words { "" } else { " sr" };
    format!(
        r#"<span class="host-suspect" title="Host-suspect: CPU steal {steal_pct:.1}% is over the {threshold_pct}% threshold, so this Probe's readings may reflect its host rather than the network. Its Pairs' states are unchanged."><span class="ico" aria-hidden="true">&#x26A0;</span><span class="hs-label{label}">Host-suspect</span></span>"#
    )
}

/// The Clock-suspect flag: an icon and the words, never colour alone. With
/// `words` the label is visible; without it (a narrow Matrix header) it is
/// there for screen readers and as the tooltip, next to the icon.
pub(crate) fn clock_suspect_flag(offset_ms: f64, threshold_ms: f64, words: bool) -> String {
    let label = if words { "" } else { " sr" };
    format!(
        r#"<span class="clock-suspect" title="Clock-suspect: clock offset {offset_ms:+.2} ms is over the {threshold_ms} ms threshold, so one-way delays measured against this Probe cannot be trusted. Its round-trip times, loss and Pair states are unchanged."><span class="ico" aria-hidden="true">&#x23F1;</span><span class="cs-label{label}">Clock-suspect</span></span>"#
    )
}

/// One legend entry.
fn chip(out: &mut String, l: &Look, text: &str) {
    let class = match l.level {
        Some(level) => format!("{} {level}", l.state),
        None => l.state.to_string(),
    };
    let _ = write!(
        out,
        r#"<span class="chip {class}" title="{label}: {why}"><span class="ico" aria-hidden="true">{}</span>{label}<span class="why">: {why}</span></span>"#,
        l.icon,
        label = l.label,
        why = esc(text)
    );
}

/// The full page for `matrix`. `has_logo`: show the configured logo image
/// instead of the text wordmark. `thresholds`: explained in the legend.
///
/// `nav`: Window navigation (see [`navigation`]): live pages refresh
/// themselves each Window, past ones link back to the latest.
pub(crate) fn render_matrix_page(
    matrix: &Matrix,
    has_logo: bool,
    thresholds: &Thresholds,
    nav: Option<&Nav>,
    history_range: &str,
) -> String {
    render_matrix_page_with(matrix, has_logo, thresholds, nav, None, history_range)
}

/// [`render_matrix_page`], with a Pair's drill-down dialog open over the
/// Matrix when `side` is given. Every Pair's cell links to its dialog.
pub(crate) fn render_matrix_page_with(
    matrix: &Matrix,
    has_logo: bool,
    thresholds: &Thresholds,
    nav: Option<&Nav>,
    side: Option<&SidePanel>,
    history_range: &str,
) -> String {
    let mut out = String::new();
    let family = matrix.family;
    let protocol = matrix.protocol;
    let keep_window = navigation::keep_window(nav);
    let keep_range = if history_range.is_empty() {
        String::new()
    } else {
        format!("&range={history_range}")
    };
    let keep = format!("{keep_window}{keep_range}");
    // Matrix and other wall-screen pages keep a no-script meta refresh.
    // The Pair page manages its own refresh from script so an open enlarged
    // graph can suspend it; a <noscript> meta keeps the live wall-screen
    // page refreshing when scripts are unavailable.
    let refresh = match (nav.and_then(|n| n.refresh_secs), side.is_some()) {
        (Some(secs), false) => format!(r#"<meta http-equiv="refresh" content="{secs}">"#),
        (Some(secs), true) => format!(
            r#"<meta name="pingmesh-refresh" content="{secs}"><noscript><meta http-equiv="refresh" content="{secs}"></noscript>"#
        ),
        (None, _) => String::new(),
    };
    let _ = write!(
        out,
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">{refresh}
<title>Pingmesh</title>
<style>{CSS}</style></head><body>
<header class="top"><div class="brand">"#
    );
    if has_logo {
        let _ = write!(out, r#"<img src="{LOGO_URL}" alt="VULTR">"#);
    } else {
        out.push_str(r#"<span class="wm">VULTR</span>"#);
    }
    out.push_str(r#"<span class="prod">Pingmesh</span></div><div class="controls">"#);
    crate::probes_page::view_switch_for(
        &mut out,
        "matrix",
        &format!(
            "family={}&protocol={}{keep_window}",
            family_name(family),
            protocol_name(protocol)
        ),
    );
    // The Mesh and protocol switches keep the open side panel.
    let toggle = |f: Family, p: Protocol| match side {
        Some(side) => crate::pair::pair_url(side.src, side.dst, f, p, &keep),
        None => format!(
            "/?family={}&protocol={}{keep}",
            family_name(f),
            protocol_name(p)
        ),
    };
    let fams = [(Family::Ipv4, "IPv4"), (Family::Ipv6, "IPv6")]
        .map(|(f, t)| (t, toggle(f, protocol), f == family));
    switch(&mut out, "Mesh", &fams);
    let protos = Protocol::KNOWN.map(|p| (p.label(), toggle(family, p), p == protocol));
    switch(&mut out, "Protocol", &protos);
    let _ = write!(
        out,
        r#"</div></header>
<main><p class="window">Window <time datetime="{}">{}</time></p>"#,
        matrix.window_start,
        format_utc(matrix.window_start),
    );
    if let Some(nav) = nav {
        navigation::render(
            &mut out,
            nav,
            family_name(family),
            protocol_name(protocol),
            side.map(|s| (s.src, s.dst)),
            history_range,
            esc,
        );
    }
    out.push_str(r#"<div class="legend" aria-label="Legend">"#);
    let t = thresholds;
    for (state, level, text) in [
        (
            CellState::Stale,
            None,
            "no results from the source Probe, state unknown (not a network fault)".to_string(),
        ),
        (
            CellState::Healthy,
            None,
            "pings answered, p50 in ms close to the Baseline".to_string(),
        ),
        (
            CellState::Degraded,
            Some(Level::Yellow),
            format!(
                "p50 over Baseline + max({}%, {} ms), or loss over {}%",
                t.yellow_latency_pct, t.yellow_latency_floor_ms, t.yellow_loss_pct
            ),
        ),
        (
            CellState::Degraded,
            Some(Level::Red),
            format!(
                "p50 over Baseline + max({}%, {} ms), or loss over {}%",
                t.red_latency_pct, t.red_latency_floor_ms, t.red_loss_pct
            ),
        ),
        (
            CellState::Unreachable,
            None,
            "pings sent, none answered".to_string(),
        ),
        (
            CellState::NoData,
            None,
            "nothing measured for this Pair in this Window".to_string(),
        ),
        (
            CellState::NotApplicable,
            None,
            "not a Pair, a Probe has no address in this Mesh".to_string(),
        ),
    ] {
        chip(&mut out, &look(state, level), &text);
    }
    let _ = write!(
        out,
        r#"<span class="chip host-suspect-legend"><span class="ico" aria-hidden="true">&#x26A0;</span><span class="host-suspect"><span class="hs-label">Host-suspect</span></span><span class="why">: a Probe's CPU steal is over {}% in this Window, on its row and column; Pair states are unchanged</span></span>"#,
        t.host_suspect_steal_pct
    );
    let _ = write!(
        out,
        r#"<span class="chip clock-suspect-legend"><span class="ico" aria-hidden="true">&#x23F1;</span><span class="clock-suspect"><span class="cs-label">Clock-suspect</span></span><span class="why">: a Probe's clock offset is over {} ms in this Window, on its row and column; one-way delays measured against it are withheld while round-trip times, loss and Pair states are unchanged</span></span>"#,
        t.clock_suspect_offset_ms
    );
    out.push_str("</div>");
    let _ = write!(
        out,
        r#"<div class="scroll"><table class="mx{}"><caption class="sr">Rows are source Probes, columns are destination Probes</caption>
<thead>"#,
        density_class(matrix.probes.len())
    );
    // Continent bands over the columns, when the config names continents.
    // The first Metro of each continent starts a visible block.
    let firsts: Vec<&str> = matrix
        .groups
        .iter()
        .filter_map(|g| g.probes.first().map(String::as_str))
        .collect();
    let grouped = matrix.groups.iter().any(|g| g.continent.is_some());
    if grouped {
        out.push_str(r#"<tr class="continents"><td></td>"#);
        for g in &matrix.groups {
            let name = g.continent.as_deref().unwrap_or("Other");
            let _ = write!(
                out,
                r#"<th scope="colgroup" class="gs" colspan="{}" data-continent="{}">{}</th>"#,
                g.probes.len(),
                esc(name),
                esc(name)
            );
        }
        out.push_str("</tr>");
    }
    let gs = |m: &str| grouped && firsts.contains(&m);
    let flag = |probe: &str| -> String {
        let mut out = matrix
            .host_suspect
            .iter()
            .find(|h| h.probe == probe)
            .map(|h| host_suspect_flag(h.steal_pct, thresholds.host_suspect_steal_pct, false))
            .unwrap_or_default();
        if let Some(c) = matrix.clock_suspect.iter().find(|c| c.probe == probe) {
            out.push_str(&clock_suspect_flag(
                c.clock_offset_ms,
                thresholds.clock_suspect_offset_ms,
                false,
            ));
        }
        out
    };
    out.push_str(r#"<tr><th class="corner">From \ To</th>"#);
    for p in &matrix.probes {
        let class = if gs(p) { r#" class="gs""# } else { "" };
        let _ = write!(
            out,
            r#"<th scope="col"{class} data-dst="{0}">{0}{1}</th>"#,
            esc(p),
            flag(p)
        );
    }
    out.push_str("</tr></thead><tbody>");
    for (i, row) in matrix.rows.iter().enumerate() {
        let class = if i > 0 && gs(&row.source) {
            r#" class="gs""#
        } else {
            ""
        };
        let _ = write!(
            out,
            r#"<tr{class}><th scope="row" data-src="{0}"><a class="to-map" href="{1}" title="Show {0} on the Map">{0}</a>{2}</th>"#,
            esc(&row.source),
            esc(&format!(
                "{}?family={}&protocol={}&metro={}{keep_window}",
                crate::map_html::MAP_PATH,
                family_name(family),
                protocol_name(protocol),
                crate::pair::url_part(&row.source)
            )),
            flag(&row.source)
        );
        for c in &row.cells {
            let open = (c.destination != row.source).then(|| {
                crate::pair::pair_url(&row.source, &c.destination, family, protocol, &keep)
            });
            let selected = side.is_some_and(|s| s.src == row.source && s.dst == c.destination);
            cell(
                &mut out,
                &row.source,
                c,
                gs(&c.destination),
                open.as_deref(),
                selected,
            );
        }
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table></div>");
    if let Some(side) = side {
        out.push_str(&side.html);
    }
    out.push_str("</main>");
    out.push_str(&version_banner());
    out.push_str("</body></html>\n");
    out
}

#[cfg(test)]
mod density_tests {
    use super::density_class;

    #[test]
    fn small_meshes_keep_the_roomy_layout_and_big_ones_go_compact() {
        assert_eq!(density_class(3), "");
        assert_eq!(density_class(12), "");
        assert_eq!(density_class(13), " dense");
        assert_eq!(density_class(32), " dense");
    }
}

#[cfg(test)]
mod banner_tests {
    use super::{CSS, version_banner, version_banner_for};

    #[test]
    fn the_banner_names_the_version_and_an_abbreviated_commit() {
        let full = "0123456789abcdef0123456789abcdef01234567";
        let b = version_banner_for("0.3.2", full, Some(false));
        assert!(b.contains(r#"data-version="0.3.2""#), "{b}");
        assert!(b.contains(&format!(r#"data-commit="{full}""#)), "{b}");
        assert!(b.contains(r#"data-dirty="false""#), "{b}");
        assert!(b.contains("Pingmesh"), "{b}");
        assert!(b.contains(">0.3.2<"), "{b}");
        assert!(b.contains(">0123456789ab<"), "abbreviated hash: {b}");
        assert!(
            !b.contains(&format!(">{full}<")),
            "full hash is not the label: {b}"
        );
        assert!(b.contains(&format!("title=\"commit {full}\"")), "{b}");
    }

    #[test]
    fn dirty_and_unavailable_commits_are_not_presented_as_clean_known_hashes() {
        let full = "0123456789abcdef0123456789abcdef01234567";
        let dirty = version_banner_for("0.3.2", full, Some(true));
        assert!(dirty.contains(">0123456789ab-dirty<"), "{dirty}");
        assert!(dirty.contains(r#"data-dirty="true""#), "{dirty}");
        assert!(dirty.contains("uncommitted changes"), "{dirty}");

        let unknown_state = version_banner_for("0.3.2", full, None);
        assert!(
            unknown_state.contains(">0123456789ab-unknown<"),
            "{unknown_state}"
        );
        assert!(
            unknown_state.contains(r#"data-dirty="unknown""#),
            "{unknown_state}"
        );

        let unknown = version_banner_for("0.3.2", "unknown", None);
        assert!(unknown.contains(">unknown<"), "{unknown}");
        assert!(unknown.contains(r#"data-commit="unknown""#), "{unknown}");
        assert!(
            unknown.contains("commit unavailable at build time"),
            "{unknown}"
        );
        assert!(!unknown.contains("0123456"), "invented hash: {unknown}");
    }

    #[test]
    fn build_metadata_is_escaped() {
        let b = version_banner_for(
            "1.2.3\"><script>alert(1)</script>",
            "abc\"'&<>&",
            Some(true),
        );
        assert!(!b.contains("<script>"), "unescaped version: {b}");
        assert!(b.contains("&lt;script&gt;"), "{b}");
        assert!(!b.contains("\"'&<>"), "unescaped commit: {b}");
        assert!(b.contains("&quot;"), "{b}");
    }

    #[test]
    fn the_compiled_banner_has_the_package_version_and_a_commit_marker() {
        let b = version_banner();
        assert!(
            b.contains(&format!(
                r#"data-version="{}""#,
                pingmesh_buildinfo::VERSION
            )),
            "{b}"
        );
        assert!(b.contains("Pingmesh"), "{b}");
        assert!(b.contains("class=\"vb-commit\""), "{b}");
    }

    #[test]
    fn the_theme_keeps_the_banner_small_white_and_at_the_bottom() {
        assert!(CSS.contains(".version-banner{"), "no banner style");
        assert!(
            CSS.contains("position:fixed"),
            "banner is not fixed to the screen"
        );
        assert!(CSS.contains("bottom:0"), "banner is not at the bottom");
        assert!(CSS.contains("color:#fff"), "banner text is not white");
    }
}
