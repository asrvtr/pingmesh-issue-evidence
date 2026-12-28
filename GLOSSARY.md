# Pingmesh

An always-on, any-to-any latency and loss mesh between Vultr metros, used by network operations to answer "is the inter-metro network healthy right now, and if not, where is it broken?"

## Language

**Metro**:
A Vultr location (e.g. Tokyo, Frankfurt). Hosts exactly one Probe.
_Avoid_: Region, site, DC, location

**Probe**:
The VM in a Metro that sends and answers Pings. One per Metro, identified by its Metro, so a rebuilt VM is still the same Probe. A Probe is a row and a column of the Matrix.
_Avoid_: Node, vantage point, probe VM, agent (for the machine)

**Rebuild**:
Replacing a Probe's VM. History carries on, but the Probe's Baselines restart, because the new VM may route differently. With a CSV Inventory, a Metro whose address changes has been rebuilt.
_Avoid_: Reprovision, replace, redeploy

**Inventory**:
The list of Probes the Controllers know about: each Metro and its VM's addresses. By default a CSV file maintained by hand; optionally the Vultr API.
_Avoid_: Fleet list, hosts file, CMDB

**Trace**:
One fixed-TTL destination probe followed by an `mtr --report` run on a Probe towards one of its peers, in one direction, family and protocol (ICMP for new traces; historical TCP), stored on the Primary with its hops and trace-start-relative timing. The destination sample is authoritative for whole-run final-host loss; a failed path report still keeps the destination result with a bounded `path_error` and empty path hash, unless the destination probe also has no usable result, in which case the trace is rejected and not counted as coverage. A trace says where on the path packets are lost and whether the path changed; a Ping cannot.
_Avoid_: Traceroute (mtr is what runs), path test

**Early trace**:
An ICMP `mtr` trace started by an Agent itself during a burst, before a Window completes, when the Agent's rolling 30 s TCP/STAMP loss trigger fires for a configured peer/family and episode/hourly budgets allow. Optional and disabled by default (`AgentConfig.early_traces`); stored locally in the trace outbox until a Controller pulls it and shares the host trace lock with all other trace origins.
_Avoid_: Agent automatic trace, immediate trace

**Trace outbox**:
The separate bounded local queue under `<state_dir>/traces/` (`outbox_format = 1`, 64 entries / 2 MiB / 6 h TTL) exported non-destructively by `pingmesh agent export-traces` under a `<outbox_id>:<sequence>` cursor. Not part of the Window export/ADR-0005 and never affects the Window cursor or fail-closed watchdog.
_Avoid_: Trace buffer, trace export format (that names the Window format)

**Host firewall**:
The nftables rules on a Probe that decide who may reach it. The Agent applies them from the config the Primary pushes.
_Avoid_: Firewall group (that is the optional Vultr-side alternative), iptables

**Agent**:
The long-running software on a Probe that sends Pings on its own schedule and keeps their results.
_Avoid_: Daemon, collector

**Ping**:
One measurement attempt from one Probe to another.
_Avoid_: Probe (for the measurement), packet, test

**Controller**:
A central server that collects every Agent's results on its own and serves the Matrix. There are two, in different Metros, each with its own full copy of the data.
_Avoid_: Control plane server, master, orchestrator

**Primary**:
The one Controller, chosen in configuration, that may change things: create Probes, push configuration, upgrade Agents and send alerts. A person moves this role between Controllers.
_Avoid_: Leader, master, active

**Pair**:
An ordered (source Probe, destination Probe). A→B and B→A are different Pairs and are measured independently.
_Avoid_: Link, path, route

**Mesh**:
Every Pair, for one address family (IPv4 or IPv6). There is one Mesh per address family.
_Avoid_: Full mesh, topology

**Matrix**:
The view of one Mesh: rows are source Probes, columns are destination Probes, and each cell shows one Pair's health.
_Avoid_: Heatmap, grid

**Window**:
A fixed one-minute period over which a Pair's Pings are summarised into latency percentiles and loss. It is the smallest unit the Matrix shows.
_Avoid_: Interval, bucket, sample

**Baseline**:
A Pair's own normal latency, taken from its recent history. A cell is coloured by how far the Pair has drifted from its Baseline, not by its absolute latency.
_Avoid_: Threshold, SLA, normal

**Host-suspect**:
A Probe whose own VM looked unhealthy during a Window (e.g. high CPU steal), so its Pairs' readings may reflect the host rather than the network. It is a flag shown on top of a Pair state, not a state itself.
_Avoid_: Noisy probe, bad host

**Clock-suspect**:
A Probe whose system clock drifted too far from its time source during a Window, so one-way delays measured against it cannot be trusted. Its round-trip and loss readings are unaffected. Like Host-suspect it is a flag shown on top of a Pair state, not a state itself.
_Avoid_: Clock skew, unsynced, bad NTP

