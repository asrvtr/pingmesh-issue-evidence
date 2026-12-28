# 02: Find the day's bad Pairs without judging every Pair of the Mesh

**What to build:** the day range stops reading the whole Mesh and reads only
the Pairs that could have been bad, so the view is affordable on a large mesh.

A day is 24 times the span the existing hour-long strip covers, and unlike
that strip the day range cannot be told which Pairs to look at: a Pair that
recovered leaves no trace in the current Window. So the day is read in two
passes. The first asks the database a cheap question that no Pair which went
bad can answer "no" to, without merging a Baseline for every Window. The
second judges only the Pairs that survived, exactly as the hour-long strip
already judges its own.

The first pass being a superset is a correctness property, not an
optimisation. If it ever drops a Pair the Matrix would call bad, the view
silently loses an outage, which is worse than being slow. It must be proven,
by judging a whole day both ways and comparing, not argued.

**Blocked by:** 01.

**Status:** resolved

- [x] Judging a whole day of a small mesh the slow way and the narrowed way gives the same Episodes.
- [x] A Pair bad only by loss, one bad only by latency drift, one bad only because its source delivered nothing, and one bad for a single Window are each still found.
- [x] The day costs a few queries, counted from the database's own log, not one per Window.
- [x] The narrowing is driven by a scripted day whose answer is worked out by hand, not by the output of the code under test.

## Answer

Controller-only change, additive: one new module, one new test file, and
the day range's read split in two. The Episodes themselves, the page, the
config and the Now range are untouched — ticket 01's tests and
`tests/triage.rs` pass unchanged.

Tests at Seam 2 (fake Agents, a manual clock, real ClickHouse), through
the JSON: `crates/controller/tests/triage_narrowing.rs`. Its module doc
holds the scripted days, worked out by hand.

**What was built**

