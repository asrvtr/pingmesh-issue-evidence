//! Seam 2: **Probe-wide, Host-suspect and Stale Episodes** in the Triage
//! view's day range (ticket 03 of `triage-24h`), observed over HTTP through
//! its JSON (`/api/episodes`) and its HTML (`/triage?range=24h`), next to
//! the Matrix JSON it must agree with. Fake Agents, a manual clock and real
//! ClickHouse.
//!
//! The day range claims a bad Pair for exactly one subject **per Window**,
//! in the Now range's order (`.scratch/pingmesh/issues/16-triage-view.md`):
//! a Probe with 30% or more of its Pairs bad takes them, then a
//! Host-suspect Probe's remaining bad outbound Pairs, then whatever is left
//! is its own Pair Episode; a Probe whose row is unknown is its own Stale
//! Episode. So a Metro bad to everything is one Episode, not sixty, and a
//! Pair bad alone in the morning and inside a Metro-wide event in the
//! afternoon is in both, each for its own Windows, and counted twice in
//! neither.
//!
//! **The scripted day** ([`day`]). Five Metros, so twenty Pairs, with the
//! Baselines of `tests/triage.rs` (10 ms x (1 + |i - j|)). Every Probe
//! delivers every Window of the day and the twenty-one before it (which is
//! where the Baseline comes from), except where the table says otherwise.
//! `k` is a Window's offset from the current one; the range is `k` in
//! -1439..=0. With `loss_windows = 1` and `loss_min_pings = 10` each
//! Window is judged on its own Pings.
//!
//! Each Probe has 4 outbound and 4 inbound Pairs, so 8 in all: a Probe is
//! sick at 30% of 8, which is 2.4, so **three** bad Pairs make it sick and
//! two do not. That is what keeps the events below apart.
//!
//! | Windows      | What is scripted                       | What it should give |
//! |--------------|----------------------------------------|---------------------|
//! | -1000..=-991 | `fra>sjc` Unreachable; `fra` delivers nothing in -996, -995 | `pair:fra>sjc`, 10 Windows, 8 x 10 = **80**, and `stale:fra`, 2 Windows, 2 x 2 = **4** |
//! | -800..=-791  | `lhr` delivers nothing                 | `stale:lhr`, 10 Windows, 10 x 2 = **20** |
//! | -600..=-581  | `sjc>ams` yellow, alone                | `pair:sjc>ams`, 20 Windows, 20 x 1 = **20** |
//! | -400..=-396  | `nyc` yellow to `fra` and `lhr`, CPU steal 35% | `host_suspect:nyc`, 5 Windows, 5 x 1 = **5** |
//! | -200..=-191  | `sjc` Unreachable to all four          | `probe:sjc`, 10 Windows, 10 x 10 = **100** |
//!
//! `sjc>ams` is bad alone at -600 and inside `sjc`'s Metro-wide event at
//! -200: one Pair Episode for the first, the Probe Episode for the second,
//! and the ten Windows of the Metro-wide event score **once** (100), not
//! once per Pair (400).
//!
//! `fra`'s two missing Windows are Stale, which stays **quiet** inside the
//! Pair Episode they fall in (ticket 01): they score nothing and count
//! towards the gap that keeps the run one Episode. The Stale weight is
//! attached to the Stale *Probe* Episode, which is this ticket's.
//!
//! So, worst first: 100, 80, then the two that tie on 20 (the later start,
//! `sjc>ams` at -600, before `stale:lhr` at -800), then 5, then 4.

mod support;

use pingmesh_export::{PairWindow, Window};
use scraper::{Html, Selector};
use serde_json::Value;
use support::*;

const FIVE: [&str; 5] = ["ams", "fra", "sjc", "nyc", "lhr"];
/// The Windows of the day range.
const DAY: i64 = 1440;
/// Windows before the range are delivered too: the Baseline comes from them.
const BEFORE: i64 = 21;
/// Loss judged Window by Window, so the day's arithmetic is plain.
const PER_WINDOW_LOSS: &str = "[thresholds]\nloss_windows = 1\nloss_min_pings = 10\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// Ten Pings answered at the Pair's Baseline.
    Ok,
    /// Ten answered 7 ms above it: yellow.
    Drift,
    /// Ten sent, none answered.
    Down,
}

fn base_ms(a: &str, b: &str) -> f64 {
    let pos = |m: &str| FIVE.iter().position(|x| *x == m).unwrap() as i64;
    10.0 * (1 + (pos(a) - pos(b)).abs()) as f64
}

