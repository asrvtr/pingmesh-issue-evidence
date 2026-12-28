# 03: Baseline and Degraded colouring

**What to build:** Cells are coloured by how far the Pair has drifted from its own Baseline, plus loss (ADR-0004).
- **Baseline:** the p50 of the Pair's histograms merged over the trailing 7 days.
- **Degraded yellow:** p50 > Baseline + max(10%, 5 ms), or loss > 0.5%.
- **Degraded red:** p50 > Baseline + max(25%, 15 ms), or loss > 2%.
- With no Baseline yet, only loss can make a Pair Degraded.
- All thresholds are configurable.
- The Matrix JSON and HTML show the state and colour level, with the raw p50 still printed in each cell.

**Blocked by:** 01 (Tracer bullet).

**Status:** resolved

- [x] Baseline equals the p50 of the merged 7-day histogram, not an average of per-Window p50s.
- [x] Each threshold edge (yellow and red, both the percentage and the fixed floor) is covered: a 1 ms Pair rising to 4 ms stays Healthy; a 200 ms Pair rising to 225 ms turns yellow.
- [x] Loss alone over 0.5% gives yellow; over 2% gives red. *(Superseded by ADR-0008: loss is now judged over the last 15 Windows, red over 1%.)*
- [x] A Pair with no history can be made Degraded only by loss.
- [x] Changing thresholds in config changes the result without a rebuild.
- [x] State order holds: Stale, then Unreachable, then Degraded, then Healthy.

## Answer

Controller-only change (plus the smoke test, which now accepts `degraded` for a non-blocked Pair that lost a Ping). Tests: `crates/controller/tests/degraded.rs` (Seam 2, real ClickHouse), `crates/controller/tests/config.rs` (defaults and validation).

