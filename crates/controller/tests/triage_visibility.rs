//! Seam 2: hidden ongoing Probe/Host-suspect Episodes beyond the top list
//! (issue #70), observed over HTTP through `/api/episodes` and the 24h
//! Triage HTML. The top `triage.episode_limit` list is unchanged; hidden
//! ongoing Probe/Host-suspect Episodes are disclosed additively in
//! `ongoing_probes` (up to ten full cards), `ongoing_probes_total` and
//! `ongoing_probes_more` (compact summaries), and never include ended Probe,
//! ongoing Pair or ongoing Stale Episodes.

mod support;

use std::collections::BTreeSet;
use std::sync::LazyLock;

use pingmesh_export::{PairWindow, Window};
use scraper::{Html, Selector};
use serde_json::Value;
use support::*;

const DAY: i64 = 1440;
const BEFORE: i64 = 21;
const PER_WINDOW_LOSS: &str = "[thresholds]\nloss_windows = 1\nloss_min_pings = 10\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Ok,
    Yellow,
    Red,
}

fn base_ms(metros: &[&str], src: &str, dst: &str) -> f64 {
    let pos = |m: &str| metros.iter().position(|x| *x == m).unwrap() as i64;
    10.0 * (1 + (pos(src) - pos(dst)).abs()) as f64
}

fn pair_window(dst: &str, kind: Kind, base: f64) -> PairWindow {
    match kind {
        Kind::Ok => answered(dst, &times(10, base)),
        // Latency drift safely between the yellow and red bounds for any
        // positive Baseline: +15% (at least 6 ms), below the 15 ms red floor
        // and above the yellow floor.
        Kind::Yellow => answered(dst, &times(10, base + (base * 0.15).max(6.0))),
        // Ten sent, nine answered: 10% loss, red over the 1% red bound, not
        // Unreachable because five answered.
        Kind::Red => with_lost(answered(dst, &times(9, base)), 1),
    }
}

fn n(v: &Value) -> i64 {
    v.as_i64().unwrap_or_else(|| panic!("not a number: {v}"))
}

fn sel(css: &str) -> Selector {
    Selector::parse(css).unwrap()
}

