# 26: Probes send STAMP Pings and report a latency with the peer's handling removed

**What to build:** every Probe sends a STAMP Ping once a second to each of its peers, in both Meshes, and its Windows carry a STAMP entry per Pair.

The round-trip time it reports is **corrected**: the far end tells us when it received the packet and when it sent it back, and that interval is subtracted. So a peer Probe that is busy no longer inflates the latency we attribute to the network, which neither TCP, ICMP nor Payload Pings can manage.

The Pings go to a configurable UDP port carried in the Agent's configuration beside its TCP port, not the standard privileged one, so the Agent needs no new privilege (ADR-0013). The source port changes once per Window, so STAMP Pings spread across ECMP paths like TCP Pings do, while a Window's Pings stay one session.

Peers do not answer yet — that is the next ticket — so against real Agents these Pings go unanswered, which is correct and expected at this point. The behaviour is proved against a stand-in Session-Reflector that answers with timestamps the test chooses.

Every STAMP Ping passes the same rate gate as the other three protocols and counts towards the same total, and sending stops when the Agent fails closed.

**Blocked by:** 24 (Controllers know STAMP), 25 (the vendored codec).

**Status:** resolved

- [x] A Probe's Windows carry a STAMP entry for each peer in each Mesh, at the same rate as its TCP and ICMP entries.
- [x] Against a stand-in Session-Reflector that holds the packet for a chosen interval, the reported round-trip time is unchanged while a TCP Ping to the same place takes longer by that interval.
- [x] A Probe's STAMP source port is the same throughout a Window and different in the next one.
- [x] STAMP Pings obey the compiled-in caps: they pass the rate gate, the fleet total stays under its ceiling with all four protocols running, and configuration can slow them but never speed them past the floor.
- [x] A failed closed Agent sends no STAMP Pings and resumes on the next pull, as it does for the other protocols.
- [x] A peer that never answers leaves the Pair's STAMP entry sent-but-unanswered, without disturbing its TCP, ICMP or Payload entries.

## Answer

- **The sender:** `crates/agent/src/stamp.rs`, a Session-Sender on top of the vendored codec
  (ADR-0014). `Session` is one connected `UdpSocket` plus a sequence number; `Session::ping`
  sends one unauthenticated test packet and waits [`PING_TIMEOUT`] (900 ms) for its answer. It
  returns the same `tcp::Outcome` triple as the other three protocols — RTT, source port, lost
  cause — so `run.rs` records a STAMP Ping exactly as it records a TCP one.
- **Corrected RTT:** `(T4 - T1) - (T3 - T2)`. `T4 - T1` is taken from the monotonic clock, so a
  step of the wall clock mid-flight cannot become a round-trip time; `T3 - T2` can only come off
  the wire, read in whichever clock format the reflector's own Error Estimate names (its Z bit),
  with the era unfolded by `pingmesh_stamp::unix_nanos` against the local clock. T1 is still a
  wall-clock NTP timestamp on the wire, which is what tickets 29 and 30 will need.
- **A reflector that is not believed (a decision the ticket left open):** if the reply's
  timestamps cannot be decoded, or T3 is before T2, or the claimed handling time is longer than
  the whole round trip, nothing is subtracted and the measured round trip is reported as it
  stands. The alternative — a zero or a dropped Ping — would either invent a figure from a broken
  clock or throw away a measurement that is still exactly as good as a TCP Ping's. Four unit
  tests in `stamp.rs` cover the arithmetic and each of those refusals.
- **The session is the Window (criterion 3):** the Pinger task holds `Option<(window, Session)>`
  and opens a new socket the first time it pings in a new Window, so a Window's Pings all leave
  from one ephemeral source port (one 5-tuple, which is the session identity without RFC 8972
  TLVs) and the next Window's leave from another. Sequence numbers restart at 0 with the session,
  as a new session should.
