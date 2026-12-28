//! Alerts (Primary only, ticket 20): the evaluator.
//!
//! After each collection round the Primary judges every Window that became
//! current since its last round, in order (the same pattern as
//! [`crate::transitions`]; `alert_progress` holds the last Window judged
//! and the open Alerts, so a restarted Primary carries on without
//! re-sending). For each Window it asks what the Triage view would list
//! ([`Controller::problems_at`]) and turns that into Alerts:
//!
//! - **Unit.** One Alert per Problem: `ipv4/tcp/probe:fra`,
//!   `ipv4/tcp/pair:ams>fra`, `ipv4/tcp/host_suspect:fra`, plus `lost:fra`
//!   for a Stale Probe. Only the protocols in `alerts.protocols` (TCP and
//!   STAMP by default) alert, in both Meshes. The same Pairs in both
//!   protocols are one message, not two (ADR-0019).
//! - **Network Alerts** are for Problems whose worst Pair is Unreachable or
//!   red; yellow never alerts. A Problem fires after
//!   `alerts.fire_after_windows` (3) Windows in a row at that level, and
//!   its Alert resolves after `resolve_after_windows` (15) Windows without
//!   it. **Flap damping:** an Alert that fires `flap_after_fires` (3) times
//!   for the same subject within `flap_window_windows` (6 h) is flapping; it
//!   then resolves only after `flap_resolve_after_windows` (60) good Windows,
//!   so a Pair that goes in and out of service is one open Alert and one
//!   FIRING, not a FIRING and a RESOLVED every few minutes (ADR-0008). **Probe lost** Alerts fire after `probe_lost_after_windows` (3)
//!   Stale Windows and resolve on the first fresh one. Their severity is
//!   `red`.
//! - **Ids** are deterministic: `<subject>@<start>`, e.g.
//!   `ipv4/tcp/probe:fra@1766102400`, where `start` is the first Window of
//!   the Problem's current run, read from its Triage timeline (up to 24 h
//!   back). So a Primary that starts, or takes over, with no state derives
//!   the same ids from its own data and fires every open Alert again under
//!   them. An Alert that already fired keeps its id until it resolves, even
//!   across a short good spell.
//! - **Shape changes.** When a Problem changes shape (a Pair grows into a
//!   sick Probe, or shrinks back) the new Problem's run is read from its
//!   Pairs' history, so it fires at once, and the old Alert resolves as
//!   `superseded by <new>` because they share Pairs.
//! - **Mass loss.** More than half the Probes lost collapses their Alerts
//!   into one (`lost:fleet`); more than half the Probes sick in a Mesh
//!   collapses that Mesh's network Alerts into one (`ipv4/tcp/widespread`).
//!   The individual Alerts that were open resolve as superseded.
//! - **Silences** hold back the firing of an Alert whose Probe (or either
//!   Probe of its Pair) is silenced; see [`crate::silence`].
//!
//! Messages go to every webhook whose `min_severity` and `kinds` accept
//! them, through the queue in [`crate::webhook`]. Delivery waits until the
//! Alert's Metro has `min_firing_alerts_per_metro` currently firing Alerts
//! (default 1): see [`DeliveryGate`] and ADR-0016. The value is editable
//! from the Primary's Probes page and persisted in `alert_settings`.
//!
//! Above 1 the message is one Metro incident (ADR-0018). At N of 5 or more
//! it opens on the first Window with N impaired paths, without each path
//! lasting `fire_after_windows` first, and paths with low loss count too
//! when it adds up over their protocols, Meshes and directions (ADR-0019).
//!
//! `GET /api/alerts` ([`AlertsView`]) lists the open Alerts, the webhooks
//! with their health (never their URLs), the effective threshold and the
//! active Silences.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use pingmesh_export::{Family, Protocol, WINDOW_SECS};
use serde::{Deserialize, Serialize};

use crate::Controller;
use crate::map::Tone;
use crate::primary::PrimaryRole;
use crate::problems::{Cause, Problem, ProblemKind, TIMELINE_WINDOWS};
use crate::silence::{self, Silence};
use crate::store::{PooledLoss, Store};
use crate::traces::LossPath;
use crate::webhook::{AlertMessage, IncidentDetail, Links, NewDelivery, PairRef, WebhookStatus};

/// How many Windows one round judges at most.
pub const MAX_WINDOWS_PER_ROUND: i64 = 60;

/// How far back a run is traced to give a long Alert its start (and id).
const LOOKBACK_WINDOWS: usize = 24 * 60;

/// One automatic Silence's Window-aligned release boundary and the wall-clock
/// time at which that release becomes due.
#[derive(Clone, Copy, Debug)]
struct ReleaseRule {
    boundary: i64,
    due_at: i64,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    /// A Problem in the network: Unreachable or red.
    Network,
    /// A Probe the Controller has lost contact with (Stale).
    ProbeLost,
}

/// Ordered: `unreachable` is worse than `red`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum AlertSeverity {
    Red,
    Unreachable,
}

impl AlertSeverity {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Red => "red",
            Self::Unreachable => "unreachable",
        }
    }
}

/// `30s`, `15m`, `2h`, `1d` (or a bare number of seconds), in seconds.
pub fn parse_duration(s: &str) -> Result<i64, String> {
    let s = s.trim();
    let (digits, unit) = match s.find(|c: char| !c.is_ascii_digit()) {
        Some(i) => s.split_at(i),
        None => (s, "s"),
    };
    let n: i64 = digits
        .parse()
        .map_err(|_| format!("{s:?} is not a duration like 30m, 2h or 1d"))?;
    let mult = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return Err(format!("{s:?} is not a duration like 30m, 2h or 1d")),
    };
    if n <= 0 {
        return Err(format!("{s:?} must be more than 0"));
    }
    Ok(n * mult)
}

const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS alert_progress (
        last_window_start Nullable(Int64),
        state             String,
        updated_at        DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
    ) ENGINE = ReplacingMergeTree(updated_at)
    ORDER BY tuple()",
    "CREATE TABLE IF NOT EXISTS alert_settings (
        id UInt8,
        min_firing_alerts_per_metro UInt32,
        updated_at DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
    ) ENGINE = ReplacingMergeTree(updated_at)
    ORDER BY id",
];

/// Creates the tables. On a Controller that is not the Primary, also
/// forgets the open Alerts and cancels the queue, so that if it becomes the
/// Primary later it re-derives them from its data and sends nothing old.
pub(crate) async fn prepare(store: &Store, primary: bool) -> anyhow::Result<()> {
    for ddl in SCHEMA {
        store.run_ddl(ddl, &[], None, true).await?;
    }
    silence::prepare(store).await?;
    crate::webhook::prepare(store).await?;
    if !primary {
        set_progress(store, None).await?;
        crate::webhook::cancel_pending(store).await?;
    }
    Ok(())
}

// ------------------------------------------------------------ state

/// An Alert that has fired and not resolved.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct OpenAlert {
    pub id: String,
    pub subject: String,
    pub kind: AlertKind,
    pub severity: AlertSeverity,
    pub title: String,
    pub mesh: Option<String>,
    pub protocol: Option<String>,
    pub probe: Option<String>,
    pub pair: Option<PairRef>,
    /// Window it started in, Unix seconds.
    pub started: i64,
    /// Windows in a row it has not been present.
    #[serde(default)]
    pub good: u32,
    /// How many times this subject has fired within the flap window,
    /// counting this one; the Alert is flapping from `flap_after_fires`.
    #[serde(default)]
    pub fires: u32,
    #[serde(default)]
    pub flapping: bool,
}

/// What is persisted: the open Alerts, open Metro incidents and which
/// Silences have ended.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
struct AlertState {
    open: Vec<Stored>,
    /// Subject -> the Windows it fired in, within the flap window.
    #[serde(default)]
    fired: BTreeMap<String, Vec<i64>>,
    /// Silence id -> its automatic-release boundary (a Window start).
    released: BTreeMap<String, i64>,
    /// Metro incidents opened while N > 1: one notification per incident
    /// instead of releasing every individual Alert row. Absent in older
    /// state.
    #[serde(default)]
    incidents: Vec<Incident>,
    /// Metro -> Window start just after its last resolved incident (the
    /// resolution Window's `w + WINDOW_SECS`). A new occurrence never starts
    /// before this floor (ADR-0020). Absent in older state.
    #[serde(default)]
    last_resolved_at: BTreeMap<String, i64>,
    /// Metro -> Window start at which alert evaluation restarted after an
    /// automatic upgrade/Rebuild Silence release. Retained long enough for
    /// the 15-Window loss span and 60-Window onset lookback to pass the
    /// boundary. Absent in older state.
    #[serde(default)]
    boundaries: BTreeMap<String, i64>,
}

/// What is known about one impaired path of an Alert, so an incident can
/// rank paths by severity/loss and describe the failing direction.
/// Absent in older persisted state.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct PathDetail {
    severity: AlertSeverity,
    #[serde(default)]
    loss_pct: Option<f64>,
    /// Directed Pairs (`source>destination`) that are red or unreachable.
    #[serde(default)]
    directions: BTreeSet<String>,
    /// Data-derived trailing red/unreachable Windows for this path. Absent
    /// in older state (0).
    #[serde(default)]
    run: u32,
    /// Which causes impaired this path; unioned across Pairs, protocols and
    /// families. Absent in older state (unknown).
    #[serde(default)]
    cause: Option<PathCause>,
}

/// Which failure causes impaired a path (ADR-0020). `None` on a
/// [`PathDetail`] / [`PathMeta`] means unknown (legacy state), so cause
/// counts are omitted rather than guessed.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PathCause {
    #[serde(default)]
    latency: bool,
    #[serde(default)]
    loss: bool,
    #[serde(default)]
    unreachable: bool,
}

impl PathCause {
    fn from_cause(c: Option<Cause>) -> Option<Self> {
        match c? {
            Cause::Unreachable => Some(Self {
                latency: false,
                loss: false,
                unreachable: true,
            }),
            Cause::Loss => Some(Self {
                latency: false,
                loss: true,
                unreachable: false,
            }),
            Cause::LatencyDrift => Some(Self {
                latency: true,
                loss: false,
                unreachable: false,
            }),
            Cause::LossAndLatencyDrift => Some(Self {
                latency: true,
                loss: true,
                unreachable: false,
            }),
        }
    }

    fn merge(&mut self, other: Self) {
        self.latency |= other.latency;
        self.loss |= other.loss;
        self.unreachable |= other.unreachable;
    }

    fn merge_into(slot: &mut Option<Self>, other: Option<Self>) {
        if let Some(c) = other {
            match slot {
                Some(existing) => existing.merge(c),
                None => *slot = Some(c),
            }
        }
    }
}

/// An [`OpenAlert`] with the fields that are not serialized for the API.
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Stored {
    alert: OpenAlert,
    members: Vec<String>,
    /// The Probes it is about, for Silences.
    subjects: Vec<String>,
    /// The Problem's Triage id, for links.
    problem_id: String,
    /// Webhook name -> when it was last sent this Alert (Unix seconds).
    sent: BTreeMap<String, i64>,
    family: Family,
    protocol: Protocol,
    /// Canonical unordered paths (`ams>fra`) of this Alert that are red or
    /// unreachable. Yellow members are excluded. Absent in older state.
    #[serde(default)]
    impaired: Vec<String>,
    /// Per-path severity, loss and directions for `impaired`. Absent in
    /// older state, which falls back to the Alert's firing severity.
    #[serde(default)]
    path_meta: BTreeMap<String, PathDetail>,
    /// Current Window severity, refreshed from the candidate. Kept apart
    /// from `alert.severity` so an individual Alert's resolution still
    /// matches the severity it fired at (N = 1 is unchanged) while Metro
    /// incidents can observe a red -> unreachable worsening.
    #[serde(default)]
    current_severity: Option<AlertSeverity>,
    /// Whether this Problem's Probe is Host-suspect in the current Window.
    #[serde(default)]
    host_suspect: bool,
    /// Pair Problems only: the reverse Pair is healthy.
    #[serde(default)]
    one_way: Option<bool>,
    /// Another protocol's Alert already told the webhooks about these Pairs,
    /// so this one stays visible but sends nothing unless that one resolves
    /// first (issue #64: TCP and STAMP failing together is one message).
    #[serde(default)]
    quiet: bool,
}

impl Stored {
    /// Whether `other`, in another protocol of the same Mesh, covers every
    /// Pair of this Alert and reached every webhook this one would.
    fn told_by(&self, other: &Stored) -> bool {
        let pairs = |s: &Stored| -> BTreeSet<String> {
            s.members
                .iter()
                .filter_map(|m| m.rsplit('/').next())
                .map(str::to_string)
                .collect()
        };
        self.alert.kind == AlertKind::Network
            && other.alert.kind == AlertKind::Network
            && !other.quiet
            && other.family == self.family
            && other.protocol != self.protocol
            && other.alert.severity >= self.alert.severity
            && pairs(self).is_subset(&pairs(other))
    }
}

/// From this threshold on, N paths impaired at one Metro in the same Window
/// are their own confirmation, and an incident opens without each path first
/// lasting `fire_after_windows`. Below it a couple of noisy Pairs could, so
/// each path still has to last. A 48 h replay of production loss at N = 10
/// opened the same 16 incidents either way, two minutes sooner (ADR-0019).
const BREADTH_CONFIRMS: u32 = 5;

/// An open Metro incident (`metro:<metro>@<start>`): one webhook message for
/// the paths attributed to a Metro when N > 1 (ADR-0018). The individual
/// Alert rows stay open and visible as the audit trail while their own
/// notifications are held.
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Incident {
    alert: OpenAlert,
    metro: String,
    /// Canonical unordered paths currently attributed to this incident.
    #[serde(default)]
    paths: Vec<String>,
    /// All possible peer paths at the Metro in the last Window seen.
    #[serde(default)]
    total_paths: u32,
    /// `ipv4`/`ipv6` families currently impaired on its paths.
    #[serde(default)]
    families: Vec<String>,
    /// Protocols currently impaired on its paths.
    #[serde(default)]
    protocols: Vec<String>,
    /// How many of `paths` count for pooled low loss alone.
    #[serde(default)]
    low_loss_paths: u32,
    /// Assigned paths impaired by latency drift, loss or unreachable,
    /// recomputed each judged Window (all zero when any assigned path's
    /// cause is unknown; ADR-0020).
    #[serde(default)]
    latency_paths: u32,
    #[serde(default)]
    loss_paths: u32,
    #[serde(default)]
    unreachable_paths: u32,
    /// Representative Mesh/protocol for Triage links.
    family: Family,
    protocol: Protocol,
    /// Whether the one escalation from red to unreachable was sent.
    #[serde(default)]
    escalated: bool,
    /// Distinct paths with a trace in either direction since the incident
    /// started, in `Some`; old persisted state without the field reads as
    /// `None` and omits the line safely.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    traced_paths: Option<u32>,
}

/// Canonical unordered path key for two Metros.
fn path_key(a: &str, b: &str) -> String {
    if a <= b {
        format!("{a}>{b}")
    } else {
        format!("{b}>{a}")
    }
}

fn path_metros(path: &str) -> Option<(&str, &str)> {
    path.split_once('>')
}

