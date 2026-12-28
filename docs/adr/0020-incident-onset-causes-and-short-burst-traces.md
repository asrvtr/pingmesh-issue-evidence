# Metro incident onset, cause wording, and the short-burst trace limit

Amends [ADR-0018](0018-metro-incidents.md) (Metro incidents),
[ADR-0019](0019-timely-incidents-and-traces.md) (breadth, pooled loss and
loss traces) and [ADR-0010](0010-traces-are-mtr-run-by-the-primary.md)
(traces). Relates to [ADR-0004](0004-baseline-relative-colouring.md)
(red includes latency drift), [ADR-0008](0008-loss-is-judged-over-fifteen-minutes.md)
(the loss span), [ADR-0016](0016-alert-delivery-threshold.md) (delivery
threshold) and [ADR-0015](0015-one-way-delay-is-clock-limited.md)
(clock-limited delay). The implementation seams are
[`crate::alerts`](../../crates/controller/src/alerts.rs),
[`crate::problems`](../../crates/controller/src/problems.rs),
[`crate::matrix`](../../crates/controller/src/matrix.rs) and
[`crate::webhook`](../../crates/controller/src/webhook.rs).

**Amended by [ADR-0021](0021-controller-trace-coverage-and-visibility.md) (issue #68 Releases A2/A3):**
the short-burst and incident-trace limits recorded here were the state at
v0.16.2. A2 replaced the Controller trigger/scheduling limits and added broad
per-path episode coverage and visibility; A3 implemented destination-probe-first
ordering, monotonic timing offsets and path-failure destination results. The
deferrals below are retained as history; Agent early triggers, the outbox and
the host trace lock are implemented in Release B1 (disabled until fleet
enablement in B2).

## Context

Issue #68 found three separate problems around Metro incidents and traces,
with production evidence from the Primary on 2026-12-26:

- **Incident start and id reused a lingering path.** `atl` reported a
  one-day duration, `bom` one day and five hours, and `fra` one day; one
  incident had `started_at` from the day before even though its paths
  became impaired much later. `metro:tlv@1798244340` fired three separate
  times on 2026-12-26. The incident's start was the minimum
  `PathMeta.started` over assigned paths, where an old open member Alert
  kept its original start across short good spells; the id was derived
  from that start, so a later occurrence could recompute the same id and
  `groupKey`.
- **Cause was dropped and red Pairs could be mislabelled.** The `mci`
  incident at 2026-12-26 03:35–03:36 UTC had 15 distinct red paths across
  TCP and STAMP, IPv4 and IPv6, all `cause = latency_drift`, about 0.1%
  aggregate loss, answered Pings, no Stale paths and no Host-suspect or
  clock flags. Under ADR-0004/0018/0019 those paths legitimately opened an
  incident at N = 10, but `ProblemPair.cause` was dropped when building
  `PathDetail`/`PathMeta` and `IncidentDetail`, and the Slack message had
  no latency wording. Separately, `problems::problem_pair` classified a
  red Pair's cause with the yellow loss and latency limits, so red latency
  drift with yellow-band loss was called `loss_and_latency_drift`.
- **Short bursts end before an automatic trace can measure them.** A trace
  is queued only after a completed collected Window is pulled, and the
  Agent runs the ~30 s path report before the authoritative fixed-TTL
  destination run. Production automatic traces on one source Probe were
  measured 62–68 s apart (`sto` average 62.3 s, range 61–65 s over 12
  gaps; `blr` average 66.9 s, range 66–68 s over 15 gaps), not the
  `23 s in all` claimed by ADR-0019. A one- to two-minute burst can be
  over before `mtr` starts or before the destination run runs; path-report
  hop loss can exist while the destination sample is clean, and ADR-0010
  and issue #32 require the destination sample for a verdict.

The `mci` one-Window RTT step's underlying cause is not established here.
Whether a latency-only incident at N >= 5 should page at all is a separate
policy question; under the current ADR-0004/0018/0019 rules `mci` should
have been sent, and this ADR fixes the reporting, not the paging policy.
The fix does not claim to establish that RTT step's root cause.

## Decision

### Incident onset is the occurrence's onset, not an old member Alert

A new Metro incident's `started` is the onset of that occurrence, computed
only from data-derived per-path runs at the Window `w` where the incident
opens:

- For each assigned path `p`, `d(p) = max(1, min(60, run(p)))`, where
  `run(p)` is that path's count of trailing continuously red or Unreachable
  Windows ending at `w`, at most `TIMELINE_WINDOWS` (60). Sort the `d(p)`
  descending and take `d_N` as the N-th largest (index N - 1) for the
  effective threshold N.
- Candidate onset is `w - (d_N - 1) * WINDOW_SECS`. It is never later
  than `w` and never earlier than the 60-Window lookback
  (`w - 59 * WINDOW_SECS`).
- A new incident's stored `started` is
  `max(candidate onset, last_resolved_at[metro])` when a prior resolution
  exists at that Metro.

Path runs come from a data-derived per-Pair trailing red/unreachable count
computed from the `span_states` cells already fetched when building
Problems. `ProblemPair.alert_run` (computed from the per-Pair `span_states` cells
already fetched, serialized with
`#[serde(default, skip_serializing)]`) carries it so `/api/problems` JSON
keys do not change. `PathDetail` carries `run: u32` (serde default 0) and
`cause: Option<PathCause>` with latency, loss and unreachable flags (serde
default); `PathMeta` carries the same run and cause and drops the obsolete
`started` field. Paths merged across Pairs, protocols and families keep
the maximum `run` and the union of cause flags. Pooled low-loss entries
carry the loss-only cause and `run = 0`. Path runs never come from
`Problem.timeline`, `Candidate.run`, `extended_run`, `Alert.started` or
`PooledLoss.first_lost`.

Consequences of the formula:

- Legacy or missing `run` (0) contributes `d(p) = 1`, so onset is `w`,
  never later than `w`.
- A pooled-only path has `run = 0`, gives `d(p) = 1`, and therefore cannot
  date the incident before the opening Window.
- A path with a continuous run of exactly 60 Windows matches the previous
  60-minute onset, at earliest `w - 59 * WINDOW_SECS`. A longer continuous
  run (61 or more Windows) is capped at 60, so an outage surfacing after
  more than 60 Windows gets a later onset than the old 24-hour member-Alert
  and Problem lookback could produce; this is an intentional documented
  behavior change and regression risk, not full preservation of the old
  lookback.
- At N < 5, paths red from `w0` and confirmed at `w2` have a run covering
  `w0` through `w2`, giving onset `w0`, not the confirmation Window.
- One long path (run 60) plus N - 1 short paths gives `d_N` equal to the
  shortest path's run, so the long path does not date the incident.

`started` is frozen for the occurrence through fading below N, Silence or
collapsed-Alert holds, and flap holds. On every incident resolution
(recovered, `below N: <k> paths still impaired`, or threshold lowered to
1), the Primary records `w + WINDOW_SECS` for that Metro in
`AlertState.last_resolved_at` (a `BTreeMap<String, i64>` with serde
default; keep the maximum when catching up multiple resolutions). The
floor makes a new occurrence start never before the previous resolution
within one Primary.

### Occurrence id, legacy state and the 60-Window limit

The readable id remains `metro:<metro>@<started>`, assigned once at open
and frozen for the occurrence. FIRING, the red→unreachable escalation and
RESOLVED all use the stored `Incident.alert.id` and `groupKey`; it is not
recomputed from `started`. Because `last_resolved_at` advances the start
of later occurrences, separate occurrences at one Metro get distinct ids.
If a new base id still collides with a currently open legacy incident's
id, the Primary appends deterministic `#<opening_window_w>`, and only if
that still collides appends `.<k>`. There is no unbounded used-id history.

Loaded legacy open incidents keep their stored id and `started` unchanged
through escalation and resolution; all new persisted fields have serde
defaults. Their old start/id may therefore stay as wrong as before until
they resolve, preserving the already-delivered FIRING's IRM/groupKey
correlation. New occurrences get the corrected onset and id.

Onset is bounded by the 60-Window timeline: exactly 60 continuous Windows
match the previous 60-minute onset, while a longer surfacing outage is
capped at 60 and can therefore start later than the old 24-hour lookback
would have dated it (an intentional documented change and regression
risk).

Primary takeover preserves an open incident's stored id/start only with
persisted state. With empty `alert_progress` (a new Primary, or a
non-Primary `prepare`), the incident is re-derived from current data and
the id survives only when the N-th longest path run and the other relevant
inputs are unchanged. Changed member paths, a pooled-only incident, or a
run older than the 60-Window cap can derive a new start/id; the
`last_resolved_at` floor and collision history are lost as well. A manual
Primary move therefore does not guarantee IRM group continuity for an
incident open at the move; operators should check open incidents
afterwards and resolve or clean up any orphaned old IRM group. Rolling
back to an older binary ignores the additive state fields and resumes the
old start/id behavior for newly opened incidents.

### Cause flags, red-vs-yellow classification and message wording

Latency-red paths continue to count towards N and to open incidents on
breadth under ADR-0004/0018/0019. Messages and JSON now name the cause:

- `ProblemPair.cause` is propagated into `PathDetail`/`PathMeta` as cause
  flags (latency, loss, unreachable), unioned across paths merged over
  protocols, families and directions. Pooled low-loss entries are
  loss-only.
- `problems::problem_pair` classifies a red Pair with the red limits:
  `MatrixCell.loss_over_red` (computed with
  `state::loss_over(&reading, thresholds.red_loss_pct, true)`, false in
  empty, own, not-applicable and synthesized cells) and the configured red
  latency percentage/floor. Yellow Pairs keep the yellow limits. Thus red
  latency with yellow-band loss is `latency_drift`, red loss with
  yellow-band latency is `loss`, and both over red limits is
  `loss_and_latency_drift`. Matrix JSON is unchanged because
  `MatrixCell.loss_over_red` is marked
  `#[serde(default, skip_serializing)]`. `/api/problems` `pairs[].cause`
  changes for red Pairs whose loss or latency was only in the yellow band;
  consumers must expect the corrected cause.
- Persisted `Incident` adds `latency_paths`, `loss_paths` and
  `unreachable_paths` (serde default 0), recomputed each judged Window from
  assigned paths' current `PathMeta`. `/api/problems` and Matrix JSON keys
  are unchanged. `/api/alerts` currently keeps its shape; exposing these
  counts there is a recorded follow-up. Pooled loss that finds an already
  red path adds the loss cause to its known cause union without marking it
  low-loss-only (`low_loss` stays false); an unknown legacy cause stays
  unknown.
- The webhook `IncidentDetail` (Serialize-only) adds
  `latency_paths`, `loss_paths` and `unreachable_paths`, each
  `#[serde(skip_serializing_if = "is_zero")]`. A `firing` status (FIRING
  and escalation) carries the Incident's counts; `resolved` carries 0,
  mirroring `low_loss_paths`. If any assigned path has no known cause
  (legacy state or missing cause), all three counts are sent as 0, so the
  message omits latency wording; there is no separate `causes_known` flag.
- Slack firing messages render a latency line only when
  `latency_paths > 0`. The all-latency line is used only when status is
  firing, message severity is Red, `latency_paths == impaired_paths`,
  `loss_paths == 0`, `unreachable_paths == 0` and `low_loss_paths == 0`:

  `Latency: all <n> paths are impaired by latency drift`

  It deliberately no longer claims "no path is over the loss limit":
  pooled-loss merging cannot guarantee that when N < 5,
  `incident_loss_windows = 0`, or the pooled-loss query fails. Pooled loss
  found for a latency-red path adds `loss_paths` and switches the message
  to the partial wording below.

  Otherwise, when `latency_paths > 0`, the partial line is:

  `Latency: <k> of <n> paths are impaired by latency drift`

  Zero counts (including unknown causes) and resolved messages print no
  latency line. A mixed latency-and-unreachable incident prints the partial
  wording and never "all"; an unreachable-severity message never prints
  "all"; a loss-only incident has no Latency line and no `latency_paths`
  JSON key.

### Short bursts and automatic traces

This change was documentation-only for traces at v0.16.2: no Agent-initiated
traces, no trace trigger change and no trace ordering change in that patch.
The measured limit was accepted and documented there; [ADR-0021](0021-controller-trace-coverage-and-visibility.md)
records the subsequent A2/A3 changes (per-path coverage, destination-first
ordering, timing and path failure). The historical limit:

- A trace is queued only after a completed collected Window is pulled.
  With the ~30 s path report first, then the fixed-TTL destination run of
  at least 100 probes at 0.2 s apart (at least ~20 s) plus host-state, DNS
  and SSH overhead, an automatic trace on one source Probe measured
  62–68 s in production, not 23 s. A one- to two-minute burst can end
  before automatic `mtr` starts, and a trace started near the end can
  reach its destination run after the loss has stopped.
- The destination sample is the authoritative whole-run verdict
  (ADR-0010 and issue #32); path-hop loss diagnostic cannot replace it. A
  clean automatic trace therefore **does not prove there was no loss**
  during a short burst. Operators should use **Trace now** during the
  burst and compare with 6-hour periodic baselines when investigating
  short events.
- **Agent-initiated traces rejected for #68:** would require a live local
  trigger and cooldown, bounded scheduling, a local outbox and transport/
  export version, and fleet-wide load limits (an Agent has no fleet view
  and could exceed `max_in_fleet` in a widespread event); `mtr` is
  ICMP-only and low sample counts cannot prove low loss. Revisit only
  with an explicit Agent trigger, bounded outbox and Controller fleet
  policy design.
- **Destination-probe-first ordering deferred in v0.16.2 (implemented in
  ADR-0021 Release A3):** running the fixed-TTL destination run before the
  path report starts the authoritative measurement at trace start; A3 does
  this under the shared 90 s deadline with additive timing and path-failure
  semantics. Agent early traces, outbox and host lock are implemented in Release B1 and
remain disabled until B2 fleet enablement.
- **Spawning `trace_round` before `collect_once`'s alert/transition tail
  deferred:** saves only seconds and does not solve the Window/collection
  delay or the 30 s path report; follow-up.

### Follow-ups

Recorded but not part of #68:

- Expose latency/loss/unreachable path counts on `/api/alerts` incidents.
- Include pooled-only paths in resolution `still_impaired` reporting.
- Avoid discarding multi-Window incident trace requests (the current
  incident trace request keeps only the opening Window's paths).
- Rethink one-Window latency-only paging at N >= 5 as a product/config
  policy decision, separate from the cause-reporting fix.
- Destination-first trace ordering and earlier trace scheduling as above
  (A2/A3 implement Controller coverage and destination-first ordering;
  Agent early triggers/outbox are implemented in B1, disabled until B2).

## Considered options

- *Keep the earliest member `Alert.started` as the incident start:* the
  cause of the day-long durations and reused `metro:tlv@1798244340` id;
  rejected.
- *Change the id to `metro:<metro>@<opening_window>`:* collision-free
  without a floor, but changes the readable operator format, dates N < 5
  incidents late by the confirmation delay, and churns existing expected
  ids; rejected in favour of occurrence onset plus the persisted
  `last_resolved_at` floor and deterministic collision suffix.
- *Use `Problem.timeline`, `Candidate.run` or `PooledLoss.first_lost` for
  onset:* these can be extended by a lingering Alert or start at the first
  lost Ping rather than when the path counted; rejected for the
  data-derived per-Pair run carried on the Problem.
- *Keep yellow limits for red-Pair cause classification:* mislabels red
  latency with yellow-band loss as `loss_and_latency_drift`; rejected.
- *Add a `causes_known` flag or emit a latency line on unknown legacy
  causes:* wording would assert a cause that is not known; rejected in
  favour of zero counts and no Latency line.
- *Move trace initiation into the Agent or reorder the two mtr runs in
  #68:* wider safety surface and load risk than a documentation fix;
  rejected/deferred as above.
- *Suppress latency-only incidents at N >= 5 in this change:* changes
  paging policy and could hide a real broad latency fault; left as a
  separate decision.

## Consequences

- New incidents' `started_at`, duration and Slack `Duration:` describe the
  occurrence onset rather than a lingering member path; separate
  occurrences at one Metro get distinct ids and IRM groupKeys.
- The onset is capped at 60 Windows and floored at the last resolution;
  exact 60-Window runs preserve the old onset, while runs longer than 60
  and outages surfacing later are intentionally capped (a documented
  behavior change from the old 24-hour lookback). Legacy open incidents
  retain stored ids until they resolve; an empty-state takeover can derive
  a new id when member paths, the Nth-longest run or relevant state
  changed, so old IRM groups may need manual cleanup.
- Messages for latency-only or mixed incidents name latency drift; the
  all-latency line has strict guards, avoids denying loss, and unknown
  causes print no latency wording. `/api/problems` red-Pair causes change semantics for
  yellow-band loss/latency cases; Matrix and `/api/alerts` JSON shapes are
  unchanged, and webhook `IncidentDetail` gains additive fields omitted
  when zero.
- Automatic traces still take ~62–68 s and can miss short bursts by
  design; operators must not read a clean automatic trace as proof of no
  loss. No trace rule or load limit changed.
