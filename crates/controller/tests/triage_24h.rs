//! Seam 2: the 24-hour range on the Triage view (ticket 01 of `triage-24h`),
//! observed over HTTP through its JSON (`/api/episodes`) and its HTML
//! (`/triage?range=24h`), next to the Matrix JSON it must agree with. Fake
//! Agents, a manual clock and real ClickHouse.
//!
//! **The scripted day.** Three Metros, so six Pairs, with the Baselines of
//! `tests/triage.rs` (10 ms * (1 + |i - j|): 20 ms for neighbours, 30 ms
//! for the ends) laid down by one old Window of 1,000 Pings two hours
//! before the current Window. The 120 Windows after that one are scripted;
//! the rest of the day holds nothing, so every Pair is `no_data` there and
//! no Episode can start. `k` is a Window's offset from the current one.
//!
//! | Pair      | Windows        | State       | Episode                     |
//! |-----------|----------------|-------------|-----------------------------|
//! | `ams>fra` | -100..=-91     | Unreachable | ended, 10 Windows, 10*10=100 |
//! | `fra>sjc` | -80..=-51      | yellow      | ended, 30 Windows, 30*1=30  |
//! | `fra>ams` | -40..=-37      | yellow      | ended, 4 Windows, 4*1=4     |
//! | `sjc>ams` | -15..=-13, -10..=-9 | red    | ended, 7 Windows, 5*4=20    |
//! | `ams>sjc` | -3..=0         | yellow      | ongoing, 4 Windows, 4*1=4   |
//!
//! `sjc>ams` recovers for two Windows (-12, -11), fewer than the five of
//! `triage.episode_gap_windows`, so it is one Episode of seven Windows and
//! the two quiet ones score nothing.
//!
//! So, worst first: 100, 30, 20, then the two Episodes that tie on 4, the
//! later start (`ams>sjc`, ongoing) before the earlier (`fra>ams`).

mod support;

use pingmesh_export::{PairWindow, Window};
use scraper::{Html, Selector};
use serde_json::Value;
use support::*;

const THREE: [&str; 3] = ["ams", "fra", "sjc"];
/// Scripted Windows: offsets `-(SCRIPTED - 1)..=0`.
const SCRIPTED: i64 = 120;
/// The Windows of the day range.
const DAY: i64 = 1440;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Ok,
    Yellow,
    Red,
    Down,
}

fn base_ms(a: &str, b: &str) -> f64 {
    let pos = |m: &str| THREE.iter().position(|x| *x == m).unwrap() as i64;
    10.0 * (1 + (pos(a) - pos(b)).abs()) as f64
}

/// The scripted day above.
fn scripted(src: &str, dst: &str, k: i64) -> Kind {
    match (src, dst) {
        ("ams", "fra") if (-100..=-91).contains(&k) => Kind::Down,
        ("fra", "sjc") if (-80..=-51).contains(&k) => Kind::Yellow,
        ("fra", "ams") if (-40..=-37).contains(&k) => Kind::Yellow,
        ("sjc", "ams") if (-15..=-13).contains(&k) || (-10..=-9).contains(&k) => Kind::Red,
        ("ams", "sjc") if (-3..=0).contains(&k) => Kind::Yellow,
        _ => Kind::Ok,
    }
}

fn pair_window(src: &str, dst: &str, k: i64) -> PairWindow {
    let base = base_ms(src, dst);
    match scripted(src, dst, k) {
        Kind::Ok => answered(dst, &times(10, base)),
        Kind::Yellow => answered(dst, &times(10, base + 7.0)),
        Kind::Red => answered(dst, &times(10, base + 20.0)),
        Kind::Down => unanswered(dst, 10),
    }
}

struct Mesh {
    c: TestController,
    /// The current Window.
    w: i64,
}

impl Mesh {
    async fn episodes(&self) -> Value {
        self.c.get_json("/api/episodes").await
    }

