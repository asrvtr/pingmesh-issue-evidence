# 16: Triage view

**What to build:** A Triage view that shows what's wrong now, exceptions first, for the selected Mesh and protocol.
- A large count of Problems, the Pair counts by state, and a thumbnail of the whole Matrix.
- The list of Problems, worst first. Non-Healthy Pairs are grouped into Problems:
  - a **Probe Problem** when 30% or more of a Probe's Pairs are bad, saying whether it's inbound, outbound or both;
  - a **Host-suspect Problem** for a Host-suspect Probe's remaining bad outbound Pairs, saying this may be the host;
  - a **Stale Problem** for a Stale Probe, saying its row is unknown;
  - a **Pair Problem** for any other bad Pair, merged with its reverse when both are bad, with the kind (latency drift, loss, Unreachable).
- Each Problem shows how long it has lasted and a timeline of the worst state per Window over the last 60 Windows.
- Each Problem expands to its Pairs: p50, Baseline, drift, loss and state.
- The same Problem model is available as JSON.

Visual reference: Triage view (B) of the UI prototype on branch `prototype/pingmesh-ui-concepts`, in the Vultr theme.

**Blocked by:** 02 (Stale state and gap fill), 03 (Baseline and Degraded colouring), 09 (Host-suspect).

**Status:** resolved

- [x] Scripted Windows where one Probe has all its Pairs Degraded produce one Probe Problem, not one Problem per Pair.
- [x] A Problem whose Pairs are bad only inbound says "inbound only".
- [x] A Host-suspect Probe's bad outbound Pairs are grouped into one Host-suspect Problem.
- [x] A one-way bad Pair is a Pair Problem marked one-way; when the reverse is also bad, both are one Problem.
- [x] A Stale Probe is its own Problem, and its Pairs aren't counted as bad.
- [x] Problems are ordered Unreachable, then red, then yellow, then Stale.
- [x] Each Problem's timeline and "for N min" match the Windows in ClickHouse.
- [x] The HTML and the JSON show the same Problems.

## Answer

Controller-only change. Tests at Seam 2 (fake Agents, manual clock, real ClickHouse), through the JSON and the HTML: `crates/controller/tests/triage.rs`. I rendered the page with Playwright at deviceScaleFactor 1 against 33 Metros (a sick Probe, a Host-suspect Probe, a two-way Unreachable Pair, a one-way loss, a yellow Pair, a Stale Probe) and looked at it, collapsed and expanded.

**What was built**
- **Model** (`src/problems.rs`): `GET /api/problems?family&protocol&window|at` returns `Problems`: `count`, `pair_counts`, a `thumbnail` (a tone per Matrix cell), `timeline_start` and `problems` worst first. The module doc has the JSON shape and every rule. Derived from `matrix_at`, so states cannot differ from the Matrix.
  - Each bad Pair (Unreachable, yellow, red) is in exactly one Problem, claimed in this order:
    1. **Probe Problem**: 30% or more of the Probe's Pairs bad (the Map's sick rule). `flow` is inbound, outbound or both, `counts` the bad and total Pairs each way. A Pair between two sick Probes goes to the one with more bad Pairs. A Host-suspect Probe carries `host_suspect` (its steal).
    2. **Host-suspect Problem**: a Host-suspect Probe's remaining bad outbound Pairs.
    3. **Pair Problem**: any other bad Pair, merged with its reverse when that is bad too (`one_way`), with a `cause` (`unreachable`, `loss`, `latency_drift`, `loss_and_latency_drift`).
    4. **Stale Problem**: a Probe whose row is Stale (`unknown_pairs`); no Pairs listed. A Stale Probe's inbound Pairs are measured by the others and count normally, so a down VM gives a Stale Problem and an inbound Probe Problem.
  - Order: Unreachable, red, yellow, Stale; then more Pairs first.
  - `timeline` has 60 entries (`null` where nothing was measured). `lasted_windows` is the run of bad Windows (Stale ones for a Stale Problem) up to the shown Window; `lasted_at_least` is true when that fills the timeline ("for more than 60 min").
