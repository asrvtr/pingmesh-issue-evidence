> **Amended by reopened issue #68 (Release A): automatic Silence release.**
> Upgrade and Rebuild Silences no longer wait for Pair/network health. They
> release when the operation has succeeded and two complete Windows starting
> at or after `finished_at` have been collected, or at the cap (300 s after an
> upgrade's `finished_at`; one hour from Silence start for a Rebuild),
> whichever comes first. Pair/network state is never an input; missing
> exports release at the cap and the lost-Probe Alert can fire. Manual
> Silences are unchanged. The release boundary is the end of the second
> qualifying Window when ready, or the Window containing the cap time at the
> cap; alert evaluation for that Metro counts only Windows at or after it for
> new firings, incident opening and incident onset, while already open Alerts
> and incidents are judged present on unrestarted data and remain open.
> Manual, upgrade and Rebuild Silences do not suppress fresh-loss/path-state
> MTR triggering, queueing or manual traces. See the amendment section below.
>
> **Amended by [ADR-0018](0018-metro-incidents.md).** For N > 1, delivery
> now sends one Metro incident notification per Metro when at least N
> distinct impaired paths are attributed to it; individual notification rows
> stay held as the audit trail, and a single lost Probe also bypasses N.
> The N = 1 behaviour and the queue/retry/Silence mechanics below remain in
> force. The original ADR-0016 text is kept for history.

# Webhook deliveries wait until N Alerts involve a Metro

Relates to [ADR-0003](0003-two-controllers-manual-primary.md) (Primary-only mutations), [ADR-0012](0012-web-silences-and-same-origin-posts.md) (same-origin POST controls and manual Silences), and [`crate::alerts`](../../crates/controller/src/alerts.rs) / [`crate::webhook`](../../crates/controller/src/webhook.rs) (Alert generation and the queue).

## Context

An operator can have one isolated Alert firing for a long time while every other Pair and Probe is healthy, and wants to hold back its webhook notification until a Metro is actually having a wider problem. The requirement is a global positive integer **N**, default **1** (the old immediate behaviour), editable in the Primary web UI and persisted across restarts. N counts the currently firing Alerts involving a Metro; below N the Alerts remain visible and stateful in the UI/API, while their individual webhook notifications wait in the queue. Pair Alerts count toward both Metros, existing Silences take precedence, and the owner chose global configuration rather than per-Metro overrides and queued individual notifications rather than a Metro-summary webhook.

Alert generation, Pair health, and loss thresholds are unchanged. Only when an already-generated individual notification may leave the queue changes.

## Decision

- **One effective value, default 1.** `[alerts] min_firing_alerts_per_metro` supplies the config default (validated as `>= 1`). The Primary's Probes page has a small number form (`POST /alerts/threshold`, field `min_firing_alerts_per_metro`) that saves the effective value in a single-row ClickHouse `alert_settings` table (`id = 1`). Once an operator saves a value, that persisted value wins over the config default across restarts. A Secondary shows the effective value but renders no form; the handler requires a `PrimaryRole` before writing (ADR-0003). The POST uses the existing fail-closed same-origin middleware (ADR-0012), trims and validates digits only as a positive `u32` before writing, returns HTML errors, and never renders webhook URLs or auth headers.
- **What counts.** The delivery gate reads the stored open Alerts, the effective threshold, active Silences (respecting automatically released `until_healthy` Silences), and counts non-silenced open Alerts per involved Metro. A Probe/ProbeLost Alert involves that Probe's Metro; a Pair Alert involves both source and destination; a Host-suspect Alert involves its Probe. A queued notification is released when **any** Metro involved in its Alert has at least N firing Alerts (counting the Alert itself). Alerts stay in `alert_progress` and appear unchanged in `GET /api/alerts` and every view while held.
- **Silences take precedence.** An Alert touching an actively silenced Metro does not count toward any Metro's total and its queued notifications are held, not delivered. Existing evaluator behaviour already prevents silenced Alerts from firing; this keeps an Alert that was already open (or queued) from counting for or notifying through the other endpoint of a Pair.
- **Collapsed catastrophic Alerts always deliver.** The evaluator still collapses a widespread network outage (`widespread`) and more than half the fleet lost (`lost:fleet`) into one Alert each; those collapsed Alerts are exempt from the threshold and deliver immediately, since otherwise N > 1 could suppress a fleet-wide outage. Their involved Metros are derived from their members and they still count as one firing Alert for each.
- **The existing queue is the queue.** Every individual notification (firing, repeat, resolved) is still a row in `alert_deliveries`; the delivery pass consults the gate before posting. Notifications for one Alert and webhook retain their oldest-first ordering. A repeat message is gated like a firing message: repeats generated while below N wait and, when the Metro reaches N, the queued firing and repeats are delivered in order, each once. Retry backoff, 2xx success, per-webhook status and hiding of URLs are unchanged.
- **Resolution and stale notifications.** When an Alert is no longer open, its pending firing notifications (including queued repeats) are cancelled rather than sent late. A pending resolution is delivered only if a firing notification was already delivered to that webhook for the same Alert id; otherwise the firing and resolution are both cancelled as stale. A resolution of a delivered firing is never gated by a later threshold increase. Any queued notification older than the existing 24-hour `GIVE_UP_SECS` expires before delivery, even if it was only waiting below N.
- **Threshold changes and restarts.** Saving a value is serialised with the delivery pass and immediately runs a pass under the new value: lowering N releases eligible queued notifications in the same request, raising N holds undelivered ones, and already-delivered notifications are never retracted. The threshold, open Alerts and pending rows are all in ClickHouse, so a Primary restart keeps them; a restarted Primary recomputes the same gate on the next delivery pass. Promoted/demoted Controllers keep the existing behaviour (a Secondary cancels its pending queue and clears its open state).
- **Concurrent delivery.** A process mutex serialises delivery passes, threshold edits, and the evaluator's publication of new queue rows together with the updated open-Alert state, so two collection rounds or a UI edit racing a round cannot both select and post the same pending row, nor see the new rows while `alert_progress` still lacks their Alerts and cancel them as stale. The existing queue row state transitions still make each delivered notification terminal.

## Considered options

- *Per-Metro overrides*: more configuration and UI for a noise-control knob the owner wanted global.
- *A Metro-summary webhook*: would lose per-Alert ids, links, traces, resolutions and per-webhook severity/kind filters; the requirement keeps individual notifications queued instead.
- *Counting only the Alert's own Metro for each notification*: fails the pair case, where a Pair Alert is evidence for both endpoints. Requiring both endpoints to reach N would suppress a real incident as seen from one side; releasing when any involved Metro reaches N matches "the Metro reaches N".
- *Dropping firing notifications when the Alert resolves instead of also cancelling its resolution*: an orphan `resolved` message with no prior firing confuses receivers; closing only delivered firings keeps the stream consistent.
- *Applying the threshold to collapsed `widespread`/`lost:fleet` Alerts*: one Alert would never reach N > 1, silently hiding a catastrophic event.

## Consequences

- Operators can read the current effective threshold from `/api/alerts` (`min_firing_alerts_per_metro`) and edit it on the Primary's Probes page; the control is documented in the README and validated in the same style as the Silence forms.
- The queue can hold individual notifications longer than before (until the Metro reaches N, the Alert ends, or 24 hours pass); webhook status shows them as queued.
- Existing tests with the default N = 1 behave as before; tests for the new behaviour cover queueing/release, pair counting, Silences, collapsed Alerts, repeated Alerts, resolution/stale expiry, threshold changes, restarts, Primary-only validation/same-origin checks and concurrent delivery.


## Amendment: automatic Silence release and MTR independence (reopened issue #68)

The original threshold mechanics above stay in force. Release of automatic
Silences now uses software/export readiness instead of network health:

- **Upgrade:** an operation ends with a success marker only after the
  installed Agent answers the expected version and its export succeeds. From
  that `finished_at`, the Silence is Ready when two complete Windows whose
  starts are at or after `finished_at` have been collected by the Controller.
  It releases at Ready or 300 s after `finished_at`, whichever comes first,
  at a Window-aligned boundary: the end of the second qualifying Window for
  Ready, or the Window containing the cap time at the cap. Older buffered
  Windows with starts before `finished_at` do not count.
- **Rebuild:** the same two-Window readiness after its finish/installation
  marker, with the one-hour cap from Silence start because installation can
  take longer.
- **Failure and missing exports:** a failed operation still ends its Silence
  at once. If exports never arrive, the cap releases the Silence, so the
  lost-Probe Alert can fire after its normal post-boundary run.
- **No network input:** Alerts, red/unreachable Pairs, incidents and Problems
  may not delay release. A chronic red Pair cannot hold an upgrade Silence.
- **Manual Silences:** unchanged; they retain their planned span, lift
  semantics and one-active rule.
- **Boundary restart:** for new firings, incident opening and incident onset
  on paths touching the released Metro, only Windows at or after the release
  boundary count. This covers the 15-Window loss span and pooled incident
  loss. `loss_min_pings` still requires 300 Pings for a Pair to become red
  and applies to pooled loss too, so one lost Ping after an upgrade cannot
  colour a Path or open an incident; a broad first post-boundary Window with
  TCP and STAMP, both families and both directions has about 480 Pings per
  path and still opens an incident at once. Already open Alerts and
  incidents are judged present on unrestarted data and are not resolved by
  the restart. The boundary is kept at least as long as the loss span (and
  the 60-Window onset lookback) after release.
- **MTR during Silences (Release A1):** manual, upgrade and Rebuild Silences
  suppress notifications only. They never block fresh-loss/path-state trace
  triggers, queueing or manual traces.

Tests in `crates/controller/tests/alert_silences.rs` cover chronic red Pairs,
old buffered exports, post-readiness faults, the 300 s missing-export cap,
carried-over loss without alerting, continuing post-boundary loss, the `fra`
18:24:28 → 18:27 release before the burst, Rebuild readiness and one-hour cap,
manual Silences, MTR during all Silence types, pooled first-Window incident
breadth, a thin pooled sample below `loss_min_pings`, and open loss-red
Alerts and incidents surviving release with production thresholds.