    /// The Matrix tone of a Pair in the Window at `at`, as one letter (see
    /// [`letter`]).
    async fn matrix_tone(&self, src: &str, dst: &str, at: i64) -> char {
        let m = self
            .c
            .get_json(&format!("/api/matrix?family=ipv4&protocol=tcp&window={at}"))
            .await;
        letter(cell(&m, src, dst))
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

/// Scripts the day above and collects it.
async fn day() -> Mesh {
    let w = recent_window_start();
    let c = TestController::start(&THREE, ManualClock::at(shown_from(w))).await;
    for src in THREE {
        let others = || THREE.iter().filter(|d| **d != src);
        // The Baseline: one long, quiet Window just before the scripted ones.
        let mut windows: Vec<Window> = vec![window(
            src,
            w - SCRIPTED * 60,
            others()
                .map(|d| answered(d, &times(1000, base_ms(src, d))))
                .collect(),
        )];
        for k in -(SCRIPTED - 1)..=0 {
            let pairs: Vec<PairWindow> = others().map(|d| pair_window(src, d, k)).collect();
            windows.push(window(src, w + 60 * k, pairs));
        }
        c.transport.serve(src, export_stream(&windows, "x"));
    }
    c.collect().await;
    Mesh { c, w }
}

fn episodes(v: &Value) -> &Vec<Value> {
    v["episodes"].as_array().expect("episodes")
}

fn ids(v: &Value) -> Vec<&str> {
    episodes(v)
        .iter()
        .map(|e| e["id"].as_str().unwrap())
        .collect()
}

/// "src>dst" of an Episode.
fn pair_of(e: &Value) -> String {
    format!(
        "{}>{}",
        e["source"].as_str().unwrap(),
        e["destination"].as_str().unwrap()
    )
}

fn episode<'a>(v: &'a Value, pair: &str) -> &'a Value {
    episodes(v)
        .iter()
        .find(|e| pair_of(e) == pair)
        .unwrap_or_else(|| panic!("no Episode for {pair} in {v:#}"))
}

fn n(v: &Value) -> i64 {
    v.as_i64().unwrap_or_else(|| panic!("not a number: {v}"))
}

/// The default weights of `[triage]`.
fn weight(c: char) -> i64 {
    match c {
        'u' => 10,
        'r' => 4,
        'y' => 1,
        _ => 0,
    }
}

fn worse(a: char, b: char) -> char {
    let rank = |c: char| "-hsyru".find(c).unwrap();
    if rank(a) >= rank(b) { a } else { b }
}

