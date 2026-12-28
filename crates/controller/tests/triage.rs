//! Seam 2: the Triage view (ticket 16), observed over HTTP through its JSON
//! (`/api/problems`) and its HTML (`/triage`), next to the Matrix JSON it
//! must agree with. Fake Agents, a manual clock and real ClickHouse.
//!
//! Worked scenario. The mesh has Metros in the order given, and the Pair
//! between Metros `i` and `j` has a Baseline of `10 ms * (1 + |i - j|)` in
//! both directions (20 ms for neighbours, up to 50 ms; every Pair has an
//! old Window of 1,000 Pings at that RTT, so it has a Baseline that a few
//! bad minutes cannot move). In a Window a Pair is either at its Baseline,
//! or:
//!
//! - **yellow:** Baseline + 7 ms (yellow limit: Baseline + max(10%, 5 ms),
//!   red limit: Baseline + max(25%, 15 ms); for Baselines of 20 to 50 ms the
//!   limits are 25 to 55 ms and 35 to 65 ms, and +7 ms is over the first
//!   and under the second);
//! - **red:** Baseline + 20 ms (over the red limit for every Baseline here);
//! - **down:** every Ping lost (Unreachable);
//! - **loss3:** 3 of 100 Pings lost at the Baseline's RTT (loss limit:
//!   over 2% is red).
//!
//! With `n` Metros a Metro has `2 * (n - 1)` Pairs, and it is a Probe
//! Problem when 30% or more of them are bad (Unreachable or Degraded):
//! 3 of 8 for the five Metros below, 3 of 10 for six.

mod support;

use std::sync::Arc;

use pingmesh_export::{Family, PairWindow, Protocol, Window};
use scraper::{Html, Selector};
use serde_json::Value;
use support::cloud::{StubCloud, plan};
use support::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Ok,
    Yellow,
    Red,
    Down,
    Loss3,
}

const FIVE: [&str; 5] = ["ams", "fra", "sjc", "nrt", "sgp"];
const SEVEN: [&str; 7] = ["ams", "fra", "sjc", "nrt", "sgp", "lhr", "syd"];

fn base_ms(metros: &[&str], a: &str, b: &str) -> f64 {
    let pos = |m: &str| metros.iter().position(|x| *x == m).unwrap() as i64;
    10.0 * (1 + (pos(a) - pos(b)).abs()) as f64
}

type KindFn<'a> = Box<dyn Fn(&str, &str, i64) -> Kind + 'a>;
type AbsentFn<'a> = Box<dyn Fn(&str, i64) -> bool + 'a>;
type StealFn<'a> = Box<dyn Fn(&str, i64) -> Option<f64> + 'a>;

/// A scripted mesh. `k` is a Window's offset from the current one: 0 is
/// the current Window, -1 the one before.
struct Script<'a> {
    metros: &'a [&'a str],
    /// How many Windows to deliver: offsets `-(windows - 1)..=0`.
    windows: i64,
    kind: KindFn<'a>,
    /// The source delivers no Window at this offset (a gap).
    absent: AbsentFn<'a>,
    /// Probes whose Agent never answers a pull.
    silent: Vec<&'a str>,
    steal: StealFn<'a>,
}

impl<'a> Script<'a> {
    fn new(metros: &'a [&'a str]) -> Self {
        Script {
            metros,
            windows: 1,
            kind: Box::new(|_, _, _| Kind::Ok),
            absent: Box::new(|_, _| false),
            silent: Vec::new(),
            steal: Box::new(|_, _| None),
        }
    }
    fn windows(mut self, n: i64) -> Self {
        self.windows = n;
        self
    }
    /// Every Pair is `kind` in the current Window and Healthy before it.
    fn now(mut self, bad: &'a [(&'a str, &'a str, Kind)]) -> Self {
        self.kind = Box::new(move |s, d, k| {
            bad.iter()
                .find(|(a, b, _)| *a == s && *b == d && k == 0)
                .map_or(Kind::Ok, |t| t.2)
        });
        self
    }
    fn kind(mut self, f: impl Fn(&str, &str, i64) -> Kind + 'a) -> Self {
        self.kind = Box::new(f);
        self
    }
    fn absent(mut self, f: impl Fn(&str, i64) -> bool + 'a) -> Self {
        self.absent = Box::new(f);
        self
    }
    fn silent(mut self, probes: &[&'a str]) -> Self {
        self.silent = probes.to_vec();
        self
    }
    fn steal(mut self, f: impl Fn(&str, i64) -> Option<f64> + 'a) -> Self {
        self.steal = Box::new(f);
        self
    }

    fn pair(&self, src: &str, dst: &str, k: i64) -> PairWindow {
        let base = base_ms(self.metros, src, dst);
        match (self.kind)(src, dst, k) {
            Kind::Ok => answered(dst, &times(10, base)),
            Kind::Yellow => answered(dst, &times(10, base + 7.0)),
            Kind::Red => answered(dst, &times(10, base + 20.0)),
            Kind::Down => unanswered(dst, 10),
            Kind::Loss3 => with_lost(answered(dst, &times(97, base)), 3),
        }
    }

    /// Starts the Controller and has it pull every Agent once. Returns it
    /// with the current Window.
    async fn run(self) -> Mesh {
        let w = recent_window_start();
        let c = TestController::start(self.metros, ManualClock::at(shown_from(w))).await;
        for src in self.metros.iter().filter(|m| !self.silent.contains(m)) {
            let others = || self.metros.iter().filter(|d| *d != src);
            // The Baseline: a long, quiet history.
            let mut windows: Vec<Window> = vec![window(
                src,
                w - 7200,
                others()
                    .map(|d| answered(d, &times(1000, base_ms(self.metros, src, d))))
                    .collect(),
            )];
            for k in -(self.windows - 1)..=0 {
                if (self.absent)(src, k) {
                    continue;
                }
                let pairs: Vec<PairWindow> = others().map(|d| self.pair(src, d, k)).collect();
                let mut win = window(src, w + 60 * k, pairs);
                if let Some(steal) = (self.steal)(src, k) {
                    win = with_steal(win, steal);
                }
                windows.push(win);
            }
            c.transport.serve(src, export_stream(&windows, "x"));
        }
        c.collect().await;
        Mesh { c, w }
    }
}

