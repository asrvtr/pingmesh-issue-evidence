# 27: Probes answer each other's STAMP Pings, closing the Mesh

**What to build:** every Probe answers the STAMP Pings its peers send it, so the Mesh measures STAMP end to end and the STAMP Matrix fills in.

The Probe keeps state per session rather than simply echoing what it was sent, counting the Pings it has reflected. That count is what later lets a lost Ping be blamed on one direction or the other (ADR-0013); nothing reads it yet.

A Probe's own firewall opens the STAMP port to its peers and to nobody else, exactly as it already does for the Agent's TCP port, and refuses any configuration that would shut the operators out over SSH. Answering continues while the Agent is failed closed, as the TCP responder's does, and the amount of session state a Probe will hold is capped, as concurrent TCP echoes already are. A STAMP reply is the same size as the Ping that prompted it, so a Probe cannot be used to amplify traffic at someone else.

A STAMP cell is coloured by its corrected round-trip time against the Pair's own STAMP Baseline, under the same rules as TCP — the same limits, the same loss span, and no ICMP allowance, because a Probe's reflector is our own software rather than a router's rate-limited slow path.

**Blocked by:** 26 (Probes send STAMP Pings).

**Status:** resolved

- [x] Two Probes in the same Mesh measure each other over STAMP with no stand-in, and the Matrix shows the Pair Healthy under the STAMP view.
- [x] Blocking UDP between two Probes makes their STAMP Pair Unreachable while TCP, ICMP and Payload stay Healthy, and blocking TCP does the reverse.
- [x] A Probe answers STAMP Pings only from its peers; a sender that is not a peer gets nothing.
- [x] Pushing a firewall that would lock out the pushing session is refused and the previous rules are kept, as for the TCP port today.
- [x] A failed closed Probe still answers STAMP Pings, and still samples its own health.
- [x] A Probe under far more sessions than it will hold keeps answering within its cap and does not grow without limit; idle sessions are released.
- [x] A STAMP Pair is judged by the same loss rules as its TCP Pair, and gets its own Baseline per Mesh.

## Answer

- **The Session-Reflector:** `crates/agent/src/stamp.rs`, alongside the Session-Sender ticket 26
  put there — a Probe plays both parts and the file is about STAMP, not about one role.
  `answer_stamp_pings(port)` is one task spawned from `run.rs` beside `answer_pings` (the TCP
  responder), on one dual-stack UDP socket (`[::]:port` with `only_v6` off, falling back to IPv4
  where the kernel has no IPv6), restarted only when `config.udp_port` changes. Everything on the
  wire is the vendored codec's (ADR-0014): `PacketUnauthenticated::from_bytes_lenient` in,
  `assemble_unauth_answer` out. Nothing under `crates/stamp/src/vendored/` was touched, and
  nothing there needed to be.
- **Stateful, as ADR-0013 requires (criterion 1).** `Sessions` holds, per session, the count of
  Pings reflected on it and when the last one arrived; the answer carries that count in place of
  the sender's sequence number. Without RFC 8972 TLVs the session is the 5-tuple, and the local
  address, port and protocol are fixed, so the key is the peer's address and port. Nothing reads
  the count yet — ticket 28 does — so what had to be right now is that it is a count and that the
  state stays bounded.
- **The cap and the release (criterion 6).** `MAX_STAMP_SESSIONS` is 1024, mirroring
  `MAX_ECHOING`; `SESSION_IDLE` is 120 s, twice a Window, and a sender's session lives exactly one
  Window with a Ping a second in it, so no live session can be silent that long. A Ping on a
  session already held costs a lookup. A Ping that **starts** a session first releases every
  session nothing has come on for `SESSION_IDLE`, then, if the cap is still reached, the session
  heard from longest ago. Both sweeps are over the whole map, which is why they are on the rarer
  path: a Probe starts a couple of sessions a second and answers hundreds of Pings a second on
  them. Answering never stops at the cap — a Probe past its cap keeps answering and simply forgets
  its oldest sessions, so an unknown sender cannot grow its memory.
