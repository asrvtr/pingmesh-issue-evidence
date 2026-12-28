//! Fleet reconciliation: one Probe in every wanted Metro (spec: "Fleet and
//! firewall reconciliation").
//!
//! Where the Probes come from is the Inventory (`fleet.inventory`, see
//! [`crate::inventory`]): by default a CSV file, where step 1 is reading
//! the file and step 2 does not exist (nothing creates VMs), or the Vultr
//! API, described here. Steps 3 and 4, the `probes` table, Rebuilds and
//! the Probe list are the same for both.
//!
//! Each round with the Vultr Inventory ([`crate::Controller::reconcile_fleet`]):
//!
//! 1. **Actual state.** List the instances carrying `fleet.tag` from the
//!    Cloud. An instance's region is its Metro. Every Controller does this
//!    (a read), so the non-Primary also learns the fleet and pulls it.
//!    Instances in Metros not in `fleet.metros` are *extra*: reported, never
//!    deleted, except by the explicit command
//!    ([`crate::Controller::delete_probe`]).
//! 2. **Create** (Primary only). For every wanted Metro with no instance,
//!    choose a plan ([`select_plan`], or the Metro's pinned `plan`) and
//!    create the instance with cloud-init that installs the Controllers' SSH
//!    keys. A Metro with no qualifying plan, or that the Cloud refuses, is
//!    reported and skipped; the others go ahead.
//! 3. **Install** (Primary only). Every Probe with an IPv4 address whose
//!    Agent is not known to be installed gets the Agent and its systemd
//!    unit over SSH. Known installed: installed by this process, or pulled
//!    successfully by this Controller at least once. A new VM refuses SSH
//!    until it has booted; that is reported and retried next round.
//! 4. **Push** (Primary only). Every installed Agent gets its peer list
//!    (`apply-config`) when it differs from the last one it accepted from
//!    this process: every other installed Probe, with an IPv6 address only
//!    when both ends have one.
//!
//! A different instance in a Metro than the one last stored is a Rebuild,
//! whoever made it (see [`crate::rebuild`]): it is recorded, and the Agent
//! is installed on the new VM.
//!
//! The Mesh is the wanted Metros that have a Probe with an IPv4 address:
//! they are collected and are the Matrix's rows and columns after the
//! `[[probes]]`, in `fleet.metros` order. The last fleet seen is kept in
//! ClickHouse, so a restarted Controller keeps collecting even while the
//! Cloud cannot be listed:
//!
//! ```sql
//! CREATE TABLE probes (
//!     metro       String,
//!     instance_id String,
//!     plan        String,       -- the plan the Probe runs on
//!     ipv4        String,       -- '' while unassigned
//!     ipv6        String,       -- '' if none
//!     present     UInt8,        -- 0: the Probe is gone
//!     updated_at  DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
//! ) ENGINE = ReplacingMergeTree(updated_at) ORDER BY metro;
//!
//! CREATE TABLE probe_pulls (      -- checkpointed last successful pull per Probe
//!     metro     String,
//!     pulled_at DateTime('UTC')   -- by the Controller's Clock
//! ) ENGINE = ReplacingMergeTree(pulled_at) ORDER BY metro;
//! ```

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;

use anyhow::Context;
use pingmesh_export::{AgentConfig, HostFirewall, Peer, WINDOW_SECS};
use serde::{Deserialize, Serialize};

use crate::Controller;
use crate::cloud::{Cloud, Instance, NewInstance, Plan};
use crate::config::{
    ConfigDistribution, EarlyEnabled, FleetConfig, InventorySource, MetroConfig, ProbeConfig,
};
use crate::primary::PrimaryRole;
use crate::store::Store;

const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS probes (
        metro       String,
        instance_id String,
        plan        String,
        ipv4        String,
        ipv6        String,
        present     UInt8,
        updated_at  DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
    ) ENGINE = ReplacingMergeTree(updated_at)
    ORDER BY metro",
    "CREATE TABLE IF NOT EXISTS probe_pulls (
        metro     String,
        pulled_at DateTime('UTC')
    ) ENGINE = ReplacingMergeTree(pulled_at)
    ORDER BY metro",
];

/// The plan for a Metro, from the plans the Cloud reports available there:
/// only shared-CPU plans with a public IPv4 address; the lowest monthly
/// cost wins, ties go to the smaller memory size (then the lower id, so
/// the choice is stable). `None`: no plan qualifies.
pub fn select_plan(plans: &[Plan]) -> Option<&Plan> {
    plans
        .iter()
        .filter(|p| p.shared_cpu && p.public_ipv4)
        .min_by(|a, b| {
            (a.monthly_cost_cents, a.ram_mb, &a.id).cmp(&(b.monthly_cost_cents, b.ram_mb, &b.id))
        })
}

/// The Probe kernel tuning script: the single source of truth shared with
/// `deploy/pingmesh-vultr` (new Probes from the CLI) and
/// `deploy/install-probe-tuning` (Probes that already exist).
pub const PROBE_TUNING_SCRIPT: &str = include_str!("../../../deploy/probe-tuning.sh");

/// The path cloud-init writes [`PROBE_TUNING_SCRIPT`] to and runs.
pub const PROBE_TUNING_PATH: &str = "/usr/local/sbin/pingmesh-probe-tuning";

