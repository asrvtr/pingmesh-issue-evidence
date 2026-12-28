//! Seam 2: **the shape of a day's Episode, and getting from it to the Pair
//! page** (ticket 04 of `triage-24h`), observed over HTTP through the JSON
//! (`/api/episodes`) and the HTML (`/triage?range=24h`), next to the Matrix
//! and Now-range JSON it must agree with. Fake Agents, a manual clock and
//! real ClickHouse.
//!
//! Each Episode draws the whole day in **slots of 15 Windows**: 96 slots,
//! each showing the worst state of its Windows, and how many of its 15
//! Windows the Episode held (`claimed`), so a slot that was bad throughout
//! is told from one that was bad for a moment. A slot nothing was measured
//! in (`unmeasured`) is told from a Healthy one.
//!
//! **The scripted day.** Five Metros, so twenty Pairs, with the Baselines of
//! `tests/triage_probe_episodes.rs` (10 ms x (1 + |i - j|) over `FIVE`). The
//! Windows of the range are indexed `idx = k + 1439` for `k` in
//! -1439..=0, `k` being the offset from the current Window; slot `s` holds
//! `idx` in `15 s ..= 15 s + 14`. Every Probe delivers every Window of the
//! day and the twenty-one before it, except where the table says so. With
//! `loss_windows = 1` each Window is judged on its own Pings. A Probe is
//! sick at three bad Pairs of its eight, and the script never gives a Probe
//! three at once except `sjc` in its event, so nothing else is claimed by a
//! Probe.
//!
//! | Pair, Windows                          | Scripted | Episode |
//! |----------------------------------------|----------|---------|
//! | `ams>lhr`, every Window of the day     | Unreachable | **bad all day**: 1,440 Windows, ongoing, 1,440 x 10 = 14,400. All 96 slots Unreachable, all 15 claimed |
//! | `fra>nyc`, `idx % 5 < 2`               | yellow (so 2 Windows yellow, 3 Healthy, again and again) | **flapped all day**: one Episode (3 quiet Windows are under the gap of 5) from idx 0 to idx 1436, so 1,437 Windows, ended; 288 x 2 = 576 yellow, 861 quiet, score 576. All 96 slots yellow, but 6 of 15 claimed in each |
//! | `nyc>lhr`, -700..=-681 / -680..=-671 / -670..=-661 | yellow / red / yellow | 40 Windows, 20 + 10 x 4 + 10 = **70**; worst Window -680 (not its start, -700). Slot 49 (idx 735..749): yellow, 11 claimed; slot 50 (750..764): red, 15; slot 51 (765..779): red, 14 |
//! | `sjc>ams`, `sjc>fra`, `sjc>nyc`, -404..=-402 | yellow | |
//! | the same three, -401..=-400; `sjc>lhr`, -401..=-400 | Unreachable; red | `probe:sjc`: 5 Windows, 3 x 1 + 2 x 10 = **23**, 4 Pairs; worst Window -401 (the first Unreachable one with four Pairs). Slot 69 (idx 1035..1049): Unreachable, 5 claimed |
//! | `sjc>ams`, -424..=-405                 | yellow, alone | `pair:sjc>ams`: 20 Windows, **20**. Slot 67 (1005..1019): yellow, 5 claimed; slot 68: yellow, 15; slot 69: bad on the Matrix at -404..-400 but held by `probe:sjc`, so `elsewhere`, 0 claimed |
//! | `lhr>nyc`, -1000..=-981                | yellow   | `pair:lhr>nyc`: 20 Windows, **20**. Its row is **absent** for -1439..=-1200 (idx 0..239: slots 0..=15 `unmeasured`), and `lhr` **delivers nothing** for -1109..=-1050 (idx 330..389: slots 22..=25 `stale`). Slot 29 (435..449): yellow, 11 claimed; slot 30 (450..464): yellow, 9 |
//! | `lhr` delivers nothing, -1109..=-1050  |          | `stale:lhr`: 60 Windows, 60 x 2 = **120**; slots 22..=25 Stale, all 15 claimed |
//! | `ams>sjc`, -310 only                   | yellow   | `pair:ams>sjc`: 1 Window, **1**. Slot 75 (idx 1125..1139): yellow, 1 claimed, the other 14 Healthy |
//!
//! So, worst first: 14,400, 576, 120, 70, 23, then the two that tie on 20
//! (the later start, `sjc>ams`, first), then 1.

mod support;

use std::collections::HashMap;
use std::sync::Mutex;

use pingmesh_export::{PairWindow, Window};
use scraper::{ElementRef, Html, Selector};
use serde_json::Value;
use support::*;