- **No amplification (criterion 5 of the ticket text), proved on the wire.** `same_length_as`
  makes every reply exactly as long as the test packet that prompted it: the 44-octet base packet
  truncated below that, zero-padded above it. Packets shorter than `SHORTEST_PING` (41 octets, the
  same floor RFC 8762 §4.6 sets for a reply from a TWAMP-Light reflector) are not test packets and
  draw nothing at all — answering a 1-octet packet at the base size would be a 44-fold
  amplification at a forged source. The black-box test measures the answer's length for 41, 44,
  64, 300 and 1400 octets and asserts silence for 0, 1, 20 and 40, so this is a measurement rather
  than a comment.
- **The firewall (criteria 3 and 4).** `firewall.rs` gained two accept rules
  (`udp dport {udp} ip saddr @probes4` / `@probes6`) and one counted drop rule for the STAMP port
  from anyone else, in the same single `inet pingmesh` table, replaced in the same one `nft -f`
  transaction. The peer sets are the ones the TCP port already uses, so the STAMP port opens and
  shuts with the peer list and no new set was needed. `check_session` is untouched: its refusal is
  about SSH, and the test shows that a refused push keeps the previous rules on the STAMP port as
  well as the TCP one.
- **Answering while failed closed (criterion 5).** No change was needed — the fail-closed gate is
  on sending, and the reflector task never consults it, exactly as the TCP responder does not —
  but it is now asserted, together with health sampling, which the gate also leaves alone.
- **Criterion 7 needed no code at all, and here is why.** `Thresholds::loss_factor_for` returns
  the ICMP factor only for ICMP, `loss_windows` the Payload span only for Payload, and
  `Controller::baselines` is keyed on `(family, protocol)`. STAMP therefore fell into the TCP
  branch of all three when ticket 24 added the variant. The two tests here are written against
  that, not for it: they were **not** watched failing first (see below), and each was checked by
  mutation instead.
- **What TTL a reply carries (RFC 8762 §4.3.1), fixed after the original ticket.** The
  Session-Reflector now echoes the received test packet's IPv4 TTL or IPv6 Hop Limit instead of
  writing a constant 64. `answer_stamp_pings` receives each datagram with `recvmsg(2)` through the
  same dual-stack socket (`tokio::net::UdpSocket::async_io` keeps readiness handling), having
  enabled `IP_RECVTTL` and `IPV6_RECVHOPLIMIT` on it. The control messages are matched by the
  packet's canonical family (`IPPROTO_IP`/`IP_TTL` for IPv4, including IPv4-mapped IPv6 sources on
  the dual-stack socket; `IPPROTO_IPV6`/`IPV6_HOPLIMIT` for IPv6), with lengths and the 1..=255
  range validated. Missing, truncated (`MSG_CTRUNC`), malformed or unavailable ancillary data, and
  a failed `setsockopt`, are safe failures: the reply carries `UNKNOWN_TTL` (0), explicitly
  documented as unknown rather than silently claiming 64. No vendored code changed.
- **The TTL tests.** `crates/agent/src/stamp.rs` `reflector_tests` has unit tests for both cmsg
  families, IPv4-mapped canonicalisation, skipping unrelated cmsgs, 255, and every safe failure
  mode (missing, `MSG_CTRUNC`, short cmsg, over-long `cmsg_len`, bogus int values) returning 0.
  `crates/agent/tests/stamp.rs` adds
  `a_stamp_reply_echoes_the_pings_ttl_or_hop_limit_rather_than_a_constant`, which drives a real
  Agent reflector with a Pinger sending IPv4 TTL 5/64/255 and, where the kernel has IPv6, IPv6
  Hop Limit 7/64/255. `pingmesh_testkit::stamp::Pinger` gained `set_ttl` and now binds its own
  address of the peer's family (it previously always bound IPv4, so could not send IPv6 at all). Mutation check: changing `received.ttl` back to the constant `64` made the
  black-box test fail with `left: 64, right: 5`; reverted. Verified locally on the Linux container
  kernel (IPv6 enabled): `cargo test --locked -p pingmesh-agent --lib` (38 passed), the TTL and
  amplification tests, the two-real-Agents reflect test, and the firewall STAMP access test all
  passed. The testkit stand-in `Reflector` and the `interop.rs` test reflector still pass 64
  because they stand in for the Session-Sender and codec-interop sides, not the Agent reflector.
