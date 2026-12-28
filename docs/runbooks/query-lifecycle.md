# Query lifecycle: logs, correlation, rollback and health (issue #69)

This is the operator runbook for the issue #69 always-on query lifecycle,
exact-ID read cleanup, safe UI errors and configuration rollback. It covers:

1. what the Controller logs and what is safe;
2. correlating `request_id`/`query_id` with ClickHouse read-only;
3. budget and config-key reference;
4. the mandatory rollback procedure to v0.16.2;
5. migration/startup behavior;
6. read-only health verification.

**Safety rules**

- Every SQL statement below is **read-only** and bounded; use
  `clickhouse-client --database pingmesh --user pingmesh --ask-password` or
  a bounded HTTP query with `readonly=1` and a short `max_execution_time`.
  Never put the password on the command line or in shell history.
- **No production `KILL QUERY` or cancellation test is authorized** by this
  runbook without a separately approved exact scope. The Controller's
  cleanup worker only KILLs its own generated read query IDs; operators must
  not kill production queries from this document.
- Never print secrets: do not print the ClickHouse password, webhook URLs or
  raw `controller.toml`. Use narrow column lists and never dump
  `system.query_log.query` in bulk if a statement may contain sensitive
  values.
- The UI never exposes a ClickHouse `query_id`; safe error bodies show only
  a generated `request_id`, a bounded message and an allowlisted retry link.
  Treat `request_id`/`query_id` correlation as an operator-only log/DB
  activity.

## 1. Always-on structured logs

The Controller writes one JSON object per lifecycle event to stderr,
regardless of `server_timing`. Only allowlisted fields are emitted.

| Event | Meaning | Safe fields |
|---|---|---|
| `http_request` | One completed/failed HTTP request | `request_id`, `origin`, `method`, `route`, `params`, `status`, `bytes`, `total_ms`, `slow` |
| `slow_request` | Request above `http.slow_request_ms` | same as `http_request` plus `threshold_ms` |
| `client_disconnected` | Client closed before a response was written | `request_id`, `origin`, `route`, `params`, `elapsed_ms` |
| `cancel_outcome` | Request deadline/cancel or sibling cancellation | `request_id`, `origin`, `route`/`stage`, `params`, `elapsed_ms`/`siblings_cancelled`, `reason`, `grace_ms` |
| `query_slow` | Query above `clickhouse.slow_query_ms` | `request_id`, `origin`, `route`, `operation`, static `stage`, `params`, `kind`, `query_id`, `outcome`, `elapsed_ms`, `budget_ms`, `http_status`, `ch_code` |
| `query_timeout` | Query timed out/cancelled by server deadline or client | same fields |
| `query_cancel` | Query cancelled/closed, including every victim logged on a dropped future/client disconnect | same fields (victim `query_id`, `outcome` `dropped`) |
| `query_error` | Transport/protocol/HTTP error | same fields |
| `kill_outcome` | Bounded exact-ID KILL result, one event per victim target | `request_id`, `origin`, `route`, `operation`, `params`, `stage`, `query_id` (target id), `batch_query_id`, `count`, `outcome`, `elapsed_ms`, `http_status`, `ch_code` |
| `triage_profile` | Controller-side 24h Triage stage attribution | `request_id`, `origin`, `route`, `params`, `total_ms`, `pre_chunk_ms`, `chunk_ms`, `post_chunk_ms`, fixed `stages` (`chunks.hourly_count_select`, `chunks.minutes_select`, `chunks.span_select`, `chunks.transfer_decode`, `chunks.judge_cpu`, `chunks.slot_idle`) |
| `request_error` | Handler error classified into a safe response | `request_id`, `origin`, `route`, `params`, `kind`, `status`, `ch_code` |
| `banner_skipped` | Webhook banner skipped because its sub-budget expired | `request_id`, `route`, `elapsed_ms` |

`params` may contain only `family`, `protocol`, `range`, `window`, `at` and
`read` (length-bounded, control characters removed). Logs never include SQL,
raw response bodies, request headers, credentials, webhook URLs, raw
`path_and_query`, rows or secrets. `origin` is logged as one of `http_get`,
`http_post`, `collector`, `alert`, `transition`, `warm`, `cli`, `test`.

