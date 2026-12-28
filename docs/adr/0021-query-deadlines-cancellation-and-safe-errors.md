# Query deadlines, cancellation and safe errors (issue #69)

**Status:** accepted for issue #69. Supersedes no earlier ADR; relates to
[ADR-0002](0002-long-running-agent-pulled-over-ssh.md) (collection),
[ADR-0003](0003-two-controllers-manual-primary.md) (two independent
Controllers), [ADR-0008](0008-loss-is-judged-over-fifteen-minutes.md)
(rollup and Baseline reads) and
[ADR-0012](0012-web-silences-and-same-origin-posts.md) (same-origin POSTs).

## Context

Read-only measurements on production v0.16.2 (`54d1aaf`, ClickHouse
`26.11.25.11`, 33 Probes, 1,056 Pairs, 1,440 Windows, ~14k Episodes) put the
cold 24h Triage page at p50 **18.72 s** / p95 **19.32 s** on the EWR primary
(FRA ~15.6 s), with warm repeats 0.11–0.36 s. The cold EWR median split was
~4.2 s before day chunks, **~12.7 s in 33 narrowed day-chunk SELECTs** at
concurrency 4, and ~1.4 s after the last chunk. EWR also ran the dominant
7-day Baseline merge shapes ~958 times in two hours (~24 merged queries/min)
versus 120 on FRA. That traffic was 1,645 user-CPU-seconds per two hours, or
~5.7% of four vCPUs, with 15.9–21.3 s of OS CPU runqueue wait: background
merge contention is a plausible contributor, not a proven dominant cause.
Production `system.query_log` had 8× code 202 (max 16 simultaneous queries),
6× code 394 and 1× code 210. `server_timing` was off and no always-on
request logs existed.

The query lifecycle and error surface had concrete gaps:

- Reads sent `readonly=2` and
  `cancel_http_readonly_queries_on_client_close=1` with a fixed 120 s
  `reqwest` timeout; writes, DDL and migrations had **no deadline**.
- No generated `query_id`, no server `max_execution_time` /
  `timeout_overflow_mode`, no exact-ID KILL fallback, no cancellation
  outcome and no always-on structured logs.
- Every route error was returned as raw `{e:#}` text, exposing ClickHouse
  URLs, SQL, response bodies, credentials and filesystem paths in HTML and
  JSON responses (including `/api/rebuilds`, inline trace fragments and the
  logo path), and the webhook banner rendered raw stored `last_error` text.
- Config structs use `#[serde(deny_unknown_fields)]`; adding keys without a
  documented removal step makes a binary rollback fail to start.
- The release target is production 24h Triage **<=10 s** (aim **<=8 s**).
  That is a measurement target, not the default hard deadline: cold pages
  around 18 s would become 504s if the target were used as the default.

**HTTP/1.1 disconnect fact.** With the locked `axum 0.8.9` / `hyper 1.13.1`
stack, a bodyless GET handler in flight is dropped promptly when the client
closes TCP (`poll_read` → `poll_read_keep_alive` → `mid_message_detect_eof`).
HTTP/2 is absent from `Cargo.lock` and `axum`'s `http2` feature is off; no
HTTP/2 design or tests are added. A proxy holding the upstream open, unread
pipelined bytes or a lost FIN can prevent the close from reaching the
Controller; those cases are covered by the request deadline and the server
`max_execution_time` backstop, not by fragile socket watchers.

## Decision

### 1. Always-on query scope

Every ClickHouse request runs inside an always-on task-local `QueryScope`,
independent of the opt-in `server_timing` setting:

- The scope carries a server-generated `request_id` (never user input),
  an origin (`HttpGet`, `HttpPost`, `Collector`, `Alert`, `Transition`,
  `Warm`, `Cli`, `Test`), an allowlisted route/op and allowlisted parameters
  only (`family`, `protocol`, `range`, `window`, `at`, `read`), an absolute
  deadline, a cancellation token/notify and the active query registry.
- HTTP middleware creates the scope for every request. Every spawned or
  `JoinSet` task captures and re-enters it explicitly; in particular
  `timeline.rs::read_pair_chunks` propagates the cloned scope into its chunk
  tasks (and preserves timing instrumentation) so sibling chunk queries are
  cancelled and cleaned up together.
- Direct `Store` callers outside a scope get a safe bounded background
  `QueryScope` with `pm-bg-<id>` and an explicit category default. There is
  no unlimited path.

