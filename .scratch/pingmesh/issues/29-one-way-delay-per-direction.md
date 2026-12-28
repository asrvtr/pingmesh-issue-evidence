# 29: Each direction of a Pair has its own delay, and its own history

**What to build:** a Pair's delay is recorded separately for each direction, so an engineer can see that one direction changed while the other did not.

A STAMP Ping is stamped at both ends, so one Ping yields a Forward delay and a Reverse delay as well as a round trip. Both are kept as full histograms in the same form as the round-trip one, so they merge correctly into the hourly rollups and can be compared across days — a summary of percentiles would not (spec, user story 50).

What this ticket shows is **variation**: how each direction's delay has moved against itself over time. That is unaffected by how well the two Probes' clocks agree, because any disagreement between them shifts slowly and shifts both readings of a direction together. So a step in the Forward delay that does not appear in the Reverse delay is a real change in the Forward path, and can be shown without qualification on any Pair, however short.

No absolute one-way figure is published yet. The two directions' readings are pulled in opposite directions by any clock disagreement, and only their sum is trustworthy on its own; making the absolute number defensible is the next ticket (ADR-0015). What is published here needs no such care.

Nothing is coloured by any of this. A STAMP cell keeps its corrected round-trip colouring; the per-direction history is evidence on the Pair page.