const FIVE: [&str; 5] = ["ams", "fra", "sjc", "nyc", "lhr"];
/// The Windows of the day range, and the slots they are drawn in.
const DAY: i64 = 1440;
const SLOT: i64 = 15;
const SLOTS: usize = 96;
/// Windows before the range are delivered too: the Baseline comes from them.
const BEFORE: i64 = 21;
const PER_WINDOW_LOSS: &str = "[thresholds]\nloss_windows = 1\nloss_min_pings = 10\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Ok,
    Yellow,
    Red,
    Down,
    /// The source delivers its Window but holds no row for the Pair.
    Absent,
}

fn base_ms(a: &str, b: &str) -> f64 {
    let pos = |m: &str| FIVE.iter().position(|x| *x == m).unwrap() as i64;
    10.0 * (1 + (pos(a) - pos(b)).abs()) as f64
}

/// The scripted day of this module's doc.
fn scripted(src: &str, dst: &str, k: i64) -> Kind {
    let in_day = k >= -(DAY - 1);
    match (src, dst) {
        ("ams", "lhr") if in_day => Kind::Down,
        ("fra", "nyc") if in_day && (k + DAY - 1).rem_euclid(5) < 2 => Kind::Yellow,
        ("nyc", "lhr") if (-700..=-681).contains(&k) || (-670..=-661).contains(&k) => Kind::Yellow,
        ("nyc", "lhr") if (-680..=-671).contains(&k) => Kind::Red,
        ("sjc", "ams" | "fra" | "nyc") if (-404..=-402).contains(&k) => Kind::Yellow,
        ("sjc", "ams" | "fra" | "nyc") if (-401..=-400).contains(&k) => Kind::Down,
        ("sjc", "lhr") if (-401..=-400).contains(&k) => Kind::Red,
        ("sjc", "ams") if (-424..=-405).contains(&k) => Kind::Yellow,
        ("lhr", "nyc") if (-1000..=-981).contains(&k) => Kind::Yellow,
        ("lhr", "nyc") if (-1439..=-1200).contains(&k) => Kind::Absent,
        ("ams", "sjc") if k == -310 => Kind::Yellow,
        _ => Kind::Ok,
    }
}

/// `lhr` delivers nothing for sixty Windows.
fn delivers(src: &str, k: i64) -> bool {
    !(src == "lhr" && (-1109..=-1050).contains(&k))
}

fn pair_window(src: &str, dst: &str, k: i64) -> Option<PairWindow> {
    let base = base_ms(src, dst);
    match scripted(src, dst, k) {
        Kind::Ok => Some(answered(dst, &times(10, base))),
        Kind::Yellow => Some(answered(dst, &times(10, base + 7.0))),
        Kind::Red => Some(answered(dst, &times(10, base + 20.0))),
        Kind::Down => Some(unanswered(dst, 10)),
        Kind::Absent => None,
    }
}

struct Mesh {
    c: TestController,
    /// The current Window.
    w: i64,
    /// The Matrix JSON by Window, so a slot's fifteen are read once.
    matrices: Mutex<HashMap<i64, Value>>,
}

async fn day() -> Mesh {
    let w = recent_window_start();
    let c = TestController::start(&FIVE, ManualClock::at(shown_from(w))).await;
    for src in FIVE {
        let mut windows: Vec<Window> = Vec::new();
        for k in -(DAY - 1 + BEFORE)..=0 {
            if !delivers(src, k) {
                continue;
            }
            let pairs: Vec<PairWindow> = FIVE
                .iter()
                .filter(|d| **d != src)
                .filter_map(|d| pair_window(src, d, k))
                .collect();
            windows.push(window(src, w + 60 * k, pairs));
        }
        c.transport.serve(src, export_stream(&windows, "x"));
    }
    c.collect().await;
    let c = c.restart_with_toml(PER_WINDOW_LOSS).await;
    Mesh {
        c,
        w,
        matrices: Mutex::new(HashMap::new()),
    }
}

// ------------------------------------------------------------ reading it

fn episodes(v: &Value) -> &Vec<Value> {
    v["episodes"].as_array().expect("episodes")
}

fn n(v: &Value) -> i64 {
    v.as_i64().unwrap_or_else(|| panic!("not a number: {v}"))
}

fn one<'a>(v: &'a Value, prefix: &str) -> &'a Value {
    let found: Vec<&Value> = episodes(v)
        .iter()
        .filter(|e| e["id"].as_str().unwrap().starts_with(&format!("{prefix}@")))
        .collect();
    assert_eq!(found.len(), 1, "one Episode for {prefix} in {v:#}");
    found[0]
}

fn letter(cell: &Value) -> char {
    match (cell["state"].as_str().unwrap(), cell["level"].as_str()) {
        ("healthy", _) => 'h',
        ("degraded", Some("yellow")) => 'y',
        ("degraded", Some("red")) => 'r',
        ("unreachable", _) => 'u',
        ("stale", _) => 's',
        _ => '-',
    }
}

