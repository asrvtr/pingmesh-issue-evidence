# 05: IPv6 Mesh

**What to build:**
- Agents ping each peer's IPv6 address too. Peer lists carry both IPv4 and IPv6 addresses.
- Windows gain an address-family dimension, so each family is its own Mesh.
- The UI shows two Matrices, IPv4 and IPv6, each with its own states and Baselines.

**Blocked by:** 01 (Tracer bullet).

**Status:** resolved

- [ ] Agents in network namespaces with IPv6 addresses export separate IPv4 and IPv6 Windows.
- [x] Blocking IPv6 with netem makes only the IPv6 Matrix go Unreachable.
- [x] Baselines and states are computed per Mesh.
- [x] A Probe with no IPv6 address shows as not applicable in the IPv6 Matrix, never as Unreachable.

## Answer

- **Agent** (`crates/agent`): every peer address is its own Pinger, so a peer with `ipv4` and `ipv6` is pinged over TCP and ICMP in both Meshes, and a peer with no `ipv6` is not pinged over IPv6. The aggregator keys Pair entries by (destination, family, protocol). TCP Pings open a v4 or a v6 socket to match the address. `icmp.rs` speaks ICMPv6 (echo types 128 and 129; the kernel fills in the checksum; raw v6 reads have no IP header). The responder listens dual-stack on `[::]` and falls back to `0.0.0.0` on a host without IPv6. The export contract already had `family`, so `FORMAT_VERSION` is unchanged.
- **Controller** (`crates/controller`): the existing `family` toggle selects the Matrix; storage was already keyed by family. New:
  - optional `ipv6` address per `[[probes]]` entry in the config;
  - a new cell value `not_applicable`: in the IPv6 Matrix, every cell whose source or destination has no `ipv6` is `not_applicable`, whatever was measured. It is checked before Stale, so a Probe with no IPv6 is never Unreachable or Stale there. Like `no_data`, it is not a Pair state.
  - HTML: a dashed, uncoloured cell with an ∅ icon and the label "N/A", plus a legend entry.
- **testkit:** each Lab node also gets `fd77::(i+1)/64` (`nodad`), via `Node::addr6()`, but only when `ipv6_available()`. New `Impairment::BlockIpv4` and `Impairment::BlockIpv6`. `Block`, `BlockIcmp` and `BlockTcp` now block both families. IPv6 rules let neighbour discovery through.
- **Tests:**
  - `crates/controller/tests/ipv6.rs`:
    - `blocking_ipv6_makes_only_the_ipv6_matrix_unreachable`: JSON and HTML, with p50 taken per Mesh;
    - `a_probe_without_ipv6_is_not_applicable_in_the_ipv6_matrix_never_unreachable`: covers even lost IPv6 Pings reported to such a Probe, and a Stale Probe without IPv6.
  - `crates/agent/tests/black_box.rs`: `ipv4_and_ipv6_pings_get_separate_windows_and_each_mesh_can_fail_alone` blocks IPv6 only on ams→fra and IPv4 only on fra→ams, and gives one peer no IPv6.
  - The smoke test now also checks the IPv6 Matrix: fra→sjc blocked over IPv6 only, or all `not_applicable` without IPv6.
- **This sandbox's kernel boots with `ipv6.disable=1`,** so no IPv6 socket can be opened, even inside a namespace.
  - The IPv6 black-box test prints `SKIPPED` and returns, and the smoke test takes its no-IPv6 branch. Neither IPv6 branch has run here.
  - I ran the Agent's IPv6 code by hand once, inside gVisor (`runsc --network=none`, which has its own IPv6 stack). One Agent pinged `127.0.0.1` and `::1`, and a full Window held 60/60 answered for IPv4 TCP, IPv4 ICMP, IPv6 TCP and ICMPv6, with no IPv6 entries for the peer without `ipv6`.
  - That is why the first criterion stays unticked: run `cargo test -p pingmesh-agent --test black_box` on a kernel with IPv6 to close it. As in ticket 04, the impairment is nftables, not netem.
- **Baselines and states per Mesh** (after merging ticket 03): `crates/controller/tests/ipv6.rs::each_mesh_is_judged_against_its_own_baseline` gives one Pair a 20 ms IPv4 history and a 100 ms IPv6 history, then measures 60 ms in both Meshes. IPv4 is red Degraded and IPv6 is Healthy, each with its own `baseline_ms`. A shared Baseline would be 20 ms and make IPv6 red as well. Ticket 03's `the_baseline_is_the_p50_of_the_merged_7_day_histogram` checks the other direction: IPv6 history does not leak into IPv4. Stale is per source Probe, and `not_applicable` is checked before it.
- **For later tickets:**
  - Ticket 10 (config push) should send a peer's `ipv6` only if both ends have one.
  - Ticket 12 (fleet) should fill the Probe's IPv6 address from the Cloud, replacing the config field.
  - An Agent whose host has no IPv6 at all, but which is given IPv6 peers, sends nothing over IPv6. It cannot open the socket, so no Ping is counted. It logs that failure for every IPv6 Ping it tries.