**Blocked by:** 27 (Probes answer each other's STAMP Pings).

**Status:** resolved

- [x] A Pair's Window carries a Forward and a Reverse delay histogram next to its round-trip one, and each is a full histogram, not a set of percentiles.
- [x] Against a stand-in Session-Reflector with chosen timestamps, the Forward and Reverse delays come out as set, and the two sum to the corrected round-trip time.
- [x] A delay added in one direction only moves that direction's history and leaves the other's flat.
- [x] The two histograms merge into the hourly rollups and give the same percentiles there as the one-minute Windows they came from.
- [x] The Pair page shows each direction's delay over time, and says plainly that these are relative movements rather than absolute one-way latencies.
- [x] Pair states, colours and Transitions are unchanged.

## Answer

- **What an engineer can now see.** On the Pair page, under each STAMP chart,
  a second chart of **how each direction's delay has moved**: Forward as a
  solid line and Reverse as a dashed one, each as a change in ms against its
  *own* Baseline, with the change now in the caption ("Forward ams → fra
  (solid) +30.0 ms now; Reverse fra → ams (dashed) +0.0 ms now"). Under it,
  in the figure and not in a footnote, the plain statement that these are
  relative movements, not absolute one-way latencies, and why. Both Pairs on
  the page (this one and its reverse) get one, each from its own source
  Probe's readings.
- **Variation only, enforced by the model and not by the wording.**
  `HistoryPoint::one_way` carries `forward_change_ms` and `reverse_change_ms`
  and nothing else; the Baseline a change is measured from is computed and
  thrown away, never serialised. A mutation that published the reading
  instead of the change fails the Pair page test, and the page test also
  asserts that none of the readings' own values appears anywhere in the HTML.
  The absolute figure is ticket 30's, gated; nothing here can leak it early.
- **The arithmetic** (`crates/agent/src/stamp.rs`, `one_way`): with T1 this
  Probe's wall-clock send time and T4 = T1 + the monotonic round trip,
  `forward = T2 - T1` and `reverse = T4 - T3`, in integer nanoseconds. They
  sum to `round_trip - (T3 - T2)`, the corrected round-trip time, *exactly*,
  because both are made of the same two decoded timestamps. T4 is taken off
  the monotonic clock, as the round trip already was, so a step of the wall
  clock mid-flight cannot become a delay. `corrected_rtt` was refactored onto
  the same two helpers so the two cannot disagree about when a reflector is
  believable; its four existing tests are untouched and pass.
- **No reading from an unbelievable reflector.** Where `corrected_rtt` falls
  back to the round trip as measured (T3 before T2, or more handling than the
  round trip, or unreadable timestamps) there is no direction reading either:
  that Ping is in the round-trip histogram and in neither direction's. So the
  two direction histograms always count the **same** Pings, at most `answered`
  of them. The Controller enforces exactly that (refuses the export whole
  otherwise, as it does a malformed round-trip histogram).
- **A decision worth knowing about: negative readings.** A direction reads
  `delay ± clock offset`, which is below zero when the clocks disagree by more
  than the path's delay (a 1 ms path against a 4 ms offset). A histogram of
  delays has no bucket for that. The reading is counted in the **lowest
  bucket** (as the last bucket takes everything above its edge), not dropped,
  because dropping would leave the two histograms counting different Pings and
  would bias the one that survived. The cost is that movement below 100 µs
  (including below zero) cannot be seen; the page's note says so. That is the
  short-path case ADR-0015 already says ticket 30 will mostly withhold, and
  the one the Matrix does not need this for.
- **Export format: additive, `FORMAT_VERSION` stays at 2 (ADR-0005).**
  `PairWindow::forward_histogram` and `reverse_histogram` are
  `#[serde(default, skip_serializing_if = "Vec::is_empty")]`, in the
  round-trip histogram's own sparse encoding and bucket edges. An Agent with
  nothing to say (every other protocol, a STAMP Window nothing answered)
  writes the bytes it wrote before: asserted byte for byte, on a STAMP Pair
  and a TCP Pair, by `the_one_way_delay_histograms_are_optional_in_both_directions`,
  and by the two ticket 28 tests that already did the same for `reflected`
  and `direction`, which went red together when the fields were first added
  without the attribute. A Controller of the previous release ignores the two
  fields (no type denies unknown fields) and reads the rest as it always did;
  the test reads a new line through a copy of the ticket 28 shape to show it.
  A newer Controller reads a Window without them as having none. Nothing an
  older reader depends on changes meaning, no field is removed or renamed, no
  bucket edge or encoding moves, so none of ADR-0005's reasons to bump apply;
  a bump would only make the previous Controllers refuse the new Agents.
  Version 1's reader gets empty histograms. The one thing that *is* different
  from tickets 08, 09 and 28 is that these fields are large, which is a
  storage matter and not a compatibility one (below).
- **Storage, measured, and it matches ADR-0015.** The decision was settled and
  is not reopened; this only checks the estimate. In a scratch database on the
  test ClickHouse, 212,400 STAMP rows and 212,400 TCP rows with synthetic
  histograms of ~9 populated buckets each: a TCP row's round-trip histogram
  takes 11.3 B compressed, a STAMP row's three histograms 11.3 + 11.4 + 11.4
  B, i.e. **3.0x a TCP row's histogram bytes**, which is the ADR's "roughly
  three times". The two new columns on 212,400 TCP rows (empty arrays) cost
  7.4 KB each in total, about 0.03 B a row, so the other three protocols pay
  nothing. The synthetic counts are random, so these are worse than real
  peaky histograms will compress; it is a check of the multiplier, not a
  forecast of a live Controller, which the ADR still says to size with
  `system.parts_columns` before a fleet-wide rollout. Nothing here is
  materially worse than the ADR records.
- **The Controller.** `windows` gained `forward_histogram` and
  `reverse_histogram` (`Array(UInt32)`, dense like `histogram`, **empty** rather
  than 468 zeros where there is no reading), `windows_hourly` the same as
  `Array(UInt64)`, each with `ADD COLUMN IF NOT EXISTS` for tables an earlier
  release made. The hourly rollup sums them with `sumForEach` beside the
  round-trip one; a minute with none (another protocol, an older Agent)
  contributes nothing, and ClickHouse is fine with arrays of different length
  in one group (a test hour mixes 468-long and empty minutes).
  `history::merged_one_way` reads them for the Pair page's Baselines through
  the rollups exactly as `merged_histograms` does the round-trip one.
- **A bug the mutations found, and the test it earned.** Mutating
  `merged_one_way` to always read minutes made two *existing* ticket 24 and 28
  Pair page tests fail with a 500, because the minutes-only SQL aliased
  `sumForEach(forward_histogram)` as `forward_histogram` and then filtered on
  `length(forward_histogram)` in the same SELECT, which ClickHouse reads as
  the aggregate. That path is taken only when no hour has been rolled up yet
  (a Controller's first round, or a short span), so no test had walked it.
  Fixed by filtering in an inner SELECT, and the page test now also forgets
  that any hour was rolled up (`TRUNCATE rollup_progress`) and asserts the
  Pair page's JSON is identical when read from minutes alone.
- **Criterion 2, and the substitution recorded.** The criterion asks that
  against a stand-in Session-Reflector with chosen timestamps the two come out
  as set *and sum to the corrected round trip*. Both halves are tested, but
  not both against the stand-in, because a Window carries histograms and not
  Pings:
  - the exact sum, with all four timestamps chosen, is a unit test on
    `one_way` (`stamp::tests::each_direction_comes_out_as_the_timestamps_set_it_and_the_two_sum_to_the_corrected_round_trip`),
    asserted to the nanosecond against `corrected_rtt`;
  - against the real stand-in `Reflector` in a lab, the black-box test
    sets the Forward path to 20 ms, the Reverse path to 10 ms, the reflector's
    clock 3 ms ahead and its handling time to 15 ms, and finds Forward at
    23 ms, Reverse at 7 ms and the corrected round trip at 30 ms (the hold
    taken out), within bounds that allow for the veth and the sleeps. The sum
    there holds only to what a bucket lets a median be known: the range of
    Forward plus the range of Reverse overlaps the round trip's. It is the
    closest honest test a histogram allows, and the exact one sits beside it.
  - "chosen timestamps" in the stand-in are chosen as a clock offset and real
    delays, not as literal T2 and T3 values: with literal values the Reverse
    reading would be whatever the real packet's transit left over, and the
    stand-in would be asserting its own arithmetic.
- **The stand-in Session-Reflector's new knobs** (`pingmesh_testkit::stamp`):
  `Answers::{forward_delay, reverse_delay, clock_offset_ns}` with builders
  `with_forward_delay`, `with_reverse_delay`, `with_clock_offset_ns`, and
  `Reflector::set_answers`, which changes how it answers from the next packet
  on, so a delay can appear on one path in the middle of a test. Forward delay
  is a real wait before T2 is read, reverse delay a real wait after T3 is
  stamped, and the clock offset is added to both timestamps. Existing
  behaviour is unchanged at the defaults; `reply_timestamp` now takes
  nanoseconds (no existing assertion moved).
- **Tests, and which criteria they carry:**
  - `crates/export/src/lib.rs` (1 new): additivity, both halves, byte for byte
    (criterion 1's format).
  - `crates/agent/src/stamp.rs` (4 new): the arithmetic from four chosen
    timestamps, a clock offset moving the two oppositely and the sum not at
    all, a negative reading, and a reflector that cannot be believed
    (criterion 2).
  - `crates/agent/src/windows.rs` (3 new): the two histograms beside the
    round-trip one, a negative reading in the lowest bucket, and a Ping with no
    reading in the round trip alone (criterion 1).
  - `crates/agent/tests/stamp.rs` (2 new, 1 extended): the stand-in at chosen
    settings (criteria 1 and 2) and `a_delay_added_in_one_direction_moves_...`,
    in which 40 ms appears on fra's Forward path and lhr's Reverse path
    mid-test, against clocks 3 ms ahead and 2 ms behind: the moved direction
    moves by 40 ms and the other does not, whatever the clocks, and the round
    trip moves with it (criterion 3). `two_probes_reflect_for_each_other_...`
    gained assertions that two real Agents' clean Pairs carry well-formed
    direction histograms of every answered Ping, that TCP, ICMP and Payload
    carry none, and that an unanswered STAMP Pair carries none (criterion 1).
  - `crates/controller/tests/stamp.rs` (4 new):
    `the_direction_histograms_are_stored_whole_and_merge_into_the_hourly_rollups`
    (criteria 1 and 4: 468 buckets each in a Window's row, the hour's row the
    bucket-by-bucket sum of its minutes, the same p50 and the right one,
    mixed with minutes that have none);
    `the_pair_page_shows_a_step_in_one_direction_against_its_own_baseline_and_says_it_is_relative`
    (criteria 3, 4 and 5: eight hours with the Baseline read through the
    rollups and again from minutes; the step shows in Forward only; no
    absolute figure in the JSON or the page; the note is in the figure);
    `one_way_delay_changes_no_pair_state_colour_or_transition` (criterion 6: two
    Controllers, same RTT and loss, one told wildly different directions, same
    cells in 20 Windows through Healthy and Degraded, same Transitions);
    `an_export_with_a_malformed_one_way_histogram_is_rejected_whole`.
- **Test-first, honestly.**
  - **Watched failing first, on their own assertions, against a naive stand-in:**
    the export test (the naive fields had no `skip_serializing_if`: it failed
    its byte-for-byte assertion, and so did the two ticket 28 and 24 tests that
    were already asserting the same); the three `windows.rs` tests (a
    `record` that ignored `one_way`: `left: [] right: [(275, 2), (289, 1)]`);
    the four `stamp.rs` arithmetic tests (a `one_way` that returned `None`:
    three failed at the `expect` on it and one at an `assert!`; the
    "cannot be believed" test passed its first two assertions vacuously
    against `None` and failed on the third, the believable one beside them);
    the malformed-histogram Controller test (`healthy` against `stale`).
  - **Failed first, but not on an assertion about behaviour:**
    the stored-whole Controller test failed on its own SELECT, for want of the
    column; the Pair page test failed on `unwrap_or_else(panic!)` for want of
    `one_way` in the JSON, and later, with the model done, on "no one-way
    figure" in the HTML. The criterion 6 test first failed on a precondition
    of its own data (my numbers did not move the Pair through three states);
    that was the test's mistake and I fixed the test.
  - **Written after the behaviour was present, then checked by mutation:** the
    criterion 6 test (it passed from its first correct run, there being no code
    for it to wait for), the two new black-box tests (the first run failed to
    build the binary while the Controller crate was mid-edit; the second
    passed) and the assertions added to `two_probes_reflect_...`, and the `TRUNCATE rollup_progress` comparison, added after
    mutation found the SQL bug above.
- **Mutations, each reverted once the test it was meant to catch had failed:**
  - `one_way` returning Forward and Reverse swapped: 3 unit tests failed.
  - `reverse` taken as `T4 - T2` (handling left in): the exact-sum test failed.
  - A negative reading made positive; a negative reading dropped instead of
    counted low: the below-zero test failed, both times.
  - The Aggregator filing Forward as Reverse and the reverse: 3 `windows.rs`
    tests failed, and in a lab the stand-in test (Forward read 7.4 ms, not 23)
    and the one-direction test (Forward "moved +0.0 ms") failed.
  - `run.rs` dropping the readings before they reach the Aggregator: the two
    stand-in tests and `two_probes_reflect_...` failed in a lab.
  - The Controller skipping validation, and separately skipping only "no more
    readings than answered": the malformed-histogram test failed, both times.
  - Not storing the Forward histogram: the stored-whole test and the page test.
  - The rollup writing empty arrays: the hourly test and the page test.
  - The Baseline reading no rolled-up hours; the minutes-only Baseline
    reading nothing: the page test, both times.
  - The change swapped between directions; the note's words removed; the
    change published as the reading itself: the page test, each time.
  - The Matrix reading the Forward histogram instead of the round trip:
    the criterion 6 test (and the page test) failed.
- **Existing assertions that changed, and why none was weakened.** None was
  weakened or deleted. Fixtures gained two fields where a `PairWindow` literal
  is built (`support/mod.rs`'s `answered` and `unanswered`, an export test, the
  v1 reader's conversion): the same field-by-field addition ticket 28 made, and
  not a loosened comparison. `HistoryPoint::one_way` is left out of the JSON
  when absent, precisely so that `tests/pair.rs`'s whole-object comparisons of
  a TCP point needed no change. `crates/agent/tests/stamp.rs` gained assertions
  in two existing tests and lost none.
- **Not done, on purpose.** No absolute one-way figure, no Clock-suspect and no
  gating (ticket 30). Nothing is coloured. `windows_hourly` carries the
  direction histograms and the Baseline reads them, but nothing colours from
  them. The reply TTL of the Session-Reflector (ticket 27's constant 64) is
  untouched. Nothing under `crates/stamp/src/vendored/` was touched.
- **The IPv6 Mesh** is written for but not exercised, as in tickets 26 to 28:
  this kernel has no IPv6. The code does not distinguish the families.

### Verification

- `cargo test --workspace --lib --locked`: 104 passed, 0 failed (agent 35, controller 11, export 18, stamp 40).
- `cargo test --locked -p pingmesh-controller`: 259 passed, 0 failed, 0 ignored (9m 9s).
- `cargo test --locked -p pingmesh-agent --test stamp -- --test-threads=1`: 11 passed, 0 failed (1011 s).
- `cargo test --locked -p pingmesh-agent --test black_box -- --test-threads=1`: 12 passed, 0 failed (839 s).
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: clean.
- `rustfmt --edition 2024 --check`: every file touched is clean except lines that were already unformatted (`run.rs` `payload_ping`, `lib.rs` Trace command, `tests/support/mod.rs`), which were left as they were.

## Review remediation (2026-12-21)

- `history::merged_one_way` and `Store::merged_one_way` now accept `only: Option<&[PairId]>` and apply `pair_filter` plus `max_block_size = HISTOGRAM_BLOCK_ROWS`, matching `merged_histograms`; the Pair page passes its two Pairs instead of merging the whole Mesh.
- **Unresolved product decision (criterion 2 substitution):** the literal single stand-in test with chosen timestamps and exact histogram sum is still split between the exact per-Ping unit test and the stand-in black-box bounds, as recorded in the Answer; owner acceptance of the substitution remains open.
