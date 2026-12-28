//! Seam 2: the day range's **two-pass read** (ticket 02 of `triage-24h`),
//! observed over HTTP through `/api/episodes`. Fake Agents, a manual clock
//! and real ClickHouse.
//!
//! The day range may not judge every Pair of the Mesh over all 1,440
//! Windows. It first asks one cheap question that no Pair which went bad
//! can answer "no" to — the **narrowing** — and then judges only the Pairs
//! that survive it. `/api/episodes` says what it did: `pairs` is the Mesh's
//! Pairs, `pairs_read` the ones it judged, and `read=every-pair` asks for
//! the slow read that judges all of them, so the two can be compared.
//!
//! **The scripted day** ([`full_day`]). Three Metros, so six Pairs, with
//! the Baselines of `tests/triage.rs` (10 ms × (1 + |i − j|): 20 ms for
//! neighbours, 30 ms for the ends). Every Window of the day is delivered by
//! every Probe, ten Pings a Window, and so are the twenty-one Windows
//! before the range, which is where the Baseline comes from. `k` is a
//! Window's offset from the current one; the range is `k` in -1439..=0.
//! With `loss_windows = 1` and `loss_min_pings = 10` one lost Ping of ten
//! is 10% loss in that Window alone, which is red.
//!
//! | Pair      | Windows      | What is wrong          | Episode             |
//! |-----------|--------------|------------------------|---------------------|
//! | `sjc>ams` | -10..=-6     | nothing answered       | 5 × 10 = 50         |
//! | `fra>sjc` | -600..=-581  | p50 20 ms → 27 ms      | 20 × 1 = 20         |
//! | `ams>fra` | -900..=-898  | 1 Ping of 10 lost      | 3 × 4 = 12          |
//! | `ams>sjc` | -300         | p50 30 ms → 37 ms      | 1 × 1 = 1           |
//! | `fra>ams` | —            | nothing                | none                |
//! | `sjc>fra` | —            | nothing                | none                |
//!
//! So four of the six Pairs can have been bad, and each is found by a
//! different part of the narrowing: `ams>fra` by loss alone (its p50 never
//! moves), `fra>sjc` and `ams>sjc` by latency alone (no Ping is ever lost),
//! `sjc>ams` by both. `ams>sjc` is bad in a single Window.
//!
//! Two more days, each with one edge the day above does not have:
//!
//! - [`loss_before_the_range`]: a Pair that loses Pings in the three
//!   Windows *before* the range and is red in the range's first four
//!   Windows, because loss is summed over the trailing fifteen. The
//!   narrowing has to look back over that span too.
//! - [`a_source_with_a_gap`]: a Probe that did not deliver five Windows.
//!   Those Windows are Stale, which is quiet in a Pair Episode (ticket
//!   01), so no Episode comes of it — but the Pairs must still be let
//!   through, since what a Stale Window means is ticket 03's to decide.

mod support;

use pingmesh_export::{PairWindow, Window};
use serde_json::Value;
use support::*;

/// Every Metro these days use, in the order their Baselines are built
/// from: `METROS[..3]` is the three-Metro Mesh of the scripted day.
const METROS: [&str; 6] = ["ams", "fra", "sjc", "nyc", "lhr", "sin"];
const THREE: [&str; 3] = ["ams", "fra", "sjc"];
const TWO: [&str; 2] = ["ams", "fra"];
/// The Windows of the day range.
const DAY: i64 = 1440;
/// Windows before the range are delivered too: the Baseline comes from
/// them, and a loss span can reach back into them.
const BEFORE: i64 = 21;

fn base_ms(a: &str, b: &str) -> f64 {
    let pos = |m: &str| METROS.iter().position(|x| *x == m).unwrap() as i64;
    10.0 * (1 + (pos(a) - pos(b)).abs()) as f64
}

/// What one Pair's Window holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// Ten Pings answered at the Pair's Baseline.
    Ok,
    /// Ten Pings answered at 1 ms: a Pair so quick that the yellow bound's
    /// 5 ms floor is most of it.
    Fast,
    /// Ten Pings answered 7 ms above it: yellow.
    Drift,
    /// Nine of ten answered at the Baseline: red by loss, p50 unmoved.
    Lossy,
    /// Ten sent, none answered.
    Down,
}

