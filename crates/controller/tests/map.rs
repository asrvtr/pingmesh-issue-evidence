//! Seam 2: the Map view (ticket 17), observed over HTTP through its JSON
//! (`/api/map`) and its HTML (`/map`), next to the Matrix JSON it must agree
//! with. Fake Agents, a manual clock and real ClickHouse.
//!
//! Worked scenario. The mesh has Metros in the order below, and the Pair
//! between Metros `i` and `j` has a Baseline of `10 ms * (1 + |i - j|)` in
//! both directions (20 ms for neighbours, up to 50 ms; every Pair has an
//! hour-old Window at that RTT, so it has a Baseline). In the current Window
//! a Pair is either at its Baseline, or:
//!
//! - **yellow:** Baseline + 7 ms (yellow limit: Baseline + max(10%, 5 ms),
//!   red limit: Baseline + max(25%, 15 ms); for Baselines of 20 to 50 ms the
//!   limits are 25 to 55 ms and 35 to 65 ms, and +7 ms is over the first
//!   and under the second);
//! - **red:** Baseline + 20 ms (over the red limit for every Baseline here);
//! - **down:** every Ping lost (Unreachable).
//!
//! With `n` Metros a Metro has `2 * (n - 1)` Pairs, and it is sick when 30%
//! or more of them are bad (Unreachable or Degraded): 3 of 8 for the five
//! Metros below, 3 of 10 for six.

mod support;

use pingmesh_export::{PairWindow, Window};
use scraper::{Html, Selector};
use serde_json::Value;
use support::*;

#[derive(Clone, Copy)]
enum Kind {
    Yellow,
    Red,
    Down,
}

const FIVE: [&str; 5] = ["ams", "fra", "sjc", "nrt", "sgp"];
const SIX: [&str; 6] = ["ams", "fra", "lhr", "sjc", "nrt", "sgp"];

fn base_ms(metros: &[&str], a: &str, b: &str) -> f64 {
    let pos = |m: &str| metros.iter().position(|x| *x == m).unwrap() as i64;
    10.0 * (1 + (pos(a) - pos(b)).abs()) as f64
}

/// A running mesh: every Metro in `metros` pings every other at its
/// Baseline, except the Pairs `bad` names, and the Metros in `silent`,
/// whose Agents never answer a pull. Returns the Controller and the
/// current Window.
async fn mesh(
    metros: &[&str],
    bad: &[(&str, &str, Kind)],
    silent: &[&str],
) -> (TestController, i64) {
    let w = recent_window_start();
    let c = TestController::start(metros, ManualClock::at(shown_from(w))).await;
    for src in metros.iter().filter(|m| !silent.contains(m)) {
        let history: Vec<PairWindow> = metros
            .iter()
            .filter(|d| *d != src)
            .map(|d| answered(d, &times(10, base_ms(metros, src, d))))
            .collect();
        let now: Vec<PairWindow> = metros
            .iter()
            .filter(|d| *d != src)
            .map(|d| {
                let base = base_ms(metros, src, d);
                match bad.iter().find(|(s, t, _)| s == src && t == d) {
                    None => answered(d, &times(10, base)),
                    Some((_, _, Kind::Yellow)) => answered(d, &times(10, base + 7.0)),
                    Some((_, _, Kind::Red)) => answered(d, &times(10, base + 20.0)),
                    Some((_, _, Kind::Down)) => unanswered(d, 10),
                }
            })
            .collect();
        let windows: Vec<Window> = vec![window(src, w - 3600, history), window(src, w, now)];
        c.transport.serve(src, export_stream(&windows, "x"));
    }
    c.collect().await;
    (c, w)
}

fn metro_json<'a>(map: &'a Value, id: &str) -> &'a Value {
    map["metros"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["metro"] == id)
        .unwrap_or_else(|| panic!("no Metro {id} in {map}"))
}

fn peer<'a>(map: &'a Value, id: &str) -> &'a Value {
    map["peers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["metro"] == id)
        .unwrap_or_else(|| panic!("no peer {id} in {map}"))
}

/// (fill, ring) of a Metro as the JSON says; "" for no ring.
fn health(map: &Value, id: &str) -> (String, String) {
    let m = metro_json(map, id);
    (
        m["fill"].as_str().unwrap().to_string(),
        m["ring"].as_str().unwrap_or_default().to_string(),
    )
}

fn healths(map: &Value, ids: &[&str]) -> Vec<(String, String)> {
    ids.iter().map(|id| health(map, id)).collect()
}

fn hr(fill: &str, ring: &str) -> (String, String) {
    (fill.to_string(), ring.to_string())
}

fn sel(css: &str) -> Selector {
    Selector::parse(css).unwrap()
}

/// Every label on the page with its box (x0, y0, x1, y1), in view-box units.
fn label_boxes(page: &Html) -> Vec<(String, [f64; 4])> {
    page.select(&sel("text.label"))
        .map(|t| {
            let b: Vec<f64> = t
                .value()
                .attr("data-box")
                .unwrap()
                .split(' ')
                .map(|v| v.parse().unwrap())
                .collect();
            (
                t.value().attr("data-metro").unwrap().to_string(),
                [b[0], b[1], b[2], b[3]],
            )
        })
        .collect()
}