**Problem**:
A group of non-Healthy Pairs with one likely explanation: a Probe whose Pairs are widely affected, a Host-suspect Probe, or a single Pair and possibly its reverse. The Triage view lists Problems, not Pairs.
_Avoid_: Incident, issue, alert

**Episode**:
A run of Windows in which a Pair or a Probe was continuously not Healthy: the same subjects a Problem groups, followed over time instead of judged in one Window. A short recovery does not end it, so a Pair that flaps is one Episode. It is ongoing while it reaches the latest Window and ended otherwise. The Triage view's 24h range lists Episodes, recovered ones included, worst first.
_Avoid_: Incident, outage, flap

**Alert**:
A message the Primary sends when a Problem, or a lost Probe, has lasted long enough to matter, and again when it ends. One Alert stands for one Problem, not for each of its Pairs. At the default N = 1 its webhook notification delivers immediately; for N > 1 the individual Alert stays open and visible as the audit trail while its own notification waits and one **Metro incident** carries the webhook message (see [ADR-0016](docs/adr/0016-alert-delivery-threshold.md) and [ADR-0018](docs/adr/0018-metro-incidents.md)).
_Avoid_: Page, notification, incident

**Metro incident**:
A webhook summary for one Metro at N > 1, id `metro:<metro>@<start>` where `<start>` is the onset of that occurrence, computed from per-path continuous red/unreachable runs (capped at the 60-Window timeline and floored at the Metro's previous resolution) and frozen for the occurrence so separate occurrences at one Metro get distinct ids and groupKeys (see [ADR-0020](docs/adr/0020-incident-onset-causes-and-short-burst-traces.md)). It opens when at least N distinct impaired paths (unordered Metro pairs, counted once across IPv4/IPv6 and both directions, excluding yellow) are attributed to that Metro. At N of 5 or more, a path whose loss is over the limit only with its protocols, Meshes and directions added together counts too (see [ADR-0019](docs/adr/0019-timely-incidents-and-traces.md)). Latency-red paths count, and messages and webhook JSON name latency drift with additive `latency_paths`/`loss_paths`/`unreachable_paths` counts (omitted when zero or unknown; see [ADR-0020](docs/adr/0020-incident-onset-causes-and-short-burst-traces.md)). It sends one FIRING and one RESOLVED plus at most one red→unreachable escalation; member Alerts remain individually listed in `/api/alerts`.
_Avoid_: Metro outage, summary Alert

**Silence**:
A period in which a Probe's Alerts are held back, set by hand for planned work (including the Primary's Probes page, which sets a manual Silence for 24 hours and can lift it early) or automatically while the Probe is being rebuilt or upgraded. A silenced Probe still shows its state in every view.
_Avoid_: Mute, maintenance mode

**Payload Ping**:
A Ping that sends a near-MTU payload after the TCP handshake and times its echo, to catch faults that only affect large packets.
_Avoid_: MTU probe, big ping

**STAMP Ping**:
A Ping sent as a STAMP test packet (RFC 8762) over UDP and reflected by the peer's Agent. Both Probes timestamp the packet, so a STAMP Ping measures round-trip time with the peer's own handling time taken out, a one-way delay in each direction, and which direction a lost Ping went missing in.
_Avoid_: TWAMP, TWAMP-Light, STAMP probe, test packet

**Forward** and **Reverse**:
The two directions of a Pair, named from the Pair's own order: Forward is source Probe to destination Probe, Reverse is the way back. A Pair's Forward direction is always the one it is named for, whichever Probe did the measuring.
_Avoid_: Near-end and far-end, outbound and return, upstream and downstream

**Delay change**:
How far one direction of a Pair has moved from its own Baseline, as STAMP Pings read it. Each direction's reading includes the offset between the two Probes' clocks, so it is shown only as movement, never as the absolute one-way latency itself: that offset drifts slowly and moves both readings of a direction together, so a step in one direction that is not in the other is a real change in that direction's path. The absolute one-way delay is a separate figure, corrected by both Probes' reported clock offsets and withheld when the clocks cannot justify it (ADR-0015). Delay change is evidence on the Pair page and colours nothing.
_Avoid_: One-way latency, asymmetry, skew

### Pair states

A Pair is in exactly one of these states in a given Window.

**Healthy**:
Pings were answered, and both latency and loss are close to the Pair's Baseline.

**Degraded**:
Pings were answered, but latency has drifted from the Baseline or loss is higher than normal.
_Avoid_: Bad, red, alerting

**Unreachable**:
Pings were sent and none were answered.
_Avoid_: Down, dead, black-holed

**Stale**:
The Controller has no fresh results from the source Probe, so the Pair's state is unknown. This is a Controller-side gap, not evidence of a network fault.
_Avoid_: Missing, no data, unknown