- **The first pass** (`src/narrowing.rs`,
  `Controller::pairs_that_could_be_bad`): one query over the day and two
  Baseline merges give a superset of the Pairs the Matrix would call
  Unreachable or Degraded anywhere in the range. A Pair is let through
  when any of these holds:
  1. **A Ping was lost** in any scanned Window (`answered < sent`). That
     covers Unreachable and every Degraded-by-loss Window, since loss over
     any span needs a lost Ping in it. The scan starts
     `thresholds.loss_windows - 1` Windows *before* the range (fifteen for
     TCP and ICMP, ten for Payload), because that is how far a Window's
     loss span reaches back.
  2. **The p50 rose above the loosest bound the Baseline allows.** The
     Pair's worst p50 in the range against `bound + max(bound ×
     yellow_latency_pct, yellow_latency_floor_ms)`, where `bound` is a
     lower bound on its Baseline anywhere in the range. The yellow bound
     rises with the Baseline, so a p50 that does not reach the bound's
     cannot reach the true one.
  3. **The source did not deliver a Window** of the range.
  4. **Either Probe was rebuilt** in the range or the Baseline's days
     before it.
  5. **There is nothing to bound the Baseline with** (see below).
- **The bound on the Baseline, without merging one per Window.** The
  Baseline at Window `t` is the p50 over `[t - 7d, t)`. Every such span of
  the range lies inside `U = [range_start - 7d, window_start)` and
  contains `I = [window_start - 7d, range_start)`, the six days they
  share. A span `S` with `I ⊆ S ⊆ U` holds at least `|I|` Pings, so its
  median is at least the `ceil(|I| / 2)`-th fastest Ping of `U`: a
  sub-multiset's k-th smallest is never below its parent's. Two
  rollup-aware merges (`U` and `I`) therefore bound every Baseline of the
  range from below. The bound is carried as a histogram bucket, so it is
  the very number `matrix::p50_ms` would report; `bucket_p50_ms` was split
  out of `p50_ms` for it, and the narrowing query returns each Pair's
  worst p50 *bucket* rather than a float, so no p50 arithmetic is done
  twice in two languages.
- **The second pass** (`src/episodes.rs`): `span_states` judges only the
  Pairs that survived, and the Episodes are built from its cells
  unchanged. `/api/episodes` gained `pairs` (the Mesh's Pairs) and
  `pairs_read` (the ones judged), so what the first pass saved is
  visible, and `?read=every-pair` (`DayRead`) keeps the slow read of
  ticket 01 available as the answer the narrowed one is compared against.
  Anything but `narrowed` and `every-pair` is 400, as a bad `range` is.

**Tests, by criterion** (all in `tests/triage_narrowing.rs`)

1. Both ways agree:
   `judging_the_whole_day_the_narrowed_way_and_the_slow_way_gives_the_same_episodes`
   judges a whole scripted day of 1,440 stored Windows both ways and
   asserts the Episodes are identical, and every other test on this page
   ends with the same comparison (`assert_same_both_ways`), on six days
   in all. The day's four Episodes are asserted against the arithmetic
   written in the module doc, not against the code's own output.
2. Each way of being bad: `a_pair_bad_only_by_loss_is_still_found`
   (one Ping of ten lost, p50 unmoved, so only the loss question can find
   it), `a_pair_bad_only_by_latency_drift_or_for_a_single_window_is_still_found`
   (20 ms → 27 ms with no loss, for twenty Windows and for one),
   `a_pair_whose_source_delivered_nothing_is_still_let_through`,
   `loss_before_the_range_that_colours_windows_inside_it_is_still_found`
   (Pings lost in the three Windows before the range colour the range's
   first four), `a_pair_whose_baseline_restarted_at_a_rebuild_is_still_let_through`
   (30,000 Pings at 40 ms before the Rebuild outnumber the day's at
   20 ms, so a bound that ignored the Rebuild would be 40 ms and drop the
   Pair) and `a_pair_with_no_baseline_to_bound_is_still_let_through`.
3. Cost: `the_day_costs_a_few_queries_not_one_per_window` counts the
   SELECTs on `windows` / `windows_hourly` from ClickHouse's
   `system.query_log`, as `tests/triage.rs` does for the 60-Window
   strips. Seven for the narrowed day against four for the slow one and
   two for one Matrix; 1,440 Matrices would be 2,880.
   `a_mesh_whose_pairs_are_nearly_all_healthy_is_read_a_pair_at_a_time`
   is the case the narrowing exists for: thirty Pairs, one of them bad.
4. The days are scripted from a table in the module doc and the expected
   Episodes are written out there.

**Cost.** On the same test mesh and the same test ClickHouse as ticket 01,
with all 1,440 Windows of the day stored:

| Day | Pairs | Pairs read | Slow | Narrowed |
|-----|-------|-----------|------|----------|
| 3 Metros, four Pairs bad | 6 | 4 | 744 ms | 644 ms |
| 6 Metros, one Pair bad | 30 | 1 | 3.23 s | 617 ms |

The saving is in the second pass, whose work is Pairs × Windows, so it
grows with the Mesh: six Pairs of which four are bad is nearly the worst
case, thirty Pairs of which one is bad is nearer a real morning. What is
left in the narrowed read is flat in the Pairs: one scan of the day and
two Baseline merges, both aggregated in ClickHouse.

**Mutation checks** (each made the named test fail, then was restored):
the loss condition dropped (five tests, the equivalence among them); the
latency-drift condition dropped (three tests); the undelivered-Window
condition dropped (`a_pair_whose_source_delivered_nothing_is_still_let_through`);
the loss span's look-back before the range dropped
(`loss_before_the_range_...`); the Rebuild condition dropped
(`a_pair_whose_baseline_restarted_at_a_rebuild_...`); the
nothing-to-bound-with condition dropped (`a_pair_with_no_baseline_...`).

**Where a Pair is let through rather than risk dropping it**

- **A Rebuild of either Probe** in the range or the seven days before it.
  A Rebuild restarts the Pair's Baseline, so the bound above (which is
  taken over those seven days as a whole) is not a bound on it. Narrowing
  the merges per Rebuild would cost a merge each; Rebuilds are rare, so
  the Pair is simply read.
- **A source that missed a Window** of the range: all its Pairs. A Stale
  Window is quiet inside a Pair Episode (ticket 01), so nothing comes of
  it today and the equivalence test cannot see this condition at all —
  it is asserted through `pairs_read`. It is kept because what a Stale
  Window means is ticket 03's to decide, and this pass should not have a
  say in it. It is also the condition that costs the most on a Controller
  with gaps in its history: a source that missed one Window has all its
  Pairs read for the whole day.
- **A Pair with no answered Ping in the six shared days** but some in the
  seven: there is nothing to bound its Baseline with, so it is read.

**Not done, and why**

- Probe-wide, Host-suspect and Stale Episodes: ticket 03, as before. The
  narrowing is already conservative about Stale Windows (above), so it
  should not need widening for them.
- The bound is taken from the *six days every Baseline of the range
  shares*, which is `thresholds.baseline_days` less the range's own day.
  With a one-day Baseline those days shrink to a single Window, so the
  bound becomes very loose and nearly every Pair is let through: correct,
  and slow. Nobody runs a one-day Baseline, so it is left as is.
- `cargo clippy --workspace --all-targets --locked -- -D warnings` is
  clean for everything this ticket touches, but the **two failures that
  predate this work are still there**: `doc_lazy_continuation` on the
  module doc of `src/matrix.rs` (lines 75-79) and `unnecessary_cast` in
  `tests/loss_span.rs:295`. Neither is touched here (the change to
  `matrix.rs` is `bucket_p50_ms`, far from those lines). `cargo fmt
  --check` likewise still fails where it did before; every file this
  ticket touches is formatted.

**Notes for later**

- The narrowing returns buckets, not milliseconds, so the first pass and
  the Matrix cannot drift apart on the p50's arithmetic. If a fourth
  protocol arrives (the STAMP work), it needs nothing here: the loss span
  is read from `thresholds.loss_windows(protocol)`.
- If the Stale condition ever proves too wide in the field, the narrow
  version is per Pair rather than per source — but it needs ticket 03 to
  say what a Stale Window is worth first.
