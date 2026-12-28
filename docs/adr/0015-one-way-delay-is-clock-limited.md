# One-way delay is published, but gated on clock quality

Relates to [ADR-0013](0013-stamp-not-twamp.md) (STAMP, which measures it) and [ADR-0004](0004-baseline-relative-colouring.md) (what colours a cell).

## Context

The spec's problem statement complains that a fault affecting only one direction can go unnoticed. STAMP timestamps a packet at both Probes, so it can report a delay for each direction separately — the headline reason for adding it.

There is a hard limit, and it is not an implementation detail. With `δ` the offset between the two Probes' clocks, the Forward estimate is `T2 − T1 = forward delay + δ` and the Reverse estimate is `T4 − T3 = reverse delay − δ`. Their **sum** is clean: it is the round-trip time with the reflector's handling taken out, and `δ` cancels. Their **difference** is `(forward − reverse) + 2δ`, and nothing in the protocol says how much of it is the path and how much is the clocks. A single exchange cannot separate path asymmetry from clock offset.

Comparing the two Probes' own measurements does not rescue it: A's Reverse estimate and B's Forward estimate of the same direction are both `d − δ`, biased identically, so they agree whatever the clocks are doing.

What does help is already collected. Every Agent samples its clock's offset from its time source (chrony) once per Window and exports it as `clock_offset_ms` (ticket 09). Both Probes' Windows reach the same Controller, so the Controller can correct a Forward delay by the difference of the two offsets, both measured against the same NTP hierarchy. That is good to roughly ±1–2 ms — noise on Tokyo to Frankfurt at 230 ms, and worthless on Ashburn to New York at 1.5 ms.

Hardware timestamping would fix it, and the vendored code supports it, but a PTP hardware clock needs NIC and switch support that KVM guests on virtio-net do not have.

## Decision

**Publish absolute one-way delay, and say plainly when it cannot be trusted.**

- **Forward and Reverse delay are each a full sparse histogram** on the Pair's Window, the same encoding as the round-trip histogram. A summary of percentiles was rejected because histograms must stay mergeable for the two-year `windows_hourly` rollup and for Baselines (spec, user story 50).
- **Absolute delay is corrected at the Controller** by the difference of the two Probes' `clock_offset_ms` for that Window.
- **Clock-suspect** is a new flag on a Probe for a Window, set when its clock offset exceeds a configurable threshold. It mirrors Host-suspect: shown on the Probe's row and column, never a state of its own.
- **Two gates, not one.** The Controller withholds a Pair's absolute one-way delay when either Probe is Clock-suspect, *and* when the combined clock error is too large a fraction of the delay being measured. An absolute threshold alone would print a confident 1.4 ms on a path where 1.4 and 2.6 cannot be told apart.
- **Delay variation and loss direction are never gated.** A step in the Forward delay that does not appear in the Reverse delay is a real change in that direction whatever the clocks are doing, because `δ` moves slowly. Loss direction comes from sequence numbers and has no clock term at all.
- **One-way delay colours nothing.** A STAMP cell is coloured by its corrected round-trip time against a STAMP Baseline, like every other protocol. Delay per direction is evidence on the Pair page.

## Considered options

- **Report absolute delay everywhere, ungated.** Simplest to present and silently wrong on exactly the short paths where an operator is most likely to act on a small number.
- **Report only variation and loss direction.** Entirely defensible and fully clock-independent, but it refuses to answer "how long does it take one way" even on the long-haul Pairs where the answer is sound.
- **Fold clock quality into Host-suspect.** One flag instead of two, but Host-suspect means "distrust this Probe's readings"; clock skew invalidates one-way delay alone and leaves round-trip time and loss perfectly good. Merging them would make operators throw away sound data.
- **Require PTP.** The right answer on hardware we do not have.

## Consequences

- **A Pair can show a trustworthy direction split and no trustworthy absolute number**, which is the honest result and matches how the Matrix already separates Stale from Unreachable.
- **Short intra-continental Pairs will usually withhold the absolute figure.** Their variation and loss direction still work, and those are what a fault shows up in.
- **Clock-suspect is a Probe property shown on a Pair.** A Probe whose chrony is unhappy greys the one-way numbers of every Pair it touches in both directions, while its round-trip and loss readings stay fully in use.
- **A Probe's Reverse measurements never set the reverse Pair's state.** A Pair's state still comes from its own source Probe (GLOSSARY, *Pair*). The Reverse figures are kept as a consistency check — they catch a reflector timestamping late under load — not as a second opinion about B→A.
- **If Probes ever gain a usable hardware clock**, the gates loosen by configuration; nothing in the data model changes.
- **A STAMP Pair Window costs roughly three times a TCP one on disk, and doubles the Controllers' histogram storage.** Forward and Reverse are full sparse histograms, not percentiles, because a percentile cannot be merged into an hourly rollup or a 7-day Baseline without being wrong (user story 50). So a STAMP row carries three histograms where every other protocol carries one. The Agent writes one stored row per protocol that sent a Ping in the Window regardless of its ping rate (Payload pings a tenth as often but still contributes a full row), so before STAMP there are three rows and three histograms per Pair-minute per Mesh; STAMP adds a fourth row (+33% rows) and three histograms, for six histograms in all — about twice the histogram bytes. `windows` is kept 90 days and `windows_hourly` two years, so the rollup compounds it.
  - This was weighed and accepted: correct rollups and Baselines for the one-way directions are the point of storing them at all, and a Controller that cannot merge them can only ever show the last minute.
  - It has **not been measured against a live Controller**, only estimated. Before a fleet-wide rollout, size it with `system.parts` and `system.parts_columns` on a real Controller and double the `windows` plus `windows_hourly` figure.
  - If it ever proves too expensive, the lever is to keep both histograms in `windows` and leave them out of `windows_hourly`: recent one-way delay stays exact and only history beyond 90 days is lost. Reversing to percentiles would be reversing this ADR.
