//! Webhook messages and their delivery (ticket 20; see [`crate::alerts`]).
//!
//! **Formats.** `slack` posts `{"text": "..."}`, which Slack and Mattermost
//! accept (links as `<url|label>`, only with `alerts.base_url`). `json`
//! posts the [`AlertMessage`] itself:
//!
//! ```json
//! { "id": "ipv4/tcp/probe:fra@1766102400", "groupKey": "ipv4/tcp/probe:fra@1766102400", "status": "firing",
//!   "kind": "network", "severity": "unreachable",
//!   "title": "Probe fra is sick: 118 of 118 Pairs are bad",
//!   "probe": "fra", "pair": null, "mesh": "ipv4", "protocol": "tcp",
//!   "started_at": 1766102400, "resolved_at": null, "resolution": null,
//!   "repeat": false, "test": false,
//!   "links": { "triage": "...", "pair": null, "probe": "..." } }
//! ```
//!
//! **Queue.** Each message is a row of `alert_deliveries`, one per webhook
//! that accepts it, and is retried until it is delivered (any 2xx) or 24 h
//! old. Backoff: 30 s, doubling, at most 15 min. Only the oldest
//! undelivered message of an Alert and webhook is tried, so a webhook sees
//! each Alert's messages in order. A message waits while its Alert's Metro
//! has fewer than `alerts.min_firing_alerts_per_metro` firing Alerts
//! (ADR-0016), and stale firing/resolution rows for an Alert that ended
//! before delivery are cancelled. The queue is in ClickHouse, so it
//! survives a restart. A Controller that stops being the Primary cancels
//! its queue (the new Primary re-sends the open Alerts itself).
//!
//! **Status.** `webhook_status` holds, per webhook, whether its last
//! attempt failed and why (`HTTP 500`, `timed out`, `connection failed`).
//! A webhook's URL is never part of that, nor of any log line: webhooks are
//! named.
//!
//! ```sql
//! CREATE TABLE alert_deliveries (
//!     seq UInt64, webhook String, alert_id String, status LowCardinality(String),
//!     body String, created_at Int64, attempts UInt32, next_attempt_at Int64,
//!     state Enum8('pending' = 1, 'delivered' = 2, 'expired' = 3, 'cancelled' = 4),
//!     last_error String, updated_at DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
//! ) ENGINE = ReplacingMergeTree(updated_at) ORDER BY seq;
//! CREATE TABLE webhook_status (
//!     webhook String, failing UInt8, last_error String, since Int64,
//!     updated_at DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
//! ) ENGINE = ReplacingMergeTree(updated_at) ORDER BY webhook;
//! ```

use std::collections::HashSet;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::Controller;
use crate::alerts::{AlertKind, AlertSeverity};
use crate::config::{AlertsConfig, WebhookConfig, WebhookFormat};
use crate::html::format_utc;
use crate::primary::PrimaryRole;
use crate::store::Store;

/// Give up on a message this old.
pub const GIVE_UP_SECS: i64 = 24 * 3600;
const FIRST_BACKOFF_SECS: i64 = 30;
const MAX_BACKOFF_SECS: i64 = 900;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS alert_deliveries (
        seq             UInt64,
        webhook         String,
        alert_id        String,
        status          LowCardinality(String),
        body            String,
        created_at      Int64,
        attempts        UInt32,
        next_attempt_at Int64,
        state           Enum8('pending' = 1, 'delivered' = 2, 'expired' = 3, 'cancelled' = 4),
        last_error      String,
        updated_at      DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
    ) ENGINE = ReplacingMergeTree(updated_at)
    ORDER BY seq",
    "CREATE TABLE IF NOT EXISTS webhook_status (
        webhook    String,
        failing    UInt8,
        last_error String,
        since      Int64,
        updated_at DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
    ) ENGINE = ReplacingMergeTree(updated_at)
    ORDER BY webhook",
];

pub(crate) async fn prepare(store: &Store) -> anyhow::Result<()> {
    for ddl in SCHEMA {
        store.run_ddl(ddl, &[], None, true).await?;
    }
    Ok(())
}

// ------------------------------------------------------------ the message

/// A Pair, as an Alert names it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PairRef {
    pub source: String,
    pub destination: String,
}

/// Where an Alert links to; present only with `alerts.base_url`.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Links {
    pub triage: Option<String>,
    pub pair: Option<String>,
    /// The Pair page's Traces section (ticket 22): the newest traces of
    /// the Pair, on the Primary.
    pub traces: Option<String>,
    pub probe: Option<String>,
    /// The Map page focused on a Metro; present on Metro incident messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub map: Option<String>,
}