fn pair_window(src: &str, dst: &str, kind: Kind) -> PairWindow {
    let base = base_ms(src, dst);
    match kind {
        Kind::Ok => answered(dst, &times(10, base)),
        Kind::Drift => answered(dst, &times(10, base + 7.0)),
        Kind::Down => unanswered(dst, 10),
    }
}

/// The scripted day of this module's doc.
fn scripted(src: &str, dst: &str, k: i64) -> Kind {
    match (src, dst) {
        ("fra", "sjc") if (-1000..=-991).contains(&k) => Kind::Down,
        ("sjc", "ams") if (-600..=-581).contains(&k) => Kind::Drift,
        ("nyc", "fra" | "lhr") if (-400..=-396).contains(&k) => Kind::Drift,
        ("sjc", _) if (-200..=-191).contains(&k) => Kind::Down,
        _ => Kind::Ok,
    }
}

/// Which Windows each Probe delivers: `fra` misses two, `lhr` misses ten.
fn delivers(src: &str, k: i64) -> bool {
    !(src == "fra" && (-996..=-995).contains(&k)) && !(src == "lhr" && (-800..=-791).contains(&k))
}

/// `nyc` steals 35% of its CPU while it is yellow outbound.
fn steal(src: &str, k: i64) -> Option<f64> {
    (src == "nyc" && (-400..=-396).contains(&k)).then_some(35.0)
}

struct Mesh {
    c: TestController,
    /// The current Window.
    w: i64,
}

/// Scripts and collects the day above, judged by `toml`.
async fn day_with(toml: &str) -> Mesh {
    let w = recent_window_start();
    let c = TestController::start(&FIVE, ManualClock::at(shown_from(w))).await;
    for src in FIVE {
        let others = || FIVE.iter().filter(|d| **d != src);
        let mut windows: Vec<Window> = Vec::new();
        for k in -(DAY - 1 + BEFORE)..=0 {
            if !delivers(src, k) {
                continue;
            }
            let pairs: Vec<PairWindow> = others()
                .map(|d| pair_window(src, d, scripted(src, d, k)))
                .collect();
            let mut win = window(src, w + 60 * k, pairs);
            if let Some(pct) = steal(src, k) {
                win = with_steal(win, pct);
            }
            windows.push(win);
        }
        c.transport.serve(src, export_stream(&windows, "x"));
    }
    c.collect().await;
    let c = c.restart_with_toml(toml).await;
    Mesh { c, w }
}

async fn day() -> Mesh {
    day_with(PER_WINDOW_LOSS).await
}

// ------------------------------------------------------------ reading it

fn episodes(v: &Value) -> &Vec<Value> {
    v["episodes"].as_array().expect("episodes")
}

fn n(v: &Value) -> i64 {
    v.as_i64().unwrap_or_else(|| panic!("not a number: {v}"))
}

fn ids(v: &Value) -> Vec<&str> {
    episodes(v)
        .iter()
        .map(|e| e["id"].as_str().unwrap())
        .collect()
}

/// The Episode with this id prefix (`probe:sjc`, `pair:fra>sjc`, ...).
fn one<'a>(v: &'a Value, prefix: &str) -> &'a Value {
    let found: Vec<&Value> = episodes(v)
        .iter()
        .filter(|e| e["id"].as_str().unwrap().starts_with(&format!("{prefix}@")))
        .collect();
    assert_eq!(found.len(), 1, "one Episode for {prefix} in {v:#}");
    found[0]
}

/// Every Episode whose id starts with this prefix.
fn all<'a>(v: &'a Value, prefix: &str) -> Vec<&'a Value> {
    episodes(v)
        .iter()
        .filter(|e| e["id"].as_str().unwrap().starts_with(&format!("{prefix}@")))
        .collect()
}

/// The default weights of `[triage]`, the Stale one this ticket's.
fn weight(c: char) -> i64 {
    match c {
        'u' => 10,
        'r' => 4,
        'y' => 1,
        's' => 2,
        _ => 0,
    }
}

/// The letter of a Matrix cell: `h`ealthy, `y`ellow, `r`ed, `u`nreachable,
/// `s`tale, `-` for no data.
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

fn worse(a: char, b: char) -> char {
    let rank = |c: char| "-hsyru".find(c).unwrap();
    if rank(a) >= rank(b) { a } else { b }
}

