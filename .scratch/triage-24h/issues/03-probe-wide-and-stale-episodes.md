# 03: Group a day's Metro-wide trouble into one Episode, not one per Pair

**What to build:** the day range groups Pairs the way the Now range does, so a
Metro that went bad to everything for ten minutes is one Episode rather than
sixty.

The Now range claims each bad Pair for exactly one Problem, in a fixed order:
a Probe with 30% or more of its Pairs bad takes them, then a Host-suspect
Probe's remaining bad outbound Pairs, then whatever is left is its own Pair
Problem, and a Probe whose row is unknown is its own Problem. The day range
applies the same order, but Window by Window, because a Pair can be bad on its
own in the morning and part of a Metro-wide event in the afternoon. It belongs
to each Episode for the Windows it belongs to, and is counted twice in
neither.

A Probe whose row is unknown for part of the day is its own Episode, and its
Pairs are not counted as bad for those Windows, as in the Now range.

**Blocked by:** 01.

**Status:** resolved

- [x] A Metro bad to everything for part of the day is one Episode saying how many Pairs and which way, not one Episode per Pair.
- [x] A Pair bad alone in one part of the day and part of a Metro-wide event in another appears in both Episodes, each for its own Windows, and its Windows are not counted twice.
- [x] A Probe suspected of being the host has its remaining bad outbound Pairs in one Episode that says so.
- [x] A Probe whose row is unknown for part of the day is its own Episode, and its Pairs are not counted as bad for those Windows.
- [x] Each Episode's score counts each of its Windows once, whichever subject claimed the Pair.

## Answer

Controller-only change, additive: the day range's Episodes are built from a
**per-Window claim** instead of one Pair at a time, so a Window's bad Pairs
are shared out between Probe, Host-suspect, Pair and Stale subjects in the
Now range's order. A `stale_weight` joins `[triage]`. The Now range is
untouched (`tests/triage.rs` passes unchanged), and so is the narrowing.

Tests at Seam 2 (fake Agents, a manual clock, real ClickHouse), through the
JSON and the HTML: `crates/controller/tests/triage_probe_episodes.rs`. Its
module doc holds the scripted day, worked out by hand.

**What was built**

- **Claiming, Window by Window** (`src/episodes.rs`). For each of the 1,440
  Windows the bad Pairs are claimed in the Now range's order, and a Pair is
  claimed by exactly one subject in each Window:
  1. a Probe with `problems::SICK_PERCENT` (30%) or more of its Pairs bad
     takes them, both directions, the sickest Probe first;
  2. a Host-suspect Probe's remaining bad outbound Pairs;
  3. every bad Pair left is its own subject, as in ticket 01;
  4. a Probe whose row is unknown is a Stale subject.
  The 30% rule's denominator is the Mesh's Pairs from the shown Window's
  Matrix, so it is unaffected by the narrowing: a Pair the first pass
  dropped cannot be bad, so it is missing from neither side of the test.
- **An Episode of a subject** is then the same run of Windows ticket 01
  built, over the Windows the subject claimed something in: quiet stretches
  shorter than `triage.episode_gap_windows` merge the run, a Window scores
  its state's weight **once**, and the score is the sum. A Pair bad alone in
  the morning and part of a Metro-wide event in the afternoon is in a Pair
  Episode and in a Probe Episode, each for its own Windows, and in neither
  twice.