- **Baseline:** `merged_histograms` in `store.rs` sums each Pair's histograms bucket by bucket (`sumForEach`) over a `BaselineSpan`, and the Baseline is `p50_ms` of the result, the same estimator as the cell's p50. The default span is the trailing `thresholds.baseline_days` (7) before the Window, not including the Window itself. Test: `the_baseline_is_the_p50_of_the_merged_7_day_histogram` (it also checks the 7-day edge, that the current Window is left out, and that IPv6 history does not leak into IPv4).
- **Rules:** `crates/controller/src/state.rs` (`judge`), in the spec's order: Stale (decided in `MatrixCell::of_pair`), then Unreachable, then red, then yellow, then Healthy. The comparisons are strict (`>`), and latency uses the µs-rounded p50s the Matrix reports. Loss is `lost * 100 > pct * sent`, so 5 lost out of 1000 is exactly 0.5% and stays Healthy. Tests: `latency_drift_turns_yellow_then_red_past_the_percentage_or_the_fixed_floor` (1→4 ms Healthy, 1→7 yellow, 1→20 red, 30→40 yellow but not red, 30→50 red, 200→225 and 200→240 yellow, 200→260 red), `loss_over_half_a_percent_is_yellow_and_over_two_percent_is_red`, `a_pair_with_no_history_is_made_degraded_only_by_loss`, and `states_are_checked_in_order_stale_unreachable_degraded_healthy`.
- **Config:** a new optional `[thresholds]` section with flat keys `baseline_days`, `yellow_latency_pct`, `yellow_latency_floor_ms`, `yellow_loss_pct`, `red_latency_pct`, `red_latency_floor_ms` and `red_loss_pct`, defaulting to ADR-0004's values. Each key can be set on its own. Negative or non-finite values, and `baseline_days = 0`, are rejected. Test: `thresholds_come_from_the_config_file` restarts the same Controller and database with an edited config file (`TestController::restart_with_toml`) and gets different states.
- **JSON:** each cell gains `level` (`"yellow"`, `"red"` or `null`) and `baseline_ms` (`null` when there is no Baseline). The state can now also be `"degraded"`; the raw `p50_ms` is unchanged.
- **HTML:** Degraded cells have `data-state="degraded"` and `data-level`, with the label "Degraded (yellow)" or "Degraded (red)" and a `!` or `‼` icon beside the p50. The tooltip adds loss % and the Baseline. The legend gives the configured limits. Colours come from the prototype: `--warn` `#fbb315`, `--crit` `#dc3c3d`, and `--unr` is now the prototype's darker `#5b0d10`, so red Degraded and Unreachable are easy to tell apart. Test: `the_html_matrix_spells_out_degraded_and_its_level_with_the_p50`.
- **Arrival grace (coordinator's extra item):** see ticket 02's Answer.

Notes for later tickets:
- **Histogram resolution:** buckets are 10% wide and the yellow limit is also 10%. A p50 one bucket above the Baseline is a rise of exactly 10% (+/- the µs rounding), so on long Pairs (where 10% beats the 5 ms floor) a one-bucket rise is yellow or not depending on that rounding. 200→225 ms is yellow by 0.3 µs. Two buckets (+21%) is always yellow and three (+33%) always red. Making the 10% edge meaningful needs finer buckets, which is an export-format change (`BUCKETS`, `FORMAT_VERSION`).
- **Rebuild (14):** `BaselineSpan::trailing` is the place to start the span at the Pair's last Rebuild. For the 24 h after a Rebuild, pass `baseline_ms = None` to `MatrixCell::of_pair` so that only loss counts. `merged_histograms` takes one span for all Pairs, so per-Pair Rebuild times need a join on `probes` in that query, or per-Probe spans.
- **Cost:** every Matrix request merges 7 days of one-minute rows per Pair. That is fine for tests and small meshes, but at fleet scale the Baseline should come from `windows_hourly` (ticket 11) plus the minutes at the edges, or be cached per Window.

### Follow-up: finer histogram buckets (coordinator's decision, after this ticket)

- **Buckets are now 2% wide** from 100 µs (`BUCKETS` = 468; the last, open bucket starts at about 1.018 s). A p50 is within 1% of the true RTT, and two p50s k buckets apart differ by 1.02^k: four buckets (+8.2%) are never over the 10% yellow limit, five (+10.4%) always are. The "Open" resolution note above no longer applies: the threshold-edge test is deterministic.
- **Threshold-edge test:** `latency_drift_turns_yellow_then_red_past_the_percentage_or_the_fixed_floor` now has 200→215 ms (four buckets, 215.063 against a limit of 218.554) Healthy and 200→225 ms (223.752) yellow. The suggested 200→218 ms is not under 10%: 218 ms lands five buckets above 200 ms (p50 219.365 > 218.554), so it is yellow. All expected p50s in `degraded.rs`, `matrix.rs` (20 ms is 19.978) were recomputed by hand from the new edges.
- **Export format:** `PairWindow.histogram` is sparse, `[bucket_index, count]` pairs for non-zero buckets in ascending order (helpers in `pingmesh_export`: `sparse_from_rtts`, `sparse_from_dense`, `dense_from_sparse`, `check_sparse`). `FORMAT_VERSION` stays 1: nothing is deployed, and the contract doc says shapes may change freely until the first release. The Controller rejects the whole export for an index >= `BUCKETS`, unsorted or duplicate indexes, a zero count, or a sum different from `answered` (`an_export_with_a_malformed_histogram_is_rejected_whole` in `collector.rs`).
- **Storage:** ClickHouse keeps a dense `Array(UInt32)` (468 counts). The Controller densifies on insert; compression makes the zeros cheap and `sumForEach` merging for Baselines stays trivial. Revisit if the table grows large.
- **Arrival grace:** now `collector.interval_secs + ssh.command_timeout_secs + 5` (30 s by default), with the SSH `command_timeout_secs` default lowered from 30 to 10. See ticket 02's Answer for the original grace; the test `the_arrival_grace_follows_the_collector_interval_and_the_ssh_timeout` covers the new formula.