/// The compact impact summary of a Metro incident (one notification per
/// Metro when `min_firing_alerts_per_metro > 1`). Bounded: at most three
/// path names, the rest counted in `more_paths`.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct IncidentDetail {
    pub metro: String,
    pub impaired_paths: u32,
    pub total_paths: u32,
    /// `ipv4`, `ipv6` or both, in that order.
    pub families: Vec<String>,
    /// `tcp`, `stamp` or both: the protocols its paths are impaired in.
    #[serde(default)]
    pub protocols: Vec<String>,
    /// How many of `impaired_paths` count for low loss over the path's
    /// protocols, Meshes and directions together while no Pair of theirs is
    /// red on the Matrix (ADR-0019).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub low_loss_paths: u32,
    /// Assigned paths impaired by latency drift, loss or unreachable
    /// (ADR-0020). Additive JSON fields; omitted when zero, including when
    /// any assigned path's cause is unknown (legacy state). Resolved
    /// messages carry zero.
    #[serde(skip_serializing_if = "is_zero")]
    pub latency_paths: u32,
    #[serde(skip_serializing_if = "is_zero")]
    pub loss_paths: u32,
    #[serde(skip_serializing_if = "is_zero")]
    pub unreachable_paths: u32,
    /// Distinct assigned paths with a trace in either direction since the
    /// incident/its paths started. `Some(0)` is sent for a new incident;
    /// legacy saved state is `None` and omits the line safely.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traced_paths: Option<u32>,
    /// Up to three path names, worst first, e.g. `del-jnb`.
    pub worst_paths: Vec<String>,
    /// Impaired paths not listed in `worst_paths`.
    pub more_paths: u32,
    /// What the operator should check first, derived only from known facts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    /// On a resolution: paths at the Metro still red/unreachable, up to three.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub still_impaired: Vec<String>,
    /// Impaired paths not listed in `still_impaired`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub still_more_paths: u32,
}

fn is_zero(v: &u32) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// The newest trace of one direction of an Alert's Pair, attached to the
/// firing message (ticket 23): mtr's own report, as the Agent saw it.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct TraceReport {
    pub source: String,
    pub destination: String,
    pub mesh: String,
    /// `tcp` or `icmp`.
    pub protocol: String,
    pub traced_at: i64,
    /// The path differs from the trace before it.
    pub path_changed: bool,
    /// The hop (TTL) from which loss runs on to the end of the path, if any.
    pub loss_starts_at_hop: Option<u32>,
    /// What the hops say: only loss to the destination counts; a partial,
    /// multi-TTL or ambiguous sample is inconclusive, never an artifact.
    #[serde(default)]
    pub verdict: String,
    /// The `mtr --report` text.
    pub report: String,
}

/// What a webhook is told: the `json` format's body.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct AlertMessage {
    pub id: String,
    /// Stable occurrence identifier used by Grafana IRM's default Grouping
    /// template. FIRING, escalation and RESOLVED share this value; combined
    /// with `status`, IRM can auto-resolve the same alert group.
    #[serde(rename = "groupKey")]
    pub group_key: String,
    /// `firing` or `resolved`.
    pub status: &'static str,
    pub kind: AlertKind,
    pub severity: AlertSeverity,
    pub title: String,
    pub probe: Option<String>,
    pub pair: Option<PairRef>,
    /// `ipv4` or `ipv6`; absent for a lost Probe.
    pub mesh: Option<String>,
    pub protocol: Option<String>,
    pub started_at: i64,
    pub resolved_at: Option<i64>,
    /// `recovered` or `superseded by ...`, when resolved.
    pub resolution: Option<String>,
    /// A firing Alert sent again (`repeat_every`).
    pub repeat: bool,
    /// Sent by `test-alert`.
    pub test: bool,
    pub links: Option<Links>,
    /// Firing messages of a Pair Alert: its newest traces, one per
    /// direction, if the Primary has any from the last
    /// [`crate::traces::ATTACH_MAX_AGE_SECS`]. Left out when there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub traces: Vec<TraceReport>,
    /// Impact summary for a Metro incident; absent for individual Alerts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incident: Option<IncidentDetail>,
    /// The single escalation message when an open incident worsens from red
    /// to unreachable.
    #[serde(default, skip_serializing_if = "is_false")]
    pub escalation: bool,
}

impl AlertMessage {
    /// The body to post for `format`.
    pub fn render(&self, format: WebhookFormat) -> String {
        match format {
            WebhookFormat::Json => serde_json::to_string(self).unwrap_or_default(),
            WebhookFormat::Slack => serde_json::json!({ "text": self.slack_text() }).to_string(),
        }
    }