### 2. Deadlines and the GET/POST distinction

Every interactive GET read handler has a request deadline, sets the scope's
cancel token at expiry, gives cleanup `http.cancel_grace_ms` (250 ms) to
publish a typed `Timeout` and return a safe **504**, then drops the handler
if it is still stuck. Query budgets leave a conservative render/serialize
reserve, and handlers check the deadline/yield between chunk processing,
model stages and rendering.

| Work | Budget |
|---|---|
| Narrowed 24h `GET /triage` and `GET /api/episodes` | `[triage] day_timeout_ms` = **25000** (hard default) |
| `GET /triage?range=24h&read=every-pair` and `/api/episodes?read=every-pair` | `[triage] every_pair_timeout_ms` = **60000** (separate diagnostic oracle budget) |
| Other interactive GET reads | `[http] read_timeout_ms` = **30000** |
| Background warm/collector/alert/transition reads and reads inside POST handlers | `[clickhouse] read_timeout_ms` = **120000** |
| Writes (ordinary INSERT) | `[clickhouse] write_timeout_ms` = **120000** |
| DDL (ALTER/schema) | `[clickhouse] ddl_timeout_ms` = **300000** |
| Whole-table partition-copy schema migrations | `[clickhouse] migration_timeout_ms` = **21600000** (6 h, finite, hours-long and distinct from write/DDL) |
| KILL cleanup | `[clickhouse] cancel_timeout_ms` = **2000** |

- The default hard day deadline stays **25000 ms** while the acceptance
  target is **<=10 s** (aim **<=8 s**). The default is not tightened until
  owner-approved production evidence shows the target is met with headroom.
- The `every-pair` oracle has its own longer bounded budget; it is not a
  production default path.
- Mutating POST routes (`/silence`, `/silence/lift`, `/silence/clear`,
  `/alerts/threshold`, `/trace`) are **exempt** from the GET handler
  deadline. They keep today's disconnect-drop semantics, give each
  statement its own category deadline and return safe errors. A write,
  DDL or migration `QueryGuard` **never** issues KILL on timeout or
  disconnect; the server deadline is the backstop.
- Synchronous model and rendering work cannot be interrupted by Tokio.
  Deadline checks and yields bound the overrun to the current synchronous
  section; a response may therefore exceed its deadline only by that
  unavoidable section, and the GET grace bound limits how long an
  already-cancelled request may delay its 504.

### 3. Store request shape and response classification

`Store` exposes explicit `run_read`, `run_write`, `run_ddl`, `run_migration`
and `kill` entry points; statement category comes from the call, never from
SQL-text inference. Every statement:

- gets a unique generated `query_id` with a strict internal charset;
- carries URL `max_execution_time` (strictly positive, fractional seconds)
  and `timeout_overflow_mode=throw`, computed from the **remaining absolute
  budget** minus a 250 ms margin;
- counts connect time inside the total budget, never on top;
- sends **no query** and returns a typed `Timeout` when the remaining budget
  is at or below the margin/minimum (tested just above, equal, below and
  expired for every category, including KILL);
- keeps `readonly=2` and `cancel_http_readonly_queries_on_client_close=1`
  for reads only;
- audits statement `SETTINGS` so SQL cannot override `max_execution_time`
  to `0`.

Schema migration copies use a fixed deterministic per-table/schema-version
`query_id`. On retry, the migration first checks `system.processes`
read-only for that exact ID. If the copy is still running, it waits boundedly
inside `migration_timeout_ms` without dropping the staging table underneath
it, and fails startup safely if the budget expires. Every `system.processes`
poll is itself read-only and capped at the remaining migration deadline (never
the 120 s background read budget), the wait never overshoots that deadline, and
the poll arms no cleanup KILL. Migrations are never KILLed.

Response handling bounds error-body reads and detects HTTP-200 streaming
`__exception__` / `DB::Exception` trailers before RowBinary decode using a
bounded rolling scanner shared by dense RowBinary, sparse RowBinary and text
reads. A trailer and its `Code: N` must be complete (the code must be followed
by a non-digit delimiter), so a marker, `Code:`, digit or `DB::Exception` split
across arbitrary HTTP chunks is reassembled without feeding trailer bytes to
the decoder or classifying a truncated code, and an overlong incomplete
trailer becomes a safe protocol error. Classification:


- `159` / HTTP `408`: Timeout;
- `394`: Cancelled;
- `202` / `241` (`MEMORY_LIMIT_EXCEEDED`): Overloaded (no automatic waiter
  retry; 241 is overload, **not** Cancelled);
