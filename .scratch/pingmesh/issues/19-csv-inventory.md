# 19: CSV Inventory (Vultr API optional)

**What to build:** By default the Controllers learn the Probes from a hand-maintained CSV, not the Vultr API.
- **File:** one row per Metro. Required columns: `metro` and `ipv4`. Optional columns: `ipv6`, `name`, `continent`, `latitude`, `longitude`. Public region ids fall back to the built-in table for name, continent and coordinates.
- **VMs:** provisioned by hand in bulk with the Controllers' shared SSH keys.
- **Reading:** each Controller re-reads its copy of the CSV every reconcile round.
- **Primary:** walks the CSV, installs the Agent over SSH where needed, and pushes peer lists. Rows it can't reach are reported and retried, and never block the others.
- **Rebuild:** a Metro whose address changes counts as a Rebuild. `rebuild-probe --record-only` records one for a VM rebuilt behind the same address.
- **Vultr Inventory:** stays available with `fleet.inventory = "vultr"`.

See ADR-0007 and the spec section "Inventory".

**Blocked by:** None (ticket 12 is done).

**Status:** resolved

- [x] With no API key and `fleet.inventory` left at its default, a CSV of three Metros gives three Probes. The Primary installs and pushes to each; the Matrix, Map, Triage and Probe list show them, with continents and coordinates from the CSV or the built-in table.
- [x] Adding a row adds a Probe; removing one removes it from peer lists and views (its history is kept). No Cloud calls are made in CSV mode.
- [x] Changing a Metro's IP counts as a Rebuild: the Baseline restarts, only loss counts for 24 h, and it is marked on the Probe list and Pair timelines. `rebuild-probe --record-only` does the same without an address change.
- [x] A row that can't be reached over SSH is reported on the Probe list and retried, and the others are unaffected.
- [x] A malformed CSV (missing column, duplicate Metro, bad IP, non-public Metro without coordinates) is reported with the line number, and the last good Inventory stays in use.
- [x] A non-Primary Controller reads the CSV but never installs or pushes.
- [x] `fleet.inventory = "vultr"` keeps ticket 12's behaviour, and its tests still pass.
- [x] Smoke test: Agents in network namespaces listed in a CSV are installed, pushed and shown in the Matrix over real SSH, with no API.

## Answer

Controller-only change, plus testkit helpers for the smoke test. Tests at Seam 2 (fake Agents, manual clock, real ClickHouse, and a `StubCloud` attached only to prove it is never called): `crates/controller/tests/inventory.rs` (nine tests, one of them runs the real CLI). Config: one test in `crates/controller/tests/config.rs`. Smoke: `a_csv_inventory_is_installed_pushed_and_shown_over_real_ssh_with_no_api` in `crates/pingmesh/tests/smoke.rs`.