fn pair_window(src: &str, dst: &str, kind: Kind) -> PairWindow {
    let base = base_ms(src, dst);
    match kind {
        Kind::Ok => answered(dst, &times(10, base)),
        Kind::Fast => answered(dst, &times(10, 1.0)),
        Kind::Drift => answered(dst, &times(10, base + 7.0)),
        Kind::Lossy => with_lost(answered(dst, &times(9, base)), 1),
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

    /// The day judged the slow way: every Pair of the Mesh.
    async fn every_pair(&self) -> Value {
        self.c.get_json("/api/episodes?read=every-pair").await
    }
}

/// Scripts and collects a day: `metros`, Windows `-(DAY - 1 + BEFORE)..=0`
/// from every Probe, each Pair's Window given by `script`, and the
/// Controller restarted on `toml` so the day is judged by those
/// thresholds. A Window a Probe should not deliver: `delivers`.
async fn scripted_day(
    metros: &[&str],
    toml: &str,
    script: impl Fn(&str, &str, i64) -> Kind,
    delivers: impl Fn(&str, i64) -> bool,
) -> Mesh {
    let w = recent_window_start();
    let c = TestController::start(metros, ManualClock::at(shown_from(w))).await;
    for src in metros {
        let others = || metros.iter().filter(|d| *d != src);
        let mut windows: Vec<Window> = Vec::new();
        for k in -(DAY - 1 + BEFORE)..=0 {
            if !delivers(src, k) {
                continue;
            }
            let pairs: Vec<PairWindow> = others()
                .map(|d| pair_window(src, d, script(src, d, k)))
                .collect();
            windows.push(window(src, w + 60 * k, pairs));
        }
        c.transport.serve(src, export_stream(&windows, "x"));
    }
    c.collect().await;
    let c = c.restart_with_toml(toml).await;
    Mesh { c, w }
}

/// Loss judged Window by Window, so one lost Ping of ten is red there and
/// nowhere else: the scripted day's arithmetic is then plain.
const PER_WINDOW_LOSS: &str = "[thresholds]\nloss_windows = 1\nloss_min_pings = 10\n";
/// Loss judged over the default fifteen trailing Windows, with few enough
/// Pings that ten a Window is enough to judge it.
const SPAN_LOSS: &str = "[thresholds]\nloss_min_pings = 10\n";

/// The scripted day of this module's doc.
async fn full_day() -> Mesh {
    scripted_day(
        &THREE,
        PER_WINDOW_LOSS,
        |src, dst, k| match (src, dst) {
            ("sjc", "ams") if (-10..=-6).contains(&k) => Kind::Down,
            ("fra", "sjc") if (-600..=-581).contains(&k) => Kind::Drift,
            ("ams", "fra") if (-900..=-898).contains(&k) => Kind::Lossy,
            ("ams", "sjc") if k == -300 => Kind::Drift,
            _ => Kind::Ok,
        },
        |_, _| true,
    )
    .await
}

fn episodes(v: &Value) -> &Vec<Value> {
    v["episodes"].as_array().expect("episodes")
}

/// "src>dst" of an Episode.
fn pair_of(e: &Value) -> String {
    format!(
        "{}>{}",
        e["source"].as_str().unwrap(),
        e["destination"].as_str().unwrap()
    )
}

fn n(v: &Value) -> i64 {
    v.as_i64().unwrap_or_else(|| panic!("not a number: {v}"))
}

fn episode<'a>(v: &'a Value, pair: &str) -> &'a Value {
    episodes(v)
        .iter()
        .find(|e| e["kind"] == "pair" && pair_of(e) == pair)
        .unwrap_or_else(|| panic!("no Episode for {pair} in {v:#}"))
}

/// The Episode of a subject, by the part of its id before the `@`:
/// `pair:ams>fra`, `probe:ams`, `stale:fra`. In a Mesh of two Metros one
/// bad Pair is half of a Probe's Pairs, so the Probe is sick and the
/// Episode is its, not the Pair's (ticket 03 claims Window by Window in the
/// Now range's order).
fn subject<'a>(v: &'a Value, id: &str) -> &'a Value {
    let found: Vec<&Value> = episodes(v)
        .iter()
        .filter(|e| e["id"].as_str().unwrap().starts_with(&format!("{id}@")))
        .collect();
    assert_eq!(found.len(), 1, "one Episode for {id} in {v:#}");
    found[0]
}

/// The two reads give the same Episodes, and the narrowed one judged
/// `expect_read` of the Mesh's `expect_pairs` Pairs.
async fn assert_same_both_ways(mesh: &Mesh, expect_pairs: i64, expect_read: i64) {
    let narrowed = mesh.episodes().await;
    let every = mesh.every_pair().await;
    assert_eq!(
        narrowed["episodes"], every["episodes"],
        "the narrowed read lost or invented Episodes"
    );
    assert_eq!(
        narrowed["ongoing_probes"], every["ongoing_probes"],
        "the narrowed read lost or invented hidden ongoing Probe Episodes"
    );
    assert_eq!(
        narrowed["ongoing_probes_more"], every["ongoing_probes_more"],
        "the narrowed read disagreed on omitted ongoing Probe summaries"
    );
    assert_eq!(narrowed["ongoing_probes_total"], every["ongoing_probes_total"]);
    assert_eq!(narrowed["count"], every["count"]);
    assert_eq!(narrowed["listed"], every["listed"]);
    assert_eq!(narrowed["more"], every["more"]);
    assert_eq!(n(&every["pairs"]), expect_pairs, "Pairs of the Mesh");
    assert_eq!(
        n(&every["pairs_read"]),
        expect_pairs,
        "the slow read judges every Pair"
    );
    assert_eq!(
        n(&narrowed["pairs"]),
        expect_pairs,
        "Pairs of the Mesh, narrowed read"
    );
    assert_eq!(
        n(&narrowed["pairs_read"]),
        expect_read,
        "Pairs the narrowed read judged: {narrowed:#}"
    );
}