impl Mesh {
    /// Every Window the Episode claims is in the state the Matrix gives for
    /// that Window, and the Episode's own figures follow from those states:
    /// its span is maximal (the Window before it is not bad, and for an
    /// Episode that ended, no Window in the gap after it is bad), its score
    /// is the weighted sum, and its severity the worst of them.
    async fn assert_episode_follows_the_matrix(&self, e: &Value, gap: i64) {
        let (src, dst) = (
            e["source"].as_str().unwrap(),
            e["destination"].as_str().unwrap(),
        );
        let (start, windows) = (n(&e["start"]), n(&e["windows"]));
        let last = start + (windows - 1) * 60;
        let mut tones = String::new();
        for i in 0..windows {
            tones.push(self.matrix_tone(src, dst, start + i * 60).await);
        }
        let bad = |c: char| "yru".contains(c);
        assert!(
            bad(tones.chars().next().unwrap()),
            "{src}>{dst} starts quiet: {tones}"
        );
        assert!(
            bad(tones.chars().last().unwrap()),
            "{src}>{dst} ends quiet: {tones}"
        );
        // Maximal: nothing bad touches it.
        let before = start - 60;
        if before >= self.w - (DAY - 1) * 60 {
            assert!(
                !bad(self.matrix_tone(src, dst, before).await),
                "{src}>{dst}: the Window before {start} is bad, so the Episode is not maximal"
            );
        }
        if e["ongoing"] == Value::Bool(false) {
            for i in 1..=gap {
                let at = last + i * 60;
                if at > self.w {
                    break;
                }
                assert!(
                    !bad(self.matrix_tone(src, dst, at).await),
                    "{src}>{dst}: a bad Window {i} after {last} should have joined the Episode"
                );
            }
        }
        // The figures follow from those states.
        let score: i64 = tones.chars().map(weight).sum();
        assert_eq!(n(&e["score"]), score, "{src}>{dst} score from {tones}");
        let severity = tones.chars().fold('-', worse);
        assert_eq!(
            e["severity"].as_str().unwrap(),
            match severity {
                'u' => "unreachable",
                'r' => "red",
                'y' => "yellow",
                other => panic!("severity {other} in {tones}"),
            },
            "{src}>{dst}"
        );
        let count = |c: char| tones.chars().filter(|x| *x == c).count() as i64;
        assert_eq!(
            n(&e["window_counts"]["unreachable"]),
            count('u'),
            "{src}>{dst}"
        );
        assert_eq!(n(&e["window_counts"]["red"]), count('r'), "{src}>{dst}");
        assert_eq!(n(&e["window_counts"]["yellow"]), count('y'), "{src}>{dst}");
        assert_eq!(
            n(&e["window_counts"]["quiet"]),
            windows - count('u') - count('r') - count('y'),
            "{src}>{dst}"
        );
        assert_eq!(n(&e["duration_secs"]), windows * 60, "{src}>{dst}");
        if e["ongoing"] == Value::Bool(true) {
            assert_eq!(
                last, self.w,
                "{src}>{dst} is ongoing but does not reach now"
            );
            assert_eq!(e["end"], Value::Null, "{src}>{dst}");
        } else {
            assert_eq!(n(&e["end"]), last, "{src}>{dst}");
            assert!(last < self.w, "{src}>{dst} ended but reaches now");
        }
    }
}

// ------------------------------------------------- the day and its Episodes

#[tokio::test]
async fn the_day_range_lists_episodes_that_ended_and_ones_still_going_worst_first() {
    let mesh = day().await;
    let v = mesh.episodes().await;

    assert_eq!(v["range"], "24h");
    assert_eq!(n(&v["window_start"]), mesh.w);
    assert_eq!(n(&v["range_start"]), mesh.w - (DAY - 1) * 60);
    assert_eq!(n(&v["windows"]), DAY);
    assert_eq!(v["count"], 5, "{v:#}");

    // Worst first: 100, 30, 20, then the two that tie on 4, later start first.
    let order: Vec<String> = episodes(&v).iter().map(pair_of).collect();
    assert_eq!(
        order,
        ["ams>fra", "fra>sjc", "sjc>ams", "ams>sjc", "fra>ams"],
        "{v:#}"
    );
    let scores: Vec<i64> = episodes(&v).iter().map(|e| n(&e["score"])).collect();
    assert_eq!(scores, [100, 30, 20, 4, 4]);

    // The one that ended overnight, and the one still going.
    let down = episode(&v, "ams>fra");
    assert_eq!(down["kind"], "pair");
    assert_eq!(down["severity"], "unreachable");
    assert_eq!(n(&down["start"]), mesh.w - 100 * 60);
    assert_eq!(n(&down["end"]), mesh.w - 91 * 60);
    assert_eq!(down["ongoing"], false);
    assert_eq!(n(&down["windows"]), 10);
    assert_eq!(n(&down["duration_secs"]), 600);
    // 10 Unreachable Windows at 10 each.
    assert_eq!(n(&down["score"]), 100);

    let live = episode(&v, "ams>sjc");
    assert_eq!(live["severity"], "yellow");
    assert_eq!(n(&live["start"]), mesh.w - 3 * 60);
    assert_eq!(live["end"], Value::Null);
    assert_eq!(live["ongoing"], true);
    assert_eq!(n(&live["windows"]), 4);

    // Every Episode's Windows are what the Matrix says they are.
    for e in episodes(&v) {
        mesh.assert_episode_follows_the_matrix(e, 5).await;
    }
}

