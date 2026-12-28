# ADR-0021: Controller trace coverage, episodes and visibility

- Status: accepted for reopened issue #68 (Releases A2, A3, B1 and B2; amendments below)
- Supersedes the short-burst and incident-trace limits noted in ADR-0020 for
  Controller scheduling. A3 implements destination-first measurement, phase
  timing and path-failure semantics; Agent early traces, outbox and host trace
  lock remain later releases.

## Decision

The Primary derives trace targets on every collection round from the newest
complete 60-second Windows directly, never from open Alerts, incident state or
Silence state. A Window is lossy when TCP **or** STAMP independently lost at
least 3 Pings and 5%; pooling protocols never replaces that rule. A red run
built from sub-threshold losses starts a `red` episode at the red-run start, and
a later lossy Window starts a new lossy episode. A lossy episode ends after
two consecutive non-lossy Windows (120 s healthy gap). A red episode ends
separately after two consecutive non-red Windows: one non-red Window does not
end it and does not grant a second exemption, while two consecutive non-red
Windows start a fresh red episode with its own exemption at the next red
Window. Each directed path gets one exempt trace per episode, then normal
intervals apply. Episode state is sized
from the Probe inventory to at least `2 * n * (n - 1)` directed path/family
keys; active episodes and episodes seen within the healthy gap are never
evicted, so a production-size fleet cannot reset onsets or storm.

Every affected directed path queues both directions and both families. The
reverse direction inherits the affected episode/onset; each direction gets its
own exemption, and the other family is not held by the first family's cooldown,
expiry or previous trace. Scheduling is global by priority: inbound to the
broadest affected Metro first, primary family then secondary family, outbound
last, and periodic/alert attachment work after loss work. The old four-path
incident cap and per-source sampling cap are removed. Bounds are 512 runnable
queued jobs total, `max(64, 2 * (probes - 1))` runnable jobs per source and 128
new runnable jobs per round; overflow is recorded as a visible `cap` outcome.
Cooldown jobs are excluded from all three limits, remain visible with their
cooldown reason, and runnable jobs get the slots first. Fleet and per-Probe
capacity is checked and reserved atomically before taking a job; when the
fleet is full the scheduler stops dispatching until a running trace finishes or
the run ends, rather than requeueing Busy jobs in a CPU spin.

Loss-evidence jobs expire at `newest_evidence_window_start + 180 s`, incident
attachments at `opening_window_start + 300 s`, and periodic jobs at
`enqueue_time + 3600 s`. Duplicate pushes refresh evidence, maximum loss,
urgency, priority and expiry; the episode onset and identity follow the newest
onset not yet traced, independent of insertion order across directions and
families. Deferred cooldown jobs stay queued and never block another runnable
job; expired jobs are swept with an observable reason. The in-memory queue,
episode exemptions and trace status are cleared by a Controller restart; stored
older traces are labelled as predating a new loss and restart permits at most
one exemption per active episode key.

The Pair page shows per-direction status in priority order `Running`, then
`Traced` since the onset, then `Queued` (so a completed trace stays visible on
a later lossy Window despite a cooldown retry), or `Not traced since loss began
...` with a reason. It labels older traces as predating the loss and states
that ICMP MTR cannot directly measure TCP- or STAMP-only loss. Incident JSON
and messages add `traced_paths`, counting each path once if either direction
has a trace since the incident onset. Slack renders `Traced X of Y paths`
where Y is the incident's impaired paths, including `Traced 0 of N paths` for
a new incident before its trace; legacy saved state without `traced_paths`
omits the line safely. Destination-first measurement is in A3; Agent early traces, the outbox and
the Agent host trace lock are in Release B1 (disabled by default).

## A3: destination-first timing, path failure and additive columns

The Agent runs the fixed-TTL destination probe **first**, then the path
`mtr --report`, under one shared 90 s deadline and existing bounded output.
It records monotonic trace-start-relative offsets in a `timing` object:
`dest_probe_start_ms`, `dest_probe_end_ms`, `path_report_start_ms`,
`path_report_end_ms`, and `measurement_order = "dest_first"`. The destination
sample is therefore authoritative from trace start; hop diagnostics begin
later (~20 s) and that trade-off is documented.