## 2. Correlating logs with ClickHouse (read-only)

Take `request_id`/`query_id` from a Controller log line or from the safe
`request_id` shown in an error response, then query ClickHouse read-only with
narrow columns. Do not select whole query text; the query below selects a
zero-length substring as a placeholder so the query text is never printed.

```sql
SELECT
    query_id,
    type,
    event_time,
    query_duration_ms,
    read_rows,
    read_bytes,
    result_bytes,
    memory_usage,
    exception_code,
    substring(query, 1, 0) AS query_hidden
FROM system.query_log
WHERE query_id = {query_id:String}
ORDER BY event_time_millis
LIMIT 20
SETTINGS max_execution_time = 15, output_format_json_quote_64bit_integers = 0;
```

To confirm the exact ID is still in flight (for example after a timeout or
disconnect) observe only:

```sql
SELECT
    query_id,
    user,
    elapsed,
    read_rows,
    memory_usage,
    substring(query, 1, 0) AS query_hidden
FROM system.processes
WHERE query_id = {query_id:String}
ORDER BY elapsed DESC
LIMIT 10
SETTINGS max_execution_time = 15;
```

To see recent Controller-generated cleanup queries only (read-only, bounded):

```sql
SELECT
    query_id,
    type,
    event_time,
    query_duration_ms,
    exception_code,
    substring(query, 1, 0) AS query_hidden
FROM system.query_log
WHERE query_id LIKE 'pm-%'
  AND event_time >= now() - INTERVAL 1 HOUR
ORDER BY event_time DESC
LIMIT 100
SETTINGS max_execution_time = 15, output_format_json_quote_64bit_integers = 0;
```

Interpretation:

- generated query IDs have a strict internal charset (`pm-<request_id>-<seq>`
  for request work, `pm-bg-<id>` for background work, and a fixed ID for a
  schema-migration copy); they are never shown in the UI;
- a read that timed out should have a final `system.query_log` row with
  code `159` (server deadline) or `394` (cancelled) and should leave
  `system.processes` within the bounded grace/cleanup period;
- KILL outcomes log `785` (already gone), `394` (cancelled), `403` (denied)
  and `202` (KILL itself rejected under concurrency); a `202` KILL still
  leaves the server deadline as the backstop. On code `785` the worker
  rechecks the same exact IDs once after a short bounded delay inside
  `cancel_timeout_ms` (a read that had not yet registered can start right
  after the first KILL), so the operator may see two KILL batches with the
  same target IDs and the final `kill_outcome` per target;
- writes, DDL and migration copies are never KILLed by the Controller.

## 3. Configuration and budgets

All 12 keys are optional (`serde(default)`), validated positive, and under
the existing tables. Release runs use defaults only unless the owner
explicitly tunes them.

| Table | Key | Default | Purpose |
|---|---|---:|---|
| `[triage]` | `day_timeout_ms` | `25000` | Hard GET deadline for narrowed 24h `/triage` and `/api/episodes` |
| `[triage]` | `every_pair_timeout_ms` | `60000` | Separate `?read=every-pair` oracle budget |
| `[http]` | `read_timeout_ms` | `30000` | Other interactive GET read deadline/budget |
| `[http]` | `slow_request_ms` | `5000` | Structured slow-request threshold |
| `[http]` | `cancel_grace_ms` | `250` | Grace for a cancelled GET to publish Timeout and return safe 504 |
| `[clickhouse]` | `connect_timeout_ms` | `2000` | Connect timeout inside the remaining budget |
| `[clickhouse]` | `read_timeout_ms` | `120000` | Background/collector/alert/transition/warm and reads inside POST handlers |
| `[clickhouse]` | `write_timeout_ms` | `120000` | Ordinary writes/INSERT |
| `[clickhouse]` | `ddl_timeout_ms` | `300000` | ALTER/schema DDL |
| `[clickhouse]` | `migration_timeout_ms` | `21600000` | Whole-table partition-copy migration server backstop (6 h, finite) |
| `[clickhouse]` | `slow_query_ms` | `1000` | Structured slow-query threshold |
| `[clickhouse]` | `cancel_timeout_ms` | `2000` | Exact-ID KILL cleanup worker budget |

