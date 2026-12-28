# 28: Which direction a lost Ping went missing in

**What to build:** when a STAMP Ping is lost, the Pair page says whether it went missing on the way out or on the way back.

Today a red cell for the Pair ams→fra means only that something did not come back; an engineer cannot tell a Probe's packets failing to arrive from its peer's answers failing to return. Because the far Probe counts what it reflected, that gap can be compared with the gap in our own numbering, and the direction follows: if the far Probe never saw the Ping, it was lost Forward; if it saw it and we never got the answer, it was lost Reverse.

Each Pair's Window carries how many of its STAMP Pings the far Probe received, so the split is available in summary; each lost Ping record carries its direction alongside its source port and its cause, so the split is available Ping by Ping. The Pair page shows both.

Two cases genuinely cannot be attributed, and they are recorded as unknown rather than guessed: a Ping lost as the last of its Window, which only the next Window's first answer could settle, and the individual Pings inside a run of consecutive losses, where how many got through is known but not which.

This changes no Pair's state and adds no colour. A Pair is Degraded for losing packets whichever way they went; the direction is evidence for the engineer who opens it.

**Blocked by:** 27 (Probes answer each other's STAMP Pings).

**Status:** resolved

- [x] Dropping a Probe's STAMP Pings on the way to its peer shows as Forward loss, in both the per-Ping records and the Pair's summary, while the reverse Pair stays clean.
- [x] Dropping the peer's STAMP answers shows the same loss as Reverse, with the Pings themselves confirmed as having arrived.
- [x] A lost Ping that cannot be attributed is recorded as unknown, never guessed; a Ping lost as the last of its Window is one such case.
- [x] A run of consecutive losses reports how many reached the far Probe without claiming which of them did.
- [x] Pair states, colours and Transitions are unchanged by any of this.
- [x] Loss direction is shown on the Pair page beside each lost Ping's source port and cause, and in the Pair's summary counts.

## Answer

- **The inference, and where it lives:** `stamp::Attributor` in
  `crates/agent/src/stamp.rs`, beside the Session-Sender and
  Session-Reflector of tickets 26 and 27. A `Session` owns one, because a
  session is one Window and the question is only ever about one session.
  It holds an **anchor** — the last answered Ping's own number and the far
  Probe's reflected count that came with it — and the Pings lost since.
  When an answer arrives, two gaps are known: `sent_between`, how many
  Pings went out between the two answers, and `counted_between`, how many
  of them the far Probe counted. Counted none of them: none arrived, so
  **Forward**. Counted all of them: they arrived and their answers did
  not, so **Reverse**. Counted some: **Unknown**.
- **The session's own start is the anchor before the first answer**
  (`(-1, -1)`: nothing sent, nothing reflected), so Pings lost before the
  first answer are settled by the same arithmetic rather than left
  unknown. That holds only because a session is a fresh 5-tuple whose
  count starts at 0, which is the next point.
- **A count that cannot be believed settles nothing** (a decision the
  ticket left open). The far Probe can never have reflected more of this
  session's Pings than were sent on it, nor gone backwards, nor counted
  more between two answers than went out between them. A count that says
  otherwise is not about this session — an ephemeral source port reused
  while the far end still held `Sessions` state for it (`SESSION_IDLE` is
  120 s against a 60 s Window, so it is possible) is the case that
  motivates it. The session is then unbelievable for good: everything
  pending and everything after it is Unknown, and no reflected count is
  reported. Without that guard, a stale far-end session would read as a
  long run of Reverse losses, which is exactly the invented answer the
  ticket warns about.
- **What this cannot see, and it is worth writing down.** RFC 8762 allows
  a stateless Session-Reflector, which echoes the sender's sequence number
  instead of counting; nothing on the wire says which kind answered (there
  is no Session ID without RFC 8972 TLVs). A stateless far end's echo
  rises exactly as our own numbering does, so every loss would read as
  Reverse. Inside the Mesh the case does not arise: every Probe's
  reflector is stateful from ticket 27, and a Probe that predates it
  answers nothing at all. It is recorded on `Attributor` so the next
  reader does not have to rediscover it.
- **Unknown is the default, not a fallback.** A lost STAMP Ping is
  recorded as `LossDirection::Unknown` at the moment it is lost, and a
  later answer of its session **upgrades** it. Nothing has to flush
  anything at the end of a Window, and an Agent that stops mid-Window
  leaves honest records rather than missing ones. The two unattributable
  cases need no special code at all: the last Ping of a Window has no
  later answer of its session (the next Window is a new session with a
  count of its own), and a mixed run settles as Unknown by the arithmetic
  above.
- **`None` is not `unknown`.** A record with no direction at all is a TCP,
  ICMP or Payload Ping — a protocol that cannot be asked — or a record
  from an Agent that predates the field. `unknown` means the question was
  asked and could not be answered. The Pair page keeps them apart: the
  word "unknown" against an en dash.
- **The two granularities (criterion 2 of the ticket text):**
  `PairWindow::reflected` is the summary, `LostPing::direction` is the
  Ping by Ping. `reflected` is deliberately a **floor**, documented as
  one: the count only ever rides an answer, so the Pings sent after the
  last answered one of a Window are not in it, and `answered <= reflected
  <= sent`. A Window whose STAMP Pings went wholly unanswered reports no
  count at all, because nothing came back to say — the Unreachable Pair
  learns nothing about direction, and says so.
- **The export is additive, so `FORMAT_VERSION` stays at 2 (ADR-0005).**
  Both are new optional fields, `#[serde(default, skip_serializing_if)]`,
  on types that deny no unknown fields. An Agent with nothing to say
  writes the same bytes it wrote before, so a Controller of the previous
  release sees no new field at all; one that knows them reads a Window
  without them as `None`. Neither changes what any existing field means:
  `sent` and `answered` are untouched, and `reflected` is a new count
  rather than a reinterpretation of `answered`.
  `the_reflected_count_and_a_lost_pings_direction_are_optional_in_both_directions`
  in `crates/export/src/lib.rs` asserts both halves byte for byte. This is
  the same judgement ticket 08's `cause` got, and the opposite of
  ADR-0013's protocol bump, which was a bump because an older Controller
  could not read the Window at all.
- **Nothing about Pair state changed (criterion 5).** No code was written
  for it: `matrix.rs` reads `sent`, `answered` and the histogram, and
  neither new field is in that path. The test is written against that
  rather than for it (see below).
- **The Controller:** `windows` gained `reflected Nullable(UInt32)` and
  `lost_pings` gained `direction LowCardinality(String) DEFAULT ''`, both
  with an `ADD COLUMN IF NOT EXISTS` for tables an earlier release made,
  as `cause` already had. A row stored before them keeps NULL and `''`,
  which read back as "nothing known" and "no direction at all". The Pair
  page's JSON gained `lost_pings.recent[].direction` and
  `protocols[].windows[].reflected`; the HTML gained a Direction column in
  the lost-Ping table, the direction counts in that table's summary line
  ("STAMP 6 over 1 source ports, 2 Forward, 3 Reverse, 1 unknown"), and
  "far Probe received 58 of 60 now" in the STAMP chart's caption.
- **`windows_hourly` was deliberately left alone.** The hourly rollup
  exists for Baselines and long history, which are histograms; the Pair
  page reads `windows` over its two hours. Summing a floor across an hour
  would be a number nobody asked for and hard to read honestly.
- **The new impairments:** `Impairment::DropEveryNthStampPing { port, nth }`
  and `DropEveryNthStampReply { port, nth }` in `crates/testkit/src/lib.rs`,
  additive because `Impairment` is `#[non_exhaustive]`. Both are packet by
  packet (`numgen inc mod n == 0`) in the sending node's output chain,
  with no connection tracking — 27's lesson, that a UDP flow is "new" only
  for its first packet, is why `ct state` is not used. They are
  **counted rather than random** (which is where this departs from the
  spec's "extend the existing random Ping loss"): `nth = 4` guarantees no
  two losses are consecutive, so every one of them is bracketed by
  answered Pings and so attributable, which is what lets the tests assert
  "every lost Ping reads as Forward" rather than "most of them do". They
  also carry the port, which `LosePings` has no room for: the Ping rule
  matches the destination port and the reply rule the source port, so each
  impairment leaves the reverse Pair's traffic alone — asserted in both
  tests.
- **One honest wrinkle in the Forward test.** An nftables `drop` in the
  **output** chain returns EPERM to the sending socket, so those lost
  Pings carry `cause: local` rather than `timeout`: the Ping never left
  ams at all. The far Probe cannot count what never arrives either way, so
  the inference is exercised exactly as intended, and every impairment in
  this testkit has worked this way since ticket 04 (the spec records the
  decision: no netem in this sandbox, so impairments are output-chain
  nftables rules). It is worth knowing when reading the test's output.
- **The stand-in Session-Reflector was counting wrong, and now does not.**
  `pingmesh_testkit::stamp::Reflector` kept **one** reflected counter for
  every sender together. A real Session-Reflector counts per session
  (ADR-0013), and a Session-Sender reading a count that includes other
  senders' Pings would attribute nonsense — in a second Window the count
  would already outrun our own numbering, which this ticket's guard now
  catches as unbelievable. It keys on the peer's address and port, as the
  Agent's `Sessions` does. This is test infrastructure, not behaviour, and
  no existing assertion depended on the old counting.
- **Also in testkit:** `stamp::Pinger::skip` (use up a sequence number
  without sending: a Ping the far end can never have counted) and
  `Pinger::next_sequence_number`, which is what lets a test build the
  unattributable cases on purpose instead of hoping an impairment drops
  the Ping it wanted.
- **Tests, and which criteria they carry:**
  - `crates/agent/src/stamp.rs`, `attribution_tests` (10, new): Forward,
    Reverse, a run with some through (criteria 3 and 4), a run with none
    and a run with all through (both still attributable), a loss as the
    last Ping of a session, losses before the first answer, and the two
    unbelievable-count cases.
  - `crates/agent/src/windows.rs` (2, new): a lost STAMP Ping goes in as
    unknown and a settlement names it, while a TCP one has no direction at
    all; one nothing settles stays unknown, and a settlement for another
    session's Ping leaves it alone.
  - `crates/agent/tests/stamp.rs` (3, new):
    `dropping_a_probes_stamp_pings_on_the_way_out_shows_as_forward_loss`
    (criterion 1),
    `dropping_the_peers_stamp_answers_shows_the_same_loss_as_reverse`
    (criterion 2), and
    `a_lost_ping_that_cannot_be_attributed_is_recorded_as_unknown_and_never_guessed`
    (criteria 3 and 4), which drives the `Attributor` against a **real**
    Probe's Session-Reflector through `Pinger`, building a mixed run, a
    run nothing got through, and a session ending on a loss.
  - `crates/controller/tests/stamp.rs` (2, new):
    `loss_direction_reaches_the_pair_page_beside_each_lost_pings_port_and_cause`
    (criteria 3 and 6) and
    `loss_direction_changes_no_pair_state_colour_or_transition`
    (criterion 5).
  - `crates/export/src/lib.rs` (1, new): the additivity of both fields.
- **Test-first, honestly.**
  - **Watched failing first, on their own assertions:** the 10 `Attributor`
    unit tests, against a deliberately naive `Attributor` that answered
    Forward to everything (6 of the 10 failed; the other 4 pass against a
    naive answer that happens to agree, which is why they were kept and
    then checked by mutation). And
    `loss_direction_reaches_the_pair_page_...`, which failed with every
    direction `None` before the Controller stored or served one.
  - **Written before the code and run after it:** nothing. The order was
    unit tests first, then the Agent wiring, then the rest.
  - **Written against behaviour already present:** the two black-box
    tests, the `Pinger` integration test, the two Aggregator unit tests
    and `loss_direction_changes_no_pair_state_colour_or_transition` (which
    passed from the moment it compiled, there being no code for it). Every
    one of them was checked by mutation instead.
    `a_lost_ping_that_cannot_be_attributed_...` did fail on its first run,
    but on its own setup (it was reusing a session that had already sent a
    Ping), not on missing behaviour, so it is counted here and not above.
- **Mutations, each reverted once the test it was meant to catch had
  failed:**
  - Forward and Reverse swapped in `Attributor`: both black-box tests
    failed, each reporting the opposite direction for all 15 of its
    losses.
  - A mixed run attributed Reverse instead of Unknown (the worst failure
    the ticket names): `inside_a_run_of_losses_...`,
    `losses_before_the_first_answer_...` and the `Pinger` integration test
    failed.
  - The reflected count dropped from the Pair's Window:
    `dropping_the_peers_stamp_answers_...` failed for want of a count.
  - A lost STAMP Ping recorded with no direction instead of unknown:
    `a_lost_stamp_ping_nothing_settles_stays_unknown` failed.
  - The Controller never storing the direction: the Pair page test failed
    with every direction null.
  - The page showing "Forward" where the direction is unknown: the Pair
    page test failed on the table.
  - The reflected count leaking into the loss judgement (`answered` stored
    as `reflected` where present):
    `loss_direction_changes_no_pair_state_colour_or_transition` failed,
    the Pair going red to yellow — which is the whole point of criterion 5.
- **Existing assertions that changed, and why.** None was weakened.
  - `crates/controller/tests/pair.rs` compares whole JSON objects for a
    lost-Ping record and for a history point; both gained `"direction":
    null` and `"reflected": null`. The API gained two fields that are null
    for a TCP Ping, and the file's convention is to spell nulls out
    (`"cause": null` was already there).
  - `crates/agent/tests/stamp.rs`'s
    `stamp_pings_go_to_each_peer_in_each_mesh_...` **gained** assertions:
    the peer that answers nothing attributes nothing (every record unknown,
    no reflected count), and the clean Pair's count says every Ping arrived.
- **Not done, on purpose:** no one-way delay (ticket 29) and no absolute
  delay or Clock-suspect (ticket 30); `windows_hourly` carries no reflected
  count, for the reason above; nothing under `crates/stamp/src/vendored/`
  was touched.
- **The IPv6 Mesh** is written for but not exercised: this kernel has no
  IPv6 (`ipv6_available()` is false), as tickets 26 and 27 recorded. The
  impairments emit their IPv6 rules wherever a node has an address.
- **A flake seen, not caused here.** `crates/controller/tests/map.rs`'s
  `the_page_makes_no_external_requests_and_has_no_script` failed once in a
  full-workspace run and passed alone and on a rerun of its own file; it
  touches nothing this ticket changed.

## Review remediation (2026-12-21)

- **Pair summary counts now cover every lost Ping in the two hours**, not only the newest 100: `lost_pings` builds `summary` with a ClickHouse aggregate (`count`, distinct non-null source ports, `forward`/`reverse`/`unknown`), stored in `LostPings.summary` (JSON, additive and omitted when empty), and the Pair HTML prints it in the caption. `the_lost_ping_direction_summary_counts_every_lost_ping_not_only_the_newest_hundred` inserts 150 lost Pings (50 Forward older, 100 Reverse newer): JSON reports 150 over 2 ports with 50/100 directions while the table still lists the newest 100.
- **Spec's random STAMP loss sibling implemented:** `Impairment::LosePings` now also drops a random percentage of STAMP requests (UDP flows the source starts, leaving reply flows untouched) alongside TCP SYN and ICMP echo; `lost_pings_are_exported_with_their_time_and_source_port` asserts STAMP lost records too. The counted `DropEveryNthStampPing`/`Reply` impairments remain for deterministic attribution.
- **Controller validation:** `check_window` rejects `reflected > sent`, `reflected < answered`, `reflected` on a non-STAMP Pair, direction histograms on a non-STAMP Pair, and lost-Ping `direction` on a non-STAMP protocol; `an_export_with_impossible_stamp_invariants_is_rejected_whole` covers all.
- **Wording:** the integration test `a_lost_ping_that_cannot_be_attributed...` now uses a testkit copy of the sender attribution model (`pingmesh_testkit::stamp::{Attributor, Settled}`) against a real Probe reflector; production `Attributor` is private again and covered by its unit tests. It is not presented as a black-box Agent wiring test.
- `merged_one_way` now takes the same `only` Pair filter and `HISTOGRAM_BLOCK_ROWS` setting as `merged_histograms`, so the Pair page baseline merge only touches its two Pairs instead of the whole Mesh.

## Opus gate follow-up (2026-12-22)

Criterion 2's reply-loss test `dropping_the_peers_stamp_answers_shows_the_same_loss_as_reverse` had started to see zero loss because the reflector retried output-chain `EPERM` drops without `IP_PKTINFO`. Fixing the retry condition (see ticket 27 and tested code SHA `3789e3d2e16ff7993f5df254d7d14116e406dad8`) restored the counted impairment; the test and all 12 Agent STAMP integration tests passed in five consecutive default-parallel Agent passes (106 tests each). The separate note that a dropped Ping in the **output** chain returns `EPERM` and is recorded as `cause: local` still describes the sender path; only the reflector's reply retry was changed.