    fn slack_text(&self) -> String {
        let mut t = String::new();
        if self.test {
            t.push_str("[TEST] ");
        }
        let scope = match (&self.mesh, &self.protocol) {
            (Some(m), Some(p)) => format!(" ({m} {p})"),
            _ => String::new(),
        };
        if self.status == "firing" {
            let suffix = if self.escalation {
                " (escalated)"
            } else if self.repeat {
                " (still)"
            } else {
                ""
            };
            t += &format!(
                ":red_circle: *FIRING{suffix}* {}{}: {} since {}",
                self.severity.label(),
                scope,
                self.title,
                format_utc(self.started_at),
            );
        } else {
            t += &format!(
                ":white_check_mark: *RESOLVED* {}{}: {} ({})",
                self.severity.label(),
                scope,
                self.title,
                self.resolution.as_deref().unwrap_or("recovered"),
            );
        }
        if let Some(inc) = &self.incident {
            if self.status == "firing" {
                if !inc.worst_paths.is_empty() {
                    let more = if inc.more_paths > 0 {
                        format!(" (+{} more)", inc.more_paths)
                    } else {
                        String::new()
                    };
                    t += &format!("\nWorst: {}{more}", inc.worst_paths.join(", "));
                }
                if let Some(traced) = inc.traced_paths {
                    if inc.impaired_paths > 0 {
                        t += &format!(
                            "\nTraced {} of {} paths",
                            traced, inc.impaired_paths
                        );
                    }
                }
                if !inc.protocols.is_empty() {
                    t += &format!("\nSeen in: {}", inc.protocols.join(", ").to_uppercase());
                }
                if inc.latency_paths > 0 {
                    if self.severity == AlertSeverity::Red
                        && inc.latency_paths == inc.impaired_paths
                        && inc.loss_paths == 0
                        && inc.unreachable_paths == 0
                        && inc.low_loss_paths == 0
                    {
                        t += &format!(
                            "\nLatency: all {} paths are impaired by latency drift",
                            inc.impaired_paths
                        );
                    } else {
                        t += &format!(
                            "\nLatency: {} of {} paths are impaired by latency drift",
                            inc.latency_paths, inc.impaired_paths
                        );
                    }
                }
                if inc.low_loss_paths > 0 {
                    t += &format!(
                        "\n{} of these paths may not look red on the Matrix: their loss is over the limit only with both directions, Meshes and protocols added together",
                        inc.low_loss_paths
                    );
                }
                if let Some(check) = &inc.check {
                    t += &format!("\nCheck: {check}");
                }
            } else {
                let secs = self
                    .resolved_at
                    .unwrap_or(self.started_at)
                    .saturating_sub(self.started_at);
                if secs > 0 {
                    t += &format!("\nDuration: {}", format_duration(secs));
                }
                if !inc.still_impaired.is_empty() {
                    let more = if inc.still_more_paths > 0 {
                        format!(" (+{} more)", inc.still_more_paths)
                    } else {
                        String::new()
                    };
                    t += &format!("\nStill impaired: {}{more}", inc.still_impaired.join(", "));
                }
            }
        }
        if let Some(l) = &self.links {
            let mut links = Vec::new();
            if let Some(u) = &l.triage {
                links.push(format!("<{u}|Triage>"));
            }
            if let Some(u) = &l.pair {
                links.push(format!("<{u}|Pair>"));
            }
            if let Some(u) = &l.traces {
                links.push(format!("<{u}|Traces>"));
            }
            if let Some(u) = &l.probe {
                links.push(format!("<{u}|Probe>"));
            }
            if let Some(u) = &l.map {
                links.push(format!("<{u}|Map>"));
            }
            if !links.is_empty() {
                t += &format!("\n{}", links.join(" | "));
            }
        }
        for r in &self.traces {
            let report = cut(&r.report, SLACK_REPORT_CHARS);
            t += &format!(
                "\n*mtr --report* {} -> {} ({} {}, {}{}){}",
                r.source,
                r.destination,
                r.mesh,
                r.protocol,
                format_utc(r.traced_at),
                if r.path_changed { ", PATH CHANGED" } else { "" },
                if r.verdict.is_empty() {
                    String::new()
                } else {
                    format!(" {}", r.verdict)
                },
            );
            if !report.is_empty() {
                t += &format!("\n```{report}```");
            }
        }
        t += &format!("\nid: {}", self.id);
        t
    }
}

/// Slack cuts a message at 40,000 characters and renders a block badly past
/// a few thousand: keep each report under this.
const SLACK_REPORT_CHARS: usize = 2000;

/// A human duration for incident resolution lines: `45s`, `12m`, `2h 5m`.
fn format_duration(secs: i64) -> String {
    let secs = secs.max(0);
    let d = secs / 86_400;
    let h = (secs % 86_400) / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m")
    } else {
        format!("{s}s")
    }
}

/// `text` cut to at most `max` characters on a line boundary, marked.
fn cut(text: &str, max: usize) -> String {
    let text = text.trim_end();
    if text.chars().count() <= max {
        // A report never holds ``` but make sure it cannot end the block.
        return text.replace("```", "'''");
    }
    let mut out = String::new();
    for line in text.lines() {
        if out.chars().count() + line.chars().count() + 1 > max {
            break;
        }
        out += line;
        out.push('\n');
    }
    out.push_str("... (cut)");
    out.replace("```", "'''")
}

// ------------------------------------------------------------ the queue

/// A message to queue for one webhook.
pub(crate) struct NewDelivery {
    pub webhook: String,
    pub alert_id: String,
    pub status: &'static str,
    pub body: String,
}

#[derive(Deserialize, Clone)]
struct Pending {
    seq: u64,
    webhook: String,
    alert_id: String,
    status: String,
    body: String,
    created_at: i64,
    attempts: u32,
    next_attempt_at: i64,
}

async fn next_seq(store: &Store) -> anyhow::Result<u64> {
    #[derive(Deserialize)]
    struct R {
        m: u64,
    }
    let r: Vec<R> = store
        .select("SELECT max(seq) AS m FROM alert_deliveries FINAL SETTINGS output_format_json_quote_64bit_integers = 0",
            &[],
        )
        .await?;
    Ok(r.first().map_or(0, |r| r.m) + 1)
}

pub(crate) async fn enqueue(
    store: &Store,
    items: Vec<NewDelivery>,
    now: i64,
) -> anyhow::Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let mut seq = next_seq(store).await?;
    let mut rows = String::new();
    for d in items {
        rows += &serde_json::json!({
            "seq": seq, "webhook": d.webhook, "alert_id": d.alert_id, "status": d.status,
            "body": d.body, "created_at": now, "attempts": 0, "next_attempt_at": now,
            "state": "pending", "last_error": "",
        })
        .to_string();
        rows.push('\n');
        seq += 1;
    }
    insert_rows(store, rows).await
}