The default `[triage] day_timeout_ms` is deliberately above the <=10 s
release target (aim <=8 s); do not tighten it without owner-approved
production evidence. Mutating POST routes (`/silence`, `/silence/lift`,
`/silence/clear`, `/alerts/threshold`, `/trace`) are exempt from the GET
handler deadline; they keep per-statement deadlines and safe errors.

## 4. Mandatory rollback to v0.16.2

Issue #69 introduces no schema/data migration of its own; rollback is the
old binary plus config rollback. Because all config structs use
`#[serde(deny_unknown_fields)]`, **v0.16.2 refuses to start if any new key
remains** in `controller.toml`.

Follow these steps in order:

1. **Stop the new Controller.**
2. **Remove all 12 new keys** from `/etc/pingmesh/controller.toml` (do not
   print the file; it holds credentials and webhook URLs):
   - `[triage]`: `day_timeout_ms`, `every_pair_timeout_ms`
   - `[http]`: `read_timeout_ms`, `slow_request_ms`, `cancel_grace_ms`
   - `[clickhouse]`: `connect_timeout_ms`, `read_timeout_ms`,
     `write_timeout_ms`, `ddl_timeout_ms`, `migration_timeout_ms`,
     `slow_query_ms`, `cancel_timeout_ms`

   The generated reference (`deploy/pingmesh-vultr`) keeps these keys
   commented, so a rollout that changed nothing needs no key edits.
3. **Restore the v0.16.2 binary.**
4. **Start v0.16.2** and verify startup, Triage HTML/JSON, collector pulls
   and Alert delivery (section 6). Do not start the old binary with any of
   the 12 keys still present; it will fail config parsing.
5. **Roll back if:** production cold p95 stays >10 s, the 504 rate rises,
   alert/collector budgets regress, KILL cleanup load/cleanup regresses, or
   migration startup fails. Report the evidence to the owner.

After rollback, keep an eye on read-only `system.processes`/
`system.query_log` for any lingering read instead of killing it (v0.16.2
sends no KILL); its server-side query either finishes or is bounded by the
operator's ClickHouse settings.

## 5. Migration and startup behavior

- Schema-migration partition copies use a fixed deterministic
  per-table/schema-version `query_id` and `migration_timeout_ms` (6 h
  finite), distinct from write/DDL budgets.
- On retry/startup, the migration checks `system.processes` read-only for
  that exact ID. If the copy is still running it waits boundedly within
  `migration_timeout_ms` **without** dropping staging underneath it; if the
  budget expires, startup fails safely rather than corrupting or duplicating
  the copy.
- Migrations are never KILLed. A client disconnect does not cancel the
  server copy; the 6 h server deadline is the backstop.
- Do not run a manual `clickhouse-client` migration/copy concurrently with
  an active Controller copy, and never drop `__pingmesh_partitioned`
  staging while a copy is active.

## 6. Read-only health verification

Bound every check (`max_execution_time` on SQL, HTTP timeouts on curl).

```sh
# Controller process/health and UI error shape (bounded; no secrets)
curl -fsS --max-time 10 "http://<controller>:8080/api/episodes?family=ipv4&protocol=tcp&range=24h" >/dev/null
curl -fsS --max-time 10 "http://<controller>:8080/probes" >/dev/null

# Recent failed/timeout/cancel ClickHouse queries for Controller-generated ids
clickhouse-client --database pingmesh --user pingmesh --ask-password -q "
SELECT type, exception_code, count() AS n
FROM system.query_log
WHERE event_time >= now() - INTERVAL 1 HOUR
  AND query_id LIKE 'pm-%'
GROUP BY type, exception_code
ORDER BY n DESC
SETTINGS max_execution_time = 15"
```

Expected after a healthy rollout: bounded 200 responses on normal views,
safe 503/504 only under genuine overload/deadline pressure, no growing set
of `pm-*` queries in `system.processes`, and structured logs containing safe
fields only. If a safe error body is returned, note its `request_id` and
correlate with the logs and ClickHouse read-only as in section 2.

## Related documents

- [ADR-0021](../adr/0021-query-deadlines-cancellation-and-safe-errors.md)
- [docs/performance/page-latency.md](../performance/page-latency.md)