struct Mesh {
    c: TestController,
    /// The current Window.
    w: i64,
}

impl Mesh {
    async fn problems(&self) -> Value {
        self.c.get_json("/api/problems").await
    }
}

fn problems(v: &Value) -> &Vec<Value> {
    v["problems"].as_array().expect("problems")
}

fn ids(v: &Value) -> Vec<&str> {
    problems(v)
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect()
}

fn problem<'a>(v: &'a Value, id: &str) -> &'a Value {
    problems(v)
        .iter()
        .find(|p| p["id"] == id)
        .unwrap_or_else(|| panic!("no Problem {id} in {v:#}"))
}

/// The Pairs of a Problem as "src>dst", in the order listed.
fn pair_names(p: &Value) -> Vec<String> {
    p["pairs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            format!(
                "{}>{}",
                c["source"].as_str().unwrap(),
                c["destination"].as_str().unwrap()
            )
        })
        .collect()
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

fn names(list: &[&str]) -> Vec<String> {
    sorted(list.iter().map(|s| s.to_string()).collect())
}

#[tokio::test]
async fn one_probe_degraded_on_all_its_pairs_is_one_probe_problem_not_one_per_pair() {
    // sjc is red towards and from every other Probe: 8 bad Pairs.
    let bad: Vec<(&str, &str, Kind)> = FIVE
        .iter()
        .filter(|m| **m != "sjc")
        .flat_map(|m| [("sjc", *m, Kind::Red), (*m, "sjc", Kind::Red)])
        .collect();
    let mesh = Script::new(&FIVE).now(&bad).run().await;
    let v = mesh.problems().await;

    assert_eq!(v["count"], 1, "{v:#}");
    assert_eq!(ids(&v), ["probe:sjc"]);
    let p = problem(&v, "probe:sjc");
    assert_eq!(p["kind"], "probe");
    assert_eq!(p["probe"], "sjc");
    assert_eq!(p["severity"], "red");
    assert_eq!(p["flow"], "both");
    assert_eq!(
        sorted(pair_names(p)),
        names(&[
            "sjc>ams", "sjc>fra", "sjc>nrt", "sjc>sgp", "ams>sjc", "fra>sjc", "nrt>sjc", "sgp>sjc"
        ])
    );
    // The Pair counts by state: 20 Pairs, 8 of them red.
    assert_eq!(
        v["pair_counts"],
        serde_json::json!({
            "pairs": 20, "healthy": 12, "yellow": 0, "red": 8,
            "unreachable": 0, "stale": 0, "bad": 8
        })
    );
}

#[tokio::test]
async fn a_probe_whose_pairs_are_bad_only_inbound_says_inbound_only_and_only_outbound_says_outbound_only()
 {
    // Everyone's Pings to sjc are red (4 of its 8 Pairs, 50%), and nrt
    // alone sends yellow Pings to all the others (4 of its 8).
    let bad: Vec<(&str, &str, Kind)> = FIVE
        .iter()
        .filter(|m| **m != "sjc")
        .map(|m| (*m, "sjc", Kind::Red))
        .chain(
            FIVE.iter()
                .filter(|m| **m != "nrt" && **m != "sjc")
                .map(|m| ("nrt", *m, Kind::Yellow)),
        )
        .collect();
    let mesh = Script::new(&FIVE).now(&bad).run().await;
    let v = mesh.problems().await;

    // nrt -> sjc is red like the others and also nrt's: 4 of nrt's 8 Pairs
    // are bad, so it is sick too. Both have four bad Pairs, and nrt comes
    // first in Matrix display order, so the Pair between them is nrt's.
    // nrt is listed first: same severity, more Pairs.
    assert_eq!(ids(&v), ["probe:nrt", "probe:sjc"], "{v:#}");
    let nrt = problem(&v, "probe:nrt");
    assert_eq!(nrt["flow"], "outbound");
    assert_eq!(
        nrt["counts"],
        serde_json::json!({"outbound": 4, "outbound_bad": 4, "inbound": 4, "inbound_bad": 0})
    );
    assert_eq!(nrt["severity"], "red");
    assert_eq!(
        sorted(pair_names(nrt)),
        names(&["nrt>ams", "nrt>fra", "nrt>sgp", "nrt>sjc"])
    );
    let sjc = problem(&v, "probe:sjc");
    assert_eq!(sjc["flow"], "inbound");
    assert_eq!(
        sjc["counts"],
        serde_json::json!({"outbound": 4, "outbound_bad": 0, "inbound": 4, "inbound_bad": 4})
    );
    assert_eq!(sjc["severity"], "red");
    assert_eq!(
        sorted(pair_names(sjc)),
        names(&["ams>sjc", "fra>sjc", "sgp>sjc"])
    );
}

#[tokio::test]
async fn a_host_suspect_probes_bad_outbound_pairs_are_one_host_suspect_problem() {
    // Seven Probes, so a Probe has 12 Pairs. sjc's steal is 35% in the
    // current Window. Its Pings to ams and fra are yellow, and fra -> sjc
    // is red: 3 of its 12 Pairs (25%), so it is not a Probe Problem.
    // fra -> sjc is inbound, so it stays a Pair Problem. nrt (steal 3%,
    // not suspect) sends yellow Pings to ams: a Pair Problem.
    let bad = [
        ("sjc", "ams", Kind::Yellow),
        ("sjc", "fra", Kind::Yellow),
        ("fra", "sjc", Kind::Red),
        ("nrt", "ams", Kind::Yellow),
    ];
    let mesh = Script::new(&SEVEN)
        .now(&bad)
        .steal(|m, k| match (m, k) {
            ("sjc", 0) => Some(35.0),
            (_, 0) => Some(3.0),
            _ => None,
        })
        .run()
        .await;
    let v = mesh.problems().await;

    assert_eq!(
        ids(&v),
        ["pair:fra>sjc", "host_suspect:sjc", "pair:nrt>ams"],
        "{v:#}"
    );
    let host = problem(&v, "host_suspect:sjc");
    assert_eq!(host["kind"], "host_suspect");
    assert_eq!(host["probe"], "sjc");
    assert_eq!(host["host_suspect"], 35.0);
    assert_eq!(host["severity"], "yellow");
    assert_eq!(sorted(pair_names(host)), names(&["sjc>ams", "sjc>fra"]));
    // Its inbound Pair and the other Probe's are plain Pair Problems.
    assert_eq!(problem(&v, "pair:fra>sjc")["host_suspect"], Value::Null);
    assert_eq!(problem(&v, "pair:nrt>ams")["kind"], "pair");
    assert_eq!(v["count"], 3);
}

