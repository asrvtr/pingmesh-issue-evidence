# 12: Fleet provisioning through the Vultr API

**What to build:**
- **Cloud interface:** the Primary works with Vultr through a Cloud interface: the Vultr API in production, an in-memory stub in tests.
- **Wanted fleet:** config lists the wanted Metros and the OS image.
- **Metro list:** a seed command fills the Metro list from the Vultr API's public region list; the first deployment covers only these.
- **Adding sites later:** the list must also accept extra, non-public sites added by hand later (once API access to them is set up). These are ids that aren't in the public region list, each with a display name and continent. Adding one takes only a config edit and the next reconcile.
- **Plan selection:** the plan is chosen separately for each Metro, from the plans the Cloud interface reports available there:
  - only shared-CPU plans with a public IPv4 address (IPv6-only plans are excluded);
  - the lowest monthly cost wins; ties go to the smaller memory size;
  - a plan pinned in config for a Metro overrides the rule;
  - a Metro with no qualifying plan is reported and skipped.
- **Creating Probes:** the Primary creates a Probe for every missing Metro. Cloud-init installs the Controllers' SSH keys. The Primary then installs the Agent and its systemd unit over SSH and pushes updated peer lists to every Agent.
- **Extra Probes:** reported, and deleted only by an explicit command.
- **Probe list page:** each Probe's Metro, addresses, last successful pull and cursor lag.

**Blocked by:** 10 (Primary role and Transitions).

**Status:** resolved

- [x] Against the Cloud stub, a config with Metros missing from the fleet produces exactly one create call per missing Metro, using the smallest qualifying plan available in that Metro and cloud-init.
- [x] Plan selection with stub data: an IPv6-only plan is never chosen; the cheapest qualifying plan wins; a tie goes to the smaller memory size; a pinned plan overrides the rule; a Metro with no qualifying plan is reported and skipped while the other Metros are still created.
- [x] The Probe list shows each Probe's chosen plan.
- [x] The seed command writes every public region from the stub's region list into the Metro list, and nothing else.
- [x] A Metro added to config later whose id isn't in the public region list:
  - is created on the next reconcile;
  - appears as a new Matrix row and column;
  - is in every Agent's peer list;
  - leaves existing Pairs' history and Baselines unchanged.
- [x] A configured Metro the Cloud stub refuses to provision is reported and skipped, and the other Metros are still created.
- [x] Running the reconcile again creates nothing more.
- [x] A Probe in a Metro removed from config is reported, never deleted. The explicit delete command deletes it.
- [x] After a Probe is added, every Agent receives a peer list that includes it.
- [x] A non-Primary Controller makes no changing calls on the Cloud stub.
- [x] The Probe list page shows every Probe with its last pull and cursor lag.

## Answer

Controller-only change (plus one shared-default fix, below). Tests at Seam 2 with a stub Cloud: `crates/controller/tests/fleet.rs`. The Vultr adapter against a fake Vultr server: `crates/controller/tests/vultr.rs`. Install and push over real SSH: `crates/controller/tests/fleet_ssh.rs`. Config: two tests in `crates/controller/tests/config.rs`.

**What was built:**
- **Cloud interface:** `crates/controller/src/cloud.rs`, trait `Cloud`.
  - Reads are open to every Controller: `regions`, `plans_in(metro)` (priced for that Metro) and `instances(tag)`.
  - `create_instance` and `delete_instance` take a `&PrimaryRole`.
  - `AgentTransport` (in `edges.rs`) gained `apply_config` and `install_agent`, both taking a `&PrimaryRole`. `SshTransport` implements them in `ssh.rs`:
    - install pipes the binary over ssh stdin into `<agent_command>.new`, then `chmod` and `mv`;
    - it then writes `<agent_command> agent systemd-unit` to `ssh.agent_unit_path`;
    - finally it runs `systemctl daemon-reload`, `enable` and `restart`.
- **Vultr adapter:** `crates/controller/src/vultr.rs`, `VultrCloud`. Its module doc lists what is verified and what is not:
  - **Verified against the live public API:** `/regions`, `/plans` and `/regions/{id}/availability`, the `meta.links.next` cursor with `per_page`, and the error body. Fixtures are in `tests/fixtures/vultr/`.
  - **Unverified (no key):** Bearer auth, `GET /instances?tag=`, `POST /instances` (body and `{"instance":…}` reply), `DELETE /instances/{id}`, and the instance fields `main_ip` and `v6_main_ip`. The fixtures for these are in `tests/fixtures/vultr/unverified/` and were written by hand.
  - **Plan facts inferred from the live data:**
    - shared CPU means types `vc2`, `vhf` and `vhp`; anything else, including unknown new types, is never chosen;
    - IPv6-only means the id ends in `-v6`;
    - the per-Metro price comes from `location_cost`;
    - the free-tier plan (`-free`, offered in sea/fra/mia) is left out, because it would otherwise win "cheapest" and cannot host a fleet;
    - bare-metal ids are dropped.
  - **API key:** `[fleet.vultr] api_key` or `VULTR_API_KEY`. It is redacted from Debug output.