/// The slot `i` of an Episode as (state, claimed).
fn slot(e: &Value, i: usize) -> (String, i64) {
    let s = &e["strip"][i];
    (s["state"].as_str().unwrap().to_string(), n(&s["claimed"]))
}

impl Mesh {
    fn range_start(&self) -> i64 {
        self.w - (DAY - 1) * 60
    }

    async fn episodes(&self) -> Value {
        self.c.get_json("/api/episodes").await
    }

    async fn matrix(&self, at: i64) -> Value {
        if let Some(m) = self.matrices.lock().unwrap().get(&at) {
            return m.clone();
        }
        let m = self
            .c
            .get_json(&format!("/api/matrix?family=ipv4&protocol=tcp&window={at}"))
            .await;
        self.matrices.lock().unwrap().insert(at, m.clone());
        m
    }

    /// What the Matrix says about a Pair in each of a slot's fifteen
    /// Windows, as letters (`h`ealthy, `y`ellow, `r`ed, `u`nreachable,
    /// `s`tale, `-` for no data).
    async fn slot_letters(&self, src: &str, dst: &str, slot: usize) -> String {
        let mut out = String::new();
        for j in 0..SLOT {
            let at = self.range_start() + (slot as i64 * SLOT + j) * 60;
            out.push(letter(cell(&self.matrix(at).await, src, dst)));
        }
        out
    }
}

// ----------------------------------------------------- the page's helpers

fn sel(css: &str) -> Selector {
    Selector::parse(css).unwrap()
}

fn text(e: ElementRef) -> String {
    e.text()
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The `details.epi` of the Episode whose id starts with `prefix@`.
fn details<'a>(page: &'a Html, prefix: &str) -> ElementRef<'a> {
    let found: Vec<ElementRef> = page
        .select(&sel("details.epi"))
        .filter(|d| {
            d.value()
                .attr("data-id")
                .unwrap()
                .starts_with(&format!("{prefix}@"))
        })
        .collect();
    assert_eq!(found.len(), 1, "one details for {prefix}");
    found[0]
}

/// The marks of an Episode's strip, oldest first.
fn marks<'a>(d: ElementRef<'a>) -> Vec<ElementRef<'a>> {
    d.select(&sel("ol.strip.day li")).collect()
}

fn attr<'a>(e: ElementRef<'a>, name: &str) -> &'a str {
    e.value()
        .attr(name)
        .unwrap_or_else(|| panic!("no {name} on {}", e.html()))
}

/// The screen-reader sentence of an Episode's strip.
fn sentence(d: ElementRef) -> String {
    d.select(&sel("summary .sr"))
        .map(text)
        .find(|t| t.starts_with("Past 24 hours"))
        .unwrap_or_else(|| panic!("no strip sentence in {}", d.html()))
}

/// The cells of a Pair table, row by row, without the links.
fn table(d: ElementRef) -> Vec<Vec<String>> {
    d.select(&sel("table.pairs tbody tr"))
        .map(|tr| tr.select(&sel("td")).map(text).collect())
        .collect()
}

// ------------------------------------------- bad all day, and flapped all day