// ------------------------------------------------- the day, both ways

#[tokio::test]
async fn judging_the_whole_day_the_narrowed_way_and_the_slow_way_gives_the_same_episodes() {
    let mesh = full_day().await;
    let v = mesh.episodes().await;

    // The scripted day, worked out by hand: four Episodes, worst first.
    let order: Vec<String> = episodes(&v).iter().map(pair_of).collect();
    assert_eq!(
        order,
        ["sjc>ams", "fra>sjc", "ams>fra", "ams>sjc"],
        "{v:#}"
    );
    let scores: Vec<i64> = episodes(&v).iter().map(|e| n(&e["score"])).collect();
    assert_eq!(scores, [50, 20, 12, 1]);
    assert_eq!(n(&v["count"]), 4);

    let down = episode(&v, "sjc>ams");
    assert_eq!(down["severity"], "unreachable");
    assert_eq!(n(&down["start"]), mesh.w - 10 * 60);
    assert_eq!(n(&down["end"]), mesh.w - 6 * 60);
    assert_eq!(n(&down["windows"]), 5);

    // Four Pairs could have been bad; the other two are never read.
    assert_same_both_ways(&mesh, 6, 4).await;
}

#[tokio::test]
async fn a_pair_bad_only_by_loss_is_still_found() {
    let mesh = full_day().await;
    let v = mesh.episodes().await;
    // ams>fra loses one Ping of ten in three Windows. Its p50 never moves,
    // so only the narrowing's loss question can find it.
    let lossy = episode(&v, "ams>fra");
    assert_eq!(lossy["severity"], "red");
    assert_eq!(n(&lossy["start"]), mesh.w - 900 * 60);
    assert_eq!(n(&lossy["end"]), mesh.w - 898 * 60);
    assert_eq!(n(&lossy["windows"]), 3);
    assert_eq!(n(&lossy["score"]), 12);
    assert_eq!(n(&lossy["window_counts"]["red"]), 3);
    assert_same_both_ways(&mesh, 6, 4).await;
}

#[tokio::test]
async fn a_lone_lost_ping_that_cannot_colour_a_window_is_not_let_through() {
    // Under the default thresholds a Window is judged over the trailing
    // fifteen and only once they hold 300 Pings. One lost Ping in a day
    // is not a bad Window, so the narrowing must not read the Pair for it:
    // on a real Mesh almost every Pair has one, and reading them all held
    // a day of the Mesh's histograms in the Controller.
    let mesh = scripted_day(
        &THREE,
        "[thresholds]\nloss_windows = 15\nloss_min_pings = 300\n",
        |src, dst, k| match (src, dst) {
            ("ams", "fra") if k == -100 => Kind::Lossy,
            _ => Kind::Ok,
        },
        |_, _| true,
    )
    .await;
    let v = mesh.episodes().await;
    assert_eq!(n(&v["count"]), 0, "{v:#}");
    assert_same_both_ways(&mesh, 6, 0).await;
}

#[tokio::test]
async fn a_pair_bad_only_by_latency_drift_or_for_a_single_window_is_still_found() {
    let mesh = full_day().await;
    let v = mesh.episodes().await;
    // fra>sjc drifts 20 ms -> 27 ms for 20 Windows; no Ping is ever lost.
    let drift = episode(&v, "fra>sjc");
    assert_eq!(drift["severity"], "yellow");
    assert_eq!(n(&drift["start"]), mesh.w - 600 * 60);
    assert_eq!(n(&drift["end"]), mesh.w - 581 * 60);
    assert_eq!(n(&drift["windows"]), 20);
    assert_eq!(n(&drift["score"]), 20);
    // ams>sjc drifts 30 ms -> 37 ms in one Window only.
    let blip = episode(&v, "ams>sjc");
    assert_eq!(blip["severity"], "yellow");
    assert_eq!(n(&blip["start"]), mesh.w - 300 * 60);
    assert_eq!(n(&blip["windows"]), 1);
    assert_eq!(n(&blip["score"]), 1);
    assert_same_both_ways(&mesh, 6, 4).await;
}