impl Mesh {
    async fn episodes(&self) -> Value {
        self.c.get_json("/api/episodes").await
    }

    async fn matrix(&self, at: i64) -> Value {
        self.c
            .get_json(&format!("/api/matrix?family=ipv4&protocol=tcp&window={at}"))
            .await
    }

    /// The letters of one Probe's outbound row in the Matrix at `at`, in
    /// `FIVE` order, its own cell left out.
    async fn row(&self, probe: &str, at: i64) -> String {
        let m = self.matrix(at).await;
        FIVE.iter()
            .filter(|d| **d != probe)
            .map(|d| letter(cell(&m, probe, d)))
            .collect()
    }

    /// The letters of one Probe's inbound column.
    async fn column(&self, probe: &str, at: i64) -> String {
        let m = self.matrix(at).await;
        FIVE.iter()
            .filter(|s| **s != probe)
            .map(|s| letter(cell(&m, s, probe)))
            .collect()
    }

    /// A Probe Episode's figures follow from the Matrix, Window by Window:
    /// its score is the sum of the worst state among the Probe's bad Pairs
    /// in each Window, its severity the worst of those, and the Windows
    /// either side of it hold no bad Pair of that Probe. This scripted day
    /// has one claimant at a time, so the Matrix's bad Pairs of the Probe
    /// are exactly the ones the Episode claimed.
    async fn assert_probe_episode_follows_the_matrix(&self, e: &Value, outbound_only: bool) {
        let probe = e["probe"].as_str().unwrap();
        let (start, windows) = (n(&e["start"]), n(&e["windows"]));
        let bad = |c: char| "yru".contains(c);
        let mut worst_each = String::new();
        for i in 0..windows {
            let at = start + i * 60;
            let mut seen = self.row(probe, at).await;
            if !outbound_only {
                seen += &self.column(probe, at).await;
            }
            worst_each.push(seen.chars().filter(|c| bad(*c)).fold('-', worse));
        }
        assert!(
            bad(worst_each.chars().next().unwrap()),
            "{probe} starts with nothing bad: {worst_each}"
        );
        assert!(
            bad(worst_each.chars().last().unwrap()),
            "{probe} ends with nothing bad: {worst_each}"
        );
        for at in [start - 60, start + windows * 60] {
            if at < self.w - (DAY - 1) * 60 || at > self.w {
                continue;
            }
            let mut seen = self.row(probe, at).await;
            if !outbound_only {
                seen += &self.column(probe, at).await;
            }
            assert!(
                !seen.chars().any(bad),
                "{probe}: the Window at {at} is bad ({seen}), so the Episode is not maximal"
            );
        }
        let score: i64 = worst_each.chars().map(weight).sum();
        assert_eq!(n(&e["score"]), score, "{probe} score from {worst_each}");
        let severity = worst_each.chars().fold('-', worse);
        assert_eq!(
            e["severity"].as_str().unwrap(),
            match severity {
                'u' => "unreachable",
                'r' => "red",
                'y' => "yellow",
                other => panic!("severity {other} in {worst_each}"),
            },
            "{probe}"
        );
    }
}

// ---------------------------------------------------- a Metro-wide event

#[tokio::test]
async fn a_metro_bad_to_everything_is_one_episode_not_one_per_pair() {
    let mesh = day().await;
    let v = mesh.episodes().await;

    // sjc is Unreachable to all four from -200 to -191.
    let e = one(&v, "probe:sjc");
    assert_eq!(e["kind"], "probe");
    assert_eq!(e["probe"], "sjc");
    assert_eq!(e["severity"], "unreachable");
    assert_eq!(n(&e["start"]), mesh.w - 200 * 60);
    assert_eq!(n(&e["end"]), mesh.w - 191 * 60);
    assert_eq!(e["ongoing"], false);
    assert_eq!(n(&e["windows"]), 10);
    // How many Pairs and which way.
    assert_eq!(n(&e["pairs"]), 4, "four outbound Pairs, in one Episode");
    assert_eq!(e["flow"], "outbound");
    // Ten Windows Unreachable at 10 each, counted once per Window and not
    // once per Pair: 100, not 4 x 100.
    assert_eq!(n(&e["score"]), 10 * weight('u'));

    // No Pair Episode for any of sjc's outbound Pairs in those Windows.
    for d in FIVE.iter().filter(|d| **d != "sjc") {
        for p in all(&v, &format!("pair:sjc>{d}")) {
            let start = n(&p["start"]);
            let last = start + (n(&p["windows"]) - 1) * 60;
            assert!(
                last < mesh.w - 200 * 60 || start > mesh.w - 191 * 60,
                "sjc>{d} has a Pair Episode inside the Metro-wide event: {p:#}"
            );
        }
    }
    // One Episode covers that stretch, not sixty.
    let inside: Vec<&str> = episodes(&v)
        .iter()
        .filter(|e| {
            let start = n(&e["start"]);
            let last = start + (n(&e["windows"]) - 1) * 60;
            last >= mesh.w - 200 * 60 && start <= mesh.w - 191 * 60
        })
        .map(|e| e["id"].as_str().unwrap())
        .collect();
    assert_eq!(inside.len(), 1, "{inside:?}");

    mesh.assert_probe_episode_follows_the_matrix(e, false).await;
}