If the path report fails, the Agent still returns a valid document carrying
the destination result, an empty `hops` array and `raw`, and a `path_error`
bounded to 512 bytes. If the destination probe has no usable result too, the
Agent returns a bounded error naming both failures; the Controller rejects
such a document, stores no row, leaves the direction not-traced and does not
increase `traced_paths`. The Controller stores `path_hash = ''` (never a hash
of empty hops), `path_changed = false`, empty hops, and both a bounded
`path_error` and `timing` column. The verdict/UI reads
`Path report failed: <error>; destination result: <destination verdict>` and
never claims the peer was not reached; `reached` is true when any destination
probe was answered by the peer, including a late reply, and the inconclusive
badge derives from the destination result. Alert Slack messages omit the mtr
code block when `raw` is empty but keep the verdict. Other
destination/inconclusive/host state rules are unchanged.

Route comparison filters empty path hashes: a valid trace compares with the
last **valid** trace of that direction/Mesh/protocol. Success A -> failed path
-> success A reports no route change, and a later changed path reports
changed. Failed rows never report a route change themselves.

The `traces` table adds non-destructive columns with empty defaults through
`CREATE`/`ALTER ... ADD COLUMN IF NOT EXISTS`: `trace_id`, `origin`,
`episode_key`, `timing`, `path_error`. `trace_id`, `origin` and `episode_key`
stay empty in A3 (prepared for the later early-trace/outbox release, which
adds no early functionality here). The traces API adds optional `timing` and
`path_error`; old rows omit them and old Agent JSON keeps working. Existing
row order/partitioning/TTL and old binary inserts are unchanged. Agent early
triggers, local outbox, host trace lock and fleet-wide enablement remain a
later release.

## B1: Agent early traces, shared host lock and separate outbox

The optional `AgentConfig.early_traces: Option<bool>` (absent/false by default;
old Agents ignore it) enables Agent-triggered traces only for peers/families in
the applied signed config. The Agent feeds every TCP/STAMP Ping outcome into a
rolling 30 s pooled per-`(peer, family)` window and triggers when
`sent >= 8`, `lost >= 4` and `lost * 100 >= 5 * sent`; ICMP and Payload never
trigger. Because TCP and STAMP are pooled, loss on only one protocol needs
about **13%** loss (`4/30` Pings at 1/s). Per-protocol 60 s lossy bins
(`lost >= 3` and `lost * 100 >= 5 * sent` in TCP or STAMP independently) define
episodes: a new episode starts after at least two complete non-lossy bins
(120 s healthy gap), and a continuing run keeps its episode. At most one early
trace runs per episode, at most one per peer/family per hour and at most three
per Agent per hour, counted when the trace actually starts after taking the
host lock. One bounded pending candidate keeps the highest trailing loss,
then highest lost count, then Metro name ordering, so a chronic peer cannot
starve a new burst. The pending candidate is rechecked against the current
rolling 30 s window at compare, poll and after taking the host lock, so a burst
that has ended is dropped instead of displacing a live one. Sixty-second bins
close only after the Ping timeout past the bin end; later results are
discarded so a closed bin cannot be recreated and the bin map stays bounded.
One early trace runs at a time per Agent. Early traces use
ICMP `mtr`, the shared 90 s deadline, existing bounded output and
destination-first timing, run in a blocking worker without holding the
aggregator/early mutex or blocking the current-thread runtime, and therefore
do not change Ping cadence or Window loss.

**Shared host lock.** `<state_dir>/trace.lock` is a nonblocking exclusive
`flock` held for the full trace execution (destination probe and path report)
by Agent early traces, Controller-issued automatic/manual `agent trace`, and
operator CLI traces. An early trace finding it held yields with `LocalBusy`
and consumes no episode/hourly budget. CLI/Agent `trace` exits with status
**75** and stderr `busy: trace lock held`; the Controller maps that distinct
outcome to `Busy`, requeues the automatic job without stamping `last_auto`,
reports `lock busy`, and skips that source for the rest of the scheduling round
so free Probes are still traced. This enforces at most one trace per Probe (hard fleet
ceiling: 33 concurrent `mtr` processes), while Controller `max_in_fleet`
continues to bound automatic/manual scheduling.