#[tokio::test]
async fn loss_before_the_range_that_colours_windows_inside_it_is_still_found() {
    // ams>fra loses one Ping of ten in the three Windows before the range.
    // Loss is summed over the trailing fifteen Windows, so the range's
    // first four Windows are red (3 lost of 150 is 2%), and the narrowing
    // must look back over that span to find it.
    let mesh = scripted_day(
        &TWO,
        SPAN_LOSS,
        |src, dst, k| match (src, dst) {
            ("ams", "fra") if (-(DAY + 2)..=-DAY).contains(&k) => Kind::Lossy,
            _ => Kind::Ok,
        },
        |_, _| true,
    )
    .await;
    let v = mesh.episodes().await;
    // Two Metros, so ams's one bad Pair is half its Pairs: a Probe Episode.
    let e = subject(&v, "probe:ams");
    assert_eq!(n(&v["count"]), 1, "{v:#}");
    assert_eq!(n(&e["pairs"]), 1);
    assert_eq!(e["flow"], "outbound");
    assert_eq!(e["severity"], "red");
    assert_eq!(n(&e["start"]), mesh.w - (DAY - 1) * 60, "the range's first Window");
    assert_eq!(n(&e["windows"]), 4);
    assert_eq!(n(&e["score"]), 16);
    // Only that Pair is read: the other direction is Healthy all day.
    assert_same_both_ways(&mesh, 2, 1).await;
}

#[tokio::test]
async fn a_pair_whose_source_delivered_nothing_is_still_let_through() {
    // fra delivers no Window for five minutes. Those Windows stay quiet in
    // a Pair Episode (ticket 01), but ticket 03 gives them a meaning of
    // their own: fra's row is unknown, so fra has a Stale Episode. The
    // Pairs of that source are read all the same, which is the narrowing's
    // widest condition.
    let mesh = scripted_day(
        &TWO,
        PER_WINDOW_LOSS,
        |_, _, _| Kind::Ok,
        |src, k| !(src == "fra" && (-500..=-496).contains(&k)),
    )
    .await;
    let v = mesh.episodes().await;
    assert_eq!(n(&v["count"]), 1, "{v:#}");
    let e = subject(&v, "stale:fra");
    assert_eq!(e["kind"], "stale");
    assert_eq!(e["severity"], "stale");
    assert_eq!(n(&e["start"]), mesh.w - 500 * 60);
    assert_eq!(n(&e["end"]), mesh.w - 496 * 60);
    assert_eq!(n(&e["windows"]), 5);
    // Five Windows at the Stale weight of 2, and fra's one outbound Pair
    // is what its row leaves unknown.
    assert_eq!(n(&e["score"]), 10);
    assert_eq!(n(&e["window_counts"]["stale"]), 5);
    assert_eq!(n(&e["pairs"]), 1);
    // No Pair Episode comes of it: a Stale Window is still quiet there.
    assert!(
        episodes(&v).iter().all(|e| e["kind"] != "pair"),
        "{v:#}"
    );
    // fra>ams is let through by the undelivered Windows; ams>fra is not.
    // The Stale Episode itself comes from the delivery receipts, so the two
    // reads see it alike.
    assert_same_both_ways(&mesh, 2, 1).await;
    let (html, _) = mesh.c.get_text("/triage?range=24h").await;
    assert!(html.contains("Triage"), "the page still renders");
}

#[tokio::test]
async fn a_pair_with_no_baseline_to_bound_is_still_let_through() {
    // ams delivers nothing before the range, so its Pairs have no Pings in
    // the six days every Baseline of the range shares and there is nothing
    // to bound their Baselines with. They are read; fra's are not. Both
    // Pairs run at 1 ms, under the yellow bound's 5 ms floor, so only
    // letting them through unbounded can find them.
    let mesh = scripted_day(
        &TWO,
        PER_WINDOW_LOSS,
        |_, _, _| Kind::Fast,
        |src, k| !(src == "ams" && k < -(DAY - 1)),
    )
    .await;
    let v = mesh.episodes().await;
    assert_eq!(n(&v["count"]), 0, "{v:#}");
    assert_same_both_ways(&mesh, 2, 1).await;
}

#[tokio::test]
async fn a_bad_range_read_is_refused() {
    let mesh = scripted_day(&TWO, PER_WINDOW_LOSS, |_, _, _| Kind::Ok, |_, _| true).await;
    assert_eq!(
        mesh.c.get_status("/api/episodes?read=sideways").await.0,
        400
    );
    // The two spellings that exist.
    let _ = mesh.c.get_json("/api/episodes?read=narrowed").await;
    let _ = mesh.c.get_json("/api/episodes?read=every-pair").await;
}

// -------------------------------------------------- a Baseline that restarted

