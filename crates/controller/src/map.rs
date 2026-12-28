//! The Map model: what `GET /api/map` returns and the Map page renders.
//!
//! It is derived from the [`Matrix`] of the same Mesh, protocol and Window,
//! so a Pair has the same state here as in the Matrix.
//!
//! `GET /api/map?family=ipv4&protocol=tcp&metro=fra&dir=from` (all optional;
//! `family`, `protocol`, `window` and `at` as for the Matrix, see
//! [`crate::navigation`]; `metro` is the selected Metro, by id; `dir` is
//! `from` (Pairs from it, the default) or `to` (Pairs to it)):
//!
//! ```json
//! {
//!   "family": "ipv4", "protocol": "tcp", "window_start": 1766102400,
//!   "direction": "from", "selected": "fra",
//!   "metros": [
//!     { "metro": "ams", "name": "Amsterdam", "continent": "Europe",
//!       "latitude": 52.3676, "longitude": 4.9041, "drawn": true,
//!       "fill": "healthy", "ring": "yellow",
//!       "sick": false, "bad_pairs": 1, "pairs": 4 },
//!     { "metro": "lab1", "name": "lab1", "continent": null,
//!       "latitude": null, "longitude": null, "drawn": false,
//!       "fill": "healthy", "ring": null,
//!       "sick": false, "bad_pairs": 0, "pairs": 4 }
//!   ],
//!   "undrawn": ["lab1"],
//!   "peers": [
//!     { "metro": "ams", "name": "Amsterdam", "state": "degraded", "level": "yellow",
//!       "p50_ms": 30.28, "baseline_ms": 19.978, "sent": 60, "answered": 60,
//!       "drawn": true }
//!   ]
//! }
//! ```
//!
//! - `metros`: every Metro of the Mesh in the order of the Matrix (grouped
//!   by continent, alphabetical within each, see [`crate::order`]).
//! - **Position:** a Metro's `latitude` and `longitude` come from its
//!   Inventory entry (`[[fleet.metros]]` or its CSV row), else from the table of public regions the
//!   Controller ships ([`crate::coordinates`]). A Metro with neither is in
//!   `metros` with `drawn: false` and null coordinates, and its id is in
//!   `undrawn`: it is listed and reported, not drawn.
//! - **Health** (`fill` and `ring`, each `healthy`, `yellow`, `red`,
//!   `unreachable` or `stale`; `ring` is also null):
//!   - A Pair is *bad* when it is Unreachable or Degraded (yellow or red).
//!     Stale and no-data Pairs are not bad. `pairs` counts the Metro's Pairs
//!     in the Mesh, both directions (`2 * (peers)` in a complete Mesh) and
//!     `bad_pairs` the bad ones among them.
//!   - A Metro is **sick** when `bad_pairs * 100 >= 30 * pairs` (30% or
//!     more of its Pairs are bad).
//!   - `fill` is the Metro's own health: `stale` when the Controller has no
//!     Window from it (its Pairs' state is unknown); else, if it is sick,
//!     the worst state among its bad Pairs (`unreachable` over `red` over
//!     `yellow`); else `healthy`.
//!   - `ring` is set only on a Metro that is not sick and not stale: the
//!     worst state among its bad Pairs with Metros that are *not* sick,
//!     because a sick peer already explains those. Null if there are none.
//! - `selected`: the Metro asked for. By default the one in the worst
//!   health (the worst of its `fill` and `ring`, then the most bad Pairs,
//!   then Matrix display order), or the first Metro when all are healthy. Null only
//!   when there are no Metros.
//! - `peers`: one per other Metro, from the Pairs of `selected`: its
//!   outbound Pairs for `direction` `from`, its inbound ones for `to`.
//!   `state`, `level`, `p50_ms`, `baseline_ms`, `sent` and `answered` are
//!   those of that Pair's Matrix cell. Nearest first: by Baseline (else
//!   p50), then by distance, then in Matrix display order. `drawn` says an arc is
//!   drawn to it: both Metros have positions and the Pair has a state
//!   (healthy, degraded, unreachable or stale).