#[tokio::test]
async fn a_pair_that_recovers_for_a_few_windows_and_goes_bad_again_is_one_episode() {
    let mesh = day().await;
    let v = mesh.episodes().await;

    // sjc>ams: red -15..=-13, Healthy -12..=-11, red -10..=-9.
    let flap = episode(&v, "sjc>ams");
    assert_eq!(n(&flap["start"]), mesh.w - 15 * 60);
    assert_eq!(n(&flap["end"]), mesh.w - 9 * 60);
    assert_eq!(
        n(&flap["windows"]),
        7,
        "one Episode of seven Windows, not two of three and two"
    );
    assert_eq!(
        episodes(&v)
            .iter()
            .filter(|e| pair_of(e) == "sjc>ams")
            .count(),
        1
    );
    // The two quiet Windows belong to it and score nothing: 5 red at 4.
    assert_eq!(n(&flap["window_counts"]["red"]), 5);
    assert_eq!(n(&flap["window_counts"]["quiet"]), 2);
    assert_eq!(n(&flap["score"]), 20);
    // The Matrix agrees, Window by Window.
    mesh.assert_episode_follows_the_matrix(flap, 5).await;
}

#[tokio::test]
async fn a_short_severe_episode_outranks_a_long_mild_one() {
    let mesh = day().await;
    let v = mesh.episodes().await;

    let severe = episode(&v, "ams>fra");
    let mild = episode(&v, "fra>sjc");
    // 10 Windows Unreachable at 10 each = 100; 30 Windows yellow at 1 = 30.
    assert_eq!(n(&severe["windows"]), 10);
    assert_eq!(n(&severe["window_counts"]["unreachable"]), 10);
    assert_eq!(n(&severe["score"]), 10 * weight('u'));
    assert_eq!(n(&mild["windows"]), 30);
    assert_eq!(n(&mild["window_counts"]["yellow"]), 30);
    assert_eq!(n(&mild["score"]), 30 * weight('y'));
    assert!(n(&severe["score"]) > n(&mild["score"]));
    // Three times as long, and still listed second.
    assert!(n(&mild["duration_secs"]) == 3 * n(&severe["duration_secs"]));
    let order: Vec<String> = episodes(&v).iter().map(pair_of).collect();
    assert_eq!(order[0], "ams>fra");
    assert_eq!(order[1], "fra>sjc");
}

