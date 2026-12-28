//! The Episodes model: what the Triage view's **24h range** lists, and what
//! `GET /api/episodes` returns.
//!
//! `GET /api/episodes?family=ipv4&protocol=tcp` (`family`, `protocol`,
//! `window` and `at` as for the Matrix, see [`crate::navigation`]; the
//! range is the [`RANGE_WINDOWS`] Windows ending with the one shown):
//!
//! ```json
//! {
//!   "family": "ipv4", "protocol": "tcp", "range": "24h",
//!   "window_start": 1766102400, "range_start": 1766016060, "windows": 1440,
//!   "slot_windows": 15,
//!   "count": 5, "listed": 5, "more": 0,
//!   "pairs": 6, "pairs_read": 2,
//!   "ongoing_probes_total": 0, "ongoing_probes_more": [],
//!   "ongoing_probes": [],
//!   "episodes": [
//!     { "id": "probe:sjc@1766096400", "kind": "probe",
//!       "probe": "sjc", "source": null, "destination": null,
//!       "flow": "outbound", "pairs": 4,
//!       "severity": "unreachable", "score": 100,
//!       "start": 1766096400, "end": 1766096940, "ongoing": false,
//!       "windows": 10, "duration_secs": 600,
//!       "window_counts": { "unreachable": 10, "red": 0, "yellow": 0,
//!                          "stale": 0, "quiet": 0 },
//!       "worst": 1766096400,
//!       "strip": [ { "state": "healthy", "claimed": 0 }, ..., { "state": "unreachable", "claimed": 10 }, ... ],
//!       "members": [ { "source": "sjc", "destination": "ams", "state": "unreachable", "p50_ms": null, ... }, ... ] }
//!   ]
//! }
//! ```
//!
//! Each Episode also carries what the page draws and lists (ticket 04):
//!
//! - `strip`: the whole range in [`SLOTS`] slots of [`SLOT_WINDOWS`]
//!   Windows (96 of 15), oldest first; slot `i` starts at
//!   `range_start + i * slot_windows * 60`. A [`Slot`] has the worst
//!   [`SlotState`] among its Windows (worst wins, so one bad Window inside a
//!   quiet slot is not lost) and `claimed`, how many of its Windows the
//!   Episode holds, so a slot bad throughout (15) is told from one that came
//!   and went (a few). A slot nothing was measured in is `unmeasured`, not
//!   `healthy`; a Pair of the Episode bad in a Window another Episode
//!   counted is `elsewhere`, neither Healthy nor this Episode's.
//! - `worst`: the Window it was worst in: the first Window with the worst
//!   state it reached, and among those the most Pairs. The Pair page is
//!   opened there, so it opens on the trouble and not at the start (or now).
//! - `members`: the Pairs it covers, worst first, with the figures the Now
//!   range gives a Problem's Pairs ([`ProblemPair`]), as of `worst`. Empty
//!   for a Stale Probe Episode, as the Now range lists no Pairs for one.
//!
//! The top `triage.episode_limit` Episodes are in `episodes`. Hidden ongoing
//! Probe and Host-suspect Episodes (ongoing Episodes beyond that cutoff,
//! disjoint from `episodes` and excluding ended Probe, ongoing Pair and
//! ongoing Stale Episodes) are additionally disclosed:
//!
//! - `ongoing_probes`: up to [`ONGOING_LIMIT`] of them, worst first, as full
//!   [`Episode`] records (strip and members included);
//! - `ongoing_probes_total`: how many hidden ongoing Probe/Host-suspect
//!   Episodes there are, equal to `ongoing_probes.len() +
//!   ongoing_probes_more.len()`;
//! - `ongoing_probes_more`: the compact [`OngoingSummary`] of every hidden
//!   ongoing Probe/Host-suspect Episode beyond those [`ONGOING_LIMIT`]
//!   full cards, worst first, bounded by the Mesh's Probe count. Summaries
//!   have no strip or members and are not hydrated.
//!
//! All three are additive; the existing `episodes`/`count`/`listed`/`more`
//! fields are unchanged.
//!
//! An **Episode** is a maximal run of consecutive Windows in which one
//! subject was continuously not Healthy. Its subject is a **Pair** or a
//! **Probe**, and the bad Pairs of a Window are shared out between them the
//! way the Now range shares them out between Problems
//! ([`crate::problems`]), **Window by Window**:
//!
//! 1. **Probe** (`kind` `probe`): a Probe 30% or more of whose Pairs are
//!    bad in that Window ([`crate::problems::SICK_PERCENT`], the Map's sick
//!    rule) claims them, in both directions. So a Metro bad to everything
//!    for ten minutes is one Episode, not sixty. `flow` says whether the
//!    Pairs it claimed over the Episode are `inbound` only, `outbound` only
//!    or `both`, and `pairs` how many distinct Pairs it claimed. The
//!    sickest Probe claims first, as in the Now range.
//! 2. **Host-suspect** (`host_suspect`): a Probe whose CPU steal that
//!    Window was over `thresholds.host_suspect_steal_pct` claims its
//!    remaining bad outbound Pairs.
//! 3. **Pair** (`pair`): every bad Pair no Probe claimed is its own
//!    subject, with `source` and `destination`.
//! 4. **Stale** (`stale`): a Probe whose row this Controller has no Window
//!    for is its own subject, with `pairs` the outbound Pairs that are
//!    therefore unknown.
//!
//! A Pair belongs to each subject **for the Windows it belongs to**, so a
//! Pair bad on its own at 02:00 and part of a Metro-wide event at 14:00 is
//! in a Pair Episode and in a Probe Episode, and is counted twice in
//! neither: a Window scores once, for whichever subject claimed the Pair in
//! it.
//!
//! - A Window counts as **bad** for a Pair when its state is Unreachable,
//!   red or yellow: the Now range's *bad* Pair. Healthy, Stale and a Window
//!   nothing was measured in are **quiet**. A Stale Window is this
//!   Controller's own gap, not evidence of a fault, so it stays quiet
//!   inside a Pair (or Probe) Episode, exactly as the Now range does not
//!   count a Stale Pair as bad; the weight for it belongs to the Stale
//!   **Probe** Episode. A Stale Probe's Pairs are not counted as bad for
//!   those Windows.
//! - A Probe's row is **unknown** in a Window from the first Window of the
//!   range it delivered onwards (or from the range's start, when it
//!   delivered a Window in the [`KNOWN_LOOKBACK_SECS`] before it). Before
//!   that there is nothing to be unknown about: this Controller's history
//!   of the Probe had not begun, and counting those Windows would give
//!   every Probe a day-long Stale Episode outscoring every real fault on
//!   the day the Controller is installed.
//! - A run broken by fewer than `triage.episode_gap_windows` quiet Windows
//!   (default 5) is one Episode, not two, so a flapping subject reads as
//!   one issue. Those Windows belong to the Episode and score nothing.
//! - An Episode is **ongoing** when its last Window is the range's last
//!   Window (`end` is `null`), and **ended** otherwise, `end` being the
//!   Window it ended in. `windows` counts its Windows, first to last, and
//!   `duration_secs` is that in seconds.
//! - **Score:** each Window scores its state's weight from `[triage]`
//!   (Unreachable 10, red 4, yellow 1, a Stale Probe Episode's Window 2 by
//!   default); the Episode's score is the sum, so severity integrated over
//!   time decides the order. `severity` is the worst state in it.
//! - **Order:** score, highest first; ties break by the later start, so the
//!   fresher of two equal Episodes is first (then by id, so the order is
//!   total). At most `triage.episode_limit` are listed (`listed`), with the
//!   rest counted in `more`; `count` is all of them.
//!
//! The states come from `windows` / `windows_hourly` judged by
//! [`crate::matrix::MatrixCell::of_pair`], through
//! [`Controller::span_states`] — the same function the Now range's
//! 60-Window strip uses, so a Window the Matrix calls Degraded is Degraded
//! here too. Never from `transitions`, which only the Primary writes
//! (ADR-0003).
//!
//! The day is read in **two passes**, because judging every Pair of the
//! Mesh over all [`RANGE_WINDOWS`] Windows is work proportional to Pairs ×
//! Windows:
//!
//! 1. [`Controller::pairs_that_could_be_bad`] finds every Pair that could
//!    have been bad anywhere in the range, and the clock hours in which
//!    each could have been bad (see [`crate::narrowing`]). It is
//!    deliberately a superset: it never drops a Pair or an hour the Matrix
//!    would call bad.
//! 2. [`Controller::span_states_narrowed`] reads minute rows only for
//!    those hours (and for loss lookback/Baseline boundaries), synthesizing
//!    the guaranteed-quiet rest from receipts and measured-Window
//!    bitmasks; the Episodes are built from its cells, unchanged. The 30%
//!    rule is safe under the narrowing: the Pairs of the Mesh (the
//!    denominator) come from the shown Window's Matrix, and a Pair the
//!    first pass dropped cannot be bad, so it cannot be missing from the
//!    numerator either. Stale Episodes come from the delivery receipts,
//!    which are read for every Probe whatever the narrowing did.
//!
//! `pairs` is the Mesh's Pairs and `pairs_read` the ones the second pass
//! judged, so a reader can see what the first pass saved.
//! [`DayRead::EveryPair`] (`?read=every-pair`) skips the first pass and
//! judges every Pair: the slow answer the narrowed one is tested against
//! (`tests/triage_narrowing.rs`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;