use std::collections::HashMap;

use pingmesh_export::{Family, Protocol};
use serde::{Deserialize, Serialize};

use crate::matrix::{CellState, Matrix, MatrixCell};
use crate::state::Level;

/// Which Pairs of the selected Metro the Map shows.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// Pairs from the selected Metro: its Probe pings the others.
    #[default]
    From,
    /// Pairs to the selected Metro: the others ping its Probe.
    To,
}

/// A Metro's health, or a Pair's state, in one word. Ordered by severity.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    Healthy,
    Stale,
    Yellow,
    Red,
    Unreachable,
}

impl Tone {
    /// The tone of a Pair state, if it is one that has a colour.
    pub fn of_cell(state: CellState, level: Option<Level>) -> Option<Tone> {
        match state {
            CellState::Healthy => Some(Tone::Healthy),
            CellState::Stale => Some(Tone::Stale),
            CellState::Unreachable => Some(Tone::Unreachable),
            CellState::Degraded => Some(match level {
                Some(Level::Red) => Tone::Red,
                _ => Tone::Yellow,
            }),
            CellState::NoData | CellState::NotApplicable => None,
        }
    }

    /// Unreachable, red or yellow: a Pair in this tone is *bad*.
    pub fn is_bad(self) -> bool {
        self >= Tone::Yellow
    }
}

