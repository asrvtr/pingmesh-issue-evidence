# 04: See the shape of a day's Episode, and get from it to the Pair page

**What to build:** each Episode draws the whole day, so one long outage looks
different from forty flaps, and following a Pair out of an Episode lands on
the trouble rather than on now.

The Now range draws 60 Windows per Problem, one mark each. A day is 1,440,
which is too many marks to read and too many to draw, so the day is drawn at a
coarser grain with the worst state in each slot winning, and a slot that was
never measured looking different from one that was Healthy. The strip has to
be legible without colour and has to say, to a screen reader, what it shows.

Opening an Episode lists its Pairs with the same figures the Now range gives.
Following one goes to that Pair with the Window bar set to where the Episode
was at its worst, so the Pair page opens on the trouble instead of on a Pair
that has been Healthy for six hours.

**Blocked by:** 01.

**Status:** resolved

- [x] An Episode that was bad all day and one that flapped all day are told apart by their strips.
- [x] A stretch that was never measured is shown differently from a stretch that was Healthy.
- [x] The worst state in a slot is the one shown, and a single bad Window inside a quiet slot is not lost.
- [x] The strip carries the same meaning without colour, and reads as a sentence to a screen reader.
- [x] Opening an Episode lists its Pairs with the same figures the Now range gives for a Problem's Pairs.
- [x] Following a Pair out of an Episode opens it at the Episode's worst Window, not at now.

## Answer

Controller-only change, additive. Each listed Episode now carries `worst`,
`strip` and `members`; the page draws the strip, lists the Pairs and links
to the Pair page at the worst Window. The Now range is untouched
(`tests/triage.rs` passes unchanged and its page is built by the same
`pair_table`), and so are the narrowing and the claiming.

Tests at Seam 2 (fake Agents, a manual clock, real ClickHouse), through the
JSON and the HTML: `crates/controller/tests/triage_day_strip.rs`. Its module
doc holds the scripted day (five Metros, eight Episodes), every slot worked
out by hand from the Window index.

**What was built**

- **The grain** (`src/episodes.rs`): the day is **96 slots of 15 Windows**.
  Fifteen minutes is the finest that still reads as a strip (96 marks fit
  the width the Now range gives 60) and the coarsest at which a two-minute
  flap and an hour-long outage still look different. The slot's `state` is
  the worst of its Windows, so one bad Window inside a quiet slot is not
  lost; the slot also says `claimed`, how many of its 15 Windows the Episode
  holds. Worst-state alone cannot tell "bad all day" from "flapped all day"
  (every slot of both is bad), so the count is what does.
- **Slot states**, least to most severe: `unmeasured` (nothing was measured:
  the source delivered but holds no row for the Pair, or a Stale Probe had
  not begun), `healthy`, `stale` (the source delivered nothing), `elsewhere`
  (a Pair of the Episode was bad but another Episode counted it, a
  Probe-wide event or another run of the same subject), `yellow`, `red`,
  `unreachable`. The slot of an Episode that holds any of its Windows shows
  the worst of those; otherwise the worst of the rest. `elsewhere` is there
  because showing a Pair that was Unreachable inside a Metro-wide event as
  Healthy would be wrong, and showing it Unreachable would count it twice.
  The strip is computed from the Episode's own Pairs, which were all bad at
  some point and so were judged by the narrowing too: it is the same
  narrowed or not.
- **`worst`**: the first Window with the worst state the Episode reached
  and, among those, the most Pairs, so it does not move while an Episode
  goes on.