use pingmesh_export::{Family, Protocol, WINDOW_SECS};
use serde::{Deserialize, Serialize};

use crate::Controller;
use crate::config::TriageConfig;
use crate::history::hour_of;
use crate::map::Tone;
use crate::matrix::MatrixCell;
use crate::narrowing::{CandidateHours, DayCandidates};
use crate::problems::{Flow, ProblemPair, SICK_PERCENT, problem_pair, sort_pairs};
use crate::timeline::PairId;

/// How many Windows the day range covers: 24 hours of one-minute Windows.
pub const RANGE_WINDOWS: usize = 24 * 60;

/// How many Windows one slot of an Episode's day strip covers: a quarter of
/// an hour, so the day is [`SLOTS`] marks (96) rather than 1,440.
pub const SLOT_WINDOWS: usize = 15;

/// How many slots the day strip has.
pub const SLOTS: usize = RANGE_WINDOWS / SLOT_WINDOWS;

/// How many hidden ongoing Probe/Host-suspect Episodes get full cards in
/// `ongoing_probes`; any further ones are compact `ongoing_probes_more`
/// summaries, bounded by the Mesh's Probe count.
pub const ONGOING_LIMIT: usize = 10;

/// How far before the range a Probe's delivery is looked for, to tell a gap
/// in its Windows (a Stale Episode) from a history that had not begun yet
/// (no Episode at all).
const KNOWN_LOOKBACK_SECS: i64 = 86_400;

/// Which range the Triage view shows.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Range {
    /// What is wrong in the shown Window: the Problems model.
    #[default]
    Now,
    /// The day ending with the shown Window: the Episodes model.
    #[serde(rename = "24h")]
    Day,
}

impl Range {
    /// The `range` query value, or why it is refused.
    pub(crate) fn parse(value: Option<&str>) -> Result<Range, String> {
        match value.map(str::trim) {
            None | Some("") | Some("now") => Ok(Range::Now),
            Some("24h") => Ok(Range::Day),
            Some(other) => Err(format!("range must be now or 24h, not {other:?}")),
        }
    }
}

/// How the day's states are read.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum DayRead {
    /// The two-pass read: narrow, then judge what survives.
    #[default]
    Narrowed,
    /// Judge every Pair of the Mesh over the whole range. The slow answer
    /// the narrowed one is compared against; `?read=every-pair`.
    EveryPair,
}

impl DayRead {
    /// The `read` query value, or why it is refused.
    pub(crate) fn parse(value: Option<&str>) -> Result<DayRead, String> {
        match value.map(str::trim) {
            None | Some("") | Some("narrowed") => Ok(DayRead::Narrowed),
            Some("every-pair") => Ok(DayRead::EveryPair),
            Some(other) => Err(format!(
                "read must be narrowed or every-pair, not {other:?}"
            )),
        }
    }
}

/// How recently a viewer must have asked for a Mesh/protocol's 24h view for
/// the collector to keep warming it, in seconds by the Controller's Clock.
pub(crate) const DAY_WARM_RECENCY_SECS: i64 = 10 * 60;

/// The Mesh/protocol combinations a viewer has asked for recently, so the
/// collector can warm the current Window's day view in the background. The
/// day-range results themselves live in the Controller's shared read cache
/// (with the other read models), bounded and coalesced like them, but with
/// the day cache's lifetime: valid until a Window in its range or a
/// structural change.
///
/// Only an interactive viewer request marks a combination: the background
/// warmer must not renew its own reason to run. A combination is warmed only
/// while its last viewer request is no older than
/// [`DAY_WARM_RECENCY_SECS`].
#[derive(Default, Clone, Copy)]
struct WarmCombo {
    /// When a viewer last asked for this combination's 24h view.
    last_viewed_at: i64,
    /// When the background warmer last computed it, if ever.
    last_warmed_at: Option<i64>,
}

#[derive(Default)]
pub(crate) struct DayCache {
    warm: Mutex<HashMap<(Family, Protocol), WarmCombo>>,
}

impl DayCache {
    /// Record that a viewer asked for this combination's 24h view at `now`.
    pub(crate) fn mark_warm(&self, family: Family, protocol: Protocol, now: i64) {
        self.warm
            .lock()
            .unwrap()
            .entry((family, protocol))
            .and_modify(|combo| combo.last_viewed_at = now)
            .or_insert(WarmCombo {
                last_viewed_at: now,
                last_warmed_at: None,
            });
    }

    /// Record that the background warmer finished (or gave up on) this
    /// combination at `now`. Used only for fairness: the least recently
    /// warmed recent combination is picked first, so one frequently viewed
    /// combination cannot starve the others.
    pub(crate) fn mark_warmed(&self, family: Family, protocol: Protocol, now: i64) {
        if let Some(combo) = self.warm.lock().unwrap().get_mut(&(family, protocol)) {
            combo.last_warmed_at = Some(now);
        }
    }