**What was built:**
- **Config:** `fleet.inventory = "csv" | "vultr"` (`InventorySource`, default `csv`) and `fleet.inventory_csv` (default `/etc/pingmesh/inventory.csv`). In CSV mode no Vultr key is needed and `[[fleet.metros]]` is refused with a message that says to set `inventory = "vultr"`. `seed-metros` refuses in CSV mode.
- **The seam:** `src/inventory.rs`. Both sources produce a `Listing` (the Inventory's Metros as `MetroConfig`s plus `FleetProbe`s). `Controller::adopt` takes it, notices Rebuilds, and stores it.
  - `reconcile_fleet`/`refresh_fleet` dispatch on `fleet.inventory`: `reconcile_csv` (in `inventory.rs`) or `reconcile_vultr` (ticket 12's body, unchanged apart from calling `adopt`).
  - Downstream code reads the Inventory's Metros from `FleetState::metros`, not from `config.fleet.metros`: `probe_config` (continent), `probes()`, the Probe list, and the Map's `metro_infos`. So install, push, collection, Matrix, Map, Triage, Probe list and Rebuild marks do not care which source it is.
- **CSV parsing:** with the `csv` crate, one line per record, so line numbers are the file's own, even with blank lines and `#` comments.
  - Required columns: `metro` and `ipv4`. Optional: `ipv6`, `name`, `continent`, `latitude`, `longitude`. Any other column is refused, so a typo is not silently ignored.
  - A public region falls back to the built-in table for name, continent and position. `coordinates.rs` now also carries the API's city and continent (`public_region_info`).
  - Other ids must give all four.
  - Errors: one `inventory_error` note per problem (`<path>: line N: ...`), then "keeping the last good Inventory (N Probes)". A missing or unreadable file is treated the same way.
  - The last good Inventory's Metros are kept in a new table `inventory` (JSON, ReplacingMergeTree), so a restart while the file is bad keeps names, continents and order. The Probes come from `probes` as before.
- **Identity and Rebuild:** a CSV Probe's instance id is its addresses (`"ipv4"` or `"ipv4 ipv6"`). A changed `ipv4` or `ipv6` is therefore noticed by ticket 14's `observe_replacements` as an `observed` Rebuild (old and new addresses in the mark), on both Controllers. The Agent is installed again and peer lists carry the new address. Plan is empty and instance is not shown on the Probe list for CSV Probes (`source: "csv"`).
- **`rebuild-probe --record-only --metro M`** (`Controller::record_rebuild`), Primary only, works with either Inventory and makes no Cloud call.
  - It records a Rebuild with `observed = false`. Its `new_instance_id` is `<id>#<time>`, so repeated record-only Rebuilds don't replace each other in `probe_rebuilds` (keyed by Metro and new instance).
  - It then installs the Agent and pushes peer lists.
  - In CSV mode, `rebuild-probe` without the flag and `delete-probe` refuse with instructions.
- **Install bookkeeping:** `FleetState::installed` is now `(instance, installed_at)`, and an install counts only if it is at or after the Probe's last Rebuild. A running Primary therefore re-installs after a record-only Rebuild made by the CLI in another process whose install failed. A fresh install also forgets the Metro's `pushed` entry, so the new VM gets its config.
- **Static `[[probes]]`** stay as they were: pulled, never installed or pushed, and they win over a CSV row for the same Metro. The relation is documented in `config.rs` and `inventory.rs`. They were not removed: several ticket 01–17 tests depend on them.

**Tests (criteria in order):**
1. `a_csv_of_three_metros_gives_three_probes_installed_pushed_and_shown_in_every_view`: installs at `root@ipv4`, exact peer lists (IPv6 only when both ends have it), Matrix groups, IPv6 N/A, the Probe list in JSON and HTML, Map positions from the CSV and the table, the Triage thumbnail, no Cloud calls.
2. `adding_a_row_adds_a_probe_and_removing_one_takes_it_out_of_peer_lists_and_views_keeping_its_history`: a removed Probe leaves peer lists, Matrix, Map, Triage, Probe list and pulls. When it is put back at the same address, its old Window shows again and no Rebuild is recorded.
3. `a_metro_whose_address_changes_is_rebuilt_its_baselines_restart_and_the_rebuild_is_marked`: covers both an IPv4 and an IPv6-only change.
   - Healthy at 60 ms with no Baseline 13 h after, while an unrelated Pair is red.
   - 3% loss is red.
   - The Baseline is 60 ms after 24 h, and the past Window keeps 20 ms.
   - The marks show on `/api/rebuilds`, the Probe list (JSON and HTML, "(noticed)") and `/api/pair`.

   Also `record_only_marks_a_vm_rebuilt_behind_the_same_address_as_a_rebuild`, `a_record_only_rebuild_the_command_could_not_finish_is_finished_by_the_running_primary` and `the_record_only_command_records_a_rebuild_on_the_primary_without_any_api` (the real CLI: refused on the non-Primary, refused without `--record-only`, `delete-probe` refused, no API key, API URL dead).
4. `a_row_that_cannot_be_reached_is_reported_and_retried_and_the_others_carry_on`.
5. `a_malformed_csv_is_reported_with_its_line_and_the_last_good_inventory_stays_in_use`: missing column, unknown column, duplicate Metro after a blank and a comment line, bad IPv4, bad IPv6, non-public Metro without coordinates or without anything, out of range, too many values, a missing file, and a restart while the file is bad.
6. `a_non_primary_controller_reads_the_csv_and_pulls_it_but_never_installs_or_pushes` (it also notices the address change as a Rebuild).
7. Every ticket 12–17 test passes with `inventory = "vultr"`: `TestController::start_fleet` sets it, and the TOML tests in `config.rs`, `map_coordinates.rs`, `fleet.rs`, `vultr.rs` and `fleet_ssh.rs` add it. `the_inventory_is_a_csv_file_by_default_and_needs_no_vultr_keys` covers the config.
8. Smoke test, about 2.5 min:
   - Four Lab nodes: three "VMs", each with its own `sshd` (`Sshd::start_in_node`, shared `SshKeys`) and its own disk bind-mounted at the same path, plus one node for the Controllers' network, which the Controller's `ssh` runs in through a PATH wrapper.
   - `pingmesh controller run` reads the CSV and installs the real binary over SSH. A stand-in `systemctl` starts it on that node.
   - The Controller pushes peer lists. Every Pair is measured in a complete Window, continents come from the table and the CSV, and the Probe list says `csv`. The test never configures an Agent itself.

Mutations that each made a test fail (then restored):
- removed rows kept;
- IPv6 left out of the identity;
- replacements not noticed;
- record-only marked `observed`;
- record-only not installing;
- record-only reusing the instance id;
- an install failure stopping the round;
- the duplicate check removed;
- the non-Primary not reading the CSV;
- install time ignored;
- `pushed` not cleared on install;
- the CSV-with-metros check removed;
- the `--record-only` flag ignored;
- the `delete-probe` guard removed;
- the continent fallback wrong;
- the CSV round not installing (the smoke test).

**Notes for later tickets / merges:**
- **Ticket 18 (host firewall):** the smoke test pushes `AgentConfig` to real Agents in Lab nodes. Once the host firewall is on by default, the test's config needs `fleet.firewall = "none"`, or the Controller address `10.77.0.4` (node 3) as a Controller IP. Otherwise the Agents would lock out SSH, or refuse the rule set. `fleet.firewall = "vultr"` should require `fleet.inventory = "vultr"` (`InventorySource`).
- **`NoteKind::InventoryError`** is new (`inventory_error`, "Inventory error" on the page). `ProbeRow::source` can now be `csv`.
- **Switching** `fleet.inventory` on a database that already has Probes changes every instance id's format, so each Probe is noticed as rebuilt once.
- A CSV row that gains an IPv6 address where it had none counts as a Rebuild (the spec says any change of `ipv4` or `ipv6`).
- **Record-only Rebuilds** go into the Primary's ClickHouse only. The other Controller cannot notice a VM rebuilt behind the same address, so its Baselines for that Probe carry on.
- A Controller that has only static `[[probes]]` reads the default CSV path every round and reports a missing file on the Probe list. A file with only the header row is an empty Inventory.