fn text(e: scraper::ElementRef) -> String {
    e.text()
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn ids(v: &Value, key: &str) -> Vec<String> {
    v[key]
        .as_array()
        .unwrap_or_else(|| panic!("{key} is not an array in {v:#}"))
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .collect()
}

fn assert_unique_ids(html: &str) {
    let page = Html::parse_document(html);
    let mut seen = BTreeSet::new();
    for e in page.select(&sel("[id]")) {
        let id = e.value().attr("id").unwrap().to_string();
        assert!(seen.insert(id.clone()), "duplicate id {id:?} in page");
    }
}

fn assert_no_script_or_external(html: &str) {
    assert!(!html.contains("<script"), "the page has a script");
    assert!(
        !html.contains("http://") && !html.contains("https://"),
        "an external URL"
    );
}

/// A restart with the day thresholds plus a `[triage] episode_limit`:
/// `restart_with_toml` reconstructs the config and does not inherit
/// `[thresholds]`.
fn per_window_with_limit(limit: u32) -> String {
    format!("{PER_WINDOW_LOSS}[triage]\nepisode_limit = {limit}\n")
}

async fn serve_windows(
    c: &TestController,
    metros: &[&str],
    w: i64,
    mut kind: impl FnMut(&str, &str, i64) -> (Kind, bool),
) {
    for src in metros.iter().copied() {
        let mut windows: Vec<Window> = Vec::new();
        for k in -(DAY - 1 + BEFORE)..=0 {
            let mut pairs: Vec<PairWindow> = Vec::new();
            let mut steal: Option<f64> = None;
            for dst in metros.iter().copied().filter(|d| *d != src) {
                let (k0, is_steal) = kind(src, dst, k);
                if is_steal {
                    steal = Some(35.0);
                }
                let base = base_ms(metros, src, dst);
                pairs.push(pair_window(dst, k0, base));
            }
            let win = window(src, w + 60 * k, pairs);
            windows.push(match steal {
                Some(pct) => with_steal(win, pct),
                None => win,
            });
        }
        c.transport.serve(src, export_stream(&windows, "x"));
    }
}

// ----------------------------------------------------- main fixture and limit

const MAIN_METROS: [&str; 6] = ["ams", "fra", "sjc", "nyc", "tlv", "lhr"];
const NON_LHR: [&str; 5] = ["ams", "fra", "sjc", "nyc", "tlv"];

fn filler_pair(i: usize) -> (&'static str, &'static str) {
    let s = i / 4;
    let mut d = i % 4;
    if d >= s {
        d += 1;
    }
    (NON_LHR[s], NON_LHR[d])
}

fn main_kind(src: &str, dst: &str, k: i64) -> Kind {
    // 22 isolated non-LHR red Pair fillers: forty red Windows (score 160)
    // separated by six quiet Windows, so each remains its own Pair Episode.
    for b in 0..22i64 {
        let start = -1400 + b * 46;
        if (start..=start + 39).contains(&k) && filler_pair((b as usize) % 20) == (src, dst) {
            return Kind::Red;
        }
    }
    // Old lhr<->tlv red run at -168..=-163: two separate ended Pair
    // Episodes of six red Windows (score 24).
    if matches!((src, dst), ("lhr", "tlv") | ("tlv", "lhr")) && (-168..=-163).contains(&k) {
        return Kind::Red;
    }
    // Two pre-onset LHR paths yellow at -25 alone: two ended Pair Episodes.
    if matches!((src, dst), ("lhr", "ams") | ("fra", "lhr")) && k == -25 {
        return Kind::Yellow;
    }
    // Five of LHR's ten directed Pairs red at -24..=-22 (50% >= 30%), then
    // all ten red at -21..=0: one ongoing Probe Episode from -24.
    const LHR_FIVE: [(&str, &str); 5] = [
        ("lhr", "fra"),
        ("lhr", "sjc"),
        ("lhr", "nyc"),
        ("lhr", "tlv"),
        ("ams", "lhr"),
    ];
    if LHR_FIVE.contains(&(src, dst)) && (-24..=-22).contains(&k) {
        return Kind::Red;
    }
    if (src == "lhr" || dst == "lhr") && (-21..=0).contains(&k) {
        return Kind::Red;
    }
    Kind::Ok
}

#[tokio::test]
async fn hidden_ongoing_probe_is_disclosed_without_changing_the_top_list_or_grouping() {
    let w = recent_window_start();
    let c = TestController::start(&MAIN_METROS, ManualClock::at(shown_from(w))).await;
    serve_windows(&c, &MAIN_METROS, w, |s, d, k| (main_kind(s, d, k), false)).await;
    c.collect().await;
    let c = c.restart_with_toml(PER_WINDOW_LOSS).await;
    let v = c.get_json("/api/episodes").await;

    let lhr_start = w - 24 * 60;
    let lhr_id = format!("probe:lhr@{lhr_start}");
    assert_eq!(n(&v["count"]), 27, "{v:#}");
    assert_eq!(n(&v["listed"]), 20, "{v:#}");
    assert_eq!(n(&v["more"]), 7, "{v:#}");
    let top = v["episodes"].as_array().unwrap();
    assert_eq!(top.len(), 20);
    for e in top {
        assert_eq!(n(&e["score"]), 160, "top 20 are the fillers: {e:#}");
        assert_eq!(e["kind"], "pair", "{e:#}");
        assert!(e["source"].as_str() != Some("lhr") && e["destination"].as_str() != Some("lhr"));
    }
    assert!(!ids(&v, "episodes").contains(&lhr_id));
    assert_eq!(n(&v["ongoing_probes_total"]), 1, "{v:#}");
    assert!(v["ongoing_probes_more"].as_array().unwrap().is_empty());

    let ongoing = v["ongoing_probes"].as_array().unwrap();
    assert_eq!(ongoing.len(), 1, "{v:#}");
    let e = &ongoing[0];
    assert_eq!(e["id"], lhr_id);
    assert_eq!(e["kind"], "probe");
    assert_eq!(e["probe"], "lhr");
    assert_eq!(e["ongoing"], true);
    assert_eq!(e["end"], Value::Null);
    assert_eq!(n(&e["start"]), lhr_start);
    assert_eq!(n(&e["pairs"]), 10);
    assert_eq!(n(&e["windows"]), 25);
    assert_eq!(n(&e["duration_secs"]), 1500);
    assert_eq!(n(&e["score"]), 100);
    assert_eq!(n(&e["worst"]), w - 21 * 60);
    let members = e["members"].as_array().unwrap();
    assert_eq!(members.len(), 10, "{e:#}");
    for m in members {
        assert!(m["source"] == "lhr" || m["destination"] == "lhr", "{m:#}");
    }
    let strip = e["strip"].as_array().unwrap();
    assert_eq!(strip.len(), 96);
    assert_eq!(strip[94]["state"], "red");
    assert_eq!(n(&strip[94]["claimed"]), 10);
    assert_eq!(strip[95]["state"], "red");
    assert_eq!(n(&strip[95]["claimed"]), 15);
    assert_eq!(strip[84]["state"], "elsewhere");
    assert_eq!(n(&strip[84]["claimed"]), 0);
    assert_eq!(strip[85]["state"], "elsewhere");
    assert_eq!(n(&strip[85]["claimed"]), 0);
    assert!(
        !ids(&v, "episodes")
            .iter()
            .any(|id| id.starts_with("pair:lhr>tlv@") || id.starts_with("pair:tlv>lhr@")),
        "old LHR Pair Episodes stay outside the top 20"
    );

    // HTML: ongoing section above the explicit top-list anchor, unique ids,
    // truthful count, scoped 30% copy and clarified Elsewhere wording.
    let (html, _) = c
        .get_text(&format!(
            "/triage?range=24h&family=ipv4&protocol=tcp&window={w}"
        ))
        .await;
    let page = Html::parse_document(&html);
    let ongoing_pos = html.find("id=\"ongoing-probes\"").expect("ongoing section");
    let list_pos = html.find("id=\"episode-list\"").expect("top-list heading");
    assert!(
        ongoing_pos < list_pos,
        "#ongoing-probes must precede #episode-list"
    );
    assert_unique_ids(&html);
    assert_eq!(
        page.select(&sel("details.epi"))
            .filter(|d| d.value().attr("data-id") == Some(lhr_id.as_str()))
            .count(),
        1,
        "the hidden ongoing Episode has one details card"
    );
    let count = page.select(&sel("#episode-count")).next().unwrap();
    assert_eq!(count.value().attr("data-count"), Some("27"));
    assert_eq!(count.value().attr("data-listed"), Some("20"));
    assert_eq!(count.value().attr("data-more"), Some("7"));
    assert!(
        html.contains(
            "A Probe Episode starts when its Probe first claimed 30% or more of its Pairs"
        )
    );
    assert!(
        html.contains("A Metro alert may start earlier when fewer than 30% of its Pairs are bad")
    );
    assert!(html.contains("pooled low-loss paths that can still be yellow on the Matrix"));
    let lhr_details = page
        .select(&sel("details.epi"))
        .find(|d| d.value().attr("data-id") == Some(lhr_id.as_str()))
        .unwrap();
    let lhr_marks = lhr_details
        .select(&sel("ol.strip.day li"))
        .collect::<Vec<_>>();
    let title = lhr_marks[84].value().attr("title").unwrap();
    assert!(
        title.contains("Bad, but counted in another Episode"),
        "{title}"
    );
    assert!(title.contains("member Pair"), "{title}");
    assert!(title.contains("this Episode's claim"), "{title}");
    assert!(title.contains("does not move its Start"), "{title}");
    let sr = lhr_details
        .select(&sel("summary .sr"))
        .map(text)
        .find(|t| t.starts_with("Past 24 hours"))
        .unwrap();
    assert!(sr.contains("Bad, but counted in another Episode"), "{sr}");
    assert!(sr.contains("member Pair"), "{sr}");
    assert!(sr.contains("this Episode's claim"), "{sr}");
    assert!(sr.contains("does not move its Start"), "{sr}");
    let strip_key = text(page.select(&sel("#strip-key")).next().unwrap());
    assert!(strip_key.contains("Elsewhere"), "{strip_key}");
    assert!(strip_key.contains("member Pair"), "{strip_key}");
    assert!(
        strip_key.contains("older or separate history"),
        "{strip_key}"
    );
    assert!(
        strip_key.contains("does not set this Episode's Start"),
        "{strip_key}"
    );
    assert!(strip_key.contains("add claimed Windows"), "{strip_key}");
    assert!(
        strip_key.contains(
            "quiet Windows inside a merged run still count toward this Episode's duration"
        ),
        "{strip_key}"
    );
    assert_no_script_or_external(&html);

    // The every-pair oracle agrees on the top list and the hidden extras,
    // strips and members included.
    let every = c.get_json("/api/episodes?read=every-pair").await;
    assert_eq!(v["episodes"], every["episodes"]);
    assert_eq!(v["ongoing_probes"], every["ongoing_probes"]);
    assert_eq!(v["ongoing_probes_more"], every["ongoing_probes_more"]);
    assert_eq!(v["ongoing_probes_total"], every["ongoing_probes_total"]);
    assert_eq!(n(&every["pairs_read"]), n(&every["pairs"]));

    // Raising the limit exposes all 27 with thresholds preserved; the old
    // LHR Pair Episodes are still separate and ended, and there are no
    // hidden extras left.
    let c = c.restart_with_toml(&per_window_with_limit(50)).await;
    let all = c.get_json("/api/episodes").await;
    assert_eq!(n(&all["count"]), 27, "{all:#}");
    assert_eq!(n(&all["listed"]), 27, "{all:#}");
    assert_eq!(n(&all["more"]), 0, "{all:#}");
    assert!(all["ongoing_probes"].as_array().unwrap().is_empty());
    assert!(all["ongoing_probes_more"].as_array().unwrap().is_empty());
    assert_eq!(n(&all["ongoing_probes_total"]), 0);
    let episodes = all["episodes"].as_array().unwrap();
    let by_id = |id: &str| -> &Value {
        episodes
            .iter()
            .find(|e| e["id"] == id)
            .unwrap_or_else(|| panic!("no Episode {id} in {all:#}"))
    };
    for (id, prefix) in [("pair:lhr>tlv@", "lhr>tlv"), ("pair:tlv>lhr@", "tlv>lhr")] {
        let id = format!("{id}{}", w - 168 * 60);
        let e = by_id(&id);
        assert_eq!(e["kind"], "pair", "{e:#}");
        assert_eq!(e["ongoing"], false, "{e:#}");
        assert_eq!(n(&e["start"]), w - 168 * 60);
        assert_eq!(n(&e["end"]), w - 163 * 60);
        assert_eq!(n(&e["windows"]), 6);
        assert_eq!(n(&e["score"]), 24);
        assert_eq!(e["members"].as_array().unwrap().len(), 1);
        let (s, d) = prefix.split_once('>').unwrap();
        assert_eq!(e["source"], s);
        assert_eq!(e["destination"], d);
    }
    for (id, src, dst) in [
        ("pair:lhr>ams@", "lhr", "ams"),
        ("pair:fra>lhr@", "fra", "lhr"),
    ] {
        let id = format!("{id}{}", w - 25 * 60);
        let e = by_id(&id);
        assert_eq!(e["kind"], "pair", "{e:#}");
        assert_eq!(e["ongoing"], false, "{e:#}");
        assert_eq!(n(&e["end"]), w - 25 * 60);
        assert_eq!(n(&e["windows"]), 1);
        assert_eq!(e["source"], src);
        assert_eq!(e["destination"], dst);
    }
    for e in episodes {
        if e["start"] == w - 168 * 60 || e["start"] == w - 25 * 60 {
            assert_eq!(
                e["ongoing"], false,
                "no old-start Episode is ongoing: {e:#}"
            );
            assert!(
                e["members"].as_array().unwrap().len() < 10,
                "no old-start Episode has ten LHR members: {e:#}"
            );
        }
    }
    let probe = by_id(&lhr_id);
    assert_eq!(n(&probe["start"]), lhr_start);
    assert_eq!(probe["ongoing"], true);
}

// ------------------------------------------------------- Host-suspect extra

const HOST_METROS: [&str; 5] = ["ams", "fra", "sjc", "nyc", "lhr"];

#[tokio::test]
async fn hidden_ongoing_host_suspect_episode_is_selected_and_agrees_with_every_pair() {
    let w = recent_window_start();
    let c = TestController::start(&HOST_METROS, ManualClock::at(shown_from(w))).await;
    for src in HOST_METROS {
        let mut windows: Vec<Window> = Vec::new();
        for k in -(DAY - 1 + BEFORE)..=0 {
            let mut pairs: Vec<PairWindow> = Vec::new();
            for dst in HOST_METROS.iter().copied().filter(|d| *d != src) {
                let base = base_ms(&HOST_METROS, src, dst);
                let pair = if src == "ams" && dst == "fra" && (-100..=-91).contains(&k) {
                    // One high-score ended filler Pair Episode: 10 red
                    // Windows, 10 x 4 = 40.
                    with_lost(answered(dst, &times(9, base)), 1)
                } else if src == "nyc" && matches!(dst, "ams" | "fra") && (-4..=0).contains(&k) {
                    // 300 sent / 298 answered: 0.667% loss, yellow.
                    with_lost(answered(dst, &times(298, base)), 2)
                } else {
                    answered(dst, &times(10, base))
                };
                pairs.push(pair);
            }
            let win = window(src, w + 60 * k, pairs);
            let win = if src == "nyc" && (-4..=0).contains(&k) {
                with_steal(win, 35.0)
            } else {
                win
            };
            windows.push(win);
        }
        c.transport.serve(src, export_stream(&windows, "x"));
    }
    c.collect().await;
    let c = c.restart_with_toml(&per_window_with_limit(1)).await;
    let v = c.get_json("/api/episodes").await;

    let top = v["episodes"].as_array().unwrap();
    assert_eq!(top.len(), 1, "{v:#}");
    assert_eq!(n(&v["listed"]), 1, "{v:#}");
    assert_eq!(top[0]["kind"], "pair", "{:#}", top[0]);
    assert_eq!(n(&top[0]["score"]), 40, "{:#}", top[0]);
    let host_id = format!("host_suspect:nyc@{}", w - 4 * 60);
    let ongoing = v["ongoing_probes"].as_array().unwrap();
    assert_eq!(ongoing.len(), 1, "{v:#}");
    let h = &ongoing[0];
    assert_eq!(h["id"], host_id);
    assert_eq!(h["kind"], "host_suspect");
    assert_eq!(h["probe"], "nyc");
    assert_eq!(h["ongoing"], true);
    assert_eq!(n(&h["pairs"]), 2);
    assert_eq!(n(&h["score"]), 5);
    assert_eq!(n(&h["windows"]), 5);
    assert_eq!(n(&v["ongoing_probes_total"]), 1);
    assert!(v["ongoing_probes_more"].as_array().unwrap().is_empty());
    assert!(
        !ids(&v, "episodes")
            .iter()
            .any(|id| id.starts_with("probe:nyc@"))
    );
    assert!(
        !ongoing
            .iter()
            .any(|e| e["kind"] == "probe" && e["probe"] == "nyc")
    );

    let every = c.get_json("/api/episodes?read=every-pair").await;
    assert_eq!(v["episodes"], every["episodes"]);
    assert_eq!(v["ongoing_probes"], every["ongoing_probes"]);
    assert_eq!(v["ongoing_probes_more"], every["ongoing_probes_more"]);
}

// --------------------------------------------- more than ten hidden ongoing

const SICK: [&str; 13] = [
    "ams", "bom", "cdg", "fra", "gru", "hnd", "jnb", "lhr", "nyc", "sin", "sjc", "syd", "yyz",
];
static WIDE_METROS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    let mut v = SICK.to_vec();
    v.extend(["xx", "yy", "yyz", "zz"]);
    // Preserve one entry for yyz already in SICK: the sorted Matrix order
    // used by claiming is alphabetical.
    v.sort_unstable();
    v.dedup();
    v
});
const WIDE: [&str; 16] = [
    "ams", "bom", "cdg", "fra", "gru", "hnd", "jnb", "lhr", "nyc", "sin", "sjc", "syd", "xx", "yy",
    "yyz", "zz",
];