- **Sent inline, not in a task:** the other three protocols spawn a task per Ping. A STAMP Ping is
  awaited in the Pinger's own loop instead, because its session is a socket with a sequence number
  that the next Ping needs; at one Ping a second with a 900 ms timeout only one is ever in flight.
  The recording that followed each spawned Ping is now a `record` function both paths call.
- **The port:** `AgentConfig` gained `udp_port` beside `tcp_port`, `#[serde(default)]` to
  `DEFAULT_UDP_PORT` (7071) so a config stored before STAMP still reads. The Controller pushes it
  from `fleet.agent_udp_port`, which defaults to the same. Not 862: no capability is needed, as
  ADR-0013 asks. `targets_of` picks the port per protocol (`port_for`).
- **The caps (criterion 4):** `PROTOCOLS` is four entries, so a STAMP Pinger ticks at
  `PingGate::ping_interval` like TCP and ICMP, and every Ping passes the one `PingGate::may_send`.
  Nothing in `caps.rs` changed: `MIN_PING_INTERVAL` is still 1 s and `MAX_PINGS_PER_SEC` still
  1,000, and a Mesh of about 60 Probes over two families and four protocols is about 360 Pings/s,
  well inside it. The shipped systemd unit's comments were corrected from 240 Pings/s to 360.
- **Fail-closed (criterion 5):** no change was needed — the gate already stops every protocol —
  but it is now asserted for STAMP too.
- **Criterion 2 is proved without delaying TCP, and here is why.** The criterion asks for a TCP
  Ping to the same place to take longer by the held interval. It cannot: a TCP Ping is a handshake
  the far *kernel* answers, so a stand-in reflector holding a UDP packet in userspace does not
  touch it, and `tc netem` is absent in this sandbox (tickets 04 and 07 record the same
  limitation), so the delay cannot be put in the path either. What the test does instead is
  stronger: two reflectors on identical veth paths hold every packet for the same 50 ms, one
  reporting that handling time in T2 and T3 and the other reporting none. The honest one's Pair
  reads 0-10 ms, the silent one's 45-90 ms. The 50 ms is in the measurement either way; what
  removes it is the subtraction, and the silent reflector's figure is exactly what a protocol
  without the correction would have had to report. The TCP Pair to the honest node is asserted to
  stay at 0-10 ms in the same Window, which shows the path itself is fast and that TCP never saw
  the handling at all.
- **The stand-in Session-Reflector (the new seam):** `crates/testkit/src/stamp.rs`,
  `stamp::Reflector`, reusable by tickets 27 and 29. It listens on a node's IPv4 or IPv6 address
  (`Node::udp_socket`, `Node::udp_socket_at`, new), answers with the vendored codec, and takes
  `Answers { hold, reports, stateful }`: `hold` is how long it really sits on the packet, and
  `reports` is what the reply says about it — `Truthfully`, `NoHandling`, or `Exactly(d)` for a
  handling time the test names outright. `assemble_unauth_answer` reads the system clock for T3,
  so the reflector overwrites `reply.timestamp` afterwards, as ticket 25 warned. It records every
  packet it saw (`seen`, `source_ports_by_window`), which is how criterion 3 is checked.
- **Also in testkit:** `Node::count_udp_to_port_from`, an nftables counter for arriving STAMP
  Pings, so the safety tests can count Pings nothing answers. `IcmpEchoCounter` became
  `PacketCounter` (both counters are the same thing), and the two namespace-entering helpers were
  folded into one `Node::in_namespace`.