#[tokio::test]
async fn the_now_range_is_unchanged_and_the_range_switch_keeps_the_mesh_protocol_and_window() {
    let mesh = day().await;
    // `range=now` is the Now range, exactly as no range at all.
    let plain = mesh.c.get_json("/api/problems").await;
    let now = mesh.c.get_json("/api/problems?range=now").await;
    assert_eq!(plain, now);
    assert_eq!(plain["count"], 1, "{plain:#}");
    assert_eq!(plain["problems"][0]["id"], "pair:ams>sjc");
    let (a, _) = mesh.c.get_text("/triage").await;
    let (b, _) = mesh.c.get_text("/triage?range=now").await;
    assert_eq!(a, b);

    // The range switch, both ways, keeping Mesh, protocol and Window.
    let past = mesh.w - 60;
    let q = format!("family=ipv6&protocol=icmp&window={past}");
    for range in ["", "&range=24h"] {
        let (html, _) = mesh.c.get_text(&format!("/triage?{q}{range}")).await;
        let page = Html::parse_document(&html);
        let links: Vec<(String, String)> = page
            .select(&sel(r#"nav[aria-label="Range"] a"#))
            .map(|a| (text(a), a.value().attr("href").unwrap().to_string()))
            .collect();
        assert_eq!(
            links,
            [
                ("Now".to_string(), format!("/triage?{q}")),
                ("24h".to_string(), format!("/triage?{q}&range=24h")),
            ],
            "from {range:?}"
        );
        let current: Vec<String> = page
            .select(&sel(r#"nav[aria-label="Range"] a[aria-current="page"]"#))
            .map(text)
            .collect();
        assert_eq!(
            current,
            [if range.is_empty() { "Now" } else { "24h" }],
            "from {range:?}"
        );
    }

    // In the day range the Mesh and protocol switches keep the range and
    // the Window.
    let (html, _) = mesh.c.get_text(&format!("/triage?{q}&range=24h")).await;
    let page = Html::parse_document(&html);
    let switches: Vec<String> = page
        .select(&sel(
            r#"nav[aria-label="Mesh"] a, nav[aria-label="Protocol"] a"#,
        ))
        .map(|a| a.value().attr("href").unwrap().to_string())
        .collect();
    assert!(!switches.is_empty());
    assert!(
        switches
            .iter()
            .all(|l| l.starts_with("/triage?") && l.ends_with(&format!("&window={past}&range=24h"))),
        "{switches:?}"
    );
    // A range nobody has is refused, as a bad Window is.
    assert_eq!(mesh.c.get_status("/triage?range=7d").await.0, 400);
}

#[tokio::test]
async fn the_day_page_does_not_auto_refresh_while_the_now_page_still_does() {
    let w = recent_window_start();
    let c = TestController::start(&THREE, ManualClock::at(shown_from(w))).await;

    let (day, _) = c.get_text("/triage?range=24h").await;
    assert!(
        !day.contains(r#"http-equiv="refresh""#),
        "the historical day view must not reload itself"
    );
    assert!(
        !day.contains("refreshes each Window"),
        "the historical day view must not promise a refresh it will not do"
    );

    let (now, _) = c.get_text("/triage").await;
    assert!(
        now.contains(r#"http-equiv="refresh""#),
        "the live Now view still reloads itself each Window"
    );
    let (now_range, _) = c.get_text("/triage?range=now").await;
    assert!(
        now_range.contains(r#"http-equiv="refresh""#),
        "range=now is still the live Now view"
    );
}

#[tokio::test]
async fn the_page_lists_the_same_episodes_in_the_same_order_as_the_json() {
    let mesh = day().await;
    let json = mesh.episodes().await;
    let (html, content_type) = mesh.c.get_text("/triage?range=24h").await;
    assert!(content_type.starts_with("text/html"), "{content_type}");
    let page = Html::parse_document(&html);

    let shown: Vec<_> = page.select(&sel("details.epi")).collect();
    let ids_html: Vec<&str> = shown
        .iter()
        .map(|d| d.value().attr("data-id").unwrap())
        .collect();
    assert_eq!(ids_html, ids(&json));
    assert_eq!(ids_html.len(), 5, "{ids_html:?}");
    for (d, e) in shown.iter().zip(episodes(&json)) {
        let id = e["id"].as_str().unwrap();
        let attr = |k: &str| d.value().attr(k).unwrap_or_else(|| panic!("{id}: no {k}"));
        assert_eq!(attr("data-kind"), e["kind"].as_str().unwrap(), "{id}");
        assert_eq!(
            attr("data-severity"),
            e["severity"].as_str().unwrap(),
            "{id}"
        );
        assert_eq!(attr("data-score"), e["score"].to_string(), "{id}");
        assert_eq!(attr("data-start"), e["start"].to_string(), "{id}");
        assert_eq!(attr("data-windows"), e["windows"].to_string(), "{id}");
        assert_eq!(
            attr("data-ongoing"),
            e["ongoing"].as_bool().unwrap().to_string(),
            "{id}"
        );
        // Ongoing or ended, in words and not by colour alone.
        let words = text(*d);
        if e["ongoing"] == Value::Bool(true) {
            assert!(words.contains("still going"), "{id}: {words}");
        } else {
            assert!(words.contains("Ended"), "{id}: {words}");
        }
        assert!(
            words.contains(&format!("{} min", e["windows"])),
            "{id}: {words}"
        );
        assert!(
            words.contains(match e["severity"].as_str().unwrap() {
                "unreachable" => "Unreachable",
                "red" => "Red",
                "yellow" => "Yellow",
                other => other,
            }),
            "{id}: {words}"
        );
    }
    // The house rules of the Now range.
    assert!(!html.contains("<script"), "the page has a script");
    assert!(
        !html.contains("http://") && !html.contains("https://"),
        "an external URL"
    );
}

#[tokio::test]
async fn at_most_the_configured_number_of_episodes_is_listed_with_a_count_of_the_rest() {
    let mesh = day().await;
    let all = mesh.episodes().await;
    assert_eq!(all["count"], 5);
    assert_eq!(all["listed"], 5);
    assert_eq!(all["more"], 0);

    // The limit and the gap are configurable.
    let c = mesh
        .c
        .restart_with_toml(
            "[thresholds]\nloss_windows = 1\nred_loss_pct = 2.0\n\n[triage]\nepisode_limit = 3\nepisode_gap_windows = 2\n",
        )
        .await;
    let mesh = Mesh { c, w: mesh.w };
    let v = mesh.episodes().await;
    // With a gap of 2, sjc>ams's two quiet Windows no longer merge it: six.
    assert_eq!(v["count"], 6, "{v:#}");
    assert_eq!(v["listed"], 3);
    assert_eq!(v["more"], 3);
    assert_eq!(episodes(&v).len(), 3);
    let order: Vec<String> = episodes(&v).iter().map(pair_of).collect();
    assert_eq!(order, ["ams>fra", "fra>sjc", "sjc>ams"]);
    // The page says so too.
    let (html, _) = mesh.c.get_text("/triage?range=24h").await;
    let page = Html::parse_document(&html);
    assert_eq!(page.select(&sel("details.epi")).count(), 3);
    let more = page.select(&sel("#more-episodes")).next().unwrap();
    assert!(text(more).contains('3'), "{}", text(more));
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

/// Issue #64: the board shows a Pair's state now and Triage the worst of the
/// day, so an Episode that was Unreachable and is red now must say both.
#[tokio::test]
async fn an_ongoing_episode_says_its_state_now_beside_its_worst() {
    use support::alerts::{Q, at, finish_all};
    let probes = ["ams", "fra", "sjc", "nrt", "syd"];
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = TestController::start_over(&probes, ManualClock::at(shown_from(w0)), &agents).await;
    for k in 0..3 {
        let q = |s: &str, d: &str| match (s, d) {
            ("ams", "fra") if k == 0 => Q::Unreachable,
            ("ams", "fra") => Q::Red,
            _ => Q::Fine,
        };
        finish_all(&agents, &probes, w0, k, &q, &[]);
        c.clock.set(shown_from(at(w0, k)));
        c.collect().await;
    }
    let v = c.get_json("/api/episodes?family=ipv4&protocol=tcp").await;
    let e = episode(&v, "ams>fra");
    assert_eq!(e["severity"], "unreachable");
    assert_eq!(e["current"], "red", "{e:#}");
    let (html, _) = c
        .get_text("/triage?range=24h&family=ipv4&protocol=tcp")
        .await;
    let page = Html::parse_document(&html);
    let chips: Vec<String> = page
        .select(&sel("details.epi .chips .chip"))
        .map(text)
        .collect();
    assert_eq!(chips.len(), 2, "{chips:?}");
    assert!(chips[0].contains("Worst: Unreachable"), "{chips:?}");
    assert!(chips[1].contains("Now: Red"), "{chips:?}");
}