fn wide_kind(src: &str, dst: &str, k: i64) -> Kind {
    let sick = |m: &str| SICK.contains(&m);
    if k == -200 && src == "yyz" {
        let peers: Vec<&str> = WIDE
            .iter()
            .copied()
            .filter(|m| *m != "yyz")
            .take(10)
            .collect();
        if peers.contains(&dst) {
            return Kind::Yellow;
        }
    }
    if (-4..=0).contains(&k) {
        if sick(src) && sick(dst) {
            return Kind::Red;
        }
        if (src, dst) == ("xx", "yy") {
            return Kind::Red;
        }
    }
    Kind::Ok
}

#[tokio::test]
async fn more_than_ten_hidden_ongoing_probes_disclose_ten_cards_and_bounded_summaries() {
    let w = recent_window_start();
    assert_eq!(WIDE_METROS.len(), 16, "{:?}", *WIDE_METROS);
    assert_eq!(WIDE_METROS.as_slice(), WIDE);
    let c = TestController::start(&WIDE, ManualClock::at(shown_from(w))).await;
    for src in WIDE {
        let mut windows: Vec<Window> = Vec::new();
        // zz delivers healthy through -4 and then nothing at -3..=0.
        let last_k = if src == "zz" { -4 } else { 0 };
        for k in -(DAY - 1 + BEFORE)..=last_k {
            let pairs: Vec<PairWindow> = WIDE
                .iter()
                .copied()
                .filter(|d| *d != src)
                .map(|dst| {
                    let base = base_ms(&WIDE, src, dst);
                    let kind = wide_kind(src, dst, k);
                    match kind {
                        Kind::Red => {
                            // 10 sent / 5 answered: 50% loss, red not
                            // Unreachable.
                            with_lost(answered(dst, &times(5, base)), 5)
                        }
                        _ => pair_window(dst, kind, base),
                    }
                })
                .collect();
            windows.push(window(src, w + 60 * k, pairs));
        }
        c.transport.serve(src, export_stream(&windows, "x"));
    }
    c.collect().await;
    let c = c.restart_with_toml(&per_window_with_limit(1)).await;
    let v = c.get_json("/api/episodes").await;

    assert_eq!(n(&v["count"]), 15, "{v:#}");
    assert_eq!(n(&v["listed"]), 1, "{v:#}");
    assert_eq!(n(&v["more"]), 14, "{v:#}");
    assert_eq!(n(&v["ongoing_probes_total"]), 12, "{v:#}");
    let top = v["episodes"].as_array().unwrap();
    assert_eq!(top.len(), 1);
    assert_eq!(
        top[0]["id"],
        format!("pair:xx>yy@{}", w - 4 * 60),
        "{:#}",
        top[0]
    );
    assert_eq!(top[0]["kind"], "pair");
    assert_eq!(n(&top[0]["score"]), 20);

    let ongoing = v["ongoing_probes"].as_array().unwrap();
    assert_eq!(ongoing.len(), 10, "{v:#}");
    let want_ongoing: Vec<String> = [
        "ams", "bom", "cdg", "fra", "gru", "hnd", "jnb", "lhr", "nyc", "sin",
    ]
    .iter()
    .map(|p| format!("probe:{p}@{}", w - 4 * 60))
    .collect();
    assert_eq!(ids(&v, "ongoing_probes"), want_ongoing);
    let more = v["ongoing_probes_more"].as_array().unwrap();
    assert_eq!(more.len(), 2, "{v:#}");
    let want_more: Vec<String> = ["sjc", "syd"]
        .iter()
        .map(|p| format!("probe:{p}@{}", w - 4 * 60))
        .collect();
    assert_eq!(ids(&v, "ongoing_probes_more"), want_more);
    assert_eq!(more[0]["kind"], "probe");
    assert_eq!(more[0]["probe"], "sjc");
    assert_eq!(more[0]["ongoing"], true);
    assert_eq!(more[0]["end"], Value::Null);
    assert_eq!(n(&more[0]["start"]), w - 4 * 60);
    assert_eq!(n(&more[0]["score"]), 20);
    assert_eq!(n(&more[0]["windows"]), 5);
    assert_eq!(n(&more[0]["pairs"]), 4);
    assert_eq!(n(&more[0]["worst"]), w - 4 * 60);
    assert_eq!(more[1]["probe"], "syd");
    assert_eq!(n(&more[1]["pairs"]), 2);
    assert!(more[0].get("strip").is_none() && more[0].get("members").is_none());

    let top_ids: BTreeSet<String> = ids(&v, "episodes").into_iter().collect();
    let ongoing_ids: BTreeSet<String> = ids(&v, "ongoing_probes").into_iter().collect();
    let more_ids: BTreeSet<String> = ids(&v, "ongoing_probes_more").into_iter().collect();
    assert!(top_ids.is_disjoint(&ongoing_ids));
    assert!(top_ids.is_disjoint(&more_ids));
    assert!(ongoing_ids.is_disjoint(&more_ids));
    for excluded in [
        format!("pair:xx>yy@{}", w - 4 * 60),
        format!("stale:zz@{}", w - 3 * 60),
        format!("probe:yyz@{}", w - 200 * 60),
    ] {
        let in_top = top_ids.contains(&excluded);
        assert!(
            !ongoing_ids.contains(&excluded) && !more_ids.contains(&excluded),
            "{excluded} must not appear in either ongoing collection"
        );
        if excluded.starts_with("probe:yyz") {
            assert!(!in_top, "ended Probe Episode stays outside top limit 1");
        }
    }

    // Default page: truthful disclosure, no omitted summary list.
    let (html, _) = c
        .get_text(&format!(
            "/triage?range=24h&family=ipv4&protocol=tcp&window={w}"
        ))
        .await;
    assert!(html.contains("Showing 10 of 12"), "{html:.2000}");
    assert!(html.contains("2 more"), "{html:.2000}");
    let want_link = format!(
        "/triage?range=24h&family=ipv4&protocol=tcp&window={w}&ongoing=all#ongoing-probes-omitted"
    );
    let page = Html::parse_document(&html);
    let link = page
        .select(&sel("a[href*='ongoing=all']"))
        .next()
        .expect("disclosure link")
        .value()
        .attr("href")
        .unwrap()
        .to_string();
    assert_eq!(link, want_link, "disclosure link");
    assert!(
        page.select(&sel("ul.ongoing-summaries")).next().is_none(),
        "the default page must not render omitted summaries"
    );
    assert!(
        page.select(&sel("li[data-id^='probe:sjc@']"))
            .next()
            .is_none()
            && page
                .select(&sel("li[data-id^='probe:syd@']"))
                .next()
                .is_none()
    );
    assert_unique_ids(&html);
    assert_no_script_or_external(&html);

    // `?ongoing=all` reveals the bounded summary list from the same model.
    let (all_html, _) = c
        .get_text(&format!(
            "/triage?range=24h&family=ipv4&protocol=tcp&window={w}&ongoing=all"
        ))
        .await;
    assert_no_script_or_external(&all_html);
    let all_page = Html::parse_document(&all_html);
    let omitted = all_page
        .select(&sel("#ongoing-probes-omitted"))
        .next()
        .expect("omitted summary section");
    let omitted_text = text(omitted);
    assert!(omitted_text.contains(&want_more[0]), "{omitted_text}");
    assert!(omitted_text.contains(&want_more[1]), "{omitted_text}");
    assert!(!omitted_text.contains("probe:yyz"), "{omitted_text}");
    assert_eq!(omitted.select(&sel("li")).count(), 2);
    assert!(omitted_text.contains(&format!("{} full cards", 10)));
    assert!(omitted_text.contains("triage.episode_limit"));
    assert_unique_ids(&all_html);

    // Invalid and misplaced presentation flags are refused.
    assert_eq!(
        c.get_status(&format!(
            "/triage?range=24h&family=ipv4&protocol=tcp&window={w}&ongoing=bogus"
        ))
        .await
        .0,
        400
    );
    assert_eq!(c.get_status("/triage?ongoing=all").await.0, 400);
    assert_eq!(c.get_status("/api/problems?ongoing=all").await.0, 400);

    // Raise the limit with thresholds preserved: all 15 Episodes are shown
    // in their expected kinds and end states, and no hidden extras remain.
    let c = c.restart_with_toml(&per_window_with_limit(50)).await;
    let all = c.get_json("/api/episodes").await;
    assert_eq!(n(&all["count"]), 15, "{all:#}");
    assert_eq!(n(&all["listed"]), 15, "{all:#}");
    assert!(all["ongoing_probes"].as_array().unwrap().is_empty());
    assert!(all["ongoing_probes_more"].as_array().unwrap().is_empty());
    assert_eq!(n(&all["ongoing_probes_total"]), 0);
    let episodes = all["episodes"].as_array().unwrap();
    let get = |id: &String| -> &Value {
        episodes
            .iter()
            .find(|e| e["id"] == id.as_str())
            .unwrap_or_else(|| panic!("missing {id} in {all:#}"))
    };
    let ended = get(&format!("probe:yyz@{}", w - 200 * 60));
    assert_eq!(ended["kind"], "probe");
    assert_eq!(ended["ongoing"], false);
    assert_eq!(n(&ended["windows"]), 1);
    assert_eq!(n(&ended["score"]), 1);
    assert_eq!(n(&ended["pairs"]), 10);
    assert_eq!(ended["start"], n(&Value::from(w - 200 * 60)));
    let stale = get(&format!("stale:zz@{}", w - 3 * 60));
    assert_eq!(stale["kind"], "stale");
    assert_eq!(stale["ongoing"], true);
    assert_eq!(n(&stale["score"]), 8);
    let pair = get(&format!("pair:xx>yy@{}", w - 4 * 60));
    assert_eq!(pair["kind"], "pair");
    assert_eq!(pair["ongoing"], true);
    assert_eq!(n(&pair["score"]), 20);
    for probe in [
        "ams", "bom", "cdg", "fra", "gru", "hnd", "jnb", "lhr", "nyc", "sin", "sjc", "syd",
    ] {
        let id = format!("probe:{probe}@{}", w - 4 * 60);
        let e = get(&id);
        assert_eq!(e["kind"], "probe", "{id}: {e:#}");
        assert_eq!(e["ongoing"], true, "{id}: {e:#}");
        assert_eq!(n(&e["start"]), w - 4 * 60);
        assert_eq!(n(&e["score"]), 20);
    }
}