/// A day across a Rebuild: `fra` is rebuilt 25 hours before the range
/// starts, so every Baseline in the range begins at the Rebuild. Before it
/// the Pairs of `ams` and `fra` ran at 40 ms over 30,000 Pings; after it at
/// 20 ms. `ams>fra` drifts to 27 ms for ten Windows in the range, which is
/// yellow against its real 20 ms Baseline — but the seven days as a whole
/// hold more slow Pings than fast ones, so a bound that ignored the Rebuild
/// would be 40 ms and would drop the Pair.
async fn rebuilt_day() -> Mesh {
    let w = recent_window_start();
    let range_start = w - (DAY - 1) * 60;
    let rebuilt_at = range_start - 25 * 3600;
    let agents = FakeAgents::default();
    // The old route, well before the Rebuild: one fat Window at 40 ms.
    for (src, dst) in [("ams", "fra"), ("fra", "ams")] {
        agents.finish(window(
            src,
            rebuilt_at - 3600,
            vec![answered(dst, &times(30_000, 40.0))],
        ));
    }
    let mut cloud = support::cloud::StubCloud::new();
    for m in TWO {
        cloud = cloud
            .offer(m, vec![support::cloud::plan("vc2-1c-1gb", 500, 1024)])
            .existing(m, "vc2-1c-1gb");
    }
    let c = TestController::start_fleet(
        vec![
            metro("ams", "Amsterdam", "Europe"),
            metro("fra", "Frankfurt", "Europe"),
        ],
        ManualClock::at(shown_from(rebuilt_at - 120)),
        &agents,
        std::sync::Arc::new(cloud),
        |c| c.primary = true,
    )
    .await;
    c.refresh().await;
    c.collect().await;
    c.reconcile().await;
    // The Rebuild.
    c.clock.set(shown_from(rebuilt_at));
    c.controller
        .rebuild_probe(
            &c.controller.primary_role().expect("the Primary"),
            "fra",
        )
        .await
        .expect("fra is rebuilt");
    // The new route: the day, 20 ms, with ten Windows of drift.
    for k in -(DAY - 1 + BEFORE)..=0 {
        for (src, dst) in [("ams", "fra"), ("fra", "ams")] {
            let kind = if (src, dst) == ("ams", "fra") && (-500..=-491).contains(&k) {
                Kind::Drift
            } else {
                Kind::Ok
            };
            agents.finish(window(src, w + 60 * k, vec![pair_window(src, dst, kind)]));
        }
    }
    c.clock.set(shown_from(w));
    c.collect().await;
    Mesh { c, w }
}

#[tokio::test]
async fn a_pair_whose_baseline_restarted_at_a_rebuild_is_still_let_through() {
    let mesh = rebuilt_day().await;
    let v = mesh.episodes().await;
    let e = subject(&v, "probe:ams");
    assert_eq!(n(&v["count"]), 1, "{v:#}");
    assert_eq!(n(&e["pairs"]), 1);
    assert_eq!(e["severity"], "yellow");
    assert_eq!(n(&e["start"]), mesh.w - 500 * 60);
    assert_eq!(n(&e["windows"]), 10);
    assert_eq!(n(&e["score"]), 10);
    // Both Pairs touch the rebuilt Probe, so both are read.
    assert_same_both_ways(&mesh, 2, 2).await;
}

// ------------------------------------------------- edge cases of the narrowing

/// The two reads agree on every Episode field (including strips and
/// members), without pinning the narrowed read's exact `pairs_read` count.
async fn assert_same_episodes(mesh: &Mesh) {
    let narrowed = mesh.episodes().await;
    let every = mesh.every_pair().await;
    assert_eq!(
        narrowed["episodes"], every["episodes"],
        "the narrowed read disagreed with the every-pair oracle"
    );
    assert_eq!(
        narrowed["ongoing_probes"], every["ongoing_probes"],
        "the narrowed read disagreed with the every-pair oracle on hidden ongoing Probe Episodes"
    );
    assert_eq!(
        narrowed["ongoing_probes_more"], every["ongoing_probes_more"],
        "the narrowed read disagreed with the every-pair oracle on omitted ongoing Probe summaries"
    );
    assert_eq!(narrowed["ongoing_probes_total"], every["ongoing_probes_total"]);
    assert_eq!(narrowed["count"], every["count"]);
    assert_eq!(narrowed["listed"], every["listed"]);
    assert_eq!(narrowed["more"], every["more"]);
    assert_eq!(narrowed["pairs"], every["pairs"]);
    assert_eq!(n(&every["pairs_read"]), n(&every["pairs"]));
    assert!(
        n(&narrowed["pairs_read"]) <= n(&narrowed["pairs"]),
        "the narrowed read judged more Pairs than the Mesh has"
    );
}

