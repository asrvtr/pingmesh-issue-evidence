//! The Map page and its routes: `GET /map` (HTML) and `GET /api/map` (the
//! [`MapModel`] as JSON). Server-rendered, with the map itself as inline
//! SVG: no script, no external requests. Selecting a Metro and switching
//! direction are plain links.
//!
//! Query: `family`, `protocol`, `window` / `at` as for the Matrix, plus
//! `metro` (the selected Metro, by id) and `dir` (`from` or `to`).
//!
//! The map is a world grid (equirectangular, longitude -170 to 190,
//! latitude 72 to -50) drawn in a 1000 x 500 view box, scaled to the page,
//! over a base map of the world's land (`worldmap.path`, Natural Earth, public
//! domain; regenerate it with `tools/gen_worldmap.py`, which must use the same
//! projection as [`project`]).
//! State is never shown by colour alone: a dot, a ring, an arc and a bar
//! each carry a glyph, a dash style or a word as well.

use std::fmt::Write;

use axum::Router;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use pingmesh_export::{Family, Protocol};
use serde::Deserialize;

use crate::Controller;
use crate::html::{Look, esc, format_utc, look, switch, version_banner};
use crate::map::{Direction, MapError, MapMetro, MapModel, MapPeer, Tone};
use crate::matrix::CellState;
use crate::navigation::{self, Nav};
use crate::page;
use crate::read_error;
use crate::state::Level;

/// Where the Map is served.
pub(crate) const MAP_PATH: &str = "/map";

pub(crate) fn routes() -> Router<Controller> {
    Router::new()
        .route(MAP_PATH, get(map_html))
        .route("/api/map", get(map_json))
}

/// Query of the Map endpoints; defaults to the IPv4 Mesh over TCP, the
/// Metro in the worst health, and Pairs from it.
#[derive(Deserialize, Debug, Clone)]
pub(crate) struct MapQuery {
    family: Option<Family>,
    #[serde(default, deserialize_with = "crate::known_protocol::option")]
    protocol: Option<Protocol>,
    window: Option<String>,
    at: Option<String>,
    metro: Option<String>,
    dir: Option<Direction>,
}

enum BuildError {
    BadRequest(String),
    Internal(anyhow::Error),
}

async fn build(c: &Controller, q: &MapQuery) -> Result<(MapModel, navigation::Shown), BuildError> {
    let shown = c
        .shown_window(q.window.as_deref(), q.at.as_deref())
        .map_err(|e| BuildError::BadRequest(e.to_string()))?;
    let model = c
        .map_at(
            q.family.unwrap_or(Family::Ipv4),
            q.protocol.unwrap_or(Protocol::Tcp),
            shown.window_start,
            q.metro.as_deref(),
            q.dir.unwrap_or_default(),
        )
        .await
        .map_err(|e| match e {
            MapError::UnknownMetro(_) => BuildError::BadRequest(e.to_string()),
            MapError::Failed(inner) => BuildError::Internal(inner),
        })?;
    crate::query::check_current_deadline()
        .map_err(|e| BuildError::Internal(anyhow::Error::new(e)))?;
    tokio::task::yield_now().await;
    Ok((model, shown))
}

async fn map_json(State(c): State<Controller>, Query(q): Query<MapQuery>) -> Response {
    match build(&c, &q).await {
        Ok((model, _)) => axum::Json(model).into_response(),
        Err(BuildError::BadRequest(msg)) => (StatusCode::BAD_REQUEST, msg).into_response(),
        Err(BuildError::Internal(e)) => read_error::json(&e),
    }
}

async fn map_html(State(c): State<Controller>, Query(q): Query<MapQuery>) -> Response {
    match build(&c, &q).await {
        Ok((model, shown)) => Html(render(
            &model,
            c.config().web.logo_path.is_some(),
            &c.nav(shown),
        ))
        .into_response(),
        Err(BuildError::BadRequest(msg)) => (StatusCode::BAD_REQUEST, msg).into_response(),
        Err(BuildError::Internal(e)) => read_error::html(&e),
    }
}

// ------------------------------------------------------------ the world grid

const W: f64 = 1000.0;
const H: f64 = 500.0;
const LON_MIN: f64 = -170.0;
const LON_MAX: f64 = 190.0;
const LAT_MAX: f64 = 72.0;
const LAT_MIN: f64 = -50.0;
/// Space kept free at the frame's edge for dots.
const MARGIN: f64 = 14.0;

