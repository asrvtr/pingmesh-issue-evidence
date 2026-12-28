# 02: Stale state and gap fill

**What to build:** When the Controller cannot pull from a Probe, that Probe's row shows Stale (grey) instead of looking like a network outage. Its column still shows other Probes' Pings to it. Each Controller keeps its own export cursor per Agent, so when the transport recovers, the missing Windows are pulled and fill the gap in history.

**Blocked by:** 01 (Tracer bullet).

**Status:** resolved

- [x] When the fake transport fails for one Agent, that Probe's row is Stale in the Matrix JSON and HTML. Its column keeps the states measured by other Probes.
- [x] When the transport recovers, every Window missed during the outage is stored, and no Window is stored twice.
- [x] A pull retried after a partial failure doesn't duplicate data.
- [x] Two Controller instances with separate cursors pulling the same Agent both end up with the full history.
- [x] Stale is checked before every other state.

## Answer

Controller-only change (plus one line in the smoke test's wait condition, which must now skip `stale` as well as `no_data`). Tests: `crates/controller/tests/stale.rs` (Stale row/column, HTML, precedence) and `crates/controller/tests/gap_fill.rs` (outage recovery, redelivery, cut-off pull, two Controllers). Both run on the Controller seam against real ClickHouse.

- **Stale rule:** a source Probe is Stale in a Window when this Controller has no Window from it for that Window. Every off-diagonal cell of its row is `stale` (JSON `"state": "stale"`, `sent` 0, `p50_ms` null); its column keeps the other Probes' states. The check comes before every other state, in `MatrixCell::of_pair`. A Probe's own diagonal cell stays `no_data` (it is not a Pair). `no_data` now means "the source has a Window but nothing for this Pair, Mesh or protocol".
- **Storage:** new table `received_windows (source, window_start)`, written with each Window even when it holds no Pairs. Existing ticket 01 databases have no rows in it, so their old Windows read as Stale; there is no backfill, as nothing is deployed yet.
- **HTML:** `stale` cells are hatched grey with a `?` icon and the word "Stale"; the legend explains it is not a network fault.
- **Gap fill:** needed no new Controller logic. The per-Agent cursor only advances after a whole export is parsed and stored, so a failed or cut-off pull is retried from the same cursor and brings back every missed Window. The sorting key plus `FINAL` keeps a redelivered Window to one row.
- **Test support:** `FakeAgents` (in `tests/support/mod.rs`) models Agents that keep their Windows and honour the cursor, shared between Controllers via `FakeTransport::over`; `TestController::start_over` uses it. Past Windows are read back by moving the `ManualClock`, since the Matrix always shows the clock's latest complete Window until ticket 11.
- **Not testable at this seam:** a crash between storing Windows and advancing the cursor. The two steps are idempotent, so a retry only re-stores the same rows.
- **Minute-boundary flicker (fixed in ticket 03):** a Window used to be Stale until its pull happened, so at each minute boundary every row could be Stale for up to `collector.interval_secs`. Now the default `collector.interval_secs` is 15, and the Matrix's current Window is the latest one that ended at least the **arrival grace** ago: `collector.interval_secs` + 10 s (`ARRIVAL_GRACE_EXTRA_SECS`, `Controller::arrival_grace_secs`), so 25 s by default. A collection round has run by then, so only a Probe that really went silent is Stale. Covered by `rows_are_not_stale_just_after_a_minute_boundary_before_the_next_pull` in `crates/controller/tests/stale.rs`. Tests use the helper `shown_from(w)` (support) for the first second Window `w` is shown.