- `785`: benign "nothing to kill";
- `403`: KILL denied;
- other 5xx/transport failures: Unavailable/internal.

Errors never embed the ClickHouse URL, response body, rows, SQL or
credentials; `StoreError` has a safe typed `Display`/`anyhow` chain so even
leftover log call sites cannot leak secrets.

### 4. QueryGuard cleanup and exact-ID KILL

On timeout, cancellation, transport/decode error or a dropped future, the
request is closed and its exact active generated read query IDs are
enqueued for a bounded non-recursive cleanup worker:

- concurrency 2, queue depth <=32, per-task lifetime <=
  `cancel_timeout_ms`;
- one KILL may batch one request's exact generated IDs
  (`query_id IN (...)`); a KILL statement has its own generated `query_id`,
  positive deadline and client timeout;
- code `785` (query not running) is **rechecked once** with the same exact
  generated IDs after a short bounded delay inside `cancel_timeout_ms`
  before being declared benign: a read that had not yet registered in
  ClickHouse when the first KILL ran can start immediately after that 785,
  and would otherwise escape cleanup in the stripped-deadline/cancel
  fallback case. Every KILL attempt (initial, transport retry and 785
  recheck) applies the same exhausted-budget check before sending: remaining
  budget at or below the 250 ms margin emits `budget_exhausted` and sends no
  HTTP request, never a clamped `max_execution_time`. Only one transport
  retry (no headers received) or one 785 recheck is allowed per task;
  `394`/`403`/`202`/failure outcomes are logged;
- each target generated `query_id` is logged with its actual cancellation
  outcome (`query_cancel` on a dropped future, before the KILL runs) and
  its actual KILL outcome (`kill_outcome`, one event per victim with
  `batch_query_id`);
- the worker never kills by pattern, never kills writes, DDL or
  migrations, and never touches unrelated queries.

ClickHouse checks `max_execution_time` only at designated points and not
during most planning or aggregation-state merging, so exact-ID KILL is the
second bound for a read that outlives its server deadline; it is cleanup
only and requires generated IDs and the configured user's KILL grant.

### 5. Cache followers (one origin-agnostic rule)

The same follower rule applies to every cache user, including GET,
POST-handler reads, alerts, transitions, warm and collector:

- errors are never cached;
- a follower adopts a leader's typed `Timeout`/`Cancelled`/`Dropped` as
  final only if its own deadline has expired or is no later than the
  leader's; otherwise it reloads through single-flight under its own
  remaining budget, with **no one-retry cap**, so repeated leader
  disconnects are still served;
- `202`/`241` overload propagates without retry;
- a waiter timing out never cancels the leader or another waiter.

A shorter-budget interactive day leader therefore does not cause a false 504
for a longer-budget Matrix, Now, alert, transition or POST-handler follower.

### 6. Safe HTTP errors and always-on safe logs

All route errors, including `/api/rebuilds`, inline HTML fragments
(`traces_html`, `silence_html`, `alerts_page`, `map`, probes, pair, problems,
episodes, matrix) and the logo path, use one bounded safe formatter:

- status classes: **504** timeout, **503** overload/unavailable, generic
  **500**, with existing **400** validation responses preserved;
- themed escaped HTML with an allowlisted retry link (only `family`,
  `protocol`, `range`, `window`, `at`, `read`) and the server-generated
  `request_id`; JSON error envelope with `error`, `kind`, `request_id`
  and `retry_after`;
- `Retry-After` on 503/504 and `Cache-Control: no-store` on every error;
- never `query_id`, ClickHouse URL, SQL, exception text, raw body, row,
  credential, webhook URL or internal path;
- the webhook banner/probes page only render an allowlisted static webhook
  error string or `HTTP NNN` (bounded), never raw stored URLs;
- `alerts_page::banner` uses the same request scope with a small capped
  remaining sub-budget; on expiry it returns the already built page
  without the banner and logs the expiry.