    /// The combinations a viewer asked for within `within_secs` before
    /// `now`, in the order the background warmer should try them: least
    /// recently warmed first, most recently viewed first on a tie, then by
    /// Mesh/protocol for determinism. Older entries are dropped: a
    /// combination nobody has viewed recently is no longer worth background
    /// warming.
    pub(crate) fn warm_combos(&self, now: i64, within_secs: i64) -> Vec<(Family, Protocol)> {
        let mut warm = self.warm.lock().unwrap();
        warm.retain(|_, combo| now.saturating_sub(combo.last_viewed_at) <= within_secs);
        let mut combos: Vec<((Family, Protocol), WarmCombo)> =
            warm.iter().map(|(key, combo)| (*key, *combo)).collect();
        combos.sort_by_key(|((family, protocol), combo)| {
            (
                combo.last_warmed_at,
                std::cmp::Reverse(combo.last_viewed_at),
                format!("{family:?}"),
                protocol.as_str(),
            )
        });
        combos.into_iter().map(|(key, _)| key).collect()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Episodes {
    pub family: Family,
    pub protocol: Protocol,
    /// Always `24h`: this model is the day range.
    pub range: Range,
    /// Start of the last Window of the range, Unix seconds.
    pub window_start: i64,
    /// Start of its first Window.
    pub range_start: i64,
    /// How many Windows the range holds.
    pub windows: u32,
    /// How many Windows each slot of an Episode's `strip` covers; slot `i`
    /// starts at `range_start + i * slot_windows * 60`.
    #[serde(default)]
    pub slot_windows: u32,
    /// How many Episodes the range holds.
    pub count: usize,
    /// How many of them are in `episodes`.
    pub listed: usize,
    /// The rest: `count - listed`.
    pub more: usize,
    /// The Pairs of the Mesh in the shown Window.
    pub pairs: usize,
    /// How many of them were judged over the range: all of them for
    /// [`DayRead::EveryPair`], the ones the narrowing let through
    /// otherwise.
    pub pairs_read: usize,
    /// Worst first.
    pub episodes: Vec<Episode>,
    /// Hidden ongoing Probe/Host-suspect Episodes beyond the top list, up to
    /// [`ONGOING_LIMIT`], worst first, disjoint from `episodes`.
    #[serde(default)]
    pub ongoing_probes: Vec<Episode>,
    /// `ongoing_probes.len() + ongoing_probes_more.len()`.
    #[serde(default)]
    pub ongoing_probes_total: usize,
    /// Compact summaries of hidden ongoing Probe/Host-suspect Episodes beyond
    /// the [`ONGOING_LIMIT`] full cards, worst first, not hydrated.
    #[serde(default)]
    pub ongoing_probes_more: Vec<OngoingSummary>,
}

/// Compact, non-hydrated disclosure of a hidden ongoing Probe or
/// Host-suspect Episode beyond the full-card limit.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct OngoingSummary {
    pub id: String,
    pub kind: EpisodeKind,
    pub probe: Option<String>,
    pub start: i64,
    pub end: Option<i64>,
    pub ongoing: bool,
    pub severity: Tone,
    pub score: u32,
    pub windows: u32,
    pub pairs: u32,
    pub worst: i64,
}

impl OngoingSummary {
    fn of(e: &Episode) -> Self {
        Self {
            id: e.id.clone(),
            kind: e.kind,
            probe: e.probe.clone(),
            start: e.start,
            end: e.end,
            ongoing: e.ongoing,
            severity: e.severity,
            score: e.score,
            windows: e.windows,
            pairs: e.pairs,
            worst: e.worst,
        }
    }
}

/// Whether an Episode is a hidden ongoing Probe/Host-suspect extra: ongoing
/// and of kind Probe or HostSuspect (an ended Probe, ongoing Pair or ongoing
/// Stale Episode is never selected).
fn is_hidden_ongoing(e: &Episode) -> bool {
    e.ongoing && matches!(e.kind, EpisodeKind::Probe | EpisodeKind::HostSuspect)
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EpisodeKind {
    /// A Probe 30% or more of whose Pairs were bad.
    Probe,
    /// A Host-suspect Probe's remaining bad outbound Pairs.
    HostSuspect,
    /// A bad Pair no Probe claimed.
    Pair,
    /// A Probe whose row this Controller has no Window for.
    Stale,
}

/// How many Windows of the Episode were in each state. `stale` counts the
/// Windows of a Stale Probe Episode; `quiet` the Windows inside an Episode
/// in which its subject was not bad at all (Healthy, Stale, or nothing
/// measured), which score nothing.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct WindowCounts {
    pub unreachable: u32,
    pub red: u32,
    pub yellow: u32,
    #[serde(default)]
    pub stale: u32,
    pub quiet: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Episode {
    /// `pair:ams>fra@<start>`, `probe:ams@<start>`,
    /// `host_suspect:ams@<start>` or `stale:ams@<start>`: a subject can
    /// have several Episodes in one day.
    pub id: String,
    pub kind: EpisodeKind,
    /// Pair Episodes only.
    pub source: Option<String>,
    /// Pair Episodes only.
    pub destination: Option<String>,
    /// Probe, Host-suspect and Stale Episodes only.
    pub probe: Option<String>,
    /// Probe Episodes only: which way its Pairs went, over the Episode.
    pub flow: Option<Flow>,
    /// How many distinct Pairs the Episode covers: the Pairs it claimed
    /// over its Windows, or for a Stale Episode the Probe's outbound Pairs,
    /// which are the ones its row leaves unknown.
    pub pairs: u32,
    /// The worst state in it, which may be long over: see `current`.
    pub severity: Tone,
    /// Its state in the range's last Window, as the Matrix shows it then;
    /// `null` once it has ended.
    #[serde(default)]
    pub current: Option<Tone>,
    /// The sum of its Windows' weights.
    pub score: u32,
    /// Start of its first Window.
    pub start: i64,
    /// Start of the Window it ended in; `null` while it is ongoing.
    pub end: Option<i64>,
    /// Its last Window is the range's last Window.
    pub ongoing: bool,
    /// Its Windows, first to last, the quiet ones inside it included.
    pub windows: u32,
    pub duration_secs: i64,
    pub window_counts: WindowCounts,
    /// Start of the Window the Episode was worst in: the first Window with
    /// the worst state it reached and, among those, the most Pairs. The
    /// Pair page is opened here, so it opens on the trouble.
    #[serde(default)]
    pub worst: i64,
    /// The whole day in [`SLOTS`] slots, oldest first (see [`Slot`]).
    #[serde(default)]
    pub strip: Vec<Slot>,
    /// The Pairs the Episode covers, worst first, with the figures the Now
    /// range gives a Problem's Pairs, as of the `worst` Window. Empty for a
    /// Stale Probe Episode, whose Pairs are unknown rather than bad.
    #[serde(default)]
    pub members: Vec<ProblemPair>,
}

/// What a slot of an Episode's strip shows: the worst of its Windows.
/// Declared from least to most severe, which is the order `max` takes.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SlotState {
    /// Nothing was measured: the source delivered, but held no Window for
    /// the Pair (or, for a Stale Probe Episode, had not delivered yet).
    /// Not the same as Healthy.
    Unmeasured,
    /// Measured, and nothing wrong for this Episode.
    Healthy,
    /// The source delivered nothing: a Controller-side gap.
    Stale,
    /// A Pair of the Episode was bad, but a different Episode counted it:
    /// a Probe-wide event, or another run of the same subject.
    Elsewhere,
    Yellow,
    Red,
    Unreachable,
}

/// One slot of the day strip.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    /// The worst state in the slot. When the Episode holds any Window of
    /// the slot this is the worst of those; otherwise the worst of the rest.
    pub state: SlotState,
    /// How many Windows of the slot belong to the Episode (bad for it, or
    /// for a Stale Probe Episode, Stale). All of [`SLOT_WINDOWS`] means the
    /// Episode held the whole slot; fewer means it came and went inside it.
    pub claimed: u32,
}