#[tokio::test]
async fn loss_span_and_recent_lost_across_an_hour_boundary_are_judged_the_same() {
    // Losses on both sides of a clock-hour boundary, judged over the
    // trailing fifteen Windows: the first pass's loss query and the second
    // pass's minute lookback both cross the hour boundary. Loss is red
    // while a Ping was lost in the recent windows, then stops.
    let w = recent_window_start();
    let hour = (w.div_euclid(3600) - 6) * 3600;
    let k = (hour - w) / 60;
    assert!((-1439..=-6).contains(&k), "hour boundary inside range: {k}");
    let mesh = scripted_day(
        &TWO,
        SPAN_LOSS,
        |src, dst, at| match (src, dst) {
            ("ams", "fra") if (k - 2..=k + 1).contains(&at) => Kind::Lossy,
            _ => Kind::Ok,
        },
        |_, _| true,
    )
    .await;
    let v = mesh.episodes().await;
    assert!(n(&v["count"]) >= 1, "the boundary loss Episode: {v:#}");
    assert_same_episodes(&mesh).await;
}

#[tokio::test]
async fn a_seven_day_slide_and_a_bad_window_at_an_hour_boundary_match_every_pair() {
    // The Baseline of `ams>fra` is dominated by 100 Pings a minute at
    // 40 ms in one hour exactly seven days before `slide_h`. During
    // `slide_h` those old minutes leave the trailing Baseline one by one
    // (across a clock-hour boundary), so the Baseline drops from 40 ms to
    // 10 ms mid-hour. The Pair's own Pings are 20 ms in `slide_h`: healthy
    // against 40 ms, yellow against 10 ms, so the Episode starts at the
    // exact minute the baseline crosses and ends at the hour boundary.
    // The old hour is rolled up from windows_hourly; its minutes are read
    // only inside the candidate hour.
    let w = recent_window_start();
    let c = TestController::start(&THREE, ManualClock::at(shown_from(w))).await;
    let slide_h = (w.div_euclid(3600) - 6) * 3600;
    let old_h = slide_h - 7 * 86_400;
    for src in THREE {
        let mut windows: Vec<Window> = Vec::new();
        for k in -(DAY - 1 + BEFORE)..=0 {
            let t = w + 60 * k;
            let pairs: Vec<PairWindow> = THREE
                .iter()
                .filter(|d| **d != src)
                .map(|d| {
                    if (src, *d) == ("ams", "fra") {
                        if (slide_h..slide_h + 3600).contains(&t) {
                            answered(d, &times(1, 20.0))
                        } else {
                            answered(d, &times(1, 10.0))
                        }
                    } else {
                        answered(d, &times(1, base_ms(src, d)))
                    }
                })
                .collect();
            windows.push(window(src, t, pairs));
        }
        if src == "ams" {
            for m in 0..60 {
                windows.push(window(
                    "ams",
                    old_h + m * 60,
                    vec![answered("fra", &times(100, 40.0))],
                ));
            }
        }
        windows.sort_by_key(|w| w.start);
        c.transport.serve(src, export_stream(&windows, "x"));
    }
    c.collect().await;
    // Seven days of history is more hours than one rollup round covers:
    // a second (empty) collection round rolls the rest of the range hours.
    for src in THREE {
        c.transport.serve(src, export_stream(&[], "y"));
    }
    c.collect().await;
    let c = c.restart_with_toml(PER_WINDOW_LOSS).await;
    let mesh = Mesh { c, w };
    let v = mesh.episodes().await;
    assert!(n(&v["count"]) >= 1, "the mid-hour baseline crossing: {v:#}");
    assert_same_episodes(&mesh).await;
}

#[tokio::test]
async fn a_late_duplicate_window_in_an_unrolled_hour_falls_back_to_minute_rows() {
    // A late Window stored directly into `windows` without re-rolling its
    // hour: the hourly rollup disagrees with the minute counts. The first
    // pass must fall back to that hour (not trust the stale rollup), and
    // the second pass must read its minute rows; the answer must equal the
    // every-pair oracle. The same row is inserted twice (a re-stored
    // duplicate), which FINAL must collapse.
    let mesh = full_day().await;
    let late = mesh.w - 650 * 60;
    let bucket = pingmesh_export::bucket_index(27_000);
    let hist = format!(
        "arrayMap(x -> if(x = {bucket}, toUInt32(10), toUInt32(0)), range({}))",
        pingmesh_export::BUCKETS
    );
    for _ in 0..2 {
        mesh.c
            .exec_sql(&format!(
                "INSERT INTO windows (source, destination, family, protocol, window_start, sent, answered, histogram)
                 VALUES ('ams', 'fra', 'ipv4', 'tcp', toDateTime({late}, 'UTC'), 10, 10, {hist})"
            ))
            .await;
    }
    let v = mesh.episodes().await;
    assert!(n(&v["count"]) >= 1, "{v:#}");
    assert_same_episodes(&mesh).await;
}