/// What the Controller knows about a Metro that the Matrix does not carry.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MetroInfo {
    pub metro: String,
    pub name: String,
    pub continent: Option<String>,
    /// (latitude, longitude), if it has coordinates.
    pub position: Option<(f64, f64)>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MapModel {
    pub family: Family,
    pub protocol: Protocol,
    /// Start of the Window shown, Unix seconds.
    pub window_start: i64,
    pub direction: Direction,
    pub selected: Option<String>,
    pub metros: Vec<MapMetro>,
    /// Metros listed but not drawn: they have no coordinates.
    pub undrawn: Vec<String>,
    pub peers: Vec<MapPeer>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MapMetro {
    pub metro: String,
    pub name: String,
    pub continent: Option<String>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    /// Has coordinates, so the Map draws it.
    pub drawn: bool,
    /// The Metro's own health.
    pub fill: Tone,
    /// Some bad Pairs that no sick Metro explains.
    pub ring: Option<Tone>,
    pub sick: bool,
    pub bad_pairs: u32,
    pub pairs: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MapPeer {
    pub metro: String,
    pub name: String,
    pub state: CellState,
    pub level: Option<Level>,
    pub p50_ms: Option<f64>,
    pub baseline_ms: Option<f64>,
    pub sent: u32,
    pub answered: u32,
    /// An arc to this peer is drawn.
    pub drawn: bool,
}

/// A Metro's Pairs (with the other Metro) and how many of them are bad.
type Stats<'a> = (Vec<(&'a str, &'a MatrixCell)>, u32);

/// A Metro is sick when this share (percent) of its Pairs are bad.
const SICK_PERCENT: u32 = 30;

/// Great-circle distance in km between two (latitude, longitude) points in
/// degrees (haversine, Earth radius 6371 km).
pub(crate) fn distance_km(a: (f64, f64), b: (f64, f64)) -> f64 {
    let (la1, lo1, la2, lo2) = (
        a.0.to_radians(),
        a.1.to_radians(),
        b.0.to_radians(),
        b.1.to_radians(),
    );
    let h = ((la2 - la1) / 2.0).sin().powi(2)
        + la1.cos() * la2.cos() * ((lo2 - lo1) / 2.0).sin().powi(2);
    2.0 * 6371.0 * h.sqrt().asin()
}

impl MapModel {
    /// The Map of `matrix`. `metros` describes every Metro of the Matrix
    /// (any order); `selected` is checked by the caller.
    pub(crate) fn build(
        matrix: &Matrix,
        metros: &[MetroInfo],
        selected: Option<&str>,
        direction: Direction,
    ) -> MapModel {
        let info = |id: &str| metros.iter().find(|m| m.metro == id);
        let cells: HashMap<(&str, &str), &MatrixCell> = matrix
            .rows
            .iter()
            .flat_map(|r| {
                r.cells
                    .iter()
                    .map(move |c| ((r.source.as_str(), c.destination.as_str()), c))
            })
            .collect();
        let tone_of = |c: &MatrixCell| Tone::of_cell(c.state, c.level);
        // Every Pair of the Mesh that involves `m`, with the other Metro.
        let pairs_of = |m: &str| -> Vec<(&str, &MatrixCell)> {
            matrix
                .probes
                .iter()
                .filter(|o| o.as_str() != m)
                .flat_map(|o| {
                    [
                        (o.as_str(), cells[&(m, o.as_str())]),
                        (o.as_str(), cells[&(o.as_str(), m)]),
                    ]
                })
                .filter(|(_, c)| c.state != CellState::NotApplicable)
                .collect()
        };
        let stats: HashMap<&str, Stats> = matrix
            .probes
            .iter()
            .map(|m| {
                let pairs = pairs_of(m);
                let bad = pairs
                    .iter()
                    .filter(|(_, c)| tone_of(c).is_some_and(Tone::is_bad))
                    .count() as u32;
                (m.as_str(), (pairs, bad))
            })
            .collect();
        let sick: HashMap<&str, bool> = stats
            .iter()
            .map(|(m, (pairs, bad))| {
                (
                    *m,
                    !pairs.is_empty() && bad * 100 >= SICK_PERCENT * pairs.len() as u32,
                )
            })
            .collect();
        let worst = |it: &mut dyn Iterator<Item = Tone>| it.filter(|t| t.is_bad()).max();

        let map_metros: Vec<MapMetro> = matrix
            .probes
            .iter()
            .map(|m| {
                let (pairs, bad) = &stats[m.as_str()];
                let source_is_stale = matrix
                    .probes
                    .iter()
                    .filter(|o| *o != m)
                    .any(|o| cells[&(m.as_str(), o.as_str())].state == CellState::Stale);
                let is_sick = sick[m.as_str()];
                let (fill, ring) = if source_is_stale {
                    (Tone::Stale, None)
                } else if is_sick {
                    let t = worst(&mut pairs.iter().filter_map(|(_, c)| tone_of(c)));
                    (t.unwrap_or(Tone::Healthy), None)
                } else {
                    let t = worst(
                        &mut pairs
                            .iter()
                            .filter(|(o, _)| !sick[*o])
                            .filter_map(|(_, c)| tone_of(c)),
                    );
                    (Tone::Healthy, t)
                };
                let meta = info(m);
                let position = meta.and_then(|i| i.position);
                MapMetro {
                    metro: m.clone(),
                    name: meta.map_or_else(|| m.clone(), |i| i.name.clone()),
                    continent: meta.and_then(|i| i.continent.clone()),
                    latitude: position.map(|p| p.0),
                    longitude: position.map(|p| p.1),
                    drawn: position.is_some(),
                    fill,
                    ring,
                    sick: is_sick,
                    bad_pairs: *bad,
                    pairs: pairs.len() as u32,
                }
            })
            .collect();

        // The default selection: the Metro in the worst health.
        let selected = selected.map(str::to_string).or_else(|| {
            map_metros
                .iter()
                .enumerate()
                .max_by_key(|(i, m)| {
                    (
                        m.fill.max(m.ring.unwrap_or(Tone::Healthy)),
                        m.bad_pairs,
                        std::cmp::Reverse(*i),
                    )
                })
                .map(|(_, m)| m.metro.clone())
        });

        let mut peers: Vec<(f64, f64, usize, MapPeer)> = Vec::new();
        if let Some(sel) = &selected {
            let sel_pos = map_metros
                .iter()
                .find(|m| &m.metro == sel)
                .and_then(|m| m.latitude.zip(m.longitude));
            for (i, other) in map_metros
                .iter()
                .enumerate()
                .filter(|(_, m)| &m.metro != sel)
            {
                let cell = match direction {
                    Direction::From => cells[&(sel.as_str(), other.metro.as_str())],
                    Direction::To => cells[&(other.metro.as_str(), sel.as_str())],
                };
                let other_pos = other.latitude.zip(other.longitude);
                let drawn = sel_pos.is_some()
                    && other_pos.is_some()
                    && Tone::of_cell(cell.state, cell.level).is_some();
                let distance = sel_pos
                    .zip(other_pos)
                    .map_or(f64::INFINITY, |(a, b)| distance_km(a, b));
                peers.push((
                    cell.baseline_ms.or(cell.p50_ms).unwrap_or(f64::INFINITY),
                    distance,
                    i,
                    MapPeer {
                        metro: other.metro.clone(),
                        name: other.name.clone(),
                        state: cell.state,
                        level: cell.level,
                        p50_ms: cell.p50_ms,
                        baseline_ms: cell.baseline_ms,
                        sent: cell.sent,
                        answered: cell.answered,
                        drawn,
                    },
                ));
            }
        }
        peers.sort_by(|a, b| {
            a.0.total_cmp(&b.0)
                .then(a.1.total_cmp(&b.1))
                .then(a.2.cmp(&b.2))
        });

        MapModel {
            family: matrix.family,
            protocol: matrix.protocol,
            window_start: matrix.window_start,
            direction,
            selected,
            undrawn: map_metros
                .iter()
                .filter(|m| !m.drawn)
                .map(|m| m.metro.clone())
                .collect(),
            metros: map_metros,
            peers: peers.into_iter().map(|p| p.3).collect(),
        }
    }
}

/// Why a Map could not be built.
#[derive(Debug)]
pub enum MapError {
    /// `metro` names no Probe.
    UnknownMetro(String),
    Failed(anyhow::Error),
}

impl std::fmt::Display for MapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MapError::UnknownMetro(m) => write!(f, "there is no Metro {m:?}"),
            MapError::Failed(_) => write!(f, "could not build the map"),
        }
    }
}