#[tokio::test]
async fn a_host_suspect_probe_that_is_also_sick_is_a_probe_problem_marked_host_suspect() {
    // sjc: steal 20%, yellow to ams, fra and nrt (3 of 8 Pairs, 37%).
    let bad = [
        ("sjc", "ams", Kind::Yellow),
        ("sjc", "fra", Kind::Yellow),
        ("sjc", "nrt", Kind::Yellow),
    ];
    let mesh = Script::new(&FIVE)
        .now(&bad)
        .steal(|m, k| (m == "sjc" && k == 0).then_some(20.0))
        .run()
        .await;
    let v = mesh.problems().await;
    assert_eq!(ids(&v), ["probe:sjc"], "{v:#}");
    assert_eq!(v["problems"][0]["host_suspect"], 20.0);
    assert_eq!(v["problems"][0]["flow"], "outbound");
}

#[tokio::test]
async fn a_one_way_bad_pair_is_a_pair_problem_marked_one_way_and_a_bad_reverse_joins_it() {
    // ams -> fra is yellow with the reverse Healthy: one-way. sjc <-> nrt
    // is bad both ways (down one way, red the other): one Problem.
    // fra -> sgp loses 3% of its Pings. Each Probe has at most 2 bad
    // Pairs of 8, so no Probe is sick.
    let bad = [
        ("ams", "fra", Kind::Yellow),
        ("sjc", "nrt", Kind::Down),
        ("nrt", "sjc", Kind::Red),
        ("fra", "sgp", Kind::Loss3),
    ];
    let mesh = Script::new(&FIVE).now(&bad).run().await;
    let v = mesh.problems().await;

    assert_eq!(
        ids(&v),
        ["pair:nrt>sjc", "pair:fra>sgp", "pair:ams>fra"],
        "{v:#}"
    );
    let one_way = problem(&v, "pair:ams>fra");
    assert_eq!(one_way["one_way"], true);
    assert_eq!(one_way["severity"], "yellow");
    assert_eq!(one_way["cause"], "latency_drift");
    assert_eq!(pair_names(one_way), ["ams>fra"]);

    let both = problem(&v, "pair:nrt>sjc");
    assert_eq!(both["one_way"], false);
    assert_eq!(both["severity"], "unreachable");
    assert_eq!(both["cause"], "unreachable");
    // Worst first: the Unreachable Pair, then the red one.
    assert_eq!(pair_names(both), ["sjc>nrt", "nrt>sjc"]);

    let loss = problem(&v, "pair:fra>sgp");
    assert_eq!(loss["cause"], "loss");
    assert_eq!(loss["severity"], "red");
    assert_eq!(loss["pairs"][0]["loss_pct"], 3.0);
    assert_eq!(v["count"], 3);
}

#[tokio::test]
async fn a_stale_probe_is_its_own_problem_and_its_pairs_are_not_counted_as_bad() {
    // nrt never answers a pull: its row is Stale. The others' Pings to it
    // were fine.
    let mesh = Script::new(&FIVE).silent(&["nrt"]).run().await;
    let v = mesh.problems().await;

    assert_eq!(ids(&v), ["stale:nrt"], "{v:#}");
    let p = problem(&v, "stale:nrt");
    assert_eq!(p["kind"], "stale");
    assert_eq!(p["severity"], "stale");
    assert_eq!(p["probe"], "nrt");
    assert_eq!(p["unknown_pairs"], 4);
    assert_eq!(p["pairs"], serde_json::json!([]));
    // 4 Stale Pairs, 16 Healthy ones, none bad.
    assert_eq!(
        v["pair_counts"],
        serde_json::json!({
            "pairs": 20, "healthy": 16, "yellow": 0, "red": 0,
            "unreachable": 0, "stale": 4, "bad": 0
        })
    );
    assert_eq!(v["count"], 1);
}

#[tokio::test]
async fn a_stale_probe_that_others_cannot_reach_is_a_stale_problem_and_an_inbound_probe_problem() {
    // The VM is down: nrt is Stale and everyone's Pings to it are lost.
    let bad: Vec<(&str, &str, Kind)> = FIVE
        .iter()
        .filter(|m| **m != "nrt")
        .map(|m| (*m, "nrt", Kind::Down))
        .collect();
    let mesh = Script::new(&FIVE).now(&bad).silent(&["nrt"]).run().await;
    let v = mesh.problems().await;
    assert_eq!(ids(&v), ["probe:nrt", "stale:nrt"], "{v:#}");
    assert_eq!(problem(&v, "probe:nrt")["flow"], "inbound");
    assert_eq!(problem(&v, "probe:nrt")["severity"], "unreachable");
    assert_eq!(v["pair_counts"]["bad"], 4);
    assert_eq!(v["pair_counts"]["stale"], 4);
}

#[tokio::test]
async fn problems_are_ordered_unreachable_then_red_then_yellow_then_stale_and_the_bigger_first() {
    // Seven Probes (a Probe is sick at 4 of its 12 Pairs; none has more
    // than 3 bad), syd silent so Stale. Problems of the same severity and
    // size are ordered by the Matrix's display order.
    //   ams -> fra yellow, one Pair
    //   sjc -> nrt red
    //   sgp -> ams down
    //   nrt <-> lhr yellow both ways: two Pairs, one Problem, which
    //   outranks the single yellow Pair although that comes first in
    //   display order.
    let bad = [
        ("ams", "fra", Kind::Yellow),
        ("sjc", "nrt", Kind::Red),
        ("sgp", "ams", Kind::Down),
        ("nrt", "lhr", Kind::Yellow),
        ("lhr", "nrt", Kind::Yellow),
    ];
    let mesh = Script::new(&SEVEN).now(&bad).silent(&["syd"]).run().await;
    let v = mesh.problems().await;
    assert_eq!(
        ids(&v),
        [
            "pair:sgp>ams",
            "pair:sjc>nrt",
            "pair:lhr>nrt",
            "pair:ams>fra",
            "stale:syd"
        ],
        "{v:#}"
    );
    let severities: Vec<&str> = problems(&v)
        .iter()
        .map(|p| p["severity"].as_str().unwrap())
        .collect();
    assert_eq!(
        severities,
        ["unreachable", "red", "yellow", "yellow", "stale"]
    );
}

