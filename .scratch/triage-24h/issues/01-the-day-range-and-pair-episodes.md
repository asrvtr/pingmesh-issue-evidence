# 01: A 24-hour range on Triage, listing the day's Pair Episodes worst first

**What to build:** the Triage view gains a range switch, and in the day range
it lists what went wrong over the past 24 hours, worst first, including what
has already recovered.

This is the tracer bullet: the whole path, end to end, for the simplest
subject. Only Pairs are grouped into Episodes here; Probe-wide, Host-suspect
and Stale grouping come later. It may read the day the slow way, judging every
Pair of the Mesh, because making it affordable is the next ticket and a
correct slow answer is what that one is measured against.

An Episode is a run of Windows in which a Pair was continuously not Healthy,
with a short recovery in the middle counted as part of the same Episode rather
than splitting it in two. Each one says when it started, whether it has ended
or is still going, how long it lasted and how bad it got. They are ordered by
severity integrated over time, so a short severe Episode can outrank a long
mild one and the weights decide which.

The Now range must behave exactly as it does today.

**Blocked by:** None (can start immediately).

**Status:** resolved

- [x] Choosing the day range lists Episodes that ended hours ago alongside ones still going, and the Now range shows exactly what it showed before.
- [x] A Pair that recovered and went bad again within a few Windows is one Episode, not two.
- [x] A short severe Episode outranks a long mild one, by arithmetic written out in the test.
- [x] Each Episode says when it started, when it ended or that it is still going, and how long it lasted.
- [x] The Mesh, protocol and Window selections survive switching range, both ways.
- [x] Every Window an Episode claims is in the state the Matrix gives for that Window.
- [x] The page and the machine-readable form list the same Episodes in the same order.
- [x] At most a fixed number of Episodes is listed, with a count of the rest.

## Answer

Controller-only change, additive: two new modules, a new `[triage]` config
section, a Range switch on the Triage page and one appended block of CSS.
The Now range is untouched — `tests/triage.rs` passes unchanged.

Tests at Seam 2 (fake Agents, a manual clock, real ClickHouse), through the
JSON and the HTML: `crates/controller/tests/triage_24h.rs`. Its module doc
holds the scripted day, worked out by hand.

**What was built**

- **Model** (`src/episodes.rs`): `GET /api/episodes?family&protocol&window|at`
  returns `Episodes`: `range` (always `24h`), `window_start`, `range_start`,
  `windows` (1,440), `count`, `listed`, `more` and `episodes` worst first.
  The module doc has the JSON shape and every rule.
  - An **Episode** is a maximal run of consecutive Windows in which a Pair
    was not Healthy. A Window is **bad** when the Pair is Unreachable, red
    or yellow; Healthy, Stale and unmeasured Windows are **quiet**.
  - A run broken by fewer than `triage.episode_gap_windows` quiet Windows
    (default 5) is one Episode; those Windows belong to it and score zero
    (`window_counts.quiet`).
  - **Score** is the sum of the Windows' weights (`triage.unreachable_weight`
    10, `red_weight` 4, `yellow_weight` 1). Order: score, highest first;
    ties by the later start; then by the Pair, so the order is total and
    the page and the JSON cannot drift apart. At most
    `triage.episode_limit` (20) are listed, the rest counted in `more`.
  - **Ongoing** when the last Window is the range's last Window (`end` is
    `null`), **ended** otherwise with `end` the Window it ended in.
    `windows` and `duration_secs` cover start to last, the quiet Windows
    inside included.
  - States come from `windows` / `windows_hourly` through
    `Controller::span_states` over all 1,440 Windows — the Now range's own
    batched reader, judged by `MatrixCell::of_pair`. Never `transitions`.
- **Page** (`src/episodes_html.rs`): `GET /triage?range=24h`. The Mesh,
  protocol and Window switches as on the Now range, plus a **Range** switch
  (`Now` / `24h`) on both ranges that keeps the Mesh, the protocol and the
  Window. One `<details class="epi">` per Episode: the severity chip (word
  and glyph), the Pair, "Started … · Ended … · 42 min" or "still going",
  the score and the Window counts, and a link to the Pair page at the
  Window the Episode started in. No script, no external URL, nothing said
  by colour alone. `range` is validated: anything but `now` and `24h` is
  400, and `range=24h` on `/api/problems` points at `/api/episodes`.
- **Config** (`src/config.rs`): `[triage]` with `episode_gap_windows`,
  `episode_limit`, `unreachable_weight`, `red_weight`, `yellow_weight`,
  all optional, checked for sense.
- **Shared files** (additive): `lib.rs` (modules, route), `problems_html.rs`
  (the `range` query, the Range switch, nine small helpers made
  `pub(crate)`), `theme.css` (a `.epi` block appended), `tests/support/mod.rs`
  (one `triage: Default::default()`).