#[tokio::test]
async fn an_episode_bad_all_day_and_one_that_flapped_all_day_are_told_apart_by_their_strips() {
    let mesh = day().await;
    let v = mesh.episodes().await;
    assert_eq!(n(&v["slot_windows"]), SLOT);

    // `ams>lhr` is Unreachable in every Window of the day: ongoing, 1,440
    // Windows at 10 each.
    let all_day = one(&v, "pair:ams>lhr");
    assert_eq!(all_day["ongoing"], true);
    assert_eq!(n(&all_day["windows"]), 1440);
    assert_eq!(n(&all_day["score"]), 14_400);
    // `fra>nyc` is yellow for 2 Windows in every 5: one Episode (the three
    // Healthy Windows are under the gap of five) from the first Window to
    // idx 1436, so 1,437 Windows, 288 x 2 = 576 of them yellow.
    let flapped = one(&v, "pair:fra>nyc");
    assert_eq!(flapped["ongoing"], false);
    assert_eq!(n(&flapped["windows"]), 1437);
    assert_eq!(n(&flapped["window_counts"]["yellow"]), 576);
    assert_eq!(n(&flapped["window_counts"]["quiet"]), 861);
    assert_eq!(n(&flapped["score"]), 576);
    assert_eq!(n(&flapped["end"]), mesh.w - 3 * 60);

    // Their strips show the same worst state in every slot...
    assert_eq!(all_day["strip"].as_array().unwrap().len(), SLOTS);
    assert_eq!(flapped["strip"].as_array().unwrap().len(), SLOTS);
    for i in 0..SLOTS {
        // ...but one holds every Window of each slot and the other six of
        // its fifteen.
        assert_eq!(
            slot(all_day, i),
            ("unreachable".to_string(), 15),
            "slot {i}"
        );
        assert_eq!(slot(flapped, i), ("yellow".to_string(), 6), "slot {i}");
    }

    // The Matrix agrees, Window by Window, in the first, a middle and the
    // last slot.
    for s in [0, 47, 95] {
        assert_eq!(mesh.slot_letters("ams", "lhr", s).await, "uuuuuuuuuuuuuuu");
        assert_eq!(mesh.slot_letters("fra", "nyc", s).await, "yyhhhyyhhhyyhhh");
    }

    // The page tells them apart too, in shape, in words and in the sentence
    // a screen reader reads.
    let (html, _) = mesh.c.get_text("/triage?range=24h").await;
    let page = Html::parse_document(&html);
    let (a, f) = (
        details(&page, "pair:ams>lhr"),
        details(&page, "pair:fra>nyc"),
    );
    let (ma, mf) = (marks(a), marks(f));
    assert_eq!((ma.len(), mf.len()), (SLOTS, SLOTS));
    for i in 0..SLOTS {
        assert_eq!(attr(ma[i], "data-state"), "unreachable");
        assert_eq!(attr(mf[i], "data-state"), "yellow");
        assert_eq!(attr(ma[i], "data-coverage"), "whole");
        assert_eq!(attr(mf[i], "data-coverage"), "part");
        assert!(ma[i].value().classes().any(|c| c == "whole"));
        assert!(mf[i].value().classes().any(|c| c == "part"));
        assert_eq!(attr(ma[i], "data-claimed"), "15");
        assert_eq!(attr(mf[i], "data-claimed"), "6");
        assert!(
            attr(ma[i], "title").ends_with("15 min: Unreachable throughout"),
            "{}",
            attr(ma[i], "title")
        );
        assert!(
            attr(mf[i], "title").ends_with("15 min: Degraded (yellow) in 6 of 15 Windows"),
            "{}",
            attr(mf[i], "title")
        );
    }
    assert_eq!(
        sentence(a),
        "Past 24 hours in slots of 15 minutes, the worst state in each: \
         Unreachable throughout for the last 96 slots. The Episode holds 1440 of 1440 Windows."
    );
    assert_eq!(
        sentence(f),
        "Past 24 hours in slots of 15 minutes, the worst state in each: \
         Degraded (yellow) in part of each slot for the last 96 slots. \
         The Episode holds 576 of 1440 Windows."
    );
}

// ------------------------------------------ never measured, and Healthy

#[tokio::test]
async fn a_stretch_that_was_never_measured_is_shown_differently_from_one_that_was_healthy() {
    let mesh = day().await;
    let v = mesh.episodes().await;

    // `lhr>nyc` is yellow for 20 Windows (idx 439..458). Its row is absent
    // for idx 0..239 (the source delivered; the Pair has nothing), and
    // `lhr` delivers nothing for idx 330..389.
    let e = one(&v, "pair:lhr>nyc");
    assert_eq!(n(&e["windows"]), 20);
    assert_eq!(n(&e["score"]), 20);
    assert_eq!(n(&e["start"]), mesh.w - 1000 * 60);

    for s in 0..=15 {
        assert_eq!(slot(e, s), ("unmeasured".to_string(), 0), "slot {s}");
    }
    for s in 16..=21 {
        assert_eq!(slot(e, s), ("healthy".to_string(), 0), "slot {s}");
    }
    for s in 22..=25 {
        assert_eq!(slot(e, s), ("stale".to_string(), 0), "slot {s}");
    }
    for s in 26..=28 {
        assert_eq!(slot(e, s), ("healthy".to_string(), 0), "slot {s}");
    }
    assert_eq!(slot(e, 29), ("yellow".to_string(), 11));
    assert_eq!(slot(e, 30), ("yellow".to_string(), 9));
    for s in 31..SLOTS {
        assert_eq!(slot(e, s), ("healthy".to_string(), 0), "slot {s}");
    }

    // What the Matrix says of the same Windows: no data, Healthy, Stale.
    assert_eq!(mesh.slot_letters("lhr", "nyc", 0).await, "---------------");
    assert_eq!(mesh.slot_letters("lhr", "nyc", 15).await, "---------------");
    assert_eq!(mesh.slot_letters("lhr", "nyc", 16).await, "hhhhhhhhhhhhhhh");
    assert_eq!(mesh.slot_letters("lhr", "nyc", 22).await, "sssssssssssssss");
    assert_eq!(mesh.slot_letters("lhr", "nyc", 25).await, "sssssssssssssss");
    assert_eq!(mesh.slot_letters("lhr", "nyc", 29).await, "hhhhyyyyyyyyyyy");
    assert_eq!(mesh.slot_letters("lhr", "nyc", 30).await, "yyyyyyyyyhhhhhh");

    // The page draws them differently: not just another colour.
    let (html, _) = mesh.c.get_text("/triage?range=24h").await;
    let page = Html::parse_document(&html);
    let m = marks(details(&page, "pair:lhr>nyc"));
    let (unmeasured, healthy) = (m[0], m[16]);
    assert_eq!(attr(unmeasured, "data-state"), "unmeasured");
    assert_eq!(attr(healthy, "data-state"), "healthy");
    assert_ne!(attr(unmeasured, "class"), attr(healthy, "class"));
    assert_ne!(text(unmeasured), text(healthy), "a glyph for each");
    assert!(!text(unmeasured).is_empty() && !text(healthy).is_empty());
    assert!(attr(unmeasured, "title").ends_with("Not measured"));
    assert!(attr(healthy, "title").ends_with("Healthy"));
}