- **A decision the ticket left open: a request longer than the base packet.** It is answered at
  the same length, zero-padded after the base packet. RFC 8762 keeps packets symmetrical, so the
  padding is what a padded request asks for, and the anti-amplification rule is kept either way.
- **The new impairment:** `Impairment::BlockUdp` in `crates/testkit/src/lib.rs`, additive because
  `Impairment` is `#[non_exhaustive]`. It matches `ct direction original meta l4proto udp drop`
  rather than `ct state new drop` as `BlockTcp` does: a UDP flow is "new" only for its first
  packet, so `ct state new` would drop one Ping of a session and pass the other 59. Matching the
  conntrack direction drops every packet of a flow the source started while leaving the answers it
  sends in flows the destination started, so the reverse Pair is untouched — which the test
  asserts.
- **Also in testkit:** `stamp::Pinger`, a deliberately dumb stand-in Session-Sender, so a test can
  choose the source port (hence the session), the packet's size, or the moment a Ping goes — none
  of which a real Agent will do on demand. The cap, amplification, fail-closed and firewall tests
  are all driven through it.
- **Tests, and which criteria they carry:**
  - `crates/agent/src/stamp.rs` unit tests (new `reflector_tests`): the stateful count per
    session; the cap with least-recently-heard eviction; the idle release; and the reply length.
  - `crates/agent/tests/stamp.rs`:
    `two_probes_reflect_for_each_other_and_a_blocked_protocol_fails_only_its_own_pair`
    (criteria 1 and 2: four real Agents, no stand-in; UDP blocked towards one peer and TCP towards
    another, with every reverse Pair healthy),
    `a_probe_holds_no_more_stamp_sessions_than_its_cap_and_keeps_answering_past_it` (criterion 6,
    end to end: 1,088 sessions against a cap of 1,024),
    `a_stamp_reply_is_never_longer_than_the_ping_that_prompted_it`, and
    `a_failed_closed_probe_still_answers_stamp_pings_and_still_samples_its_health` (criterion 5).
  - `crates/agent/tests/firewall.rs`, extended rather than added to: the access test now checks
    that the peer's STAMP Ping is answered and the Controller's, the admin's, the stranger's and
    another Probe's are not (criterion 3), that both STAMP rules count what they accept and drop,
    and that ams and fra measure each other over STAMP through the firewall; the refusal test now
    checks the STAMP port kept the previous rules (criterion 4).
  - `crates/controller/tests/stamp.rs`:
    `stamp_loss_is_judged_by_the_tcp_limits_and_gets_no_icmp_allowance` and
    `a_stamp_pair_is_coloured_against_its_own_baseline_in_each_mesh` (criterion 7).
- **Test-first, honestly.** Watched failing before the code existed: the four unit tests (against a
  deliberately naive `Sessions` that was unbounded, never released and always answered at the base
  size — each failed on its own assertion, not on a compile error). Written before the
  implementation but first **run** after it: the four new black-box tests in
  `crates/agent/tests/stamp.rs` and the firewall extensions. Written after the fact, against
  behaviour that was already there: both Controller tests for criterion 7. Everything in the last
  two groups was checked by mutation instead — see below.
- **Mutations, each reverted after the test it was meant to catch had failed:**
  stateless reflection (`Some(number)` → `None`) failed the black-box cap test; dropping
  `make_room` failed the cap unit test and the black-box cap test; dropping `release_idle` failed
  the idle unit test; a reply always at the base size, with the short-packet guard removed, failed
  the amplification unit test and the black-box one; opening the STAMP port to everyone rather than
  to `@probes4`/`@probes6` failed the firewall access test on the Controller's Ping; giving STAMP
  the ICMP loss factor failed the loss test; and reading Baselines with `Protocol::Tcp` whatever
  the view failed the Baseline test.
- **Criterion 2 says "Unreachable", which is a Controller word.** At the Agent's seam what a
  blocked STAMP Pair looks like is about 60 Pings sent in the Window and none answered, which is
  exactly what the Controller reads as Unreachable at once, whatever the loss span holds
  (ADR-0008). That is what the test asserts, over the same Window in which the other three
  protocols are fully answered.