// ------------------------------------------------------------ timelines

/// A Problem's timeline as one letter per Window, oldest first: `h`ealthy,
/// `y`ellow, `r`ed, `u`nreachable, `s`tale, `-` for none.
fn timeline(p: &Value) -> String {
    p["timeline"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| match t.as_str() {
            Some("healthy") => 'h',
            Some("yellow") => 'y',
            Some("red") => 'r',
            Some("unreachable") => 'u',
            Some("stale") => 's',
            None => '-',
            Some(other) => panic!("tone {other}"),
        })
        .collect()
}

/// `n` copies of `c`.
fn rep(c: char, n: usize) -> String {
    c.to_string().repeat(n)
}

/// The letter of a Matrix cell (see [`timeline`]).
fn tone_of_cell(cell: &Value) -> Option<char> {
    match (cell["state"].as_str().unwrap(), cell["level"].as_str()) {
        ("healthy", _) => Some('h'),
        ("degraded", Some("yellow")) => Some('y'),
        ("degraded", Some("red")) => Some('r'),
        ("unreachable", _) => Some('u'),
        ("stale", _) => Some('s'),
        _ => None,
    }
}

fn rank(c: char) -> u8 {
    "-hsyru".find(c).unwrap() as u8
}

impl Mesh {
    /// What each Problem's timeline must be, worked out from the Matrix of
    /// each of the 60 Windows (`matrix_at`, through `/api/matrix`), and
    /// that it is what `/api/problems?{query}` says. Returns the Problems.
    async fn assert_timelines_equal_the_matrix(&self, query: &str) -> Value {
        let v = self.c.get_json(&format!("/api/problems?{query}")).await;
        let matrices: Vec<Value> = {
            let mut all = Vec::new();
            for k in -59..=0 {
                let w = self.w + 60 * k;
                all.push(
                    self.c
                        .get_json(&format!("/api/matrix?{query}&window={w}"))
                        .await,
                );
            }
            all
        };
        for p in problems(&v) {
            let expected: String = (0..60)
                .map(|i| {
                    let m = &matrices[i];
                    match p["kind"].as_str().unwrap() {
                        "stale" => {
                            // Stale when the Probe's cells to the others are Stale.
                            let probe = p["probe"].as_str().unwrap();
                            let other = m["probes"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .map(|x| x.as_str().unwrap())
                                .find(|x| *x != probe)
                                .unwrap();
                            if cell(m, probe, other)["state"] == "stale" {
                                's'
                            } else {
                                'h'
                            }
                        }
                        _ => p["pairs"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter_map(|c| {
                                tone_of_cell(cell(
                                    m,
                                    c["source"].as_str().unwrap(),
                                    c["destination"].as_str().unwrap(),
                                ))
                            })
                            .max_by_key(|c| rank(*c))
                            .unwrap_or('-'),
                    }
                })
                .collect();
            assert_eq!(
                timeline(p),
                expected,
                "{}: the timeline is not what the Matrix of each Window says",
                p["id"]
            );
        }
        v
    }
}

#[tokio::test]
async fn each_problems_timeline_and_duration_are_its_pairs_worst_state_in_each_of_the_last_60_windows()
 {
    // Windows k = -59..=0 (k = 0 is now), and a Baseline from a long quiet
    // history. Hand-worked, oldest first:
    //  - ams -> fra: yellow for k -12..=-8, healthy -7..=-5, red -4..=-3,
    //    yellow -2..=0.
    //  - sjc -> nrt: healthy but for now (red), and sjc delivers no Window
    //    for k -20..=-18, so those three are Stale.
    //  - nrt delivers no Window for k -9..=0: Stale for ten Windows.
    let kind = |s: &str, d: &str, k: i64| match (s, d) {
        ("ams", "fra") => match k {
            -12..=-8 | -2..=0 => Kind::Yellow,
            -4..=-3 => Kind::Red,
            _ => Kind::Ok,
        },
        ("sjc", "nrt") if k == 0 => Kind::Red,
        _ => Kind::Ok,
    };
    let absent = |s: &str, k: i64| match s {
        "sjc" => (-20..=-18).contains(&k),
        "nrt" => (-9..=0).contains(&k),
        _ => false,
    };
    let mesh = Script::new(&FIVE)
        .windows(60)
        .kind(kind)
        .absent(absent)
        .run()
        .await;
    let v = mesh
        .assert_timelines_equal_the_matrix("family=ipv4&protocol=tcp")
        .await;

    assert_eq!(v["window_start"], mesh.w);
    assert_eq!(v["timeline_start"], mesh.w - 59 * 60);
    assert_eq!(
        ids(&v),
        ["pair:sjc>nrt", "pair:ams>fra", "stale:nrt"],
        "{v:#}"
    );

    let fra = problem(&v, "pair:ams>fra");
    assert_eq!(timeline(fra), rep('h', 47) + "yyyyy" + "hhh" + "rr" + "yyy");
    // Yellow now, red and yellow for the five Windows before: 5 minutes.
    assert_eq!(fra["lasted_windows"], 5);
    assert_eq!(fra["lasted_at_least"], false);

    let nrt = problem(&v, "pair:sjc>nrt");
    assert_eq!(timeline(nrt), rep('h', 39) + "sss" + &rep('h', 17) + "r");
    assert_eq!(nrt["lasted_windows"], 1);

    let stale = problem(&v, "stale:nrt");
    assert_eq!(timeline(stale), rep('h', 50) + &rep('s', 10));
    assert_eq!(stale["lasted_windows"], 10);

    // The Windows the Problems are drawn from are the ones stored.
    let stored = mesh
        .c
        .sql(&format!(
            "SELECT count() AS n FROM windows FINAL WHERE source = 'ams' AND destination = 'fra'
               AND window_start >= toDateTime({}, 'UTC')",
            mesh.w - 59 * 60
        ))
        .await;
    assert_eq!(stored[0]["n"], 60);
}

#[tokio::test]
async fn a_problem_that_has_lasted_the_whole_timeline_says_at_least() {
    let mesh = Script::new(&FIVE)
        .windows(60)
        .kind(|s, d, _| {
            if (s, d) == ("ams", "fra") {
                Kind::Down
            } else {
                Kind::Ok
            }
        })
        .run()
        .await;
    let v = mesh.problems().await;
    let p = problem(&v, "pair:ams>fra");
    assert_eq!(timeline(p), rep('u', 60));
    assert_eq!(p["lasted_windows"], 60);
    assert_eq!(p["lasted_at_least"], true);
}

const DAY: i64 = 86_400;

#[tokio::test]
async fn the_baseline_slides_over_the_timeline_exactly_as_the_matrix_judges_each_window() {
    // ams -> fra, with a 7-day Baseline that changes under the timeline.
    // The timeline's Windows are w0 (k = -59) to w (k = 0). Hand-worked
    // history, in Pings:
    //  - 600 Pings at 20 ms in the 60 minutes that start 7 days before w0
    //    (10 in each): they leave the Baseline one minute at a time as
    //    the timeline goes on;
    //  - 500 Pings at 100 ms three days before w0;
    //  - in the timeline, 10 Pings at 60 ms per Window, but 100 ms in the
    //    current Window.
    // So the Baseline of the Window i places into the timeline (i = 0 is
    // w0) has 600 - 10 i Pings at 20 ms, 10 i at 60 ms, 500 at 100 ms:
    // 1,100 Pings, p50 is the 550th. It is 20 ms while 600 - 10 i >= 550
    // (i <= 5), and from i = 6 on it is 60 ms. 60 ms against 20 ms is red
    // (limit 20 + max(25%, 15 ms) = 35 ms) and against 60 ms Healthy; the
    // current Window's 100 ms is red against 60 ms (limit 75 ms). So:
    // red for the first six Windows, healthy up to the last, red.
    let w = recent_window_start();
    let w0 = w - 59 * 60;
    let c = TestController::start(&["ams", "fra", "sjc"], ManualClock::at(shown_from(w))).await;
    let quiet = |src: &str, start: i64| window(src, start, quiet_pairs(src));
    let mut ams: Vec<Window> = Vec::new();
    // The history that slides out: 60 minutes starting exactly 7 days
    // before w0 (w0 is not on an hour, so this cuts through hours).
    for j in 0..60 {
        ams.push(window(
            "ams",
            w0 - 7 * DAY + 60 * j,
            vec![
                answered("fra", &times(10, 20.0)),
                answered("sjc", &times(10, 20.0)),
            ],
        ));
    }
    ams.push(window(
        "ams",
        w0 - 3 * DAY,
        vec![
            answered("fra", &times(500, 100.0)),
            answered("sjc", &times(10, 20.0)),
        ],
    ));
    for k in -59..=0 {
        let ms = if k == 0 { 100.0 } else { 60.0 };
        ams.push(window(
            "ams",
            w + 60 * k,
            vec![
                answered("fra", &times(10, ms)),
                answered("sjc", &times(10, 20.0)),
            ],
        ));
    }
    c.transport.serve("ams", export_stream(&ams, "x"));
    for src in ["fra", "sjc"] {
        let mut windows = vec![quiet(src, w0 - 3 * DAY)];
        windows.extend((-59..=0).map(|k| quiet(src, w + 60 * k)));
        c.transport.serve(src, export_stream(&windows, "x"));
    }
    c.collect().await;
    let mesh = Mesh { c, w };

    let v = mesh
        .assert_timelines_equal_the_matrix("family=ipv4&protocol=tcp")
        .await;
    assert_eq!(ids(&v), ["pair:ams>fra"], "{v:#}");
    assert_eq!(
        timeline(problem(&v, "pair:ams>fra")),
        rep('r', 6) + &rep('h', 53) + "r"
    );
}

/// Healthy Pings from `src` to the others in the three-Probe mesh.
fn quiet_pairs(src: &str) -> Vec<PairWindow> {
    ["ams", "fra", "sjc"]
        .iter()
        .filter(|d| **d != src)
        .map(|d| answered(d, &times(10, 20.0)))
        .collect()
}

// ------------------------------------------------------------ Rebuilds

const HOUR: i64 = 3600;

/// A fleet of ams, fra and sjc that the Primary has pulled once: every
/// Pair of ams and fra has run at 20 ms for hours (18 old Windows of 60
/// Pings, from `old_until` back), so that they have a Baseline.
async fn fleet_with_history(old_until: i64) -> (Mesh, FakeAgents) {
    let mut cloud = StubCloud::new();
    for m in ["ams", "fra", "sjc"] {
        cloud = cloud
            .offer(m, vec![plan("vc2-1c-1gb", 500, 1024)])
            .existing(m, "vc2-1c-1gb");
    }
    let agents = FakeAgents::default();
    for k in 0..18 {
        let start = old_until - 600 * k;
        agents.finish(window(
            "ams",
            start,
            vec![
                answered("fra", &times(60, 20.0)),
                answered("sjc", &times(60, 20.0)),
            ],
        ));
        agents.finish(window(
            "fra",
            start,
            vec![answered("ams", &times(60, 20.0))],
        ));
        agents.finish(window(
            "sjc",
            start,
            vec![answered("ams", &times(60, 20.0))],
        ));
    }
    let metros = vec![
        metro("ams", "Amsterdam", "Europe"),
        metro("fra", "Frankfurt", "Europe"),
        metro("sjc", "Silicon Valley", "North America"),
    ];
    let clock = ManualClock::at(shown_from(old_until));
    let c = TestController::start_fleet(metros, clock, &agents, Arc::new(cloud), |c| {
        c.primary = true
    })
    .await;
    c.refresh().await;
    c.collect().await;
    c.reconcile().await;
    (Mesh { c, w: 0 }, agents)
}

impl Mesh {
    /// `pingmesh controller rebuild-probe --metro`, at the Clock's time.
    async fn rebuild(&self, metro: &str) {
        let role = self.c.controller.primary_role().expect("the Primary");
        self.c.controller.rebuild_probe(&role, metro).await.unwrap();
    }
}

/// Every Probe delivers a Window at `start`: ams -> fra with `fra_pings`,
/// the rest quiet at 20 ms.
fn minute(agents: &FakeAgents, start: i64, ams_to_fra: PairWindow) {
    agents.finish(window(
        "ams",
        start,
        vec![ams_to_fra, answered("sjc", &times(10, 20.0))],
    ));
    agents.finish(window(
        "fra",
        start,
        vec![answered("ams", &times(10, 20.0))],
    ));
    agents.finish(window(
        "sjc",
        start,
        vec![answered("ams", &times(10, 20.0))],
    ));
}

#[tokio::test]
async fn a_rebuild_inside_the_timeline_restarts_the_pairs_baseline_from_that_window_on() {
    // fra is rebuilt 30 minutes and 17 s before the current Window w, so
    // from the Window 30 minutes before w on (k = -30) its Pairs count as
    // rebuilt. ams -> fra runs at 60 ms throughout; its Baseline was
    // 20 ms. Hand-worked, oldest first:
    //  - k -59..=-31 (29 Windows): 60 ms against a 20 ms Baseline: red
    //    (limit 35 ms);
    //  - k -30..=-2 (29): rebuilt, no Baseline for 24 h, no loss: healthy;
    //  - k -1 and 0: 3 of 100 Pings lost: red by loss alone.
    let w = recent_window_start();
    let (mut mesh, agents) = fleet_with_history(w - HOUR - 60).await;
    mesh.w = w;
    mesh.c.clock.set(w - 30 * 60 - 17);
    mesh.rebuild("fra").await;
    for k in -59..=0 {
        let pings = match k {
            -1 | 0 => with_lost(answered("fra", &times(97, 60.0)), 3),
            _ => answered("fra", &times(10, 60.0)),
        };
        minute(&agents, w + 60 * k, pings);
    }
    mesh.c.clock.set(shown_from(w));
    mesh.c.collect().await;

    let v = mesh
        .assert_timelines_equal_the_matrix("family=ipv4&protocol=tcp")
        .await;
    assert_eq!(ids(&v), ["pair:ams>fra"], "{v:#}");
    assert_eq!(
        timeline(problem(&v, "pair:ams>fra")),
        rep('r', 29) + &rep('h', 29) + "rr"
    );
}

#[tokio::test]
async fn a_rebuild_older_than_a_day_limits_the_baseline_to_the_windows_since_it() {
    // fra was rebuilt three days ago. Since then ams -> fra has been 60 ms
    // (12 Windows of 10 Pings, one every two hours, and the timeline's):
    // that is its Baseline from 24 h after the Rebuild, although 18 old
    // Windows (1,080 Pings) at 20 ms are within 7 days. 60 ms is healthy
    // against it, and red against the 20 ms a Baseline that ignored the
    // Rebuild would give. The current Window's 100 ms is red against
    // 60 ms (limit 75 ms).
    let w = recent_window_start();
    let x = hour_of(w) - 3 * DAY + 17 * 60;
    let (mut mesh, agents) = fleet_with_history(x - 120).await;
    mesh.w = w;
    mesh.c.clock.set(x);
    mesh.rebuild("fra").await;
    for k in 0..12 {
        minute(
            &agents,
            x + 60 + 2 * HOUR * k,
            answered("fra", &times(10, 60.0)),
        );
    }
    for k in -59..=0 {
        let ms = if k == 0 { 100.0 } else { 60.0 };
        minute(&agents, w + 60 * k, answered("fra", &times(10, ms)));
    }
    mesh.c.clock.set(shown_from(w));
    mesh.c.collect().await;

    let v = mesh
        .assert_timelines_equal_the_matrix("family=ipv4&protocol=tcp")
        .await;
    assert_eq!(ids(&v), ["pair:ams>fra"], "{v:#}");
    assert_eq!(timeline(problem(&v, "pair:ams>fra")), rep('h', 59) + "r");
}

// ------------------------------------------------------------ Payload

#[tokio::test]
async fn payload_loss_is_summed_over_the_trailing_windows_in_the_timeline_as_in_the_matrix() {
    // Payload Pings: 6 per Window. ams -> fra loses 1 of 6 in Windows
    // k = -30..=-25 and in the last two, k = -1 and 0, and nothing else.
    // Loss is judged over the shown Window and the 9 before it (60 Pings):
    // one loss in 60 is 1.7% (yellow: over 0.5%, not over 2%), two or more
    // are 3.3% and up (red). Windows with a loss in their trailing 10, by
    // hand (L is how many of them have):
    //  - k = -30: L 1, yellow; k = -29..=-21: L 2 to 6, red;
    //  - the losses leave the span 10 Windows after they came: k = -20
    //    (L 5) down to k = -17 (L 2) are red, k = -16 (L 1) is yellow,
    //    k = -15 (L 0) healthy again, up to k = -2;
    //  - k = -1: L 1, yellow; k = 0: L 2, red.
    let w = recent_window_start();
    let c = TestController::start(&["ams", "fra", "sjc"], ManualClock::at(shown_from(w))).await;
    let payload = |dst: &str, lost: u32| {
        with_lost(answered(dst, &times(6 - lost as usize, 20.0)), lost)
            .with(Family::Ipv4, Protocol::Payload)
    };
    for src in ["ams", "fra", "sjc"] {
        let mut windows = Vec::new();
        for k in -59..=0 {
            let lost = u32::from(src == "ams" && ((-30..=-25).contains(&k) || k == -1 || k == 0));
            let pairs = ["ams", "fra", "sjc"]
                .iter()
                .filter(|d| **d != src)
                .map(|d| payload(d, if *d == "fra" { lost } else { 0 }))
                .collect();
            windows.push(window(src, w + 60 * k, pairs));
        }
        c.transport.serve(src, export_stream(&windows, "x"));
    }
    c.collect().await;
    let mesh = Mesh { c, w };
    let v = mesh
        .assert_timelines_equal_the_matrix("family=ipv4&protocol=payload")
        .await;
    assert_eq!(ids(&v), ["pair:ams>fra"], "{v:#}");
    assert_eq!(
        timeline(problem(&v, "pair:ams>fra")),
        rep('h', 29) + "y" + &rep('r', 13) + "y" + &rep('h', 14) + "yr"
    );
}

// ------------------------------------------------------------ the page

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

/// One of every kind of Problem, with timelines. Seven Probes.
async fn mixed_mesh() -> Mesh {
    //  - nrt: red from ams, fra, sjc and lhr (4 of its 12 Pairs): inbound.
    //  - lhr: steal 30%, yellow to ams: a Host-suspect Problem.
    //  - fra -> syd: yellow, one-way.
    //  - sjc <-> syd: red one way, down the other: one Pair Problem.
    //  - sgp: silent, Stale.
    let kind = |s: &str, d: &str, k: i64| match (s, d) {
        (_, "nrt") if ["ams", "fra", "sjc", "lhr"].contains(&s) && k >= -9 => Kind::Red,
        ("lhr", "ams") if k >= -3 => Kind::Yellow,
        ("fra", "syd") => Kind::Yellow,
        ("sjc", "syd") if k >= -1 => Kind::Red,
        ("syd", "sjc") if k == 0 => Kind::Down,
        _ => Kind::Ok,
    };
    Script::new(&SEVEN)
        .windows(60)
        .kind(kind)
        .silent(&["sgp"])
        .steal(|m, k| (m == "lhr" && k == 0).then_some(30.0))
        .run()
        .await
}

#[tokio::test]
async fn the_page_lists_the_same_problems_as_the_json_with_their_timelines_and_pairs() {
    let mesh = mixed_mesh().await;
    let json = mesh.problems().await;
    let (html, content_type) = mesh.c.get_text("/triage").await;
    assert!(content_type.starts_with("text/html"), "{content_type}");
    let page = Html::parse_document(&html);

    // The big count and the Pair counts by state.
    let count = page.select(&sel("#problem-count")).next().unwrap();
    assert_eq!(
        count.value().attr("data-count").unwrap(),
        json["count"].to_string()
    );
    assert!(
        text(count).starts_with(&format!("{} Problem", json["count"])),
        "{}",
        text(count)
    );
    for state in ["healthy", "yellow", "red", "unreachable", "stale"] {
        let li = page
            .select(&sel(&format!(r#"#pair-counts li[data-state="{state}"]"#)))
            .next()
            .unwrap_or_else(|| panic!("no count for {state}"));
        assert_eq!(
            li.value().attr("data-count").unwrap(),
            json["pair_counts"][state].to_string(),
            "{state}"
        );
        // The number and the word are both there, not only a colour.
        assert!(
            text(li).ends_with(&json["pair_counts"][state].to_string()),
            "{}",
            text(li)
        );
    }

    // The same Problems in the same order.
    let shown: Vec<_> = page.select(&sel("details.prob")).collect();
    let ids_html: Vec<&str> = shown
        .iter()
        .map(|d| d.value().attr("data-id").unwrap())
        .collect();
    assert_eq!(ids_html, ids(&json));
    assert_eq!(ids_html.len(), 5, "{ids_html:?}");
    for (d, p) in shown.iter().zip(problems(&json)) {
        let id = p["id"].as_str().unwrap();
        assert_eq!(
            d.value().attr("data-kind").unwrap(),
            p["kind"].as_str().unwrap(),
            "{id}"
        );
        assert_eq!(
            d.value().attr("data-severity").unwrap(),
            p["severity"].as_str().unwrap(),
            "{id}"
        );
        assert_eq!(
            d.value().attr("data-pairs").unwrap(),
            p["pairs"].as_array().unwrap().len().to_string(),
            "{id}"
        );
        assert_eq!(
            d.value().attr("data-lasted").unwrap(),
            p["lasted_windows"].to_string(),
            "{id}"
        );
        // The timeline, Window by Window, in tones and in words.
        let tones: Vec<String> = d
            .select(&sel("ol.strip li"))
            .map(|li| li.value().attr("data-tone").unwrap().to_string())
            .collect();
        let expected: Vec<String> = p["timeline"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t.as_str().unwrap_or("none").to_string())
            .collect();
        assert_eq!(tones, expected, "{id}");
        assert_eq!(tones.len(), 60);
        for li in d.select(&sel("ol.strip li")) {
            assert!(li.value().attr("title").unwrap().contains("UTC: "), "{id}");
        }
        // Its Pairs, with a link to each Pair page.
        let rows: Vec<(String, String, String)> = d
            .select(&sel("table.pairs tbody tr"))
            .map(|tr| {
                (
                    tr.value().attr("data-src").unwrap().into(),
                    tr.value().attr("data-dst").unwrap().into(),
                    tr.value().attr("data-state").unwrap().into(),
                )
            })
            .collect();
        let expected: Vec<(String, String, String)> = p["pairs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["source"].as_str().unwrap().into(),
                    c["destination"].as_str().unwrap().into(),
                    c["state"].as_str().unwrap().into(),
                )
            })
            .collect();
        assert_eq!(rows, expected, "{id}");
        for tr in d.select(&sel("table.pairs tbody tr")) {
            let href = tr
                .select(&sel("a"))
                .next()
                .unwrap()
                .value()
                .attr("href")
                .unwrap();
            assert_eq!(
                href,
                format!(
                    "/pair?src={}&dst={}&family=ipv4&protocol=tcp",
                    tr.value().attr("data-src").unwrap(),
                    tr.value().attr("data-dst").unwrap()
                )
            );
        }
    }

    // The words of each kind.
    let words = |id: &str| {
        text(
            page.select(&sel("details.prob"))
                .find(|d| d.value().attr("data-id") == Some(id))
                .unwrap()
                .select(&sel("summary"))
                .next()
                .unwrap(),
        )
    };
    let nrt = words("probe:nrt");
    assert!(nrt.contains("inbound only"), "{nrt}");
    assert!(nrt.contains("0 of 6 outbound and 4 of 6 inbound"), "{nrt}");
    assert!(nrt.contains("for 10 min"), "{nrt}");
    assert!(nrt.contains("Red"), "{nrt}");
    let host = words("host_suspect:lhr");
    assert!(host.contains("Host-suspect"), "{host}");
    assert!(host.contains("may be the Probe's host"), "{host}");
    assert!(host.contains("30.0%"), "{host}");
    let one_way = words("pair:fra>syd");
    assert!(one_way.contains("fra \u{2192} syd"), "{one_way}");
    assert!(one_way.contains("one-way"), "{one_way}");
    assert!(one_way.contains("Latency drift"), "{one_way}");
    let both = words("pair:sjc>syd");
    assert!(both.contains("sjc \u{2194} syd"), "{both}");
    assert!(both.contains("both directions"), "{both}");
    assert!(both.contains("Unreachable"), "{both}");
    let stale = words("stale:sgp");
    assert!(stale.contains("sgp is Stale"), "{stale}");
    assert!(stale.contains("row"), "{stale}");
    assert!(stale.contains("not evidence of a network fault"), "{stale}");

    // The thumbnail has a cell per bad or Stale Pair, with its tone, that
    // links to the Pair page, and one per Healthy Pair.
    let thumb = &json["thumbnail"];
    let probes: Vec<&str> = thumb["probes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect();
    for (i, row) in thumb["rows"].as_array().unwrap().iter().enumerate() {
        for (j, tone) in row.as_array().unwrap().iter().enumerate() {
            let cell = page
                .select(&sel(&format!(
                    r#"#thumbnail [data-src="{}"][data-dst="{}"]"#,
                    probes[i], probes[j]
                )))
                .next();
            match tone.as_str() {
                None => assert!(cell.is_none(), "{} -> {}", probes[i], probes[j]),
                Some(t) => {
                    let cell =
                        cell.unwrap_or_else(|| panic!("no cell {} -> {}", probes[i], probes[j]));
                    assert_eq!(cell.value().attr("data-tone").unwrap(), t);
                    assert_eq!(cell.value().name(), if t == "healthy" { "i" } else { "a" });
                }
            }
        }
    }

    // No script, nothing from outside, and the view switch has Triage.
    assert!(!html.contains("<script"), "no script");
    assert!(
        !html.contains("http://") && !html.contains("https://"),
        "no external request"
    );
    let current = page
        .select(&sel(r#"nav[aria-label="View"] a[aria-current="page"]"#))
        .next()
        .unwrap();
    assert_eq!(text(current), "Triage");
    // A live page refreshes each Window.
    assert!(html.contains(r#"http-equiv="refresh""#));
}

#[tokio::test]
async fn the_view_switch_links_every_view_and_triage_keeps_the_mesh_protocol_and_window() {
    let mesh = Script::new(&FIVE).windows(2).run().await;
    let past = mesh.w - 60;
    let (html, _) = mesh
        .c
        .get_text(&format!("/triage?family=ipv6&protocol=icmp&window={past}"))
        .await;
    let page = Html::parse_document(&html);
    let links: Vec<(String, String)> = page
        .select(&sel(r#"nav[aria-label="View"] a"#))
        .map(|a| (text(a), a.value().attr("href").unwrap().to_string()))
        .collect();
    let q = format!("family=ipv6&protocol=icmp&window={past}");
    assert_eq!(
        links,
        [
            ("Matrix".to_string(), format!("/?{q}")),
            ("Map".to_string(), format!("/map?{q}")),
            ("Triage".to_string(), format!("/triage?{q}")),
            ("Probes".to_string(), "/probes".to_string()),
        ]
    );
    // The Mesh and protocol switches keep the Window; a past page does not refresh.
    let mesh_links: Vec<String> = page
        .select(&sel(
            r#"nav[aria-label="Mesh"] a, nav[aria-label="Protocol"] a"#,
        ))
        .map(|a| a.value().attr("href").unwrap().to_string())
        .collect();
    assert!(
        mesh_links
            .iter()
            .all(|l| l.starts_with("/triage?") && l.ends_with(&format!("&window={past}"))),
        "{mesh_links:?}"
    );
    assert!(!html.contains(r#"http-equiv="refresh""#));
    // The Matrix page links to Triage too.
    let (matrix, _) = mesh.c.get_text("/").await;
    assert!(
        matrix.contains(r#"href="/triage?family=ipv4&amp;protocol=tcp""#),
        "{matrix}"
    );
    // A bad Window is refused as on the Matrix.
    assert_eq!(mesh.c.get_status("/triage?window=7").await.0, 400);
    assert_eq!(mesh.c.get_status("/api/problems?window=7").await.0, 400);
}

#[tokio::test]
async fn with_nothing_wrong_the_page_says_so() {
    let mesh = Script::new(&FIVE).run().await;
    let json = mesh.problems().await;
    assert_eq!(json["count"], 0);
    assert_eq!(json["problems"], serde_json::json!([]));
    let (html, _) = mesh.c.get_text("/triage").await;
    let page = Html::parse_document(&html);
    assert!(page.select(&sel("details.prob")).next().is_none());
    assert!(
        text(page.select(&sel("#no-problems")).next().unwrap()).contains("every Pair is Healthy")
    );
    assert_eq!(
        page.select(&sel("#problem-count"))
            .next()
            .unwrap()
            .value()
            .attr("data-count"),
        Some("0")
    );
}

// ------------------------------------------------------------ cost

impl Mesh {
    /// How many SELECTs on the Pair Windows (`windows`, `windows_hourly`)
    /// ClickHouse ran for `GET path`, from its own query log.
    async fn window_selects_for(&self, path: &str) -> usize {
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
        self.c.get_json(path).await;
        run("SYSTEM FLUSH LOGS".into()).await;
        let n = run(format!(
            "SELECT count() FROM system.query_log
             WHERE type = 'QueryFinish' AND query_kind = 'Select'
               AND has(databases, '{}')
               AND event_time_microseconds > toDateTime64('{before}', 6)
               AND arrayExists(t -> endsWith(t, '.windows') OR endsWith(t, '.windows_hourly'), tables)",
            ch.database
        ))
        .await;
        n.trim().parse().unwrap()
    }
}

#[tokio::test]
async fn the_sixty_window_timelines_cost_a_few_queries_not_sixty_matrices() {
    // Several Problems, each with a 60-Window timeline.
    let mesh = mixed_mesh().await;
    let matrix = mesh.window_selects_for("/api/matrix").await;
    assert!(matrix >= 2, "the counter sees a Matrix's reads: {matrix}");
    let problems = mesh.window_selects_for("/api/problems").await;
    // The Matrix of the shown Window (what `matrix_at` reads), plus one
    // read of the Pairs' rows for the span and two Baseline merges' worth.
    // Sixty Matrices would be 60 times `matrix`.
    assert!(
        problems <= matrix + 2,
        "Problems read the Pair Windows {problems} times; one Matrix reads them {matrix} times"
    );
}
