# 10: Primary role and Transitions

**What to build:**
- Each Controller's config has a `primary` flag. Only the Primary may change things.
- The Primary records a Transition in ClickHouse whenever a Pair's state changes between consecutive Windows. A Transition holds Pair, Mesh, protocol, previous state, new state and Window.
- A non-Primary Controller collects and serves the Matrix as usual, but never records Transitions or calls any interface that changes things.
- Two Controllers run independently side by side (ADR-0003).

**Blocked by:** 02 (Stale state and gap fill), 03 (Baseline and Degraded colouring).

**Status:** resolved

- [x] Scripted Windows taking a Pair Healthy → Degraded → Healthy produce exactly two Transitions.
- [x] A Pair that stays in the same state records no Transitions.
- [x] A non-Primary Controller given the same input records no Transitions.
- [x] Two Controllers on the same Agents, one cut off from a Probe by its fake transport: only that Controller shows the Probe as Stale; the other shows real states.
- [x] Moving `primary` to the other Controller and restarting moves Transition recording without duplicates.

## Answer

Controller-only change. Tests: `crates/controller/tests/transitions.rs` (Seam 2: fake Agents, manual clocks, real ClickHouse; observed through the `transitions` table and the Matrix JSON) and one config test in `crates/controller/tests/config.rs`.

- **Config:** a top-level `primary = true` (default `false`, so before the first `[section]`) in `ControllerConfig::primary`.
- **Role gate:** `crates/controller/src/primary.rs`. `PrimaryRole` can only be had from `Controller::primary_role()`, which returns `Some` only when the config says `primary = true`. Anything that changes things takes a `&PrimaryRole`: today only `Controller::record_transitions`. Ticket 12 should make the Cloud interface's mutating operations (and the `apply-config` push and upgrades) take one too, and call them from the round only inside `if let Some(role) = controller.primary_role()`. No Cloud trait or stub yet: the ticket has no mutating interface to gate besides Transitions, and ticket 12 owns the Cloud interface.
- **Recorder:** `crates/controller/src/transitions.rs`. On the Primary, every `collect_once` round ends by judging each Window that became current since the last round (same rules and arrival grace as the Matrix, via the new public `Controller::matrix_at(family, protocol, window_start)`), in every Mesh and protocol, and storing one row per Pair whose state differs from the Window before. Table `transitions (source, destination, family, protocol, window_start, previous_state, new_state, recorded_at)`; `window_start` is the Window the Pair entered `new_state`. Read it with `FINAL` (ReplacingMergeTree keyed by Pair, Mesh, protocol and Window, as a safety net for a round retried after a crash).
  - Only Healthy, Degraded, Unreachable and Stale count. `no_data` is not a state (no Transition into or out of it), and yellow to red is not a change of state.
  - Stale is a state, so Transitions into and out of Stale are recorded as this Controller saw them. Each Window is compared with the Window before *as it was judged then* (a snapshot kept in `transition_progress`), so a gap fill never leaves a Pair "stuck" in Stale and a Pair's Transitions always chain.
  - **No duplicates:** `transition_progress` holds the last Window judged, so a restarted Primary carries on where it stopped (at most 60 Windows per round when catching up). A Controller started without `primary` forgets that progress; a Primary with none starts at the current Window. So moving the role (restarting both) neither repeats nor backfills Windows the other Controller recorded. If the two restarts straddle a Window boundary, a change in that one Window may be recorded by neither or both.
- **Tests (criteria in order):** `healthy_degraded_healthy_gives_exactly_two_transitions_and_only_on_the_primary` (1 and 3: a Primary and a non-Primary on the same Agents; also a round that finds two new Windows), `pairs_that_stay_in_the_same_state_record_no_transitions` (2: steady Healthy, Unreachable, Stale, and Degraded going yellow to red), `a_controller_cut_off_from_a_probe_alone_shows_it_stale` (4, plus the Stale Transitions on the cut-off Primary), `moving_primary_to_the_other_controller_moves_recording_without_duplicates` (5: move, restart as Primary across a Window, move back). Also `a_transition_names_the_mesh_and_protocol_it_happened_in` (IPv6 ICMP) and `a_primary_that_was_down_for_a_long_time_catches_up_over_several_rounds`. Degraded is reached through loss, so no expected value depends on bucket edges.
- **Test support (additive):** `FakeTransport::cut_off` (one Controller's transport alone cannot reach a Probe), `TestController::start_over_with` / `restart_over_with` (edit the config, keep the database and cursors), `TestController::transitions()` (raw rows, no `FINAL`) and `Transition::tcp4`.

Notes for later tickets:
- **Alerts:** build them from `transitions`. Transitions into Stale are Controller-side gaps, not network faults; filter them as needed.
- **Cost:** each judged Window computes six Matrices (each with its 7-day Baseline merge). Fine at test scale; at fleet scale share one Baseline merge per round, or use `windows_hourly` (ticket 11).
- **Drill-down (08):** "Transitions for the Pair" can read `transitions FINAL WHERE source/destination/family/protocol`.
