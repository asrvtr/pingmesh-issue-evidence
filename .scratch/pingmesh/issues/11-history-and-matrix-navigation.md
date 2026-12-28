# 11: History and Matrix navigation

**What to build:**
- **Rollups:** hourly rollups made by merging histograms.
- **Retention:** one-minute data, lost Pings and Probe health kept 90 days; hourly rollups kept 2 years.
- **Past Windows:** the Matrix can show any past Window, not just the latest.
- **Auto-refresh:** the page updates every Window, for wall screens.
- **Ordering:** Metros are ordered consistently, grouped by continent, so regional patterns form blocks.

**Blocked by:** 03 (Baseline and Degraded colouring).

**Status:** resolved

- [x] Hourly rollup percentiles match a recomputation from the one-minute Windows.
- [x] Retention is set on the ClickHouse tables to match the periods above.
- [x] Asking for a past Window returns the states as they were then.
- [x] The HTML refreshes itself every Window.
- [x] Metro order comes from config, grouped by continent, and is the same in every view.

## Answer

Controller-only change. Tests: `crates/controller/tests/history.rs` and `crates/controller/tests/navigation.rs` (Seam 2: fake Agents, manual clock, real ClickHouse; observed through the Matrix JSON and HTML, plus the Controller's own tables that operators query directly). There is also a unit test for UTC parsing in `src/navigation.rs`.

- **Rollups** (`src/history.rs`): new table `windows_hourly (source, destination, family, protocol, hour_start, windows, sent, answered, histogram Array(UInt64))`, a ReplacingMergeTree keyed by Pair, Mesh, protocol and hour. Each row is the merge (bucket-by-bucket sum) of that hour's one-minute rows from `windows FINAL`.
  - At the end of every collection round, the hours that have ended by the Clock are rolled up. `rollup_progress.rolled_through` records how far this has got. Empty hours are skipped, and a round rolls up at most 168 hours, so a long backlog is spread over several rounds.
  - Windows that arrive late, for an hour already rolled up (a gap fill), make that source's hours roll up again before the cursor moves. Hours within a day of the 90-day expiry are never rolled up again.
  - Both Controllers roll up: this is storage, not a "change things" action.
  - Test: `hourly_rollups_merge_histograms_and_match_the_one_minute_windows`. A hand-worked hour has a merged p50 of 50 ms, where an average of the minutes would give about 35 ms. The test checks the counts, then that the late minutes are rolled up again, and that every hourly row equals a SQL recomputation from `windows`.
- **Baseline through rollups:** `history::merged_histograms` now feeds `matrix_at`.
  - Whole hours inside the span that are already rolled up come from `windows_hourly`.
  - The partial edge hours, and hours not yet rolled up, come from one-minute rows.
  - The result is identical to the minute-only merge.
  - Test: `the_baseline_read_through_hourly_rollups_equals_the_one_minute_baseline`. It sweeps 11 Windows so that both span edges cut through hours, in two Meshes and protocols, and compares every cell's `baseline_ms` with a minute-only SQL recomputation. It does this before the last hour is rolled up, after it is, and after a late arrival. Hand-worked values are 100, 30.28 and 19.978 ms.
  - Breaking the edge handling, or ignoring `rolled_through`, makes the test fail.
  - `Store::merged_histograms` (minute-only) is still used when no whole rolled-up hour is in the span.
- **Retention:**
  - `windows` and `received_windows` keep 90 days, as before.
  - `windows_hourly` keeps 2 years (`TTL hour_start + INTERVAL 2 YEAR`).
  - Test: `one_minute_data_is_kept_90_days_and_hourly_rollups_2_years`. A 91-day-old Window is not kept (it reads Stale), an 89-day-old one is kept and rolled up, and the test checks the TTLs in `system.tables`. It also checks `lost_pings` and `probe_health` for 90 days once they exist (tickets 08/09 must add `TTL ... + INTERVAL 90 DAY`).
  - ClickHouse drops already-expired rows on insert.
- **Past Windows** (`src/navigation.rs`): `/api/matrix` and `/` take `window=<unix seconds>` (minute-aligned) or `at=YYYY-MM-DDTHH:MM[:SS]` (UTC, what a `datetime-local` input sends).
  - A Window later than the current one, a misaligned one, or a malformed one gets a 400.
  - A past Window is judged with its own trailing Baseline and Stale rules (`matrix_at`).
  - The HTML has a bar showing "Live" or "Past Window", with links for −1 h, Earlier, Later, +1 h and Latest (live), and a GET form with a UTC `datetime-local` input. The Mesh and protocol switches keep the Window.
  - Tests: `a_past_window_shows_the_states_as_they_were_then`, `any_window_can_be_picked_by_its_utc_time`, `windows_that_are_not_complete_or_not_windows_are_refused`.
- **Auto-refresh:** a live page (no `window`/`at`) carries `<meta http-equiv="refresh" content="N">`, where N is the number of seconds until the next Window becomes current (60 right after one is shown). There is no script. A past Window page does not refresh. Test: `the_live_page_refreshes_itself_every_window`.
- **Metro order** (`src/order.rs`): new optional `continent` key per `[[probes]]` entry (`ProbeConfig::continent`).
  - Continents appear in the order of their first appearance in config, and Metros keep their config order within each. Probes with no continent come last, labelled "Other" in HTML.
  - The Matrix JSON gains `groups: [{continent, probes}]`, and `probes`, rows and cells follow that order in every Mesh, protocol and Window.
  - The HTML adds a continent header row (`tr.continents`, `th[data-continent]` with `colspan`) and a gap between blocks.
  - Test: `metros_are_grouped_by_continent_in_config_order_in_every_view`. Later views (Triage 16, Map 17) should use `order::groups` / `order::display_order`.

Notes for later tickets:
- Ticket 12 fills the Metro list (with continent) from the Vultr API. It should set `ProbeConfig::continent` or replace it with its own field, keeping `order::groups` as the one place the order is decided.
- Ticket 08 (Pair history) can read long ranges from `windows_hourly` (p50 via `matrix::p50_ms` on the merged histogram, loss from `sent`/`answered`) and recent ones from `windows`.
- Rebuild (14): `history::merged_histograms` takes any `BaselineSpan`, so a span that starts at the Rebuild works unchanged. Its edges are handled minute by minute.
- `html::render_matrix` is now `render_matrix_page(matrix, has_logo, thresholds, nav: Option<&Nav>)`.