/// The cloud-init user data for a new Probe: lets the Controllers log in as
/// `fleet.ssh_user` with their keys, installs and enables chrony (Windows
/// are aligned to wall-clock minutes, and absolute one-way delay needs the
/// kernel's NTP discipline), installs nftables, turns ufw off, and installs
/// and runs the Probe kernel tuning (conntrack table size/timeouts and
/// TCP/backlog headroom).
///
/// Unverified against a live Vultr VM: Vultr's stock images log in as
/// root; this keeps the image's default user and adds the keys to
/// `ssh_user` (root by default).
pub fn cloud_init(fleet: &FleetConfig) -> String {
    let q = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    let mut out = String::from(
        "#cloud-config\ndisable_root: false\nssh_pwauth: false\nusers:\n  - default\n",
    );
    out += &format!(
        "  - name: {}\n    ssh_authorized_keys:\n",
        q(&fleet.ssh_user)
    );
    for key in &fleet.controller_ssh_keys {
        out += &format!("      - {}\n", q(key.trim()));
    }
    // mtr-tiny: path traces (ticket 22) run the standard `mtr --report`.
    // nftables: the Agent's host firewall is nftables (ADR-0006) and the image may not ship the
    // `nft` command. ufw is switched off: Vultr's stock Ubuntu can ship with it enabled, and a
    // packet must be accepted by every firewall hooked on input, so ufw would still drop the
    // Agent's port even where the Agent's own table allows it.
    out += "packages:\n  - chrony\n  - nftables\n  - mtr-tiny\n";
    // Kernel tuning: written as a file and run by runcmd. The script's own
    // lines are indented for a YAML block scalar; empty lines stay empty.
    out += "write_files:\n";
    out += &format!("  - path: {PROBE_TUNING_PATH}\n    permissions: '0755'\n    content: |\n");
    for line in PROBE_TUNING_SCRIPT.lines() {
        if line.is_empty() {
            out += "\n";
        } else {
            out += "      ";
            out += line;
            out += "\n";
        }
    }
    out += "runcmd:\n  - \"(command -v ufw >/dev/null && ufw --force disable) || true\"\n";
    // chrony is only installed, not enabled, by cloud-init's package step on
    // Vultr's stock images. Without it chronyc cannot report a synchronised
    // clock, so clock_offset_ms is absent and every absolute one-way delay is
    // withheld.
    out += "  - \"systemctl enable --now chrony || true\"\n";
    out += &format!("  - \"{PROBE_TUNING_PATH}\"\n");
    out
}

/// What to ask the Cloud for to make the Probe of `metro` on `plan`: a
/// new Probe, or the VM that replaces one in a Rebuild.
pub(crate) fn new_instance(fleet: &FleetConfig, metro: &str, plan: &str) -> NewInstance {
    let label = format!("{}-{metro}", fleet.tag);
    NewInstance {
        region: metro.to_string(),
        plan: plan.to_string(),
        os_id: fleet.os_id.unwrap_or_default(),
        label: label.clone(),
        hostname: label,
        tags: vec![fleet.tag.clone()],
        user_data: cloud_init(fleet),
        enable_ipv6: true,
    }
}

/// A Probe the fleet has: a wanted Metro with an instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FleetProbe {
    pub metro: String,
    pub instance_id: String,
    pub plan: String,
    pub ipv4: Option<Ipv4Addr>,
    pub ipv6: Option<Ipv6Addr>,
}

impl FleetProbe {
    pub(crate) fn of(i: &Instance) -> Self {
        Self {
            metro: i.region.clone(),
            instance_id: i.id.clone(),
            plan: i.plan.clone(),
            ipv4: i.ipv4,
            ipv6: i.ipv6,
        }
    }
}

/// What the Controller knows about its fleet. Kept in memory, shared by
/// clones of the Controller.
#[derive(Default)]
pub(crate) struct FleetState {
    /// The Inventory's Metros (name, continent, position), in Inventory
    /// order: `fleet.metros`, or the last good CSV (see [`crate::inventory`]).
    pub metros: Vec<MetroConfig>,
    /// The Inventory's Probes, in Inventory order.
    pub probes: Vec<FleetProbe>,
    /// The last round's report.
    pub report: Vec<FleetNote>,
    /// Metros whose Agent this process installed, with the instance it
    /// installed it on (a Rebuild gives the Metro a new instance, which
    /// has no Agent yet) and when, by the Clock (a Rebuild recorded later,
    /// behind the same instance, means the Agent is gone).
    pub installed: HashMap<String, (String, i64)>,
    /// The config each Agent last accepted from this process, with the
    /// instance it went to.
    pub pushed: HashMap<String, (String, AgentConfig)>,
}

/// One thing a reconcile round wants an operator to know.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct FleetNote {
    pub metro: String,
    pub kind: NoteKind,
    pub message: String,
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NoteKind {
    /// A Probe was created.
    Created,
    /// A wanted Metro has no Probe and none was created this round: no
    /// qualifying plan, the Cloud refused, or (non-Primary) waiting for
    /// the Primary.
    Skipped,
    /// A Probe in a Metro that is not wanted. Never deleted automatically.
    Extra,
    /// Installing the Agent failed; retried next round.
    InstallFailed,
    /// Pushing the peer list failed; retried next round.
    PushFailed,
    /// The Cloud could not be listed; the last known fleet is kept.
    CloudError,
    /// A Probe's VM was replaced (a Rebuild, see [`crate::rebuild`]).
    Rebuilt,
    /// A Firewall Group call failed or was refused; retried next round.
    FirewallFailed,
    /// The host firewall is chosen but cannot be pushed (no Controller
    /// addresses); see [`crate::host_firewall`].
    FirewallNotPushed,
    /// The CSV Inventory could not be read or is malformed; the last good
    /// one stays in use.
    InventoryError,
}