- **Batched timeline** (`src/timeline.rs`, `Controller::span_states`): the states of the Problems' Pairs over 60 Windows in one pass instead of 60 `matrix_at` calls.
  - It reads the Pairs' rows for the span (and the Payload loss lead-in) and the first 59 minutes of the Baseline's 7 days in one query, the received Windows in one, the Rebuilds in one. It does one rollup-aware Baseline merge for the 7 days before the first Window (plus one per Rebuild that cuts a span short).
  - Each Window's Baseline is that merge slid forward: add the Window that entered, subtract the one that left. It is judged by `MatrixCell::of_pair`, the Matrix's own function.
  - Cost: Problems add 2 reads of `windows`/`windows_hourly` over one Matrix's 2 (measured from ClickHouse's query log), where 60 Matrices would be 120. The row volume is proportional to the Problems' Pairs (about 120 rows each); a Probe Problem on a 33-Metro mesh moves about 8,000 rows. If that ever matters, the removal-side rows could be summed in ClickHouse.
  - Not `transitions`: that table is Primary-only, has no Degraded level, and records what was seen when each Window became current.
- **Page** (`src/problems_html.rs`): `GET /triage`. Left: the big Problem count, the Pair counts by state (chip and number), a Matrix thumbnail (bad and Stale cells link to the Pair page; glyphs, a hatch for Stale, titles and screen-reader text). Right: one `<details>` per Problem (no script) with the chip, title, "for N min", the explanation, the 60-Window strip (glyph, title and a screen-reader summary per Window, not colour alone) and a table of its Pairs (p50, Baseline, drift, loss, state, link to `/pair`), plus a link to the Probe on the Map. The Window bar, live refresh, and the Mesh and protocol switches work as on the Matrix.
- **Shared files** (additive): `lib.rs` (modules, route), `probes_page.rs` (a Triage entry in `view_switch_for`, between Map and Probes), `theme.css` (a Triage section appended). `map.rs`, `html.rs` and test support are untouched.

**Tests, by criterion** (all in `tests/triage.rs`; the JSON hand-worked scenarios are described at the top of the file)
1. One Probe all red gives one Probe Problem: `one_probe_degraded_on_all_its_pairs_is_one_probe_problem_not_one_per_pair`.
2. Inbound only / outbound only: `a_probe_whose_pairs_are_bad_only_inbound_says_inbound_only_and_only_outbound_says_outbound_only`.
3. Host-suspect: `a_host_suspect_probes_bad_outbound_pairs_are_one_host_suspect_problem` and `..._that_is_also_sick_is_a_probe_problem_marked_host_suspect`.
4. One-way and merged Pair Problems, with causes: `a_one_way_bad_pair_is_a_pair_problem_marked_one_way_and_a_bad_reverse_joins_it`.
5. Stale: `a_stale_probe_is_its_own_problem_and_its_pairs_are_not_counted_as_bad` and `a_stale_probe_that_others_cannot_reach_...`.
6. Order: `problems_are_ordered_unreachable_then_red_then_yellow_then_stale_and_the_bigger_first`.
7. Timelines and "for N min" (hand-worked letters, gaps, a stale run, the stored Window count): `each_problems_timeline_and_duration_are_...`, `a_problem_that_has_lasted_the_whole_timeline_says_at_least`.
8. HTML and JSON agree (order, kinds, severities, Pairs, 60 tones, thumbnail, counts, words, no script or external URL): `the_page_lists_the_same_problems_as_the_json_with_their_timelines_and_pairs`; also `the_view_switch_links_every_view_and_triage_keeps_...`, `with_nothing_wrong_the_page_says_so`.
- **Equality with `matrix_at`** (the batched path is proven, not assumed): `assert_timelines_equal_the_matrix` compares every Problem's 60 timeline entries with the Matrix JSON of each of the 60 Windows, in the tests above and in: `the_baseline_slides_over_the_timeline_exactly_as_the_matrix_judges_each_window` (hand-worked flip from red to healthy as 7-day-old Windows leave), `a_rebuild_inside_the_timeline_...`, `a_rebuild_older_than_a_day_...` (the narrowed span), `payload_loss_is_summed_over_the_trailing_windows_...` (hand-worked letters).
- **Cost:** `the_sixty_window_timelines_cost_a_few_queries_not_sixty_matrices` counts the reads from ClickHouse's `system.query_log`.
- Mutation checks (each made a test fail, then was restored): no slide-out subtraction; no slide-in addition; no Payload loss span; Rebuilds ignored; the 24 h rule dropped; the narrowed span ignored; only the source's Rebuild; HTML timeline reversed; "inbound only" wording; thumbnail Healthy cells as links.

**Notes for later**
- A Problem's Pairs for the timeline are the Pairs it holds *now*; a Pair that was bad earlier and is Healthy now is in no Problem.
- Navigation from the Matrix: the view switch has Triage; the Matrix cells still open the Pair panel.