// ------------------------------------------------------- worst state wins

#[tokio::test]
async fn the_worst_state_in_a_slot_is_the_one_shown_and_a_single_bad_window_is_not_lost() {
    let mesh = day().await;
    let v = mesh.episodes().await;

    // `ams>sjc` is yellow in the Window at -310 alone: idx 1129, position 4
    // of slot 75. One Episode of one Window, score 1.
    let single = one(&v, "pair:ams>sjc");
    assert_eq!((n(&single["windows"]), n(&single["score"])), (1, 1));
    for s in 0..SLOTS {
        let expected = if s == 75 {
            ("yellow".to_string(), 1)
        } else {
            ("healthy".to_string(), 0)
        };
        assert_eq!(slot(single, s), expected, "slot {s}");
    }
    assert_eq!(
        mesh.slot_letters("ams", "sjc", 75).await,
        "hhhhyhhhhhhhhhh",
        "one yellow Window among fourteen Healthy ones"
    );

    // `nyc>lhr` is yellow, then red for ten Windows, then yellow: the slots
    // that hold red show red even where most of their Windows are yellow.
    let mixed = one(&v, "pair:nyc>lhr");
    assert_eq!(n(&mixed["windows"]), 40);
    assert_eq!(n(&mixed["score"]), 70, "20 + 10 x 4 + 10");
    assert_eq!(slot(mixed, 48), ("healthy".to_string(), 0));
    assert_eq!(slot(mixed, 49), ("yellow".to_string(), 11));
    assert_eq!(slot(mixed, 50), ("red".to_string(), 15));
    assert_eq!(slot(mixed, 51), ("red".to_string(), 14));
    assert_eq!(slot(mixed, 52), ("healthy".to_string(), 0));
    assert_eq!(mesh.slot_letters("nyc", "lhr", 49).await, "hhhhyyyyyyyyyyy");
    assert_eq!(mesh.slot_letters("nyc", "lhr", 50).await, "yyyyyyyyyrrrrrr");
    assert_eq!(
        mesh.slot_letters("nyc", "lhr", 51).await,
        "rrrryyyyyyyyyyh",
        "ten yellow Windows and four red: the slot is red"
    );

    // A bad Pair another Episode counted is not Healthy and not this
    // Episode's: `sjc>ams` is bad -404..=-400 inside `sjc`'s event.
    let alone = one(&v, "pair:sjc>ams");
    assert_eq!(n(&alone["windows"]), 20);
    assert_eq!(n(&alone["score"]), 20);
    assert_eq!(slot(alone, 67), ("yellow".to_string(), 5));
    assert_eq!(slot(alone, 68), ("yellow".to_string(), 15));
    assert_eq!(slot(alone, 69), ("elsewhere".to_string(), 0));
    assert_eq!(slot(alone, 70), ("healthy".to_string(), 0));
    assert_eq!(
        mesh.slot_letters("sjc", "ams", 69).await,
        "yyyuuhhhhhhhhhh",
        "the Matrix calls them bad; the Probe Episode holds them"
    );

    // The event itself: five Windows, 3 x 1 + 2 x 10 = 23, four Pairs.
    let event = one(&v, "probe:sjc");
    assert_eq!(n(&event["windows"]), 5);
    assert_eq!(n(&event["score"]), 23);
    assert_eq!(n(&event["pairs"]), 4);
    assert_eq!(slot(event, 69), ("unreachable".to_string(), 5));
    // Its own Pairs were bad before it, counted in `sjc>ams`'s Episode:
    // not Healthy, and not this Episode's.
    assert_eq!(slot(event, 68), ("elsewhere".to_string(), 0));
    assert_eq!(slot(event, 67), ("elsewhere".to_string(), 0));
    assert_eq!(slot(event, 66), ("healthy".to_string(), 0));
    assert_eq!(slot(event, 70), ("healthy".to_string(), 0));
}

// ------------------------------------------- legible without colour

