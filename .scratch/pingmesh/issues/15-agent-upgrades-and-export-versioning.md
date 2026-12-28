# 15: Agent upgrades and export format versioning

**What to build:**
- The Primary rolls a new Agent version out to the fleet over SSH, one Probe at a time: replace the binary, restart the unit, confirm a successful `export`, then move on.
- Controllers accept the current export format version and the previous one, so a fleet running mixed versions keeps working during a rollout.
- The rollout stops if a Probe fails to come back.

**Blocked by:** 12 (Fleet provisioning through the Vultr API).

**Status:** resolved

- [x] A Controller fed exports in the current and previous format versions stores both correctly. An unknown version is rejected with a clear error and nothing is stored.
- [x] A rollout upgrades Probes one by one and stops at the first Probe that fails its post-upgrade `export`.
- [x] A non-Primary Controller never upgrades Agents.
- [x] Smoke test: upgrading one Agent in the network-namespace setup keeps its row Healthy across the upgrade, apart from at most one Window.

## Answer

**Versioning (decided in ADR-0005, `docs/adr/0005-export-format-versioning.md`; code in `crates/export/src/versions.rs`):**
- Version 1 is the first released format.
- **No bump for additive changes.** A new field that older readers ignore and newer readers default (`#[serde(default)]`) needs no bump. Ticket 09's health field is one.
- **Bump for anything an older Controller would misread.** That means a field removed, renamed or made mandatory, a changed meaning or unit, or other bucket edges or encoding.
- **A bump keeps a reader for the previous version.** The previous version's shape moves into `versions.rs` with a conversion into the current `Window`. The reader from two versions back is deleted.
- **Rollout order:** Controllers first, then Agents, and one bump per rollout. An upgraded Agent still exports the Windows its previous version buffered, in that version.
- **`pingmesh_export::decode_line(line)`** is what the Controller's `parse_export` now uses. It replaces the version check in `check_window`. It reads the current version and the previous one, if this build has one. Any other version is `DecodeError::UnsupportedVersion`, and its message names the versions read and says "upgrade the Controllers before the Agents". The whole stream is refused and the cursor stays, so nothing is stored or lost.
- **Test-only v0:** there is no real previous version yet. The cargo feature `test-format-v0` on `pingmesh-export` makes version 0 the previous version: version 1 with dense histograms, modelled on the pre-release shape. The controller's dev-dependency turns it on, so Controller tests (and anything else built by `cargo test --workspace`, through feature unification) read v0. Production builds do not. Delete the feature at the first real bump. (Deleted by ticket 24, which made version 1 the real previous version.)

**Upgrades (`crates/controller/src/upgrade.rs`):**
- `Controller::upgrade_agents(&AgentRelease { binary, version }, only: Option<&str>) -> Rollout { upgraded, failed: Option<{metro, reason}>, not_attempted }`.
- It refuses unless this Controller is the Primary, before touching anything.
- It works through `probes()` in order, one Probe at a time:
  1. `install_agent` (ticket 12: copy, unit, `systemctl restart`);
  2. `agent_version` must equal the release's version;
  3. an ordinary pull (`collect_probe`: stored, cursor moved) must succeed.
- The first failure stops the rollout.
- **CLI:** `pingmesh controller upgrade-agents --config FILE [--metro METRO]` (Primary only).
  - It rolls out `fleet.agent_binary`, or this binary, and learns the release version by running `<binary> agent version` locally.
  - It refreshes the fleet from the Cloud first, then prints `upgraded <metro>` for each Probe.
  - It exits non-zero naming the failed Probe and the Probes not attempted.
- **`AgentTransport::agent_version(probe)`** is new, with a default impl that returns an error, so other implementors still compile. `SshTransport` runs `<agent_command> agent version`. `run_remote` now returns stdout.
- **Agent:** `pingmesh agent version` prints `pingmesh <crate version> (export format <FORMAT_VERSION>)`.
- **Limit:** the checks show the new binary runs on the Probe and its state dir exports. They do not prove the restarted service stays up. A crash-looping `run` shows as a Stale row from the next Window on.

**Tests:**
- Criterion 1: `crates/controller/tests/versions.rs`.
  - `exports_in_the_current_and_the_previous_format_version_are_both_stored`: a hand-written v0 stream and a current one, checked through the Matrix (counts, p50, state) and the cursors.
  - `an_unknown_format_version_is_refused_with_a_clear_error_and_nothing_is_stored`: version `FORMAT_VERSION+1` after a good Window. The error text is checked, the row stays Stale and the cursor is unchanged; once re-served, the Window is stored.
  - Plus a unit test, `versions::tests::a_production_build_reads_version_1_only`. It runs under `cargo test -p pingmesh-export` only, because the workspace test build turns on the v0 feature.
