# Read-only alert-history audit

Repeatable low-impact audit of webhook alert history and the effective
`[alerts] min_firing_alerts_per_metro` threshold, used for issue #57. Run it
on the Primary (the Controller with `primary = true`) against ClickHouse.

## Safety rules

- **Read-only and bounded.** Query ClickHouse HTTP with
  `readonly=1`, `max_execution_time=15`, `max_threads=1`,
  `max_memory_usage=500000000` and `max_result_rows=20000` (or 200000 for a
  24–72 hour history export). Fix the end timestamp `T` once so every query
  covers the same window.
- **Never print secrets.** Do not select or print `url`, `auth_header`,
  `heartbeat_url` or the ClickHouse password from `controller.toml`. Webhook
  URLs are not in `alert_deliveries`. Take only the first headline line when
  inspecting Slack bodies, because full bodies can contain mtr hops.
- **Do not use** `test-alert`, the threshold form, Silence controls or
  “Trace now”. They send or change state. This audit only reads ClickHouse and
  a few bounded `GET /api/alerts`, `/api/problems` and `/api/probes` requests.

## Effective threshold and configuration

Read only safe fields, for example with a remote Python snippet reading
`/etc/pingmesh/controller.toml` and printing webhook names, format,
`min_severity`, `kinds`, `repeat_every`, whether `base_url` is set (never the
URL), and the config threshold. Then:

```sql
SELECT min_firing_alerts_per_metro, toUnixTimestamp(updated_at) AS saved_at
FROM alert_settings FINAL WHERE id = 1
FORMAT JSONEachRow
SETTINGS output_format_json_quote_64bit_integers = 0
```

The saved value wins over the `[alerts]` config default. Verify it against
`GET /api/alerts` (`min_firing_alerts_per_metro`).

## Delivery audit query

With `T` fixed (Unix seconds):

```sql
SELECT seq, alert_id, status, state, created_at,
       toUnixTimestamp(updated_at) AS state_changed_at, attempts, last_error,
       splitByChar('\n', JSONExtractString(body,'text'))[1] AS headline,
       length(body) AS body_chars,
       countSubstrings(body,'mtr --report') AS mtr_blocks,
       position(body,'(still)') > 0 AS is_repeat,
       position(body,'superseded') > 0 AS is_superseded
FROM alert_deliveries FINAL
WHERE created_at < {T}
  AND (created_at >= {T} - 14400
       OR (state = 'delivered' AND toUnixTimestamp(updated_at) >= {T} - 14400))
ORDER BY seq
SETTINGS output_format_json_quote_64bit_integers = 0
```

For `json` webhooks extract `title` instead of Slack's `text` headline. For
gate replay, also export about three days of earlier rows (`created_at >=
T - 259200`) so Alerts opened before the window are counted. An Alert is open
from its firing row's `created_at` until its resolution row's `created_at`;
an episode is one FIRING occurrence (ignore repeats), with disposition
`delivered`, `pending`, `cancelled` or `expired`.

Other read-only checks:

- **Red/yellow membership at a past minute:** at most a few
  `GET /api/problems?family=ipv4&protocol=tcp&at=2026-12-24T18:27` requests.
- **Actual loss duration:** sum `sent - answered` per minute from `windows`
  for the affected Metro; compare it with the alert duration.
- **Current open alerts and queue:** `GET /api/alerts` (never reveals URLs)
  and the summary query above.

## Verifying latency causes and incident onset (read-only)

Use the same bounded, fixed-time reads and safety rules above. Never print
webhook URLs, `auth_header`, `heartbeat_url`, webhook tokens, ClickHouse
credentials or full Slack bodies that may contain mtr hops.

- **Cause at a past minute:** take at most a few
  `GET /api/problems?family=<ipv4|ipv6>&protocol=<tcp|stamp>&at=<UTC minute>`
  requests and read `pairs[].level`, `state`, `loss_pct`, `p50_ms`,
  `baseline_ms` and `cause`. A red Pair can be `latency_drift` with loss in
  the yellow band; red Pairs are classified with red loss/latency limits
  and yellow Pairs with yellow limits (ADR-0020).
- **Loss and host context:** query `windows` for the affected Metro and
  minute range (sent, answered, loss, p50 and baseline) and
  `probe_health` for `steal_pct`, `load1` and `clock_offset_ms` in the same
  range. Note whether paths were answered, `unreachable`, `stale` or
  red-only, and whether Host-suspect or clock flags were present.
- **Incident onset and id from a delivered message:** for `json` webhooks
  extract only safe fields from `body` (`id`, `groupKey`, `status`,
  `started_at`, `resolved_at`, `incident.impaired_paths`,
  `incident.low_loss_paths`, and when present `incident.latency_paths`,
  `incident.loss_paths`, `incident.unreachable_paths`) without printing
  the whole body. For Slack take only the first headline line and, when
  needed, the first `Latency:`/`Duration:` lines. A duration
  (`resolved_at - started_at` or Slack `Duration:`) and `started_at` must
  describe the incident occurrence onset, not an old member Alert start;
  separate occurrences at one Metro must have different ids/groupKeys.
- **Onset rule check:** for the opening Window `w` and threshold N, count
  each assigned path's trailing continuous red/unreachable Windows ending
  at `w` (cap 60: exactly 60 preserves the previous 60-minute onset;
  longer runs are intentionally capped, unlike the old 24-hour lookback),
  take `d_N` as the N-th largest with a minimum of 1, and check
  `started_at == max(w - (d_N - 1) * 60, last_resolved_at[metro])` when a
  prior resolution exists. Path runs reset across missing/Stale/NoData
  Windows, and pooled-only paths contribute 1 (start `w`). Legacy persisted open incidents keep their stored id/start
  until they resolve. If inspecting `alert_progress`, select only the
  fields needed and never print the whole `state`; keep `readonly=1` and
  the query bounds above.