fn path_involves(path: &str, metro: &str) -> bool {
    path_metros(path).is_some_and(|(a, b)| a == metro || b == metro)
}

fn path_peer<'a>(path: &'a str, metro: &str) -> Option<&'a str> {
    path_metros(path).and_then(|(a, b)| {
        if a == metro {
            Some(b)
        } else if b == metro {
            Some(a)
        } else {
            None
        }
    })
}

/// `del-jnb`: the path named from the incident Metro outward.
fn path_display(path: &str, metro: &str) -> String {
    match path_peer(path, metro) {
        Some(peer) => format!("{metro}-{peer}"),
        None => path.to_string(),
    }
}

/// Member strings are `<scope>/<src>><dst>`; parse one to a canonical path.
fn member_path(member: &str) -> Option<String> {
    let tail = member.rsplit('/').next()?;
    let (s, d) = tail.split_once('>')?;
    Some(path_key(s, d))
}

/// The impaired paths of a Stored Alert. Old persisted state has no
/// `impaired` list, so fall back to parsing `members`.
fn stored_impaired_paths(stored: &Stored) -> Vec<String> {
    if !stored.impaired.is_empty() {
        return stored.impaired.clone();
    }
    stored
        .members
        .iter()
        .filter_map(|m| member_path(m))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

async fn progress(store: &Store) -> anyhow::Result<Option<(i64, AlertState)>> {
    #[derive(Deserialize)]
    struct Row {
        last_window_start: Option<i64>,
        state: String,
    }
    let rows: Vec<Row> = store
        .select(
            "SELECT last_window_start, state FROM alert_progress FINAL
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[],
        )
        .await?;
    let Some((last, state)) = rows
        .into_iter()
        .next()
        .and_then(|r| Some((r.last_window_start?, r.state)))
    else {
        return Ok(None);
    };
    Ok(Some((last, serde_json::from_str(&state)?)))
}

async fn set_progress(store: &Store, judged: Option<(i64, &AlertState)>) -> anyhow::Result<()> {
    let (last, state) = match judged {
        Some((last, s)) => (Some(last), serde_json::to_string(s)?),
        None => (None, "{\"open\":[],\"released\":{}}".to_string()),
    };
    let body = serde_json::json!({ "last_window_start": last, "state": state }).to_string();
    store
        .run_write(
            "INSERT INTO alert_progress (last_window_start, state) FORMAT JSONEachRow",
            &[],
            Some(body),
            true,
        )
        .await?;
    Ok(())
}

/// The persisted web-edited threshold, if an operator has saved one.
pub(crate) async fn stored_threshold(store: &Store) -> anyhow::Result<Option<u32>> {
    #[derive(Deserialize)]
    struct Row {
        min_firing_alerts_per_metro: u32,
    }
    let rows: Vec<Row> = store
        .select(
            "SELECT min_firing_alerts_per_metro FROM alert_settings FINAL WHERE id = 1
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[],
        )
        .await?;
    Ok(rows
        .into_iter()
        .next()
        .map(|r| r.min_firing_alerts_per_metro))
}

async fn write_threshold(store: &Store, n: u32) -> anyhow::Result<()> {
    let body = serde_json::json!({
        "id": 1,
        "min_firing_alerts_per_metro": n,
    })
    .to_string();
    store
        .run_write(
            "INSERT INTO alert_settings (id, min_firing_alerts_per_metro) FORMAT JSONEachRow",
            &[],
            Some(body),
            true,
        )
        .await?;
    Ok(())
}

// ------------------------------------------------------------ candidates

/// What the Triage view says could be an Alert in one Window.
#[derive(Clone)]
struct Candidate {
    subject: String,
    kind: AlertKind,
    severity: AlertSeverity,
    family: Family,
    protocol: Protocol,
    /// Windows in a row (ending now) it has been at alerting level.
    run: u32,
    /// Windows it must last to fire.
    required: u32,
    title: String,
    probe: Option<String>,
    pair: Option<PairRef>,
    show_mesh: bool,
    /// Probes it is about: silencing any of them holds it back, and a
    /// Silence ends once none has a candidate.
    subjects: Vec<String>,
    /// What it covers, to see that one Alert took over from another.
    members: Vec<String>,
    problem_id: String,
    /// For widespread and mass loss: nothing to trace further back.
    collapsed: bool,
    /// Canonical red/unreachable paths this Alert covers (yellow excluded).
    impaired: Vec<String>,
    /// Per-path severity, loss and directions for `impaired`.
    path_meta: BTreeMap<String, PathDetail>,
    /// Whether this Problem's Probe is Host-suspect in this Window.
    host_suspect: bool,
    /// All possible peer paths at one Metro in this Window.
    total_paths: u32,
    /// Pair Problems only: one-way when the reverse Pair is healthy.
    one_way: Option<bool>,
}

fn fam(f: Family) -> &'static str {
    match f {
        Family::Ipv4 => "ipv4",
        Family::Ipv6 => "ipv6",
    }
}

fn proto(p: Protocol) -> &'static str {
    p.as_str()
}

fn alert_tone(t: Option<Tone>) -> Option<AlertSeverity> {
    match t? {
        Tone::Red => Some(AlertSeverity::Red),
        Tone::Unreachable => Some(AlertSeverity::Unreachable),
        _ => None,
    }
}

/// Windows in a row, ending at the last, whose entry satisfies `f`.
fn trailing(timeline: &[Option<Tone>], f: impl Fn(Option<Tone>) -> bool) -> u32 {
    timeline.iter().rev().take_while(|t| f(**t)).count() as u32
}

fn network_candidate(
    p: &Problem,
    family: Family,
    protocol: Protocol,
    severity: AlertSeverity,
    required: u32,
    total_paths: u32,
) -> Candidate {
    let scope = format!("{}/{}", fam(family), proto(protocol));
    let (probe, pair, title, subjects) = match p.kind {
        ProblemKind::Probe => {
            let c = p.counts;
            let (bad, all) = c.map_or((p.pairs.len() as u32, p.pairs.len() as u32), |c| {
                (c.outbound_bad + c.inbound_bad, c.outbound + c.inbound)
            });
            let probe = p.probe.clone().unwrap_or_default();
            (
                Some(probe.clone()),
                None,
                format!("Probe {probe} is sick: {bad} of {all} Pairs are bad"),
                vec![probe],
            )
        }
        ProblemKind::HostSuspect => {
            let probe = p.probe.clone().unwrap_or_default();
            (
                Some(probe.clone()),
                None,
                format!(
                    "Probe {probe} is Host-suspect and its outbound Pairs are bad (its host may be the cause)"
                ),
                vec![probe],
            )
        }
        _ => {
            let first = &p.pairs[0];
            let (s, d) = (first.source.clone(), first.destination.clone());
            let how = if severity == AlertSeverity::Unreachable {
                "unreachable"
            } else {
                "degraded"
            };
            let both = if p.one_way == Some(false) {
                " (both directions)"
            } else {
                ""
            };
            (
                None,
                Some(PairRef {
                    source: s.clone(),
                    destination: d.clone(),
                }),
                format!("Pair {s} -> {d} is {how}{both}"),
                vec![s, d],
            )
        }
    };
    let mut impaired: BTreeSet<String> = BTreeSet::new();
    let mut path_meta: BTreeMap<String, PathDetail> = BTreeMap::new();
    for q in &p.pairs {
        let Some(sev) = alert_tone(q.tone()) else {
            continue;
        };
        let key = path_key(&q.source, &q.destination);
        impaired.insert(key.clone());
        let cause = PathCause::from_cause(q.cause);
        let detail = path_meta.entry(key).or_insert_with(|| PathDetail {
            severity: sev,
            loss_pct: None,
            directions: BTreeSet::new(),
            run: q.alert_run,
            cause,
        });
        if sev > detail.severity {
            detail.severity = sev;
        }
        if let Some(loss) = q.loss_pct {
            detail.loss_pct = Some(
                detail
                    .loss_pct
                    .map_or(loss, |old| if loss > old { loss } else { old }),
            );
        }
        detail.run = detail.run.max(q.alert_run);
        PathCause::merge_into(&mut detail.cause, cause);
        detail
            .directions
            .insert(format!("{}>{}", q.source, q.destination));
    }
    Candidate {
        subject: format!("{scope}/{}", p.id),
        kind: AlertKind::Network,
        severity,
        family,
        protocol,
        run: trailing(&p.timeline, |t| alert_tone(t).is_some()),
        required,
        title,
        probe,
        pair,
        show_mesh: true,
        subjects,
        members: p
            .pairs
            .iter()
            .map(|q| format!("{scope}/{}>{}", q.source, q.destination))
            .collect(),
        problem_id: p.id.clone(),
        collapsed: false,
        impaired: impaired.into_iter().collect(),
        path_meta,
        host_suspect: p.host_suspect.is_some(),
        total_paths,
        one_way: p.one_way,
    }
}

/// Windows in a row, ending at the last, in which more than half of
/// `total` Probes had a timeline entry satisfying `f`.
fn majority_run(
    timelines: &[&Vec<Option<Tone>>],
    total: usize,
    f: impl Fn(Option<Tone>) -> bool,
) -> u32 {
    let len = timelines.iter().map(|t| t.len()).min().unwrap_or(0);
    let mut run = 0;
    for k in (0..len).rev() {
        let n = timelines.iter().filter(|t| f(t[k])).count();
        if n * 2 > total {
            run += 1;
        } else {
            break;
        }
    }
    run
}

impl Controller {
    /// Every Alert candidate in the Window at `w`, after collapsing mass
    /// loss and widespread outages.
    async fn candidates_at(
        &self,
        w: i64,
        boundaries: &BTreeMap<String, i64>,
    ) -> anyhow::Result<Vec<Candidate>> {
        let cfg = &self.inner.config.alerts;
        let (required, lost_after) = (cfg.fire_after_windows, cfg.probe_lost_after_windows);
        let mut out = Vec::new();
        let mut first = true;
        for family in [Family::Ipv4, Family::Ipv6] {
            for &protocol in &cfg.protocols {
                let problems = if boundaries.is_empty() {
                    self.problems_at(family, protocol, w).await?
                } else {
                    self.problems_at_bounded(family, protocol, w, boundaries)
                        .await?
                };
                let n_probes = problems.thumbnail.probes.len();
                let mut network: Vec<(Candidate, &Problem)> = Vec::new();
                let total_paths = n_probes.saturating_sub(1) as u32;
                for p in &problems.problems {
                    if p.kind == ProblemKind::Stale {
                        continue;
                    }
                    if let Some(sev) = alert_tone(Some(p.severity)) {
                        network.push((
                            network_candidate(p, family, protocol, sev, required, total_paths),
                            p,
                        ));
                    }
                }
                let sick: Vec<&Problem> = network
                    .iter()
                    .filter(|(_, p)| p.kind == ProblemKind::Probe)
                    .map(|(_, p)| *p)
                    .collect();
                if !network.is_empty() && sick.len() * 2 > n_probes {
                    let timelines: Vec<&Vec<Option<Tone>>> =
                        sick.iter().map(|p| &p.timeline).collect();
                    let run = majority_run(&timelines, n_probes, |t| alert_tone(t).is_some());
                    let scope = format!("{}/{}", fam(family), proto(protocol));
                    let severity = network.iter().map(|(c, _)| c.severity).max().unwrap();
                    out.push(Candidate {
                        subject: format!("{scope}/widespread"),
                        kind: AlertKind::Network,
                        severity,
                        family,
                        protocol,
                        run,
                        required,
                        title: format!(
                            "Widespread network problem: {} of {n_probes} Probes are sick",
                            sick.len()
                        ),
                        probe: None,
                        pair: None,
                        show_mesh: true,
                        subjects: Vec::new(),
                        members: network
                            .iter()
                            .flat_map(|(c, _)| c.members.clone())
                            .collect(),
                        problem_id: String::new(),
                        collapsed: true,
                        impaired: Vec::new(),
                        path_meta: BTreeMap::new(),
                        host_suspect: false,
                        total_paths,
                        one_way: None,
                    });
                } else {
                    out.extend(network.into_iter().map(|(c, _)| c));
                }
                if first {
                    first = false;
                    out.extend(self.lost_candidates(&problems, family, protocol, lost_after));
                }
            }
        }
        out.sort_by(|a, b| a.subject.cmp(&b.subject));
        Ok(out)
    }

    fn lost_candidates(
        &self,
        problems: &crate::problems::Problems,
        family: Family,
        protocol: Protocol,
        required: u32,
    ) -> Vec<Candidate> {
        let n_probes = problems.thumbnail.probes.len();
        let stale: Vec<&Problem> = problems
            .problems
            .iter()
            .filter(|p| p.kind == ProblemKind::Stale)
            .collect();
        let is_stale = |t: Option<Tone>| t == Some(Tone::Stale);
        let one = |p: &Problem| Candidate {
            subject: format!("lost:{}", p.probe.clone().unwrap_or_default()),
            kind: AlertKind::ProbeLost,
            severity: AlertSeverity::Red,
            family,
            protocol,
            run: trailing(&p.timeline, is_stale),
            required,
            title: format!(
                "Probe {} is lost: the Controller has no Windows from it",
                p.probe.clone().unwrap_or_default()
            ),
            probe: p.probe.clone(),
            pair: None,
            show_mesh: false,
            subjects: p.probe.clone().into_iter().collect(),
            members: p.probe.clone().into_iter().collect(),
            problem_id: p.id.clone(),
            collapsed: false,
            impaired: Vec::new(),
            path_meta: BTreeMap::new(),
            host_suspect: false,
            total_paths: 0,
            one_way: None,
        };
        if !stale.is_empty() && stale.len() * 2 > n_probes {
            let timelines: Vec<&Vec<Option<Tone>>> = stale.iter().map(|p| &p.timeline).collect();
            return vec![Candidate {
                subject: "lost:fleet".into(),
                kind: AlertKind::ProbeLost,
                severity: AlertSeverity::Red,
                family,
                protocol,
                run: majority_run(&timelines, n_probes, is_stale),
                required,
                title: format!(
                    "Most Probes are lost ({} of {n_probes}): the Controller has no Windows from them",
                    stale.len()
                ),
                probe: None,
                pair: None,
                show_mesh: false,
                subjects: Vec::new(),
                members: stale.iter().filter_map(|p| p.probe.clone()).collect(),
                problem_id: String::new(),
                collapsed: true,
                impaired: Vec::new(),
                path_meta: BTreeMap::new(),
                host_suspect: false,
                total_paths: 0,
                one_way: None,
            }];
        }
        stale.into_iter().map(one).collect()
    }