- **Criterion 1 and the Matrix.** The Agent half — two Probes measuring each other over STAMP with
  no stand-in — is the black-box test above. The Matrix half is the Controller's own seam, where
  `stamp_pairs_from_a_version_2_export_show_in_the_matrix_pair_page_and_map_while_tcp_stays_the_default`
  (ticket 24) already shows a fully answered STAMP Pair Healthy under the STAMP view, and
  `a_stamp_pair_is_coloured_against_its_own_baseline_in_each_mesh` shows one Healthy against its
  own Baseline. The whole-system seam (`crates/pingmesh/tests/smoke.rs`) was not run.
- **The IPv6 Mesh** was written for but not exercised in the original sandbox (`ipv6_available()`
  was false, as ticket 26 recorded). The TTL fix ran locally in a Linux container whose kernel has
  IPv6: the IPv6 Hop Limit echo and the firewall access test's IPv6 family both passed, so the
  dual-stack reflector and `@probes6` firewall path now have local evidence.
- **Existing tests that had to change, and why.**
  - Ticket 26's two Session-Sender tests put a stand-in Reflector on a node that also runs a real
    Agent. Now that the Agent binds the STAMP port itself, the two clashed. The far Agents in those
    tests are now configured with `udp_port = UDP_PORT + 1`
    (`config_reflecting_elsewhere`), so the stand-in owns the port the test pings and answers
    exactly as the test says. The peer that "never answers" now has nothing on the STAMP port at
    all, which is what a Probe not yet upgraded looks like from the wire.
  - `black_box.rs`: `payload_pings_catch_a_large_packet_drop_that_tcp_and_icmp_pings_miss` went
    back to asserting that fra loses nothing — ticket 26 had to weaken it to "only STAMP is lost"
    — and now also asserts ams's STAMP Pair to fra is fully answered through the MTU black-hole, a
    44-octet packet being well under it.
    `tcp_and_icmp_pings_get_separate_windows_and_each_can_fail_alone` asserts STAMP is answered
    both ways, neither impairment touching UDP.
- **A flake seen, not caused here.** `windows_are_minute_aligned_and_count_the_pings_sent_and_answered`
  failed once under `--test-threads=2` on `assert_plausible_health`: the Window's `load1` was 0.45
  and the kernel reported 10.08 by the time the assertion ran, against a ±4 tolerance. It is a
  load-sensitive assertion that predates this work, and the test passes alone. This is the same
  class as ticket 26's note about `a_firewalled_probe_lets_in_its_peers_...`.
- **Not done here, on purpose:** nothing reads the reflector sequence number (ticket 28), and no
  one-way delay is computed (ticket 29). The reply's TTL was originally left as a constant and is
  fixed above.

## Review remediation (2026-12-21)

- Idle session release fixed for a returning sender: `Sessions::reflect` checks the looked-up session's age, expires/recreates it with count 0 after `SESSION_IDLE`, and the new unit test `a_session_returning_after_an_idle_gap_counts_from_zero` reproduces the previous return of 1. New-session sweep and cap eviction are unchanged.
- Agent-level PTP-format and NTP-era-rollover integration tests added in `crates/agent/src/stamp.rs`: `a_ptp_reply_is_decoded_in_the_format_its_error_estimate_names` (exact nanoseconds) and `an_ntp_reply_straddling_the_era_rollover_keeps_the_real_directions` (T2/T3 across 2036 rollover, no 68-year error).
- The firewall access test now retries UDP Pings within the bounded deadline on expected-open checks, exercises both IPv4 and IPv6 in parallel via `assert_stamp_access`, and asserts both `@probes4` and `@probes6` STAMP accept counters.
- The whole-system smoke test now runs STAMP end to end: `BlockUdp` on ams->sjc makes the STAMP IPv4/IPv6 Matrix Unreachable there while TCP stays Healthy, verifies STAMP HTML, and checks a real Pair JSON carries direction changes and one-way absolute fields; the CSV smoke also asserts a healthy STAMP Matrix.
- **Owner product decision still open:** with `fleet.firewall = "none"` or a host firewall not pushed, `answer_stamp_pings` answers any sender reaching the UDP port; peer isolation is enforced by the Agent firewall. Documented in README; no peer-list check was invented in the reflector.