/// One row of the Probe list.
#[derive(Serialize, Clone, Debug)]
pub struct ProbeRow {
    pub metro: String,
    /// Display name and continent, for fleet Metros.
    pub name: Option<String>,
    pub continent: Option<String>,
    /// `fleet` (from the Cloud), `csv` (from the CSV Inventory) or
    /// `config` (a `[[probes]]` entry).
    pub source: &'static str,
    pub instance_id: Option<String>,
    pub plan: Option<String>,
    pub ipv4: Option<Ipv4Addr>,
    pub ipv6: Option<Ipv6Addr>,
    /// What the Agent transport connects to.
    pub address: String,
    /// The last successful pull by this Controller, Unix seconds.
    pub last_pull: Option<i64>,
    /// This Controller's cursor for the Agent.
    pub cursor: Option<String>,
    /// Seconds from the end of the newest Window this Controller has from
    /// the Agent (its cursor) to now. `None` before the first Window.
    pub cursor_lag_secs: Option<i64>,
    /// The Probe's Rebuild history, oldest first.
    pub rebuilds: Vec<crate::rebuild::RebuildMark>,
    /// Its Alerts are held back (a Silence is in force) until this time,
    /// Unix seconds; the Silence may end sooner (once the Probe is healthy).
    pub silenced_until: Option<i64>,
    pub silence_reason: Option<String>,
}

/// The Probe list page's model.
#[derive(Serialize, Clone, Debug)]
pub struct ProbeList {
    /// Now, by the Controller's Clock, Unix seconds.
    pub now: i64,
    pub probes: Vec<ProbeRow>,
    /// The last reconcile round's notes.
    pub report: Vec<FleetNote>,
    /// The alert webhooks, with their health (never their URLs).
    pub webhooks: Vec<crate::webhook::WebhookStatus>,
    /// The number of currently firing Alerts involving a Metro required
    /// before its webhook notifications are delivered (see [`crate::alerts`]).
    pub min_firing_alerts_per_metro: u32,
    /// Silences in force now or later.
    pub silences: Vec<crate::silence::Silence>,
}

