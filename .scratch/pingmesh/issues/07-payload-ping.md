# 07: Payload Ping

**What to build:** Payload Pings catch faults that only hit large packets, such as path-MTU black-holes.
- After some TCP handshakes, the Agent sends a ~1400-byte payload and times its echo from the peer Agent.
- They run less often than the main Pings and stay within the safety caps.
- They are exported as their own protocol and can be chosen in the Matrix protocol toggle.

**Blocked by:** 04 (ICMP Pings and protocol toggle).

**Status:** resolved

- [x] With a netem rule that drops only large packets, Payload Pings show loss while TCP and ICMP Pings stay Healthy.
- [x] The Agent responder echoes payloads.
- [x] Payload Ping rate and size never exceed the compiled-in caps.
- [x] The Payload protocol can be chosen in the Matrix.

## Answer

**Agent** (`crates/agent/src/run.rs`; `windows.rs` and the export contract are unchanged):
- **Payload Pinger:** `Protocol::Payload` is now the third entry in `PROTOCOLS`, so every peer address gets a Payload Pinger next to its TCP and ICMP ones, in both Meshes.
  - Each Payload Ping makes a fresh TCP handshake (new source port, closed with RST), sends 1400 B (`PAYLOAD_BYTES`) and times the echo, from the write until the whole echo is back.
  - The handshake and the echo each have the 900 ms `PING_TIMEOUT`. An echo that differs from what was sent counts as lost. Each Ping uses its own byte pattern.
  - A payload segment that is lost once but retransmitted within the timeout counts as answered, with a longer RTT. A size-dependent drop loses every copy.
- **Rate:** one Payload Ping per `PAYLOAD_EVERY` = 10 main Ping intervals, i.e. every 10 s at the default 1 s, or 6 per Window. The interval follows the clamped `gate.ping_interval()`, so it can never be closer than 10 s.
- **Gate and caps:** every Payload Ping goes through `gate.may_send()` and shares the total-rate cap. Its size is `min(1400, Effective::max_payload_bytes)`, read live through the new `PingGate::max_payload_bytes()`. Config can lower it, and `max_payload_bytes: 0` turns Payload Pings off: they are not sent and not counted.
- **Responder:** `answer_pings` now hands each accepted connection to `echo`.
  - It echoes the first 1500 B (the compiled-in `MAX_PAYLOAD_BYTES`) and discards the rest, until the peer closes, or for at most 2 s (`ECHO_FOR`).
  - At most 1024 connections are echoed at once (`MAX_ECHOING`). Past that, a connection is dropped at once; its handshake, which is the TCP Ping, was still answered.
  - TCP Pings, which RST right after the handshake, end their echo task at once.
- **`CLOSE_AFTER_SECS` went from 2 to 3,** because a Payload Ping can take two timeouts. Windows are written 1 s later than before.

**testkit:** new `Impairment::DropLargerThan(bytes)`, an nftables `ct direction original meta length > N drop` in `src`'s output for `dst`. It drops large packets in flows `src` starts, both families, so the reverse Pair, including its large echoes, is untouched. The criterion says netem; this sandbox has none, so the test uses nftables.

**Tests:**
- `crates/agent/tests/black_box.rs`:
  - `payload_pings_catch_a_large_packet_drop_that_tcp_and_icmp_pings_miss`: with `DropLargerThan(1000)` on ams→fra, TCP and ICMP stay 60/60 while Payload is about 6 sent and 0 answered. The reverse Pair answers all three protocols, Payload under 10 ms. (criterion 1)
  - `the_responder_echoes_payloads_up_to_the_payload_cap_and_still_takes_bare_handshakes`: 20 RST'd handshakes, then 1400 B echoed byte for byte, then 4000 B sent and exactly the first 1500 B echoed. (criterion 2)
  - The other black-box tests now expect a Payload entry per peer and check it, e.g. a TCP block also loses Payload Pings, and a stand-in listener that doesn't echo leaves them unanswered.
- `crates/agent/tests/safety.rs` (criterion 3):
  - `payload_pings_never_exceed_the_payload_cap_and_go_far_less_often_than_the_rate_cap`: a config asking for 100 ms and 9000 B gets exactly 3 Payload Pings of 1400 B in 25 s, at 0, 10 and 20 s. `max_payload_bytes: 600` gets 600 B Pings; `0` gets none.
  - `total_pings_never_exceed_1000_per_second_even_when_config_asks_for_more` now counts Payload Pings in the shared 61,001 per Window. Payload Pings bypassing the gate would make it about 69,000.
- `crates/controller/tests/payload.rs` (criterion 4; the toggle already existed): `a_large_packet_drop_shows_in_the_payload_matrix_while_tcp_and_icmp_stay_healthy`. In JSON, ams→fra (0 of 6 answered) is Unreachable and ams→lhr (5 of 6) is Degraded in the Payload view, while TCP and ICMP are Healthy. In HTML, the Payload link in the protocol switch leads to that view.

**For later tickets:**
- Ticket 08 (lost-Ping records): `payload_ping` knows its source port the same way `tcp_ping` does, from the socket after `connect`.
- Payload Pings are about 6 per Window. One lost Payload Ping is 16.7% loss, which is red Degraded under the current thresholds. Ticket 16 (Triage) may want Payload loss judged over more than one Window.

## Follow-up: Payload loss over a span of Windows

Payload Pings run about 6 per Window, so one lost Ping was 16.7% loss: red Degraded on a single drop. Payload loss is now judged over the shown Window and the previous N-1 Windows.
- **Config:** `[thresholds] payload_loss_windows`, default 10 (about 60 Pings, as many as TCP sends in a Window), at least 1. TCP and ICMP always use 1.
- **Rules:** the yellow and red loss limits are unchanged (0.5%, 2%). Unreachable is still per Window (sent > 0 and answered == 0 in the shown Window), so a Pair whose large packets are all dropped turns Unreachable in its first Window. Payload latency drift is still per Window against its Baseline.
- **Cell JSON:** every measured cell has `loss_windows` (Windows in the span that hold Pings for the Pair), `loss_sent` and `loss_answered`. For TCP and ICMP they are 1, `sent` and `answered`. Absent in older JSON (read as 0).
- **Where:** `Controller::matrix_at` sums the span with one query (`Store::loss_sums`) and `MatrixCell::of_pair` passes it to `state::judge`. The Matrix, Transitions, the Pair page and the Map all derive from `matrix_at`, so they follow it.
- **Numbers:** 1 lost of 60 is 1.67%, still yellow (as one lost TCP Ping of 60 is). 1 of 6 lost no longer gives red. 3 of 6 in every Window is 50%: red.
- **Tests** (`crates/controller/tests/payload.rs`): the Matrix, Pair and Map JSON for 1 of 6 lost after 9 clean Windows (yellow) and 0 of 6 (Unreachable at once); sustained 3 of 6 is red while TCP stays per Window; `payload_loss_windows = 1` restores single-Window judging; Transitions record Degraded when a single drop enters the span and Healthy when it leaves. `crates/controller/tests/config.rs` covers the default and rejects 0.
