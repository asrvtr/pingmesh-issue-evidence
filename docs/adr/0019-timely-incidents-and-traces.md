# Metro incidents open on breadth and pooled loss, and loss is traced while it happens

Amends [ADR-0018](0018-metro-incidents.md) (Metro incidents) and
[ADR-0010](0010-traces-are-mtr-run-by-the-primary.md) (traces).

**Amended by [ADR-0020](0020-incident-onset-causes-and-short-burst-traces.md) (issue #68):**
the measured automatic trace spacing is about 62–68 s on one source Probe
(~30 s path report, then the authoritative ≥100-probe destination run ≥20 s
plus overhead), not "23 s in all"; short 1–2 minute bursts can end before
automatic mtr starts, and a clean automatic trace does not prove no loss.
Incident onset, occurrence ids, cause reporting and red-vs-yellow cause
classification follow ADR-0020.
**Further amended by [ADR-0021](0021-controller-trace-coverage-and-visibility.md) (issue #68 Releases A2/A3):**
A2 replaces the Controller scheduling limits with per-path loss episodes and
broad coverage; A3 reverses the Agent measurement order so the authoritative
fixed-TTL destination probe runs first and the path report second under the
same 90 s deadline, with additive timing offsets and bounded path-failure
results. The 62–68 s spacing was measured under the old path-first order. It relates to
[ADR-0008](0008-loss-is-judged-over-fifteen-minutes.md) (the loss span) and
[ADR-0013](0013-stamp-not-twamp.md) (STAMP).

## Context

Issue #64: notifications came minutes after an incident began, some after it
had cleared, and traces showed none of the loss. Measured on the production
Primary on 2026-12-25 (N = 10, 33 Probes):

- **The rule was slow, not the delivery.** Every message was delivered on its
  first attempt and the evaluator ran 105 to 157 s behind the clock, which is
  normal. But a path counted only once its Pair was red over the 15-Window
  loss span, and had stayed red for 3 Windows. From the first lost packets to
  the message: `lhr` 15 minutes, another `lhr` 6, `ams` 4, `del` 3.5 (its loss
  was already over).
- **Traces were dropped or late.** The "mass event" rule threw away every
  trace of 50 rounds in 24 hours, including the start of the `ams`, `del` and
  `sgp` incidents. Of 13,243 Transition traces, 97% saw no loss; the slowest
  1% began almost an hour after their Transition. Ten probes also cannot show
  loss of a few percent.
- **STAMP did not alert at all.**

## Decision

- **Breadth confirms.** At N of 5 or more an incident opens in the first
  Window with N impaired paths. N paths at one Metro at once is better
  evidence than one path three times. Below 5, paths still have to last
  `fire_after_windows`. N = 1 is unchanged.
- **Low loss counts when it adds up.** At N of 5 or more a path also counts
  when it lost more than `red_loss_pct` over the last
  `alerts.incident_loss_windows` (3) Windows, TCP and STAMP, IPv4 and IPv6 and
  both directions added together, with loss in the newest Window. 0 turns this
  off. The message says how many paths count this way, because the Matrix may
  not show them red.
- **STAMP alerts by default**, in both Meshes. A path is counted once whatever
  the protocol, and the incident names the protocols (`Seen in: TCP, STAMP`).
  At N = 1 the second protocol's Alert for the same Pairs stays quiet, and
  speaks if the first resolves before it. STAMP loss and round-trip time do
  not depend on the Probes' clocks agreeing: loss is a missing reply, and
  round-trip time is the sender's monotonic clock less the reflector's own
  handling time. Only one-way delay does (ADR-0015).
- **Alerts come before bookkeeping.** A round evaluates and delivers Alerts,
  then records Transitions. A Window that cannot be judged no longer holds
  back the messages of those before it.
- **A held FIRING that is no longer true is not sent**: if an incident has
  fallen below N before its FIRING left, the FIRING waits.
- **Loss is traced while it happens.** A trace is queued when a Window at most
  120 s old shows a Pair losing at least 3 TCP or STAMP Pings and 5%, when a
  Pair turns red (from yellow too) or Unreachable, and for the 4 worst paths
  of an incident that opens. One worker per source Probe takes the most urgent
  first. The bound on a mass event is now 4 Pairs per source and 40 per
  round, worst first, instead of none. A baseline does not use up a Pair's
  10-minute interval, and an incident may retrace after 5 minutes a direction
  whose last trace was clean.
- **More probes.** *(Corrected by ADR-0020: measured automatic trace
  spacing on one source Probe is ~62–68 s, not 23 s in all; see ADR-0021 A3
  for the destination-first order.)* A trace of loss sends 30 per hop
  (`traces.loss_count`), and the fixed-TTL run at least 100 to the
  destination, 0.2 s apart: 23 s in all with mtr 0.95, where it found 3%
  injected loss in both runs tried.
- **An Alert carries only traces begun after its fault did.**
- **Triage says which state is which.** An Episode's chip is its worst state,
  so a Pair could be red on the board and Unreachable on Triage, both
  correctly. An ongoing Episode now shows "Worst" and "Now".

## Considered options

A replay of 48 hours of stored loss at N = 10, against 39 sustained events:

| Rule | Incidents | Events caught |
|---|---|---|
| Before, TCP | 16 | 9 |
| Breadth only, TCP | 16, two minutes sooner | 9 |
| **Breadth and pooled loss, TCP** | 25 | 15 |
| Before, TCP and STAMP | 19 | |
| **Breadth and pooled loss, TCP and STAMP** | 27 | 15 |

- *Breadth only:* no extra messages, but misses broad low loss. The owner
  chose the pooled rule and its extra messages.
- *A shorter loss span for every Pair:* brings back the noise ADR-0008 removed.
- *A new message when a flapping incident gets worse again while open:* the
  owner chose to keep it silent, as ADR-0018 has it.

## Consequences

- About 27 incidents in 48 hours instead of 16. Replaying stored production
  loss through the real Controller, the `lhr` message comes at 06:15:30 rather
  than 06:26:47, `ams` 10:52:30 rather than 10:54:47, and `del` 16:07:30 rather
  than 16:09:39.
- One Window of STAMP loss can open an incident by itself: at 06:20 the same
  day every IPv6 STAMP Ping from `mia` was lost for one minute while TCP lost
  3%, which now sends a message.
- `widespread` and `lost:fleet` still wait 3 Windows, and a repeat outage
  inside an open flapping incident is still silent.
- The 100-packet run needs the new Agent. An old Agent works with a new
  Controller but sends only as many as it is asked for.
- Each evaluation reads STAMP as well as TCP, in both Meshes: one more read per
  Mesh, 0.45 s when timed once on the production Primary (IPv6).