## Opus NO-GO remediation (2026-12-21)

The adversarial review of PR #27 found that one Agent restarting (or one duplicated UDP packet, or the reflector's session cap evicting a live session) could make a sender's STAMP session count unbelievable. The Agent kept the stale reflected count in its open Window; the Controller then refused the entire export stream over `reflected < answered` and never advanced that Probe's cursor, greying out its whole row for every protocol. Fixed on both sides:

- **Agent — untrusted is distinct from absent.** `Attributor::reflected()` now returns `ReflectedCount::{Absent, Count(u32), Untrusted}` (not `Option<u32>`), so "no answer yet" can still be filled in by a later answer while an unbelievable count is a terminal state. `windows.rs` tracks the Window's summary per STAMP session (source port) and sums them, so an address/port change mid-Window no longer keeps a stale maximum. Any `Untrusted` reading clears the Pair Window's summary; untrusted is sticky for that Window and cannot be restored by another session. An absent reading does not clear a valid count.
- **Controller — recoverable metadata, not structural malformation.** `check_window` now drops a STAMP Pair's `reflected` when it is outside `[answered, sent]`, logs `pingmesh controller: dropping untrusted reflected count … for …`, and ingests the rest of the export and advances the cursor. Structurally malformed fields (reflected on a non-STAMP Pair, one-way histograms on a non-STAMP Pair, loss direction on a non-STAMP lost Ping, malformed histograms) are still refused whole, cursor unchanged.
- **Late answers are Unknown, not Reverse.** A reply that arrives after its Ping's timeout proves the far Probe reflected it and the answer came back late; `Attributor::late` marks it Unknown, subtracts it from the count-difference inference, and corrects an already-settled Reverse label if the stale reply arrives after the fact. `Session::ping` hands the correction back with its result. `HashSet`s keep this bounded to the session's own Window.
- **Reflector replies leave from the address that was pinged.** `answer_stamp_pings` now enables `IP_PKTINFO`/`IPV6_RECVPKTINFO` beside TTL reporting, reads the local destination address from `recvmsg` ancillary data, and sends with `sendmsg` carrying `IP_PKTINFO`/`IPV6_PKTINFO` (falling back to no source option if the kernel refuses it). Tested on Linux loopback `127.0.0.2` behind a dual-stack socket: the reply's source is the pinged address.
- **Tests added/updated:**
  - `crates/agent/src/stamp.rs`: `no_answer_yet_is_absent_not_untrusted`, `a_duplicated_packet_makes_the_count_untrusted` (exact `[Ok(0), Ok(1), Ok(3), Ok(4)]`), `a_far_probe_restart_mid_session_makes_an_earlier_count_untrusted`, late-answer attribution tests, two loopback `Session::ping` late-reply tests (`a_stale_reply_seen_while_waiting_settles_the_ping_as_unknown`, `a_stale_reply_seen_after_the_fact_corrects_the_settlement`), destination/source-address cmsg tests and the live dual-stack reply-source test.
  - `crates/agent/src/windows.rs`: exact stale 20 then 30 answered with `Untrusted` case, absent-vs-untrusted distinction, sticky untrusted, duplicate and restart sequences through a real `Attributor`, and mid-Window second-session sum/drop cases.
  - `crates/controller/tests/stamp.rs`: split structural rejection from `an_inconsistent_stamp_reflected_count_is_dropped_and_the_cursor_advances` (both too-high and too-low counts, TCP pair in the same Window ingested, stored `reflected` is null, next pull asks from `a1`).
  - `crates/pingmesh/tests/smoke.rs`: `upgrading_one_agent_keeps_its_row_healthy_over_real_ssh` now also asserts ams->sjc and fra->sjc are never Stale across the restart, checks the Controller log has no `reflected count` warning and no failed ams/fra pulls, and preserves a copy at `/tmp/pingmesh-smoke-upgrade-controller-<pid>.log` so failure evidence survives the TempDir.