Structured JSON logs are always on, built by pure functions with a bounded
test capture sink. Events are `http_request`, `slow_request`,
`query_slow`, `query_timeout`, `query_cancel`, `query_error`,
`kill_outcome`, `client_disconnected`, `cancel_outcome` and
`triage_profile`. Every query and KILL event carries the request's
`route`, static `operation`/`stage` (a fixed route/origin classification or
chunk-stage label, never SQL), allowlisted endpoint `params` and generated
`query_id`; `kill_outcome` emits one line per exact target `query_id` with
the batch's own `batch_query_id` and the actual outcome, and a future drop
(for example a client disconnect) logs each victim `query_id` on the
`query_cancel` path instead of relying only on the error-return path.
Fields are limited to `request_id`, `origin`, `method`/`route`,
allowlisted params, static `operation`/`stage`, `query_id` (internal logs
only), timings, budget/threshold, HTTP/ClickHouse status and code, and
kill/cancel outcome. Logs never include SQL, raw response bodies, headers,
credentials, webhook URLs, raw `path_and_query` or secrets.
`server_timing` remains opt-in and additive. ClickHouse-backed tests fail
rather than silently skipping when ClickHouse is unavailable.

### 7. Controller-side stage attribution

`system.query_log` SQL duration and wire bytes cannot measure Controller
decode/judge time or idle chunk slots, so the narrow day read also records
a lightweight per-request stage profile on the request scope and emits one
safe `triage_profile` event from the middleware:

- walls: `pre_chunk_ms` (request start to first chunk read: Matrix,
  screening, receipts/Rebuilds/Baseline, old-day counts), `chunk_ms` (sum
  of `read_pair_chunks` sessions) and `post_chunk_ms` (model/Episode claims,
  hydration gaps, render/serialize);
- Controller stages: `chunks.hourly_count_select`,
  `chunks.minutes_select`, `chunks.span_select`,
  `chunks.transfer_decode` (HTTP streaming/RowBinary decode),
  `chunks.judge_cpu` (chunk CPU after select) and `chunks.slot_idle`
  (coordinator waiting with fewer than `CHUNK_CONCURRENCY` chunks in
  flight).

The production-shaped benchmark asserts these fields are present and
records both SQL stage totals and Controller stage totals; the loaded gate
checks the stage budgets (pre-chunk <=1.5 s, chunk <=5 s, post-chunk
<=1.5 s) alongside p95 <=10 s (aim <=8 s).

### 8. Rollback is binary plus config-key removal

Issue #69 introduces no schema or data migration of its own; rollback to
v0.16.2 is restoring the old binary plus config rollback. Because
`TriageConfig`, `HttpConfig` and `ClickHouseConfig` use
`#[serde(deny_unknown_fields)]`, **any** new key left in `controller.toml`
prevents v0.16.2 from starting.

Rollback checklist:

1. Stop the new Controller.
2. Remove **all 12** new keys from `/etc/pingmesh/controller.toml` (do not
   print the file; it contains credentials and webhook URLs):
   - `[triage]`: `day_timeout_ms`, `every_pair_timeout_ms`
   - `[http]`: `read_timeout_ms`, `slow_request_ms`, `cancel_grace_ms`
   - `[clickhouse]`: `connect_timeout_ms`, `read_timeout_ms`,
     `write_timeout_ms`, `ddl_timeout_ms`, `migration_timeout_ms`,
     `slow_query_ms`, `cancel_timeout_ms`
3. Restore the v0.16.2 binary, start it and verify Triage, collector pulls,
   alert delivery and startup. Leaving any of the 12 keys prevents startup.
4. Releases run with no new keys present (defaults only) unless the owner
   explicitly tunes them.

Roll back if production cold p95 stays >10 s, the 504 rate rises, alert or
collector budgets change unexpectedly, KILL cleanup load/cleanup regresses,
or migration startup fails. The operational procedure, log correlation and
health checks are in
[`docs/runbooks/query-lifecycle.md`](../runbooks/query-lifecycle.md).

## Consequences

- Overload and slow reads become bounded, safe 503/504 answers instead of
  hanging handlers or leaking ClickHouse URL/SQL/body/credentials.
- Normal cold 24h Triage must stay below the 25 s hard deadline with the
  release target <=10 s (aim <=8 s); the 25 s default protects cold pages
  while read-path optimization is measured.
- Exact-ID KILL is cleanup only, reads only, with bounded worker concurrency
  and queue depth; production KILL or cancellation tests require a separate
  approved exact scope.
- Local synthetic benchmarks and fixture goldens do **not** prove deployed
  production <=10 s. Production <=10 s is claimed only after owner-approved
  deployment and read-only measurement on EWR/FRA; issue #69 stays open
  until then.
- Known pre-existing issue #38 Pair-test failure is recorded separately and
  not masked by this change.