**Manual priority.** A manual Trace now request marks its source Probe
`manual_waiting`, which stops new automatic traces from starting on that
Probe and reserves the next Probe slot/fleet capacity for manual work. If an
automatic/manual trace or host lock is active, the manual request waits for it
to finish, bounded by one trace deadline (90 s), then runs ahead of queued
automatic work. HTTP 409 / CLI "Probe is already tracing; try again" appears
only after that wait expires and only when no trace succeeded; a partial
success redirects to the Pair page and keeps the stored traces. Manual retries
wait one second instead of polling every 100 ms, and stay marked waiting while
retrying. Manual traces run during manual, upgrade and
Rebuild Silences. Automatic traces remain serialized per Probe; manual traces
no longer overlap an active trace on the same locked host.

**Separate outbox.** `pingmesh agent export-traces --state-dir DIR --since
CURSOR` reads `<state_dir>/traces/` entries after cursor
`<outbox_id>:<sequence>` without changing Window export or ADR-0005. Entries
are atomic JSON with `outbox_format = 1`, stable
`id = trace_id = early:<metro>:<started_at_ms>:<peer>:<family>`, `origin =
agent_early`, `episode_key`, A3 `timing` and trace document fields; the outbox
is bounded to 64 entries / 2 MiB / 6 h TTL, pruning oldest entries and poison
files with bounded logs. A random persistent `outbox_id` means a Rebuild/new
VM with an old cursor reads from the beginning. Reads never delete entries;
malformed/oversized poison entries are skipped with the cursor advanced past
them so collection cannot stall. Outbox failures are logged and never affect
Window storage/export, the Window cursor or the fail-closed watchdog. Old
Agents without `export-traces` are a quiet capability-absent no-op for the
Controller (capability-absent `Ok(None)` on an old Agent's CLI exit 2, never a
collection failure).

## B2: Controller early-trace ingestion and canary

Only the Primary pulls each Probe's separate `agent export-traces --state-dir
... --since <cursor>` stream, after the Window round's own storage and cursor
commit. A Secondary never pulls, ingests or advances an early cursor. Per-Probe
outbox cursors persist additively in `trace_cursors` and checkpoint with the
Window cursors; an outbox transport, parse or storage failure is logged
(bounded) and leaves Window collection, Window cursors and companion writes
untouched, and the outbox cursor does not advance. Cursors advance only after
all entries in the pull were stored or skipped. A Rebuild/new `outbox_id`
makes the Agent read from the start; Controller `trace_id` deduplication keeps
even a repeated pull or Primary takeover from adding rows to the plain
`MergeTree` `traces` table.

Each outbox pull accepts at most 32 entries (the Agent's `export-traces` also
returns at most 32 per call and resumes from its cursor), rejects lines over
2 MiB, requires `outbox_format = 1`, a stable `trace_id` matching the source,
start, peer and family, the schema-bounded A3 fields, a fresh timestamp (not
older than the 6 h outbox TTL or more than 5 min in the future), `origin =
agent_early`, protocol `icmp`, and a peer/family/address present in the current
inventory (and in the source's pushed signed config when this Controller knows
it). A3 rules remain binding: a failed path report with no usable destination
result is rejected and never counts as coverage; a failed path with a usable
destination result stores empty hops/raw and path hash with `path_error` and
its destination-based verdict. Malformed, oversized, forged or stale entries
are logged boundedly and skipped while the cursor advances past them, so poison
cannot stall collection. Accepted rows store `trace_id`, `origin = agent_early`,
`episode_key`, `timing`, `path_error`, destination-first `hops` and
`dest_probe`, and populate the in-memory trace status, `traced_paths` and
`last_auto` cooldown so the Controller does not immediately duplicate the
trace. Early traces remain ICMP `mtr` and do not change Window loss or the
fail-closed watchdog.

`[traces] early_enabled` (`off`, list of Metros, or `all`, default `off`)
resolves the signed/pushed `AgentConfig.early_traces`: `Some(true)` only for
selected Metros (`all` selects all; a list selects only its named Metros;
`off` sends nothing/leaves it absent). Invalid names and an empty list are
rejected at config parse. Old Agents ignore the absent additive field. The
default remains `off`; production is not enabled by this release. Document
that `early_enabled` must be removed before rolling a Controller back to a
version whose `[traces]` uses `deny_unknown_fields`, and do not write the key
until all Controllers understand it.