- Criterion 2: `crates/controller/tests/upgrade.rs`.
  - `a_rollout_upgrades_probes_one_by_one_and_stops_at_the_first_that_fails_its_export` checks the ordered transport events (install, version, export for each Probe), the report and the Matrix.
  - `a_probe_still_answering_with_another_version_stops_the_rollout`.
  - `a_rollout_can_be_limited_to_one_probe`.
- Criterion 3: `upgrade.rs::a_non_primary_controller_never_upgrades_agents`. It gets an error and the transport records no calls at all.
- Real SSH: `fleet_ssh.rs::the_primary_upgrades_an_agent_over_ssh_and_checks_its_version_and_export`. It checks the copy, the systemctl calls, the version over ssh and `last-export`, and that a release with another version stops at the Probe.
- Criterion 4: `crates/pingmesh/tests/smoke.rs::upgrading_one_agent_keeps_its_row_healthy_over_real_ssh`, about 4 minutes, running in parallel with the first smoke test.
  - `controller run` collects throughout.
  - `controller upgrade-agents --metro sjc` runs over real SSH. A stand-in `systemctl` restarts sjc's Agent in its namespace from the newly installed binary; the test checks the inode changed and `/proc/<pid>/exe`.
  - sjc's row (IPv4 TCP) is checked in the Windows before, during and after the upgrade. At most one Window is not Healthy, and the one after is Healthy.
- **Config push in the smoke test:** the spec's "one config push" is not repeated there. Static `[[probes]]` get no pushes. `apply-config` over real SSH is covered by `fleet_ssh.rs` (ticket 12).

**Support and testkit additions:**
- `FakeTransport` has these additions:
  - `events()`: every export, install, version and apply-config, in order;
  - `installing_gives_version(path, version)`;
  - `installs_change_nothing_on(metro)`;
  - `OLD_AGENT_VERSION`.
- testkit `Agent` has `pid()` and `node()`.

**Notes for later tickets:**
- Ticket 09's `#[serde(default)]` health field needs no bump. The v0 reader converts through `serde_json::Value` into the current `Window`, so new defaulted fields need no change there.
- An automatic rollout (for example, the Primary noticing Agents older than itself) could call `upgrade_agents` from `run_fleet`. For now a rollout is an explicit command.

## Independent review remediation (2026-12-21)

Rollout-review blockers B1/B2 fixed in `0a97009`, test-first:

- **Executable probe-first rollback.** `deploy/upgrade-cluster.sh` gained `--rollback`: it leaves the Controllers untouched, checks installed Controllers are on the same build, uploads the target older binary to the Primary (`/usr/local/bin/pingmesh.rollback`), and runs `upgrade-agents --binary ... --rollback` on the Primary. The Controller CLI gained `--binary PATH` and `--rollback`; `upgrade-agents` now also refuses an Agent release whose `(export format N)` is not readable by this Controller before touching any Probe (`AgentRelease::export_format`, test `an_agent_release_this_controller_cannot_read_is_refused_before_touching_any_probe`). Tests in `deploy/tests/test_upgrade.py`: `test_rollback_rolls_back_only_the_probes_with_the_old_binary_and_clear_windows`, `test_rollback_dry_run_changes_nothing`, `test_rollback_refuses_controllers_only_and_cleans_up_a_failed_probe_rollback`.
- **Safe Agent state handling.** New `AgentTransport::clear_agent_windows` (implemented by `SshTransport`) stops the Agent service, then removes only `<state-dir>/windows/*.json`, preserving `config.json` and `last-export`; `SshTransport` builds this command with quoted paths (unit test `ssh::tests::clearing_windows_stops_the_agent_then_removes_only_buffered_windows` checks stop-before-remove, preserved config/last-export, and that non-JSON files stay). Rollout runs `clear_agent_windows` before `install_agent` when `rollback` is set (`crates/controller/tests/upgrade.rs::a_rollback_clears_buffered_windows_on_each_probe_before_installing_the_older_agent`), so `--rollback` is a working Probes-first path while newer Controllers remain. README and script header now give the correct order (`--rollback` first, then `--controllers-only`), and explicitly say `pingmesh agent export` only prints NDJSON and is not a drain; clearing the whole state directory is documented as wrong because it removes `config.json`.
- **Test/maintenance:** CLI flag parser tests cover `--rollback`/`--binary` and duplicate/missing flags; `FakeTransport` records `clear-windows <metro>` and clears its fake buffered Windows.