async fn insert_rows(store: &Store, rows: String) -> anyhow::Result<()> {
    store
        .run_write(
            "INSERT INTO alert_deliveries (seq, webhook, alert_id, status, body, created_at, attempts, next_attempt_at, state, last_error) FORMAT JSONEachRow",
            &[],
            Some(rows),
            true,
        )
        .await?;
    Ok(())
}

async fn pending(store: &Store) -> anyhow::Result<Vec<Pending>> {
    store
        .select(
            "SELECT seq, webhook, alert_id, status, body, created_at, attempts, next_attempt_at
             FROM alert_deliveries FINAL WHERE state = 'pending' ORDER BY seq
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[],
        )
        .await
}

/// A firing or resolved row that may precede a pending resolution. Alert
/// ids can be reused by a later occurrence, so a resolution is authorised
/// only by a delivered firing row in the same occurrence (after the previous
/// resolved row for its `(webhook, alert id)`), not by any historical
/// delivered firing.
struct OccurrenceRow {
    seq: u64,
    webhook: String,
    alert_id: String,
    status: String,
    state: String,
}

/// Firing and resolved rows needed to decide the queued resolutions of this
/// pass.
async fn rows_for_pending_resolutions(store: &Store) -> anyhow::Result<Vec<OccurrenceRow>> {
    #[derive(Deserialize)]
    struct R {
        seq: u64,
        webhook: String,
        alert_id: String,
        status: String,
        state: String,
    }
    let rows: Vec<R> = store
        .select(
            "SELECT seq, webhook, alert_id, status, state FROM alert_deliveries FINAL
             WHERE status IN ('firing', 'resolved') AND alert_id IN (
                 SELECT alert_id FROM alert_deliveries FINAL
                 WHERE state = 'pending' AND status = 'resolved'
             )
             ORDER BY seq
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[],
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| OccurrenceRow {
            seq: r.seq,
            webhook: r.webhook,
            alert_id: r.alert_id,
            status: r.status,
            state: r.state,
        })
        .collect())
}

/// Whether any firing row for `(webhook, alert_id)` in this occurrence was
/// delivered before `seq`. The occurrence starts after the previous resolved
/// row for the same key (if any), so a repeat or escalation row that failed
/// or was cancelled does not invalidate the already-delivered firing, while
/// an older occurrence's delivered firing cannot authorise a reused id.
fn resolution_was_authorised(
    rows: &[OccurrenceRow],
    webhook: &str,
    alert_id: &str,
    seq: u64,
) -> bool {
    let previous_resolved = rows
        .iter()
        .filter(|r| {
            r.webhook == webhook && r.alert_id == alert_id && r.status == "resolved" && r.seq < seq
        })
        .map(|r| r.seq)
        .max();
    rows.iter().any(|r| {
        r.webhook == webhook
            && r.alert_id == alert_id
            && r.status == "firing"
            && r.seq < seq
            && previous_resolved.is_none_or(|p| r.seq > p)
            && r.state == "delivered"
    })
}

/// Cancels everything still queued (this Controller is not the Primary).
pub(crate) async fn cancel_pending(store: &Store) -> anyhow::Result<()> {
    let mut rows = String::new();
    for p in pending(store).await? {
        rows += &row_of(&p, "cancelled", p.attempts, p.next_attempt_at, "");
        rows.push('\n');
    }
    if rows.is_empty() {
        return Ok(());
    }
    insert_rows(store, rows).await
}

fn row_of(p: &Pending, state: &str, attempts: u32, next: i64, error: &str) -> String {
    serde_json::json!({
        "seq": p.seq, "webhook": p.webhook, "alert_id": p.alert_id, "status": p.status,
        "body": p.body, "created_at": p.created_at, "attempts": attempts,
        "next_attempt_at": next, "state": state, "last_error": error,
    })
    .to_string()
}

fn backoff(attempts: u32) -> i64 {
    (FIRST_BACKOFF_SECS << attempts.saturating_sub(1).min(10)).min(MAX_BACKOFF_SECS)
}

/// One webhook's health, for the pages and `GET /api/alerts`. No URL.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct WebhookStatus {
    pub name: String,
    pub format: WebhookFormat,
    pub failing: bool,
    /// Why the last attempt failed, while it is failing.
    pub last_error: Option<String>,
    /// Since when it has been failing.
    pub failing_since: Option<i64>,
    /// Messages waiting to be delivered.
    pub queued: u32,
}

async fn set_status(
    store: &Store,
    webhook: &str,
    failing: bool,
    error: &str,
    since: i64,
) -> anyhow::Result<()> {
    let body = serde_json::json!({
        "webhook": webhook, "failing": u8::from(failing), "last_error": error, "since": since,
    })
    .to_string();
    store
        .run_write(
            "INSERT INTO webhook_status (webhook, failing, last_error, since) FORMAT JSONEachRow",
            &[],
            Some(body),
            true,
        )
        .await?;
    Ok(())
}

