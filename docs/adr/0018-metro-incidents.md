# One notification per Metro incident when N > 1

Amends [ADR-0016](0016-alert-delivery-threshold.md). Relates to
[ADR-0008](0008-loss-is-judged-over-fifteen-minutes.md) (loss is judged over
fifteen minutes), [ADR-0012](0012-web-silences-and-same-origin-posts.md)
(Silences), and [`crate::alerts`](../../crates/controller/src/alerts.rs) /
[`crate::webhook`](../../crates/controller/src/webhook.rs).

**Amended by [ADR-0019](0019-timely-incidents-and-traces.md) (issue #64):** at
N of 5 or more an incident no longer waits for its member Alerts to last
`fire_after_windows`, and paths with low pooled loss count towards N.

**Amended by [ADR-0020](0020-incident-onset-causes-and-short-burst-traces.md) (issue #68):**
The id format stays `metro:<metro>@<start>`, but `start` is now the
occurrence onset computed from per-path continuous red/unreachable runs
(not the earliest member Problem start described below), floored at the
Metro's persisted `last_resolved_at`, with a deterministic collision
suffix for a colliding open legacy id. Open legacy incidents keep their
stored id/start until resolution. Cause flags and latency/loss/unreachable
counts are added to incident state and webhook `IncidentDetail` messages;
latency-red paths count under ADR-0004 and messages name latency drift.
The original decision text below is kept for history; the new rules are
in ADR-0020.

## Context

Issue #57 re-examined the effective `min_firing_alerts_per_metro = 10`
setting against four hours of production alert history (the repeatable audit
is in [`docs/runbooks/alert-audit.md`](../runbooks/alert-audit.md)). The
configured value was saved and the delivery gate did what ADR-0016 described,
yet it measured the wrong unit:

- **N counted Alerts, not impaired paths.** A sick Probe absorbs dozens of
  Pairs into one Alert, so it added 1 to its Metro (2 with both families).
  As an incident grew its count fell below N; as it shrank it fragmented into
  Pair Alerts and crossed N. A single lost Probe also counted as 1, so at
  N = 10 it was normally held, while broad outages (for example `dfw`) could
  produce no notification at all. Only `widespread` and `lost:fleet` were
  exempt.
- **The count was inflated by duplicates and recovering Alerts.** IPv4 and
  IPv6 counted separately and both directions of one Pair counted, so 12
  firing Alerts at `jnb` represented only 7 distinct peers. Alerts stayed
  counted through 15 (or 60) good Windows, so recovering Alerts helped cross N.
- **Crossing N released the whole backlog as individual messages.** N = 10
  therefore implied a burst of roughly 10 or more individual messages.
- **Alert ids could be reused and delivered firings matched by id alone.** An
  old delivered firing could authorise a RESOLVED for a later occurrence
  whose firing was cancelled, producing an orphan resolution.

Raising N or adding a cooldown would worsen the broad-outage suppression. The
owner chose to reopen aggregation for N > 1 while leaving N = 1 unchanged.

## Decision

- **N = 1 is unchanged.** Every Alert still delivers its individual
  notification immediately (subject to Silences), as before. No Metro
  incidents are created while N = 1. Tests for the default N = 1 must keep
  passing unchanged. An open individual Alert keeps its firing severity in
  `OpenAlert.severity` for webhook acceptance and resolution (so an
  `unreachable`-only hook still receives the RESOLVED after a red tail);
  the current Window's severity is stored separately and used only to let
  Metro incidents observe a red → unreachable worsening.
- **N > 1 counts distinct impaired paths at one Metro.** A path is an
  unordered Metro pair (`ams>fra`), counted once across IPv4, IPv6 and both
  directions. Only red and Unreachable paths count; yellow never counts,
  including yellow Pairs inside a sick-Probe Problem. An Alert contributes
  its red/unreachable paths only when it is present now (`good == 0`), not
  silenced, and not a collapsed `widespread`/`lost:fleet` Alert. A sick-Probe
  or Host-suspect Alert is expanded into its red/unreachable paths. Silence
  is applied per path as well as per Alert: a path touching an actively
  silenced Metro is excluded even when it comes from an Alert whose own
  subject (only the sick Probe) is not silenced. The same filter applies to
  the paths listed as still impaired on resolution, so planned work is not
  reported as still impaired.
- **Each path is attributed once.** As in `problems::group`, take the Metro
  with the most paths first, claim its paths, then recount the remaining
  paths; ties break deterministically by Metro name. This keeps an outage at
  one Metro from pushing every peer over N. An open incident keeps its
  attribution stable from one Window to the next while the paths are still
  impaired.
- **One open incident per Metro.** The incident id is
  `metro:<metro>@<start>`, where `start` is the earliest start of the member
  Problems contributing paths. It opens as soon as at least N paths are
  attributed (member Alerts have already waited `fire_after_windows`), is
  persisted in `alert_progress`, and is exposed in `GET /api/alerts` as
  `incidents` while member Alerts remain in `open`. It sends one FIRING and
  one RESOLVED per webhook whose `min_severity` and `kinds` accept it.
  Incident rows are not repeated by `repeat_every`; individual Alert repeats
  are not queued while N > 1 so lowering N to 1 cannot release a pile of
  stale repeats.
- **Resolution reuses damping.** While fewer than N paths are attributed the
  incident's `good` count rises; it resolves after `resolve_after_windows`
  (or `flap_resolve_after_windows` when flapping under the existing flap
  history key `metro:<metro>`). A silenced Metro holds its incident open
  unchanged (title, paths and severity included) without escalating or
  resolving. A present collapsed `widespread`/`lost:fleet` Alert covering the
  incident's paths, or a present lost-Probe Alert at the incident's Metro,
  likewise holds it rather than reporting it recovered. A resolution reports
  its duration and any paths still impaired (excluding paths touching a
  silenced Metro): `recovered` only when zero paths remain, otherwise
  `below N: <k> paths still impaired`.
- **Individual rows stay, but are held for N > 1.** The individual Alert
  rows remain in the queue as the audit trail and are cancelled as stale on
  resolution as ADR-0016 describes. While N > 1 the gate never releases them
  into webhook deliveries; lowering N to 1 releases them in that request.
  Raising N back to > 1 holds new ones again. Raising N while an individual
  firing was already delivered still lets its resolution close it. An open
  incident keeps its previous attribution while it still has at least N
  candidate paths; a fading incident below N does not seed ownership and
  cannot hold another Metro below the boundary.
- **Bypasses.** A single lost-Probe Alert (`lost:<metro>`) now bypasses N
  immediately, like `lost:fleet` and `widespread`. This changes the ADR-0016
  behaviour and its existing test that held a lone lost Probe at N = 2.
  Collapsed catastrophic Alerts remain exempt.
- **Escalation.** An open incident that worsens from `red` to `unreachable`
  sends one escalation FIRING (including to an `unreachable`-only webhook),
  then sends no further escalations. An open individual Alert's current
  severity is refreshed separately from its firing severity so the incident
  can observe that change without changing resolution acceptance.
- **Actionable, bounded message.** A Metro incident message carries a title
  such as `del: 10 of 11 paths impaired (IPv4+IPv6)`, up to three worst
  paths ranked by per-path severity then loss percentage with a count of the
  rest, and an optional Check line derived only from known facts. Host-suspect
  and sick-Probe facts are taken only from an Alert about the incident's
  Metro (a peer sharing a path does not blame this Metro), the Probe's
  Host-suspect flag is carried even when its Problem kind is `probe`, and
  direction wording comes from the affected Pairs (`outbound only`,
  `inbound only`, both, or mixed). It omits `mtr --report` output, keeps the
  length bounded, and links to Triage and Map when `alerts.base_url` is
  configured. Existing `AlertMessage` fields are kept; `incident` and
  `escalation` are additive.
- **Grafana IRM correlation.** JSON FIRING, escalation and RESOLVED messages for an incident carry the same `groupKey`, equal to the occurrence's `id`, while `status` distinguishes `firing` from `resolved`. IRM's Grouping template `{{ payload.groupKey }}` therefore threads them into one alert group, and its enabled Auto resolution template `{{ payload.status == "resolved" }}` closes that group. A resolved IRM group does not accept a later FIRING event, so IRM starts a new group for the next occurrence even if Pingmesh reuses an incident id. The same contract applies to individual Alerts.
- **Resolution matching.** A queued resolution is authorised by any delivered
  firing row for its `(webhook, alert id)` after the previous resolved row
  for that key and before the resolution row. Repeats and the escalation are
  firing rows of the same occurrence, so a pending or cancelled repeat or
  escalation does not hide an earlier delivered firing, while an older
  occurrence's delivered firing cannot authorise a reused id.
- **Operator visibility.** `/api/alerts` adds `incidents`. The Probes page
  threshold control explains path counting and warns when N exceeds the
  number of possible peer paths in the Mesh. Old `alert_progress` JSON
  without `incidents` or `impaired` loads with the defaults; old open Alerts
  fall back to their `members` list for impaired paths.

## Considered options

- *Raise N or add a cooldown only:* hides more broad incidents and leaves
  the noisy release burst unchanged.
- *Digest the existing individual releases:* less volume, but still misses a
  broad incident that never crosses N because it is collapsed into one sick
  Probe Alert.
- *Require loss in 3 of the last 5 Windows:* cuts long-lived incidents but
  drops a short high-loss minute; revisit separately for N = 1.
- *Lower N to 5 now:* a later tuning choice; the threshold remains editable.

## Consequences

- Operators get roughly two messages per Metro incident (FIRING and
  RESOLVED, plus at most one escalation) instead of a burst of individual
  Alert messages. A loss-only replay of stored Windows estimated 4 messages
  for 4 hours and 8 messages for about 25 hours at N = 10, versus 67 delivered
  messages in the audited 4 hours.
- Suppression safeguards: lost Probes, `widespread` and `lost:fleet` bypass
  N; held individual Alerts stay visible in the UI and API; Silences still
  take precedence.
- **Rollout/rollback.** On first evaluation after upgrading, incidents that
  already exceed N open and send one FIRING (including a pre-existing
  `cdg` IPv6 outage). An older binary ignores the incident state and may
  cancel pending incident rows; an open incident could then lack a RESOLVED
  after rollback, so release notes should mention it.
- **Threshold edits.** Lowering N to another value above 1 takes effect at
  the next evaluation, not within the POST; lowering to 1 releases held
  individual rows within the POST. Raising N holds new individual rows and
  closes already-delivered ones normally.
- **Limits and follow-ups.** This ADR still uses directional Pair subjects
  (identity churn remains for individual Alerts), does not by itself send a
  once-per-shift digest for severe narrow faults such as `dfw-jnb` below N,
  and requires the loss-only replay estimate to be checked against live
  post-deployment history. Individual Alert severity tracking is kept
  separate from `OpenAlert.severity` and used only for incident escalation.
