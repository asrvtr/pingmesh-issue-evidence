# 13: Firewall Group reconciliation

**What to build:** The Primary keeps one Vultr Firewall Group in line with the fleet and attaches it to every Probe:
- the Agent's TCP port is reachable only from Probe IPs;
- SSH is reachable only from Controller IPs;
- ICMP is allowed from anywhere;
- the rules apply to both IPv4 and IPv6.

The rules follow when Probes are added, removed or rebuilt.

**Blocked by:** 12 (Fleet provisioning through the Vultr API).

**Status:** resolved

- [x] Against the Cloud stub, the firewall group ends up with exactly the wanted rules for both address families.
- [x] Adding a Probe adds its IPs; removing one removes them.
- [x] Rules added by hand that aren't wanted are removed on the next reconcile.
- [x] Every Probe has the group attached.
- [x] A non-Primary Controller never changes the firewall group.

## Answer

Controller-only change. Tests at Seam 2 with the stub Cloud: `crates/controller/tests/firewall.rs`. The Vultr adapter against the fake Vultr server: three new tests in `crates/controller/tests/vultr.rs`. Config: one test in `crates/controller/tests/config.rs`.

**What was built:**
- **Cloud interface** (`src/cloud.rs`): new types `FirewallGroup`, `FirewallRule` (family, protocol, port, subnet, subnet_size, source), `ExistingRule` (rule plus the Cloud's id) and `IpFamily`. New trait methods:
  - reads, open to every Controller: `firewall_groups`, `firewall_rules(group_id)`;
  - changes, each taking a `&PrimaryRole`: `create_firewall_group`, `add_firewall_rule`, `delete_firewall_rule`, `attach_firewall_group(instance_id, group_id)`.
  - `Instance` gained `firewall_group_id: Option<String>`.
- **Reconciler** (`src/firewall.rs`, called from `reconcile` in `fleet.rs` after the Probes are known and before install and push). Each round, Primary only:
  1. finds the group by name (`fleet.firewall_group`, default `pingmesh`), creating it if missing;
  2. adds the wanted rules that are missing, then deletes every rule that is not wanted (hand-added rules, rules of departed Probes, second copies);
  3. attaches the group to every Probe that does not have it, after the rules are in place.
- **Wanted rules**, derived each round from the Probes' actual addresses (so adding, removing and rebuilding need no bookkeeping):
  - TCP `fleet.agent_tcp_port` from each Probe's IPv4 (/32) and IPv6 (/128);
  - TCP 22 from each of `fleet.controller_ips`;
  - ICMP from `0.0.0.0/0` and `::/0`.
- **Config:** `fleet.controller_ips` (list of IPs, both families) and `fleet.firewall_group`. **Without `controller_ips` the group is not touched at all**, because a group lacking the Controllers' own addresses would lock the Primary out. This also leaves every existing fleet config behaving as before.
- **Failures:** a refused or failed call becomes a `firewall_failed` note (new `NoteKind`, shown on the Probe list page) and is retried next round. The rest of the round still runs.
- **Vultr adapter** (`src/vultr.rs`), all unverified (no key), with hand-written fixtures in `tests/fixtures/vultr/unverified/` (`firewall-groups.json`, `firewall-rules.json`, `create-firewall-group.json`, `create-firewall-rule.json`):
  - `GET /firewalls` (`firewall_groups`) and `POST /firewalls` with `{"description"}`;
  - `GET`/`POST /firewalls/{id}/rules` and `DELETE /firewalls/{id}/rules/{rule_id}`; the POST body is `ip_type`, `protocol`, `subnet`, `subnet_size`, `notes`, plus `port` (omitted for ICMP) and `source` (omitted when empty); rule ids are numbers in the API and are kept as text;
  - `PATCH /instances/{id}` with `{"firewall_group_id"}`, and the instance field `firewall_group_id` when listing. A rule with a named source (e.g. `cloudflare`) or an unreadable subnet keeps that in `source`, so it never equals a wanted rule and is removed.
- **StubCloud** (`tests/support/cloud.rs`): holds Firewall Groups, with setup helpers `with_firewall_group`, `with_firewall_rule` and `add_rule_by_hand` / `remove_rule_by_hand`, `refuse_firewall_changes` and `replace_instance` (a Rebuild-like swap of the VM); inspectors `firewall_rules_of`, `firewall_group_names` and `firewall_group_of`. Rules are written as text (`v4 tcp 7070 198.51.100.1/32`, via `rule` / `describe_rule`). The four changing calls are `CloudCall::is_mutating`.

**Tests (criteria in order):**
1. `the_group_ends_up_with_exactly_the_wanted_rules_for_both_families_and_every_probe_has_it` (the expected rules are a hand-worked literal list; also criterion 4).
2. `adding_a_probe_adds_its_addresses_and_removing_one_removes_them`, and `a_rebuilt_probes_new_addresses_replace_its_old_ones_and_the_new_vm_gets_the_group`.
3. `rules_added_by_hand_that_are_not_wanted_are_removed_and_wanted_ones_are_kept` (also a later hand-added rule, a hand-removed wanted rule, and a duplicate).
4. Test 1, plus the attach in the rebuild test.
5. `a_non_primary_controller_never_changes_the_firewall_group` (group wrong in every way, no changing call).

Also: `a_converged_group_is_left_alone_by_every_later_reconcile` (a second reconcile makes no changing call; the group's rules are all in before the first attach), `without_controller_addresses_the_group_is_not_touched_…`, `a_refused_change_is_reported_and_retried_on_the_next_round`, and the adapter tests `firewall_groups_and_their_rules_are_read_…`, `the_primary_creates_groups_adds_and_removes_rules_and_attaches_through_the_api` and `the_controller_keeps_the_firewall_group_in_line_through_the_api`.

**Notes for later tickets:**
- "A second reconcile makes no calls" is met for changing calls only: every round still reads the groups and rules, because that is how hand-added rules are found.
- **Vultr limits a Firewall Group to 50 rules.** The fixed rules are two for ICMP and one per Controller IP; each Probe adds up to two. With two Controller IPs it is full at 23 Probes, so the whole public region list needs the limit raised through Vultr support. Until then Vultr refuses the extra rules and a `firewall_failed` note appears each round. Not checked live.
- A new VM's addresses may not be assigned when it is created; its rules follow in the round after the Cloud reports them. It gets the group at once.
- **14 (Rebuild):** nothing to call. The group is derived from the Cloud's actual instances each round, so a replaced VM is let in and attached by the next reconcile. If Rebuild wants it sooner, `reconcile_fleet` does it.
- Extra Probes (instances in Metros not in `fleet.metros`) are not attached and have no rules.
- `Instance` has a new field, so any other code building one must set `firewall_group_id`.


## Comments

- **STAMP follow-up:** the Vultr Firewall Group now also opens `fleet.agent_udp_port` (default 7071) over UDP from each Probe's IPv4 and IPv6 addresses, for both families, alongside the TCP Agent port; `agent_tcp_port` / `agent_udp_port` are used from `FleetConfig` (tested with non-default ports), and the module docs / README rule-cap note are corrected. Because each dual-stack Probe now takes four rules (TCP and UDP for v4 and v6), the 50-rule group fills at about 10 Probes with two Controllers' four addresses and one admin range; the full public-region fleet uses the default host firewall (ADR-0006).

## Review remediation (2026-12-21)

- `reconcile_firewall` now refuses a wanted rule set over Vultr's 50-rule limit before creating/changing anything, and if any wanted rule add fails it stops before deleting rules or attaching the group to any Probe (so an incomplete group cannot lock the fleet out). Tests: `a_failed_rule_add_never_attaches_an_incomplete_group_to_any_probe`, `a_wanted_set_over_vultrs_fifty_rule_limit_is_refused_before_any_change`.
- Switching `fleet.firewall` away from `"vultr"` detaches Pingmesh's own configured group via `Cloud::detach_firewall_group` (Vultr `PATCH /instances/{id} {"firewall_group_id": ""}`), but only from managed Probes and only when the attached group id is the configured `fleet.firewall_group` found by name. Extra instances and an operator's other Firewall Groups are left alone; the check runs every round so a rebuilt or newly managed Probe carrying a stale Pingmesh group is detached. Tests: `switching_away_from_vultr_detaches_the_group_from_every_probe`, `switching_away_from_vultr_detaches_only_its_own_group_from_managed_probes`, `leaving_vultr_never_detaches_an_operators_own_group_even_with_no_firewall`, `a_failed_detach_is_reported_and_retried_on_the_next_round`, `a_failed_group_listing_while_detaching_is_reported_and_retried`, `a_stale_own_group_on_a_rebuilt_probe_is_detached_even_after_leaving_vultr`, and the Vultr API test. README documents that Vultr Inventory mode needs API read access on both Controllers.
- **Owner decision still open:** the ~10 dual-stack Probe Vultr limit remains documented; Vultr mode for a larger fleet needs a limit increase or the default host firewall.

## Independent review remediation (2026-12-21)

Triage of rollout-review firewall findings in `0a97009`:

- **Duplicate group descriptions hardened.** `firewall::named_group` refuses to guess when more than one Cloud Firewall Group has the configured `fleet.firewall_group` description, reporting a `firewall_failed` note and making no mutating call in both `vultr` reconcile and detach-away modes. Test: `crates/controller/tests/firewall.rs::duplicate_group_names_refuse_to_guess_when_detaching_or_reconciling` (extended both ways). This closes the duplicate-name ambiguity rather than detaching whichever group happens to be first.
- **CSV inventory switch and group rename are documented operational limits, not code paths.** `reconcile_csv` is deliberately Cloud-free (CSV mode has no Vultr API key; `tests/inventory.rs` asserts the Cloud is never called), so switching `fleet.inventory` to `"csv"` cannot automatically detach a stale Pingmesh Vultr group. Group identity is its configured description; renaming the group or changing `fleet.firewall_group` makes the old group unrecognizable. README now tells the operator to detach Pingmesh's old group manually in the Vultr console/API before switching to CSV or after renaming/changing the configured name; adding Cloud calls to CSV mode or guessing by rules was rejected as violating the no-API-in-CSV contract and risking operator groups.
- **Remaining live-evidence gap:** `PATCH /instances/{id} {"firewall_group_id": ""}` is still exercised only against the stub/fake Vultr API, not a live Vultr account (no production mutation allowed in remediation); left for live verification.
