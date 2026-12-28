# 18: Host firewall with nftables

**What to build:** Each Probe firewalls itself. The Primary already pushes each Agent its peer list. Now the push also carries the Controllers' IPs, admin ranges and whether the firewall is on. The Agent applies the rules to its host as one nftables table it owns:
- the Agent's TCP port is reachable only from Probe IPs;
- SSH is reachable only from Controller IPs and the admin ranges;
- ICMP is allowed from anywhere;
- everything else inbound is dropped;
- established and related traffic, loopback and ICMPv6 neighbour discovery are always allowed;
- all of this applies to both IPv4 and IPv6.

The Agent never locks out the session that pushed the config. It refuses a rule set that wouldn't allow SSH from that session's address, keeps the previous rules and reports why. `fleet.firewall` chooses `host` (default), `vultr` (ticket 13's Firewall Group, kept as an option) or `none`. See ADR-0006 and the spec section "Firewall".

**Blocked by:** None (tickets 12 and 13 are done).

**Status:** resolved

- [x] Agent seam: an Agent in a network namespace given a firewall config lets in the Agent port only from its peers and SSH only from the Controller and admin addresses, and drops other inbound traffic. Its peers' Pings still work in both directions.
- [x] Agent seam: a config that would block SSH from the pushing session's address is refused. The previous rules stay in place and the refusal is visible in `apply-config`'s exit status and message.
- [x] Agent seam: adding or removing a peer in a new config updates the rules; turning the firewall off removes the Agent's table. Tables the Agent doesn't own are never touched.
- [x] Controller seam: with `fleet.firewall = "host"` the pushed config carries the Controller IPs and admin ranges, and every Agent's peer list follows Probes being added, removed and rebuilt.
- [x] Controller seam: with `fleet.firewall = "vultr"` the Firewall Group behaviour from ticket 13 still holds and no host firewall is pushed. With `none`, neither is used.
- [x] A non-Primary Controller never pushes firewall config.

## Answer

**Agent** (`crates/agent/src/firewall.rs`; tests at Seam 1 in `crates/agent/tests/firewall.rs`):
- The Agent owns one nftables table, `inet pingmesh`, and touches no other. Each apply is one `nft -f -` batch: `add table`, `delete table`, then the whole table again. The host has the old rules or the new ones, never a mix.
- The input chain has `policy drop` and accepts, in order:
  - `ct state established,related`, `iif lo`, and all ICMP and ICMPv6 (so neighbour discovery too);
  - the Agent's `tcp_port` from the peers' addresses;
  - `ssh_port` from `controller_ips` and `admin_cidrs`.
- The address lists are interval sets with `auto-merge`, so ranges and overlapping or repeated entries (a Controller IP inside an admin range) load fine.
- **`apply-config`** handles the firewall before it stores the config:
  1. With a firewall, it reads `SSH_CONNECTION`. It refuses the rules if the client address isn't let in by `controller_ips` or `admin_cidrs`, or if the session's server port isn't `ssh_port`. A loopback client, or a client on the host's own address, counts as let in. An unparsable value is refused.
  2. On refusal or an nft error it exits non-zero and prints why, e.g. `refusing the firewall: it would not let in SSH from 10.77.0.3, the address this config was pushed from (...); keeping the previous rules`.
  3. A refused config is not stored at all, so the previous rules and the previous peers stay together.
  4. Without `SSH_CONNECTION` (a local run) it applies.
  5. With the firewall off, it deletes the table if `nft list table inet pingmesh` finds one. A host without nft, or without the table, needs nothing.
- **`run`** applies the stored config's firewall (or removal) once at start, so a reboot or restart restores the rules. A failure there is logged and the Agent keeps running.

**Contract** (`crates/export`): `AgentConfig.firewall: Option<HostFirewall>` (`#[serde(default, skip_serializing_if = "Option::is_none")]`). `HostFirewall` has `controller_ips: Vec<IpAddr>`, `admin_cidrs: Vec<Cidr>` (default empty) and `ssh_port: u16` (default 22). There is also a new `Cidr` type (`addr/len` text; a bare address is /32 or /128; host bits are cleared). `None` means off. The change is additive, so `FORMAT_VERSION` is unchanged. An Agent older than this ignores the field. **Upgrade Agents before turning the host firewall on**: an old Agent reports the push as accepted but applies no rules.

**Controller** (`crates/controller/src/host_firewall.rs`; tests at Seam 2 in `crates/controller/tests/host_firewall.rs`, plus `config.rs::the_fleet_section_chooses_the_firewall_and_takes_admin_ranges`):
- New config keys:
  - `fleet.firewall`: `"host"` (default), `"vultr"` or `"none"` (`FirewallMode`);
  - `fleet.admin_cidrs`: a list of `Cidr`.
  - `"vultr"` without the Vultr Inventory is a config error. Until ticket 19 lands, that means "without `[[fleet.metros]]`".
- **`host`:** `install_and_push` builds the firewall once per round and puts it in every pushed config: `controller_ips`, `admin_cidrs`, and `ssh_port = ssh.port` (default 22). The rules follow the peer lists, so adding, removing or rebuilding a Probe re-pushes its peers' configs. Without `controller_ips`, no firewall is pushed (an Agent that has one removes it). A `firewall_not_pushed` note then appears on the Probe list ("Firewall not pushed").
- **`vultr`:** ticket 13's reconciler runs only in this mode. Its wanted rules now also open SSH to each admin range. No host firewall is pushed.
- **`none`:** neither mechanism is used.
- Only the Primary pushes, so a non-Primary never sends firewall config.
- Ticket 13's tests (`firewall.rs`, `rebuild.rs`, `vultr.rs`) now set `fleet.firewall = Vultr`.
- `fleet_ssh.rs` now sets `firewall = "none"`. Its "Probe" is the host's own namespace, and it expects a round with no notes.

**Tests (criteria in order):**
1. `a_firewalled_probe_lets_in_its_peers_to_the_agent_port_and_controllers_and_admins_to_ssh_only`: a 6-node Lab with an access matrix of real handshakes. Port 22 is a plain listener, and a port 8080 checks that everything else is dropped. It then waits for a full Window: the peer's Pings are fully answered both ways over TCP, ICMP and Payload, and a stranger running an Agent gets ICMP answers but no TCP ones.
2. `a_firewall_that_would_shut_out_the_pushing_session_is_refused_and_the_previous_rules_stay`: a mistyped Controller IP, a wrong SSH port and (with IPv6) a v6 session against v4-only rules are each refused with a non-zero exit and a message naming the address or port. The old rules hold and the refused config's new peer is not pinged. The same config run locally is applied.
3. `peer_changes_update_the_rules_a_restart_restores_them_and_off_removes_them_leaving_other_tables_alone`: a peer swap updates the rules. After the table is deleted (as by a reboot), a restarted Agent restores it. Turning the firewall off removes the table. An operator's `inet operator` table is byte-identical throughout.
4. `with_the_host_firewall_every_push_carries_the_controllers_and_admin_ranges_and_peers_follow_the_fleet` (add, rebuild, remove), `the_host_firewall_opens_ssh_on_the_port_the_controllers_use`, and `without_controller_addresses_no_host_firewall_is_pushed_and_the_probe_list_says_why`.
5. `with_the_vultr_firewall_the_group_is_kept_with_the_admin_ranges_and_no_host_firewall_is_pushed`, `with_no_firewall_neither_mechanism_is_used`, and ticket 13's tests unchanged apart from choosing `vultr`.
6. `a_non_primary_controller_never_pushes_firewall_config`.

**Notes:**
- This sandbox's kernel has no IPv6, so the IPv6 halves of the Agent tests are skipped here. They run where the Lab has IPv6. The IPv6 rules (`ip6 saddr @...`) do load on this kernel.
- Rules are not re-checked over a real SSH session in a test: a real push in the host namespace would firewall the shared machine. The Agent reads sshd's standard `SSH_CONNECTION`. If `ssh.agent_command` is ever wrapped in `sudo`, its `env_keep` must keep `SSH_CONNECTION`, or every firewall push is applied as a local run, without the guard.
- From boot until the Agent starts, a Probe has no rules (nftables doesn't persist). Switching from `vultr` to `host` leaves the Vultr group attached; detach it by hand.
- The rules don't open DHCPv6 replies. Vultr assigns IPv6 by SLAAC (router advertisements are ICMPv6, which is open), but an image that uses DHCPv6 would need a rule. This hasn't been checked on a live VM.
- **For the merge with ticket 19:** every new `AgentConfig { .. }` literal needs `firewall: None` (or the wanted firewall). Replace the `vultr` check in `FleetConfig::check` with `inventory == vultr`. CSV mode gets the host firewall for free if it pushes through `install_and_push`.