pub(crate) async fn prepare(store: &Store) -> anyhow::Result<()> {
    for ddl in SCHEMA {
        store.run_ddl(ddl, &[], None, true).await?;
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct ProbeTableRow {
    metro: String,
    instance_id: String,
    plan: String,
    ipv4: String,
    ipv6: String,
    present: u8,
}

/// The fleet as last stored, for the Inventory's Metros.
pub(crate) async fn load(store: &Store, metros: &[MetroConfig]) -> anyhow::Result<Vec<FleetProbe>> {
    let rows: Vec<ProbeTableRow> = store
        .select(
            "SELECT metro, instance_id, plan, ipv4, ipv6, present FROM probes FINAL WHERE present = 1",
            &[],
        )
        .await?;
    let by_metro: HashMap<String, FleetProbe> = rows
        .into_iter()
        .map(|r| {
            (
                r.metro.clone(),
                FleetProbe {
                    metro: r.metro,
                    instance_id: r.instance_id,
                    plan: r.plan,
                    ipv4: r.ipv4.parse().ok(),
                    ipv6: r.ipv6.parse().ok(),
                },
            )
        })
        .collect();
    Ok(in_metro_order(metros, by_metro))
}

fn in_metro_order(
    metros: &[MetroConfig],
    mut by_metro: HashMap<String, FleetProbe>,
) -> Vec<FleetProbe> {
    metros
        .iter()
        .filter_map(|m| by_metro.remove(&m.id))
        .collect()
}

pub(crate) async fn save(
    store: &Store,
    old: &[FleetProbe],
    new: &[FleetProbe],
) -> anyhow::Result<()> {
    let text = |a: Option<String>| a.unwrap_or_default();
    let mut body = String::new();
    for p in new {
        if old.contains(p) {
            continue;
        }
        body += &serde_json::to_string(&ProbeTableRow {
            metro: p.metro.clone(),
            instance_id: p.instance_id.clone(),
            plan: p.plan.clone(),
            ipv4: text(p.ipv4.map(|a| a.to_string())),
            ipv6: text(p.ipv6.map(|a| a.to_string())),
            present: 1,
        })?;
        body.push('\n');
    }
    for p in old {
        if !new.iter().any(|n| n.metro == p.metro) {
            body += &serde_json::to_string(&ProbeTableRow {
                metro: p.metro.clone(),
                instance_id: p.instance_id.clone(),
                plan: p.plan.clone(),
                ipv4: String::new(),
                ipv6: String::new(),
                present: 0,
            })?;
            body.push('\n');
        }
    }
    if !body.is_empty() {
        store
            .run_write(
                "INSERT INTO probes (metro, instance_id, plan, ipv4, ipv6, present) FORMAT JSONEachRow",
                &[],
                Some(body),
                true,
            )
            .await?;
    }
    Ok(())
}

/// Records successful pulls at their checkpoint, one row per changed Probe
/// in a single INSERT. A ReplacingMergeTree row keeps the newest time.
pub(crate) async fn record_pulls(store: &Store, pulls: &[(String, i64)]) -> anyhow::Result<()> {
    let mut body = String::new();
    for (metro, pulled_at) in pulls {
        body += &serde_json::json!({ "metro": metro, "pulled_at": pulled_at }).to_string();
        body.push('\n');
    }
    if !body.is_empty() {
        store
            .run_write(
                "INSERT INTO probe_pulls (metro, pulled_at) FORMAT JSONEachRow",
                &[],
                Some(body),
                true,
            )
            .await?;
    }
    Ok(())
}

/// Each Probe's last successful pull, Unix seconds. Loaded once at startup
/// into the Controller's in-memory ingest state.
pub(crate) async fn last_pulls(store: &Store) -> anyhow::Result<HashMap<String, i64>> {
    #[derive(Deserialize)]
    struct Row {
        metro: String,
        pulled_at: i64,
    }
    let rows: Vec<Row> = store
        .select(
            "SELECT metro, toInt64(toUnixTimestamp(max(pulled_at))) AS pulled_at
             FROM probe_pulls GROUP BY metro
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[],
        )
        .await?;
    Ok(rows.into_iter().map(|r| (r.metro, r.pulled_at)).collect())
}

/// Each Probe's checkpointed cursor. Loaded once at startup into the
/// Controller's in-memory ingest state.
pub(crate) async fn cursors(store: &Store) -> anyhow::Result<HashMap<String, String>> {
    #[derive(Deserialize)]
    struct Row {
        metro: String,
        cursor: String,
    }
    let rows: Vec<Row> = store
        .select("SELECT metro, cursor FROM cursors FINAL", &[])
        .await?;
    Ok(rows.into_iter().map(|r| (r.metro, r.cursor)).collect())
}

/// A fleet Probe as the rest of the Controller sees it: reached as
/// `ssh_user@ipv4`, with its Metro's `continent` from the Inventory's
/// `metros` (the one source of the display order, see [`crate::order`]).
/// `None` until the Cloud has assigned an IPv4 address.
pub(crate) fn probe_config(
    fleet: &FleetConfig,
    metros: &[MetroConfig],
    p: &FleetProbe,
) -> Option<ProbeConfig> {
    Some(ProbeConfig {
        metro: p.metro.clone(),
        address: format!("{}@{}", fleet.ssh_user, p.ipv4?),
        state_dir: None,
        ipv6: p.ipv6,
        continent: metros
            .iter()
            .find(|m| m.id == p.metro)
            .map(|m| m.continent.clone()),
    })
}

/// The config pushed to `me`'s Agent: every other Probe in `mesh` as a
/// peer, with IPv6 only when both ends have it.
fn agent_config(
    fleet: &FleetConfig,
    me: &FleetProbe,
    mesh: &[&FleetProbe],
    firewall: Option<&HostFirewall>,
    early_enabled: &EarlyEnabled,
) -> AgentConfig {
    AgentConfig {
        metro: me.metro.clone(),
        tcp_port: fleet.agent_tcp_port,
        udp_port: fleet.agent_udp_port,
        peers: mesh
            .iter()
            .filter(|p| p.metro != me.metro)
            .map(|p| Peer {
                metro: p.metro.clone(),
                ipv4: p.ipv4,
                ipv6: me.ipv6.and(p.ipv6),
            })
            .collect(), // The Agent's own (compiled-in) limits; tuning them is ticket 15's.
        limits: Default::default(),
        firewall: firewall.cloned(),
        early_traces: early_enabled.agent_early_traces(&me.metro),
    }
}

pub(crate) fn note(notes: &mut Vec<FleetNote>, metro: &str, kind: NoteKind, message: String) {
    eprintln!("pingmesh controller: fleet: {metro}: {message}");
    notes.push(FleetNote {
        metro: metro.to_string(),
        kind,
        message,
    });
}

/// Publishes a new fleet state after storing it, never exposing an empty
/// intermediate fleet. The previous Probes and Metros are cloned under a
/// read lock so readers keep seeing the complete old fleet while `save`
/// runs; the complete new state is then swapped in under one write lock.
/// Returns whether the adopted fleet differs from the old one.
async fn publish_fleet<F, Fut>(
    fleet: &std::sync::RwLock<FleetState>,
    listing: crate::inventory::Listing,
    save: F,
) -> bool
where
    F: FnOnce(Vec<FleetProbe>, Vec<FleetProbe>) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    let (old_probes, old_metros) = {
        let state = fleet.read().unwrap();
        (state.probes.clone(), state.metros.clone())
    };
    if let Err(e) = save(old_probes.clone(), listing.probes.clone()).await {
        eprintln!("pingmesh controller: fleet: storing the fleet: {e:#}");
    }
    let changed = old_probes != listing.probes || old_metros != listing.metros;
    {
        let mut state = fleet.write().unwrap();
        state.probes = listing.probes;
        state.metros = listing.metros;
    }
    changed
}

impl Controller {
    /// Every Probe: the `[[probes]]`, then the fleet's (those with an IPv4
    /// address, in Metro order).
    pub fn probes(&self) -> Vec<ProbeConfig> {
        let config = &self.inner.config;
        let mut out = config.probes.clone();
        let fleet = self.inner.fleet.read().unwrap();
        for p in &fleet.probes {
            if out.iter().any(|q| q.metro == p.metro) {
                continue;
            }
            out.extend(probe_config(&config.fleet, &fleet.metros, p));
        }
        out
    }

    /// The Inventory's Metros (name, continent, position), in Inventory
    /// order.
    pub(crate) fn inventory_metros(&self) -> Vec<MetroConfig> {
        self.inner.fleet.read().unwrap().metros.clone()
    }

    /// Takes `listing` as the fleet from now on: records a Rebuild for
    /// every Probe whose instance (CSV: address) changed, and stores it.
    pub(crate) async fn adopt(&self, listing: crate::inventory::Listing) {
        // A new instance in a Metro is a Rebuild, however it came about.
        if let Err(e) = self.observe_replacements(&listing.probes).await {
            eprintln!("pingmesh controller: fleet: noticing replaced Probes: {e:#}");
        }
        let store = &self.inner.store;
        let changed = publish_fleet(&self.inner.fleet, listing, |old, new| async move {
            save(store, &old, &new).await
        })
        .await;
        // Only an actual fleet change can change the cached read models
        // (the Probe list, Mesh membership, addresses and Metro order). A
        // round that adopted the same Inventory leaves cached models and
        // in-flight loads alone.
        if changed {
            self.bump_data_epoch();
        }
    }

    /// One fleet reconciliation round (see [`crate::fleet`]). Returns the
    /// round's notes, which the Probe list also shows. Without a Cloud or
    /// without `fleet.metros`, does nothing.
    pub async fn reconcile_fleet(&self) -> Vec<FleetNote> {
        self.reconcile(self.primary_role()).await
    }

    /// Only step 1 of a round: learn the fleet from the Cloud, change
    /// nothing. A starting Controller does this before its first
    /// collection round, so Agents that are already running are pulled
    /// (and so known installed) before the first full round.
    pub async fn refresh_fleet(&self) -> Vec<FleetNote> {
        self.reconcile(None).await
    }

    async fn reconcile(&self, role: Option<PrimaryRole>) -> Vec<FleetNote> {
        // `adopt` bumps the data epoch itself when the fleet actually
        // changed; a no-op round (the common case) must not clear the read
        // cache or unregister in-flight loads every reconcile interval.
        match self.inner.config.fleet.inventory {
            InventorySource::Csv => self.reconcile_csv(role).await,
            InventorySource::Vultr => self.reconcile_vultr(role).await,
        }
    }

    /// One round with the Vultr Inventory (see the module doc).
    async fn reconcile_vultr(&self, role: Option<PrimaryRole>) -> Vec<FleetNote> {
        let config = &self.inner.config;
        let fleet = &config.fleet;
        let Some(cloud) = self.inner.cloud.clone() else {
            return Vec::new();
        };
        if !fleet.is_active() {
            return Vec::new();
        }
        let mut notes = Vec::new();
        let instances = match cloud.instances(&fleet.tag).await {
            Ok(i) => i,
            Err(e) => {
                note(
                    &mut notes,
                    "",
                    NoteKind::CloudError,
                    format!("listing the fleet: {e}; keeping the last known fleet"),
                );
                self.inner.fleet.write().unwrap().report = notes.clone();
                return notes;
            }
        };
        let wanted: HashMap<&str, &MetroConfig> =
            fleet.metros.iter().map(|m| (m.id.as_str(), m)).collect();
        let mut by_metro: HashMap<String, FleetProbe> = HashMap::new();
        for i in &instances {
            if !wanted.contains_key(i.region.as_str()) {
                note(
                    &mut notes,
                    &i.region,
                    NoteKind::Extra,
                    format!(
                        "Probe {} ({}) is not in fleet.metros; it is left alone. \
                         Delete it with `pingmesh controller delete-probe`",
                        i.id, i.label
                    ),
                );
            } else if let Some(first) = by_metro.get(&i.region) {
                note(
                    &mut notes,
                    &i.region,
                    NoteKind::Extra,
                    format!(
                        "a second instance {} ({}) besides the Probe {}; it is left alone",
                        i.id, i.label, first.instance_id
                    ),
                );
            } else {
                by_metro.insert(i.region.clone(), FleetProbe::of(i));
            }
        }

        for m in &fleet.metros {
            if by_metro.contains_key(&m.id) {
                continue;
            }
            match &role {
                Some(role) => {
                    if let Some(p) = self.create_probe(role, cloud.as_ref(), m, &mut notes).await {
                        by_metro.insert(m.id.clone(), p);
                    }
                }
                None => note(
                    &mut notes,
                    &m.id,
                    NoteKind::Skipped,
                    if self.primary_role().is_some() {
                        "no Probe yet; created on the next round".into()
                    } else {
                        "no Probe yet; the Primary creates it".into()
                    },
                ),
            }
        }

        let probes = in_metro_order(&fleet.metros, by_metro);
        self.adopt(crate::inventory::Listing {
            metros: fleet.metros.clone(),
            probes: probes.clone(),
        })
        .await;

        if let Some(role) = &role {
            // Before the install: the group has to let the Controller in
            // and let the new Probe's peers in before they ping it.
            self.reconcile_firewall(role, cloud.as_ref(), &probes, &instances, &mut notes)
                .await;
            self.install_and_push(role, &probes, &mut notes).await;
        }
        self.inner.fleet.write().unwrap().report = notes.clone();
        notes
    }

    async fn create_probe(
        &self,
        role: &PrimaryRole,
        cloud: &dyn Cloud,
        m: &MetroConfig,
        notes: &mut Vec<FleetNote>,
    ) -> Option<FleetProbe> {
        let fleet = &self.inner.config.fleet;
        let plan = match &m.plan {
            Some(pinned) => pinned.clone(),
            None => {
                let plans = match cloud.plans_in(&m.id).await {
                    Ok(p) => p,
                    Err(e) => {
                        note(
                            notes,
                            &m.id,
                            NoteKind::Skipped,
                            format!("skipped: the Cloud cannot list plans there: {e}"),
                        );
                        return None;
                    }
                };
                match select_plan(&plans) {
                    Some(p) => p.id.clone(),
                    None => {
                        note(
                            notes,
                            &m.id,
                            NoteKind::Skipped,
                            format!(
                                "skipped: no qualifying plan (shared CPU with public IPv4) among {}",
                                if plans.is_empty() {
                                    "none".to_string()
                                } else {
                                    plans
                                        .iter()
                                        .map(|p| p.id.as_str())
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                }
                            ),
                        );
                        return None;
                    }
                }
            }
        };
        let new = new_instance(fleet, &m.id, &plan);
        match cloud.create_instance(role, &new).await {
            Ok(i) => {
                note(
                    notes,
                    &m.id,
                    NoteKind::Created,
                    format!("created Probe {} on plan {plan}", i.id),
                );
                Some(FleetProbe::of(&i))
            }
            Err(e) => {
                note(
                    notes,
                    &m.id,
                    NoteKind::Skipped,
                    format!("skipped: the Cloud refused to create it on plan {plan}: {e}"),
                );
                None
            }
        }
    }

    pub(crate) async fn install_and_push(
        &self,
        role: &PrimaryRole,
        probes: &[FleetProbe],
        notes: &mut Vec<FleetNote>,
    ) {
        let fleet = &self.inner.config.fleet;
        let transport = &self.inner.transport;
        // A successful pull marks an Agent installed even before the
        // periodic checkpoint has written it to ClickHouse, so read the
        // in-memory ingest state (loaded from the checkpoints at startup).
        let pulled = self.ingest_snapshot().1;
        // A pull from before a Probe's last Rebuild was of the old VM.
        let rebuilt = match crate::rebuild::last_rebuilds(&self.inner.store, None).await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("pingmesh controller: fleet: reading Rebuilds: {e:#}");
                HashMap::new()
            }
        };
        let binary = match &fleet.agent_binary {
            Some(b) => Ok(b.clone()),
            None => std::env::current_exe().context("finding this binary"),
        };
        let metros = self.inventory_metros();
        let mut ready: Vec<&FleetProbe> = Vec::new();
        for p in probes {
            let Some(probe) = probe_config(fleet, &metros, p) else {
                continue; // no address yet
            };
            let since_rebuild = |t: i64, at_rebuild_too: bool| {
                rebuilt
                    .get(&p.metro)
                    .is_none_or(|&r| t > r || (at_rebuild_too && t == r))
            };
            let installed = self
                .inner
                .fleet
                .read()
                .unwrap()
                .installed
                .get(&p.metro)
                .is_some_and(|(id, at)| *id == p.instance_id && since_rebuild(*at, true))
                || pulled
                    .get(&p.metro)
                    .is_some_and(|&t| since_rebuild(t, false));
            if !installed {
                let result = match &binary {
                    Ok(b) => transport
                        .install_agent(role, &probe, b)
                        .await
                        .map_err(|e| e.to_string()),
                    Err(e) => Err(format!("{e:#}")),
                };
                if let Err(e) = result {
                    note(
                        notes,
                        &p.metro,
                        NoteKind::InstallFailed,
                        format!("installing the Agent: {e}; retrying next round"),
                    );
                    continue;
                }
                let mut state = self.inner.fleet.write().unwrap();
                state.installed.insert(
                    p.metro.clone(),
                    (p.instance_id.clone(), self.inner.clock.now()),
                );
                // A fresh install may have no config yet (a rebuilt VM).
                state.pushed.remove(&p.metro);
            }
            ready.push(p);
        }
        let firewall = crate::host_firewall::wanted(&self.inner.config, notes);
        let early_enabled = &self.inner.config.traces.early_enabled;
        for me in &ready {
            let want = agent_config(fleet, me, &ready, firewall.as_ref(), early_enabled);
            if self
                .inner
                .fleet
                .read()
                .unwrap()
                .pushed
                .get(&me.metro)
                .is_some_and(|(instance, config)| *instance == me.instance_id && *config == want)
            {
                continue;
            }
            let Some(probe) = probe_config(fleet, &metros, me) else {
                continue;
            };
            let distribution = self.inner.config.config_pull.distribution;
            let pull_enabled = self.inner.config.config_pull.is_enabled();
            let mut publish_failed = false;
            if pull_enabled && distribution != ConfigDistribution::Ssh {
                match crate::config_pull::ensure_generation(
                    &self.inner.config,
                    &me.metro,
                    &want,
                    self.inner.clock.now(),
                ) {
                    Ok(Some(env)) => {
                        eprintln!(
                            "pingmesh controller: fleet: {}: published signed config generation {} ({})",
                            me.metro, env.generation, env.payload_sha256
                        );
                    }
                    Ok(None) => {}
                    Err(e) => {
                        note(
                            notes,
                            &me.metro,
                            NoteKind::PushFailed,
                            format!(
                                "publishing the signed config generation: {e}; retrying next round"
                            ),
                        );
                        publish_failed = true;
                        if distribution == ConfigDistribution::Pull {
                            continue;
                        }
                        // In dual mode SSH apply-config remains the rollback
                        // path: keep pushing even when publishing fails.
                    }
                }
            }
            if pull_enabled && distribution == ConfigDistribution::Pull {
                // Pull-only distribution: the signed generation above is the
                // whole config push. Keep SSH for exports/traces/upgrades.
                self.inner
                    .fleet
                    .write()
                    .unwrap()
                    .pushed
                    .insert(me.metro.clone(), (me.instance_id.clone(), want));
                continue;
            }
            match transport.apply_config(role, &probe, &want).await {
                Ok(()) => {
                    if !publish_failed {
                        // If publishing failed in dual mode, leave the pushed
                        // cache unset so the next reconcile retries signing as
                        // well as the idempotent SSH push.
                        self.inner
                            .fleet
                            .write()
                            .unwrap()
                            .pushed
                            .insert(me.metro.clone(), (me.instance_id.clone(), want));
                    }
                }
                Err(e) => note(
                    notes,
                    &me.metro,
                    NoteKind::PushFailed,
                    format!("pushing the peer list: {e}; retrying next round"),
                ),
            }
        }
    }

    /// The explicit command: deletes the Probe in `metro`, which must not
    /// be in `fleet.metros` any more (a wanted Metro would only be created
    /// again; Rebuild replaces a Probe). Returns the deleted instance's id.
    pub async fn delete_probe(&self, role: &PrimaryRole, metro: &str) -> anyhow::Result<String> {
        let fleet = &self.inner.config.fleet;
        let cloud = self
            .inner
            .cloud
            .clone()
            .context("this Controller has no Cloud interface")?;
        anyhow::ensure!(
            !fleet.metros.iter().any(|m| m.id == metro),
            "{metro} is still in fleet.metros; remove it from the config first"
        );
        let instances = cloud
            .instances(&fleet.tag)
            .await
            .context("listing the fleet")?;
        let found: Vec<&Instance> = instances.iter().filter(|i| i.region == metro).collect();
        let instance = match found.as_slice() {
            [one] => *one,
            [] => anyhow::bail!("no Probe in {metro}"),
            many => anyhow::bail!(
                "several instances in {metro} ({}); delete the wrong ones by hand",
                many.iter()
                    .map(|i| i.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        cloud
            .delete_instance(role, &instance.id)
            .await
            .with_context(|| format!("deleting {} in {metro}", instance.id))?;
        eprintln!(
            "pingmesh controller: fleet: {metro}: deleted Probe {}",
            instance.id
        );
        Ok(instance.id.clone())
    }

    /// The Probe list: every Probe with its addresses, plan, last
    /// successful pull and cursor lag, and the last reconcile round's notes.
    pub async fn probe_list(&self) -> anyhow::Result<ProbeList> {
        let store = &self.inner.store;
        let now = self.inner.clock.now();
        // Cursors and last-pull times live in memory for normal operation;
        // the Probe list sees them fresh without querying ClickHouse, which
        // only holds the periodic checkpoints.
        let (cursors, pulls) = self.ingest_snapshot();
        let mut rebuilds = crate::rebuild::marks(store, &crate::rebuild::MarkQuery::default())
            .await?
            .into_iter()
            .fold(HashMap::<String, Vec<_>>::new(), |mut by, m| {
                by.entry(m.metro.clone()).or_default().push(m);
                by
            });
        let config = &self.inner.config;
        let (fleet_probes, metros, report) = {
            let f = self.inner.fleet.read().unwrap();
            (f.probes.clone(), f.metros.clone(), f.report.clone())
        };
        let csv = config.fleet.inventory == InventorySource::Csv;
        let alerts = self.alerts_view().await?;
        let all = self.probes();
        // In the same order as every other view.
        let probes = crate::order::display_order(&all)
            .into_iter()
            .cloned()
            .map(|p| {
                let silence = alerts
                    .silences
                    .iter()
                    .find(|s| s.metro == p.metro && s.from <= now);
                let from_fleet = fleet_probes.iter().find(|f| {
                    f.metro == p.metro && !config.probes.iter().any(|c| c.metro == p.metro)
                });
                let metro = metros.iter().find(|m| m.id == p.metro);
                let cursor = cursors.get(&p.metro).cloned();
                let cursor_lag_secs = cursor
                    .as_deref()
                    .and_then(|c| c.parse::<i64>().ok())
                    .map(|start| now - (start + WINDOW_SECS));
                ProbeRow {
                    name: metro.map(|m| m.name.clone()),
                    continent: metro
                        .and_then(|m| crate::order::trimmed_continent(&m.continent))
                        .map(str::to_string),
                    source: match (from_fleet, csv) {
                        (None, _) => "config",
                        (Some(_), true) => "csv",
                        (Some(_), false) => "fleet",
                    },
                    // A CSV Probe's "instance" is its addresses.
                    instance_id: from_fleet.filter(|_| !csv).map(|f| f.instance_id.clone()),
                    plan: from_fleet.map(|f| f.plan.clone()).filter(|p| !p.is_empty()),
                    ipv4: from_fleet.and_then(|f| f.ipv4),
                    ipv6: p.ipv6,
                    address: p.address.clone(),
                    last_pull: pulls.get(&p.metro).copied(),
                    cursor,
                    cursor_lag_secs,
                    rebuilds: rebuilds.remove(&p.metro).unwrap_or_default(),
                    silenced_until: silence.map(|s| s.until),
                    silence_reason: silence.map(|s| s.reason.clone()),
                    metro: p.metro,
                }
            })
            .collect();
        Ok(ProbeList {
            now,
            probes,
            report,
            webhooks: alerts.webhooks,
            min_firing_alerts_per_metro: alerts.min_firing_alerts_per_metro,
            silences: alerts.silences,
        })
    }

    /// Runs [`Self::reconcile_fleet`] every `fleet.reconcile_interval_secs`,
    /// forever. It starts with [`Self::refresh_fleet`] and waits for one
    /// collection round before the first full round, so Agents that are
    /// already running are pulled, not installed again.
    pub async fn run_fleet(self) {
        let scope = crate::query::QueryScope::background(crate::query::QueryOrigin::Collector, None);
        crate::query::in_scope(scope, async move {
            let config = &self.inner.config;
            self.refresh_fleet().await;
            let first = config.collector.interval_secs + config.ssh.command_timeout_secs;
            tokio::time::sleep(std::time::Duration::from_secs(first)).await;
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(
                config.fleet.reconcile_interval_secs.max(1),
            ));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                self.reconcile_fleet().await;
            }
        })
        .await
    }
}