#[tokio::test]
async fn a_pair_bad_alone_and_then_in_a_metro_wide_event_is_in_both_and_counted_once() {
    let mesh = day().await;
    let v = mesh.episodes().await;

    // sjc>ams: yellow alone -600..=-581, Unreachable inside sjc's event
    // -200..=-191. One Pair Episode, for the morning only.
    let own = all(&v, "pair:sjc>ams");
    assert_eq!(own.len(), 1, "{v:#}");
    let own = own[0];
    assert_eq!(n(&own["start"]), mesh.w - 600 * 60);
    assert_eq!(n(&own["end"]), mesh.w - 581 * 60);
    assert_eq!(n(&own["windows"]), 20);
    assert_eq!(n(&own["score"]), 20 * weight('y'), "20 yellow Windows");

    // The Metro-wide Windows belong to the Probe Episode instead.
    let probe = one(&v, "probe:sjc");
    assert_eq!(n(&probe["start"]), mesh.w - 200 * 60);
    assert_eq!(n(&probe["windows"]), 10);
    // Each of its ten Windows scores once, whichever of the four Pairs it
    // claimed: 10 x 10 = 100, not 4 Pairs x 10 Windows x 10 = 400.
    assert_eq!(n(&probe["score"]), 100);
    assert_ne!(n(&probe["score"]), 400);

    // sjc>ams is bad in 30 Windows of the day, and the day's scores add up
    // to those Windows counted once each, in whichever Episode claimed
    // them: 100 + 80 + 20 + 20 + 5 + 4.
    let total: i64 = episodes(&v).iter().map(|e| n(&e["score"])).sum();
    assert_eq!(total, 229, "{v:#}");

    // The Matrix agrees that sjc>ams is yellow in the morning and
    // Unreachable in the afternoon.
    assert_eq!(mesh.row("sjc", mesh.w - 600 * 60).await, "yhhh");
    assert_eq!(mesh.row("sjc", mesh.w - 200 * 60).await, "uuuu");
}

// ------------------------------------------------------- the Host-suspect

#[tokio::test]
async fn a_host_suspect_probes_remaining_bad_outbound_pairs_are_one_episode() {
    let mesh = day().await;
    let v = mesh.episodes().await;

    // nyc steals 35% of its CPU and is yellow to fra and lhr for five
    // Windows: two of its eight Pairs, under the 30% that would make it
    // sick, so the Host-suspect rule claims them.
    let e = one(&v, "host_suspect:nyc");
    assert_eq!(e["kind"], "host_suspect");
    assert_eq!(e["probe"], "nyc");
    assert_eq!(e["severity"], "yellow");
    assert_eq!(n(&e["start"]), mesh.w - 400 * 60);
    assert_eq!(n(&e["end"]), mesh.w - 396 * 60);
    assert_eq!(n(&e["windows"]), 5);
    assert_eq!(n(&e["pairs"]), 2, "its two bad outbound Pairs");
    assert_eq!(n(&e["score"]), 5 * weight('y'));
    // Not a Probe Episode: two of eight Pairs is under 30%.
    assert!(all(&v, "probe:nyc").is_empty(), "{v:#}");
    // And neither Pair is its own Episode.
    for d in ["fra", "lhr"] {
        assert!(
            all(&v, &format!("pair:nyc>{d}")).is_empty(),
            "nyc>{d} should be in the Host-suspect Episode: {v:#}"
        );
    }
    // The Matrix: nyc is yellow to fra and lhr and Healthy elsewhere.
    assert_eq!(mesh.row("nyc", mesh.w - 400 * 60).await, "hyhy");
    mesh.assert_probe_episode_follows_the_matrix(e, true).await;
}

