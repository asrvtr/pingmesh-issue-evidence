# 14: Rebuild

**What to build:** An explicit Rebuild command replaces a Probe's VM through the Cloud interface while keeping its Metro identity.
- The Probe's history carries on.
- Its Pairs' Baselines restart from the Rebuild.
- For 24 h after the Rebuild, only loss can make those Pairs Degraded.
- The Rebuild is recorded and marked on Pair page timelines and on the Probe list.

**Blocked by:** 12 (Fleet provisioning through the Vultr API), 03 (Baseline and Degraded colouring).

**Status:** resolved

- [x] Rebuild makes one replace call on the Cloud stub, reinstalls the Agent and pushes peer lists with the new IPs.
- [x] The Matrix row and its history stay under the same Metro.
- [x] Within 24 h of a Rebuild, a large latency shift with no loss stays Healthy; loss over the thresholds still makes the Pair Degraded.
- [x] After 24 h, Baselines use only Windows from after the Rebuild.
- [x] The Rebuild appears on the Probe list and on the Pair page timeline. (Probe list: ticket 14. Pair page marks: added by ticket 09's worker once both were on the tip, from `Controller::rebuild_marks`; test `rebuilds_of_either_probe_are_marked_on_the_pair_page_timeline` in `crates/controller/tests/rebuild.rs`. `PairView.rebuilds`, `ul.rebuilds` in the panel and a dotted `line.rebuild` on every chart.)

## Answer

Controller-only change. Tests at Seam 2 with `StubCloud`, the fake transport and the manual clock: `crates/controller/tests/rebuild.rs` (nine tests); the Vultr adapter against the fake API: the last test in `crates/controller/tests/vultr.rs`.

**What was built:**
- **Cloud:** `Cloud::replace_instance(&PrimaryRole, id, &NewInstance) -> Instance`, one call (new in `cloud.rs`; `StubCloud` records it as `CloudCall::Replace` and counts it as mutating). `VultrCloud` has no such call to make, so it creates the new VM first and deletes the old one only once the new one exists: a failed create leaves the Probe untouched; a failed delete returns an error naming both ids (nothing recorded; the next reconcile notices the new instance).
- **Command:** `Controller::rebuild_probe(&PrimaryRole, metro) -> Rebuilt` (`src/rebuild.rs`), also `pingmesh controller rebuild-probe --config FILE --metro M` (Primary only).
  - The Metro must be in `fleet.metros`, not a static `[[probes]]` entry, and have exactly one instance.
  - Same plan as the VM it replaces (the Metro's pin if it has one), same cloud-init as a created Probe.
  - Then it records the Rebuild, stores the new instance in `probes`, installs the Agent and pushes every Agent's peer list. A new VM that still refuses SSH is reported in `Rebuilt::notes` and the Probe list; the next reconcile round finishes it.
- **History:** new table `probe_rebuilds (metro, rebuilt_at, old_instance_id, new_instance_id, plan, observed, recorded_at)`, one row per replacement, kept for good. The ticket said "the `probes` Rebuild history": `probes` has one live row per Metro (it is a ReplacingMergeTree keyed by Metro), so the history needed its own table.
- **Noticing:** every reconcile round, on any Controller, compares each Metro's instance with the last one stored in `probes`. A different one with no Rebuild recorded for it is recorded at the Clock's time with `observed = 1`.
  - This was not in the ticket. Without it the non-Primary Controller (own ClickHouse, never coordinates) would never restart its Baselines, and a running Controller would never learn of a Rebuild made by the command in another process. It also covers a person replacing the VM in the Vultr console.
  - Its time is when the Controller looked, up to one reconcile interval late.
- **Baselines:** `BaselineSpan::after_rebuild` (`state.rs`) and `Controller::baselines` (`rebuild.rs`), which replaced the single merge in `matrix_at`.
  - A Pair's Rebuild is the later of its two Probes' last Rebuilds at or before the Window shown, so past Windows are judged as they were then.
  - For 24 h (`window_start < rebuilt_at + 24 h`, the constant `REBUILD_LOSS_ONLY_SECS`) the Baseline is `None`, so only loss counts. After that it merges Windows with `start >= rebuilt_at`.
  - One extra merge per distinct Rebuild time that is 1 to 7 days old, over all Pairs. Reads still go through `windows_hourly` plus minute edges.
- **Installed/pushed:** `FleetState::installed` and `pushed` now remember the instance id. A Metro's new instance has no Agent and no config. "Known installed from pulls" now needs a pull newer than the Probe's last Rebuild. (Ticket 15: clear `installed` entries as before.)
- **Probe list:** `ProbeRow::rebuilds: Vec<RebuildMark>` (JSON `rebuilds: [{metro, at, old_instance_id, new_instance_id, plan, observed}]`). The HTML has a Rebuilds column (`td[data-col="rebuilds"]`, "Rebuilt <time> UTC", with "(noticed)" for observed ones). The fleet report gets a `rebuilt` note.
- **Pair timeline data:** `GET /api/rebuilds?metro=ams,fra&from=T&to=U` (`{"rebuilds": [...]}`, `from <= at < to`, all optional) and `Controller::rebuild_marks(&MarkQuery)`.

**Tests (criteria in order):**
1. `a_rebuild_replaces_the_vm_in_one_call_reinstalls_the_agent_and_pushes_peer_lists_with_the_new_ips`, plus `an_agent_this_controller_installed_is_installed_again_on_the_replacement_vm`.
2. `the_matrix_row_and_its_history_stay_under_the_same_metro`.
3. and 4. `after_a_rebuild_only_loss_counts_for_24_h_and_then_the_baseline_uses_only_windows_after_it`. It covers:
   - a 60 ms shift over a 20 ms history, in both directions, is Healthy with no Baseline;
   - an unrelated Pair keeps its Baseline and is red;
   - 1% and 3% loss are yellow and red;
   - the Window exactly 24 h after has a 60 ms Baseline from Windows since the Rebuild, although the 1,080 old Pings at 20 ms outnumber them;
   - the Rebuild is 17 minutes into an hour, so the Baseline's edge cuts a rollup;
   - past Windows keep the old Baseline.
   - `a_pair_restarts_at_the_later_of_its_two_probes_rebuilds` covers the per-Pair rule.
5. `the_rebuild_is_recorded_and_shown_on_the_probe_list_and_to_pair_timelines` (JSON, HTML and `/api/rebuilds`).

Also: `a_non_primary_controller_cannot_rebuild_but_notices_a_replaced_vm_and_restarts_its_baselines`, `a_vm_replaced_outside_the_command_is_installed_and_counts_as_a_rebuild`, `a_rebuild_that_cannot_be_done_is_refused_and_changes_nothing`.

Mutations that each broke at least one test: ignoring Rebuilds in the Baseline, `<=` at the 24 h edge, not narrowing the span, `min` instead of `max` for the Pair's Rebuild, ignoring the as-of time, installed/pushed keyed by Metro only, pulls counting as installed after a Rebuild, and not noticing replacements.

**Notes for later tickets:**
- **08 (Pair page):** draw the marks from `Controller::rebuild_marks(&MarkQuery { metros: vec![src, dst], from, to })`. That criterion stays unticked until the page exists. The Baseline line on the history chart is `None` for 24 h after a Rebuild (`baseline_ms: null`).
- **13 (Firewall Group):** the rules follow Probes that are "rebuilt": the Probe's IPs change in `FleetState::probes` at the Rebuild (the command updates them at once; the reconcile round after any replacement does too), so a firewall step in `reconcile` that reads `FleetProbe` sees the new IPs.
- **Address not assigned yet:** if the Cloud has not assigned the new VM an IPv4 address when it answers (the real Vultr API says `0.0.0.0`), the Probe has no row or column until the next reconcile round fills the address in. The stub assigns addresses at once, so this is not tested.
- **Not verified live:** the create-then-delete sequence against real Vultr (no key). The 24 h is a constant, not a `[thresholds]` key.