/// The seed command: fills `fleet.metros` in the config text with every
/// public region the Cloud lists (id, city as the name, continent), and
/// nothing else, keeping the rest of the file as it is. Refuses if the
/// config already lists Metros, so hand-added sites are never overwritten.
pub async fn seed_metros(cloud: &dyn Cloud, config_text: &str) -> anyhow::Result<String> {
    let mut doc: toml_edit::DocumentMut = config_text.parse().context("parsing the config")?;
    if let Some(existing) = doc
        .get("fleet")
        .and_then(|f| f.get("metros"))
        .and_then(|m| m.as_array_of_tables())
        && !existing.is_empty()
    {
        anyhow::bail!(
            "fleet.metros already lists {} Metros; edit them by hand",
            existing.len()
        );
    }
    let regions = cloud.regions().await.context("listing public regions")?;
    let mut metros = toml_edit::ArrayOfTables::new();
    for r in &regions {
        let mut t = toml_edit::Table::new();
        t["id"] = toml_edit::value(r.id.as_str());
        t["name"] = toml_edit::value(r.city.as_str());
        t["continent"] = toml_edit::value(r.continent.as_str());
        // The Map's position: from the shipped table. A region it does not
        // know yet is left without, and the config is refused until the
        // operator adds one (see `metros_without_coordinates`).
        if let Some((lat, lon)) = crate::coordinates::public_region(&r.id) {
            t["latitude"] = toml_edit::value(lat);
            t["longitude"] = toml_edit::value(lon);
        }
        metros.push(t);
    }
    let fleet = doc
        .entry("fleet")
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_mut()
        .context("`fleet` in the config is not a table")?;
    fleet.insert("metros", toml_edit::Item::ArrayOfTables(metros));
    Ok(doc.to_string())
}