- **Trace timing and path failure:** new Agents run the fixed-TTL
  destination probe first, then the path report, under one shared 90 s
  deadline; `traces.timing` records trace-start-relative monotonic offsets
  and `measurement_order = "dest_first"` (old rows have `''`). A clean
  automatic trace after a short burst still does not prove there was no
  loss; use Trace now and periodic baselines when investigating it
  (ADR-0020/ADR-0021). A failed path report stores `path_error`, empty hops
  and empty `path_hash`, with the destination result still present and
  `path_changed` false; the row must never be read as "did not reach the
  peer". If the destination probe also fails, no row is stored and the
  direction stays not-traced; such an empty report omits the mtr code block
  in alerts but keeps the verdict. Route changes compare against the last valid non-empty hash, so a
  failed row does not break the sequence. Do not run Trace now in this
  audit.

Do not use `test-alert`, the threshold form, Silence controls or Trace now;
this verification only reads ClickHouse and bounded GETs.

## Findings: 2026-12-24 15:21–19:21 UTC

Audit run at `T = 1798140077` (19:21:17 UTC) against the Primary `ewr`.
Nothing in production was changed.

**Configuration.** Saved threshold **10** since 2026-12-23 18:04:33 UTC
(`alert_settings`), config default 1. One webhook `ops` (Slack) with no
`repeat_every`, no `base_url` (so production messages carry no links), no
webhooks of kind/severity filters beyond defaults, and no active Silences.

**Alerts and messages in the four hours.**

- **99 Alerts fired** (92 distinct ids, 78 distinct subjects; 94 Pair, 5
  sick-Probe; 53 IPv4, 46 IPv6). They covered 55 distinct dual-stack,
  direction-agnostic undirected path subjects.
- Of their firing notifications as of `T`: **31 delivered, 59 cancelled
  unsent, 9 pending**.
- **67 messages delivered** (35 FIRING, 32 RESOLVED; about 56,510 body
  characters). 20 of the 35 delivered FIRING messages carried mtr blocks;
  FIRING bodies averaged 1,474 characters, maximum 3,974. No repeat was
  sent.
- Deliveries arrived in two bursts: **23 FIRINGs at 17:07–17:09** and one
  at 17:17, then **11 FIRINGs at 18:33**, mostly after the faults had ended.
- **Gate verification:** reconstructed open-Alert counts found **no delivered
  firing below N = 10**; the configured threshold and delivery gate agreed
  with each other. The problem was the unit (Alerts instead of paths).
- Yellow alone never fires; yellow Pairs do inflate sick-Probe titles (for
  example `del` IPv4 at 18:27 held 42 red and 6 yellow Pairs).

**Representative cases.**

| Case | Evidence | What the operator received |
|---|---|---|
| `scl`/`jnb` ~17:04–17:05 | Short multi-Pair loss blip, about 3% of TCP Pings over two minutes | 23 FIRINGs at 17:07–17:09 and a RESOLVED each, after recovery; only 7 distinct peers had been affected |
| `del` 18:25–18:27 | 60% loss in the first minute; `GET /api/problems` at 18:27 showed 25 (v4) / 26 (v6) of 32 outbound Pairs bad | Both sick-Probe Alerts were cancelled unsent; 11 Pair fragments arrived at 18:33 after recovery |
| `dfw` 18:26–18:34 | 31 of 32 outbound Pairs bad in both families, nearly all red | **No FIRING at all** because the sick-Probe Alert counted as one Alert |
| `dfw`–`jnb` | Still about 6–7% loss at 19:10 | RESOLVED “superseded by Probe dfw” in both families, but the Probe `dfw` FIRING was never sent; re-fired Alerts pending |

**Root causes established.**

1. N counted Alerts, not Pairs; a sick Probe absorbed dozens of Pairs into
   one Alert and a single lost Probe counted as one.
2. Duplicate address families and both directions counted separately;
   recovering Alerts (`good > 0`) stayed in the count.
3. Crossing N released the whole queued backlog as individual messages.
4. Three red Windows are not three minutes of loss: loss is judged over a
   15-Window sum and stays red for several Windows after a burst.
5. Directional Pair subjects caused identity churn on supersession.
6. Alert ids were reused and resolutions matched on id alone; one orphan was
   found since N = 10 was set.
7. Severity was fixed at firing, so red that became unreachable never
   escalated.

**Expected effect of ADR-0018 (loss-only replay estimate).** A replay of
stored Windows over 15:11–19:11 UTC, ignoring latency drift and the existing
`cdg` IPv6 outage, opened 2 incidents at N = 10 for 4 hours (`del`, `dfw`,
about 4 messages) and 4 incidents over about 25 hours (`sao`, `yto`, `del`,
`dfw`, about 8 messages), versus 67 delivered messages in the audited 4 hours.
The `scl`/`jnb` blip peaked below 10 paths and would send nothing.

## Validation targets after deployment

After an operator-approved deployment, rerun the audit over 4 h and 24 h and
report messages per hour, messages per incident, delay from first red Window
to delivery, and characters per message. Safety check: for every Metro minute
with at least 10 distinct red/unreachable paths, confirm a matching incident
FIRING, a Silence, or attribution to another Metro's incident. Targets: at
most two messages per incident unless it escalates, no orphan RESOLVED, and no
sick Probe with at least N attributed red paths left unsent.