**Transition**:
A Pair moving from one state to another between consecutive Windows. The Primary records each Transition.
_Avoid_: Event, flap, alert

### Query lifecycle and safe errors (issue #69)

**Query scope** (`QueryScope`):
The always-on task-local context carrying a server-generated `request_id`, origin, allowlisted route/op and parameters, absolute deadline, cancellation token and active query registry to every ClickHouse request. Every spawned or `JoinSet` task re-enters it explicitly; direct `Store` callers without a scope get a bounded background scope (`pm-bg-<id>`). Never contains user input or secrets.
_Avoid_: tracing span, request context (for this)

**Query budget** (`QueryBudget`):
The absolute deadline plus origin and category for one ClickHouse statement. Enforced on the server (`max_execution_time` with `timeout_overflow_mode=throw`) and on the client; connect time is inside the total budget and a budget with at most 251 ms remaining is exhausted and never sent. See [ADR-0021](docs/adr/0021-query-deadlines-cancellation-and-safe-errors.md).
_Avoid_: timeout (alone), config deadline

**Query kind**:
The explicit statement category selecting its budget and cleanup rule: `Read`, `Write`, `DDL`, `Migration` or `Kill`. Only reads carry `readonly=2` + cancel-on-client-close and are ever eligible for exact-ID KILL cleanup; writes, DDL and migration copies are never KILLed.
_Avoid_: statement type (for budget category)

**GET request deadline**:
The per-request deadline on interactive GET handlers: `[triage] day_timeout_ms` (hard default 25 s) for narrowed 24h `/triage` and `/api/episodes`, `[triage] every_pair_timeout_ms` (60 s) for `?read=every-pair`, and `[http] read_timeout_ms` (30 s) for other reads. On expiry the handler cancels, gives `[http] cancel_grace_ms` (250 ms) to publish a typed timeout and return a safe 504, then drops. The <=10 s (aim <=8 s) release target is a measured goal, not the default deadline. Mutating POSTs are exempt and keep per-statement deadlines.
_Avoid_: page timeout, client timeout

**Every-pair oracle budget**:
The separate longer bounded deadline `[triage] every_pair_timeout_ms` (default 60 s) used only for the explicit `?read=every-pair` correctness oracle; not a production default path.
_Avoid_: fallback deadline, full read timeout

**Safe route error**:
A bounded HTML or JSON error response from the shared formatter: 504 timeout, 503 overloaded/unavailable, generic 500, existing 400 validation preserved; themed escaped HTML with an allowlisted retry link (`family`, `protocol`, `range`, `window`, `at`, `read`) and `request_id`, or a JSON envelope with `error`/`kind`/`request_id`/`retry_after`; `Cache-Control: no-store` always and `Retry-After` on 503/504. Never exposes `query_id`, ClickHouse URL/SQL/body/rows, credentials, webhook URLs or filesystem paths.
_Avoid_: error page (when raw or unbounded), 500 with `{e:#}`

**Structured lifecycle log**:
Always-on JSON events built by pure builders and emitted to stderr (plus a bounded in-memory test capture): `http_request`, `slow_request`, `client_disconnected`, `cancel_outcome`, `query_slow`, `query_timeout`, `query_cancel`, `query_error` and `kill_outcome`. Only allowlisted fields (`request_id`, `origin`, route/op, allowlisted params, stage, `query_id`, timings, HTTP/ClickHouse status/code, outcome) are accepted; no SQL, bodies, headers, credentials, webhook URLs, raw query strings or secrets. See [docs/runbooks/query-lifecycle.md](docs/runbooks/query-lifecycle.md).
_Avoid_: debug log, audit trail (for this)

**KILL cleanup worker**:
The bounded non-recursive worker that, on read timeout/cancel/error/future drop, issues exact-ID `KILL QUERY WHERE query_id IN (...)` for the request's active generated read IDs only: concurrency 2, queue <=32, lifetime <= `[clickhouse] cancel_timeout_ms`, own `query_id`/deadline/client timeout, tolerates 785, one bounded retry on 785 before headers, logs 394/403/202/failure. Never kills by pattern, writes, DDL, migrations or unrelated queries; required because ClickHouse `max_execution_time` is not checked during most planning/aggregation merging.
_Avoid_: query reaper, KILL all

**Rollback key removal**:
The mandatory step of removing all 12 new `[triage]`/`[http]`/`[clickhouse]` config keys before starting v0.16.2, because all config structs use `#[serde(deny_unknown_fields)]` and leaving any key prevents startup. Issue #69 adds no schema/data migration; rollback is the old binary plus this config removal and normal health verification. See [ADR-0021](docs/adr/0021-query-deadlines-cancellation-and-safe-errors.md).
_Avoid_: config downgrade (alone)