    /// How many Windows in a row, ending at `w`, `c` has been at alerting
    /// level, traced up to 24 h back (for a run that fills its timeline).
    async fn extended_run(
        &self,
        c: &Candidate,
        w: i64,
        boundaries: &BTreeMap<String, i64>,
    ) -> anyhow::Result<u32> {
        if c.collapsed {
            return Ok(c.run);
        }
        let n = LOOKBACK_WINDOWS;
        match c.kind {
            AlertKind::ProbeLost => {
                let probe = c.probe.clone().unwrap_or_default();
                let s = if boundaries.is_empty() {
                    self.span_states(
                        c.family,
                        c.protocol,
                        w,
                        n,
                        &[],
                        std::slice::from_ref(&probe),
                    )
                    .await?
                } else {
                    self.span_states_bounded(
                        c.family,
                        c.protocol,
                        w,
                        n,
                        &[],
                        std::slice::from_ref(&probe),
                        boundaries,
                    )
                    .await?
                };
                let fresh = s.fresh.get(&probe);
                let bound = boundaries.get(&probe).copied();
                Ok(fresh.map_or(c.run, |f| {
                    let mut run = 0u32;
                    for (i, ok) in f.iter().rev().enumerate() {
                        let at = w - i as i64 * WINDOW_SECS;
                        if bound.is_some_and(|b| at < b) {
                            break;
                        }
                        if *ok {
                            break;
                        }
                        run += 1;
                    }
                    run
                }))
            }
            AlertKind::Network => {
                let pairs: Vec<(String, String)> = c
                    .members
                    .iter()
                    .filter_map(|m| m.rsplit('/').next()?.split_once('>'))
                    .map(|(s, d)| (s.to_string(), d.to_string()))
                    .collect();
                let s = if boundaries.is_empty() {
                    self.span_states(c.family, c.protocol, w, n, &pairs, &[])
                        .await?
                } else {
                    self.span_states_bounded(
                        c.family, c.protocol, w, n, &pairs, &[], boundaries,
                    )
                    .await?
                };
                let mut run = 0;
                for k in (0..n).rev() {
                    let worst = pairs
                        .iter()
                        .filter_map(|p| s.cells.get(p))
                        .filter_map(|cells| Tone::of_cell(cells[k].state, cells[k].level))
                        .max();
                    if alert_tone(worst).is_some() {
                        run += 1;
                    } else {
                        break;
                    }
                }
                Ok(run)
            }
        }
    }

    /// Window-aligned release boundary and wall-clock release time for each
    /// automatic Silence, computed only from operation metadata and received
    /// Windows (never Pair/network state or the delayed display Window):
    /// - a failed operation ends immediately at the Window containing its
    ///   finish;
    /// - ready is the end of the second complete Window starting at/after
    ///   `finished_at`, compared with the cap (300 s after an upgrade's
    ///   finish, 1 h from a Rebuild's start), whichever is earlier;
    /// - readiness is checked against the latest complete Window by wall
    ///   clock, not `current_window()` which lags by the arrival grace;
    /// - the cap releases at the cap time, with the boundary being its Window
    ///   start;
    /// - a Window already carrying a persisted `released` event uses it.
    async fn automatic_release_rules(
        &self,
        silences: &[Silence],
    ) -> anyhow::Result<HashMap<String, ReleaseRule>> {
        let mut rules = HashMap::new();
        // Only completed Windows are ever inserted into `received_windows`, so
        // the latest one that can exist is the previous Window by wall clock.
        // `current_window()` deliberately lags by the arrival grace plus one
        // Window for display stability; readiness must not inherit that lag.
        let to = silence::window_containing(self.inner.clock.now()) - WINDOW_SECS;
        for s in silences {
            if !s.is_automatic_release() {
                continue;
            }
            if let Some(r) = s.released_at {
                rules.insert(
                    s.id.clone(),
                    ReleaseRule {
                        boundary: r,
                        due_at: r,
                    },
                );
                continue;
            }
            let Some(finished) = s.finished_at else {
                continue;
            };
            if s.operation_failed() {
                rules.insert(
                    s.id.clone(),
                    ReleaseRule {
                        boundary: silence::window_containing(finished),
                        due_at: finished,
                    },
                );
                continue;
            }
            let Some(cap_ts) = s.release_cap_at() else {
                continue;
            };
            let cap_boundary = silence::window_containing(cap_ts);
            let starts = self
                .inner
                .store
                .received_windows_between(&s.metro, finished, to)
                .await?;
            let unique: BTreeSet<i64> = starts.into_iter().collect();
            let ready = (silence::RELEASE_READY_WINDOWS <= unique.len()).then(|| {
                unique.iter().nth(silence::RELEASE_READY_WINDOWS - 1).copied().unwrap()
                    + WINDOW_SECS
            });
            let (boundary, due_at) = match ready {
                Some(r) if r <= cap_boundary => (r, r),
                _ => (ready.map_or(cap_boundary, |r| r.min(cap_boundary)), cap_ts),
            };
            rules.insert(s.id.clone(), ReleaseRule { boundary, due_at });
        }
        Ok(rules)
    }

    /// Persists every automatic Silence whose data-derived release is due,
    /// even before `current_window()` reaches its boundary and even on a
    /// round that judges no new Window. Returns the release boundary of each
    /// due automatic Silence, including derived Rebuild Silences that have no
    /// stored row to append an event to.
    async fn release_due_automatic_silences_in(
        &self,
        silences: &[Silence],
        now: i64,
    ) -> anyhow::Result<BTreeMap<String, i64>> {
        let rules = self.automatic_release_rules(silences).await?;
        let mut due = BTreeMap::new();
        for s in silences {
            // A failed or expired operation has already ended its Silence
            // through its terminal event; do not append a spurious release.
            if !s.is_automatic_release() || s.released_at.is_some() || !s.is_active_at(now) {
                continue;
            }
            let Some(rule) = rules.get(&s.id) else {
                continue;
            };
            if rule.due_at > now {
                continue;
            }
            due.insert(s.id.clone(), rule.boundary);
            if s.is_stored_operation()
                && let Err(e) = self
                    .release_silence_persistently(&s.id, rule.boundary)
                    .await
            {
                eprintln!(
                    "pingmesh controller: persisting release of Silence {}: {e:#}",
                    s.id
                );
            }
        }
        Ok(due)
    }

    async fn release_due_automatic_silences(
        &self,
        now: i64,
    ) -> anyhow::Result<BTreeMap<String, i64>> {
        let silences = self.silences_at(now).await?;
        self.release_due_automatic_silences_in(&silences, now).await
    }

    /// Judges every Window that became current since the last call, queues
    /// the messages for the webhooks, and pings the heartbeat URL. Returns
    /// how many messages it queued. Part of every round on the Primary.
    pub async fn evaluate_alerts(&self, _role: &PrimaryRole) -> anyhow::Result<usize> {
        let store = &self.inner.store;
        if let Err(e) = self.expire_stale_operation_silences().await {
            eprintln!("pingmesh controller: expiring stale operation Silences: {e:#}");
        }
        let now = self.inner.clock.now();
        if let Err(e) = self.release_due_automatic_silences(now).await {
            eprintln!("pingmesh controller: releasing automatic Silences: {e:#}");
        }
        let current = self.current_window();
        let (windows, mut state): (Vec<i64>, AlertState) = match progress(store).await? {
            // Newly Primary: judge the current Window, deriving whatever is open.
            None => (vec![current], AlertState::default()),
            Some((last, _)) if last >= current => return Ok(0),
            Some((last, state)) => {
                let until = current.min(last + MAX_WINDOWS_PER_ROUND * WINDOW_SECS);
                let mut ws = Vec::new();
                let mut w = last + WINDOW_SECS;
                while w <= until {
                    ws.push(w);
                    w += WINDOW_SECS;
                }
                (ws, state)
            }
        };
        let since = windows[0];
        let stored = silence::load(store, since).await?;
        let mut silences = stored.clone();
        let marks = crate::rebuild::marks(
            store,
            &crate::rebuild::MarkQuery {
                from: Some(since - silence::REBUILD_CAP_SECS),
                ..Default::default()
            },
        )
        .await?;
        silences.extend(silence::from_rebuilds(&marks));

        let threshold = self.min_firing_alerts_per_metro().await?;
        let release_rules = self.automatic_release_rules(&silences).await?;
        let mut messages = Vec::new();
        let mut traces = Vec::new();
        let mut last = None;
        for &w in &windows {
            // A Window that cannot be judged must not cost the ones before it
            // their messages: publish those, and start here next round.
            let mut next = state.clone();
            match self
                .judge(w, &mut next, &silences, threshold, &release_rules)
                .await
            {
                Ok(judged) => {
                    messages.extend(judged.messages);
                    if w == current {
                        traces = judged.traces;
                    }
                    state = next;
                    last = Some(w);
                }
                Err(e) if last.is_some() => {
                    eprintln!("pingmesh controller: judging Alerts at {w}: {e:#}; retrying");
                    break;
                }
                Err(e) => return Err(e),
            }
        }
        let last = last.expect("at least one Window was judged");
        // Persist each healthy release on its stored Silence row so every
        // read path (including a Secondary's) sees the same terminal state,
        // not only this Primary's `alert_progress`.
        for s in &stored {
            if s.released_at.is_none()
                && let Some(&w) = state.released.get(&s.id)
                && let Err(e) = self.release_silence_persistently(&s.id, w).await
            {
                eprintln!(
                    "pingmesh controller: persisting release of Silence {}: {e:#}",
                    s.id
                );
            }
        }
        let queued = messages.len();
        // Publish the queued rows and the new open-Alert state atomically
        // with respect to delivery: a threshold save or delivery pass must
        // never see the new rows while `alert_progress` still lacks their
        // Alerts, or it would cancel them as "no longer firing".
        {
            let _delivery = self.inner.delivery_lock.lock().await;
            crate::webhook::enqueue(store, messages, self.inner.clock.now()).await?;
            // Forget Silences that are over, but retain release boundaries
            // for at least the 15-Window loss span / 60-Window onset
            // lookback after release (a Rebuild released at its one-hour
            // cap would otherwise lose it immediately).
            let retention_windows = (TIMELINE_WINDOWS as i64)
                .max(i64::from(self.inner.config.thresholds.loss_windows))
                .max(i64::from(self.inner.config.thresholds.payload_loss_windows));
            let retention = retention_windows * WINDOW_SECS;
            state.released.retain(|id, released| {
                let current = silences
                    .iter()
                    .any(|s| &s.id == id && s.until > last - WINDOW_SECS);
                current || last - *released < retention
            });
            state.boundaries.retain(|_, b| last - *b < retention);
            set_progress(store, Some((last, &state))).await?;
        }
        // The worst paths of the incidents that just opened, ahead of every
        // other automatic trace.
        self.queue_incident_traces(traces, last, crate::traces::Urgency::Incident);
        self.ping_heartbeat().await;
        Ok(queued)
    }

