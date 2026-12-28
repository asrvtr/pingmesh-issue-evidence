# Triage over the past day

**Status:** ready-for-agent

## Problem Statement

The Triage view answers one question: what is wrong *now*. It judges a single
Window, groups the non-Healthy Pairs into Problems, and draws each Problem's
last 60 Windows.

That leaves a shift handover impossible to do. An operator coming on in the
morning cannot see that a Metro was Unreachable for forty minutes overnight,
because by the time they look, every Pair is Healthy again and so is in no
Problem at all. The 60-Window strip only covers the last hour, and it only
exists for Problems that are still live, so nothing on the screen remembers
anything older than an hour or anything that has recovered.

The data is there. `windows` keeps every one-minute Pair Window for 90 days
and `windows_hourly` keeps the rollup for two years. Nothing reads them over
a span longer than the hour-long strip.

## Solution

A range switch on the Triage view: **Now** (what the view does today) and
**24h**. In the 24h range the view lists the day's **Episodes** worst first:
every run of Windows in which a Pair or a Probe was continuously not Healthy,
whether or not it is still bad now. Each Episode says when it started, when it
ended or that it is still going, how long it lasted, how bad it got, and which
Pairs it covers.

"Worst first" is severity integrated over time: an Episode's score is the sum
of its Windows' severity weights, so a Metro Unreachable for forty minutes
outranks a Pair that was briefly yellow, and a Pair yellow all day outranks a
two-minute red blip.

The Mesh and protocol switches, the Window bar and the view switch work as
they do today, and the selections carry across the range switch.

## User Stories

### Coming on shift

1. I open Triage, switch to 24h, and see the day's Episodes worst first, so I
   know what to look into without having been watching.
2. I see an Episode that ended at 03:14, so I know the overnight outage
   happened and that it is over.
3. I see which Episodes are still going, marked apart from the ones that
   ended, so I know what still needs me.
4. I see each Episode's start, end and duration in my own Window bar's terms,
   so I can line it up with a change or a maintenance window.
5. I see a strip of the whole day per Episode, so I can tell one long outage
   from forty two-minute flaps.
6. I open an Episode and see its Pairs with the same figures the Now range
   gives: p50, Baseline, drift, loss and state.
7. I follow a Pair from an Episode to its Pair page, with the Window bar set
   to when the Episode was worst, so the Pair page opens on the trouble.

### Ranking

8. A Probe that went Unreachable to everything for ten minutes outranks a
   single Pair that was yellow for twenty, because severity is weighted, not
   just counted.
9. A Pair that flapped in and out all morning is one Episode, not forty, so
   the list is not swamped by one sick Pair.
10. I see at most the top Episodes with a count of the rest, so the page stays
    readable on a mesh with many Metros.

### Keeping faith with the Matrix

11. An Episode's Windows are judged by the same rules as the Matrix, so a
    Window the Matrix calls Degraded is Degraded here too.
12. The 24h range works on either Controller, not only the Primary.

## Implementation Decisions

### Episodes

- An **Episode** is a maximal run of consecutive Windows in the range in which
  one subject was continuously not Healthy. Its subject is either a Pair or a
  Probe.
- A run broken by fewer than `episode_gap_windows` Healthy Windows (default 5)
  is one Episode, not two, so flapping reads as one issue. The gap Windows are
  part of the Episode and score zero.
- A **Probe Episode** is formed where the Now range would form a Probe
  Problem: in a Window where 30% or more of a Probe's Pairs are bad, those
  Pairs belong to the Probe, not to Pair Episodes. A Pair is claimed Window by
  Window, in the Now range's order: Probe, then Host-suspect, then Pair, then
  Stale. So a Pair bad on its own at 02:00 and bad as part of a Metro-wide
  event at 14:00 appears in a Pair Episode and in a Probe Episode, each for
  the Windows it belongs to, and is double-counted in neither.
- An Episode is **ongoing** when its last Window is the range's last Window,
  and **ended** otherwise, with the Window it ended in.

### Ranking

- Each Window of an Episode scores its state's weight; the Episode's score is
  the sum. Defaults, configurable: Unreachable 10, red 4, yellow 1. The
  numbers say roughly how much one minute of each is worth looking at; they
  are a starting point and the config exists so they can be tuned without a
  release.