/// A Window of a Pair, as an Episode reads it: the Now range's *bad*.
fn bad(tone: Option<Tone>) -> bool {
    tone.is_some_and(Tone::is_bad)
}

fn weight(tone: Tone, c: &TriageConfig) -> u32 {
    match tone {
        Tone::Unreachable => c.unreachable_weight,
        Tone::Red => c.red_weight,
        Tone::Yellow => c.yellow_weight,
        Tone::Stale => c.stale_weight,
        Tone::Healthy => 0,
    }
}

fn rank(t: Tone) -> u8 {
    match t {
        Tone::Unreachable => 0,
        Tone::Red => 1,
        Tone::Yellow => 2,
        Tone::Stale => 3,
        Tone::Healthy => 4,
    }
}

/// What one subject claimed in one Window.
#[derive(Clone, Debug)]
struct Claim {
    /// The worst state among the Pairs it claimed; `Stale` for a Stale
    /// Probe, whose Pairs are unknown rather than bad.
    tone: Tone,
    /// The Pairs it claimed, as indices into the Mesh's Pairs.
    pairs: Vec<u32>,
    outbound: bool,
    inbound: bool,
}

/// Who a run of Windows is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Subject {
    /// A Probe, by its index in the Matrix's Probes.
    Probe(usize),
    HostSuspect(usize),
    /// A Pair, by its index in the Mesh's Pairs.
    Pair(usize),
    Stale(usize),
}

impl Subject {
    fn kind(self) -> EpisodeKind {
        match self {
            Subject::Probe(_) => EpisodeKind::Probe,
            Subject::HostSuspect(_) => EpisodeKind::HostSuspect,
            Subject::Pair(_) => EpisodeKind::Pair,
            Subject::Stale(_) => EpisodeKind::Stale,
        }
    }
}

/// The Mesh over the range: its Probes and Pairs, the states of the Pairs
/// that were judged, and what each Probe delivered.
struct Day<'a> {
    probes: &'a [String],
    /// The Mesh's Pairs as (source, destination) indices into `probes`, in
    /// Matrix order.
    pairs: &'a [(usize, usize)],
    /// Per Pair, its state in each Window; empty for a Pair the narrowing
    /// dropped, which cannot have been bad.
    tones: &'a [Vec<Option<Tone>>],
    /// Per Probe, whether it was Host-suspect in each Window.
    suspect: &'a [Vec<bool>],
    /// Per Probe, whether this Controller has its Window.
    fresh: &'a [Vec<bool>],
    /// Per Probe, the first Window of the range its row could be *unknown*
    /// in; `None` when this Controller has no history of it in the range.
    known_from: &'a [Option<usize>],
    windows: usize,
}

#[cfg(test)]
static CLAIM_PAIR_VISITS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static CLAIM_ADJ_VISITS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