/// Posts `body` to the webhook. The error text never holds the URL.
pub(crate) async fn post(
    client: &reqwest::Client,
    hook: &WebhookConfig,
    body: String,
) -> Result<u16, String> {
    let mut req = client
        .post(&hook.url)
        .timeout(REQUEST_TIMEOUT)
        .header("Content-Type", "application/json")
        .body(body);
    if let Some((name, value)) = hook.auth_header.as_deref().and_then(|h| h.split_once(':')) {
        req = req.header(name.trim(), value.trim());
    }
    match req.send().await {
        Ok(r) => Ok(r.status().as_u16()),
        Err(e) => Err(describe(&e)),
    }
}

/// What went wrong, without the URL `reqwest` would put in its message.
pub(crate) fn describe(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "timed out".into()
    } else if e.is_connect() {
        "connection failed".into()
    } else if e.is_builder() {
        "bad request".into()
    } else {
        "request failed".into()
    }
}

impl Controller {
    /// Tries every due message, oldest first per Alert and webhook, as
    /// described in the module doc. Part of every round on the Primary.
    pub async fn deliver_alerts(&self, role: &PrimaryRole) -> anyhow::Result<()> {
        let _guard = self.inner.delivery_lock.lock().await;
        self.deliver_alerts_locked(role).await
    }

    /// The delivery pass, with the caller holding `delivery_lock`.
    pub(crate) async fn deliver_alerts_locked(&self, _role: &PrimaryRole) -> anyhow::Result<()> {
        let store = &self.inner.store;
        let alerts = &self.inner.config.alerts;
        // A message's successor may become the head within the round, and
        // releasing a Metro's threshold may expose several queued messages.
        for _ in 0..100 {
            let now = self.inner.clock.now();
            let gate = self.delivery_gate(now).await?;
            let all = pending(store).await?;
            let firing_rows = if all.iter().any(|p| p.status == "resolved") {
                rows_for_pending_resolutions(store).await?
            } else {
                Vec::new()
            };
            if all.is_empty() {
                return Ok(());
            }
            let mut seen = HashSet::new();
            let mut due = Vec::new();
            let mut cancelled = String::new();
            for p in all {
                let head = seen.insert((p.webhook.clone(), p.alert_id.clone()));
                if now - p.created_at >= GIVE_UP_SECS {
                    // A notification held below the threshold (or by a
                    // failing endpoint) for a whole day is stale too.
                    cancelled += &row_of(
                        &p,
                        "expired",
                        p.attempts,
                        p.next_attempt_at,
                        "too old to deliver",
                    );
                    cancelled.push('\n');
                    continue;
                }
                let decision = gate.decision(&p.alert_id, &p.status);
                match decision {
                    crate::alerts::GateDecision::Deliver => {
                        if head && p.next_attempt_at <= now {
                            due.push(p);
                        }
                    }
                    crate::alerts::GateDecision::Hold => {
                        // Held below the threshold or by an active Silence:
                        // stay pending, without blocking another Alert.
                    }
                    crate::alerts::GateDecision::Closed => {
                        if p.status == "resolved"
                            && resolution_was_authorised(
                                &firing_rows,
                                &p.webhook,
                                &p.alert_id,
                                p.seq,
                            )
                        {
                            // A delivered firing notification always gets its
                            // resolution, even if the threshold changed since.
                            if head && p.next_attempt_at <= now {
                                due.push(p);
                            }
                        } else {
                            // The Alert resolved (or changed role) before this
                            // notification was delivered: stale, drop it
                            // rather than sending an old firing later.
                            cancelled += &row_of(
                                &p,
                                "cancelled",
                                p.attempts,
                                p.next_attempt_at,
                                "alert is no longer firing",
                            );
                            cancelled.push('\n');
                        }
                    }
                }
            }
            let mut progressed = !cancelled.is_empty();
            if progressed {
                insert_rows(store, cancelled).await?;
            }
            if due.is_empty() {
                if !progressed {
                    return Ok(());
                }
                continue;
            }
            let mut tasks = tokio::task::JoinSet::new();
            let task_scope = crate::query::QueryScope::current().unwrap_or_else(|| {
                crate::query::QueryScope::background(crate::query::QueryOrigin::Alert, None)
            });
            for p in due {
                let Some(hook) = alerts.webhook(&p.webhook).cloned() else {
                    // Taken out of the config since.
                    insert_rows(
                        store,
                        row_of(&p, "cancelled", p.attempts, p.next_attempt_at, "") + "\n",
                    )
                    .await?;
                    progressed = true;
                    continue;
                };
                let client = self.inner.http.clone();
                let scope = task_scope.clone();
                tasks.spawn(async move {
                    crate::query::in_scope(scope, async move {
                        let r = post(&client, &hook, p.body.clone()).await;
                        (p, r)
                    })
                    .await
                });
            }
            for (p, r) in tasks.join_all().await {
                let now = self.inner.clock.now();
                let outcome = match r {
                    Ok(s) if (200..300).contains(&s) => Ok(()),
                    Ok(s) => Err(format!("HTTP {s}")),
                    Err(e) => Err(e),
                };
                match outcome {
                    Ok(()) => {
                        insert_rows(
                            store,
                            row_of(&p, "delivered", p.attempts + 1, p.next_attempt_at, "") + "\n",
                        )
                        .await?;
                        set_status(store, &p.webhook, false, "", now).await?;
                        progressed = true;
                    }
                    Err(why) => {
                        eprintln!(
                            "pingmesh controller: webhook {}: delivering a message failed: {why}",
                            p.webhook
                        );
                        let attempts = p.attempts + 1;
                        let expired = now - p.created_at >= GIVE_UP_SECS;
                        let row = row_of(
                            &p,
                            if expired { "expired" } else { "pending" },
                            attempts,
                            now + backoff(attempts),
                            &why,
                        );
                        insert_rows(store, row + "\n").await?;
                        let since = self.failing_since(&p.webhook, now).await?;
                        set_status(store, &p.webhook, true, &why, since).await?;
                        progressed |= expired;
                    }
                }
            }
            if !progressed {
                return Ok(());
            }
        }
        Ok(())
    }

