# 30: An absolute one-way delay, and the honesty to withhold it

**What to build:** a Pair shows how long a packet actually takes in each direction — wherever the two Probes' clocks can justify the number, and nothing where they cannot.

The two Probes already report how far their clocks have drifted from their time source, and both reports reach the same Controller, so a Pair's one-way delay can be corrected by the difference between them. That leaves roughly a millisecond or two of doubt: irrelevant on a Pair that takes 230 ms, and larger than the entire measurement on a Pair that takes 1.5 ms. No measurement can do better; a single exchange cannot separate an asymmetric path from disagreeing clocks (ADR-0015).

So the figure is withheld in two circumstances. A Probe whose clock has drifted past a configured threshold becomes **Clock-suspect**, shown on its row and column like Host-suspect, and every Pair touching it withholds its absolute figures — while that Probe's round-trip times and loss counts stay fully in use, because clock drift does not touch them. Separately, any Pair withholds the figure when the remaining doubt is too large a share of the delay being measured. Where it is withheld the page says why, rather than leaving a blank.

What ticket 29 showed is never withheld. Delay variation does not depend on the clocks agreeing, and neither does loss direction, so both stay visible on a Pair whose absolute numbers are refused.

**Blocked by:** 29 (Each direction of a Pair has its own delay).

**Status:** resolved

- [x] A Pair between two well-synchronised Probes shows an absolute delay for each direction, corrected by their reported clock drift, and the two sum to the corrected round-trip time.
- [x] A Probe past the clock threshold is Clock-suspect for that Window, marked on its row and column, and every Pair touching it withholds its absolute figures and says why.
- [x] That same Probe's round-trip times, loss counts and Pair states are unaffected, and no Transition is recorded for the flag.
- [x] A Pair between two Probes that are both inside the threshold still withholds the figure when the path is short enough for the remaining doubt to swamp it.
- [x] Delay variation and loss direction stay visible on a Pair whose absolute figures are withheld.
- [x] The threshold is configurable, and a deployment can set it loose enough to publish everywhere or strict enough to publish nothing.

## Answer