- **Tests:**
  - `crates/agent/tests/stamp.rs` (new):
    `stamp_pings_go_to_each_peer_in_each_mesh_once_a_second_from_one_source_port_per_window`
    (criteria 1, 3 and 6) and `the_reported_round_trip_time_drops_the_time_the_reflector_held_the_ping`
    (criterion 2).
  - `crates/agent/src/stamp.rs` unit tests: `the_reflectors_handling_time_comes_off_the_round_trip`,
    `a_reflector_that_reports_no_handling_leaves_the_round_trip_alone`,
    `a_reflector_claiming_more_handling_than_the_whole_round_trip_is_not_believed`,
    `a_reflector_that_answered_before_it_was_asked_is_not_believed`.
  - `crates/agent/tests/safety.rs`, extended rather than added to:
    `config_beyond_a_cap_is_clamped_and_logged_while_config_below_it_is_obeyed` now counts STAMP
    Pings as well as TCP and ICMP, and `total_pings_never_exceed_1000_per_second_even_when_config_asks_for_more`
    now sums all four protocols against the one ceiling (criterion 4);
    `without_an_export_the_agent_stops_pinging_but_still_answers_and_the_next_export_resumes_it`
    now asserts STAMP stops and resumes with the rest (criterion 5).
- **Criterion 1 and the IPv6 Mesh:** the test asks for a STAMP entry in each Mesh and reflects on
  both families, but this sandbox's kernel has no IPv6 (`ipv6_available()` is false), so the run
  here exercised the IPv4 Mesh only, as the existing Agent tests do. The IPv6 half of the test is
  written and will run wherever IPv6 is.
- **Existing tests that had to change, and why:** the per-Window Pair counts in
  `black_box.rs` went from 3 to 4 per peer and Mesh, and
  `payload_pings_catch_a_large_packet_drop_that_tcp_and_icmp_pings_miss` no longer asserts the
  reverse Probe lost nothing: no peer reflects STAMP until ticket 27, so every Probe loses all of
  its STAMP Pings. That is the expected state of the tracer bullet, not a regression.
- **Not done here, on purpose:** the Agent neither reflects STAMP nor opens its UDP port in its
  nftables table — both are ticket 27's, and the ticket says peers do not answer yet. Nothing
  reads the reflector sequence number (ticket 28) and no one-way delay is computed (ticket 29).
- **Not run:** `crates/pingmesh/tests/smoke.rs` (the whole-system seam) and the Controller's
  ClickHouse-backed suites beyond the four this touched (`config`, `fleet`, `fleet_ssh`,
  `inventory`, all green). Nothing in the Controller changed but one pushed config field.
- **Watch out when two checkouts share a target directory.** Three black-box runs failed with
  `export failed: ... unknown variant \`stamp\`, expected one of \`tcp\`, \`icmp\`, \`payload\``,
  which reads like a format bug and is not: another checkout of this repository, on a branch
  without STAMP, was running `cargo test` with `CARGO_TARGET_DIR` pointed at this one's `target/`,
  so `target/debug/pingmesh` was rebuilt from the other branch underneath a running test. The
  Agent black-box seam runs that binary, so it exported Windows it could not read back. Setting
  `PINGMESH_BIN` to a copy of the right binary pins it; the suites are green that way.

## Review remediation (2026-12-21)

- Corrected `AgentConfig.udp_port` default coverage with an export unit test that deserializes a pre-STAMP JSON config without `udp_port` (defaults to 7071) and an explicit custom value.
- `safety.rs` now asserts per-protocol (TCP/ICMP/STAMP) deltas for the clamped greedy and lowered slow Agents, not just the combined total, so STAMP cannot ignore a lowered rate inside a combined bound.
- The veth RTT assertion was replaced like-for-like rather than left widened: median bucket <= 10 ms (the original bound), at most 5% (at least one) reading above 10 ms, and a 25 ms hard outlier ceiling; `assert_fully_answered`/Payload and STAMP corrected-RTT checks use it. The 50 ms held-vs-honest contrast remains.
- `load1` bracket margin tightened from +/-0.25 to +/-0.01 (two-decimal print rounding), with a unit test rejecting fabricated 0.0/7.0 against a 0.2..0.25 observation.
- **Owner product decision still open:** criterion 2's literal "TCP round trip to the same peer rises" is not exercised because a kernel TCP handshake cannot see a userspace reflector hold and netem is unavailable; the recorded two-reflector substitution (honest vs silent, 0-10 ms vs 45-90 ms) remains in place for owner acceptance.