    /// Judges one Window: updates `state` and returns the messages to queue.
    async fn judge(
        &self,
        w: i64,
        state: &mut AlertState,
        silences: &[Silence],
        threshold: u32,
        release_rules: &HashMap<String, ReleaseRule>,
    ) -> anyhow::Result<Judged> {
        let cfg = &self.inner.config.alerts;
        let now = self.inner.clock.now();

        // Automatic Silences release at their data-derived boundary; Pair
        // and network state are not inputs. The boundary is the Window
        // start from which new firings and incident onset count for paths
        // touching that Metro.
        for s in silences {
            if !s.is_automatic_release() {
                continue;
            }
            let Some(rule) = release_rules.get(&s.id) else {
                continue;
            };
            let boundary = rule.boundary;
            if boundary <= w {
                state.released.insert(s.id.clone(), boundary);
                state
                    .boundaries
                    .entry(s.metro.clone())
                    .and_modify(|b| *b = (*b).max(boundary))
                    .or_insert(boundary);
            } else {
                state.released.remove(&s.id);
            }
        }
        let boundaries: BTreeMap<String, i64> = state
            .boundaries
            .iter()
            .filter(|entry| *entry.1 <= w)
            .map(|(m, &b)| (m.clone(), b))
            .collect();
        let cands = self.candidates_at(w, &boundaries).await?;
        // Open Alerts and incidents are judged present on unrestarted data;
        // the boundary applies only to new firings, incident opening/onset.
        let present_cands = if boundaries.is_empty() {
            cands.clone()
        } else {
            self.candidates_at(w, &BTreeMap::new()).await?
        };

        let silenced = |metro: &str| {
            silences.iter().any(|s| {
                s.metro == metro
                    && s.is_silencing_window(w)
                    && state.released.get(&s.id).is_none_or(|r| w < *r)
            })
        };

        let mut events: Vec<Event> = Vec::new();
        // Forget subjects that have not fired for a whole flap window.
        let flap_from = w - i64::from(cfg.flap_window_windows) * WINDOW_SECS;
        state
            .fired
            .retain(|_, v| v.last().is_some_and(|t| *t > flap_from));

        // Which open Alerts are still present. Either data set counts: the
        // unrestarted span keeps already-open Alerts during a boundary, and
        // the restarted span can show loss just over the limit that the
        // longer span still dilutes.
        for a in &mut state.open {
            let found = present_cands
                .iter()
                .find(|c| c.subject == a.alert.subject)
                .or_else(|| cands.iter().find(|c| c.subject == a.alert.subject));
            match found {
                Some(c) => {
                    a.alert.good = 0;
                    a.members = c.members.clone();
                    a.alert.title = c.title.clone();
                    a.current_severity = Some(c.severity);
                    a.impaired = c.impaired.clone();
                    a.path_meta = c.path_meta.clone();
                    a.host_suspect = c.host_suspect;
                    a.one_way = c.one_way;
                }
                None => a.alert.good += 1,
            }
        }

        // Fire.
        let covered_by_present_open = |c: &Candidate, open: &[Stored]| {
            !boundaries.is_empty()
                && !c.members.is_empty()
                && open.iter().any(|a| {
                    a.alert.good == 0
                        && a.alert.kind == c.kind
                        && a.family == c.family
                        && a.protocol == c.protocol
                        && a.alert.subject != c.subject
                        && c.members.iter().all(|m| a.members.contains(m))
                })
        };
        for c in &cands {
            if state.open.iter().any(|a| a.alert.subject == c.subject)
                || c.run < c.required
                || c.subjects.iter().any(|m| silenced(m))
                || covered_by_present_open(c, &state.open)
            {
                continue;
            }
            let run = if c.run as usize >= TIMELINE_WINDOWS {
                self.extended_run(c, w, &boundaries).await?
            } else {
                c.run
            };
            let started = w - (i64::from(run) - 1) * WINDOW_SECS;
            // Flap damping: how often has this subject fired lately?
            let history = state.fired.entry(c.subject.clone()).or_default();
            history.retain(|t| *t > w - i64::from(cfg.flap_window_windows) * WINDOW_SECS);
            history.push(w);
            let fires = history.len() as u32;
            let flapping = cfg.flap_after_fires > 0 && fires >= cfg.flap_after_fires;
            let alert = OpenAlert {
                id: format!("{}@{started}", c.subject),
                subject: c.subject.clone(),
                kind: c.kind,
                severity: c.severity,
                title: c.title.clone(),
                mesh: c.show_mesh.then(|| fam(c.family).to_string()),
                protocol: c.show_mesh.then(|| proto(c.protocol).to_string()),
                probe: c.probe.clone(),
                pair: c.pair.clone(),
                started,
                good: 0,
                fires,
                flapping,
            };
            let stored = Stored {
                alert,
                members: c.members.clone(),
                subjects: c.subjects.clone(),
                problem_id: c.problem_id.clone(),
                sent: BTreeMap::new(),
                family: c.family,
                protocol: c.protocol,
                impaired: c.impaired.clone(),
                path_meta: c.path_meta.clone(),
                current_severity: Some(c.severity),
                host_suspect: c.host_suspect,
                one_way: c.one_way,
                quiet: false,
            };
            events.push(Event::Fire(state.open.len()));
            state.open.push(stored);
        }

        // Resolve: superseded by an Alert that is present and shares what
        // it covered, or recovered after enough good Windows.
        let mut resolved: Vec<(usize, String)> = Vec::new();
        for (i, a) in state.open.iter().enumerate() {
            if a.alert.good == 0 {
                continue;
            }
            let resolve_after = match (a.alert.kind, a.alert.flapping) {
                (_, true) => cfg.flap_resolve_after_windows,
                (AlertKind::ProbeLost, false) => 1,
                (AlertKind::Network, false) => cfg.resolve_after_windows,
            };
            let successor = state.open.iter().find(|b| {
                b.alert.good == 0
                    && b.alert.kind == a.alert.kind
                    && b.alert.id != a.alert.id
                    && b.members.iter().any(|m| a.members.contains(m))
            });
            if let Some(b) = successor {
                resolved.push((i, format!("superseded by {}", b.alert.title_short())));
            } else if a.alert.good >= resolve_after {
                resolved.push((i, "recovered".to_string()));
            }
        }

        // One fault seen in several protocols is one message. The first
        // protocol of `alerts.protocols` speaks; another's Alert on the same
        // Pairs stays quiet, and speaks up if the first resolves before it.
        let order = |p: Protocol| {
            let at = cfg.protocols.iter().position(|q| *q == p);
            at.unwrap_or(cfg.protocols.len())
        };
        events.sort_by_key(|e| match e {
            Event::Fire(i) => order(state.open[*i].protocol),
            Event::Repeat(..) => usize::MAX,
        });
        let resolving: HashSet<usize> = resolved.iter().map(|(i, _)| *i).collect();
        let told = |open: &[Stored], i: usize| {
            open.iter()
                .enumerate()
                .any(|(j, b)| j != i && !resolving.contains(&j) && open[i].told_by(b))
        };
        for e in &events {
            if let Event::Fire(i) = e {
                state.open[*i].quiet = true;
            }
        }
        events.retain(|e| {
            let Event::Fire(i) = e else { return true };
            let quiet = told(&state.open, *i);
            state.open[*i].quiet = quiet;
            !quiet
        });
        for i in 0..state.open.len() {
            let a = &state.open[i];
            if a.quiet
                && a.alert.good == 0
                && !resolving.contains(&i)
                && !a.subjects.iter().any(|m| silenced(m))
                && !told(&state.open, i)
            {
                state.open[i].quiet = false;
                events.push(Event::Fire(i));
            }
        }

        // Repeats. While N > 1 individual notifications are held as the
        // audit trail, so queuing their repeats would only pile up rows to
        // deliver if N is later lowered to 1.
        if threshold <= 1 {
            for (i, a) in state.open.iter().enumerate() {
                if a.alert.good != 0 || a.members.is_empty() {
                    continue;
                }
                if a.subjects.iter().any(|m| silenced(m)) {
                    continue;
                }
                for hook in &cfg.webhooks {
                    let Some(every) = hook
                        .repeat_every
                        .as_deref()
                        .and_then(|r| parse_duration(r).ok())
                    else {
                        continue;
                    };
                    if let Some(&last) = a.sent.get(&hook.name)
                        && now - last >= every
                        && !events
                            .iter()
                            .any(|e| matches!(e, Event::Fire(j) if *j == i))
                    {
                        events.push(Event::Repeat(i, hook.name.clone()));
                    }
                }
            }
        }

        // Turn events and resolutions into messages.
        let mut out = Vec::new();
        for e in events {
            match e {
                Event::Fire(i) => {
                    let attached = self.alert_traces(&state.open[i]).await;
                    let a = &mut state.open[i];
                    for hook in &cfg.webhooks {
                        if accepts(hook, &a.alert) {
                            out.push(delivery(cfg, hook, a, "firing", None, false, w, &attached));
                            a.sent.insert(hook.name.clone(), now);
                        }
                    }
                }
                Event::Repeat(i, name) => {
                    let attached = self.alert_traces(&state.open[i]).await;
                    let a = &mut state.open[i];
                    if let Some(hook) = cfg.webhook(&name) {
                        out.push(delivery(cfg, hook, a, "firing", None, true, w, &attached));
                        a.sent.insert(name, now);
                    }
                }
            }
        }
        for (i, why) in &resolved {
            let a = &state.open[*i];
            if a.quiet {
                continue;
            }
            for hook in &cfg.webhooks {
                if accepts(hook, &a.alert) {
                    out.push(delivery(
                        cfg,
                        hook,
                        a,
                        "resolved",
                        Some(why.clone()),
                        false,
                        w + WINDOW_SECS,
                        &[],
                    ));
                }
            }
        }
        let gone: HashSet<usize> = resolved.iter().map(|(i, _)| *i).collect();
        let mut i = 0;
        state.open.retain(|_| {
            i += 1;
            !gone.contains(&(i - 1))
        });
        let pooled = self.low_loss_paths(w, threshold, &boundaries).await;
        let present_pooled = if boundaries.is_empty() {
            pooled.clone()
        } else {
            self.low_loss_paths(w, threshold, &BTreeMap::new()).await
        };
        let incidents = self.judge_incidents(
            w,
            now,
            state,
            silences,
            threshold,
            cfg,
            &cands,
            &present_cands,
            &pooled,
            &present_pooled,
        );
        out.extend(incidents.messages);
        Ok(Judged {
            messages: out,
            traces: incidents.traces,
        })
    }

    /// The paths losing more than `red_loss_pct` over the last
    /// `alerts.incident_loss_windows` Windows with their protocols, Meshes
    /// and directions added together (ADR-0019). Each Pair's own span needs
    /// up to 15 Windows to say the same of low loss. Only TCP and STAMP:
    /// ICMP loss is weighed differently and Payload has too few Pings.
    async fn low_loss_paths(
        &self,
        w: i64,
        threshold: u32,
        boundaries: &BTreeMap<String, i64>,
    ) -> Vec<PooledLoss> {
        let cfg = &self.inner.config.alerts;
        if threshold < BREADTH_CONFIRMS || cfg.incident_loss_windows == 0 {
            return Vec::new();
        }
        let protocols: Vec<Protocol> = cfg
            .protocols
            .iter()
            .copied()
            .filter(|p| matches!(p, Protocol::Tcp | Protocol::Stamp))
            .collect();
        let t = &self.inner.config.thresholds;
        let first = w - (i64::from(cfg.incident_loss_windows) - 1) * WINDOW_SECS;
        let normal = match self
            .inner
            .store
            .pooled_loss(&protocols, first, w, t.red_loss_pct, t.loss_min_pings)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                // Red paths still open incidents without it.
                eprintln!("pingmesh controller: reading low loss for Metro incidents: {e:#}");
                Vec::new()
            }
        };
        let affected: HashSet<String> = boundaries
            .iter()
            .filter(|entry| {
                let b = *entry.1;
                b > first && b <= w
            })
            .map(|(m, _)| m.clone())
            .collect();
        if affected.is_empty() {
            return normal;
        }
        // Keep normal paths not touching a recently released Metro, and
        // recompute those that do with Windows before the boundary excluded.
        let touches_affected = |a: &str, b: &str| affected.contains(a) || affected.contains(b);
        let metros: Vec<String> = affected.iter().cloned().collect();
        let rows = match self
            .inner
            .store
            .pooled_loss_rows_for_metros(&protocols, first, w, &metros)
            .await
        {
            Ok(rows) => rows,
            // A failed bounded read must not silently re-use pre-boundary
            // pooled loss for the released Metro's paths.
            Err(e) => {
                eprintln!("pingmesh controller: reading bounded low loss: {e:#}");
                return normal
                    .into_iter()
                    .filter(|p| !touches_affected(&p.a, &p.b))
                    .collect();
            }
        };
        let mut out: Vec<PooledLoss> = normal
            .into_iter()
            .filter(|p| !touches_affected(&p.a, &p.b))
            .collect();

        struct Acc {
            sent: u64,
            lost: u64,
            last_lost: i64,
            families: BTreeSet<String>,
            protocols: BTreeSet<String>,
            directions: BTreeSet<String>,
        }
        let mut grouped: BTreeMap<(String, String), Acc> = BTreeMap::new();
        for row in rows {
            let (a, b) = if row.source <= row.destination {
                (row.source.clone(), row.destination.clone())
            } else {
                (row.destination.clone(), row.source.clone())
            };
            let bound = [
                boundaries.get(&row.source).copied(),
                boundaries.get(&row.destination).copied(),
            ]
            .into_iter()
            .flatten()
            .max()
            .unwrap_or(first)
            .max(first);
            if row.start < bound {
                continue;
            }
            let acc = grouped.entry((a, b)).or_insert_with(|| Acc {
                sent: 0,
                lost: 0,
                last_lost: i64::MIN,
                families: BTreeSet::new(),
                protocols: BTreeSet::new(),
                directions: BTreeSet::new(),
            });
            let lost = u64::from(row.sent.saturating_sub(row.answered.min(row.sent)));
            acc.sent += u64::from(row.sent);
            acc.lost += lost;
            if lost > 0 {
                acc.last_lost = acc.last_lost.max(row.start);
                acc.families.insert(row.family);
                acc.protocols.insert(row.protocol);
                acc.directions.insert(format!("{}>{}", row.source, row.destination));
            }
        }
        for ((a, b), acc) in grouped {
            // loss_min_pings still applies to the truncated pooled span: a
            // broad first post-boundary Window with TCP+STAMP, both families
            // and both directions has about 480 Pings per path and qualifies,
            // while a thin sample under 300 Pings does not.
            if acc.sent == 0
                || acc.sent < u64::from(t.loss_min_pings)
                || acc.last_lost != w
                || (acc.lost as f64) * 100.0
                    <= t.red_loss_pct * acc.sent as f64
            {
                continue;
            }
            out.push(PooledLoss {
                a,
                b,
                sent_sum: acc.sent,
                lost_sum: acc.lost,
                families: acc.families.into_iter().collect(),
                protocols: acc.protocols.into_iter().collect(),
                directions: acc.directions.into_iter().collect(),
            });
        }
        out.sort_by(|x, y| (&x.a, &x.b).cmp(&(&y.a, &y.b)));
        out
    }
}

/// What judging one Window produced.
#[derive(Default)]
struct Judged {
    messages: Vec<NewDelivery>,
    /// The worst paths of the Metro incidents it opened, to trace.
    traces: Vec<LossPath>,
}

/// What one present open Alert contributes to Metro incident counting.
#[derive(Clone)]
struct PresentInfo {
    paths: BTreeSet<String>,
    problem_id: String,
    family: Family,
    protocol: Protocol,
    probe: Option<String>,
    host_suspect: bool,
}

struct PathMeta {
    severity: AlertSeverity,
    loss_pct: Option<f64>,
    families: BTreeSet<String>,
    /// Data-derived trailing red/unreachable Windows, max across the Alerts,
    /// candidates and Pairs merged into this path (ADR-0020).
    run: u32,
    /// Union of causes across those sources; `None` is unknown.
    cause: Option<PathCause>,
    /// Directed Pairs (`source>destination`) that are red or unreachable.
    directions: BTreeSet<String>,
    protocols: BTreeSet<String>,
    /// It counts for pooled low loss alone: no Pair of it is red.
    low_loss: bool,
}

fn families_label(families: &[String]) -> String {
    let mut v: Vec<&str> = families.iter().map(String::as_str).collect();
    v.sort_unstable();
    v.dedup();
    let names: Vec<&str> = v
        .iter()
        .map(|f| match *f {
            "ipv4" => "IPv4",
            "ipv6" => "IPv6",
            _ => "?",
        })
        .collect();
    if names.is_empty() {
        "unknown".into()
    } else {
        names.join("+")
    }
}

fn incident_title(metro: &str, paths: usize, total: u32, families: &[String]) -> String {
    format!(
        "{metro}: {paths} of {total} paths impaired ({})",
        families_label(families)
    )
}

fn incident_check(
    metro: &str,
    paths: &[String],
    present: &[PresentInfo],
    current: &BTreeMap<String, PathMeta>,
) -> Option<String> {
    let mut probe_sick = false;
    let mut host = false;
    for info in present {
        let overlaps = info
            .paths
            .iter()
            .any(|p| paths.contains(p) && path_involves(p, metro));
        if !overlaps {
            continue;
        }
        // Only an Alert about this Metro may name its host or Probe; a peer's
        // Host-suspect or sick-Probe Alert sharing a path does not.
        if info.probe.as_deref() == Some(metro) {
            if info.host_suspect {
                host = true;
            }
            if info.problem_id.starts_with("probe:") {
                probe_sick = true;
            }
        }
    }
    if host {
        return Some(format!(
            "Check {metro}'s host first (Host-suspect); its outbound Pairs are affected"
        ));
    }
    if probe_sick {
        return Some(format!(
            "Check Probe {metro} and its uplink first; most of its paths are affected"
        ));
    }
    let mut both = 0usize;
    let mut out_only = 0usize;
    let mut in_only = 0usize;
    for p in paths {
        if !path_involves(p, metro) {
            continue;
        }
        let Some(meta) = current.get(p) else {
            continue;
        };
        let mut outbound = false;
        let mut inbound = false;
        for d in &meta.directions {
            if let Some((s, t)) = d.split_once('>') {
                if s == metro {
                    outbound = true;
                } else if t == metro {
                    inbound = true;
                }
            }
        }
        match (outbound, inbound) {
            (true, true) => both += 1,
            (true, false) => out_only += 1,
            (false, true) => in_only += 1,
            (false, false) => {}
        }
    }
    let total = both + out_only + in_only;
    if total == 0 {
        return None;
    }
    if both == total {
        Some(format!(
            "Paths are impaired in both directions; check Probe {metro} and its uplink"
        ))
    } else if in_only == total {
        Some(format!(
            "Paths are impaired inbound only; check the peers' path to {metro}"
        ))
    } else if out_only == total {
        Some(format!(
            "Paths are impaired outbound only; check {metro}'s path to its peers"
        ))
    } else {
        Some(format!(
            "Paths are impaired in mixed directions (outbound only {out_only}, inbound only {in_only}, both {both}); check Probe {metro} and its uplink"
        ))
    }
}

/// Ranks one path by severity, then loss percentage (worst first); falls
/// back to the current Window's candidate metadata for silenced paths.
fn path_rank(
    p: &str,
    current: &BTreeMap<String, PathMeta>,
    cands: &[Candidate],
) -> (AlertSeverity, f64) {
    if let Some(m) = current.get(p) {
        return (m.severity, m.loss_pct.unwrap_or(f64::NEG_INFINITY));
    }
    let mut best = (AlertSeverity::Red, f64::NEG_INFINITY);
    for c in cands {
        if let Some(d) = c.path_meta.get(p) {
            let loss = d.loss_pct.unwrap_or(f64::NEG_INFINITY);
            if d.severity > best.0 || (d.severity == best.0 && loss > best.1) {
                best = (d.severity, loss);
            }
        }
    }
    best
}

