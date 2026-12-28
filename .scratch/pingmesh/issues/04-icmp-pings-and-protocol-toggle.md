# 04: ICMP Pings and protocol toggle

**What to build:**
- Agents also send ICMP echo Pings once per second to every peer. The kernel answers them.
- Windows gain a protocol dimension (TCP, ICMP).
- The Matrix is still coloured by TCP by default. A toggle recolours it using ICMP, applying the same state rules and Baselines per protocol.

**Blocked by:** 01 (Tracer bullet).

**Status:** resolved

- [x] Agents in network namespaces export separate TCP and ICMP Windows for each Pair.
- [x] A netem rule that drops only ICMP makes the ICMP view Degraded or Unreachable while the TCP view stays Healthy, and the reverse.
- [x] Baselines are computed per protocol.
- [x] The Matrix JSON and HTML accept a protocol choice; TCP is the default.

## Answer

- **Agent:** `crates/agent/src/icmp.rs` sends one ICMP echo request per second to each peer, on its own socket connected to the peer. It uses an unprivileged ICMP datagram socket if `net.ipv4.ping_group_range` allows one, and a raw socket (CAP_NET_RAW) if not. Replies are matched by sequence number and a per-Ping token, not by echo id, because a datagram socket's kernel rewrites the id. The timeout is the same 900 ms as TCP. A failed send (e.g. a local firewall drop) counts as sent and unanswered. Only failing to open a socket means no Ping was sent. `run.rs` now runs one pinger per peer per protocol (`PROTOCOLS`), and the aggregator keys Pair entries by (destination, protocol). The export contract already had `protocol`, so `FORMAT_VERSION` is unchanged.
- **Controller:** nothing to change. `?protocol=tcp|icmp|payload` on `/api/matrix` and the HTML Matrix (TCP by default) came with ticket 01, and the store keys Windows by protocol.
- **Tests:**
  - `crates/agent/tests/black_box.rs`: `tcp_and_icmp_pings_get_separate_windows_and_each_can_fail_alone` drops only ICMP on ams→fra and only TCP on ams→lhr. It checks separate TCP and ICMP entries per peer, that each impairment hits only its protocol, and that the reverse Pairs are clean. The blocked-Pair test now checks both protocols.
  - `crates/controller/tests/matrix.rs`: `the_tcp_and_icmp_views_are_each_coloured_by_their_own_pings` checks ICMP-only and TCP-only loss in each view, with TCP as the default.
  - testkit gained `Impairment::BlockIcmp` and `Impairment::BlockTcp` (nftables `meta l4proto`). The criterion says netem, but this sandbox has none, so the tests block with nftables.
- **Baselines per protocol (ticked after ticket 03):** `merged_histograms` is queried per (family, protocol), so TCP and ICMP have independent Baselines. Test: `tcp_and_icmp_have_independent_baselines` in `crates/controller/tests/degraded.rs` (ICMP history 50 ms, TCP 20 ms; TCP now 27 ms is yellow, ICMP now 52 ms is Healthy; either would come out differently against the other's Baseline). A 24 ms TCP p50 would not be yellow at a 20 ms Baseline, because the 5 ms floor beats 10% there. "Degraded" in the second criterion came with ticket 03; in this ticket a dropped protocol shows as Unreachable.
- **For ticket 05 (IPv6):** `icmp::ping` takes an `IpAddr` and returns `Unsupported` for IPv6 for now. That needs ICMPv6 (types 128/129; raw v6 sockets get no IP header, and the kernel fills in the checksum). The aggregator still hard-codes `Family::Ipv4`.