// ------------------------------------------------------------ Stale rows

#[tokio::test]
async fn a_probe_whose_row_is_unknown_is_its_own_episode_and_its_pairs_are_not_bad() {
    let mesh = day().await;
    let v = mesh.episodes().await;

    // lhr delivers nothing for ten Windows: its row is unknown.
    let e = one(&v, "stale:lhr");
    assert_eq!(e["kind"], "stale");
    assert_eq!(e["probe"], "lhr");
    assert_eq!(e["severity"], "stale");
    assert_eq!(n(&e["start"]), mesh.w - 800 * 60);
    assert_eq!(n(&e["end"]), mesh.w - 791 * 60);
    assert_eq!(n(&e["windows"]), 10);
    assert_eq!(n(&e["pairs"]), 4, "its four outbound Pairs are unknown");
    // The Stale weight this ticket ships: 2 a Window.
    assert_eq!(n(&e["score"]), 10 * weight('s'));
    assert_eq!(n(&e["window_counts"]["stale"]), 10);
    assert_eq!(n(&e["window_counts"]["unreachable"]), 0);
    assert_eq!(n(&e["window_counts"]["quiet"]), 0);

    // Its Pairs are not counted as bad for those Windows: no Episode of any
    // kind holds an lhr-outbound Pair there.
    for at in [mesh.w - 800 * 60, mesh.w - 795 * 60, mesh.w - 791 * 60] {
        assert_eq!(mesh.row("lhr", at).await, "ssss", "the Matrix at {at}");
        assert_eq!(
            mesh.column("lhr", at).await,
            "hhhh",
            "its column is still measured"
        );
    }
    for d in FIVE.iter().filter(|d| **d != "lhr") {
        assert!(
            all(&v, &format!("pair:lhr>{d}")).is_empty(),
            "lhr>{d} counted as bad while lhr was Stale: {v:#}"
        );
    }
    assert!(all(&v, "probe:lhr").is_empty(), "{v:#}");
}

#[tokio::test]
async fn a_stale_window_stays_quiet_inside_a_pair_episode_and_counts_towards_the_gap() {
    let mesh = day().await;
    let v = mesh.episodes().await;

    // fra>sjc is Unreachable -1000..=-991; fra delivers nothing in -996 and
    // -995, so those two Windows are Stale for the Pair. They score nothing
    // and count towards the five-Window gap, so the run stays one Episode.
    let e = one(&v, "pair:fra>sjc");
    assert_eq!(n(&e["start"]), mesh.w - 1000 * 60);
    assert_eq!(n(&e["end"]), mesh.w - 991 * 60);
    assert_eq!(
        n(&e["windows"]),
        10,
        "one Episode, not two of five and three"
    );
    assert_eq!(n(&e["window_counts"]["unreachable"]), 8);
    assert_eq!(n(&e["window_counts"]["quiet"]), 2, "the two Stale Windows");
    assert_eq!(
        n(&e["window_counts"]["stale"]),
        0,
        "the Stale count belongs to the Stale Probe Episode"
    );
    assert_eq!(
        n(&e["score"]),
        8 * weight('u'),
        "the Stale Windows score nothing"
    );

    // The same two Windows are a Stale Episode of fra's own.
    let stale = one(&v, "stale:fra");
    assert_eq!(n(&stale["start"]), mesh.w - 996 * 60);
    assert_eq!(n(&stale["windows"]), 2);
    assert_eq!(n(&stale["score"]), 2 * weight('s'));
    assert_eq!(n(&stale["pairs"]), 4);

    assert_eq!(mesh.row("fra", mesh.w - 996 * 60).await, "ssss");
    assert_eq!(mesh.row("fra", mesh.w - 991 * 60).await, "huhh");
}

// ------------------------------------------------- the day, and the page