/// Where (latitude, longitude) falls in the view box. Positions outside
/// the grid are pinned to its edge.
fn project(lat: f64, lon: f64) -> (f64, f64) {
    let lon = if lon < LON_MIN { lon + 360.0 } else { lon };
    let x = (lon - LON_MIN) / (LON_MAX - LON_MIN) * W;
    let y = (LAT_MAX - lat) / (LAT_MAX - LAT_MIN) * H;
    (x.clamp(MARGIN, W - MARGIN), y.clamp(MARGIN, H - MARGIN))
}

/// The land outline as one SVG path in the view box's coordinates, in the
/// projection of [`project`]. Inline, so the page needs no script or request.
const WORLD_LAND: &str = include_str!("worldmap.path");

/// Continent names, at a latitude and longitude, on the grid.
pub(crate) const CONTINENTS: [(&str, f64, f64); 6] = [
    ("North America", 58.0, -105.0),
    ("South America", -8.0, -62.0),
    ("Europe", 68.0, 14.0),
    ("Africa", 4.0, 22.0),
    ("Asia", 58.0, 95.0),
    ("Australia", -26.0, 134.0),
];

// ------------------------------------------------------------ small helpers

fn tone_look(t: Tone) -> Look {
    match t {
        Tone::Healthy => look(CellState::Healthy, None),
        Tone::Stale => look(CellState::Stale, None),
        Tone::Yellow => look(CellState::Degraded, Some(Level::Yellow)),
        Tone::Red => look(CellState::Degraded, Some(Level::Red)),
        Tone::Unreachable => look(CellState::Unreachable, None),
    }
}

fn tone_class(t: Tone) -> String {
    let l = tone_look(t);
    match l.level {
        Some(level) => format!("{} {level}", l.state),
        None => l.state.to_string(),
    }
}

/// The words for a Pair state in a bar or a title.
fn peer_look(p: &MapPeer) -> Look {
    look(p.state, p.level)
}

fn peer_class(p: &MapPeer) -> String {
    let l = peer_look(p);
    match l.level {
        Some(level) => format!("{} {level}", l.state),
        None => l.state.to_string(),
    }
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

fn dir_name(d: Direction) -> &'static str {
    match d {
        Direction::From => "from",
        Direction::To => "to",
    }
}

/// The links of one page: they keep the Mesh, protocol and (past) Window.
struct Links<'a> {
    model: &'a MapModel,
    /// `&window=N` for a past Window, else nothing.
    keep_window: String,
}

impl Links<'_> {
    fn to(
        &self,
        family: Family,
        protocol: Protocol,
        metro: Option<&str>,
        dir: Direction,
    ) -> String {
        let mut url = format!(
            "{MAP_PATH}?family={}&protocol={}",
            family_name(family),
            protocol_name(protocol)
        );
        if let Some(m) = metro {
            let _ = write!(url, "&metro={}", crate::pair::url_part(m));
        }
        let _ = write!(url, "&dir={}{}", dir_name(dir), self.keep_window);
        url
    }

    /// The same page with another Metro selected.
    fn select(&self, metro: &str) -> String {
        self.to(
            self.model.family,
            self.model.protocol,
            Some(metro),
            self.model.direction,
        )
    }
}

fn ms(v: f64) -> String {
    if v < 10.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.0}")
    }
}

// ------------------------------------------------------------ labels

/// A box in view-box units: (x0, y0, x1, y1).
type Box4 = (f64, f64, f64, f64);

fn overlaps(a: Box4, b: Box4) -> bool {
    a.0 < b.2 && b.0 < a.2 && a.1 < b.3 && b.1 < a.3
}

/// How wide a label of `text` is, at 12 px, a little generously.
fn label_width(text: &str) -> f64 {
    text.chars().count() as f64 * 7.4 + 4.0
}

struct Label {
    metro: String,
    x: f64,
    y: f64,
    anchor: &'static str,
    bbox: Box4,
}