impl Day<'_> {
    fn tone_of(&self, pair: usize, k: usize) -> Option<Tone> {
        self.tones[pair].get(k).copied().flatten()
    }

    /// What a Window the Episode holds nothing of looks like in its strip.
    /// `series` is the subject's own claims, so a Window it claimed in
    /// another run is told from one a different subject claimed; neither is
    /// Healthy. `members` are the Pairs of the Episode: they were all bad
    /// at some point, so every one was judged, narrowed or not, and the
    /// strip is the same either way.
    fn unheld_state(
        &self,
        subject: Subject,
        series: &BTreeMap<usize, Claim>,
        members: &[u32],
        k: usize,
    ) -> SlotState {
        if series.contains_key(&k) {
            return SlotState::Elsewhere;
        }
        if let Subject::Stale(i) = subject {
            return if self.fresh[i][k] {
                SlotState::Healthy
            } else {
                SlotState::Unmeasured
            };
        }
        members
            .iter()
            .map(|p| match self.tone_of(*p as usize, k) {
                None => SlotState::Unmeasured,
                Some(Tone::Healthy) => SlotState::Healthy,
                Some(Tone::Stale) => SlotState::Stale,
                Some(_) => SlotState::Elsewhere,
            })
            .max()
            .unwrap_or(SlotState::Unmeasured)
    }

    /// The Episode's strip: [`SLOTS`] slots over the whole day, each the
    /// worst state of its [`SLOT_WINDOWS`] Windows, with how many of them
    /// the Episode held. Worst wins, so one bad Window in an otherwise
    /// quiet slot is not lost, and `claimed` tells a slot that was bad
    /// throughout from one that was bad for a moment.
    fn strip(
        &self,
        subject: Subject,
        series: &BTreeMap<usize, Claim>,
        run: (usize, usize),
        members: &[u32],
    ) -> Vec<Slot> {
        (0..self.windows.div_ceil(SLOT_WINDOWS))
            .map(|slot| {
                let from = slot * SLOT_WINDOWS;
                let to = (from + SLOT_WINDOWS).min(self.windows);
                let (mut held, mut claimed, mut rest) =
                    (SlotState::Unmeasured, 0, SlotState::Unmeasured);
                for k in from..to {
                    match series.get(&k).filter(|_| (run.0..=run.1).contains(&k)) {
                        Some(claim) => {
                            claimed += 1;
                            held = held.max(match claim.tone {
                                Tone::Unreachable => SlotState::Unreachable,
                                Tone::Red => SlotState::Red,
                                Tone::Yellow => SlotState::Yellow,
                                Tone::Stale => SlotState::Stale,
                                Tone::Healthy => SlotState::Healthy,
                            });
                        }
                        None => rest = rest.max(self.unheld_state(subject, series, members, k)),
                    }
                }
                Slot {
                    state: if claimed > 0 { held } else { rest },
                    claimed,
                }
            })
            .collect()
    }

    /// Every subject's Claim in every Window, in the Now range's order.
    ///
    /// Claims are stored sparse per subject (only claimed Windows): a day
    /// with hundreds of bad Pairs used to allocate a full 1,440-element
    /// `Vec<Option<Claim>>` for every one of them. Pair adjacency is
    /// pre-indexed once, so a sick Probe or Host-suspect step visits its
    /// own Pairs instead of scanning all 1,056 Pairs for every Probe and
    /// Window.
    fn claims(&self) -> HashMap<Subject, BTreeMap<usize, Claim>> {
        let n = self.probes.len();
        let pair_count = self.pairs.len();
        let (mut out_total, mut in_total) = (vec![0usize; n], vec![0usize; n]);
        let mut out_adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut in_adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (p, (i, j)) in self.pairs.iter().enumerate() {
            out_total[*i] += 1;
            in_total[*j] += 1;
            out_adj[*i].push(p);
            in_adj[*j].push(p);
        }
        let out_pairs_u32: Vec<Vec<u32>> = out_adj
            .iter()
            .map(|ps| ps.iter().map(|p| *p as u32).collect())
            .collect();
        let mut claims: HashMap<Subject, BTreeMap<usize, Claim>> = HashMap::new();
        let mut bad_flags = vec![false; pair_count];
        let mut claimed_flags = vec![false; pair_count];
        let mut bad_pairs: Vec<usize> = Vec::new();
        for k in 0..self.windows {
            let (mut out_bad, mut in_bad) = (vec![0usize; n], vec![0usize; n]);
            bad_pairs.clear();
            for p in 0..pair_count {
                #[cfg(test)]
                CLAIM_PAIR_VISITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let is_bad = bad(self.tone_of(p, k));
                bad_flags[p] = is_bad;
                if is_bad {
                    bad_pairs.push(p);
                    let (i, j) = self.pairs[p];
                    out_bad[i] += 1;
                    in_bad[j] += 1;
                }
                claimed_flags[p] = false;
            }
            let take = |subject: Subject,
                            ends: &[usize],
                            claims: &mut HashMap<Subject, BTreeMap<usize, Claim>>,
                            bad_flags: &[bool],
                            claimed_flags: &mut [bool]| {
                let mut claim = Claim {
                    tone: Tone::Healthy,
                    pairs: Vec::new(),
                    outbound: false,
                    inbound: false,
                };
                for &p in ends {
                    #[cfg(test)]
                    CLAIM_ADJ_VISITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if !bad_flags[p] || claimed_flags[p] {
                        continue;
                    }
                    let Some(tone) = self.tone_of(p, k).filter(|t| t.is_bad()) else {
                        continue;
                    };
                    claimed_flags[p] = true;
                    claim.tone = claim.tone.max(tone);
                    claim.pairs.push(p as u32);
                    match subject {
                        Subject::Probe(i) | Subject::HostSuspect(i) => {
                            if self.pairs[p].0 == i {
                                claim.outbound = true;
                            } else {
                                claim.inbound = true;
                            }
                        }
                        _ => claim.outbound = true,
                    }
                }
                if !claim.pairs.is_empty() {
                    claims.entry(subject).or_default().insert(k, claim);
                }
            };

            // 1. The sick Probes, the sickest first, so that a Pair between
            //    two of them goes to the one it most explains.
            let bad_total = |i: usize| out_bad[i] + in_bad[i];
            let mut sick: Vec<usize> = (0..n)
                .filter(|i| {
                    let total = out_total[*i] + in_total[*i];
                    total > 0 && bad_total(*i) * 100 >= SICK_PERCENT * total
                })
                .collect();
            sick.sort_by_key(|i| (std::cmp::Reverse(bad_total(*i)), *i));
            for i in sick {
                // Outbound Pairs then inbound, each in Pair order, exactly
                // as the old full scan's `chain` produced them.
                let mut ends = Vec::with_capacity(out_adj[i].len() + in_adj[i].len());
                ends.extend_from_slice(&out_adj[i]);
                ends.extend_from_slice(&in_adj[i]);
                take(
                    Subject::Probe(i),
                    &ends,
                    &mut claims,
                    &bad_flags,
                    &mut claimed_flags,
                );
            }
            // 2. A Host-suspect Probe's remaining bad outbound Pairs.
            for i in 0..n {
                if !self.suspect[i][k] {
                    continue;
                }
                take(
                    Subject::HostSuspect(i),
                    &out_adj[i],
                    &mut claims,
                    &bad_flags,
                    &mut claimed_flags,
                );
            }
            // 3. Whatever is left is its own Pair Episode.
            for &p in &bad_pairs {
                if claimed_flags[p] {
                    continue;
                }
                claimed_flags[p] = true;
                let tone = self.tone_of(p, k).expect("a bad Pair has a tone");
                claims.entry(Subject::Pair(p)).or_default().insert(
                    k,
                    Claim {
                        tone,
                        pairs: vec![p as u32],
                        outbound: true,
                        inbound: false,
                    },
                );
            }
            // 4. A Probe whose row is unknown is its own Stale Episode. Its
            //    Pairs are not bad in those Windows (they are Stale), so
            //    nothing above claimed them.
            for i in 0..n {
                let known = self.known_from[i].is_some_and(|from| from <= k);
                if out_total[i] == 0 || !known || self.fresh[i][k] {
                    continue;
                }
                claims.entry(Subject::Stale(i)).or_default().insert(
                    k,
                    Claim {
                        tone: Tone::Stale,
                        pairs: out_pairs_u32[i].clone(),
                        outbound: true,
                        inbound: false,
                    },
                );
            }
        }
        claims
    }
}

/// An Episode as built from one subject's Claims, with what the page needs
/// to finish it once it is known to be listed.
#[derive(Clone)]
struct Built {
    episode: Episode,
    subject: Subject,
    /// Its first and last Window, as indices into the range.
    run: (usize, usize),
    /// The Pairs it claimed, as indices into the Mesh's Pairs.
    members: Vec<u32>,
    /// Its worst Window, as an index into the range.
    worst: usize,
}

/// The Episodes of one subject over its Claims, oldest first; the Window at
/// index `k` starts at `first + k * WINDOW_SECS`. A Window the subject
/// claimed nothing in is quiet.
fn episodes_of_subject(
    subject: Subject,
    series: &BTreeMap<usize, Claim>,
    names: &dyn Fn(Subject) -> (String, Option<PairId>, Option<String>),
    first: i64,
    last: i64,
    c: &TriageConfig,
) -> Vec<Built> {
    let gap = c.episode_gap_windows as usize;
    let (key, pair, probe) = names(subject);
    let entries: Vec<(&usize, &Claim)> = series.iter().collect();
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx < entries.len() {
        let start = *entries[idx].0;
        let mut end;
        let mut counts = WindowCounts::default();
        let mut score = 0u32;
        let mut severity = Tone::Healthy;
        let mut pairs: HashSet<u32> = HashSet::new();
        let (mut outbound, mut inbound) = (false, false);
        // The worst Window: the worst state, then the most Pairs, then the
        // earliest, so the answer does not move as the Episode goes on.
        let mut worst: Option<(usize, Tone, usize)> = None;
        loop {
            let (k, claim) = entries[idx];
            let k = *k;
            end = k;
            score += weight(claim.tone, c);
            match claim.tone {
                Tone::Unreachable => counts.unreachable += 1,
                Tone::Red => counts.red += 1,
                Tone::Yellow => counts.yellow += 1,
                Tone::Stale => counts.stale += 1,
                Tone::Healthy => counts.quiet += 1,
            }
            if rank(claim.tone) < rank(severity) {
                severity = claim.tone;
            }
            if worst.is_none_or(|(_, tone, n)| {
                (rank(claim.tone), std::cmp::Reverse(claim.pairs.len()))
                    < (rank(tone), std::cmp::Reverse(n))
            }) {
                worst = Some((k, claim.tone, claim.pairs.len()));
            }
            pairs.extend(&claim.pairs);
            outbound |= claim.outbound;
            inbound |= claim.inbound;
            idx += 1;
            if idx >= entries.len() {
                break;
            }
            let next = *entries[idx].0;
            let quiet = next.saturating_sub(k + 1);
            if quiet >= gap {
                break;
            }
            // Quiet Windows shorter than the gap belong inside the Episode
            // and score nothing.
            counts.quiet += quiet as u32;
        }
        let worst = worst.map_or(start, |(k, _, _)| k);
        let mut members: Vec<u32> = pairs.iter().copied().collect();
        members.sort_unstable();
        let start_at = first + start as i64 * WINDOW_SECS;
        let last_at = first + end as i64 * WINDOW_SECS;
        let ongoing = last_at == last;
        out.push(Built {
            episode: Episode {
                id: format!("{key}@{start_at}"),
                kind: subject.kind(),
                source: pair.as_ref().map(|p| p.0.clone()),
                destination: pair.as_ref().map(|p| p.1.clone()),
                probe: probe.clone(),
                flow: (subject.kind() == EpisodeKind::Probe).then_some(match (outbound, inbound) {
                    (true, true) => Flow::Both,
                    (false, true) => Flow::Inbound,
                    _ => Flow::Outbound,
                }),
                pairs: pairs.len() as u32,
                severity,
                current: ongoing
                    .then(|| series.get(&end).map(|c| c.tone))
                    .flatten(),
                score,
                start: start_at,
                end: (!ongoing).then_some(last_at),
                ongoing,
                windows: (end - start + 1) as u32,
                duration_secs: (end - start + 1) as i64 * WINDOW_SECS,
                window_counts: counts,
                worst: first + worst as i64 * WINDOW_SECS,
                strip: Vec::new(),
                members: Vec::new(),
            },
            subject,
            run: (start, end),
            members,
            worst,
        });
    }
    out
}