- **Clock-corrected absolute one-way delay.** `crates/controller/src/clock.rs`
  applies ADR-0015's algebra at read time: with `D = destination_offset_ms -
  source_offset_ms`, corrected Forward is `raw_forward - D` and corrected
  Reverse is `raw_reverse + D`, where the raw medians come from the source
  Probe's stored forward/reverse histograms for that Window and the two
  offsets come from both Probes' `probe_health` rows for the same Window.
  The `D` terms cancel, so the two corrected figures sum to the raw
  direction medians' sum (the corrected round trip within histogram-bucket
  resolution; the per-Ping identity remains ticket 29's exact one). The
  reverse Pair page corrects from its own source Probe and its own stored
  histograms, with the offsets swapped.
- **Clock-suspect.** A Probe is Clock-suspect in a Window when
  `abs(clock_offset_ms) > clock_suspect_offset_ms` (strictly over, equality
  is not suspect). The Matrix JSON gains `clock_suspect: [{probe,
  clock_offset_ms}]` in Matrix Probe order, and the Matrix HTML puts the
  stopwatch icon and words on that Probe's row and column plus one legend
  chip. It is a Probe flag on every protocol's Matrix, never a cell state.
  A missing offset (unsynchronised or an older Agent) is **not** flagged,
  matching Host-suspect's treatment of a missing steal reading.
- **Two withholding gates, in order.**
  1. Either Probe's offset over the threshold -> `clock_suspect`.
  2. Either Probe has no offset reading for that Window ->
     `clock_offset_unknown`.
  3. Either corrected direction is non-positive, or
     `clock_error_ms > clock_error_fraction * min(forward_ms, reverse_ms)` ->
     `clock_error_too_large`.
  Boundaries publish: equal to the offset threshold is not suspect; an
  error equal to the fraction is not too large. Gate 3 is conservative on
  the Pair as a unit (the smaller corrected direction), because the Pair
  publishes both directions or neither under one reason.
- **Pair JSON and HTML.** `HistoryPoint` gains an additive
  `one_way_absolute` beside ticket 29's untouched `one_way` (so the existing
  exact-key assertion on `one_way` stays intact and TCP points are
  byte-identical). Published: `{forward_ms, reverse_ms}` and no `withheld`.
  Withheld: neither absolute field appears; `withheld` is
  `clock_suspect`, `clock_offset_unknown` or `clock_error_too_large`. Pair
  HTML prints the corrected figures when published, or a plain-language
  `.one-way-withheld[data-withheld=...]` explaining why and stating that
  round-trip, loss, variation and loss direction remain valid. Pair health
  adds `clock_suspect` and `clock_threshold_ms` and shows the flag in the
  heading beside Host-suspect.
- **Never gated.** Delay variation (`one_way` changes and its chart) and
  loss direction are computed outside the clock gates and stay visible when
  the absolute figure is withheld, including on the same Pair page. RTT
  histograms/p50, loss counts, states, colours, Transitions and the state
  engine are untouched.
- **Configurable gates and defaults.** `[thresholds]` gains
  `clock_suspect_offset_ms` (default `5.0`), `clock_error_ms` (default
  `2.0`, the combined bound on the two reported offsets) and
  `clock_error_fraction` (default `0.1`). All must be finite and `>= 0`.
  Publish everywhere: a very loose offset threshold with
  `clock_error_ms = 0.0` publishes every positive corrected delay (missing
  offsets and non-positive corrected directions still withhold, since they
  cannot be published honestly); a zero offset threshold flags every
  nonzero offset, so a Mesh with any drifting Probe withholds every touching
  Pair. Publish nothing: `clock_error_fraction = 0.0` with positive
  `clock_error_ms` withholds even long-haul Pairs.
- **Per Window.** Offsets are read per Window across the Pair page's 2-hour
  history, so a suspect Window withholds only that Window's point and a
  clean Window in the same history publishes; the Matrix flags the Probe
  only in the Window where its offset was over.
- **No migration, export or Agent change.** `probe_health.clock_offset_ms`
  and the direction histograms already exist; absolute delay is computed on
  read. `FORMAT_VERSION` stays 2 and no new table/column/rollup is needed.

### Design choices recorded (not silently invented scope)

1. **Combined clock error is a configurable bound, not `|o_A| + |o_B|`.**
   The Agent exports only a point `clock_offset_ms`, not its uncertainty.
   `clock_error_ms` (default 2.0 ms, matching ADR-0015's ±1–2 ms) is the
   residual doubt left after correction. If product later wants doubt
   derived from the offsets or from NTP root distance, this config key or
   its source changes.
   *2026-12-21 remediation:* the point offset now comes from
   `chronyc tracking`'s `System time` (verified on production Probe `ams`:
   kernel `adjtimex` offset was exactly 0 while chrony reported +0.055 ms
   fast). The export shape and this error model are unchanged; see ticket 09
   for the host evidence and the guaranteed-vs-assumed limits.
2. **Default thresholds** `5.0 ms` and `0.1` are not mandated by ADR/ticket;
   they match the ADR's 230 ms publishes / 1.5 ms withholds examples and are
   configurable.
3. **Pair-level gate 3** withholds both directions when either direction is
   non-positive or the error swamps the smaller one, matching one `withheld`
   reason per Pair Window. Per-direction publication on asymmetric Pairs
   would be a separate refinement.
4. **Missing offset is unknown, not Clock-suspect**, mirroring Host-suspect's
   missing steal. A non-positive corrected direction is grouped under
   `clock_error_too_large` rather than adding a fourth reason.
5. **Where absolute values live in JSON:** `one_way_absolute` beside
   `one_way`, keeping `one_way` strictly about changes and preserving ticket
   29's assertions. If the desired API shape is fields inside `one_way`,
   that would be an additive change requiring those assertions updated.

### Verification (local, no GitHub Actions)

Run in Linux `rust:bookworm` containers against the isolated task ClickHouse
(`clickhouse/clickhouse-server:24.8`, dedicated network/volumes; unrelated
catflow/Vultr containers untouched):

- `cargo test --locked -p pingmesh-controller --lib`: 39 passed (includes the
  three new `clock::tests`; the first run caught a bad preserved unit fixture
  where 23/7 raw with the default 10% gate was correctly withheld, fixed to
  exercise a path that passes gate 3).
- `cargo test --locked -p pingmesh-controller --test clock_suspect`: 7 passed
  (flag/HTML, config boundaries/per-window, missing offset unknown, short vs
  long path + publish-everywhere/nowhere, variation and loss direction
  preserved, state/colour/Transition invariance over Healthy/yellow/red/
  Unreachable with the flag toggling each Window).
- `cargo test --locked -p pingmesh-controller --test config`: 19 passed.
- `cargo test --locked -p pingmesh-controller --test host_suspect --test stamp
  --test pair --test matrix --test html`: passed after updating the stale
  Triage nav assertion in `stamp.rs` to include `Now` (main's Range switch
  added it during the `af343ae` merge; unrelated to ticket 30).
- Mutations, each reverted and re-run green after: sign flip (`forward` got
  236 instead of 230), suspect gate disabled (leaked corrected values),
  error-fraction gate disabled (short path published), variation gated when
  withheld (`one_way` became null), and state altered when a Probe is
  Clock-suspect (Matrix rows diverged) — all killed by the new tests.
- `cargo clippy --locked --workspace --all-targets -- -D warnings` still
  reports five pre-existing lints in `order.rs`, `store.rs`, `timeline.rs`
  and `lib.rs` from the merged `main`; allowing those four lint names makes
  the workspace clean, including all ticket 30 files.
- **Limitations:** IPv6 remains written for but unexercised for this feature
  (same as tickets 24–29; no live IPv6 smoke was run here). No live fleet
  ClickHouse sizing; no TTL or push. The preserved `af343ae` main merge
  regressions outside ticket 30 were not audited beyond the focused suites
  above.

## Review remediation (2026-12-21)

- **Fixed the clamped-negative publication defect.** The Agent clamps negative direction readings into histogram bucket 0 (p50 0.05 ms). `HistoryPoint` now tells the gate when either raw median is in the lowest bucket (`matrix::median_bucket`), and `corrected_one_way` withholds as `clock_error_too_large` instead of correcting that midpoint into a fabricated positive delay. Existing offset/suspect/unknown gates keep precedence; delay change/loss direction stay ungated. `a_raw_median_in_the_lowest_histogram_bucket_withholds_instead_of_publishing_a_fabricated_delay` reproduces both the 30 ms threshold case (+25/-25, raw 0/150 -> would have published 50.05/100.58 instead of 5/100) and the publish-everywhere `clock_error_ms=0` case (+4/-4, raw 0/38 -> would have published 8.05/29.65 instead of 1/30).
- The withhold prose now says the raw reading sits in the lowest bucket where negatives are clamped, and `pair_html_renders_clock_error_fraction_as_a_clean_percentage` checks `clock_error_fraction = 0.07` renders "under 7%"/"over 7%" without `7.000000` artifacts.
- Renamed the offset difference variable from `drift` to `offset_difference` to match ADR-0015/GLOSSARY.
- **Publish-everywhere note:** with `clock_error_ms = 0`, a direction whose raw median is in the lowest bucket now also withholds, because a clamped negative cannot be distinguished from a real <100 us reading and cannot justify a corrected absolute figure.
- **Owner decisions still open** (recorded design choices from the Answer, now also exercised by the clamped-bucket test): combined configurable error bound, defaults 5 ms / 2 ms / 0.1, Pair-level withholding, missing offset as `clock_offset_unknown`, non-positive/clamped grouped under `clock_error_too_large`, JSON key `one_way_absolute`.