#[tokio::test]
async fn the_day_lists_every_kind_of_episode_worst_first_and_the_page_agrees() {
    let mesh = day().await;
    let v = mesh.episodes().await;

    assert_eq!(n(&v["count"]), 6, "{v:#}");
    assert_eq!(
        ids(&v)
            .iter()
            .map(|id| id.split('@').next().unwrap())
            .collect::<Vec<_>>(),
        [
            "probe:sjc",
            "pair:fra>sjc",
            "pair:sjc>ams",
            "stale:lhr",
            "host_suspect:nyc",
            "stale:fra",
        ],
        "{v:#}"
    );
    let scores: Vec<i64> = episodes(&v).iter().map(|e| n(&e["score"])).collect();
    assert_eq!(scores, [100, 80, 20, 20, 5, 4]);
    // The two that tie on 20 are ordered by the later start.
    assert!(n(&one(&v, "pair:sjc>ams")["start"]) > n(&one(&v, "stale:lhr")["start"]));

    // The page lists the same Episodes in the same order, each saying what
    // it is in words.
    let (html, content_type) = mesh.c.get_text("/triage?range=24h").await;
    assert!(content_type.starts_with("text/html"), "{content_type}");
    let page = Html::parse_document(&html);
    let shown: Vec<_> = page.select(&sel("details.epi")).collect();
    let ids_html: Vec<&str> = shown
        .iter()
        .map(|d| d.value().attr("data-id").unwrap())
        .collect();
    assert_eq!(ids_html, ids(&v));
    for (d, e) in shown.iter().zip(episodes(&v)) {
        let id = e["id"].as_str().unwrap();
        let attr = |k: &str| d.value().attr(k).unwrap_or_else(|| panic!("{id}: no {k}"));
        assert_eq!(attr("data-kind"), e["kind"].as_str().unwrap(), "{id}");
        assert_eq!(attr("data-score"), e["score"].to_string(), "{id}");
        assert_eq!(attr("data-pairs"), e["pairs"].to_string(), "{id}");
        if let Some(probe) = e["probe"].as_str() {
            assert_eq!(attr("data-probe"), probe, "{id}");
        }
        let words = text(*d);
        match e["kind"].as_str().unwrap() {
            "probe" => {
                assert!(words.contains("sjc"), "{words}");
                assert!(words.contains("4 Pairs"), "{words}");
                assert!(words.contains("outbound only"), "{words}");
            }
            "host_suspect" => {
                assert!(words.contains("Host-suspect"), "{words}");
                assert!(words.contains("2 outbound Pairs"), "{words}");
            }
            "stale" => {
                assert!(words.contains("is Stale"), "{words}");
                assert!(words.contains("unknown"), "{words}");
            }
            _ => assert!(words.contains('\u{2192}'), "{words}"),
        }
    }
    // The house rules of the Now range.
    assert!(!html.contains("<script"), "the page has a script");
    assert!(
        !html.contains("http://") && !html.contains("https://"),
        "an external URL"
    );
}

#[tokio::test]
async fn the_stale_weight_is_configurable() {
    let mesh = day_with(&format!("{PER_WINDOW_LOSS}\n[triage]\nstale_weight = 7\n")).await;
    let v = mesh.episodes().await;
    assert_eq!(n(&one(&v, "stale:lhr")["score"]), 70, "10 Windows at 7");
    assert_eq!(n(&one(&v, "stale:fra")["score"]), 14);
    // Only the Stale Episodes move: the rest of the day is as it was.
    assert_eq!(n(&one(&v, "probe:sjc")["score"]), 100);
    assert_eq!(
        ids(&v)
            .iter()
            .map(|id| id.split('@').next().unwrap())
            .collect::<Vec<_>>(),
        [
            "probe:sjc",
            "pair:fra>sjc",
            "stale:lhr",
            "pair:sjc>ams",
            "stale:fra",
            "host_suspect:nyc",
        ],
        "{v:#}"
    );
}

// --------------------------------------- the narrowing, both ways, again

#[tokio::test]
async fn the_narrowed_read_and_the_slow_read_give_the_same_episodes() {
    let mesh = day().await;
    let narrowed = mesh.episodes().await;
    let every = mesh.c.get_json("/api/episodes?read=every-pair").await;
    assert_eq!(
        narrowed["episodes"], every["episodes"],
        "the narrowed read lost or invented Episodes"
    );
    assert_eq!(narrowed["count"], every["count"]);
    assert_eq!(n(&every["pairs"]), 20);
    assert_eq!(n(&every["pairs_read"]), 20);
    assert_eq!(n(&narrowed["pairs"]), 20);
    // fra and lhr missed Windows, so all eight of their outbound Pairs are
    // read; sjc's four and nyc's two bad ones are read on their own merits.
    assert!(
        n(&narrowed["pairs_read"]) < 20,
        "{}",
        narrowed["pairs_read"]
    );
}

// ------------------------------------------------------------ page helpers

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