- **Stale is not a bad state for a Pair.** A Window in which the source
  delivered nothing is quiet inside a Pair Episode: it scores nothing and
  counts towards the gap that merges a flapping run. This follows the Now
  range, where a Stale Pair is not counted as bad and the Stale Probe is its
  own Problem. Without it every history gap becomes a day-long Episode for
  every Pair of that Probe, and the real trouble is buried. A Stale weight
  belongs to the Stale *Probe* Episode, which ticket 03 introduces, and ships
  with it.
- Episodes are listed by score, highest first; ties break by the later start,
  so the fresher of two equal Episodes is first.
- At most `episode_limit` Episodes are listed (default 20), with a count of
  the rest.

### Where the states come from

- From `windows` and `windows_hourly`, judged by `MatrixCell::of_pair`, the
  function the Matrix and the 60-Window strip already use. Not from
  `transitions`: that table is written only by the Primary and is read by
  nothing today, so a 24h view built on it would be empty on the other
  Controller, which serves its own UI (ADR-0003).
- 1,440 Windows is 24 times the strip's span, and the strip's
  `Controller::span_states` must be told which Pairs to read. In the Now range
  those are the Pairs of the live Problems. Over a day they are not known in
  advance: an Episode that recovered leaves no trace in the current Window.
- So the day is read in two passes:
  1. **Narrowing.** One query finds every Pair that *could* have been bad in
     the range: any Window with an answered count below its sent count, any
     Window the source did not deliver, or a p50 above the loosest bound the
     Pair's Baseline allows anywhere in the range. This is deliberately a
     superset, computed without merging a Baseline per Window.
  2. **Judging.** `span_states` judges only those Pairs, exactly as the strip
     does, and the Episodes are built from its cells.
- The narrowing must never drop a Pair the Matrix would call bad. That is a
  correctness property, not an optimisation, and it is tested by judging a
  whole day of a small mesh both ways and comparing.

### Web UI

- `GET /triage?range=24h` renders the 24h list; `range` absent or `now` is
  today's view, unchanged. The Mesh, protocol and Window selections carry
  across the switch.
- `GET /api/problems` keeps its shape for the Now range. The 24h range is its
  own model and its own route, so neither has to pretend to be the other, and
  the HTML and the JSON show the same Episodes.
- No script, no external URL, no colour-only signal: the Now range's rules.

### Storage

No new table and no new column. The feature reads what is already stored, so
it works on the day it ships, over data collected before it existed.

## Testing Decisions

Seam 2, the Controller with fakes at its edges: scripted Windows written into
a real ClickHouse, a manual clock, and assertions through both the JSON and
the HTML. This is the seam `tests/triage.rs` already uses, and the new tests
sit beside it.

A good test here scripts a day whose answer can be worked out by hand, then
checks the Episodes against it. Specifically:

- An Episode that ended, an Episode still going, and an Episode that flapped,
  in one scripted day.
- The ranking: a short severe Episode against a long mild one, with the
  arithmetic written in the test.
- The claiming order across Windows, so a Pair in a Metro-wide event is not
  also its own Episode for those Windows.
- Equality with the Matrix, the discipline `tests/triage.rs` already keeps:
  every Episode Window compared with what `matrix_at` says for that Window.
- The narrowing proven a superset, by judging every Pair of a small mesh for a
  whole day and checking no bad Pair was dropped.
- Cost measured from ClickHouse's `system.query_log`, as the 60-Window strip's
  test does, so the two-pass read is shown to be a few queries and not 1,440
  Matrices.

## Out of Scope

- Ranges other than Now and 24h. The model should not make a 7-day range hard,
  but no other range ships here.
- Alerting, webhooks and silences on Episodes. Alerts stay on the live state.
- Writing Episodes to storage, or any new table.
- Changing what the Now range shows, or the Problem model behind it.
- Root cause: an Episode says what was bad and when, not why.
- Traces attached to Episodes.

## Further Notes

- The 24h range is one more reader of `windows`. On a 60-Metro mesh a day is
  3,540 Pairs by 1,440 Windows per Mesh and protocol, which is why the
  narrowing pass exists. If it ever proves too slow in the field, the escape
  hatch is a per-Controller record of each Window's bad Pairs, written as the
  Windows are judged. That is deliberately not in this spec: it is a new table
  with no history behind it on the day it ships.
- The STAMP work on `claude/stamp-design` adds a fourth protocol and a fourth
  value to the protocol switch. This feature is protocol-generic and needs no
  change when that lands, but both branches touch the Triage page, so whichever
  merges second will have a small conflict in the switch markup.