impl std::error::Error for MapError {}

impl crate::Controller {
    /// The Map of one Mesh and protocol in the Window at `window_start`,
    /// with `selected` (default: the Metro in the worst health) and the
    /// direction of its Pairs.
    pub async fn map_at(
        &self,
        family: Family,
        protocol: Protocol,
        window_start: i64,
        selected: Option<&str>,
        direction: Direction,
    ) -> Result<MapModel, MapError> {
        let matrix = self
            .matrix_at(family, protocol, window_start)
            .await
            .map_err(MapError::Failed)?;
        if let Some(sel) = selected
            && !matrix.probes.iter().any(|p| p == sel)
        {
            return Err(MapError::UnknownMetro(sel.to_string()));
        }
        Ok(MapModel::build(
            &matrix,
            &self.metro_infos(),
            selected,
            direction,
        ))
    }

    /// Name, continent and position of every Probe's Metro.
    fn metro_infos(&self) -> Vec<MetroInfo> {
        let metros = self.inventory_metros();
        self.probes()
            .into_iter()
            .map(|p| {
                let configured = metros.iter().find(|m| m.id == p.metro);
                MetroInfo {
                    name: configured.map_or_else(|| p.metro.clone(), |m| m.name.clone()),
                    continent: p
                        .continent
                        .as_deref()
                        .and_then(crate::order::trimmed_continent)
                        .map(str::to_string),
                    position: match configured {
                        Some(m) => crate::coordinates::position_of(m),
                        None => crate::coordinates::public_region(&p.metro),
                    },
                    metro: p.metro,
                }
            })
            .collect()
    }
}
