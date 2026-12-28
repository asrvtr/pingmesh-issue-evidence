# 20: Alert webhooks (Slack, Mattermost, Grafana)

**What to build:** The Primary sends Alerts to configured webhooks when a Problem, or a lost Probe, lasts long enough, and again when it ends.
- **Unit:** one Alert per Problem as Triage groups them. A Problem that changes shape resolves its Alert as "superseded" and fires the new one at once. Ids are deterministic (subject plus start Window).
- **Kinds:** network Alerts (Unreachable, red Degraded; fire after 3 bad Windows, resolve after 5 good) and "Probe lost" Alerts (Stale; fire after 3 Windows, resolve on the first fresh export). Mass loss collapses into one Alert.
- **Webhooks:** `[[alerts.webhooks]]` with `url`, `format = "slack" | "json"`, minimum severity, kinds, optional `repeat_every` and auth header. Queued in ClickHouse and retried for up to 24 h.
- **Operations:** automatic and manual Silences, an optional `alerts.base_url` for links, an optional heartbeat URL, and `test-alert`.

See the spec section "Alerts" and the glossary terms Alert and Silence.

**Blocked by:** None (tickets 10, 14, 15, 16 and 19 are done).

**Status:** resolved

- [x] A Pair that is Unreachable or red for 3 Windows in a row fires one Alert to every webhook whose filters accept it; 5 good Windows resolve it with the same id. Yellow Degraded never alerts, and a 2-Window blip doesn't.
- [x] A sick Probe gives one Alert, not one per Pair. A lone bad Pair that grows into a sick Probe resolves as "superseded by Probe X" and the Probe Alert fires at once; shrinking does the reverse.
- [x] A Probe that is Stale for 3 Windows fires a "Probe lost" Alert that resolves on its first fresh export. When more than half the Probes are lost, or a network outage is widespread, one Alert is sent instead of one per Probe.
- [x] `format = "slack"` posts a body Slack and Mattermost accept (text, with links when `alerts.base_url` is set). `format = "json"` posts a structured body with the alert id, status (firing or resolved), kind, severity, Probe or Pair, Mesh, protocol, start time and links.
- [x] Each webhook gets only the severities and kinds it asks for; `repeat_every`, when set, re-sends a firing Alert until it resolves.
- [x] A webhook that is down or returns errors is retried with backoff for up to 24 h, in order per Alert and across a Controller restart. It is shown as failing on every page and on the Probe list. Its URL never appears in the UI, the API or logs.
- [x] A Probe being rebuilt or upgraded by the Primary is silenced until healthy; a noticed or recorded Rebuild silences it until healthy, at most 1 hour. `silence --metro X --for 2h --reason ...` silences by hand and is shown in the UI. Silenced Probes still show their state.
- [x] Only the Primary sends. Moving the Primary role to the other Controller re-sends open Alerts under the same ids. The optional heartbeat URL is pinged every Window.
- [x] `pingmesh controller test-alert --webhook NAME` sends a marked test firing and resolved message and reports the HTTP status.

## Answer

Built the Alerts evaluator, webhook queue, Silences, CLI commands and UI surfaces. Code: `crates/controller/src/alerts.rs` (evaluator, state, `GET /api/alerts`), `webhook.rs` (formats, ClickHouse queue, delivery, `test_alert`, heartbeat), `silence.rs`, `alerts_page.rs` (banner layer), `[alerts]` in `config.rs`. Tests (Seam 2, real HTTP receiver in `tests/support/alerts.rs`): `tests/alerts.rs`, `tests/alert_silences.rs`, `tests/alert_cli.rs`.

How it works, for later tickets:
- After each round the Primary judges every new Window in order (`alert_progress`: last Window plus open Alerts, like `transition_progress`), from `problems_at` per Mesh and protocol in `alerts.protocols` (default `["tcp"]`, a choice of this ticket: TCP, ICMP and Payload would otherwise triple every Alert). Run length comes from the Problem's Triage timeline, so ids (`<mesh>/<protocol>/<problem id>@<start Window>`, `lost:<probe>@...`) are re-derivable by a new Primary, and a grown or shrunk Problem fires at once. An Alert that already fired keeps its id through a short good spell. Starts are traced up to 24 h back.
- Severities are `red` and `unreachable`; Probe lost Alerts rank as `red`. Severity is fixed when the Alert fires. Webhook `kinds` are `network` and `probe_lost`.
- Collapsing: more than half the Probes lost gives `lost:fleet`; more than half the Probes sick in a Mesh gives `<mesh>/<protocol>/widespread`. The replaced Alerts that were open resolve as superseded.
- Queue: `alert_deliveries` and `webhook_status` tables. Backoff 30 s doubling to 15 min, give up after 24 h, oldest message first per Alert and webhook. A Controller that is not the Primary cancels its queue at startup. Delivery errors are `HTTP <status>`, `timed out`, `connection failed`; never the URL (`WebhookConfig`'s `Debug` redacts it too).
- UI: a banner under the header of every HTML page while a webhook is failing (a layer in `lib.rs::router`); the Probe list has an Alerts column, webhook health and the Silences; `GET /api/probes` carries `webhooks`, `silences` and per-Probe `silenced_until`; `GET /api/alerts` has open Alerts, webhooks, Silences.
- Silences: `silences` table for manual and Primary operations (`rebuild_probe`, `upgrade_agents` call `begin_op`/`finish_op`; a failed operation ends its Silence at once; cap 1 h). Noticed and recorded Rebuilds are derived from `probe_rebuilds` (at most 1 h). "Until healthy" = the first Window starting after the operation in which no Alert candidate involves the Probe. A Silence holds back the firing of Alerts about the Probe (or either end of a Pair); it does not hide state anywhere.
- CLI: `pingmesh controller silence --config F --metro X --for 2h --reason T` (Primary only) and `test-alert --config F --webhook NAME` (any Controller; needs no ClickHouse; exits non-zero if either message is not 2xx).

Not covered by a test: the 24 h give-up of a queued message (the code path is `expired` in `webhook::deliver_alerts`); the Silence that `rebuild_probe` itself starts (same helpers as the upgrade, which is tested) and a `record_rebuild` (same derived path as the noticed Rebuild, which is tested). A shell-visible webhook secret in the TOML is by design (decision: URL in the file).