- **Fleet:** `crates/controller/src/fleet.rs`. `Controller::reconcile_fleet` runs one round:
  1. list instances by tag (every Controller does this);
  2. create missing Metros (Primary only), using `select_plan` or the pin, with `cloud_init` (the Controllers' keys and chrony);
  3. install the Agent where it is not known installed (installed by this process, or pulled at least once by this Controller);
  4. push peer lists where they changed.

  Other details:
  - **Metro identity:** an instance's region is its Metro.
  - **Extras:** instances in unwanted Metros (or a second one in a Metro) are reported as `extra` and leave the Mesh.
  - **Delete:** `Controller::delete_probe(&role, metro)` deletes an extra and refuses a wanted Metro.
  - **Refresh:** `refresh_fleet` does step 1 only. `run_fleet` runs refresh, waits one collection round, then reconciles every `reconcile_interval_secs` (default 300).
  - **Tables:** `probes` keeps the last known fleet, so a restart while the Cloud is down keeps collecting. `probe_pulls` holds the last successful pull per Probe.
- **Seed:** `fleet::seed_metros` / `seed_metros_file` uses `toml_edit` to write `[[fleet.metros]]` (id, city as name, continent) and keeps the rest of the file and its comments. It refuses if Metros are already listed. CLI commands:
  - `pingmesh controller seed-metros --config FILE` (no key needed);
  - `pingmesh controller delete-probe --config FILE --metro M` (Primary only).
- **Probe list:** `GET /probes` (HTML in the theme) and `GET /api/probes` (`ProbeList`). They show Metro, name, continent, IPv4, IPv6, plan, instance, last pull, cursor lag (now − end of the cursor's Window, flagged "behind" over 4 min) and the last round's notes. Every page header now has a Matrix/Probes view switch.
- **Ordering (merged with ticket 11):** fleet Probes get `ProbeConfig::continent` from their `[[fleet.metros]]` entry, so `order::groups` stays the one source of the display order. The Probe list uses `order::display_order`.

**Tests (criteria in order):**
1. `missing_metros_get_one_create_each_…_and_a_rerun_creates_nothing` (also covers criterion 7).
2. `plan_selection_excludes_ipv6_only_and_dedicated_plans_…` (also covers criterion 3, the plan in JSON and HTML).
3. `the_seed_command_writes_every_public_region_…` (stub), plus `vultr.rs::the_seed_command_writes_the_public_regions_from_the_api_into_the_config` (the real CLI against the fake API with captured fixtures).
4. `a_site_added_by_config_edit_joins_the_mesh_and_leaves_existing_pairs_alone`: the ams→fra cell (state, p50, Baseline) is identical before and after.
5. `a_metro_the_cloud_refuses_or_cannot_serve_is_reported_and_skipped_…`.
6. `a_probe_in_a_metro_removed_from_config_is_reported_never_deleted_until_the_delete_command`.
7. `a_new_probe_gets_into_every_peer_list_once_its_agent_is_installed`, plus the site test above.
8. `a_non_primary_controller_makes_no_changing_calls`: no Cloud mutations, installs or pushes.
9. `the_probe_list_shows_every_probe_with_its_addresses_last_pull_and_cursor_lag`.

Also: `a_restarted_controller_keeps_the_last_known_fleet_while_the_cloud_is_down`, `fleet_probes_are_grouped_by_the_continent_in_their_metro_list`, four adapter tests in `vultr.rs`, and `fleet_ssh.rs`. That last one runs the real binary over real sshd: the copy is byte-identical, the unit matches `agent systemd-unit`, the systemctl calls are recorded, and `apply-config` writes `config.json`.

**Changes to shared things:**
- The `ssh.state_dir` default is now `/var/lib/pingmesh-agent`, the state dir of ticket 06's shipped unit; before, the Controller would have pulled an empty dir. `[[probes]]` is now optional.
- New `[ssh]` keys: `agent_unit_path`, `systemctl_command` and `install_timeout_secs` (default 300).
- `ControllerConfig::fleet` (the `[fleet]` section) is new.
- In the merged ticket 11 test `html.rs`, the `aria-current` list now starts with "Matrix", from the view switch.
- Pushed configs carry `limits: Default::default()`.

**Notes for later tickets:**
- **13 (Firewall Group):** extend `Cloud` and `support/cloud.rs::StubCloud`, whose `CloudCall::is_mutating` is what the non-Primary test checks. The Probe IPs are `FleetProbe.ipv4`/`ipv6`.
- **14 (Rebuild):** the `probes` table and `FleetState` are where a Rebuild goes. `delete_probe` refuses wanted Metros on purpose.
- **15 (upgrades):** reuse `AgentTransport::install_agent`. It restarts the service; to force a re-install, clear `FleetState::installed`.
- **Static `[[probes]]`:** they get no peer pushes, because they have no known IPv4.
- **Not verified live (needs a key and a VM):** the cloud-init (keys for `ssh_user`, root by default, with `- default` kept) and the instance and create shapes. Re-capture the `unverified/` fixtures once a key exists.