impl Controller {
    /// Which Probes this Controller already had a Window from when the
    /// range began: for them the whole range can be *unknown*, rather than
    /// only the part after their first Window in it.
    async fn delivered_before(
        &self,
        sources: &[String],
        range_start: i64,
    ) -> anyhow::Result<HashSet<String>> {
        #[derive(serde::Deserialize)]
        struct Row {
            source: String,
        }
        if sources.is_empty() {
            return Ok(HashSet::new());
        }
        let rows: Vec<Row> = self
            .inner
            .store
            .select(
                "SELECT DISTINCT source
                 FROM received_windows FINAL
                 WHERE source IN {sources:Array(String)}
                   AND window_start >= toDateTime({from:Int64}, 'UTC')
                   AND window_start < toDateTime({to:Int64}, 'UTC')",
                &[
                    (
                        "sources",
                        format!(
                            "[{}]",
                            sources
                                .iter()
                                .map(|s| crate::timeline::quote(s))
                                .collect::<Vec<_>>()
                                .join(",")
                        ),
                    ),
                    ("from", (range_start - KNOWN_LOOKBACK_SECS).to_string()),
                    ("to", range_start.to_string()),
                ],
            )
            .await?;
        Ok(rows.into_iter().map(|r| r.source).collect())
    }

    /// The Episodes of one Mesh and protocol over the [`RANGE_WINDOWS`]
    /// Windows ending with the one at `window_start`.
    ///
    /// The Pairs that could have been bad are found first
    /// ([`Controller::pairs_that_could_be_bad`]) and only those are judged,
    /// in one batch ([`Controller::span_states`]); with
    /// [`DayRead::EveryPair`] every Pair of the Mesh is judged instead.
    /// The bad Pairs of each Window are then shared out between Probe,
    /// Host-suspect, Pair and Stale subjects, in the Now range's order.
    pub async fn episodes_over_day(
        &self,
        family: Family,
        protocol: Protocol,
        window_start: i64,
        read: DayRead,
    ) -> anyhow::Result<Episodes> {
        self.episodes_over_day_inner(family, protocol, window_start, read, true)
            .await
    }

    /// The same narrowed day read for the background warmer: it uses the
    /// shared cache and coalescing but does not mark the combination as
    /// viewer-requested, so warming cannot renew its own recency.
    pub(crate) async fn episodes_over_day_warm(
        &self,
        family: Family,
        protocol: Protocol,
        window_start: i64,
    ) -> anyhow::Result<Episodes> {
        self.episodes_over_day_inner(family, protocol, window_start, DayRead::Narrowed, false)
            .await
    }

    async fn episodes_over_day_inner(
        &self,
        family: Family,
        protocol: Protocol,
        window_start: i64,
        read: DayRead,
        viewer: bool,
    ) -> anyhow::Result<Episodes> {
        if read != DayRead::Narrowed {
            // `?read=every-pair` is the slow comparison read, not a UI view:
            // it is always computed fresh.
            return self
                .episodes_over_day_uncached(family, protocol, window_start, read)
                .await;
        }
        if viewer {
            self.inner
                .day_cache
                .mark_warm(family, protocol, self.inner.clock.now());
        }
        let key = crate::cache::ReadKey::Episodes {
            family,
            protocol,
            window: window_start,
        };
        let cached = self
            .inner
            .read_cache
            .get_or_load(key, self.inner.clock.as_ref(), || async {
                Ok(crate::cache::Cached::Episodes(std::sync::Arc::new(
                    self.episodes_over_day_uncached(family, protocol, window_start, read)
                        .await?,
                )))
            })
            .await?;
        match cached {
            crate::cache::Cached::Episodes(episodes) => Ok((*episodes).clone()),
            _ => unreachable!("an Episodes key holds Episodes"),
        }
    }