#[tokio::test]
async fn the_strip_says_the_same_without_colour_and_reads_as_a_sentence() {
    let mesh = day().await;
    let (html, _) = mesh.c.get_text("/triage?range=24h").await;
    let page = Html::parse_document(&html);

    // Every mark has a glyph, a title and a state; no two states share a
    // glyph, and the glyph is hidden from a screen reader because the title
    // and the sentence say it.
    let mut glyphs: HashMap<String, String> = HashMap::new();
    for d in page.select(&sel("details.epi")) {
        let strip = d.select(&sel("ol.strip.day")).next().unwrap();
        assert!(attr(strip, "aria-label").starts_with("Worst state in each of the 96 slots"));
        for li in marks(d) {
            let state = attr(li, "data-state").to_string();
            let glyph = text(li);
            assert!(!glyph.is_empty(), "{state}: a mark with no glyph");
            assert!(!attr(li, "title").is_empty());
            assert!(
                li.select(&sel("span[aria-hidden=true]")).next().is_some(),
                "{state}: glyph not hidden from a screen reader"
            );
            if let Some(previous) = glyphs.insert(state.clone(), glyph.clone()) {
                assert_eq!(previous, glyph, "{state} changes its glyph");
            }
        }
    }
    let states: Vec<&str> = {
        let mut s: Vec<&str> = glyphs.keys().map(String::as_str).collect();
        s.sort();
        s
    };
    assert_eq!(
        states,
        [
            "elsewhere",
            "healthy",
            "red",
            "stale",
            "unmeasured",
            "unreachable",
            "yellow"
        ]
    );
    let mut distinct: Vec<&String> = glyphs.values().collect();
    distinct.sort();
    distinct.dedup();
    assert_eq!(
        distinct.len(),
        glyphs.len(),
        "two states share a glyph: {glyphs:?}"
    );

    // The sentence for `lhr>nyc`, newest first: 65 Healthy slots (31..=95),
    // two partly yellow (29, 30), three Healthy (26..=28), four Stale
    // (22..=25), six Healthy (16..=21), sixteen not measured (0..=15).
    let e = details(&page, "pair:lhr>nyc");
    assert_eq!(
        sentence(e),
        "Past 24 hours in slots of 15 minutes, the worst state in each: \
         Healthy for the last 65 slots, \
         before that Degraded (yellow) in part of each slot for 2 slots, \
         before that Healthy for 3 slots, \
         before that Stale for 4 slots, \
         before that Healthy for 6 slots, \
         before that Not measured for 16 slots. \
         The Episode holds 20 of 1440 Windows."
    );
    // The elsewhere mark says what it is in words: historical/separate
    // member-Pair claims do not set this Episode's Start.
    let alone = details(&page, "pair:sjc>ams");
    let m = marks(alone);
    let title = attr(m[69], "title");
    for phrase in [
        "Bad, but counted in another Episode",
        "member Pair",
        "this Episode's claim",
        "does not move its Start",
    ] {
        assert!(title.contains(phrase), "elsewhere title missing {phrase:?}: {title}");
    }
    let sr = sentence(alone);
    for phrase in [
        "Bad, but counted in another Episode",
        "member Pair",
        "this Episode's claim",
        "does not move its Start",
    ] {
        assert!(sr.contains(phrase), "elsewhere screen-reader sentence missing {phrase:?}: {sr}");
    }
    let strip_key = text(page.select(&sel("#strip-key")).next().unwrap());
    for phrase in [
        "Elsewhere",
        "member Pair",
        "older or separate history",
        "does not set this Episode's Start",
        "add claimed Windows",
        "quiet Windows inside a merged run still count toward this Episode's duration",
    ] {
        assert!(strip_key.contains(phrase), "#strip-key missing {phrase:?}: {strip_key}");
    }

    // The Now range's rules for the page.
    assert!(!html.contains("<script"), "the page has a script");
    assert!(
        !html.contains("http://") && !html.contains("https://"),
        "an external URL"
    );
}

// ------------------------------------------------ opening an Episode