- **`Episode` gained** `probe`, `flow` (Probe Episodes: inbound, outbound or
  both, over the whole Episode), `pairs` (the distinct Pairs it covers, or a
  Stale Probe's outbound Pairs, which are the ones its row leaves unknown)
  and `window_counts.stale`; `source` and `destination` are now `null` on a
  Probe, Host-suspect or Stale Episode. `kind` gained `probe`,
  `host_suspect` and `stale`, and the id carries the subject
  (`probe:sjc@1766096400`).
- **The Stale weight** (`src/config.rs`): `triage.stale_weight`, default 2,
  on the Stale **Probe** Episode. A Stale Window stays quiet inside a Pair
  Episode, as ticket 01 decided and the spec's amendment records: it scores
  nothing and counts towards the gap.
- **Host-suspect per Window** (`src/health.rs`,
  `Controller::host_suspects_over`): one query over `probe_health` for the
  whole range, so the Now range's Host-suspect rule can be applied to each
  Window rather than only the shown one.
- **The page** (`src/episodes_html.rs`): each Episode says in words what it
  is about — "sjc: 4 Pairs bad" with "outbound only", "nyc: 2 outbound
  Pairs bad, Host-suspect", "lhr is Stale" with the Pairs its row leaves
  unknown — and carries `data-kind`, `data-probe`, `data-pairs` and
  `data-flow`. A Probe Episode links to the Probe on the Map at the Window
  it started in, as a Pair Episode links to the Pair page. Still no script,
  no external URL and nothing said by colour alone.

**Tests, by criterion** (all in `tests/triage_probe_episodes.rs`)

1. A Metro bad to everything is one Episode:
   `a_metro_bad_to_everything_is_one_episode_not_one_per_pair` — `sjc`
   Unreachable to all four for ten Windows is one `probe:sjc` Episode of
   4 Pairs, flow `outbound`, score 100; no Pair Episode of any of those
   four Pairs touches those Windows, and exactly one Episode covers the
   stretch. Checked against the Matrix Window by Window
   (`assert_probe_episode_follows_the_matrix`: the worst bad cell of the
   Probe's row and column in each Window gives the score and the severity,
   and the Windows either side hold nothing bad, so the run is maximal).
2. In both, counted twice in neither:
   `a_pair_bad_alone_and_then_in_a_metro_wide_event_is_in_both_and_counted_once`
   — `sjc>ams` is yellow alone for twenty Windows (one Pair Episode,
   20 x 1 = 20) and Unreachable inside `sjc`'s event (the Probe Episode).
   The Probe Episode scores 10 Windows x 10 = **100**, not 4 Pairs x 10
   Windows x 10 = 400, and the day's six Episodes add to 229, the
   arithmetic of the module doc.
3. Host-suspect: `a_host_suspect_probes_remaining_bad_outbound_pairs_are_one_episode`
   — `nyc` steals 35% and is yellow to two of its eight Pairs, under the
   30% that would make it sick, so one `host_suspect:nyc` Episode of
   2 Pairs holds them and neither Pair is its own Episode.
4. A Stale row: `a_probe_whose_row_is_unknown_is_its_own_episode_and_its_pairs_are_not_bad`
   — `lhr` delivers nothing for ten Windows: one `stale:lhr` Episode,
   severity `stale`, 4 unknown Pairs, score 10 x 2 = 20. The Matrix shows
   its row `ssss` and its column still measured, and no Episode of any kind
   holds an `lhr`-outbound Pair there.
   `a_stale_window_stays_quiet_inside_a_pair_episode_and_counts_towards_the_gap`
   is the other half: `fra`'s two missing Windows fall inside an
   Unreachable run of `fra>sjc`, score nothing, keep the run one Episode of
   ten Windows, and are a `stale:fra` Episode of their own.
5. Each Window counted once: the arithmetic of 2 above, and
   `the_day_lists_every_kind_of_episode_worst_first_and_the_page_agrees`,
   which asserts the whole day's order and scores (100, 80, 20, 20, 5, 4)
   and that the page lists the same Episodes in the same order, each saying
   its kind in words.

Also `the_stale_weight_is_configurable` (the Stale Episodes move and
nothing else does), `the_narrowed_read_and_the_slow_read_give_the_same_episodes`
(the equivalence, on this day too), and
`the_stale_weight_defaults_to_two_and_can_be_set_on_its_own` in
`tests/config.rs`.

**Mutation checks** (each made the named tests fail, then was restored):
the claiming order reversed, Pairs claimed before Probes (criteria 1, 2, 3
and the day's order all fail); the claim left unexclusive, so a Pair can be
in a Probe Episode and a Pair Episode for the same Window (criterion 2
fails); a Stale Pair counted as bad (criterion 4 fails); the 30% rule
dropped, so any bad Pair makes its Probe sick (criteria 1, 2 and 3 fail);
the known-span rule below dropped (ticket 01's five day-range tests fail,
which is what the rule is for).

**A decision the ticket did not settle: when a Window is *unknown*.** The
Now range calls a Pair Stale when this Controller has no Window from its
source, whatever the reason. Applied to a whole day without more, every
Probe gets a Stale Episode covering the Windows before this Controller's
history of it begins — on the day the Controller is installed, a 1,440-
Window Episode per Probe, outscoring every real fault and burying exactly
what the range is for. That is the swamping ticket 01 ruled out for Pair
Episodes, arriving by the other door. So a Probe's row can be **unknown**
only from the first Window of the range it delivered onwards, or from the
range's start when it delivered a Window in the 24 hours before it (one
cheap query on `received_windows`, `Controller::delivered_before`). A Probe
that goes silent at 14:00 and is still silent now has an ongoing Stale
Episode, which is the case a shift handover needs. A Probe that delivered
nothing in the range *and* nothing in the day before it has no Stale
Episode here; the Now range still shows it as a Stale Problem.

**Ticket 02's undelivered-Window condition: now observable, not narrowed.**
The narrowing lets through every Pair of a source that missed any Window of
the range — its widest condition, and the one ticket 02 could only assert
through `pairs_read`, because a Stale Window was quiet everywhere. It is
observable now: `a_pair_whose_source_delivered_nothing_is_still_let_through`
in `tests/triage_narrowing.rs` asserts the `stale:fra` Episode its gap
produces, both ways, as well as `pairs_read`.

It was **not** narrowed. The argument that it could be is: a Window a
source did not deliver carries no row, so it can make no Pair Unreachable
or Degraded; a Pair with no lost Ping anywhere cannot be bad by loss however
the loss span is sliced; and the Baseline bound is taken over the Pings that
are actually there, so a gap does not loosen it. The Stale Episodes
themselves come from the delivery receipts, which are read for every Probe
whatever the narrowing did, so they do not need it either. But that is an
argument, not the both-ways proof this ticket is asked for, and the cost of
being wrong is a silently lost outage rather than a slow page. Narrowing it
is a ticket of its own, whose test is a day of gaps judged both ways.

**Two Metros is a Probe Episode.** In a Mesh of two Metros one bad Pair is
half of each Probe's Pairs, so the 30% rule makes the Probe sick and the
Episode is the Probe's, not the Pair's. That is the Now range's rule applied
faithfully, but it changes what two of ticket 02's two-Metro days list:
`loss_before_the_range_that_colours_windows_inside_it_is_still_found` and
`a_pair_whose_baseline_restarted_at_a_rebuild_is_still_let_through` now look
the Episode up by subject (`probe:ams`) rather than by Pair. Every figure
those tests assert — start, Windows, score, severity — is unchanged, and so
is the module doc's arithmetic.

**Not done, and why**

- The day strip per Episode, the Episode's Pairs with their figures, and
  landing the Pair page on the worst Window: ticket 04. A Probe Episode's
  JSON says how many Pairs it covers but not which; the strip is where
  listing them belongs.
- Narrowing ticket 02's undelivered-Window condition: above.
- `GLOSSARY.md` has no **Episode** entry; neither ticket 01 nor 02 added
  one, and adding it now would be a shared-file change on a branch about to
  be reviewed beside the STAMP one. It belongs with the feature's merge.
- `cargo clippy --workspace --all-targets --locked -- -D warnings` is clean
  for everything this ticket touches, but the **two failures that predate
  this work are still there**: `doc_lazy_continuation` on the module doc of
  `src/matrix.rs` (lines 75-79) and `unnecessary_cast` in
  `tests/loss_span.rs:295`. Neither file is touched here. `cargo fmt
  --check` likewise still fails where it did before; every file this ticket
  touches is formatted. Note for whoever comes next: `rustfmt` on an
  integration test follows its `mod support;` into
  `tests/support/mod.rs`, which is one of the files that was already
  unformatted, so its reformatting was reverted by hand here.