    async fn episodes_over_day_uncached(
        &self,
        family: Family,
        protocol: Protocol,
        window_start: i64,
        read: DayRead,
    ) -> anyhow::Result<Episodes> {
        let config = &self.inner.config.triage;
        let range_start = window_start - (RANGE_WINDOWS as i64 - 1) * WINDOW_SECS;
        // Every Pair of the Mesh, in Matrix order. Pair membership and order
        // come from the same Mesh axis the Matrix uses (the family address
        // predicate and Probe order), not from reading the shown Window's
        // Matrix whose state this day view never consults.
        let axis = self.mesh_axis(family);
        let (ends, names) = axis.pairs();
        let probes = axis.probes;
        let in_mesh = names.len();
        // The first pass: the Pairs that could have been bad anywhere in
        // the range, in the Matrix's order.
        let mut read_pairs: Vec<PairId> = names.clone();
        let mut candidates = None;
        if read == DayRead::Narrowed && !read_pairs.is_empty() {
            let could = self
                .pairs_that_could_be_bad(family, protocol, window_start, RANGE_WINDOWS, &read_pairs)
                .await?;
            read_pairs.retain(|p| could.contains_pair(p));
            candidates = Some(could);
        }
        // The second pass, and the receipts of every Probe with it.
        let mut span_inputs: Option<crate::timeline::SpanInputs> = None;
        let mut states = match &candidates {
            Some(cand) => {
                let (states, inputs) = self
                    .span_states_narrowed(
                        family,
                        protocol,
                        window_start,
                        RANGE_WINDOWS,
                        &read_pairs,
                        &probes,
                        cand,
                    )
                    .await?;
                span_inputs = Some(inputs);
                states
            }
            None => {
                self.span_states_day(
                    family,
                    protocol,
                    window_start,
                    RANGE_WINDOWS,
                    &read_pairs,
                    &probes,
                )
                .await?
            }
        };
        let judged: HashSet<&PairId> = read_pairs.iter().collect();
        let fresh: Vec<Vec<bool>> = probes
            .iter()
            .map(|p| {
                states
                    .fresh
                    .get(p)
                    .cloned()
                    .unwrap_or_else(|| vec![false; RANGE_WINDOWS])
            })
            .collect();
        let before = self.delivered_before(&probes, range_start).await?;
        let known_from: Vec<Option<usize>> = probes
            .iter()
            .zip(&fresh)
            .map(|(p, f)| {
                if before.contains(p) {
                    Some(0)
                } else {
                    f.iter().position(|had| *had)
                }
            })
            .collect();
        let over = self.host_suspects_over(range_start, window_start).await?;
        let suspect: Vec<Vec<bool>> = probes
            .iter()
            .map(|p| match over.get(p) {
                None => vec![false; RANGE_WINDOWS],
                Some(windows) => (0..RANGE_WINDOWS)
                    .map(|k| windows.contains(&(range_start + k as i64 * WINDOW_SECS)))
                    .collect(),
            })
            .collect();

        let name_of = |s: Subject| -> (String, Option<PairId>, Option<String>) {
            match s {
                Subject::Probe(i) => (
                    format!("probe:{}", probes[i]),
                    None,
                    Some(probes[i].clone()),
                ),
                Subject::HostSuspect(i) => (
                    format!("host_suspect:{}", probes[i]),
                    None,
                    Some(probes[i].clone()),
                ),
                Subject::Stale(i) => (
                    format!("stale:{}", probes[i]),
                    None,
                    Some(probes[i].clone()),
                ),
                Subject::Pair(p) => (
                    format!("pair:{}>{}", names[p].0, names[p].1),
                    Some(names[p].clone()),
                    None,
                ),
            }
        };
        // A Probe or Host-suspect Episode's members can be bad in different
        // clock hours. At the Episode's `worst` Window, a member that was
        // Healthy there has a synthesized cell under the narrowed read (its
        // hour is not one of that Pair's candidate hours), whose counts and
        // Baseline are zero/None. The every-pair oracle renders the exact
        // Healthy cell. Judge those member/worst hours before building the
        // listed Episodes' member figures; this only adds hours the first
        // pass proved cannot hold a bad Window, so the Episode structure
        // does not change.
        // Hydrated member cells that are not in `states.cells` (members the
        // narrowed read ruled out, so it never built a day model for them).
        // Only the requested `worst` Windows are kept, so hydrating a wide
        // Mesh's many Probe/Host-suspect Episodes stores one cell per
        // affected member rather than a whole-day vector per member.
        let mut member_cells: HashMap<PairId, HashMap<usize, MatrixCell>> = HashMap::new();
        let tones: Vec<Vec<Option<Tone>>> = names
            .iter()
            .map(|pair| {
                if !judged.contains(pair) {
                    return Vec::new();
                }
                states.cells[pair]
                    .iter()
                    .map(|c| Tone::of_cell(c.state, c.level))
                    .collect()
            })
            .collect();
        let day = Day {
            probes: &probes,
            pairs: &ends,
            tones: &tones,
            suspect: &suspect,
            fresh: &fresh,
            known_from: &known_from,
            windows: RANGE_WINDOWS,
        };
        let claims = day.claims();
        let mut subjects: Vec<&Subject> = claims.keys().collect();
        subjects.sort();
        let mut all_built: Vec<Built> = Vec::new();
        for subject in subjects {
            all_built.extend(episodes_of_subject(
                *subject,
                &claims[subject],
                &name_of,
                range_start,
                window_start,
                config,
            ));
        }
        // Worst first: score, then the later start, then the id (so the
        // order is total and the page and the JSON cannot disagree).
        all_built.sort_by(|a, b| {
            let (a, b) = (&a.episode, &b.episode);
            b.score
                .cmp(&a.score)
                .then_with(|| b.start.cmp(&a.start))
                .then_with(|| a.id.cmp(&b.id))
        });
        let count = all_built.len();
        let top_len = (config.episode_limit as usize).min(count);
        let hidden_all: Vec<Built> = all_built.split_off(top_len);
        let hidden_ongoing: Vec<Built> = hidden_all
            .iter()
            .filter(|b| is_hidden_ongoing(&b.episode))
            .take(ONGOING_LIMIT)
            .cloned()
            .collect();
        let ongoing_summaries: Vec<OngoingSummary> = hidden_all
            .iter()
            .filter(|b| is_hidden_ongoing(&b.episode))
            .skip(ONGOING_LIMIT)
            .map(|b| OngoingSummary::of(&b.episode))
            .collect();

        // A listed Episode's member figures at its `worst` Window need the
        // exact cell the every-pair oracle would give. A member whose worst
        // hour the first pass ruled out was synthesized Healthy/NoData
        // there; judge that hour for it once now and fill the cell in
        // place. The first pass proved the hour cannot hold a bad Window, so
        // Episode structure cannot change: there is no second model rebuild.
        let mut needed: HashMap<PairId, HashSet<usize>> = HashMap::new();
        if let Some(cand) = candidates.as_ref() {
            for b in all_built.iter().chain(hidden_ongoing.iter()) {
                if b.episode.kind == EpisodeKind::Stale {
                    continue;
                }
                let worst_hour = hour_of(range_start + b.worst as i64 * WINDOW_SECS);
                for m in &b.members {
                    let pair = &names[*m as usize];
                    if matches!(
                        cand.hours_of(pair),
                        Some(CandidateHours::Hours(hours)) if !hours.contains(&worst_hour)
                    ) {
                        needed.entry(pair.clone()).or_default().insert(b.worst);
                    }
                }
            }
        }
        if !needed.is_empty() {
            let cand = candidates
                .as_ref()
                .expect("needed member cells only arise under the narrowed read");
            let mut affected: Vec<PairId> = needed.keys().cloned().collect();
            affected.sort();
            let mut hydration_hours: HashMap<PairId, HashSet<i64>> = HashMap::new();
            let mut stats: HashMap<PairId, HashMap<i64, crate::narrowing::HourStats>> =
                HashMap::new();
            for pair in &affected {
                let mut hours = HashSet::new();
                for k in &needed[pair] {
                    hours.insert(hour_of(range_start + *k as i64 * WINDOW_SECS));
                }
                hydration_hours.insert(pair.clone(), hours);
                if let Some(by_hour) = cand.stats.get(pair) {
                    stats.insert(pair.clone(), by_hour.clone());
                }
            }
            let hours: HashMap<PairId, CandidateHours> = hydration_hours
                .iter()
                .map(|(pair, hours)| (pair.clone(), CandidateHours::Hours(hours.clone())))
                .collect();
            let hydrating = DayCandidates { hours, stats };
            let inputs = span_inputs
                .as_ref()
                .expect("member cells only need hydration under the narrowed read");
            self.hydrate_narrowed_cells(
                family,
                protocol,
                window_start,
                RANGE_WINDOWS,
                &needed,
                &hydrating,
                inputs,
                &mut states.cells,
                &mut member_cells,
            )
            .await?;
            // Hydration must only fill in detail, never change a subject's
            // tone in a Window: the first pass proved the hydrated hour
            // cannot hold a bad Window.
            for (pair, ks) in &needed {
                let idx = names.iter().position(|n| n == pair).unwrap();
                for &k in ks {
                    let cell = member_cells
                        .get(pair)
                        .and_then(|m| m.get(&k))
                        .or_else(|| states.cells.get(pair).and_then(|v| v.get(k)))
                        .expect("hydrated member window exists");
                    let tone = Tone::of_cell(cell.state, cell.level);
                    if !tones[idx].is_empty() {
                        assert_eq!(
                            tone, tones[idx][k],
                            "hydration changed the tone of {}>{} at Window {k}",
                            pair.0, pair.1
                        );
                    } else {
                        assert!(
                            !tone.is_some_and(crate::map::Tone::is_bad),
                            "hydration found a bad Window for a narrowed-out Pair {}>{}",
                            pair.0,
                            pair.1
                        );
                    }
                }
            }
        }
        // Only what is listed is drawn and has its Pairs read out.
        let thresholds = &self.inner.config.thresholds;
        let finish = |b: Built| -> Episode {
            let mut e = b.episode;
            e.strip = day.strip(b.subject, &claims[&b.subject], b.run, &b.members);
            // A Stale Probe's Pairs are unknown, not bad: as in the Now
            // range, none are listed.
            if e.kind != EpisodeKind::Stale {
                let mut figures: Vec<ProblemPair> = b
                    .members
                    .iter()
                    .map(|p| {
                        let pair = &names[*p as usize];
                        let cell = member_cells
                            .get(pair)
                            .and_then(|cells| cells.get(&b.worst))
                            .or_else(|| states.cells.get(pair).and_then(|cells| cells.get(b.worst)))
                            .unwrap_or_else(|| {
                                panic!(
                                    "member {}>{} at Window {} was not judged or hydrated",
                                    pair.0, pair.1, b.worst
                                )
                            });
                        problem_pair(&pair.0, cell, thresholds)
                    })
                    .collect();
                sort_pairs(&mut figures);
                e.members = figures;
            }
            e
        };
        let all: Vec<Episode> = all_built.into_iter().map(&finish).collect();
        let ongoing_probes: Vec<Episode> = hidden_ongoing.into_iter().map(&finish).collect();
        let listed = all.len();
        let ongoing_probes_total = ongoing_probes.len() + ongoing_summaries.len();
        Ok(Episodes {
            family,
            protocol,
            range: Range::Day,
            window_start,
            range_start,
            windows: RANGE_WINDOWS as u32,
            slot_windows: SLOT_WINDOWS as u32,
            count,
            listed,
            more: count - listed,
            pairs: in_mesh,
            pairs_read: read_pairs.len(),
            episodes: all,
            ongoing_probes,
            ongoing_probes_total,
            ongoing_probes_more: ongoing_summaries,
        })
    }
}