/// Places a label for each Metro of `order` (most important first) next to
/// its dot, trying below, above, right and left of it, then the diagonals.
///
/// - A label never overlaps one already placed or the frame's edge.
/// - A Healthy Metro's label also keeps clear of every dot; if it cannot,
///   the label is left out (the Metro is still in the list under the map
///   and its dot has a tooltip).
/// - The selected Metro and any Metro that is not Healthy may overlap other
///   dots, and the selected Metro's label is always placed, over the
///   others if need be.
fn place_labels(order: &[(&MapMetro, (f64, f64), bool)]) -> Vec<Label> {
    // Every dot is an obstacle (with room for its ring or selection mark).
    let radius = |selected: bool| if selected { 17.0 } else { 10.0 };
    let dots: Vec<Box4> = order
        .iter()
        .map(|(_, (x, y), selected)| {
            let r = radius(*selected);
            (x - r, y - r, x + r, y + r)
        })
        .collect();
    let mut placed: Vec<Label> = Vec::new();
    for (m, (x, y), selected) in order {
        let w = label_width(&m.metro);
        let r = radius(*selected) + 2.0;
        // (anchor, x, baseline y)
        let candidates = [
            ("middle", *x, y + r + 11.0),
            ("middle", *x, y - r - 3.0),
            ("start", x + r + 2.0, y + 4.0),
            ("end", x - r - 2.0, y + 4.0),
            ("start", x + r - 2.0, y + r + 9.0),
            ("end", x - r + 2.0, y + r + 9.0),
            ("start", x + r - 2.0, y - r - 1.0),
            ("end", x - r + 2.0, y - r - 1.0),
        ];
        let boxed = |(anchor, lx, ly): (&'static str, f64, f64)| {
            let x0 = match anchor {
                "middle" => lx - w / 2.0,
                "start" => lx,
                _ => lx - w,
            };
            (anchor, lx, ly, (x0, ly - 11.0, x0 + w, ly + 3.0))
        };
        let important = *selected || m.fill != Tone::Healthy;
        let free_of_labels = |b: Box4| placed.iter().all(|p| !overlaps(p.bbox, b));
        let free_of_dots = |b: Box4| dots.iter().all(|d| !overlaps(*d, b));
        let inside = |b: Box4| b.0 >= 0.0 && b.1 >= 0.0 && b.2 <= W && b.3 <= H;
        let choice = candidates
            .iter()
            .map(|c| boxed(*c))
            .find(|(_, _, _, b)| inside(*b) && free_of_labels(*b) && free_of_dots(*b))
            .or_else(|| {
                important
                    .then(|| {
                        candidates
                            .iter()
                            .map(|c| boxed(*c))
                            .find(|(_, _, _, b)| inside(*b) && free_of_labels(*b))
                    })
                    .flatten()
            })
            .or_else(|| {
                selected
                    .then(|| {
                        candidates
                            .iter()
                            .map(|c| boxed(*c))
                            .find(|(_, _, _, b)| inside(*b))
                    })
                    .flatten()
            });
        if let Some((anchor, lx, ly, bbox)) = choice {
            placed.push(Label {
                metro: m.metro.clone(),
                x: lx,
                y: ly,
                anchor,
                bbox,
            });
        }
    }
    placed
}

// ------------------------------------------------------------ the page

fn metro_title(m: &MapMetro) -> String {
    let mut t = format!("{} ({}): ", m.name, m.metro);
    let fill = tone_look(m.fill);
    match m.fill {
        Tone::Stale => {
            t.push_str("Stale: no fresh results from this Metro, so its state is unknown")
        }
        Tone::Healthy => t.push_str("Healthy"),
        _ => {
            let _ = write!(
                t,
                "sick Metro, {} ({} of {} Pairs bad)",
                fill.label, m.bad_pairs, m.pairs
            );
        }
    }
    if let Some(ring) = m.ring {
        let _ = write!(
            t,
            "; some bad Pairs no sick Metro explains, worst {} ({} of {} Pairs bad)",
            tone_look(ring).label,
            m.bad_pairs,
            m.pairs
        );
    }
    if !m.drawn {
        t.push_str("; not drawn: no coordinates");
    }
    t
}