fn sort_worst_paths(
    paths: &mut [String],
    current: &BTreeMap<String, PathMeta>,
    cands: &[Candidate],
) {
    paths.sort_by(|a, b| {
        let (sa, la) = path_rank(a, current, cands);
        let (sb, lb) = path_rank(b, current, cands);
        sb.cmp(&sa)
            .then_with(|| lb.total_cmp(&la))
            .then_with(|| a.cmp(b))
    });
}

/// Whether a present collapsed (`widespread`/`lost:fleet`) or lost-Probe
/// Alert covers this incident's Metro, so the incident is held rather than
/// reported as recovered.
fn covered_by_collapse(
    open: &[Stored],
    metro: &str,
    incident_paths: &[String],
    silenced: &impl Fn(&str) -> bool,
) -> bool {
    for a in open {
        if a.alert.good != 0 || a.subjects.iter().any(|m| silenced(m)) {
            continue;
        }
        match a.alert.kind {
            AlertKind::ProbeLost => {
                if a.collapsed() {
                    if a.members.iter().any(|m| m == metro) {
                        return true;
                    }
                } else if a.alert.probe.as_deref() == Some(metro) {
                    return true;
                }
            }
            AlertKind::Network if a.collapsed() => {
                let overlaps = a.members.iter().filter_map(|m| member_path(m)).any(|p| {
                    path_involves(&p, metro)
                        && (incident_paths.is_empty() || incident_paths.contains(&p))
                });
                if overlaps {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Adds the paths of present (unrestarted) non-collapsed network Alerts.
fn add_open_alert_paths(
    current: &mut BTreeMap<String, PathMeta>,
    present: &mut Vec<PresentInfo>,
    open: &[Stored],
    silenced: &impl Fn(&str) -> bool,
) {
    for a in open {
        if a.alert.good != 0
            || a.collapsed()
            || a.alert.kind != AlertKind::Network
            || a.subjects.iter().any(|m| silenced(m))
        {
            continue;
        }
        let paths: BTreeSet<String> = stored_impaired_paths(a)
            .into_iter()
            .filter(|p| path_metros(p).is_none_or(|(x, y)| !silenced(x) && !silenced(y)))
            .collect();
        if paths.is_empty() {
            continue;
        }
        let alert_severity = a.current_severity.unwrap_or(a.alert.severity);
        for p in &paths {
            let detail = a.path_meta.get(p);
            let severity = detail.map_or(alert_severity, |d| d.severity);
            let loss_pct = detail.and_then(|d| d.loss_pct);
            let directions: BTreeSet<String> = if let Some(d) = detail {
                d.directions.clone()
            } else if let (Some(pair), Some(one_way)) = (&a.alert.pair, a.one_way)
                && path_key(&pair.source, &pair.destination) == *p
            {
                // Old persisted state: recover direction from the Pair.
                let mut set = BTreeSet::new();
                set.insert(format!("{}>{}", pair.source, pair.destination));
                if !one_way {
                    set.insert(format!("{}>{}", pair.destination, pair.source));
                }
                set
            } else {
                BTreeSet::new()
            };
            let run = detail.map_or(0, |d| d.run);
            let cause = detail.and_then(|d| d.cause);
            let meta = current.entry(p.clone()).or_insert_with(|| PathMeta {
                severity,
                loss_pct,
                families: BTreeSet::new(),
                run,
                cause,
                directions: BTreeSet::new(),
                protocols: BTreeSet::new(),
                low_loss: false,
            });
            meta.protocols.insert(proto(a.protocol).to_string());
            if severity > meta.severity {
                meta.severity = severity;
                meta.loss_pct = loss_pct;
            } else if severity == meta.severity {
                meta.loss_pct = match (meta.loss_pct, loss_pct) {
                    (Some(old), Some(new)) => Some(old.max(new)),
                    (None, new) => new,
                    (old, None) => old,
                };
            }
            meta.families.insert(fam(a.family).to_string());
            meta.run = meta.run.max(run);
            PathCause::merge_into(&mut meta.cause, cause);
            meta.directions.extend(directions);
        }
        present.push(PresentInfo {
            paths,
            problem_id: a.problem_id.clone(),
            family: a.family,
            protocol: a.protocol,
            probe: a.alert.probe.clone(),
            host_suspect: a.host_suspect,
        });
    }
}

/// Adds network candidates' impaired paths and metadata.
fn add_candidate_paths(
    current: &mut BTreeMap<String, PathMeta>,
    present: &mut Vec<PresentInfo>,
    open: &[Stored],
    cands: &[Candidate],
    silenced: &impl Fn(&str) -> bool,
    free: &impl Fn(&str) -> bool,
    skip_open_subjects: bool,
) {
    for c in cands {
        if c.kind != AlertKind::Network
            || c.subjects.iter().any(|m| silenced(m))
            || (skip_open_subjects
                && open
                    .iter()
                    .any(|a| a.alert.good == 0 && a.alert.subject == c.subject))
        {
            continue;
        }
        let paths: BTreeSet<String> = c.impaired.iter().filter(|p| free(p)).cloned().collect();
        for p in &paths {
            let Some(d) = c.path_meta.get(p) else {
                continue;
            };
            let meta = current.entry(p.clone()).or_insert_with(|| PathMeta {
                severity: d.severity,
                loss_pct: d.loss_pct,
                families: BTreeSet::new(),
                run: d.run,
                cause: d.cause,
                directions: BTreeSet::new(),
                protocols: BTreeSet::new(),
                low_loss: false,
            });
            if d.severity > meta.severity {
                meta.severity = d.severity;
                meta.loss_pct = d.loss_pct;
            } else if d.severity == meta.severity {
                meta.loss_pct = match (meta.loss_pct, d.loss_pct) {
                    (Some(old), Some(new)) => Some(old.max(new)),
                    (old, new) => old.or(new),
                };
            }
            meta.run = meta.run.max(d.run);
            PathCause::merge_into(&mut meta.cause, d.cause);
            meta.families.insert(fam(c.family).to_string());
            meta.protocols.insert(proto(c.protocol).to_string());
            meta.directions.extend(d.directions.iter().cloned());
        }
        if !paths.is_empty() {
            present.push(PresentInfo {
                paths,
                problem_id: c.problem_id.clone(),
                family: c.family,
                protocol: c.protocol,
                probe: c.probe.clone(),
                host_suspect: c.host_suspect,
            });
        }
    }
}

/// Adds pooled-low-loss paths, merging the loss cause into already-red paths.
fn add_pooled_paths(
    current: &mut BTreeMap<String, PathMeta>,
    pooled: &[PooledLoss],
    free: &impl Fn(&str) -> bool,
) {
    for l in pooled {
        let p = path_key(&l.a, &l.b);
        if !free(&p) {
            continue;
        }
        if let Some(meta) = current.get_mut(&p) {
            // The path is already genuinely red: pooled loss adds the
            // loss cause to a known cause union, but does not make it
            // low-loss-only. An unknown (legacy) cause stays unknown.
            merge_pooled_loss_cause(meta);
        } else {
            current.insert(
                p,
                PathMeta {
                    severity: AlertSeverity::Red,
                    loss_pct: Some(l.lost_sum as f64 * 100.0 / l.sent_sum.max(1) as f64),
                    families: l.families.iter().cloned().collect(),
                    run: 0,
                    cause: Some(PathCause {
                        latency: false,
                        loss: true,
                        unreachable: false,
                    }),
                    directions: l.directions.iter().cloned().collect(),
                    protocols: l.protocols.iter().cloned().collect(),
                    low_loss: true,
                },
            );
        }
    }
}

/// Adds present, non-collapsed open Alerts' paths to a restarted map, but
/// only paths that are still red in the restarted data (so pre-boundary
/// paths cannot open a new incident or distort its onset).
fn add_confirmed_open_alert_paths(
    current: &mut BTreeMap<String, PathMeta>,
    present: &mut Vec<PresentInfo>,
    open: &[Stored],
    restarted: &BTreeMap<String, PathMeta>,
    silenced: &impl Fn(&str) -> bool,
) {
    let mut confirmed: BTreeMap<String, PathMeta> = BTreeMap::new();
    let mut confirmed_present: Vec<PresentInfo> = Vec::new();
    add_open_alert_paths(&mut confirmed, &mut confirmed_present, open, silenced);
    for (path, mut meta) in confirmed {
        let Some(restarted_meta) = restarted.get(&path) else {
            continue;
        };
        // Keep the confirmed Alert's severity/family/protocol/cause, but the
        // restarted run so the new incident's onset stays at the boundary.
        meta.run = restarted_meta.run;
        current.insert(path, meta);
    }
    for mut info in confirmed_present {
        info.paths.retain(|p| current.contains_key(p));
        if !info.paths.is_empty() {
            present.push(info);
        }
    }
}

/// Attribution of current paths to Metro incidents, keeping open incidents'
/// paths at their current Metro first.
fn attribute_paths(
    current: &BTreeMap<String, PathMeta>,
    incidents: &[Incident],
    threshold: u32,
) -> BTreeMap<String, String> {
    let mut owner: BTreeMap<String, String> = BTreeMap::new();
    for inc in incidents {
        let at_metro = current
            .keys()
            .filter(|p| path_involves(p, &inc.metro))
            .count();
        if at_metro < threshold as usize {
            continue;
        }
        for p in &inc.paths {
            if current.contains_key(p) && path_involves(p, &inc.metro) {
                owner.entry(p.clone()).or_insert_with(|| inc.metro.clone());
            }
        }
    }
    let mut remaining: BTreeSet<String> = current
        .keys()
        .filter(|p| !owner.contains_key(*p))
        .cloned()
        .collect();
    let mut processed: BTreeSet<String> = BTreeSet::new();
    loop {
        let mut counts: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (p, m) in &owner {
            if !processed.contains(m) {
                counts.entry(m.clone()).or_default().insert(p.clone());
            }
        }
        for p in &remaining {
            if let Some((a, b)) = path_metros(p) {
                for m in [a, b] {
                    if !processed.contains(m) {
                        counts.entry(m.to_string()).or_default().insert(p.clone());
                    }
                }
            }
        }
        let mut best: Option<String> = None;
        let mut best_n = 0usize;
        for (m, paths) in counts {
            if paths.len() >= threshold as usize && paths.len() > best_n {
                best_n = paths.len();
                best = Some(m);
            }
        }
        let Some(metro) = best else { break };
        processed.insert(metro.clone());
        let claim: Vec<String> = remaining
            .iter()
            .filter(|p| path_involves(p, &metro))
            .cloned()
            .collect();
        for p in claim {
            remaining.remove(&p);
            owner.insert(p, metro.clone());
        }
    }
    owner
}

impl Controller {
    /// Updates Metro incidents for one Window and returns their queued
    /// messages. Counts distinct unordered impaired paths at a Metro across
    /// address families and directions, excludes yellow, recovering Alerts
    /// (`good > 0`), and any path touching a silenced Metro (including paths
    /// expanded from a sick-Probe or Host-suspect Alert), attributes each path
    /// once to the Metro with the most paths, and keeps an open incident's
    /// attribution stable (ADR-0018).
    #[allow(clippy::too_many_arguments)]
    fn judge_incidents(
        &self,
        w: i64,
        now: i64,
        state: &mut AlertState,
        silences: &[Silence],
        threshold: u32,
        cfg: &crate::config::AlertsConfig,
        cands: &[Candidate],
        present_cands: &[Candidate],
        pooled: &[PooledLoss],
        present_pooled: &[PooledLoss],
    ) -> Judged {
        let released = state.released.clone();
        let silenced = |metro: &str| {
            silences.iter().any(|s| {
                s.metro == metro
                    && s.is_silencing_window(w)
                    && released.get(&s.id).is_none_or(|r| w < *r)
            })
        };
        let mut out = Vec::new();
        let mut traces = Vec::new();
        let window_total = present_cands
            .iter()
            .map(|c| c.total_paths)
            .filter(|n| *n > 0)
            .max()
            // No Pair is bad on its own: only pooled low loss counts.
            .unwrap_or_else(|| self.probes().len().saturating_sub(1) as u32);

        if threshold <= 1 {
            // N = 1 is the old individual-notification behaviour. Any
            // incident left from an earlier higher N closes cleanly.
            let incidents = std::mem::take(&mut state.incidents);
            let resolved_at = w + WINDOW_SECS;
            for inc in incidents {
                state
                    .last_resolved_at
                    .entry(inc.metro.clone())
                    .and_modify(|t| *t = (*t).max(resolved_at))
                    .or_insert(resolved_at);
                let still: Vec<String> = inc
                    .paths
                    .iter()
                    .take(3)
                    .map(|p| path_display(p, &inc.metro))
                    .collect();
                let still_more = inc.paths.len().saturating_sub(still.len()) as u32;
                for hook in &cfg.webhooks {
                    if accepts(hook, &inc.alert) {
                        out.push(incident_delivery(
                            cfg,
                            hook,
                            &inc,
                            "resolved",
                            Some("threshold lowered to 1".into()),
                            false,
                            w + WINDOW_SECS,
                            None,
                            still.clone(),
                            still_more,
                        ));
                    }
                }
            }
            return Judged {
                messages: out,
                traces,
            };
        }

        // Present non-collapsed network Alerts, excluding silenced ones and
        // filtering expanded paths so none touches a silenced Metro. This
        // map is unrestarted: it judges whether already open Alerts and
        // incidents are still present.
        let mut current: BTreeMap<String, PathMeta> = BTreeMap::new();
        let mut present: Vec<PresentInfo> = Vec::new();
        add_open_alert_paths(&mut current, &mut present, &state.open, &silenced);

        // A Silence set after this Window began does not cover it, but
        // planned work it announces must not page through this shortcut.
        let silenced_breadth = |metro: &str| {
            silenced(metro)
                || silences.iter().any(|s| {
                    s.metro == metro
                        && s.from <= now
                        && s.is_active_at(now)
                        && !released.contains_key(&s.id)
                })
        };
        let free_breadth = |p: &str| {
            path_metros(p).is_none_or(|(x, y)| !silenced_breadth(x) && !silenced_breadth(y))
        };

        // With a threshold high enough to be its own confirmation, count the
        // Pairs that are red now without waiting for their own Alerts, and
        // the paths with low loss no single Pair shows yet. Not while a
        // widespread or fleet-wide Problem stands: that is its own Alert.
        if threshold >= BREADTH_CONFIRMS && !present_cands.iter().any(|c| c.collapsed) {
            add_candidate_paths(
                &mut current,
                &mut present,
                &state.open,
                present_cands,
                &silenced_breadth,
                &free_breadth,
                true,
            );
            add_pooled_paths(&mut current, present_pooled, &free_breadth);
        }

        // Restarted data, used only to open NEW incidents and date their
        // onset. Paths present only before the release boundary do not open
        // a new incident. Its red paths are the candidates' paths without
        // any collapsed shortcut; confirmed open Alerts below use only
        // these as the still-red limit.
        let mut restarted_paths: BTreeMap<String, PathMeta> = BTreeMap::new();
        let mut restarted_present: Vec<PresentInfo> = Vec::new();
        add_candidate_paths(
            &mut restarted_paths,
            &mut restarted_present,
            &[],
            cands,
            &silenced_breadth,
            &free_breadth,
            false,
        );
        let mut current_new: BTreeMap<String, PathMeta> = BTreeMap::new();
        let mut present_new: Vec<PresentInfo> = Vec::new();
        if threshold >= BREADTH_CONFIRMS
            && !cands.iter().chain(present_cands).any(|c| c.collapsed)
        {
            // N >= 5 confirms its own breadth: unconfirmed candidates and
            // pooled loss may open an incident unless a collapsed
            // widespread/lost:fleet candidate stands.
            current_new = restarted_paths;
            present_new = restarted_present;
            add_pooled_paths(&mut current_new, pooled, &free_breadth);
        } else {
            // Collapsed breadth skips the unconfirmed candidates and pooled
            // loss; below N only confirmed Alerts count at all. Present,
            // non-collapsed open Alerts always count toward a NEW incident,
            // limited to paths still red in the restarted data.
            add_confirmed_open_alert_paths(
                &mut current_new,
                &mut present_new,
                &state.open,
                &restarted_paths,
                &silenced,
            );
        }

        // Start from the paths open incidents still own (only while they
        // still have at least N candidate paths), so attribution does not
        // jump between Metros from one Window to the next. A fading
        // incident must not keep another Metro below N.
        let owner = attribute_paths(&current, &state.incidents, threshold);
        // A path already owned by an existing incident must not also count
        // toward a different NEW incident through the restarted map.
        let existing_metros: BTreeSet<String> =
            state.incidents.iter().map(|i| i.metro.clone()).collect();
        current_new.retain(|p, _| !owner.get(p).is_some_and(|m| existing_metros.contains(m)));
        for info in &mut present_new {
            info.paths.retain(|p| current_new.contains_key(p));
        }
        present_new.retain(|info| !info.paths.is_empty());
        let owner_new = attribute_paths(&current_new, &state.incidents, threshold);

        let paths_for = |owner: &BTreeMap<String, String>, metro: &str| -> Vec<String> {
            owner
                .iter()
                .filter(|(_, m)| m.as_str() == metro)
                .map(|(p, _)| p.clone())
                .collect()
        };

        let candidate_paths_at = |metro: &str| -> BTreeSet<String> {
            let mut set = BTreeSet::new();
            for c in present_cands {
                if c.kind == AlertKind::Network && !c.collapsed {
                    for p in &c.impaired {
                        if path_involves(p, metro)
                            && path_metros(p).is_none_or(|(x, y)| !silenced(x) && !silenced(y))
                        {
                            set.insert(p.clone());
                        }
                    }
                }
            }
            set
        };

        let open = &state.open;
        let mut incidents = std::mem::take(&mut state.incidents);
        let mut existing: BTreeSet<String> = BTreeSet::new();
        let mut keep: Vec<Incident> = Vec::new();
        for mut inc in incidents.drain(..) {
            existing.insert(inc.metro.clone());
            // A silenced Metro, or a present collapsed/lost-Probe Alert
            // covering its paths, holds the incident unchanged without
            // sending, escalating or resolving anything.
            if silenced(&inc.metro) || covered_by_collapse(open, &inc.metro, &inc.paths, &silenced)
            {
                inc.alert.good = 0;
                keep.push(inc);
                continue;
            }
            let mut assigned = paths_for(&owner, &inc.metro);
            sort_worst_paths(&mut assigned, &current, present_cands);
            let old_severity = inc.alert.severity;
            let families: BTreeSet<String> = assigned
                .iter()
                .filter_map(|p| current.get(p))
                .flat_map(|m| m.families.iter().cloned())
                .collect();
            if !families.is_empty() {
                inc.families = families.into_iter().collect();
                inc.protocols = protocols_of(&assigned, &current);
            }
            inc.low_loss_paths = low_loss_of(&assigned, &current);
            let (latency_paths, loss_paths, unreachable_paths) =
                cause_counts(&assigned, &current);
            inc.latency_paths = latency_paths;
            inc.loss_paths = loss_paths;
            inc.unreachable_paths = unreachable_paths;
            inc.total_paths = if window_total > 0 {
                window_total
            } else {
                inc.total_paths
            }
            .max(assigned.len() as u32);
            if let Some(sev) = assigned
                .iter()
                .filter_map(|p| current.get(p))
                .map(|m| m.severity)
                .max()
                && sev > inc.alert.severity
            {
                inc.alert.severity = sev;
            }
            inc.alert.title =
                incident_title(&inc.metro, assigned.len(), inc.total_paths, &inc.families);
            inc.paths = assigned.clone();
            inc.traced_paths = Some(
                self.inner
                    .traces
                    .traced_paths_count(&assigned, inc.alert.started, &inc.families),
            );

            if !inc.escalated
                && old_severity == AlertSeverity::Red
                && inc.alert.severity == AlertSeverity::Unreachable
            {
                inc.escalated = true;
                let check = incident_check(&inc.metro, &assigned, &present, &current);
                for hook in &cfg.webhooks {
                    if accepts(hook, &inc.alert) {
                        out.push(incident_delivery(
                            cfg,
                            hook,
                            &inc,
                            "firing",
                            None,
                            true,
                            w,
                            check.clone(),
                            Vec::new(),
                            0,
                        ));
                    }
                }
            }

            if assigned.len() >= threshold as usize {
                inc.alert.good = 0;
                keep.push(inc);
                continue;
            }
            inc.alert.good += 1;
            let resolve_after = if inc.alert.flapping {
                cfg.flap_resolve_after_windows
            } else {
                cfg.resolve_after_windows
            };
            if inc.alert.good >= resolve_after {
                let resolved_at = w + WINDOW_SECS;
                state
                    .last_resolved_at
                    .entry(inc.metro.clone())
                    .and_modify(|t| *t = (*t).max(resolved_at))
                    .or_insert(resolved_at);
                let mut still: BTreeSet<String> = assigned.iter().cloned().collect();
                still.extend(candidate_paths_at(&inc.metro));
                let mut still: Vec<String> = still.into_iter().collect();
                sort_worst_paths(&mut still, &current, cands);
                let reason = if still.is_empty() {
                    "recovered".to_string()
                } else {
                    format!(
                        "below N: {} path{} still impaired",
                        still.len(),
                        if still.len() == 1 { "" } else { "s" }
                    )
                };
                let listed: Vec<String> = still
                    .iter()
                    .take(3)
                    .map(|p| path_display(p, &inc.metro))
                    .collect();
                let still_more = still.len().saturating_sub(listed.len()) as u32;
                for hook in &cfg.webhooks {
                    if accepts(hook, &inc.alert) {
                        out.push(incident_delivery(
                            cfg,
                            hook,
                            &inc,
                            "resolved",
                            Some(reason.clone()),
                            false,
                            w + WINDOW_SECS,
                            None,
                            listed.clone(),
                            still_more,
                        ));
                    }
                }
            } else {
                keep.push(inc);
            }
        }

        // Open new incidents for Metros that now have at least N paths.
        let mut new_metros: BTreeSet<String> = owner_new.values().cloned().collect();
        for m in existing {
            new_metros.remove(&m);
        }
        // Currently open incident ids, for the deterministic collision suffix
        // (no unbounded used-id history; ADR-0020).
        let mut open_ids: BTreeSet<String> = keep.iter().map(|i| i.alert.id.clone()).collect();
        for metro in new_metros {
            let mut assigned = paths_for(&owner_new, &metro);
            if assigned.len() < threshold as usize {
                continue;
            }
            sort_worst_paths(&mut assigned, &current_new, cands);
            let severity = assigned
                .iter()
                .filter_map(|p| current_new.get(p))
                .map(|m| m.severity)
                .max()
                .unwrap_or(AlertSeverity::Red);
            let families: Vec<String> = assigned
                .iter()
                .filter_map(|p| current_new.get(p))
                .flat_map(|m| m.families.iter().cloned())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let started = incident_start(
                w,
                assigned
                    .iter()
                    .map(|p| current_new.get(p).map_or(0, |m| m.run)),
                threshold,
                state.last_resolved_at.get(&metro).copied(),
            );
            let total_paths = if window_total > 0 {
                window_total
            } else {
                assigned.len() as u32
            }
            .max(assigned.len() as u32);
            let (family, protocol) = present_new
                .iter()
                .find(|info| info.paths.iter().any(|p| assigned.contains(p)))
                .map(|info| (info.family, info.protocol))
                .unwrap_or((Family::Ipv4, Protocol::Tcp));
            let subject = format!("metro:{metro}");
            let history = state.fired.entry(subject.clone()).or_default();
            let flap_from = w - i64::from(cfg.flap_window_windows) * WINDOW_SECS;
            history.retain(|t| *t > flap_from);
            history.push(w);
            let fires = history.len() as u32;
            let flapping = cfg.flap_after_fires > 0 && fires >= cfg.flap_after_fires;
            let title = incident_title(&metro, assigned.len(), total_paths, &families);
            let id = unique_incident_id(&metro, started, w, &open_ids);
            open_ids.insert(id.clone());
            let (latency_paths, loss_paths, unreachable_paths) =
                cause_counts(&assigned, &current_new);
            let traced_paths = Some(
                self.inner
                    .traces
                    .traced_paths_count(&assigned, started, &families),
            );
            let alert = OpenAlert {
                id,
                subject,
                kind: AlertKind::Network,
                severity,
                title,
                mesh: None,
                protocol: None,
                probe: Some(metro.clone()),
                pair: None,
                started,
                good: 0,
                fires,
                flapping,
            };
            let inc = Incident {
                alert,
                metro: metro.clone(),
                paths: assigned.clone(),
                total_paths,
                families,
                protocols: protocols_of(&assigned, &current_new),
                low_loss_paths: low_loss_of(&assigned, &current_new),
                latency_paths,
                loss_paths,
                unreachable_paths,
                family,
                protocol,
                escalated: false,
                traced_paths,
            };
            for p in assigned.iter() {
                let (Some(peer), Some(meta)) = (path_peer(p, &metro), current_new.get(p)) else {
                    continue;
                };
                for (family, name) in [(Family::Ipv4, "ipv4"), (Family::Ipv6, "ipv6")] {
                    if meta.families.contains(name) {
                        traces.push(LossPath {
                            source: metro.clone(),
                            destination: peer.to_string(),
                            family,
                            loss_pct: meta.loss_pct.unwrap_or(0.0),
                        });
                    }
                }
            }
            let check = incident_check(&metro, &assigned, &present_new, &current_new);
            for hook in &cfg.webhooks {
                if accepts(hook, &inc.alert) {
                    out.push(incident_delivery(
                        cfg,
                        hook,
                        &inc,
                        "firing",
                        None,
                        false,
                        w,
                        check.clone(),
                        Vec::new(),
                        0,
                    ));
                }
            }
            keep.push(inc);
        }
        state.incidents = keep;
        Judged {
            messages: out,
            traces,
        }
    }
}

fn protocols_of(paths: &[String], current: &BTreeMap<String, PathMeta>) -> Vec<String> {
    let set: BTreeSet<&String> = paths
        .iter()
        .filter_map(|p| current.get(p))
        .flat_map(|m| &m.protocols)
        .collect();
    // TCP first: it is the protocol operators know the board by.
    let mut v: Vec<String> = set.into_iter().cloned().collect();
    v.sort_by_key(|p| p != "tcp");
    v
}

fn low_loss_of(paths: &[String], current: &BTreeMap<String, PathMeta>) -> u32 {
    paths
        .iter()
        .filter(|p| current.get(*p).is_some_and(|m| m.low_loss))
        .count() as u32
}

/// The onset of an incident occurrence from its assigned paths' data-derived
/// trailing red/unreachable runs (ADR-0020): `d(p) = max(1, min(60, run))`,
/// `d_N` is the `threshold`-th largest, and the onset is
/// `w - (d_N - 1) * WINDOW_SECS` — never later than `w`, never earlier than
/// the 60-Window timeline lookback. Missing/legacy/ pooled-only run 0 gives
/// `d = 1`, i.e. onset `w`.
fn incident_onset(w: i64, runs: impl IntoIterator<Item = u32>, threshold: u32) -> i64 {
    let cap = TIMELINE_WINDOWS as u32;
    let mut ds: Vec<u32> = runs.into_iter().map(|r| r.min(cap).max(1)).collect();
    ds.sort_unstable_by(|a, b| b.cmp(a));
    let d_n = if threshold == 0 {
        1
    } else {
        ds.get(threshold as usize - 1).copied().unwrap_or(1)
    };
    w - (i64::from(d_n) - 1) * WINDOW_SECS
}

/// The new occurrence start: the data-derived onset, raised to the last
/// resolution at that Metro if that is later (ADR-0020).
fn incident_start(
    w: i64,
    runs: impl IntoIterator<Item = u32>,
    threshold: u32,
    last_resolved_at: Option<i64>,
) -> i64 {
    let candidate = incident_onset(w, runs, threshold);
    last_resolved_at.map_or(candidate, |floor| candidate.max(floor))
}

/// The occurrence id for a newly opened incident: the readable base id, or
/// a deterministic `#<opening_window>` suffix (then `.k`) only if that base
/// still collides with a currently open incident id.
fn unique_incident_id(
    metro: &str,
    started: i64,
    opening_w: i64,
    taken: &BTreeSet<String>,
) -> String {
    let base = format!("metro:{metro}@{started}");
    if !taken.contains(&base) {
        return base;
    }
    let with_window = format!("{base}#{opening_w}");
    if !taken.contains(&with_window) {
        return with_window;
    }
    let mut k = 1u32;
    loop {
        let candidate = format!("{with_window}.{k}");
        if !taken.contains(&candidate) {
            return candidate;
        }
        k += 1;
    }
}

/// Add pooled loss to an already-present impaired path: a known cause union
/// gains `loss`; an unknown legacy cause stays unknown. Callers leave
/// `low_loss` false because the path is already genuinely red (ADR-0020).
fn merge_pooled_loss_cause(meta: &mut PathMeta) {
    if let Some(cause) = meta.cause.as_mut() {
        cause.loss = true;
    }
}

/// Count assigned paths by cause flag; all zero if any assigned path's cause
/// is unknown (legacy/missing), so no latency wording is ever guessed
/// (ADR-0020).
fn cause_counts(
    paths: &[String],
    current: &BTreeMap<String, PathMeta>,
) -> (u32, u32, u32) {
    let mut latency = 0u32;
    let mut loss = 0u32;
    let mut unreachable = 0u32;
    for p in paths {
        let Some(cause) = current.get(p).and_then(|m| m.cause) else {
            return (0, 0, 0);
        };
        if cause.latency {
            latency += 1;
        }
        if cause.loss {
            loss += 1;
        }
        if cause.unreachable {
            unreachable += 1;
        }
    }
    (latency, loss, unreachable)
}

enum Event {
    Fire(usize),
    Repeat(usize, String),
}

impl Controller {
    /// What to attach to a firing message of `s`: see
    /// [`Controller::trace_reports_for`]. Only Pair Alerts have a path.
    async fn alert_traces(&self, s: &Stored) -> Vec<crate::webhook::TraceReport> {
        match &s.alert.pair {
            Some(pair) => {
                self.trace_reports_for(pair, s.family, s.alert.started)
                    .await
            }
            None => Vec::new(),
        }
    }
}

impl OpenAlert {
    fn title_short(&self) -> String {
        match (&self.probe, &self.pair, self.kind) {
            (Some(p), _, AlertKind::ProbeLost) => format!("Probe {p} lost"),
            (Some(p), _, _) => format!("Probe {p}"),
            (None, Some(pr), _) => format!("Pair {} -> {}", pr.source, pr.destination),
            _ if self.subject.ends_with("widespread") => "a widespread problem".into(),
            _ => "most Probes being lost".into(),
        }
    }
}

fn accepts(hook: &crate::config::WebhookConfig, a: &OpenAlert) -> bool {
    a.severity >= hook.min_severity && hook.kinds.contains(&a.kind)
}

fn url_part(s: &str) -> String {
    s.replace('>', "%3E").replace(' ', "%20")
}

#[allow(clippy::too_many_arguments)]
fn delivery(
    cfg: &crate::config::AlertsConfig,
    hook: &crate::config::WebhookConfig,
    s: &Stored,
    status: &'static str,
    resolution: Option<String>,
    repeat: bool,
    at: i64,
    traces: &[crate::webhook::TraceReport],
) -> NewDelivery {
    let a = &s.alert;
    let links = cfg.base_url.as_ref().map(|base| {
        let base = base.trim_end_matches('/');
        let q = format!("family={}&protocol={}", fam(s.family), proto(s.protocol));
        let probe_link = a
            .probe
            .as_ref()
            .map(|p| format!("{base}/map?metro={}&{q}", url_part(p)));
        Links {
            triage: (!s.problem_id.is_empty())
                .then(|| format!("{base}/triage?{q}#{}", url_part(&s.problem_id))),
            pair: a.pair.as_ref().map(|p| {
                format!(
                    "{base}/pair?src={}&dst={}&{q}",
                    url_part(&p.source),
                    url_part(&p.destination)
                )
            }),
            traces: a.pair.as_ref().map(|p| {
                format!(
                    "{base}/pair?src={}&dst={}&{q}#traces",
                    url_part(&p.source),
                    url_part(&p.destination)
                )
            }),
            probe: probe_link,
            map: None,
        }
    });
    let message = AlertMessage {
        id: a.id.clone(),
        group_key: a.id.clone(),
        status,
        kind: a.kind,
        severity: a.severity,
        title: if a.flapping {
            format!(
                "{} (flapping: {} times in {} h; it resolves only after {} good Windows)",
                a.title,
                a.fires,
                u64::from(cfg.flap_window_windows) * WINDOW_SECS as u64 / 3600,
                cfg.flap_resolve_after_windows
            )
        } else {
            a.title.clone()
        },
        probe: a.probe.clone(),
        pair: a.pair.clone(),
        mesh: a.mesh.clone(),
        protocol: a.protocol.clone(),
        started_at: a.started,
        resolved_at: (status == "resolved").then_some(at),
        resolution,
        repeat,
        test: false,
        links,
        traces: if status == "firing" {
            traces.to_vec()
        } else {
            Vec::new()
        },
        incident: None,
        escalation: false,
    };
    NewDelivery {
        webhook: hook.name.clone(),
        alert_id: a.id.clone(),
        status,
        body: message.render(hook.format),
    }
}

#[allow(clippy::too_many_arguments)]
fn incident_delivery(
    cfg: &crate::config::AlertsConfig,
    hook: &crate::config::WebhookConfig,
    inc: &Incident,
    status: &'static str,
    resolution: Option<String>,
    escalation: bool,
    at: i64,
    check: Option<String>,
    still_impaired: Vec<String>,
    still_more_paths: u32,
) -> NewDelivery {
    let a = &inc.alert;
    let worst_paths: Vec<String> = inc
        .paths
        .iter()
        .take(3)
        .map(|p| path_display(p, &inc.metro))
        .collect();
    let more_paths = inc.paths.len().saturating_sub(worst_paths.len()) as u32;
    let detail = IncidentDetail {
        metro: inc.metro.clone(),
        impaired_paths: inc.paths.len() as u32,
        total_paths: inc.total_paths.max(inc.paths.len() as u32),
        families: inc.families.clone(),
        protocols: inc.protocols.clone(),
        low_loss_paths: if status == "firing" {
            inc.low_loss_paths
        } else {
            0
        },
        latency_paths: if status == "firing" {
            inc.latency_paths
        } else {
            0
        },
        loss_paths: if status == "firing" {
            inc.loss_paths
        } else {
            0
        },
        unreachable_paths: if status == "firing" {
            inc.unreachable_paths
        } else {
            0
        },
        traced_paths: if status == "firing" {
            inc.traced_paths
        } else {
            None
        },
        worst_paths,
        more_paths,
        check: (status == "firing").then_some(check).flatten(),
        still_impaired,
        still_more_paths,
    };
    let links = cfg.base_url.as_ref().map(|base| {
        let base = base.trim_end_matches('/');
        let q = format!(
            "family={}&protocol={}",
            fam(inc.family),
            proto(inc.protocol)
        );
        Links {
            triage: Some(format!("{base}/triage?{q}")),
            pair: None,
            traces: None,
            probe: None,
            map: Some(format!("{base}/map?metro={}", url_part(&inc.metro))),
        }
    });
    let title = if status == "resolved" {
        format!("{}: incident cleared", inc.metro)
    } else {
        a.title.clone()
    };
    let message = AlertMessage {
        id: a.id.clone(),
        group_key: a.id.clone(),
        status,
        kind: a.kind,
        severity: a.severity,
        title,
        probe: Some(inc.metro.clone()),
        pair: None,
        mesh: None,
        protocol: None,
        started_at: a.started,
        resolved_at: (status == "resolved").then_some(at),
        resolution,
        repeat: false,
        test: false,
        links,
        traces: Vec::new(),
        incident: Some(detail),
        escalation,
    };
    NewDelivery {
        webhook: hook.name.clone(),
        alert_id: a.id.clone(),
        status,
        body: message.render(hook.format),
    }
}

// ------------------------------------------------------------ delivery gate

/// What the webhook delivery pass needs to know about the Alerts that are
/// currently firing, to decide whether a queued notification is still
/// wanted and whether its Metro has reached the threshold.
pub(crate) struct DeliveryGate {
    threshold: u32,
    /// Individual Alert id -> gate facts.
    open: std::collections::HashMap<String, GateAlert>,
    /// Open Metro incident id -> what holds its messages.
    incidents: std::collections::HashMap<String, GateIncident>,
    /// Metro -> number of currently firing Alerts involving it (used at N = 1).
    counts: std::collections::HashMap<String, usize>,
}

struct GateIncident {
    silenced: bool,
    /// Fewer than N paths are impaired now: it is on its way to resolving.
    fading: bool,
}

struct GateAlert {
    metros: BTreeSet<String>,
    silenced: bool,
    collapsed: bool,
    kind: AlertKind,
}

pub(crate) enum GateDecision {
    /// The Alert is open and eligible for delivery.
    Deliver,
    /// The Alert is open but below the threshold (or silenced); keep its
    /// notifications queued.
    Hold,
    /// The Alert is no longer firing (resolved, or unknown after a role
    /// change). Firing notifications are stale; a resolution may still be
    /// delivered if a firing notification was delivered before.
    Closed,
}

impl DeliveryGate {
    pub(crate) fn decision(&self, alert_id: &str, status: &str) -> GateDecision {
        if let Some(inc) = self.incidents.get(alert_id) {
            if self.threshold <= 1 {
                return GateDecision::Closed;
            }
            // A FIRING held up by a failing webhook must still be true when
            // it is sent (issue #64): wait while the Metro is below N. It
            // goes out if the paths fail again, and is cancelled as stale if
            // the incident resolves.
            return if inc.silenced || (inc.fading && status == "firing") {
                GateDecision::Hold
            } else {
                GateDecision::Deliver
            };
        }
        let Some(a) = self.open.get(alert_id) else {
            return GateDecision::Closed;
        };
        if a.silenced && !a.collapsed {
            return GateDecision::Hold;
        }
        if a.collapsed {
            return GateDecision::Deliver;
        }
        if self.threshold <= 1 {
            if a.metros.is_empty() {
                return GateDecision::Deliver;
            }
            return if a
                .metros
                .iter()
                .any(|m| self.counts.get(m).copied().unwrap_or(0) >= 1)
            {
                GateDecision::Deliver
            } else {
                GateDecision::Hold
            };
        }
        // N > 1: individual Alert rows stay held while Metro incidents carry
        // the single notification. Lost-Probe Alerts (a single lost Probe as
        // well as lost:fleet) bypass N so a dead Probe is never suppressed.
        if a.kind == AlertKind::ProbeLost {
            return GateDecision::Deliver;
        }
        GateDecision::Hold
    }
}

impl Stored {
    /// Whether this is a collapsed mass Alert (`widespread` or `lost:fleet`).
    fn collapsed(&self) -> bool {
        match self.alert.kind {
            AlertKind::Network => self.alert.probe.is_none() && self.alert.pair.is_none(),
            AlertKind::ProbeLost => self.alert.probe.is_none(),
        }
    }

    /// The Metros this Alert involves: one for a Probe/lost Probe, both for
    /// a Pair, and the affected Probes of a collapsed widespread/fleet
    /// Alert derived from its members.
    fn involved_metros(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        if let Some(p) = &self.alert.probe {
            out.insert(p.clone());
        }
        if let Some(pair) = &self.alert.pair {
            out.insert(pair.source.clone());
            out.insert(pair.destination.clone());
        }
        if out.is_empty() {
            for m in &self.members {
                match self.alert.kind {
                    AlertKind::ProbeLost => {
                        out.insert(m.clone());
                    }
                    AlertKind::Network => {
                        if let Some((s, d)) = m.rsplit('/').next().and_then(|x| x.split_once('>')) {
                            out.insert(s.to_string());
                            out.insert(d.to_string());
                        }
                    }
                }
            }
        }
        out
    }
}

// ------------------------------------------------------------ threshold

impl Controller {
    /// The global threshold currently in force: the value saved on the
    /// Primary's Probes page if any, else `alerts.min_firing_alerts_per_metro`
    /// from the config (default 1).
    pub async fn min_firing_alerts_per_metro(&self) -> anyhow::Result<u32> {
        Ok(stored_threshold(&self.inner.store)
            .await?
            .unwrap_or(self.inner.config.alerts.min_firing_alerts_per_metro))
    }

    /// Primary only: change the global threshold and immediately release or
    /// hold the already-queued webhook notifications under the new value.
    /// Serialised with delivery so a concurrent pass cannot deliver under
    /// the value being replaced.
    pub async fn set_min_firing_alerts_per_metro(
        &self,
        _role: &PrimaryRole,
        n: u32,
    ) -> anyhow::Result<u32> {
        anyhow::ensure!(
            n >= 1,
            "min_firing_alerts_per_metro must be a positive integer"
        );
        let _guard = self.inner.alert_settings_lock.lock().await;
        let _delivery = self.inner.delivery_lock.lock().await;
        write_threshold(&self.inner.store, n).await?;
        // The delivery lock is already held; run the same pass without
        // trying to take it again.
        self.deliver_alerts_locked(_role).await?;
        Ok(n)
    }

    /// The active Silences at `now`, for delivery gating.
    async fn silences_at(&self, now: i64) -> anyhow::Result<Vec<Silence>> {
        let store = &self.inner.store;
        let mut silences = silence::load(store, now).await?;
        silences.extend(silence::from_rebuilds(
            &crate::rebuild::marks(
                store,
                &crate::rebuild::MarkQuery {
                    from: Some(now - silence::REBUILD_CAP_SECS),
                    ..Default::default()
                },
            )
            .await?,
        ));
        Ok(silences)
    }

    /// Builds the current delivery gate from stored open Alerts, the
    /// effective threshold and active Silences. Pair Alerts count toward
    /// both Metros; an Alert touching an actively silenced Probe does not
    /// count and is held; collapsed widespread/fleet Alerts always deliver.
    pub(crate) async fn delivery_gate(&self, now: i64) -> anyhow::Result<DeliveryGate> {
        let threshold = self.min_firing_alerts_per_metro().await?;
        let state = match progress(&self.inner.store).await? {
            Some((_, s)) if self.inner.config.primary => s,
            _ => AlertState::default(),
        };
        let silences = self.silences_at(now).await?;
        let is_silenced = |metro: &str| {
            silences.iter().any(|s| {
                s.metro == metro
                    && !state.released.contains_key(&s.id)
                    && s.from <= now
                    && s.is_active_at(now)
            })
        };
        let mut open = std::collections::HashMap::new();
        let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for s in &state.open {
            let metros = s.involved_metros();
            let silenced = s.subjects.iter().any(|m| is_silenced(m));
            let collapsed = s.collapsed();
            if !silenced {
                for m in &metros {
                    *counts.entry(m.clone()).or_default() += 1;
                }
            }
            open.insert(
                s.alert.id.clone(),
                GateAlert {
                    metros,
                    silenced,
                    collapsed,
                    kind: s.alert.kind,
                },
            );
        }
        let mut incidents = std::collections::HashMap::new();
        for inc in &state.incidents {
            incidents.insert(
                inc.alert.id.clone(),
                GateIncident {
                    silenced: is_silenced(&inc.metro),
                    fading: inc.alert.good > 0,
                },
            );
        }
        Ok(DeliveryGate {
            threshold,
            open,
            incidents,
            counts,
        })
    }
}

#[cfg(test)]
mod state_tests {
    use super::*;

    #[test]
    fn old_alert_progress_without_incidents_or_impaired_still_loads() {
        let old = r#"{
            "open": [{
                "alert": {
                    "id": "ipv4/tcp/pair:ams>fra@100",
                    "subject": "ipv4/tcp/pair:ams>fra",
                    "kind": "network",
                    "severity": "red",
                    "title": "Pair ams -> fra is degraded",
                    "mesh": "ipv4",
                    "protocol": "tcp",
                    "probe": null,
                    "pair": {"source": "ams", "destination": "fra"},
                    "started": 100,
                    "good": 0,
                    "fires": 1,
                    "flapping": false
                },
                "members": ["ipv4/tcp/ams>fra"],
                "subjects": ["ams", "fra"],
                "problem_id": "pair:ams>fra",
                "sent": {},
                "family": "ipv4",
                "protocol": "tcp"
            }],
            "released": {}
        }"#;
        let state: AlertState = serde_json::from_str(old).expect("old state loads");
        assert!(state.incidents.is_empty());
        assert!(state.open[0].impaired.is_empty());
        assert_eq!(
            stored_impaired_paths(&state.open[0]),
            vec!["ams>fra".to_string()],
            "the old members list is the fallback"
        );
        assert!(state.open[0].path_meta.is_empty());
        assert!(state.open[0].current_severity.is_none());
        assert!(!state.open[0].host_suspect);
    }

    #[test]
    fn old_incident_without_traced_paths_reads_none_and_omits_line_safely() {
        let old = r#"{
            "alert": {
                "id": "metro:del@100",
                "subject": "metro:del",
                "kind": "network",
                "severity": "red",
                "title": "del: 2 of 7 paths impaired (IPv4)",
                "mesh": null,
                "protocol": null,
                "probe": "del",
                "pair": null,
                "started": 100,
                "good": 0,
                "fires": 1,
                "flapping": false
            },
            "metro": "del",
            "family": "ipv4",
            "protocol": "tcp"
        }"#;
        let inc: Incident = serde_json::from_str(old).expect("old incident loads");
        assert!(
            inc.traced_paths.is_none(),
            "old saved state must not invent a zero count"
        );
        let text = serde_json::to_value(&inc).unwrap();
        assert!(text.get("traced_paths").is_none(), "{text:#}");
    }

    fn meta(directions: &[&str]) -> PathMeta {
        PathMeta {
            severity: AlertSeverity::Red,
            loss_pct: Some(10.0),
            families: BTreeSet::new(),
            run: 0,
            cause: Some(PathCause {
                latency: false,
                loss: true,
                unreachable: false,
            }),
            directions: directions.iter().map(|s| s.to_string()).collect(),
            protocols: BTreeSet::from(["tcp".to_string()]),
            low_loss: false,
        }
    }

    fn present(
        probe: Option<&str>,
        host_suspect: bool,
        problem_id: &str,
        paths: &[&str],
    ) -> PresentInfo {
        PresentInfo {
            paths: paths.iter().map(|s| s.to_string()).collect(),
            problem_id: problem_id.into(),
            family: Family::Ipv4,
            protocol: Protocol::Tcp,
            probe: probe.map(str::to_string),
            host_suspect,
        }
    }

    #[test]
    fn check_line_uses_the_matching_metros_probe_host_and_pair_directions() {
        let paths = vec!["ams>fra".to_string(), "ams>sjc".to_string()];
        let mut current = BTreeMap::new();
        current.insert("ams>fra".to_string(), meta(&["ams>fra"]));
        current.insert("ams>sjc".to_string(), meta(&["ams>sjc"]));

        // A peer's Host-suspect Alert sharing ams>fra does not blame ams.
        let peer = vec![present(Some("fra"), true, "host_suspect:fra", &["ams>fra"])];
        let text = incident_check("ams", &paths, &peer, &current).unwrap();
        assert!(!text.contains("ams's host"), "{text}");
        assert!(text.contains("outbound only"), "{text}");

        // A Host-suspect Problem (or sick Probe) about ams itself does.
        let own = vec![present(Some("ams"), true, "probe:ams", &["ams>fra"])];
        let text = incident_check("ams", &paths, &own, &current).unwrap();
        assert!(
            text.contains("Check ams's host first (Host-suspect)"),
            "{text}"
        );

        // A sick Probe about ams without Host-suspect names the Probe.
        let sick = vec![present(Some("ams"), false, "probe:ams", &["ams>fra"])];
        let text = incident_check("ams", &paths, &sick, &current).unwrap();
        assert!(text.contains("Check Probe ams"), "{text}");

        // A peer's sick-Probe Alert also does not name ams.
        let peer_sick = vec![present(Some("fra"), false, "probe:fra", &["ams>fra"])];
        let text = incident_check("ams", &paths, &peer_sick, &current).unwrap();
        assert!(!text.contains("Check Probe ams"), "{text}");
        assert!(text.contains("outbound only"), "{text}");
    }

    #[test]
    fn check_line_direction_words_match_the_impaired_pairs() {
        let paths = vec!["ams>fra".to_string(), "ams>sjc".to_string()];
        let mut current = BTreeMap::new();
        current.insert("ams>fra".to_string(), meta(&["fra>ams"]));
        current.insert("ams>sjc".to_string(), meta(&["sjc>ams"]));
        let text = incident_check("ams", &paths, &[], &current).unwrap();
        assert!(text.contains("inbound only"), "{text}");

        let mut current = BTreeMap::new();
        current.insert("ams>fra".to_string(), meta(&["ams>fra", "fra>ams"]));
        current.insert("ams>sjc".to_string(), meta(&["ams>sjc", "sjc>ams"]));
        let text = incident_check("ams", &paths, &[], &current).unwrap();
        assert!(text.contains("in both directions"), "{text}");

        // One bidirectional path among a one-way path is mixed, not "both
        // directions" for all.
        let mut current = BTreeMap::new();
        current.insert("ams>fra".to_string(), meta(&["ams>fra", "fra>ams"]));
        current.insert("ams>sjc".to_string(), meta(&["ams>sjc"]));
        let text = incident_check("ams", &paths, &[], &current).unwrap();
        assert!(text.contains("mixed directions"), "{text}");
        assert!(text.contains("both 1"), "{text}");
    }

    #[test]
    fn incident_onset_uses_nth_largest_run_capped_at_60_windows() {
        // N=3 order statistic over [10, 4, 4, 1]: d_N = 4 -> 3 Windows back.
        assert_eq!(
            incident_onset(100_000, [10, 4, 4, 1], 3),
            100_000 - 3 * 60
        );
        // Threshold 1 takes the largest run.
        assert_eq!(incident_onset(100_000, [10, 4, 4, 1], 1), 100_000 - 9 * 60);
        // Exactly 60 matches the previous 60-minute onset; longer runs are
        // capped at 60 -> never earlier than w - 59 Windows (ADR-0020).
        assert_eq!(
            incident_onset(100_000, [600, 60, 60], 3),
            100_000 - 59 * 60
        );
        // Missing/legacy run 0 or pooled-only contributes d=1 -> start w,
        // never later than w.
        assert_eq!(incident_onset(100_000, [0], 1), 100_000);
        assert_eq!(incident_onset(100_000, [0, 0], 2), 100_000);
        // One long path and N-1 short paths: the Nth largest is the short
        // run, not the long path's extended start.
        assert_eq!(incident_onset(100_000, [60, 1, 1], 3), 100_000);
        // Too few paths falls back to d=1.
        assert_eq!(incident_onset(100_000, [5], 3), 100_000);
    }

    #[test]
    fn last_resolved_at_floor_raises_new_start() {
        let w = 100_000;
        let floor = w - 2 * 60;
        assert_eq!(
            incident_start(w, [10, 10], 2, Some(floor)),
            floor,
            "candidate onset earlier than the previous resolution is raised"
        );
        assert_eq!(
            incident_start(w, [1, 1], 2, Some(floor)),
            w,
            "a later onset is kept"
        );
        assert_eq!(incident_start(w, [10], 1, None), w - 9 * 60);
    }

    #[test]
    fn incident_id_collision_suffix_is_deterministic() {
        let mut taken: BTreeSet<String> = BTreeSet::new();
        assert_eq!(
            unique_incident_id("del", 100_000, 100_060, &taken),
            "metro:del@100000"
        );
        taken.insert("metro:del@100000".into());
        assert_eq!(
            unique_incident_id("del", 100_000, 100_060, &taken),
            "metro:del@100000#100060"
        );
        taken.insert("metro:del@100000#100060".into());
        assert_eq!(
            unique_incident_id("del", 100_000, 100_060, &taken),
            "metro:del@100000#100060.1"
        );
    }

    #[test]
    fn legacy_incident_and_path_detail_load_with_defaults() {
        let old = r#"{
            "open": [{
                "alert": {
                    "id": "ipv4/tcp/pair:del>p01@50",
                    "subject": "ipv4/tcp/pair:del>p01",
                    "kind": "network",
                    "severity": "red",
                    "title": "Pair del -> p01 is degraded",
                    "mesh": "ipv4",
                    "protocol": "tcp",
                    "probe": null,
                    "pair": {"source": "del", "destination": "p01"},
                    "started": 50,
                    "good": 0,
                    "fires": 1,
                    "flapping": false
                },
                "members": ["ipv4/tcp/del>p01"],
                "subjects": ["del", "p01"],
                "problem_id": "pair:del>p01",
                "sent": {},
                "family": "ipv4",
                "protocol": "tcp",
                "impaired": ["del>p01"],
                "path_meta": {"del>p01": {"severity": "red"}}
            }],
            "released": {},
            "incidents": [{
                "alert": {
                    "id": "metro:del@111",
                    "subject": "metro:del",
                    "kind": "network",
                    "severity": "red",
                    "title": "del: 1 of 1 paths impaired (IPv4)",
                    "mesh": null,
                    "protocol": null,
                    "probe": "del",
                    "pair": null,
                    "started": 111,
                    "good": 0,
                    "fires": 1,
                    "flapping": false
                },
                "metro": "del",
                "paths": ["del>p01"],
                "family": "ipv4",
                "protocol": "tcp"
            }]
        }"#;
        let state: AlertState = serde_json::from_str(old).expect("legacy state loads");
        assert!(state.last_resolved_at.is_empty());
        let detail = &state.open[0].path_meta["del>p01"];
        assert_eq!(detail.run, 0);
        assert!(detail.cause.is_none(), "legacy cause is unknown");
        let inc = &state.incidents[0];
        assert_eq!(inc.alert.id, "metro:del@111");
        assert_eq!(inc.alert.started, 111);
        assert_eq!(inc.latency_paths, 0);
        assert_eq!(inc.loss_paths, 0);
        assert_eq!(inc.unreachable_paths, 0);
    }

    #[test]
    fn cause_counts_omit_all_when_any_assigned_path_is_unknown() {
        let mut current = BTreeMap::new();
        let mut a = meta(&["del>p01"]);
        a.cause = Some(PathCause {
            latency: true,
            loss: false,
            unreachable: false,
        });
        current.insert("del>p01".to_string(), a);
        let mut b = meta(&["del>p02"]);
        b.cause = Some(PathCause {
            latency: false,
            loss: true,
            unreachable: true,
        });
        current.insert("del>p02".to_string(), b);
        assert_eq!(
            cause_counts(
                &["del>p01".to_string(), "del>p02".to_string()],
                &current
            ),
            (1, 1, 1)
        );
        let mut unknown = meta(&["del>p03"]);
        unknown.cause = None;
        current.insert("del>p03".to_string(), unknown);
        assert_eq!(
            cause_counts(
                &[
                    "del>p01".to_string(),
                    "del>p02".to_string(),
                    "del>p03".to_string()
                ],
                &current
            ),
            (0, 0, 0)
        );
        assert_eq!(
            cause_counts(&["del>p99".to_string()], &current),
            (0, 0, 0),
            "a missing path meta is unknown too"
        );
    }

    #[test]
    fn pooled_loss_merges_into_known_cause_but_preserves_unknown() {
        let mut known = meta(&["del>p01"]);
        known.cause = Some(PathCause {
            latency: true,
            loss: false,
            unreachable: false,
        });
        known.low_loss = false;
        merge_pooled_loss_cause(&mut known);
        assert_eq!(
            known.cause,
            Some(PathCause {
                latency: true,
                loss: true,
                unreachable: false,
            })
        );
        assert!(!known.low_loss, "a genuinely red path stays red");

        let mut unknown = meta(&["del>p02"]);
        unknown.cause = None;
        unknown.low_loss = false;
        merge_pooled_loss_cause(&mut unknown);
        assert!(unknown.cause.is_none(), "an unknown cause stays unknown");
        assert!(!unknown.low_loss);
    }

    #[test]
    fn path_cause_and_run_merge_across_reverse_pairs_and_problems() {
        use crate::matrix::CellState;
        use crate::problems::{Flow, ProblemPair};
        use crate::state::Level;

        let pair = |source: &str, dest: &str, cause: Cause, run: u32| ProblemPair {
            source: source.into(),
            destination: dest.into(),
            state: CellState::Degraded,
            level: Some(Level::Red),
            p50_ms: Some(60.0),
            baseline_ms: Some(20.0),
            drift_ms: Some(40.0),
            loss_pct: Some(0.0),
            sent: 60,
            answered: 60,
            cause: Some(cause),
            alert_run: run,
        };
        let p = Problem {
            id: "probe:del".into(),
            kind: ProblemKind::Probe,
            severity: Tone::Red,
            probe: Some("del".into()),
            flow: Some(Flow::Both),
            counts: None,
            host_suspect: None,
            one_way: None,
            cause: None,
            unknown_pairs: 0,
            lasted_windows: 1,
            lasted_at_least: false,
            timeline: vec![Some(Tone::Red)],
            pairs: vec![
                pair("del", "p01", Cause::Loss, 3),
                pair("p01", "del", Cause::LatencyDrift, 5),
            ],
        };
        let c = network_candidate(&p, Family::Ipv4, Protocol::Tcp, AlertSeverity::Red, 3, 1);
        let detail = &c.path_meta["del>p01"];
        assert_eq!(detail.run, 5, "merged run takes the max");
        assert_eq!(
            detail.cause,
            Some(PathCause {
                latency: true,
                loss: true,
                unreachable: false,
            })
        );
        assert_eq!(
            detail.directions,
            BTreeSet::from(["del>p01".to_string(), "p01>del".to_string()])
        );
        // A path with one known Pair and one legacy Pair keeps the known
        // flags (missing Pair just adds nothing).
        let mut legacy = pair("p01", "del", Cause::Loss, 2);
        legacy.cause = None;
        let p2 = Problem {
            pairs: vec![pair("del", "p01", Cause::Loss, 2), legacy],
            ..p
        };
        let c2 = network_candidate(&p2, Family::Ipv4, Protocol::Tcp, AlertSeverity::Red, 3, 1);
        assert_eq!(
            c2.path_meta["del>p01"].cause,
            Some(PathCause {
                latency: false,
                loss: true,
                unreachable: false,
            })
        );
    }
}

// ------------------------------------------------------------ the API

/// `GET /api/alerts`.
#[derive(Serialize, Clone, Debug)]
pub struct AlertsView {
    /// This Controller sends Alerts (it is the Primary).
    pub primary: bool,
    pub open: Vec<OpenAlert>,
    /// Open Metro incidents (one notification per Metro when N > 1). The
    /// individual member Alerts remain listed in `open`.
    pub incidents: Vec<OpenAlert>,
    pub webhooks: Vec<WebhookStatus>,
    /// The threshold currently in force (default 1).
    pub min_firing_alerts_per_metro: u32,
    /// Silences in force now or later, soonest first.
    pub silences: Vec<Silence>,
}

impl Controller {
    pub async fn alerts_view(&self) -> anyhow::Result<AlertsView> {
        let store = &self.inner.store;
        let now = self.inner.clock.now();
        if self.inner.config.primary
            && let Err(e) = self.expire_stale_operation_silences().await
        {
            eprintln!("pingmesh controller: expiring stale operation Silences: {e:#}");
        }
        let mut silences = self.silences_at(now).await?;
        let (open, incidents, mut released) = match progress(store).await? {
            Some((_, s)) if self.inner.config.primary => (
                s.open.into_iter().map(|a| a.alert).collect(),
                s.incidents.into_iter().map(|i| i.alert).collect(),
                s.released,
            ),
            _ => (Vec::new(), Vec::new(), BTreeMap::new()),
        };
        if self.inner.config.primary {
            match self.release_due_automatic_silences_in(&silences, now).await {
                Ok(due) => released.extend(due),
                Err(e) => {
                    eprintln!("pingmesh controller: releasing automatic Silences: {e:#}");
                }
            }
        }
        silences.retain(|s| !released.contains_key(&s.id) && s.is_active_at(now));
        silences.sort_by_key(|s| (s.from, s.id.clone()));
        Ok(AlertsView {
            primary: self.inner.config.primary,
            open,
            incidents,
            webhooks: self.webhook_statuses().await?,
            min_firing_alerts_per_metro: self.min_firing_alerts_per_metro().await?,
            silences,
        })
    }
}