#[cfg(test)]
mod model_tests {
    use super::*;
    use std::sync::atomic::Ordering;

    fn day<'a>(
        probes: &'a [String],
        pairs: &'a [(usize, usize)],
        tones: &'a [Vec<Option<Tone>>],
        suspect: &'a [Vec<bool>],
        fresh: &'a [Vec<bool>],
        known_from: &'a [Option<usize>],
    ) -> Day<'a> {
        Day {
            probes,
            pairs,
            tones,
            suspect,
            fresh,
            known_from,
            windows: RANGE_WINDOWS,
        }
    }

    fn probe_names() -> Vec<String> {
        (0..3).map(|i| format!("p{i}")).collect()
    }

    #[test]
    fn claims_respect_probe_priority_order_and_stay_sparse() {
        let probes = probe_names();
        let pairs = vec![(0, 1), (0, 2), (1, 0), (1, 2), (2, 0), (2, 1)];
        let mut tones = vec![vec![None; RANGE_WINDOWS]; pairs.len()];
        // Window 10: every Pair bad (all three Probes are sick, p0 has the
        // most bad Pairs first, then p1, then p2).
        for t in &mut tones {
            t[10] = Some(Tone::Unreachable);
        }
        // Window 20: only p1>p2 is bad, and no Probe is 30% sick there.
        tones[3][20] = Some(Tone::Yellow);
        let suspect = vec![vec![false; RANGE_WINDOWS]; 3];
        let fresh = vec![vec![true; RANGE_WINDOWS]; 3];
        let known_from = vec![Some(0); 3];
        let day = day(&probes, &pairs, &tones, &suspect, &fresh, &known_from);
        let claims = day.claims();
        // p0 claims all four of its Pairs, outbound then inbound, in Pair
        // order; p1 then claims its remaining two; p2 has none left.
        let p0 = &claims[&Subject::Probe(0)];
        assert_eq!(p0.len(), 1);
        assert_eq!(p0[&10].pairs, vec![0, 1, 2, 4]);
        assert!(p0[&10].outbound && p0[&10].inbound);
        let p1 = &claims[&Subject::Probe(1)];
        assert_eq!(p1[&10].pairs, vec![3, 5]);
        assert!(!claims.contains_key(&Subject::Probe(2)));
        // Window 20's lone bad Pair is its own Episode subject and only its
        // one Window is stored, not a full 1,440-element vector.
        let lone = &claims[&Subject::Pair(3)];
        assert_eq!(lone.len(), 1);
        assert_eq!(lone[&20].tone, Tone::Yellow);
        assert_eq!(lone[&20].pairs, vec![3]);
    }

    #[test]
    fn claims_visit_each_pair_once_per_window_and_store_only_claimed_windows() {
        let probes: Vec<String> = (0..33).map(|i| format!("p{i}")).collect();
        let mut pairs = Vec::new();
        for i in 0..33 {
            for j in 0..33 {
                if i != j {
                    pairs.push((i, j));
                }
            }
        }
        assert_eq!(pairs.len(), 1056);
        let mut tones = vec![vec![None; RANGE_WINDOWS]; pairs.len()];
        // 750 Pairs bad in six separate hours each, scattered so no Probe
        // is 30% sick in any Window: at most five Pairs are bad at once.
        for p in 0..750 {
            let first = p % 240;
            for k in 0..6 {
                let w = (first + k * 240) % RANGE_WINDOWS;
                tones[p][w] = Some(Tone::Yellow);
            }
        }
        let suspect = vec![vec![false; RANGE_WINDOWS]; 33];
        let fresh = vec![vec![true; RANGE_WINDOWS]; 33];
        let known_from = vec![Some(0); 33];
        let day = day(&probes, &pairs, &tones, &suspect, &fresh, &known_from);
        CLAIM_PAIR_VISITS.store(0, Ordering::Relaxed);
        CLAIM_ADJ_VISITS.store(0, Ordering::Relaxed);
        let claims = day.claims();
        // One scan of all 1,056 Pairs per Window, exactly linear; no extra
        // all-Pair scans per Probe or for the leftover Pair pass.
        assert_eq!(CLAIM_PAIR_VISITS.load(Ordering::Relaxed), 1056 * RANGE_WINDOWS);
        assert_eq!(claims.len(), 750, "all 750 bad Pairs are Pair subjects");
        for series in claims.values() {
            assert_eq!(series.len(), 6, "only the six claimed Windows are stored");
        }
        // The sparse map holds 4,500 claims, not 750 full 1,440-Window
        // vectors.
        let stored: usize = claims.values().map(|s| s.len()).sum();
        assert_eq!(stored, 750 * 6);
    }
}