fn assert_no_label_overlaps(page: &Html, context: &str) {
    let labels = label_boxes(page);
    let hit = |a: [f64; 4], b: [f64; 4]| a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3];
    for (i, (m, a)) in labels.iter().enumerate() {
        for (n, b) in &labels[i + 1..] {
            assert!(
                !hit(*a, *b),
                "{context}: labels {m} and {n} overlap: {a:?} {b:?}"
            );
        }
    }
}

// ------------------------------------------------------------ the model

#[tokio::test]
async fn a_probe_degraded_on_all_its_pairs_is_the_only_filled_dot_and_gives_its_peers_no_ring() {
    // ams is red towards everyone: 4 of its 8 Pairs are bad (50%).
    let bad: Vec<_> = ["fra", "sjc", "nrt", "sgp"]
        .into_iter()
        .map(|d| ("ams", d, Kind::Red))
        .collect();
    let (c, _) = mesh(&FIVE, &bad, &[]).await;

    let map = c.get_json("/api/map").await;

    assert_eq!(health(&map, "ams"), hr("red", ""));
    assert_eq!(metro_json(&map, "ams")["sick"], true);
    assert_eq!(metro_json(&map, "ams")["bad_pairs"], 4);
    assert_eq!(metro_json(&map, "ams")["pairs"], 8);
    // Each peer has one bad Pair (ams -> it), which sick ams explains: a
    // filled dot is not hers, and no ring either.
    assert_eq!(
        healths(&map, &["fra", "sjc", "nrt", "sgp"]),
        vec![hr("healthy", ""); 4]
    );
    assert_eq!(metro_json(&map, "fra")["bad_pairs"], 1);
    assert_eq!(metro_json(&map, "fra")["sick"], false);
    // The Matrix agrees those Pairs are red.
    let matrix = c.matrix().await;
    assert_eq!(cell(&matrix, "ams", "fra")["level"], "red");
    // Nothing was drawn wrong in the page either.
    let (html, _) = c.get_text("/map").await;
    let page = Html::parse_document(&html);
    let fills: Vec<(String, String)> = page
        .select(&sel("svg a.dot"))
        .map(|d| {
            (
                d.value().attr("data-metro").unwrap().to_string(),
                d.value().attr("data-fill").unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(fills.iter().filter(|(_, f)| f != "healthy").count(), 1);
    assert!(fills.contains(&("ams".to_string(), "red".to_string())));
    assert_eq!(page.select(&sel("svg a.dot[data-ring]")).count(), 0);
}

#[tokio::test]
async fn the_dot_fill_is_the_worst_state_among_a_sick_metros_bad_pairs() {
    // Of sgp's 8 Pairs: one unreachable, one red, one yellow, and (inbound)
    // one yellow. 4 bad. Unreachable outranks red outranks yellow.
    let bad = [
        ("sgp", "ams", Kind::Down),
        ("sgp", "fra", Kind::Red),
        ("sgp", "sjc", Kind::Yellow),
        ("nrt", "sgp", Kind::Yellow),
    ];
    let (c, _) = mesh(&FIVE, &bad, &[]).await;

    let map = c.get_json("/api/map").await;

    assert_eq!(health(&map, "sgp"), hr("unreachable", ""));
    assert_eq!(metro_json(&map, "sgp")["bad_pairs"], 4);
    // Its peers' bad Pairs are all with sick sgp: no rings.
    assert_eq!(
        healths(&map, &["ams", "fra", "sjc", "nrt"]),
        vec![hr("healthy", ""); 4]
    );
}

#[tokio::test]
async fn a_single_bad_pair_unrelated_to_a_sick_metro_rings_both_its_ends_in_its_colour() {
    // fra -> sjc yellow, nrt -> sgp unreachable, fra -> nrt red. Nobody has
    // more than 2 bad Pairs of 8 (25%), so nobody is sick.
    let bad = [
        ("fra", "sjc", Kind::Yellow),
        ("nrt", "sgp", Kind::Down),
        ("fra", "nrt", Kind::Red),
    ];
    let (c, _) = mesh(&FIVE, &bad, &[]).await;

    let map = c.get_json("/api/map").await;

    assert_eq!(
        healths(&map, &FIVE),
        vec![
            hr("healthy", ""),            // ams: no bad Pair
            hr("healthy", "red"),         // fra: yellow and red -> the worst
            hr("healthy", "yellow"),      // sjc: only the yellow one
            hr("healthy", "unreachable"), // nrt: red and unreachable
            hr("healthy", "unreachable"), // sgp: the unreachable one
        ]
    );
    assert!(FIVE.iter().all(|m| metro_json(&map, m)["sick"] == false));

    // The HTML dots carry the same fill and ring.
    let (html, _) = c.get_text("/map").await;
    let page = Html::parse_document(&html);
    for m in FIVE {
        let dot = page
            .select(&sel(&format!(r#"svg a.dot[data-metro="{m}"]"#)))
            .next()
            .unwrap();
        let (fill, ring) = health(&map, m);
        assert_eq!(dot.value().attr("data-fill"), Some(fill.as_str()), "{m}");
        assert_eq!(
            dot.value().attr("data-ring").unwrap_or_default(),
            ring,
            "{m}"
        );
        // A ring is also drawn, and says what it is in words (the dot's
        // tooltip), not only by its colour.
        let rings = dot.select(&sel("circle.ring")).count();
        assert_eq!(rings, usize::from(!ring.is_empty()), "{m}");
        if !ring.is_empty() {
            let title = dot
                .select(&sel("title"))
                .next()
                .unwrap()
                .text()
                .collect::<String>();
            assert!(title.contains("bad Pairs"), "{title}");
            assert!(dot.select(&sel("text.ringglyph")).next().is_some());
        }
    }
}

#[tokio::test]
async fn a_metro_is_sick_at_exactly_30_percent_of_its_pairs_bad_and_not_below() {
    // Six Metros: 10 Pairs each. 2 bad = 20%: a ring. 3 bad = 30%: sick.
    let two = [("ams", "fra", Kind::Red), ("lhr", "ams", Kind::Red)];
    let (c, _) = mesh(&SIX, &two, &[]).await;
    let map = c.get_json("/api/map").await;
    assert_eq!(health(&map, "ams"), hr("healthy", "red"));
    assert_eq!(metro_json(&map, "ams")["bad_pairs"], 2);
    assert_eq!(metro_json(&map, "ams")["pairs"], 10);
    drop(c);

    let three = [
        ("ams", "fra", Kind::Red),
        ("lhr", "ams", Kind::Red),
        ("ams", "sjc", Kind::Red),
    ];
    let (c, _) = mesh(&SIX, &three, &[]).await;
    let map = c.get_json("/api/map").await;
    assert_eq!(health(&map, "ams"), hr("red", ""));
    assert_eq!(metro_json(&map, "ams")["sick"], true);
    // fra, lhr and sjc each have one bad Pair, with sick ams: nothing.
    assert_eq!(
        healths(&map, &["fra", "lhr", "sjc", "nrt", "sgp"]),
        vec![hr("healthy", ""); 5]
    );
}

#[tokio::test]
async fn a_bad_pair_between_two_healthy_metros_still_rings_when_a_third_is_sick() {
    // ams is sick (red to all four). Separately nrt -> sgp is yellow: that
    // is not explained by ams, so nrt and sgp ring.
    let mut bad: Vec<_> = ["fra", "sjc", "nrt", "sgp"]
        .into_iter()
        .map(|d| ("ams", d, Kind::Red))
        .collect();
    bad.push(("nrt", "sgp", Kind::Yellow));
    let (c, _) = mesh(&FIVE, &bad, &[]).await;

    let map = c.get_json("/api/map").await;

    assert_eq!(
        healths(&map, &FIVE),
        vec![
            hr("red", ""),
            hr("healthy", ""),
            hr("healthy", ""),
            hr("healthy", "yellow"),
            hr("healthy", "yellow"),
        ]
    );
}

#[tokio::test]
async fn a_metro_with_no_fresh_results_is_stale_and_its_pairs_are_not_counted_as_bad() {
    // ams's Agent was never pulled: its row is Stale. The others measure it
    // fine.
    let (c, _) = mesh(&FIVE, &[], &["ams"]).await;

    let from = c.get_json("/api/map?metro=ams&dir=from").await;
    let to = c.get_json("/api/map?metro=ams&dir=to").await;

    assert_eq!(health(&from, "ams"), hr("stale", ""));
    assert_eq!(
        healths(&from, &["fra", "sjc", "nrt", "sgp"]),
        vec![hr("healthy", ""); 4]
    );
    assert_eq!(metro_json(&from, "ams")["bad_pairs"], 0);
    // From a Stale Probe every peer's Pair is Stale, and is still drawn
    // (dashed in the page); to it they are measured and Healthy.
    for p in from["peers"].as_array().unwrap() {
        assert_eq!(p["state"], "stale", "{p}");
        assert_eq!(p["drawn"], true);
    }
    for p in to["peers"].as_array().unwrap() {
        assert_eq!(p["state"], "healthy", "{p}");
    }
    let (html, _) = c.get_text("/map?metro=ams&dir=from").await;
    let page = Html::parse_document(&html);
    let stale_arcs = page.select(&sel(r#"path.arc[data-state="stale"]"#)).count();
    assert_eq!(stale_arcs, 4);
    // The side list marks each peer and says why.
    assert!(html.contains("No fresh results from ams"), "{html}");
    for li in page.select(&sel("a.peer")) {
        assert_eq!(li.value().attr("data-state"), Some("stale"));
        assert!(li.text().collect::<String>().contains("Stale"));
    }
}

#[tokio::test]
async fn the_selected_metros_arcs_match_the_matrix_in_both_directions() {
    // sgp: to nrt yellow, to sjc down, to fra red; from ams yellow, from
    // fra down, from nrt red. 6 of its 8 Pairs are bad.
    let bad = [
        ("sgp", "nrt", Kind::Yellow),
        ("sgp", "sjc", Kind::Down),
        ("sgp", "fra", Kind::Red),
        ("ams", "sgp", Kind::Yellow),
        ("fra", "sgp", Kind::Down),
        ("nrt", "sgp", Kind::Red),
    ];
    let (c, _) = mesh(&FIVE, &bad, &[]).await;
    let matrix = c.matrix().await;

    for (dir, pair) in [
        (
            "from",
            (|peer: &str| ("sgp".to_string(), peer.to_string())) as fn(&str) -> (String, String),
        ),
        ("to", |peer: &str| (peer.to_string(), "sgp".to_string())),
    ] {
        let map = c.get_json(&format!("/api/map?metro=sgp&dir={dir}")).await;
        assert_eq!(map["selected"], "sgp");
        assert_eq!(map["direction"], dir);
        let peers = map["peers"].as_array().unwrap();
        assert_eq!(peers.len(), 4);
        for p in peers {
            let id = p["metro"].as_str().unwrap();
            let (src, dst) = pair(id);
            let m = cell(&matrix, &src, &dst);
            for k in [
                "state",
                "level",
                "p50_ms",
                "baseline_ms",
                "sent",
                "answered",
            ] {
                assert_eq!(p[k], m[k], "{dir} {id} {k}");
            }
        }
        // Nearest first: by Baseline, which is 10 ms more per step away
        // from sgp in this mesh (nrt 20 ms, sjc 30, fra 40, ams 50).
        let order: Vec<&str> = peers.iter().map(|p| p["metro"].as_str().unwrap()).collect();
        assert_eq!(order, ["nrt", "sjc", "fra", "ams"], "{dir}");
    }

    // Worked states, spelled out: outbound.
    let from = c.get_json("/api/map?metro=sgp&dir=from").await;
    let states = |m: &Value| -> Vec<(String, String)> {
        ["nrt", "sjc", "fra", "ams"]
            .iter()
            .map(|id| {
                let p = peer(m, id);
                (
                    p["state"].as_str().unwrap().to_string(),
                    p["level"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect()
    };
    assert_eq!(
        states(&from),
        [
            ("degraded".into(), "yellow".into()),
            ("unreachable".into(), "".into()),
            ("degraded".into(), "red".into()),
            ("healthy".into(), "".into()),
        ]
    );
    // And inbound.
    let to = c.get_json("/api/map?metro=sgp&dir=to").await;
    assert_eq!(
        states(&to),
        [
            ("degraded".into(), "red".into()),
            ("healthy".into(), "".into()),
            ("unreachable".into(), "".into()),
            ("degraded".into(), "yellow".into()),
        ]
    );

    // The page draws one arc per peer, in the Pair's state, pointing the
    // right way, and its side list shows the same states and p50s.
    let (html, _) = c.get_text("/map?metro=sgp&dir=to").await;
    let page = Html::parse_document(&html);
    for p in to["peers"].as_array().unwrap() {
        let id = p["metro"].as_str().unwrap();
        let arc = page
            .select(&sel(&format!(r#"path.arc[data-peer="{id}"]"#)))
            .next()
            .unwrap_or_else(|| panic!("no arc for {id}"));
        assert_eq!(arc.value().attr("data-state"), p["state"].as_str());
        assert_eq!(arc.value().attr("data-level"), p["level"].as_str());
        // Its colour comes from the CSS classes of the state (and level).
        let classes: Vec<&str> = arc.value().classes().collect();
        assert!(
            classes.contains(&p["state"].as_str().unwrap()),
            "{id}: {classes:?}"
        );
        if let Some(level) = p["level"].as_str() {
            assert!(classes.contains(&level), "{id}: {classes:?}");
        }
        assert_eq!(arc.value().attr("data-src"), Some(id));
        assert_eq!(arc.value().attr("data-dst"), Some("sgp"));
    }
    let from_page = Html::parse_document(&c.get_text("/map?metro=sgp&dir=from").await.0);
    let arc = from_page
        .select(&sel(r#"path.arc[data-peer="nrt"]"#))
        .next()
        .unwrap();
    assert_eq!(arc.value().attr("data-src"), Some("sgp"));
    assert_eq!(arc.value().attr("data-dst"), Some("nrt"));
}

#[tokio::test]
async fn the_side_list_shows_every_peer_with_p50_and_a_baseline_tick_and_marks_unreachable_and_stale()
 {
    // ams: to fra red (40 ms against 20), to sjc unreachable; sgp is
    // silent, so ams's Pair to it is measured but sgp's own Pairs are Stale.
    let bad = [("ams", "fra", Kind::Red), ("ams", "sjc", Kind::Down)];
    let (c, _) = mesh(&FIVE, &bad, &["sgp"]).await;

    // Select ams outbound.
    let map = c.get_json("/api/map?metro=ams&dir=from").await;
    let (html, _) = c.get_text("/map?metro=ams&dir=from").await;
    let page = Html::parse_document(&html);

    let rows: Vec<_> = page.select(&sel("ol.peers a.peer")).collect();
    let ids: Vec<&str> = rows
        .iter()
        .map(|r| r.value().attr("data-peer").unwrap())
        .collect();
    let json_ids: Vec<&str> = map["peers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["metro"].as_str().unwrap())
        .collect();
    assert_eq!(ids, json_ids);
    assert_eq!(ids, ["fra", "sjc", "nrt", "sgp"]); // Baselines 20, 30, 40, 50

    for r in &rows {
        let id = r.value().attr("data-peer").unwrap();
        let p = peer(&map, id);
        assert_eq!(r.value().attr("data-state"), p["state"].as_str(), "{id}");
        let text: String = r.text().collect();
        // Every peer with a Baseline has a tick for it.
        let has_tick = r.select(&sel(".tick")).next().is_some();
        assert_eq!(has_tick, !p["baseline_ms"].is_null(), "{id}");
        match p["state"].as_str().unwrap() {
            "unreachable" => {
                assert!(text.contains("Unreachable"), "{id}: {text}");
                assert!(text.contains('\u{2715}'), "{id}: {text}");
            }
            "degraded" | "healthy" => {
                let ms = p["p50_ms"].as_f64().unwrap();
                let shown = format!(
                    "{} ms",
                    if ms < 10.0 {
                        format!("{ms:.1}")
                    } else {
                        format!("{ms:.0}")
                    }
                );
                assert!(text.contains(&shown), "{id}: {text} lacks {shown}");
            }
            other => panic!("{id}: {other}"),
        }
    }
    // Bars are drawn to one scale: the largest p50 or Baseline among the
    // peers, here sgp's Baseline of 50 ms (ams -> sgp is at it).
    let width = |id: &str| -> f64 {
        let style = page
            .select(&sel(&format!(r#"a.peer[data-peer="{id}"] .fill"#)))
            .next()
            .and_then(|f| f.value().attr("style").map(str::to_string))
            .unwrap_or_default();
        style
            .trim_start_matches("width:")
            .trim_end_matches('%')
            .parse()
            .unwrap_or(-1.0)
    };
    let tick = |id: &str| -> f64 {
        page.select(&sel(&format!(r#"a.peer[data-peer="{id}"] .tick"#)))
            .next()
            .unwrap()
            .value()
            .attr("style")
            .unwrap()
            .trim_start_matches("left:")
            .trim_end_matches('%')
            .parse()
            .unwrap()
    };
    // fra: red at 20 + 20 = 40 ms of 50 = 80%, Baseline 20 ms = 40%.
    assert!(
        (width("fra") - 80.0).abs() < 2.0,
        "fra bar {}",
        width("fra")
    );
    assert!((tick("fra") - 40.0).abs() < 2.0, "fra tick {}", tick("fra"));
    // nrt: at its 40 ms Baseline: bar and tick are both at 80%.
    assert!(
        (width("nrt") - 80.0).abs() < 2.0,
        "nrt bar {}",
        width("nrt")
    );
    assert!((tick("nrt") - 80.0).abs() < 2.0, "nrt tick {}", tick("nrt"));

    // sgp never answered a pull: selecting it, every Pair from it is Stale.
    let sgp = Html::parse_document(&c.get_text("/map?metro=sgp&dir=from").await.0);
    for r in sgp.select(&sel("ol.peers a.peer")) {
        assert_eq!(r.value().attr("data-state"), Some("stale"));
        assert!(r.text().collect::<String>().contains("Stale"));
    }
}

#[tokio::test]
async fn clicking_a_peer_or_a_dot_selects_it_and_the_links_keep_mesh_protocol_direction_and_window()
{
    let (c, w) = mesh(&FIVE, &[("fra", "sjc", Kind::Red)], &[]).await;

    // Past Window, IPv6 Mesh, TCP, inbound, with fra selected.
    let url = format!("/map?family=ipv6&protocol=icmp&metro=fra&dir=to&window={w}");
    let page = Html::parse_document(&c.get_text(&url).await.0);

    let href = |css: &str| -> String {
        page.select(&sel(css))
            .next()
            .unwrap_or_else(|| panic!("no {css}"))
            .value()
            .attr("href")
            .unwrap()
            .to_string()
    };
    // A peer link selects that peer, keeping everything else.
    let peer_link = href(r#"a.peer[data-peer="sjc"]"#);
    for want in [
        "family=ipv6",
        "protocol=icmp",
        "metro=sjc",
        "dir=to",
        &format!("window={w}"),
    ] {
        assert!(peer_link.contains(want), "{peer_link} lacks {want}");
    }
    // So does a dot.
    let dot_link = href(r#"svg a.dot[data-metro="nrt"]"#);
    assert!(
        dot_link.contains("metro=nrt") && dot_link.contains("dir=to"),
        "{dot_link}"
    );
    // The direction switch keeps the Metro and the rest.
    let from_link = href(r#"nav[aria-label="Direction"] a:not([aria-current])"#);
    assert!(
        from_link.contains("metro=fra")
            && from_link.contains("dir=from")
            && from_link.contains("family=ipv6"),
        "{from_link}"
    );
    // The Mesh and protocol switches keep the Metro, direction and Window.
    let v4 = href(r#"nav[aria-label="Mesh"] a:not([aria-current])"#);
    assert!(
        v4.contains("family=ipv4")
            && v4.contains("metro=fra")
            && v4.contains("dir=to")
            && v4.contains(&format!("window={w}")),
        "{v4}"
    );
    let tcp = href(r#"nav[aria-label="Protocol"] a:not([aria-current])"#);
    assert!(
        tcp.contains("metro=fra") && tcp.contains("protocol="),
        "{tcp}"
    );
    // The view switch goes to the Matrix with the same Mesh, protocol and Window.
    let matrix_link = href(r#"nav[aria-label="View"] a[href^="/?"]"#);
    for want in ["family=ipv6", "protocol=icmp", &format!("window={w}")] {
        assert!(matrix_link.contains(want), "{matrix_link}");
    }
    let current: Vec<_> = page
        .select(&sel(r#"nav[aria-label="View"] a[aria-current="page"]"#))
        .map(|a| a.text().collect::<String>())
        .collect();
    assert_eq!(current, ["Map"]);
    // The Window bar steps on the Map, not the Matrix.
    let earlier = href(r#"nav[aria-label="Window"] a.step"#);
    assert!(earlier.starts_with("/map?"), "{earlier}");
    assert!(earlier.contains("metro=fra"), "{earlier}");

    // Each peer also links to its Pair page, in the Pair's own direction
    // (inbound here: the peer is the source), keeping the Mesh, protocol
    // and Window.
    let pair_link = href(r#"li a.pairlink[data-src="sjc"]"#);
    for want in [
        "/pair?",
        "src=sjc",
        "dst=fra",
        "family=ipv6",
        "protocol=icmp",
        &format!("window={w}"),
    ] {
        assert!(pair_link.contains(want), "{pair_link} lacks {want}");
    }
    let (status, _) = c.get_status(&pair_link).await;
    assert_eq!(status, 200);

    // Following a peer link selects it.
    let followed = Html::parse_document(&c.get_text(&peer_link).await.0);
    assert_eq!(
        followed
            .select(&sel("aside.side"))
            .next()
            .unwrap()
            .value()
            .attr("data-selected"),
        Some("sjc")
    );

    // And the Matrix page links to the Map with its own Mesh and protocol.
    let matrix_page = Html::parse_document(&c.get_text("/?family=ipv6&protocol=payload").await.0);
    let to_map = matrix_page
        .select(&sel(r#"nav[aria-label="View"] a[href^="/map"]"#))
        .next()
        .unwrap()
        .value()
        .attr("href")
        .unwrap();
    assert!(
        to_map.contains("family=ipv6") && to_map.contains("protocol=payload"),
        "{to_map}"
    );
    // Each row header links to the Map with that Metro selected, keeping
    // the Mesh and protocol.
    let row = matrix_page
        .select(&sel(r#"th[scope="row"][data-src="fra"] a"#))
        .next()
        .expect("row header link")
        .value()
        .attr("href")
        .unwrap();
    for want in ["/map?", "family=ipv6", "protocol=payload", "metro=fra"] {
        assert!(row.contains(want), "{row} lacks {want}");
    }
    let followed = Html::parse_document(&c.get_text(row).await.0);
    assert_eq!(
        followed
            .select(&sel("aside.side"))
            .next()
            .unwrap()
            .value()
            .attr("data-selected"),
        Some("fra")
    );
}

#[tokio::test]
async fn by_default_the_worst_metro_is_selected_and_with_all_healthy_the_first() {
    let (c, _) = mesh(
        &FIVE,
        &[("fra", "sjc", Kind::Red), ("nrt", "sgp", Kind::Down)],
        &[],
    )
    .await;
    // Rings: fra red, sjc red, nrt unreachable, sgp unreachable. The worst
    // is unreachable, nrt before sgp in Matrix order.
    let map = c.get_json("/api/map").await;
    assert_eq!(map["selected"], "nrt");
    assert_eq!(map["direction"], "from");
    drop(c);

    let (c, _) = mesh(&FIVE, &[], &[]).await;
    let map = c.get_json("/api/map").await;
    assert_eq!(map["selected"], "ams");
}

#[tokio::test]
async fn bad_queries_are_refused() {
    let (c, _) = mesh(&FIVE, &[], &[]).await;
    for q in [
        "metro=nowhere",
        "dir=sideways",
        "family=ipv9",
        "window=17",
        "window=99999999999",
    ] {
        let (status, body) = c.get_status(&format!("/api/map?{q}")).await;
        assert_eq!(status, 400, "{q}: {body}");
        let (status, _) = c.get_status(&format!("/map?{q}")).await;
        assert_eq!(status, 400, "{q}");
    }
}

// ------------------------------------------------------------ coordinates

#[tokio::test]
async fn metros_get_their_position_from_config_else_the_shipped_table_and_the_rest_are_listed_not_drawn()
 {
    use std::sync::Arc;
    use support::cloud::StubCloud;
    // ams: a public region, no coordinates in the config -> the table.
    // fra: a public region with its own coordinates -> the config wins.
    // lab1: a site added by hand, with coordinates.
    // lab2: a site with none (a config that skipped the check): not drawn.
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb")
        .existing("lab1", "vc2-1c-1gb")
        .existing("lab2", "vc2-1c-1gb");
    let at = |m: pingmesh_controller::config::MetroConfig, lat, lon| {
        pingmesh_controller::config::MetroConfig {
            latitude: Some(lat),
            longitude: Some(lon),
            ..m
        }
    };
    let metros = vec![
        metro("ams", "Amsterdam", "Europe"),
        at(metro("fra", "Frankfurt", "Europe"), 50.0, 8.5),
        at(metro("lab1", "Lab one", "Asia"), 1.29, 103.85),
        metro("lab2", "Lab two", "Asia"),
    ];
    let w = recent_window_start();
    let c = TestController::start_fleet(
        metros,
        ManualClock::at(shown_from(w)),
        &FakeAgents::default(),
        Arc::new(cloud),
        |_| {},
    )
    .await;
    c.refresh().await;

    let map = c.get_json("/api/map").await;

    let pos = |id: &str| {
        let m = metro_json(&map, id);
        (
            m["latitude"].as_f64(),
            m["longitude"].as_f64(),
            m["drawn"].as_bool().unwrap(),
        )
    };
    assert_eq!(pos("ams"), (Some(52.3676), Some(4.9041), true));
    assert_eq!(pos("fra"), (Some(50.0), Some(8.5), true));
    assert_eq!(pos("lab1"), (Some(1.29), Some(103.85), true));
    assert_eq!(pos("lab2"), (None, None, false));
    assert_eq!(map["undrawn"], serde_json::json!(["lab2"]));
    assert_eq!(metro_json(&map, "lab1")["name"], "Lab one");
    assert_eq!(metro_json(&map, "lab1")["continent"], "Asia");

    // The page: lab2 has no dot, is in the list, and is reported.
    let (html, _) = c.get_text("/map").await;
    let page = Html::parse_document(&html);
    assert_eq!(page.select(&sel("svg a.dot")).count(), 3);
    assert!(
        page.select(&sel(r#"svg a.dot[data-metro="lab2"]"#))
            .next()
            .is_none()
    );
    let chip = page
        .select(&sel(r#".metro-list a[data-metro="lab2"]"#))
        .next()
        .unwrap();
    assert!(chip.text().collect::<String>().contains("not drawn"));
    let notice = page.select(&sel("p.notice.undrawn")).next().unwrap();
    assert_eq!(notice.value().attr("data-undrawn"), Some("lab2"));
    assert!(notice.text().collect::<String>().contains("lab2"));
    // A page where every Metro is drawn has no such notice.
    let (c2, _) = mesh(&FIVE, &[], &[]).await;
    let page2 = Html::parse_document(&c2.get_text("/map").await.0);
    assert!(page2.select(&sel("p.notice.undrawn")).next().is_none());
}

// ------------------------------------------------------------ the page

#[tokio::test]
async fn the_page_makes_no_external_requests_and_has_no_script() {
    let (c, w) = mesh(&FIVE, &[("fra", "sjc", Kind::Red)], &[]).await;

    let (html, content_type) = c.get_text("/map").await;

    assert!(content_type.starts_with("text/html"), "{content_type}");
    let page = Html::parse_document(&html);
    assert!(page.select(&sel("script")).next().is_none());
    assert!(page.select(&sel("link")).next().is_none());
    assert!(
        page.select(&sel("img")).next().is_none(),
        "no logo configured"
    );
    for el in page.select(&sel("[src], [href]")) {
        for attr in ["src", "href"] {
            if let Some(v) = el.value().attr(attr) {
                assert!(v.starts_with('/') || v.starts_with('#'), "{attr}={v}");
            }
        }
    }
    assert!(!html.contains("url(http"), "no remote CSS resources");
    // The Vultr theme and the continents on the grid.
    assert!(html.contains("VULTR"));
    let continents: Vec<_> = page
        .select(&sel("text.continent"))
        .map(|t| t.text().collect::<String>())
        .collect();
    assert_eq!(
        continents,
        [
            "North America",
            "South America",
            "Europe",
            "Africa",
            "Asia",
            "Australia"
        ]
    );
    // A live page refreshes itself, as the Matrix does.
    assert!(
        page.select(&sel(r#"meta[http-equiv="refresh"]"#))
            .next()
            .is_some()
    );
    // The Window the mesh was built in, not a fresh reading of the wall
    // clock: the clock is manual and stopped, so a reading taken after a
    // minute has turned names a Window the Controller has not reached and
    // the page is refused.
    let (past, _) = c.get_text(&format!("/map?window={w}")).await;
    assert!(!past.contains("http-equiv=\"refresh\""));
}

#[tokio::test]
async fn no_state_is_shown_by_colour_alone() {
    let bad = [
        ("sgp", "nrt", Kind::Yellow),
        ("sgp", "sjc", Kind::Down),
        ("sgp", "fra", Kind::Red),
        ("ams", "sgp", Kind::Yellow),
        ("fra", "sgp", Kind::Down),
        ("nrt", "sgp", Kind::Red),
        ("ams", "fra", Kind::Yellow),
    ];
    let (c, _) = mesh(&FIVE, &bad, &["nrt"]).await;
    let page = Html::parse_document(&c.get_text("/map?metro=sgp").await.0);

    // Every dot that is not Healthy has a glyph inside it and its state in
    // its tooltip; the side-list rows carry the state in words.
    for d in page.select(&sel("svg a.dot")) {
        let fill = d.value().attr("data-fill").unwrap();
        if fill != "healthy" {
            let glyph: String = d
                .select(&sel("text.glyph"))
                .flat_map(|t| t.text())
                .collect();
            assert!(!glyph.trim().is_empty(), "{fill} dot has no glyph");
            let title: String = d.select(&sel("title")).flat_map(|t| t.text()).collect();
            assert!(!title.is_empty());
        }
    }
    let mut glyphs = std::collections::HashSet::new();
    for d in page.select(&sel("svg a.dot")) {
        if let Some(t) = d.select(&sel("text.glyph")).next() {
            glyphs.insert((
                d.value().attr("data-fill").unwrap().to_string(),
                t.text().collect::<String>(),
            ));
        }
    }
    // Different states have different glyphs.
    let distinct: std::collections::HashSet<_> = glyphs.iter().map(|(_, g)| g.clone()).collect();
    let kinds: std::collections::HashSet<_> = glyphs.iter().map(|(f, _)| f.clone()).collect();
    assert_eq!(distinct.len(), kinds.len(), "{glyphs:?}");
    for r in page.select(&sel("a.peer")) {
        let words = r
            .select(&sel(".state"))
            .next()
            .unwrap()
            .text()
            .collect::<String>();
        assert!(!words.trim().is_empty());
    }
    // Arcs differ by more than hue: the DOM carries state and level.
    for a in page.select(&sel("path.arc")) {
        assert!(a.value().attr("data-state").is_some());
        assert!(a.select(&sel("title")).next().is_some());
    }
}

#[tokio::test]
async fn labels_never_overlap_each_other_or_a_dot_and_the_selected_and_unhealthy_metros_keep_theirs()
 {
    // A tight cluster of European Metros, plus two far away. lhr, man, ams
    // and cdg are within a few degrees of each other.
    let metros = [
        "lhr", "man", "cdg", "ams", "fra", "mxp", "waw", "sto", "sjc", "nrt",
    ];
    let (c, _) = mesh(&metros, &[("fra", "cdg", Kind::Red)], &[]).await;

    for query in [
        "metro=lhr",
        "metro=cdg",
        "metro=fra",
        "metro=ams",
        "metro=nrt",
        "",
    ] {
        let map = c.get_json(&format!("/api/map?{query}")).await;
        let selected = map["selected"].as_str().unwrap().to_string();
        let page = Html::parse_document(&c.get_text(&format!("/map?{query}")).await.0);
        let labels = label_boxes(&page);
        assert_no_label_overlaps(&page, query);
        // No label covers another Metro's dot centre (its `circle.fill`).
        for d in page.select(&sel("svg a.dot")) {
            let dot = d.value().attr("data-metro").unwrap();
            let circle = d.select(&sel("circle.fill")).next().unwrap().value();
            let (cx, cy): (f64, f64) = (
                circle.attr("cx").unwrap().parse().unwrap(),
                circle.attr("cy").unwrap().parse().unwrap(),
            );
            for (m, b) in &labels {
                assert!(
                    !(b[0] <= cx && cx <= b[2] && b[1] <= cy && cy <= b[3]),
                    "{query}: label {m} covers the dot of {dot}"
                );
            }
        }
        // Priority: the selected Metro's label is always there, and so is
        // every Metro that is not Healthy (its fill is not healthy).
        let shown: Vec<&str> = labels.iter().map(|(m, _)| m.as_str()).collect();
        assert!(
            shown.contains(&selected.as_str()),
            "{query}: selected {selected} has no label: {shown:?}"
        );
        for m in map["metros"].as_array().unwrap() {
            if m["fill"] != "healthy" {
                assert!(
                    shown.contains(&m["metro"].as_str().unwrap()),
                    "{query}: {m}"
                );
            }
        }
        // The cluster is too tight for every label: some Metro lost its
        // label (so the test is exercising the avoidance), but it is still
        // in the Metro list and its dot has a tooltip.
        assert!(
            labels.len() < metros.len(),
            "{query}: expected some labels left out"
        );
    }
}

#[tokio::test]
async fn when_the_room_runs_out_the_selected_and_the_unhealthy_metros_get_the_labels_not_the_healthy_ones()
 {
    use std::sync::Arc;
    use support::cloud::StubCloud;
    // Ten healthy Metros listed first, all within a tenth of a degree of
    // each other (under a pixel apart): a label has at most 8 places around
    // such a pile, so some must go. Then "sick", at the same spot, which is
    // red to all (listed last), and "far" in Tokyo, the selected one.
    let mut ids: Vec<String> = (1..=10).map(|i| format!("c{i:02}")).collect();
    ids.extend(["sick".to_string(), "far".to_string()]);
    let place = |id: &str, i: usize| {
        let (lat, lon) = if id == "far" {
            (35.7, 139.7)
        } else {
            (50.0 + i as f64 * 0.01, 10.0)
        };
        pingmesh_controller::config::MetroConfig {
            latitude: Some(lat),
            longitude: Some(lon),
            ..metro(id, id, "Europe")
        }
    };
    let metros: Vec<_> = ids.iter().enumerate().map(|(i, id)| place(id, i)).collect();
    let mut cloud = StubCloud::new();
    for id in &ids {
        cloud = cloud.existing(id, "vc2-1c-1gb");
    }
    let agents = FakeAgents::default();
    let w = recent_window_start();
    for src in &ids {
        let pair = |dst: &String, ms: f64| answered(dst, &times(10, ms));
        let others = || ids.iter().filter(|d| *d != src);
        agents.finish(window(
            src,
            w - 3600,
            others().map(|d| pair(d, 20.0)).collect(),
        ));
        let ms = |d: &String| {
            if src == "sick" && d != src {
                40.0
            } else {
                20.0
            }
        };
        agents.finish(window(src, w, others().map(|d| pair(d, ms(d))).collect()));
    }
    let c = TestController::start_fleet(
        metros,
        ManualClock::at(shown_from(w)),
        &agents,
        Arc::new(cloud),
        |_| {},
    )
    .await;
    c.refresh().await;
    c.collect().await;

    let map = c.get_json("/api/map?metro=far").await;
    assert_eq!(metro_json(&map, "sick")["fill"], "red");
    let page = Html::parse_document(&c.get_text("/map?metro=far").await.0);
    let shown: Vec<&str> = page
        .select(&sel("text.label"))
        .map(|t| t.value().attr("data-metro").unwrap())
        .collect();

    // The selected and the sick Metro are labelled although they come at the
    // end of alphabetical display order; the pile is too tight for all ten
    // healthy ones.
    assert!(
        shown.contains(&"far") && shown.contains(&"sick"),
        "{shown:?}"
    );
    let pile = shown.iter().filter(|m| m.starts_with('c')).count();
    assert!(pile < 10, "{shown:?}");
    // And selecting a Metro inside the pile labels it, whichever it is.
    let page = Html::parse_document(&c.get_text("/map?metro=c10").await.0);
    let shown: Vec<&str> = page
        .select(&sel("text.label"))
        .map(|t| t.value().attr("data-metro").unwrap())
        .collect();
    assert!(
        shown.contains(&"c10") && shown.contains(&"sick"),
        "{shown:?}"
    );
}