    async fn failing_since(&self, webhook: &str, now: i64) -> anyhow::Result<i64> {
        let list = self.webhook_statuses().await?;
        Ok(list
            .iter()
            .find(|w| w.name == webhook && w.failing)
            .and_then(|w| w.failing_since)
            .unwrap_or(now))
    }

    /// Every configured webhook and whether it is failing.
    pub async fn webhook_statuses(&self) -> anyhow::Result<Vec<WebhookStatus>> {
        #[derive(Deserialize)]
        struct S {
            webhook: String,
            failing: u8,
            last_error: String,
            since: i64,
        }
        #[derive(Deserialize)]
        struct Q {
            webhook: String,
            n: u32,
        }
        let store = &self.inner.store;
        let rows: Vec<S> = store
            .select(
                "SELECT webhook, failing, last_error, since FROM webhook_status FINAL
                 SETTINGS output_format_json_quote_64bit_integers = 0",
                &[],
            )
            .await?;
        let queued: Vec<Q> = store
            .select(
                "SELECT webhook, toUInt32(count()) AS n FROM alert_deliveries FINAL
                 WHERE state = 'pending' GROUP BY webhook",
                &[],
            )
            .await?;
        Ok(self
            .inner
            .config
            .alerts
            .webhooks
            .iter()
            .map(|w| {
                let s = rows.iter().find(|s| s.webhook == w.name && s.failing != 0);
                WebhookStatus {
                    name: w.name.clone(),
                    format: w.format,
                    failing: s.is_some(),
                    last_error: s.map(|s| crate::read_error::safe_webhook_error(Some(&s.last_error))),
                    failing_since: s.map(|s| s.since),
                    queued: queued
                        .iter()
                        .find(|q| q.webhook == w.name)
                        .map_or(0, |q| q.n),
                }
            })
            .collect())
    }

    /// Pings `alerts.heartbeat_url`, if set. Never says the URL.
    pub(crate) async fn ping_heartbeat(&self) {
        if let Some(url) = &self.inner.config.alerts.heartbeat_url {
            let r = self
                .inner
                .http
                .get(url)
                .timeout(REQUEST_TIMEOUT)
                .send()
                .await;
            match r {
                Ok(resp) if resp.status().is_success() => {}
                Ok(resp) => eprintln!(
                    "pingmesh controller: heartbeat answered HTTP {}",
                    resp.status().as_u16()
                ),
                Err(e) => eprintln!("pingmesh controller: heartbeat failed: {}", describe(&e)),
            }
        }
    }
}

/// What `test-alert` did for one message.
#[derive(Debug, PartialEq, Eq)]
pub struct TestSent {
    pub status: &'static str,
    /// The HTTP status, or why there was none.
    pub result: Result<u16, String>,
}