/// The full page.
pub(crate) fn render(model: &MapModel, has_logo: bool, nav: &Nav) -> String {
    let links = Links {
        model,
        keep_window: navigation::keep_window(Some(nav)),
    };
    let mut out = page::open("Pingmesh: Map", has_logo, nav.refresh_secs);
    let sel = model.selected.as_deref();
    let selected_metro = sel.and_then(|s| model.metros.iter().find(|m| m.metro == s));

    // Header controls: view, Mesh, protocol. They keep the Metro, the
    // direction and the Window.
    let matrix_query = format!(
        "family={}&protocol={}{}",
        family_name(model.family),
        protocol_name(model.protocol),
        links.keep_window
    );
    crate::probes_page::view_switch_for(&mut out, "map", &matrix_query);
    let fams = [(Family::Ipv4, "IPv4"), (Family::Ipv6, "IPv6")].map(|(f, t)| {
        (
            t,
            links.to(f, model.protocol, sel, model.direction),
            f == model.family,
        )
    });
    switch(&mut out, "Mesh", &fams);
    let protos = Protocol::KNOWN.map(|p| {
        (
            p.label(),
            links.to(model.family, p, sel, model.direction),
            p == model.protocol,
        )
    });
    switch(&mut out, "Protocol", &protos);
    page::close_header(&mut out);

    let _ = write!(
        out,
        r#"<main class="mapview"><p class="window">Window <time datetime="{}">{}</time></p>"#,
        model.window_start,
        format_utc(model.window_start),
    );
    let mut query: Vec<(&str, String)> = vec![
        ("family", family_name(model.family).to_string()),
        ("protocol", protocol_name(model.protocol).to_string()),
    ];
    if let Some(s) = sel {
        query.push(("metro", s.to_string()));
    }
    query.push(("dir", dir_name(model.direction).to_string()));
    let query_refs: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
    navigation::render_at(&mut out, nav, MAP_PATH, &query_refs, esc);

    legend(&mut out);

    out.push_str(r#"<div class="map-main"><section class="map-wrap">"#);
    svg(&mut out, model, &links);
    if !model.undrawn.is_empty() {
        let list = model
            .undrawn
            .iter()
            .map(|m| format!("<b>{}</b>", esc(m)))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = write!(
            out,
            r#"<p class="notice undrawn" data-undrawn="{}"><span class="ico" aria-hidden="true">!</span>Not drawn, no coordinates: {list}. They are in the list below. Give each a <code>latitude</code> and <code>longitude</code> in its <code>[[fleet.metros]]</code> entry.</p>"#,
            esc(&model.undrawn.join(","))
        );
    }
    out.push_str("</section>");
    side(&mut out, model, selected_metro, &links);
    out.push_str("</div>");
    metro_list(&mut out, model, &links);
    out.push_str("</main>");
    out.push_str(&version_banner());
    out.push_str("</body></html>\n");
    out
}

fn legend(out: &mut String) {
    out.push_str(r#"<div class="legend" aria-label="Legend">"#);
    for t in [
        Tone::Healthy,
        Tone::Yellow,
        Tone::Red,
        Tone::Unreachable,
        Tone::Stale,
    ] {
        let l = tone_look(t);
        let _ = write!(
            out,
            r#"<span class="chip {}"><span class="ico" aria-hidden="true">{}</span>{}</span>"#,
            tone_class(t),
            l.icon,
            l.label
        );
    }
    out.push_str(
        r#"</div>
<p class="how">Dot fill: the Metro's own health (30% or more of its Pairs bad, or Stale). Ring: it has a few bad Pairs that no sick Metro explains. Arcs: the selected Metro's Pairs, Healthy ones faint, an arrowhead at the receiving end.</p>"#,
    );
}

fn svg(out: &mut String, model: &MapModel, links: &Links) {
    let _ = write!(
        out,
        r##"<svg class="worldmap" viewBox="0 0 {W} {H}" role="img" aria-label="World map of Metros. Dot fill is a Metro's own health, a ring means a few bad Pairs, arcs are the selected Metro's Pairs."><defs>
<pattern id="stale-hatch" width="6" height="6" patternUnits="userSpaceOnUse" patternTransform="rotate(45)"><rect width="6" height="6" style="fill:var(--staleA)"/><rect width="3" height="6" style="fill:var(--staleB)"/></pattern>
<marker id="head" viewBox="0 0 10 10" refX="5" refY="5" markerWidth="4" markerHeight="4" orient="auto"><path d="M0 0L10 5L0 10z" fill="context-stroke"/></marker>
</defs>
<rect class="sea" width="{W}" height="{H}"/><path class="land" d="{WORLD_LAND}"/><g class="grid">"##
    );
    for lon in (-150..=180).step_by(30) {
        let (x, _) = project(0.0, f64::from(lon));
        let _ = write!(out, r#"<line x1="{x:.1}" x2="{x:.1}" y1="0" y2="{H}"/>"#);
    }
    for lat in (-30..=60).step_by(30) {
        let (_, y) = project(f64::from(lat), 0.0);
        let _ = write!(out, r#"<line x1="0" x2="{W}" y1="{y:.1}" y2="{y:.1}"/>"#);
    }
    out.push_str(r#"</g><g class="continents">"#);
    for (name, lat, lon) in CONTINENTS {
        let (x, y) = project(lat, lon);
        let _ = write!(
            out,
            r#"<text class="continent" data-continent="{0}" x="{x:.1}" y="{y:.1}" text-anchor="middle">{0}</text>"#,
            esc(name)
        );
    }
    out.push_str("</g>");

    let pos = |m: &MapMetro| m.latitude.zip(m.longitude).map(|(la, lo)| project(la, lo));
    let sel = model.selected.as_deref();
    let sel_xy = model
        .metros
        .iter()
        .find(|m| Some(m.metro.as_str()) == sel)
        .and_then(pos);

    // Arcs, worst last so they are on top.
    if let Some(from_xy) = sel_xy {
        let mut arcs: Vec<(&MapPeer, (f64, f64))> = model
            .peers
            .iter()
            .filter(|p| p.drawn)
            .filter_map(|p| {
                let m = model.metros.iter().find(|m| m.metro == p.metro)?;
                Some((p, pos(m)?))
            })
            .collect();
        arcs.sort_by_key(|(p, _)| {
            crate::map::Tone::of_cell(p.state, p.level).unwrap_or(Tone::Healthy)
        });
        out.push_str(r#"<g class="arcs">"#);
        for (p, peer_xy) in arcs {
            let (a, b) = match model.direction {
                Direction::From => (from_xy, peer_xy),
                Direction::To => (peer_xy, from_xy),
            };
            arc(out, model, p, a, b);
        }
        out.push_str("</g>");
    }

    // Dots, then labels.
    let mut by_priority: Vec<(&MapMetro, (f64, f64), bool)> = model
        .metros
        .iter()
        .filter_map(|m| Some((m, pos(m)?, Some(m.metro.as_str()) == sel)))
        .collect();
    by_priority.sort_by_key(|(m, _, selected)| {
        let worst = m.fill.max(m.ring.unwrap_or(Tone::Healthy));
        (
            !*selected,
            // Metros that are not Healthy next, worst first, then by ring,
            // then the rest in Matrix order (the sort is stable).
            std::cmp::Reverse((m.fill != Tone::Healthy, worst, m.ring.is_some())),
        )
    });
    out.push_str(r#"<g class="dots">"#);
    // The most important dot is drawn last, on top.
    for (m, (x, y), selected) in by_priority.iter().rev() {
        dot(out, m, *x, *y, *selected, links);
    }
    out.push_str("</g>");
    out.push_str(r#"<g class="labels">"#);
    for l in place_labels(&by_priority) {
        let _ = write!(
            out,
            r#"<text class="label{}" data-metro="{}" data-box="{:.1} {:.1} {:.1} {:.1}" x="{:.1}" y="{:.1}" text-anchor="{}">{}</text>"#,
            if Some(l.metro.as_str()) == sel {
                " selected"
            } else {
                ""
            },
            esc(&l.metro),
            l.bbox.0,
            l.bbox.1,
            l.bbox.2,
            l.bbox.3,
            l.x,
            l.y,
            l.anchor,
            esc(&l.metro)
        );
    }
    out.push_str("</g></svg>");
}

/// One arc from `a` to `b` (view-box points), for the Pair of `peer`.
fn arc(out: &mut String, model: &MapModel, peer: &MapPeer, a: (f64, f64), b: (f64, f64)) {
    let dist = (b.0 - a.0).hypot(b.1 - a.1);
    let c = ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0 - dist * 0.22);
    // Keep the ends clear of the dots, so the arrowhead shows.
    let toward = |from: (f64, f64), to: (f64, f64), by: f64| {
        let d = (to.0 - from.0).hypot(to.1 - from.1).max(0.001);
        (
            from.0 + (to.0 - from.0) / d * by,
            from.1 + (to.1 - from.1) / d * by,
        )
    };
    let a2 = toward(a, c, 11.0);
    let b2 = toward(b, c, 13.0);
    let tone = crate::map::Tone::of_cell(peer.state, peer.level).unwrap_or(Tone::Healthy);
    let l = peer_look(peer);
    let (src, dst) = match model.direction {
        Direction::From => (
            model.selected.as_deref().unwrap_or_default(),
            peer.metro.as_str(),
        ),
        Direction::To => (
            peer.metro.as_str(),
            model.selected.as_deref().unwrap_or_default(),
        ),
    };
    let data_level = l
        .level
        .map(|v| format!(r#" data-level="{v}""#))
        .unwrap_or_default();
    let d = format!(
        "M{:.1} {:.1} Q{:.1} {:.1} {:.1} {:.1}",
        a2.0, a2.1, c.0, c.1, b2.0, b2.1
    );
    if tone == Tone::Unreachable {
        // A pale casing, so the dark colour shows on the blue.
        let _ = write!(out, r#"<path class="casing" d="{d}"/>"#);
    }
    let _ = write!(
        out,
        r#"<path class="arc {}" d="{d}" marker-end="url(#head)" data-peer="{}" data-src="{}" data-dst="{}" data-state="{}"{data_level}><title>{}</title></path>"#,
        peer_class(peer),
        esc(&peer.metro),
        esc(src),
        esc(dst),
        l.state,
        esc(&format!("{src} to {dst}: {}", l.label)),
    );
}

fn dot(out: &mut String, m: &MapMetro, x: f64, y: f64, selected: bool, links: &Links) {
    let fill = tone_look(m.fill);
    let data_ring = m
        .ring
        .map(|r| format!(r#" data-ring="{}""#, tone_name(r)))
        .unwrap_or_default();
    let _ = write!(
        out,
        r#"<a class="dot {}{}" href="{}" data-metro="{}" data-fill="{}"{data_ring} data-sick="{}"{}><title>{}</title>"#,
        tone_class(m.fill),
        if selected { " selected" } else { "" },
        esc(&links.select(&m.metro)),
        esc(&m.metro),
        tone_name(m.fill),
        m.sick,
        if selected {
            r#" aria-current="true""#
        } else {
            ""
        },
        esc(&metro_title(m)),
    );
    let _ = write!(
        out,
        r#"<circle class="hit" cx="{x:.1}" cy="{y:.1}" r="15"/>"#
    );
    if let Some(ring) = m.ring {
        let rl = tone_look(ring);
        let _ = write!(
            out,
            r#"<circle class="ring {}" cx="{x:.1}" cy="{y:.1}" r="11"/><text class="ringglyph {}" x="{:.1}" y="{:.1}">{}</text>"#,
            tone_class(ring),
            tone_class(ring),
            x + 9.0,
            y - 9.0,
            rl.icon
        );
    }
    if selected {
        let _ = write!(
            out,
            r#"<circle class="selring" cx="{x:.1}" cy="{y:.1}" r="15"/>"#
        );
    }
    let r = if selected { 9.0 } else { 7.0 };
    let _ = write!(
        out,
        r#"<circle class="fill" cx="{x:.1}" cy="{y:.1}" r="{r}"/>"#
    );
    if m.fill != Tone::Healthy {
        let _ = write!(
            out,
            r#"<text class="glyph" x="{x:.1}" y="{:.1}" text-anchor="middle">{}</text>"#,
            y + 3.5,
            fill.icon
        );
    }
    out.push_str("</a>");
}

fn tone_name(t: Tone) -> &'static str {
    match t {
        Tone::Healthy => "healthy",
        Tone::Stale => "stale",
        Tone::Yellow => "yellow",
        Tone::Red => "red",
        Tone::Unreachable => "unreachable",
    }
}

fn side(out: &mut String, model: &MapModel, selected: Option<&MapMetro>, links: &Links) {
    let Some(sel) = selected else {
        out.push_str(
            r#"<aside class="side"><p>No Probes are configured, so there is nothing to show.</p></aside>"#,
        );
        return;
    };
    let _ = write!(
        out,
        r#"<aside class="side" data-selected="{}" data-direction="{}"><p class="sub">{}</p><h2>{}{}</h2>"#,
        esc(&sel.metro),
        dir_name(model.direction),
        match model.direction {
            Direction::From => "Pings from",
            Direction::To => "Pings to",
        },
        esc(&sel.name),
        if sel.name == sel.metro {
            String::new()
        } else {
            format!(r#" <span class="mid">{}</span>"#, esc(&sel.metro))
        },
    );
    let dirs = [
        (Direction::From, format!("From {}", sel.metro)),
        (Direction::To, format!("To {}", sel.metro)),
    ]
    .map(|(d, text)| {
        (
            text,
            links.to(model.family, model.protocol, Some(&sel.metro), d),
            d == model.direction,
        )
    });
    let items: Vec<(&str, String, bool)> = dirs
        .iter()
        .map(|(t, h, c)| (t.as_str(), h.clone(), *c))
        .collect();
    switch(out, "Direction", &items);

    // The selected Metro's own health, in words.
    let fill = tone_look(sel.fill);
    let _ = write!(
        out,
        r#"<p class="health {}" data-fill="{}"><span class="ico" aria-hidden="true">{}</span>Metro health: {}"#,
        tone_class(sel.fill),
        tone_name(sel.fill),
        fill.icon,
        match sel.fill {
            Tone::Healthy => "Healthy".to_string(),
            Tone::Stale => "Stale, no fresh results from this Metro".to_string(),
            _ => format!(
                "sick, {} ({} of {} Pairs bad)",
                fill.label, sel.bad_pairs, sel.pairs
            ),
        }
    );
    if let Some(ring) = sel.ring {
        let _ = write!(
            out,
            "; ring: {} of {} Pairs bad, worst {}",
            sel.bad_pairs,
            sel.pairs,
            tone_look(ring).label
        );
    }
    out.push_str("</p>");

    // Counts per state.
    out.push_str(r#"<div class="counts">"#);
    for t in [
        Tone::Unreachable,
        Tone::Red,
        Tone::Yellow,
        Tone::Stale,
        Tone::Healthy,
    ] {
        let n = model
            .peers
            .iter()
            .filter(|p| crate::map::Tone::of_cell(p.state, p.level) == Some(t))
            .count();
        if n > 0 {
            let l = tone_look(t);
            let _ = write!(
                out,
                r#"<span class="chip {}" data-count="{}"><span class="ico" aria-hidden="true">{}</span>{n} {}</span>"#,
                tone_class(t),
                tone_name(t),
                l.icon,
                l.label
            );
        }
    }
    out.push_str("</div>");
    if sel.fill == Tone::Stale && model.direction == Direction::From {
        let _ = write!(
            out,
            r#"<p class="note">No fresh results from {0}. Switch to <b>To {0}</b> to see what the other Probes measure towards it.</p>"#,
            esc(&sel.metro)
        );
    }

    // The bars.
    let scale = model
        .peers
        .iter()
        .flat_map(|p| [p.p50_ms, p.baseline_ms])
        .flatten()
        .fold(0.0_f64, f64::max);
    out.push_str(
        r#"<p class="cap">p50 by peer, nearest first. The tick is the Baseline.</p><ol class="peers">"#,
    );
    for p in &model.peers {
        let l = peer_look(p);
        let (src, dst) = match model.direction {
            Direction::From => (sel.metro.as_str(), p.metro.as_str()),
            Direction::To => (p.metro.as_str(), sel.metro.as_str()),
        };
        let data_level = l
            .level
            .map(|v| format!(r#" data-level="{v}""#))
            .unwrap_or_default();
        let _ = write!(
            out,
            r#"<li><a class="peer {}" href="{}" data-peer="{}" data-state="{}"{data_level}><span class="pid">{}</span><span class="track">"#,
            peer_class(p),
            esc(&links.select(&p.metro)),
            esc(&p.metro),
            l.state,
            esc(&p.metro),
        );
        match (p.state, p.p50_ms) {
            (CellState::Unreachable, _) => out.push_str(r#"<span class="fill full"></span>"#),
            (_, Some(v)) if scale > 0.0 => {
                let _ = write!(
                    out,
                    r#"<span class="fill" style="width:{:.1}%"></span>"#,
                    (v / scale * 100.0).max(1.0)
                );
            }
            _ => {}
        }
        if let Some(b) = p.baseline_ms
            && scale > 0.0
        {
            let _ = write!(
                out,
                r#"<span class="tick" title="Baseline {} ms" style="left:{:.1}%"></span>"#,
                ms(b),
                b / scale * 100.0
            );
        }
        let value = match (p.state, p.p50_ms) {
            (CellState::Unreachable, _) => "none answered".to_string(),
            (_, Some(v)) => format!("{} ms", ms(v)),
            _ => String::new(),
        };
        let _ = write!(
            out,
            r#"</span><span class="val"><span class="ico" aria-hidden="true">{}</span><span class="p50">{}</span><span class="state">{}</span></span></a><a class="pairlink" href="{}" data-src="{}" data-dst="{}" aria-label="Pair {} to {}" title="Pair {} to {}">Pair</a></li>"#,
            l.icon,
            esc(&value),
            l.label,
            esc(&crate::pair::pair_url(
                src,
                dst,
                model.family,
                model.protocol,
                &links.keep_window
            )),
            esc(src),
            esc(dst),
            esc(src),
            esc(dst),
            esc(src),
            esc(dst),
        );
    }
    out.push_str("</ol>");
    out.push_str("</aside>");
}

/// Every Metro as a link, grouped by continent: the keyboard and screen
/// reader route to select a Metro, and where Metros that are not drawn are
/// listed.
fn metro_list(out: &mut String, model: &MapModel, links: &Links) {
    out.push_str(r#"<section class="metro-list" aria-label="Metros">"#);
    let mut current: Option<&Option<String>> = None;
    for m in &model.metros {
        if current != Some(&m.continent) {
            if current.is_some() {
                out.push_str("</ul></div>");
            }
            let _ = write!(
                out,
                r#"<div class="cgroup"><h3>{}</h3><ul>"#,
                esc(m.continent.as_deref().unwrap_or("Other"))
            );
            current = Some(&m.continent);
        }
        let fill = tone_look(m.fill);
        let selected = model.selected.as_deref() == Some(m.metro.as_str());
        let mut notes = Vec::new();
        if m.sick {
            notes.push(format!("sick: {} of {} Pairs bad", m.bad_pairs, m.pairs));
        } else if let Some(r) = m.ring {
            notes.push(format!(
                "ring, {} ({} of {} Pairs bad)",
                tone_look(r).label,
                m.bad_pairs,
                m.pairs
            ));
        }
        if m.fill == Tone::Stale {
            notes.push("stale".into());
        }
        if !m.drawn {
            notes.push("not drawn, no coordinates".into());
        }
        let _ = write!(
            out,
            r#"<li><a class="mchip {}{}{}" href="{}" data-metro="{}" data-fill="{}"{}><span class="ico" aria-hidden="true">{}</span><b>{}</b>{}{}</a></li>"#,
            tone_class(m.fill),
            if m.drawn { "" } else { " undrawn" },
            if selected { " selected" } else { "" },
            esc(&links.select(&m.metro)),
            esc(&m.metro),
            tone_name(m.fill),
            m.ring
                .map(|r| format!(r#" data-ring="{}""#, tone_name(r)))
                .unwrap_or_default(),
            fill.icon,
            esc(&m.metro),
            if m.name == m.metro {
                String::new()
            } else {
                format!(" {}", esc(&m.name))
            },
            if notes.is_empty() {
                String::new()
            } else {
                format!(r#" <span class="why">({})</span>"#, esc(&notes.join("; ")))
            },
        );
    }
    if current.is_some() {
        out.push_str("</ul></div>");
    }
    out.push_str("</section>");
}

#[cfg(test)]
mod base_map_tests {
    use super::{WORLD_LAND, project};

    /// The land path's rings as points (`M x y l dx dy ... z`, the first point absolute).
    fn rings() -> Vec<Vec<(f64, f64)>> {
        let mut out = Vec::new();
        for sub in WORLD_LAND.split('M').filter(|s| !s.is_empty()) {
            let sub = sub.trim_end_matches('z');
            let (start, rest) = sub.split_once('l').expect("a ring has a line part");
            let nums = |s: &str| -> Vec<f64> {
                s.split_whitespace()
                    .map(|n| n.parse().expect("a number"))
                    .collect()
            };
            let s = nums(start);
            let mut p = (s[0], s[1]);
            let mut ring = vec![p];
            for d in nums(rest).chunks(2) {
                p = (p.0 + d[0], p.1 + d[1]);
                ring.push(p);
            }
            out.push(ring);
        }
        out
    }

    /// Even-odd fill, as the page draws it (`fill-rule: evenodd`).
    fn is_land(x: f64, y: f64, rings: &[Vec<(f64, f64)>]) -> bool {
        let mut inside = false;
        for ring in rings {
            for (i, a) in ring.iter().enumerate() {
                let b = ring[(i + 1) % ring.len()];
                if (a.1 > y) != (b.1 > y) && x < (b.0 - a.0) * (y - a.1) / (b.1 - a.1) + a.0 {
                    inside = !inside;
                }
            }
        }
        inside
    }

    #[test]
    fn the_land_path_is_well_formed_and_inside_the_view_box() {
        let rings = rings();
        assert!(rings.len() > 100, "{} rings", rings.len());
        for (x, y) in rings.iter().flatten() {
            assert!(
                (-10.0..=1010.0).contains(x) && (-10.0..=510.0).contains(y),
                "{x} {y}"
            );
        }
    }

    #[test]
    fn known_places_are_land_and_open_ocean_is_sea_in_the_dots_own_projection() {
        let rings = rings();
        let at = |lat, lon| {
            let (x, y) = project(lat, lon);
            is_land(x, y, &rings)
        };
        for (name, lat, lon) in [
            ("Trenton, NJ (near ewr)", 40.2, -74.7),
            ("Atlanta (atl)", 33.7, -84.4),
            ("Chicago (ord)", 41.9, -87.6),
            ("Frankfurt (fra)", 50.1, 8.7),
            ("central Honshu (nrt)", 36.0, 138.0),
            ("inland New South Wales (syd)", -33.0, 148.0),
            ("Johannesburg (jnb)", -26.2, 28.0),
            ("Sao Paulo (sao)", -23.5, -46.6),
            ("Delhi (del)", 28.6, 77.2),
            ("Chukotka, past the antimeridian", 67.0, 175.0),
        ] {
            assert!(at(lat, lon), "{name} should be land");
        }
        for (name, lat, lon) in [
            ("mid Atlantic", 30.0, -40.0),
            ("mid Pacific", 0.0, -150.0),
            ("Indian Ocean", -20.0, 80.0),
            ("Gulf of Guinea", 0.0, 0.0),
        ] {
            assert!(!at(lat, lon), "{name} should be sea");
        }
    }
}