/// [`seed_metros`] on the config file at `path`, rewritten in place.
pub async fn seed_metros_file(cloud: &dyn Cloud, path: &std::path::Path) -> anyhow::Result<usize> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let seeded = seed_metros(cloud, &text).await?;
    let count = metro_count(&seeded);
    let missing = metros_without_coordinates(&seeded);
    if !missing.is_empty() {
        eprintln!(
            "pingmesh controller: no coordinates are known for {}: add `latitude` and \
             `longitude` to their [[fleet.metros]] entries (the config is refused until you do)",
            missing.join(", ")
        );
    }
    let tmp = PathBuf::from(format!("{}.seed-tmp", path.display()));
    std::fs::write(&tmp, &seeded).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(count)
}

/// The ids of the `[[fleet.metros]]` in the config text that have no
/// `latitude` and `longitude` of their own.
fn metros_without_coordinates(text: &str) -> Vec<String> {
    let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
        return Vec::new();
    };
    let Some(metros) = doc
        .get("fleet")
        .and_then(|f| f.get("metros"))
        .and_then(|m| m.as_array_of_tables())
    else {
        return Vec::new();
    };
    metros
        .iter()
        .filter(|t| t.get("latitude").is_none() || t.get("longitude").is_none())
        .filter_map(|t| t.get("id").and_then(|i| i.as_str()).map(str::to_string))
        .collect()
}