#[tokio::test]
async fn a_probe_episode_whose_members_change_across_hours_renders_exact_member_cells() {
    // A Probe Episode spans a clock-hour boundary with different bad Pairs
    // on each side: `ams>fra` and `ams>sjc` are Unreachable just before
    // the boundary, `fra>ams` and `sjc>ams` just after it (three quiet
    // minutes between, under the default gap of five, so one Episode). Its
    // `worst` is the earlier Window, where the later-bad Pairs are Healthy.
    // Their earlier hour is not one of their candidate hours under the
    // narrowed read, so their member figures must still be judged exactly
    // (counts, p50 and Baseline), not synthesized with zeros, and must
    // match `?read=every-pair`.
    let w = recent_window_start();
    let boundary_hour = (w.div_euclid(3600) - 6) * 3600;
    let boundary_k = (boundary_hour - w) / 60;
    assert!((-1439..=-6).contains(&(boundary_k + 1)));
    let early = boundary_k - 3;
    let late = boundary_k + 1;
    let mesh = scripted_day(
        &THREE,
        PER_WINDOW_LOSS,
        |src, dst, k| match (src, dst) {
            ("ams", "fra") | ("ams", "sjc") if k == early => Kind::Down,
            ("fra", "ams") | ("sjc", "ams") if k == late => Kind::Down,
            _ => Kind::Ok,
        },
        |_, _| true,
    )
    .await;
    let v = mesh.episodes().await;
    let e = subject(&v, "probe:ams");
    assert_eq!(n(&e["worst"]), mesh.w + early * 60, "{v:#}");
    assert_eq!(e["members"].as_array().unwrap().len(), 4, "{v:#}");
    assert_same_episodes(&mesh).await;
    for (src, dst) in [("fra", "ams"), ("sjc", "ams")] {
        let member = e["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["source"] == src && m["destination"] == dst)
            .unwrap_or_else(|| panic!("no member {src}>{dst} in {v:#}"));
        assert_eq!(member["state"], "healthy", "{member:#}");
        assert_eq!(n(&member["sent"]), 10, "{member:#}");
        assert_eq!(n(&member["answered"]), 10, "{member:#}");
        assert!(member["p50_ms"].is_number(), "{member:#}");
        assert!(member["baseline_ms"].is_number(), "{member:#}");
    }
}

// ------------------------------------------------------------------- cost

impl Mesh {
    /// How many SELECTs on the Pair Windows (`windows`, `windows_hourly`)
    /// ClickHouse ran for `GET path`, from its own query log, and how long
    /// the request took.
    async fn window_selects_for(&self, path: &str) -> (usize, u64, std::time::Duration) {
        let ch = &self.c.config.clickhouse;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let run = |sql: String| {
            let http = http.clone();
            let (url, db) = (ch.url.clone(), ch.database.clone());
            let (user, pass) = (ch.user.clone().unwrap(), ch.password.clone().unwrap());
            async move {
                let r = http
                    .post(url)
                    .query(&[("database", db)])
                    .header("X-ClickHouse-User", user)
                    .header("X-ClickHouse-Key", pass)
                    .body(sql)
                    .send()
                    .await
                    .unwrap();
                assert!(r.status().is_success());
                r.text().await.unwrap()
            }
        };
        run("SYSTEM FLUSH LOGS".into()).await;
        let before = run("SELECT toString(now64(6))".into())
            .await
            .trim()
            .to_string();
        let started = std::time::Instant::now();
        self.c.get_json(path).await;
        let took = started.elapsed();
        run("SYSTEM FLUSH LOGS".into()).await;
        let n = run(format!(
            "SELECT count(), sum(result_bytes) FROM system.query_log
             WHERE type = 'QueryFinish' AND query_kind = 'Select'
               AND has(databases, '{}')
               AND event_time_microseconds > toDateTime64('{before}', 6)
               AND arrayExists(t -> endsWith(t, '.windows') OR endsWith(t, '.windows_hourly'), tables)",
            ch.database
        ))
        .await;
        let mut fields = n.trim().split('\t');
        let selects: usize = fields.next().unwrap_or("0").parse().unwrap_or(0);
        let bytes: u64 = fields.next().unwrap_or("0").parse().unwrap_or(0);
        (selects, bytes, took)
    }
}

/// Six Metros, so thirty Pairs, of which one Pair is Unreachable for five
/// Windows and the other twenty-nine are Healthy all day: what the
/// narrowing is for.
async fn wide_day() -> Mesh {
    scripted_day(
        &METROS,
        PER_WINDOW_LOSS,
        |src, dst, k| match (src, dst) {
            ("sjc", "ams") if (-10..=-6).contains(&k) => Kind::Down,
            _ => Kind::Ok,
        },
        |_, _| true,
    )
    .await
}

#[tokio::test]
async fn a_mesh_whose_pairs_are_nearly_all_healthy_is_read_a_pair_at_a_time() {
    let mesh = wide_day().await;
    let v = mesh.episodes().await;
    assert_eq!(n(&v["count"]), 1, "{v:#}");
    assert_eq!(pair_of(&episodes(&v)[0]), "sjc>ams");
    assert_same_both_ways(&mesh, 30, 1).await;

    // A fresh Mesh: the cached answer from the assertions above is the
    // point of the cache, so measuring the cold queries uses a new one.
    let fresh = wide_day().await;
    let (narrowed_n, narrowed_bytes, narrowed_took) =
        fresh.window_selects_for("/api/episodes").await;
    let (every_n, every_bytes, every_took) = fresh
        .window_selects_for("/api/episodes?read=every-pair")
        .await;
    println!(
        "wide mesh: narrowed {narrowed_n} selects / {narrowed_bytes} result bytes / {narrowed_took:?}, \
         every-pair {every_n} selects / {every_bytes} result bytes / {every_took:?}"
    );
    // A deterministic work gate, not a wall-clock race on a shared runner:
    // reading one Pair of thirty must move far fewer histogram bytes than
    // reading all thirty. (A 2x wall-time assertion failed on unmodified
    // 54d1aaf on the pinned shared 4-vCPU runner too: 114.5 ms vs 122.0 ms.)
    assert!(
        narrowed_bytes * 2 < every_bytes,
        "reading one Pair of thirty moved {narrowed_bytes} result bytes, reading all thirty {every_bytes}"
    );
}

#[tokio::test]
async fn the_same_day_window_is_cached_until_new_data_arrives() {
    let mesh = full_day().await;
    let (first, _, _) = mesh.window_selects_for("/api/episodes").await;
    assert!(first > 0, "the first day read queries the Pair Windows");
    let (second, _, _) = mesh.window_selects_for("/api/episodes").await;
    assert_eq!(second, 0, "the second read of the same Window is cached");
    // An ordinary new Window newer than the cached day's range arrives:
    // it cannot change that past day, so the cached answer survives.
    let newer = mesh.w + 60;
    mesh.c.transport.serve(
        "ams",
        export_stream(
            &[window(
                "ams",
                newer,
                vec![pair_window("ams", "fra", Kind::Ok)],
            )],
            "z",
        ),
    );
    mesh.c.collect().await;
    let (after_new, _, _) = mesh.window_selects_for("/api/episodes").await;
    assert_eq!(
        after_new, 0,
        "a newer Window outside the cached day leaves it cached"
    );
    // A late Window inside the cached range arrives and changes the answer.
    let late = mesh.w - 600;
    mesh.c.transport.serve(
        "ams",
        export_stream(
            &[window(
                "ams",
                late,
                vec![pair_window("ams", "fra", Kind::Down)],
            )],
            "y",
        ),
    );
    mesh.c.collect().await;
    let (after_collect, _, _) = mesh.window_selects_for("/api/episodes").await;
    assert!(
        after_collect > 0,
        "a late Window inside the range invalidates the cached day answer"
    );
}

#[tokio::test]
async fn the_day_costs_a_few_queries_not_one_per_window() {
    let mesh = full_day().await;
    let (matrix, _, matrix_took) = mesh.window_selects_for("/api/matrix").await;
    assert!(matrix >= 2, "the counter sees a Matrix's reads: {matrix}");
    let (narrowed, _, narrowed_took) = mesh.window_selects_for("/api/episodes").await;
    let (every, _, every_took) = mesh.window_selects_for("/api/episodes?read=every-pair").await;
    // The narrowing adds a fixed handful of reads over the day (the
    // counts-only loss question and hour statistics, the Baseline's merge
    // and shared Ping count, and the hourly/unrolled-hour screening
    // requests) plus, in the second pass, a chunk's hourly/minute reads
    // and the old-day count read done once for all narrowed Pairs (instead
    // of as a union branch in every chunk). The Baseline's merge is three
    // reads: what the rolled-up hours hold, their merge (kept for the next
    // read) and the edge minutes. That is ten more than the slow read here
    // and still independent of the 1,440 Windows; 1,440 Matrices would be
    // far more.
    assert!(
        narrowed <= every + 10,
        "narrowed {narrowed} selects, every-pair {every}"
    );
    assert!(
        narrowed <= matrix * 5,
        "the day reads the Pair Windows {narrowed} times; one Matrix reads them {matrix} times"
    );
    assert!(
        (narrowed as i64) < DAY / 10,
        "{narrowed} selects for {DAY} Windows"
    );
    println!(
        "cost: matrix {matrix} selects in {matrix_took:?}; \
         day narrowed {narrowed} selects in {narrowed_took:?}; \
         day every-pair {every} selects in {every_took:?}"
    );
}