- **`members`**: the Episode's Pairs, worst first, built by the Now range's
  own `problem_pair` and `sort_pairs` from the same cells `span_states`
  gives (the Matrix's), as of `worst`. Empty for a Stale Probe Episode, as
  the Now range lists no Pairs for a Stale Problem. A Probe Episode's JSON
  now says which Pairs, not just how many.
- **Page** (`src/episodes_html.rs`, `theme.css`): the strip sits in the
  summary under the Episode, like the Now range's. Every mark has a glyph
  (hidden from a screen reader, the title and sentence say it), a title
  ("2026-... 03:00 UTC, 15 min: Degraded (yellow) in 6 of 15 Windows"),
  `data-state`, `data-coverage` and `data-claimed`; **filled** means the
  Episode held the whole slot, **outlined** only part of it (a shape, not
  just a colour; the key is printed above the list). An unmeasured slot is a
  dashed outline with a dash glyph, not a faded Healthy mark; `elsewhere` is
  dotted with an arrow. A screen reader gets one sentence per strip, newest
  run first, in the Now range's voice: "Past 24 hours in slots of 15
  minutes, the worst state in each: Healthy for the last 65 slots, before
  that Degraded (yellow) in part of each slot for 2 slots, ... The Episode
  holds 20 of 1440 Windows." No script, no external URL.
- **Opening an Episode** lists its Pairs in the Now range's table (`pair_table`
  was made shared; the Now range's output is unchanged): p50, Baseline,
  drift, loss, state.
- **Following a Pair** goes to `/pair?...&window=<worst>`, as does the Probe
  Episode's link to the Map. Ticket 01 linked to the start Window; that
  wording ("at the Window it started in") is replaced by "at the Window it
  was worst in".
- `src/problems.rs`: `problem_pair` and `sort_pairs` are `pub(crate)`.

**Tests, by criterion** (all in `tests/triage_day_strip.rs`)

1. Bad all day against flapped all day:
   `an_episode_bad_all_day_and_one_that_flapped_all_day_are_told_apart_by_their_strips`.
   `ams>lhr` Unreachable in all 1,440 Windows (14,400) and `fra>nyc`
   yellow 2 Windows in 5 (one Episode of 1,437 Windows, 576 yellow, 861
   quiet, score 576): both have 96 `unreachable` / `yellow` slots, told
   apart by `claimed` 15 against 6 in every slot, by `whole` / `part` and
   the title on every mark, and by the sentence ("throughout" against "in
   part of each slot"). The Matrix agrees Window by Window in the first, a
   middle and the last slot.
2. Never measured against Healthy:
   `a_stretch_that_was_never_measured_is_shown_differently_from_one_that_was_healthy`.
   `lhr>nyc` has no row for 240 Windows (slots 0..=15 `unmeasured`; the
   Matrix says `no_data` for each), is Healthy after, Stale where `lhr`
   delivered nothing (slots 22..=25), and the page gives each its own class,
   glyph and words.
3. Worst wins:
   `the_worst_state_in_a_slot_is_the_one_shown_and_a_single_bad_window_is_not_lost`.
   `ams>sjc` is yellow in one Window of one slot (1 of 15, the other 14
   Healthy on the Matrix); `nyc>lhr`'s slot 51 holds ten yellow Windows and
   four red and shows red; `sjc>ams`'s slot 69 is bad on the Matrix but held
   by `probe:sjc`, so `elsewhere` with 0 claimed.
4. Without colour, as a sentence:
   `the_strip_says_the_same_without_colour_and_reads_as_a_sentence` (every
   mark of every Episode has a glyph, a title and a state; no two states
   share a glyph; the full sentence for `lhr>nyc` is asserted word for word).
5. Its Pairs, with the Now range's figures:
   `opening_an_episode_lists_its_pairs_with_the_figures_the_now_range_gives`.
   `probe:sjc`'s `members` equal the Now range's `probe:sjc` Problem `pairs`
   at the worst Window exactly (`/api/problems?window=<worst>`), as do
   `pair:nyc>lhr`'s, and are checked against the Matrix cell; the page's
   table equals the Now range's page's table cell for cell.
6. At the worst Window:
   `following_a_pair_out_of_an_episode_opens_it_at_the_episodes_worst_window`.
   `nyc>lhr` started at -700 and was worst at -680, found by reading the
   Matrix, not the script; every Pair link of every Episode ends in
   `&window=<worst>`, the Probe Episode's Map link too, and the Pair page
   opened there gives the red cell at -680 where now it is Healthy.

The both-ways equivalence is `the_narrowed_read_and_the_slow_read_draw_the_same_strips_and_list_the_same_pairs`
(whole `episodes` arrays, strips and members included, equal; 12 of the 20
Pairs read narrowed, worked out by hand, against 20). The day's scores and order are asserted against
the arithmetic in the module doc (14,400, 576, 120, 70, 23, 20, 20, 1).

**Test-first, candidly.** The implementation was written *before* the tests
this time. To get a real red I then put the pre-ticket sources back, ran the
new file, and watched all seven fail, then restored the implementation. They
failed for the right reason (the `slot_windows`, `strip`, `worst` and
`members` fields did not exist) but each stopped at the first missing field,
so the scripted day's own arithmetic (scores, ids, window counts) was not
exercised red; it was checked when the implementation went green, and the
two tests that failed then were wrong expectations of mine, not of the code
(the Probe Episode's slots 67 and 68 are `elsewhere`, because `sjc>ams` was
bad there and counted in its own Episode; the Pair JSON nests the cell under
`forward`). So criteria 1 to 6 were all watched red only in the sense of "the
feature is absent".

**Mutation checks** (each made the named tests fail, then was restored):
a slot showing its *best* claimed state instead of its worst (the worst-wins
test and the sentence/glyph test); an unmeasured slot rendered as Healthy
(the unmeasured test and the glyph test); links opening at the Episode's
*start* instead of its worst (`following_a_pair_out...` only); a slot always
claiming all 15 of its Windows (bad all day against flapped, and three
more); the worst Window taken as the Episode's first (the Pairs and the
links tests); a Pair counted in another Episode shown as Healthy (the worst
and the sentence tests).

**Not done / for later**
- The page was not looked at in a browser, unlike ticket 16's, so the CSS
  (filled against outlined, the dashed and dotted marks, 96 marks in the
  summary width) is untested by eye; the tests read the markup, not the
  pixels.
- The slot is a constant (`SLOT_WINDOWS`, 15), not config. The strip is read
  in clock-free slots counted from the range's start, so slot edges are not
  on the quarter hour unless the shown Window is.
- A Pair in a Probe Episode that was not bad at its worst Window is listed
  with the state it had then (Healthy), as the Pair page will show it.
- `members` and `strip` are built only for the Episodes listed, not those
  counted in `more`.