/// How many `[[fleet.metros]]` the config text lists.
fn metro_count(text: &str) -> usize {
    text.parse::<toml_edit::DocumentMut>()
        .ok()
        .and_then(|d| {
            d.get("fleet")
                .and_then(|f| f.get("metros"))
                .and_then(|m| m.as_array_of_tables())
                .map(|a| a.len())
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fleet_with_key() -> FleetConfig {
        FleetConfig {
            ssh_user: "root".into(),
            controller_ssh_keys: vec!["ssh-ed25519 AAAAkey controller".into()],
            ..Default::default()
        }
    }

    #[test]
    fn cloud_init_installs_and_runs_the_shared_probe_tuning_script() {
        let ud = cloud_init(&fleet_with_key());
        let expected_indented: String = PROBE_TUNING_SCRIPT
            .lines()
            .map(|l| {
                if l.is_empty() {
                    "\n".to_string()
                } else {
                    format!("      {l}\n")
                }
            })
            .collect();
        assert!(
            ud.contains(&format!(
                "write_files:\n  - path: {PROBE_TUNING_PATH}\n    permissions: '0755'\n    content: |\n{expected_indented}"
            )),
            "{ud}"
        );
        assert!(
            ud.contains(&format!("  - \"{PROBE_TUNING_PATH}\"\n")),
            "{ud}"
        );
        for line in [
            "net.netfilter.nf_conntrack_max = 65536",
            "net.netfilter.nf_conntrack_buckets = 32768",
            "net.netfilter.nf_conntrack_tcp_timeout_established = 300",
            "net.netfilter.nf_conntrack_tcp_timeout_time_wait = 30",
            "net.netfilter.nf_conntrack_tcp_timeout_fin_wait = 30",
            "net.netfilter.nf_conntrack_tcp_timeout_close = 5",
            "net.netfilter.nf_conntrack_tcp_timeout_syn_sent = 30",
            "net.netfilter.nf_conntrack_tcp_timeout_syn_recv = 30",
            "net.netfilter.nf_conntrack_tcp_timeout_last_ack = 15",
            "net.netfilter.nf_conntrack_udp_timeout = 15",
            "net.netfilter.nf_conntrack_icmp_timeout = 15",
            "net.netfilter.nf_conntrack_generic_timeout = 120",
            "net.ipv4.tcp_max_syn_backlog = 4096",
            "net.core.netdev_max_backlog = 4096",
            "net.ipv4.tcp_max_tw_buckets = 65536",
            "net.ipv4.tcp_fin_timeout = 15",
            "net.ipv4.ip_local_port_range = 10240 65535",
            "options nf_conntrack hashsize=32768",
        ] {
            assert!(ud.contains(line), "cloud-init lacks {line}:\n{ud}");
        }
    }

    /// A no-op reconcile whose save is paused must leave the old complete
    /// fleet visible to concurrent readers and never publish an empty
    /// intermediate state.
    #[tokio::test]
    async fn a_paused_no_op_fleet_publication_keeps_the_old_probes_and_metros_visible() {
        use crate::inventory::Listing;
        use std::sync::Arc;
        use tokio::sync::Notify;

        let metros = vec![MetroConfig {
            id: "ams".into(),
            name: "Amsterdam".into(),
            continent: "Europe".into(),
            plan: None,
            latitude: Some(52.0),
            longitude: Some(5.0),
        }];
        let probes = vec![FleetProbe {
            metro: "ams".into(),
            instance_id: "203.0.113.10".into(),
            plan: String::new(),
            ipv4: Some("203.0.113.10".parse().unwrap()),
            ipv6: None,
        }];
        let fleet = Arc::new(std::sync::RwLock::new(FleetState {
            metros: metros.clone(),
            probes: probes.clone(),
            ..Default::default()
        }));
        let listing = Listing {
            metros: metros.clone(),
            probes: probes.clone(),
        };
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let task = {
            let fleet = Arc::clone(&fleet);
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            tokio::spawn(async move {
                publish_fleet(&fleet, listing, move |_old, _new| async move {
                    entered.notify_one();
                    release.notified().await;
                    Ok(())
                })
                .await
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
            .await
            .expect("save paused at the gate");

        // A concurrent reader during save sees the complete old fleet.
        {
            let state = fleet.read().unwrap();
            assert_eq!(
                state.probes, probes,
                "readers see the old Probes during save"
            );
            assert_eq!(
                state.metros, metros,
                "readers see the old Metros during save"
            );
        }
        release.notify_one();
        let changed = tokio::time::timeout(std::time::Duration::from_secs(10), task)
            .await
            .expect("publication finishes")
            .unwrap();
        assert!(
            !changed,
            "the unchanged fleet is a no-op for cache invalidation"
        );
        let state = fleet.read().unwrap();
        assert_eq!(state.probes, probes);
        assert_eq!(state.metros, metros);
    }
}