**Tests, by criterion** (all in `tests/triage_24h.rs` unless said)

1. The day range, ended and ongoing side by side, and the Now range
   unchanged: `the_day_range_lists_episodes_that_ended_and_ones_still_going_worst_first`
   and `the_now_range_is_unchanged_and_the_range_switch_keeps_the_mesh_protocol_and_window`
   (`/api/problems` and `/triage` are byte-identical with `range=now` and
   with no range).
2. Flapping is one Episode: `a_pair_that_recovers_for_a_few_windows_and_goes_bad_again_is_one_episode`
   (red 3, Healthy 2, red 2 → one Episode of 7 Windows, 5 × 4 = 20).
3. Short severe over long mild: `a_short_severe_episode_outranks_a_long_mild_one`
   (10 Unreachable Windows = 100 beats 30 yellow Windows = 30, three times
   as long and still second).
4. Start, end-or-ongoing and duration: the first test above, and asserted
   against the Matrix for every Episode by the helper below.
5. The Range switch both ways, keeping Mesh, protocol and Window, and the
   Mesh and protocol switches keeping the range: the switch test above.
6. Equality with the Matrix: `assert_episode_follows_the_matrix` reads
   `/api/matrix` for every Window the Episode claims and checks the
   Episode's score, severity, Window counts and duration follow from those
   cells; it also reads the Window before the Episode and the gap's worth
   after it, so the span is shown to be maximal and the gap merging right.
   Run on every Episode of the scripted day.
7. Page and JSON: `the_page_lists_the_same_episodes_in_the_same_order_as_the_json`
   (ids in order, kind, severity, score, start, windows, ongoing; "Ended"
   or "still going" and the severity in words; no script, no external URL).
8. The limit and the count of the rest: `at_most_the_configured_number_of_episodes_is_listed_with_a_count_of_the_rest`,
   which also moves `episode_gap_windows` to 2 and watches the flapping
   Episode split in two. Config defaults and validation:
   `the_triage_day_range_defaults_to_a_five_window_gap_and_twenty_episodes`
   in `tests/config.rs`.

**Mutation checks** (each made the right test fail, then was restored): the
gap merging dropped (every quiet Window ends the run); the ranking inverted;
an Episode's end shifted back one Window; the tie broken by the earlier
start instead of the later; the `episode_limit` truncation dropped; `ongoing`
always false.

**Cost.** A day of six Pairs with every one of the 1,440 Windows stored
reads in **about 750 ms**, against about 55 ms for one Matrix and about
110 ms for the Now range's Problems with their 60-Window strips, on the test
mesh and the test ClickHouse. It is a handful of queries, not 1,440
Matrices — `span_states` reads the Pairs' rows for the span in one query,
the receipts in one, the Rebuilds in one, and merges the Baseline once — but
the work is proportional to Pairs × Windows, so a 33-Metro mesh (1,056
Pairs) would be minutes, which is what ticket 02's narrowing is for. On the
same mesh with only 120 of the day's Windows stored it is about 280 ms.

**A decision the spec did not settle for this ticket.** The spec weights a
Stale Window at 2, but puts Stale grouping in ticket 03. Counting Stale as
bad here would give every Pair one Episode per gap in this Controller's
history — on a Controller with a day of data missing, one day-long Episode
per Pair, swamping exactly what the range is for. So a Stale Window is
**quiet** in a Pair Episode: it scores nothing and counts towards the gap.
This matches the Now range, where a Stale Pair is not bad and belongs to the
Probe's Stale Problem rather than to any Pair Problem. There is no
`stale_weight` in `[triage]` yet; it belongs with ticket 03's Stale
Episodes.

**Not done, and why**

- Probe-wide, Host-suspect and Stale Episodes, and the claiming order
  across them: ticket 03, as the ticket says.
- The day strip per Episode, the Episode's Pairs with their figures, and
  landing the Pair page on the worst Window: tickets 03 and 04. The link
  here opens the Pair page at the Window the Episode started in.
- Making the day affordable (the narrowing pass and its cost test): ticket
  02, measured against these answers.
- `cargo clippy --workspace --all-targets -- -D warnings` is clean for
  everything this branch touches, but **two failures predate this work and
  are still there**: `doc_lazy_continuation` on the module doc of
  `src/matrix.rs` (lines 75-79, where a wrapped `- 1` reads as a list) and
  `unnecessary_cast` in `tests/loss_span.rs:295`. Neither file is touched
  here. `cargo fmt --check` likewise still fails on the files it failed on
  before; every file this branch touches is formatted.

**Notes for later**

- `Range` lives in `src/episodes.rs` and is parsed in one place, so a third
  range is a variant and a route, not a new query convention.
- The Episode id carries its start (`pair:ams>fra@1766096400`), so a Pair
  with several Episodes in a day has stable, distinct ids for the page's
  anchors.