#[tokio::test]
async fn opening_an_episode_lists_its_pairs_with_the_figures_the_now_range_gives() {
    let mesh = day().await;
    let v = mesh.episodes().await;

    // Which Pairs a Probe Episode covers, as of its worst Window: `sjc` is
    // Unreachable to `ams`, `fra` and `nyc` and red to `lhr` in -401.
    let event = one(&v, "probe:sjc");
    assert_eq!(n(&event["worst"]), mesh.w - 401 * 60);
    let members = event["members"].as_array().unwrap();
    assert_eq!(members.len(), 4);
    let listed: Vec<(String, &str)> = members
        .iter()
        .map(|m| {
            (
                format!(
                    "{}>{}",
                    m["source"].as_str().unwrap(),
                    m["destination"].as_str().unwrap()
                ),
                match m["level"].as_str() {
                    Some(level) => level,
                    None => m["state"].as_str().unwrap(),
                },
            )
        })
        .collect();
    assert_eq!(
        listed.last().unwrap(),
        &("sjc>lhr".to_string(), "red"),
        "worst first: {listed:?}"
    );
    let mut named: Vec<&str> = listed.iter().map(|(p, _)| p.as_str()).collect();
    named.sort();
    assert_eq!(named, ["sjc>ams", "sjc>fra", "sjc>lhr", "sjc>nyc"]);
    assert_eq!(
        listed.iter().filter(|(_, s)| *s == "unreachable").count(),
        3,
        "{listed:?}"
    );

    // The figures are the Now range's: at that Window the Now range's
    // Problem `probe:sjc` lists the same four Pairs with the same numbers.
    let now = mesh
        .c
        .get_json(&format!("/api/problems?window={}", event["worst"]))
        .await;
    let problem = now["problems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "probe:sjc")
        .unwrap_or_else(|| panic!("no probe:sjc in {now:#}"));
    assert_eq!(
        event["members"], problem["pairs"],
        "same figures, same order"
    );

    // A Pair Episode, whose worst Window is not its start.
    let mixed = one(&v, "pair:nyc>lhr");
    assert_eq!(n(&mixed["worst"]), mesh.w - 680 * 60);
    assert_eq!(mixed["members"].as_array().unwrap().len(), 1);
    let now = mesh
        .c
        .get_json(&format!("/api/problems?window={}", mixed["worst"]))
        .await;
    let problem = now["problems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "pair:nyc>lhr")
        .unwrap();
    assert_eq!(mixed["members"], problem["pairs"]);
    // ...which are the Matrix's own numbers for that Window.
    let m = &mixed["members"][0];
    let matrix = mesh.matrix(mesh.w - 680 * 60).await;
    let c = cell(&matrix, "nyc", "lhr");
    assert_eq!(m["state"], c["state"]);
    assert_eq!(m["level"], c["level"]);
    assert_eq!(m["p50_ms"], c["p50_ms"]);
    assert_eq!(m["baseline_ms"], c["baseline_ms"]);
    assert_eq!(m["state"], "degraded");
    assert_eq!(m["level"], "red");
    assert_eq!(m["loss_pct"], 0.0);

    // A Stale Probe's Pairs are unknown, not bad: none are listed, as in
    // the Now range.
    let stale = one(&v, "stale:lhr");
    assert_eq!(n(&stale["pairs"]), 4);
    assert_eq!(stale["members"].as_array().unwrap().len(), 0);

    // The page: the same table, cell for cell, as the Now range's page at
    // the Episode's worst Window.
    let (html, _) = mesh.c.get_text("/triage?range=24h").await;
    let page = Html::parse_document(&html);
    let (now_html, _) = mesh
        .c
        .get_text(&format!("/triage?window={}", event["worst"]))
        .await;
    let now_page = Html::parse_document(&now_html);
    let now_details = now_page
        .select(&sel("details.prob"))
        .find(|d| d.value().attr("data-id") == Some("probe:sjc"))
        .unwrap();
    let rows = table(details(&page, "probe:sjc"));
    assert_eq!(rows.len(), 4);
    assert_eq!(rows, table(now_details));
    // Its columns, as on the Now range.
    let head: Vec<String> = details(&page, "probe:sjc")
        .select(&sel("table.pairs thead th"))
        .map(text)
        .collect();
    assert_eq!(
        head,
        ["Pair", "p50 ms", "Baseline", "Drift", "Loss", "State"]
    );
    assert_eq!(rows[3][0], "sjc \u{2192} lhr");
    assert!(rows[3][5].contains("Degraded (red)"), "{:?}", rows[3]);
    assert!(rows[0][5].contains("Unreachable"), "{:?}", rows[0]);

    // And the Stale Episode says so rather than listing nothing silently.
    assert!(text(details(&page, "stale:lhr")).contains("No Pairs are listed"));
}

// ----------------------------------------------- following a Pair out

#[tokio::test]
async fn following_a_pair_out_of_an_episode_opens_it_at_the_episodes_worst_window() {
    let mesh = day().await;
    let v = mesh.episodes().await;
    let (html, _) = mesh.c.get_text("/triage?range=24h").await;
    let page = Html::parse_document(&html);

    // `nyc>lhr` started at -700 and was worst (red) from -680: the first
    // Window of the worst state. Found from the Matrix, not from the script.
    let mixed = one(&v, "pair:nyc>lhr");
    assert_eq!(n(&mixed["start"]), mesh.w - 700 * 60);
    let mut first_red = None;
    for k in -700..=-661 {
        let m = mesh.matrix(mesh.w + k * 60).await;
        if letter(cell(&m, "nyc", "lhr")) == 'r' {
            first_red = Some(k);
            break;
        }
    }
    assert_eq!(first_red, Some(-680));
    assert_eq!(n(&mixed["worst"]), mesh.w - 680 * 60);

    // The worst Window of each Episode, worked out by hand: the first
    // Window of the worst state, with the most Pairs.
    let worst_at = |prefix: &str| n(&one(&v, prefix)["worst"]);
    assert_eq!(worst_at("pair:ams>lhr"), mesh.range_start());
    assert_eq!(worst_at("pair:fra>nyc"), mesh.range_start());
    assert_eq!(
        worst_at("probe:sjc"),
        mesh.w - 401 * 60,
        "not -404, where it began"
    );
    assert_eq!(worst_at("pair:sjc>ams"), mesh.w - 424 * 60);
    assert_eq!(worst_at("pair:lhr>nyc"), mesh.w - 1000 * 60);
    assert_eq!(worst_at("pair:ams>sjc"), mesh.w - 310 * 60);
    assert_eq!(worst_at("stale:lhr"), mesh.w - 1109 * 60);

    // Every Pair link in every Episode opens the Pair page at that Window,
    // never at now.
    let mut checked = 0;
    for e in episodes(&v) {
        let id = e["id"].as_str().unwrap();
        let d = details(&page, id.split('@').next().unwrap());
        let worst = n(&e["worst"]);
        assert_eq!(attr(d, "data-worst"), worst.to_string());
        let want = format!("&window={worst}");
        for a in d.select(&sel("a")) {
            let href = attr(a, "href");
            if href.starts_with("/pair?") {
                assert!(href.ends_with(&want), "{id}: {href}");
                checked += 1;
            }
        }
        for m in e["members"].as_array().unwrap() {
            let (s, t) = (
                m["source"].as_str().unwrap(),
                m["destination"].as_str().unwrap(),
            );
            let href = format!("/pair?src={s}&dst={t}&family=ipv4&protocol=tcp&window={worst}");
            assert!(
                d.select(&sel("a")).any(|a| attr(a, "href") == href),
                "{id}: no link {href}"
            );
        }
        if e["kind"] == "probe" {
            assert!(
                d.select(&sel("a"))
                    .any(|a| attr(a, "href").starts_with("/map?")
                        && attr(a, "href").ends_with(&want)),
                "{id}: the Map link is not at the worst Window"
            );
        }
        if worst != n(&e["start"]) {
            assert!(
                d.select(&sel("a"))
                    .all(|a| !attr(a, "href").ends_with(&format!("&window={}", n(&e["start"])))),
                "{id} still links to its start"
            );
        }
    }
    assert!(checked >= 7, "{checked} Pair links");

    // The Pair page really opens there: the Window it shows and the cell it
    // gives are the worst Window's, not now's.
    let link = details(&page, "pair:nyc>lhr")
        .select(&sel("a"))
        .map(|a| attr(a, "href").to_string())
        .find(|h| h.starts_with("/pair?"))
        .unwrap();
    let (_, ct) = mesh.c.get_text(&link).await;
    assert!(ct.starts_with("text/html"));
    let p = mesh
        .c
        .get_json(&link.replacen("/pair?", "/api/pair?", 1))
        .await;
    assert_eq!(n(&p["window_start"]), mesh.w - 680 * 60);
    assert_eq!(p["forward"]["cell"]["state"], "degraded");
    assert_eq!(p["forward"]["cell"]["level"], "red");
    // Now, the same Pair is Healthy.
    let now = mesh.c.get_json("/api/pair?src=nyc&dst=lhr").await;
    assert_eq!(now["forward"]["cell"]["state"], "healthy");
}

// --------------------------------------- the narrowing, both ways, again

#[tokio::test]
async fn the_narrowed_read_and_the_slow_read_draw_the_same_strips_and_list_the_same_pairs() {
    let mesh = day().await;
    let narrowed = mesh.episodes().await;
    let every = mesh.c.get_json("/api/episodes?read=every-pair").await;
    assert_eq!(
        narrowed["episodes"], every["episodes"],
        "the two reads disagree on the Episodes, their strips or their Pairs"
    );
    assert_eq!(narrowed["count"], every["count"]);
    assert_eq!(n(&every["pairs_read"]), 20);
    // Nine Pairs are bad at some point (`ams>lhr`, `fra>nyc`, `nyc>lhr`,
    // `sjc>ams`, `sjc>fra`, `sjc>nyc`, `sjc>lhr`, `lhr>nyc`, `ams>sjc`) and
    // `lhr` missed Windows, so its other three outbound Pairs are read too:
    // 12 of 20.
    assert_eq!(n(&narrowed["pairs_read"]), 12);
    // Eight Episodes, each with a strip of 96 slots.
    assert_eq!(episodes(&narrowed).len(), 8, "{narrowed:#}");
    for e in episodes(&narrowed) {
        assert_eq!(e["strip"].as_array().unwrap().len(), SLOTS);
    }
    // The order of the doc: 14,400, 576, 120, 70, 23, 20, 20, 1.
    let scores: Vec<i64> = episodes(&narrowed).iter().map(|e| n(&e["score"])).collect();
    assert_eq!(scores, [14_400, 576, 120, 70, 23, 20, 20, 1]);
}