/// `test-alert --webhook NAME`: posts a marked test firing message and then
/// a resolved one, directly (not through the queue). Needs no ClickHouse.
pub async fn test_alert(config: &AlertsConfig, name: &str) -> anyhow::Result<Vec<TestSent>> {
    let hook = config.webhook(name).ok_or_else(|| {
        anyhow::anyhow!(
            "no webhook named {name:?} in [[alerts.webhooks]] (have: {})",
            config
                .webhooks
                .iter()
                .map(|w| w.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    })?;
    let client = reqwest::Client::new();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let base = |status: &'static str| AlertMessage {
        id: format!("test-{now}"),
        group_key: format!("test-{now}"),
        status,
        kind: AlertKind::Network,
        severity: AlertSeverity::Red,
        title: "Pingmesh test alert: nothing is wrong".into(),
        probe: None,
        pair: None,
        mesh: None,
        protocol: None,
        started_at: now,
        resolved_at: (status == "resolved").then_some(now),
        resolution: (status == "resolved").then(|| "test".to_string()),
        repeat: false,
        test: true,
        links: config.base_url.as_ref().map(|b| Links {
            triage: Some(format!("{}/triage", b.trim_end_matches('/'))),
            pair: None,
            traces: None,
            probe: None,
            map: None,
        }),
        traces: Vec::new(),
        incident: None,
        escalation: false,
    };
    let mut sent = Vec::new();
    for status in ["firing", "resolved"] {
        let body = base(status).render(hook.format);
        sent.push(TestSent {
            status,
            result: post(&client, hook, body).await,
        });
    }
    Ok(sent)
}

#[cfg(test)]
mod report_tests {
    use super::{
        AlertKind, AlertMessage, AlertSeverity, IncidentDetail, OccurrenceRow, TraceReport,
        WebhookFormat, cut, resolution_was_authorised,
    };

    #[test]
    fn a_short_report_is_kept_and_cannot_close_the_code_block() {
        assert_eq!(cut("HOST: a\n  1.|-- x\n", 100), "HOST: a\n  1.|-- x");
        assert!(!cut("a ``` b", 100).contains("```"));
    }

    #[test]
    fn an_empty_trace_report_omits_the_code_block_but_keeps_the_verdict() {
        let mut m = message(
            "firing",
            AlertSeverity::Red,
            incident_detail(1, 0, 1, 0, 0),
        );
        m.incident = None;
        m.traces = vec![TraceReport {
            source: "ams".into(),
            destination: "fra".into(),
            mesh: "ipv4".into(),
            protocol: "icmp".into(),
            traced_at: 100,
            path_changed: false,
            loss_starts_at_hop: None,
            verdict: "Path report failed: synthetic; destination result: No loss to the destination: 10 of 10 probes answered within 900 ms.".into(),
            report: String::new(),
        }];
        let text = slack_text(&m);
        assert!(text.contains("*mtr --report* ams -> fra"), "{text}");
        assert!(
            text.contains("Path report failed: synthetic; destination result: No loss"),
            "{text}"
        );
        assert!(!text.contains("```"), "no empty code block: {text}");
        let json = serde_json::to_value(&m).unwrap();
        assert_eq!(json["traces"][0]["verdict"], m.traces[0].verdict);
        assert_eq!(json["traces"][0]["report"], "");

        m.traces[0].report = "HOST: a\n  1.|-- x\n".into();
        let text = slack_text(&m);
        assert!(text.contains("```HOST: a\n  1.|-- x```"), "{text}");
    }

    fn row(seq: u64, status: &str, state: &str, webhook: &str, alert_id: &str) -> OccurrenceRow {
        OccurrenceRow {
            seq,
            webhook: webhook.into(),
            alert_id: alert_id.into(),
            status: status.into(),
            state: state.into(),
        }
    }

    #[test]
    fn a_resolution_matches_a_firing_row_in_its_own_occurrence() {
        let id = "pair:ams>fra@100";
        let rows = vec![
            row(1, "firing", "delivered", "ops", id),
            row(2, "resolved", "delivered", "ops", id),
            // Reused id: this occurrence's firing was cancelled, so an old
            // delivered firing before the previous resolved row cannot
            // authorise its resolution.
            row(3, "firing", "cancelled", "ops", id),
            row(4, "resolved", "pending", "ops", id),
        ];
        assert!(!resolution_was_authorised(&rows, "ops", id, 4));
        assert!(resolution_was_authorised(&rows, "ops", id, 2));

        // A repeat or escalation firing row that failed or is still pending
        // does not hide the delivered firing of the same occurrence.
        let rows = vec![
            row(5, "firing", "delivered", "ops", id),
            row(6, "firing", "cancelled", "ops", id),
            row(7, "firing", "pending", "ops", id),
            row(8, "resolved", "pending", "ops", id),
        ];
        assert!(resolution_was_authorised(&rows, "ops", id, 8));
        assert!(!resolution_was_authorised(&rows, "crit", id, 8));
    }

    #[test]
    fn a_long_report_is_cut_on_a_line_and_marked() {
        let line = "  1.|-- 10.0.0.1   0.0%   10   0.5\n";
        let long = line.repeat(100);
        let out = cut(&long, 200);
        assert!(out.chars().count() <= 200 + "... (cut)".len());
        assert!(out.ends_with("... (cut)"));
        assert!(
            out.lines().rev().nth(1).unwrap().starts_with("  1.|--"),
            "whole lines only: {out}"
        );
    }

    fn incident_detail(
        impaired_paths: u32,
        latency_paths: u32,
        loss_paths: u32,
        unreachable_paths: u32,
        low_loss_paths: u32,
    ) -> IncidentDetail {
        IncidentDetail {
            metro: "del".into(),
            impaired_paths,
            total_paths: 11,
            families: vec!["ipv4".into()],
            protocols: vec!["tcp".into()],
            low_loss_paths,
            latency_paths,
            loss_paths,
            unreachable_paths,
            traced_paths: None,
            worst_paths: vec!["del-p01".into()],
            more_paths: 0,
            check: None,
            still_impaired: Vec::new(),
            still_more_paths: 0,
        }
    }

    fn message(
        status: &'static str,
        severity: AlertSeverity,
        detail: IncidentDetail,
    ) -> AlertMessage {
        AlertMessage {
            id: "metro:del@100".into(),
            group_key: "metro:del@100".into(),
            status,
            kind: AlertKind::Network,
            severity,
            title: "del: 10 of 11 paths impaired (IPv4)".into(),
            probe: Some("del".into()),
            pair: None,
            mesh: None,
            protocol: None,
            started_at: 100,
            resolved_at: (status == "resolved").then_some(220),
            resolution: (status == "resolved").then(|| "recovered".to_string()),
            repeat: false,
            test: false,
            links: None,
            traces: Vec::new(),
            incident: Some(detail),
            escalation: false,
        }
    }

    fn slack_text(m: &AlertMessage) -> String {
        let body = m.render(WebhookFormat::Slack);
        serde_json::from_str::<serde_json::Value>(&body).unwrap()["text"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn all_latency_incident_prints_the_exact_all_latency_line_and_omits_zero_keys() {
        let m = message(
            "firing",
            AlertSeverity::Red,
            incident_detail(10, 10, 0, 0, 0),
        );
        let text = slack_text(&m);
        assert!(
            text.contains("Latency: all 10 paths are impaired by latency drift"),
            "{text}"
        );
        assert!(!text.contains("may not look red on the Matrix"), "{text}");
        let json = serde_json::to_value(&m).unwrap();
        let inc = &json["incident"];
        assert_eq!(inc["latency_paths"], 10);
        assert!(inc.get("loss_paths").is_none(), "{json:#}");
        assert!(inc.get("unreachable_paths").is_none(), "{json:#}");
        assert!(inc.get("low_loss_paths").is_none(), "{json:#}");
    }

    #[test]
    fn mixed_latency_and_loss_uses_partial_wording_and_keeps_low_loss_note() {
        let m = message(
            "firing",
            AlertSeverity::Red,
            incident_detail(10, 4, 5, 0, 2),
        );
        let text = slack_text(&m);
        assert!(
            text.contains("Latency: 4 of 10 paths are impaired by latency drift"),
            "{text}"
        );
        assert!(!text.contains("Latency: all"), "{text}");
        assert!(
            text.contains("2 of these paths may not look red on the Matrix"),
            "{text}"
        );
        let json = serde_json::to_value(&m).unwrap();
        assert_eq!(json["incident"]["latency_paths"], 4);
        assert_eq!(json["incident"]["loss_paths"], 5);
        assert_eq!(json["incident"]["low_loss_paths"], 2);
    }

    #[test]
    fn latency_with_unreachable_or_unreachable_severity_never_says_all() {
        let m = message(
            "firing",
            AlertSeverity::Red,
            incident_detail(10, 6, 0, 4, 0),
        );
        let text = slack_text(&m);
        assert!(
            text.contains("Latency: 6 of 10 paths are impaired by latency drift"),
            "{text}"
        );
        assert!(!text.contains("Latency: all"), "{text}");
        assert_eq!(
            serde_json::to_value(&m).unwrap()["incident"]["unreachable_paths"],
            4
        );

        // Even all-latency counts cannot use "all" when the message's
        // severity is Unreachable (an escalation).
        let m = message(
            "firing",
            AlertSeverity::Unreachable,
            incident_detail(10, 10, 0, 0, 0),
        );
        let text = slack_text(&m);
        assert!(
            text.contains("Latency: 10 of 10 paths are impaired by latency drift"),
            "{text}"
        );
        assert!(!text.contains("Latency: all"), "{text}");
    }

    #[test]
    fn traced_line_uses_impaired_denominator_shows_zero_for_new_and_omits_legacy_none() {
        let mut m = message(
            "firing",
            AlertSeverity::Red,
            incident_detail(2, 2, 0, 0, 0),
        );
        {
            let inc = m.incident.as_mut().unwrap();
            inc.total_paths = 7;
            inc.traced_paths = Some(2);
        }
        let text = slack_text(&m);
        assert!(text.contains("Traced 2 of 2 paths"), "{text}");
        assert!(!text.contains("Traced 2 of 7"), "{text}");
        let json = serde_json::to_value(&m).unwrap();
        assert_eq!(json["incident"]["traced_paths"], 2, "{json:#}");
        assert_eq!(json["incident"]["total_paths"], 7, "{json:#}");

        m.incident.as_mut().unwrap().traced_paths = Some(0);
        let text = slack_text(&m);
        assert!(text.contains("Traced 0 of 2 paths"), "{text}");
        let json = serde_json::to_value(&m).unwrap();
        assert_eq!(json["incident"]["traced_paths"], 0, "{json:#}");

        // Legacy saved state carries None: omit safely, no false zero line.
        m.incident.as_mut().unwrap().traced_paths = None;
        let text = slack_text(&m);
        assert!(!text.contains("Traced "), "{text}");
        let json = serde_json::to_value(&m).unwrap();
        assert!(json["incident"].get("traced_paths").is_none(), "{json:#}");
    }

    #[test]
    fn zero_or_unknown_cause_counts_and_resolved_messages_print_no_latency_line() {
        // Unknown causes -> all counts zero -> no Latency line and no keys.
        let m = message(
            "firing",
            AlertSeverity::Red,
            incident_detail(10, 0, 0, 0, 0),
        );
        let text = slack_text(&m);
        assert!(!text.contains("Latency:"), "{text}");
        let json = serde_json::to_value(&m).unwrap();
        let inc = &json["incident"];
        assert!(inc.get("latency_paths").is_none(), "{json:#}");
        assert!(inc.get("loss_paths").is_none(), "{json:#}");
        assert!(inc.get("unreachable_paths").is_none(), "{json:#}");

        // A resolved message never prints a Latency line even if the struct
        // carries counts (delivery passes zero for resolved).
        let m = message(
            "resolved",
            AlertSeverity::Red,
            incident_detail(10, 10, 0, 0, 0),
        );
        let text = slack_text(&m);
        assert!(!text.contains("Latency:"), "{text}");

        // Loss-only incident: no Latency line, and no latency_paths key.
        let m = message(
            "firing",
            AlertSeverity::Red,
            incident_detail(10, 0, 10, 0, 1),
        );
        let text = slack_text(&m);
        assert!(!text.contains("Latency:"), "{text}");
        let json = serde_json::to_value(&m).unwrap();
        assert!(json["incident"].get("latency_paths").is_none(), "{json:#}");
        assert_eq!(json["incident"]["loss_paths"], 10);
    }
}