- **Verification:** Agent lib `cargo test --locked -p pingmesh-agent --lib` (62 passed); Controller `cargo test --locked -p pingmesh-controller --lib --test collector --test versions` (39 + 4 + 4 passed) and `--test stamp` (18 passed) against ClickHouse 24.8; workspace clippy `-D warnings` clean; real-SSH smoke test above passed in a privileged Linux container (264.73 s).
- **Falsification:** reverting the Controller drop to the old `bail!` failed `an_inconsistent_stamp_reflected_count_is_dropped_and_the_cursor_advances` (`stale` cell and cursor not advanced); reverting the Agent `Untrusted` clear failed `a_window_drops_a_stale_count_even_when_later_pings_are_lost` (`Some(20)` left instead of `None`). Both mutations were reverted.
- **Still out of scope for this remediation:** the chrony clock-offset reading in `health.rs` and the Vultr Firewall Group detach behaviour are separate Opus findings with their own branches; the v0.2.0 rollback Pair-page limitation is also untouched here.

## Independent review remediation (2026-12-21)

Reviewed at `dbafdb2`; fixes in `0a97009` (code+tests) after triaging every reflection-review finding:

- **Shared attribution type.** `ReflectedCount`, `Settled` and `Attributor` moved from the Agent's private module and the testkit's stale copy into `pingmesh_export::attribution` (`crates/export/src/attribution.rs`), re-exported from `pingmesh_export`, `pingmesh_agent::stamp` and `pingmesh_testkit::stamp`. The black-box test `a_lost_ping_that_cannot_be_attributed_is_recorded_as_unknown_and_never_guessed` now exercises the production type (updated from `Some(3)` to `ReflectedCount::Count(3)`), so late-answer corrections, sticky-untrusted and the late-vs-count checks cannot silently drift in the testkit.
- **Controller validation order and malformed counts.** `check_window` now refuses `answered > sent` for every protocol (new unit test `export_validation_tests::answered_more_than_sent_is_refused`). Structural validation of all Pairs and lost Pings completes before the recoverable untrusted-`reflected` drop, which now runs in a second pass after every structural check; a refused export is not partially rewritten or logged as a recoverable drop on every retry (`export_validation_tests::a_structural_fault_does_not_mutate_the_untrusted_reflected_count_first`). Valid exports with out-of-bounds counts still drop just `reflected` and advance the cursor (`an_inconsistent_stamp_reflected_count_is_dropped_and_the_cursor_advances`).
- **Accepted residual limitation: in-range duplicate/restart/eviction.** With only the reflector's count, a duplicate packet that offsets a lost Ping or a far-end restart/eviction whose count stays in `[late, sent]` produces the same wire transcript as legitimate loss. Such a count is accepted, can mislabel direction within the normally attributable cases, and can export an in-bounds count off by the duplicate/restart. No sender-side count check can separate it without per-Ping identities/reflector dedup (RFC 8972 Session ID/TLVs); the limit is now documented on `Attributor` rather than claiming all duplicates/restarts make the count untrusted.
- **Accepted mixed-version residual: Controller cannot identify an in-bounds stale count.** A pre-fix Agent's buffered Window carrying `sent=50, answered=20, reflected=20` is structurally valid and indistinguishable from correct metadata (no extra wire field or export-version difference), so the Controller accepts it. The Agent-side `Untrusted` fix prevents new such Windows, and `--rollback` clears buffered `windows/*.json` before reverting across the format bump; no format bump was invented just for this.

## Opus gate remediation (2026-12-22)

The earlier `send_datagram` no-source fallback included `EPERM`, but an nftables `drop` in the output chain also returns `EPERM`; the retry bypassed counted drops (observed as `dropping_the_peers_stamp_answers_shows_the_same_loss_as_reverse` getting `sent=60, answered=60, reflected=Some(60)`). Fixed in `3789e3d2e16ff7993f5df254d7d14116e406dad8`: the fallback is limited to `EINVAL`/`EADDRNOTAVAIL`/`ENOPROTOOPT`, `EPERM` is returned to the caller and not retried, and unit test `an_output_drop_is_not_retried_as_a_refused_source_option` pins it. Verified with five consecutive full Agent passes (106 tests each, including 12 STAMP black-box tests) plus workspace libs, Controller full suite with browser, smoke, clippy, pinned interop and deploy tests; exact commands/results in `.scratch/pingmesh/go-live-verification.md`.
