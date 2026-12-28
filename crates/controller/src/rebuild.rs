//! Rebuild: replacing a Probe's VM (spec, "Fleet and firewall
//! reconciliation"; ADR-0001; ticket 14).
//!
//! A Probe is identified by its Metro, so a Rebuild keeps its Matrix row
//! and column and all its history. What restarts are the Probe's Baselines:
//! the new VM may route differently.
//!
//! **The command** ([`Controller::rebuild_probe`], `pingmesh controller
//! rebuild-probe --metro M`), Primary only:
//! 1. finds the Probe's one instance in the Cloud (the Metro must be in
//!    `fleet.metros`);
//! 2. makes one [`crate::cloud::Cloud::replace_instance`] call, asking for
//!    the same kind of VM as a created Probe (same plan, or the Metro's
//!    pin; cloud-init with the Controllers' keys);
//! 3. records the Rebuild in `probe_rebuilds`, at the Clock's time;
//! 4. installs the Agent on the new VM and pushes every Agent its peer list
//!    with the new addresses (a VM that is still booting refuses SSH: that
//!    is reported, and the next reconcile round finishes it).
//!
//! **Record only** ([`Controller::record_rebuild`], `rebuild-probe
//! --record-only --metro M`), Primary only, with either Inventory: for a VM
//! rebuilt behind the same address or instance (by hand, or the Vultr
//! console's reinstall). It records the Rebuild without any Cloud call,
//! then installs the Agent and pushes peer lists as step 4 above. With the
//! CSV Inventory a new address is noticed on its own (see
//! [`crate::inventory`]). It is recorded in the Primary's ClickHouse only:
//! the other Controller cannot notice a VM rebuilt behind the same address,
//! so its Baselines for that Probe carry on.
//!
//! **Noticing.** Every reconcile round, on any Controller, compares the
//! instance in each Metro with the last one stored in `probes`. A different
//! one is a replaced VM, whoever replaced it (the command, a person in the
//! Vultr console): if no Rebuild is recorded for it yet, one is recorded at
//! the Clock's time, with `observed = 1`. That is how the Controller that
//! is not the Primary learns of a Rebuild (each Controller has its own
//! ClickHouse and never coordinates), and how a running Controller learns of
//! one made by the command in another process. Its time is when the
//! Controller looked, up to one reconcile interval after the real one.
//!
//! ```sql
//! CREATE TABLE probe_rebuilds (
//!     metro           String,
//!     rebuilt_at      DateTime('UTC'),   -- by the Controller's Clock
//!     old_instance_id String,
//!     new_instance_id String,
//!     plan            String,
//!     observed        UInt8,             -- 1: noticed, not made by this Controller
//!     recorded_at     DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
//! ) ENGINE = ReplacingMergeTree(recorded_at)
//! ORDER BY (metro, new_instance_id);     -- one row per replacement
//! ```
//!
//! The history is kept for good (it is a handful of rows per Probe).
//!
//! **Effect on states.** A Pair counts as rebuilt at the later of its two
//! Probes' last Rebuilds (at or before the Window being judged, so a past
//! Window is judged as it was then): from [`crate::state::BaselineSpan::after_rebuild`],
//! for 24 h it has no Baseline (only loss makes it Degraded), and after that
//! its Baseline merges only Windows that start at or after the Rebuild.
//! [`Controller::baselines`] reads one span per distinct Rebuild time, so
//! a Probe rebuilt in the last 7 days costs one more merge of the span,
//! for that Probe's Pairs alone.
//!
//! **JSON.** `GET /api/rebuilds?metro=ams,fra&from=T&to=U` lists the
//! Rebuilds of those Probes (all Probes if `metro` is absent) with `from <=
//! at < to` (each bound optional, Unix seconds), oldest first, as
//! `{"rebuilds": [RebuildMark]}`. A Pair's timeline draws the marks for its
//! two Probes over the range it shows.

use std::collections::{BTreeSet, HashMap};

use anyhow::Context;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use crate::Controller;
use crate::read_error;
use crate::fleet::{FleetNote, FleetProbe, NoteKind, new_instance, note, save};
use crate::primary::PrimaryRole;
use crate::state::BaselineSpan;
use crate::store::Store;

const SCHEMA: &[&str] = &["CREATE TABLE IF NOT EXISTS probe_rebuilds (
        metro           String,
        rebuilt_at      DateTime('UTC'),
        old_instance_id String,
        new_instance_id String,
        plan            String,
        observed        UInt8,
        recorded_at     DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
    ) ENGINE = ReplacingMergeTree(recorded_at)
    ORDER BY (metro, new_instance_id)"];

pub(crate) async fn prepare(store: &Store) -> anyhow::Result<()> {
    for ddl in SCHEMA {
        store.run_ddl(ddl, &[], None, true).await?;
    }
    Ok(())
}

/// One Rebuild, for the Probe list and for Pair timelines.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RebuildMark {
    pub metro: String,
    /// When the Rebuild happened (or was noticed, see `observed`), Unix
    /// seconds.
    pub at: i64,
    pub old_instance_id: String,
    pub new_instance_id: String,
    pub plan: String,
    /// This Controller noticed the new VM; it did not make the Rebuild.
    pub observed: bool,
}

/// What [`Controller::rebuild_probe`] did.
#[derive(Debug)]
pub struct Rebuilt {
    pub metro: String,
    pub old_instance_id: String,
    pub new_instance_id: String,
    /// By the Clock, Unix seconds.
    pub rebuilt_at: i64,
    /// What installing the Agent and pushing the peer lists reported (a
    /// failure here is retried by the next reconcile round).
    pub notes: Vec<FleetNote>,
}

/// Which Rebuilds to list: of these Probes (all if empty), with `from <= at
/// < to`.
#[derive(Default, Clone, Debug)]
pub struct MarkQuery {
    pub metros: Vec<String>,
    pub from: Option<i64>,
    pub to: Option<i64>,
}

#[derive(Serialize, Deserialize)]
struct Row {
    metro: String,
    at: i64,
    old_instance_id: String,
    new_instance_id: String,
    plan: String,
    observed: u8,
}

pub(crate) async fn marks(store: &Store, q: &MarkQuery) -> anyhow::Result<Vec<RebuildMark>> {
    let rows: Vec<Row> = store
        .select(
            "SELECT metro, toInt64(toUnixTimestamp(rebuilt_at)) AS at, old_instance_id,
                    new_instance_id, plan, observed
             FROM probe_rebuilds FINAL
             WHERE (empty({metros:Array(String)}) OR has({metros:Array(String)}, metro))
               AND at >= {from:Int64} AND at < {to:Int64}
             ORDER BY at, metro
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[
                (
                    "metros",
                    format!(
                        "[{}]",
                        q.metros
                            .iter()
                            .map(|m| format!("'{}'", m.replace('\\', "\\\\").replace('\'', "\\'")))
                            .collect::<Vec<_>>()
                            .join(",")
                    ),
                ),
                ("from", q.from.unwrap_or(i64::MIN / 2).to_string()),
                ("to", q.to.unwrap_or(i64::MAX / 2).to_string()),
            ],
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| RebuildMark {
            metro: r.metro,
            at: r.at,
            old_instance_id: r.old_instance_id,
            new_instance_id: r.new_instance_id,
            plan: r.plan,
            observed: r.observed != 0,
        })
        .collect())
}

/// Each Probe's last Rebuild at or before `as_of` (any time if `None`),
/// Unix seconds.
pub(crate) async fn last_rebuilds(
    store: &Store,
    as_of: Option<i64>,
) -> anyhow::Result<HashMap<String, i64>> {
    #[derive(Deserialize)]
    struct Last {
        metro: String,
        at: i64,
    }
    let rows: Vec<Last> = store
        .select(
            "SELECT metro, toInt64(toUnixTimestamp(max(rebuilt_at))) AS at
             FROM probe_rebuilds FINAL
             WHERE toUnixTimestamp(rebuilt_at) <= {as_of:Int64}
             GROUP BY metro
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[("as_of", as_of.unwrap_or(i64::MAX / 2).to_string())],
        )
        .await?;
    Ok(rows.into_iter().map(|r| (r.metro, r.at)).collect())
}

async fn record(store: &Store, mark: &RebuildMark) -> anyhow::Result<()> {
    let body = serde_json::json!({
        "metro": mark.metro,
        "rebuilt_at": mark.at,
        "old_instance_id": mark.old_instance_id,
        "new_instance_id": mark.new_instance_id,
        "plan": mark.plan,
        "observed": u8::from(mark.observed),
    })
    .to_string();
    store
        .run_write(
            "INSERT INTO probe_rebuilds
                 (metro, rebuilt_at, old_instance_id, new_instance_id, plan, observed)
             FORMAT JSONEachRow",
            &[],
            Some(body),
            true,
        )
        .await?;
    Ok(())
}

/// The instance id each Metro's Probe had when last stored in `probes`,
/// including Probes that have since vanished.
async fn last_instance_ids(store: &Store) -> anyhow::Result<HashMap<String, String>> {
    #[derive(Deserialize)]
    struct Last {
        metro: String,
        instance_id: String,
    }
    let rows: Vec<Last> = store
        .select("SELECT metro, instance_id FROM probes FINAL", &[])
        .await?;
    Ok(rows.into_iter().map(|r| (r.metro, r.instance_id)).collect())
}

/// The Baselines of one Window, as the Matrix needs them: each Pair's
/// Baseline is `None` until it has one.
pub(crate) struct Baselines {
    /// Pairs with no Rebuild in effect: the trailing span.
    default: HashMap<(String, String), f64>,
    /// Each Rebuild time that narrows the span, with the Baselines merged
    /// from it on.
    narrowed: HashMap<i64, HashMap<(String, String), f64>>,
    /// Each Probe's last Rebuild at or before the Window.
    rebuilds: HashMap<String, i64>,
    /// First Window start without the Rebuild's 24 h, for a Rebuild time.
    window_start: i64,
}

impl Baselines {
    /// The Baseline, in ms, of the Pair `source` -> `destination`: `None`
    /// if the Pair has none (no history, or within 24 h of a Rebuild of
    /// either Probe).
    pub fn of(&self, source: &str, destination: &str) -> Option<f64> {
        let pair = (source.to_string(), destination.to_string());
        let rebuilt_at = [source, destination]
            .iter()
            .filter_map(|m| self.rebuilds.get(*m))
            .max()
            .copied();
        match rebuilt_at {
            None => self.default.get(&pair).copied(),
            Some(r) if self.window_start < r + crate::state::REBUILD_LOSS_ONLY_SECS => None,
            Some(r) => match self.narrowed.get(&r) {
                Some(merged) => merged.get(&pair).copied(),
                // The Rebuild is older than the trailing span.
                None => self.default.get(&pair).copied(),
            },
        }
    }

    /// The trailing-span Baseline (ignoring Rebuilds), as the Pair page
    /// uses it. The Matrix uses [`Self::of`], which restarts a Pair's
    /// Baseline at its Probes' last Rebuild.
    pub(crate) fn default_of(&self, source: &str, destination: &str) -> Option<f64> {
        self.default
            .get(&(source.to_string(), destination.to_string()))
            .copied()
    }

    /// An estimate of the memory this answer occupies in the read cache.
    pub(crate) fn estimated_bytes(&self) -> usize {
        let map = |m: &HashMap<(String, String), f64>| -> usize {
            m.iter()
                .map(|((s, d), _)| s.len() + d.len() + 32)
                .sum::<usize>()
                + m.capacity() * 16
        };
        256 + map(&self.default)
            + self.narrowed.values().map(map).sum::<usize>()
            + self.narrowed.capacity() * 16
            + self.rebuilds.keys().map(|m| m.len() + 24).sum::<usize>()
    }
}

impl Controller {
    /// The Baselines for the Matrix of one Mesh and protocol in the Window
    /// at `window_start` (see the module doc), cached for the data epoch and
    /// coalesced with concurrent requests. The Pair page reuses the selected
    /// protocol's answer instead of merging the same seven days again.
    pub(crate) async fn baselines(
        &self,
        family: pingmesh_export::Family,
        protocol: pingmesh_export::Protocol,
        window_start: i64,
    ) -> anyhow::Result<std::sync::Arc<Baselines>> {
        let key = crate::cache::ReadKey::Baselines {
            family,
            protocol,
            window: window_start,
        };
        let cached = self
            .inner
            .read_cache
            .get_or_load(key, self.inner.clock.as_ref(), || async {
                Ok(crate::cache::Cached::Baselines(std::sync::Arc::new(
                    self.baselines_uncached(family, protocol, window_start)
                        .await?,
                )))
            })
            .await?;
        match cached {
            crate::cache::Cached::Baselines(baselines) => Ok(baselines),
            _ => unreachable!("a Baselines key holds Baselines"),
        }
    }

    async fn baselines_uncached(
        &self,
        family: pingmesh_export::Family,
        protocol: pingmesh_export::Protocol,
        window_start: i64,
    ) -> anyhow::Result<Baselines> {
        let store = &self.inner.store;
        let thresholds = &self.inner.config.thresholds;
        let p50s = |merged: Vec<crate::store::MergedPair>| -> HashMap<(String, String), f64> {
            merged
                .into_iter()
                .filter_map(|p| {
                    let p50 = crate::matrix::p50_ms(&p.histogram)?;
                    Some(((p.source, p.destination), p50))
                })
                .collect()
        };
        let rebuilds = last_rebuilds(store, Some(window_start)).await?;
        let trailing = BaselineSpan::trailing(window_start, thresholds);
        let default = p50s(
            crate::history::merged_histograms(
                store,
                family,
                protocol,
                &trailing,
                None,
                crate::store::ReadThreads::Default,
            )
            .await?,
        );
        let mut narrowed = HashMap::new();
        for r in rebuilds.values().copied().collect::<BTreeSet<_>>() {
            // `None`: within 24 h, no Baseline. The same span as the
            // trailing one: the Rebuild is older than it.
            let Some(span) = BaselineSpan::after_rebuild(window_start, thresholds, Some(r)) else {
                continue;
            };
            if span == trailing {
                continue;
            }
            // Only Pairs whose later Rebuild is this one are judged by this
            // span ([`Baselines::of`]). The span lies inside the trailing
            // one, so every Pair with a Ping in it is in `default`.
            let cut: Vec<(String, String)> = default
                .keys()
                .filter(|(s, d)| rebuilds.get(s).max(rebuilds.get(d)) == Some(&r))
                .cloned()
                .collect();
            if cut.is_empty() {
                narrowed.insert(r, HashMap::new());
                continue;
            }
            let merged = crate::history::merged_histograms(
                store,
                family,
                protocol,
                &span,
                Some(&cut),
                crate::store::ReadThreads::Default,
            )
            .await?;
            narrowed.insert(r, p50s(merged));
        }
        Ok(Baselines {
            default,
            narrowed,
            rebuilds,
            window_start,
        })
    }

    /// The Rebuilds `q` asks for, oldest first: what a Pair's timeline
    /// draws as marks (the same as `GET /api/rebuilds`).
    pub async fn rebuild_marks(&self, q: &MarkQuery) -> anyhow::Result<Vec<RebuildMark>> {
        marks(&self.inner.store, q).await
    }

    /// Records a Rebuild for every Probe whose instance is not the one last
    /// stored for its Metro and has no Rebuild recorded yet. Part of every
    /// reconcile round, before the new fleet is stored.
    pub(crate) async fn observe_replacements(&self, probes: &[FleetProbe]) -> anyhow::Result<()> {
        let store = &self.inner.store;
        let known = last_instance_ids(store).await?;
        let recorded = marks(store, &MarkQuery::default()).await?;
        let now = self.inner.clock.now();
        let mut changed = false;
        for p in probes {
            let Some(old) = known.get(&p.metro).filter(|old| **old != p.instance_id) else {
                continue;
            };
            if recorded
                .iter()
                .any(|m| m.metro == p.metro && m.new_instance_id == p.instance_id)
            {
                continue;
            }
            record(
                store,
                &RebuildMark {
                    metro: p.metro.clone(),
                    at: now,
                    old_instance_id: old.clone(),
                    new_instance_id: p.instance_id.clone(),
                    plan: p.plan.clone(),
                    observed: true,
                },
            )
            .await?;
            eprintln!(
                "pingmesh controller: fleet: {}: Probe is now instance {} (was {old}): a Rebuild",
                p.metro, p.instance_id
            );
            changed = true;
        }
        if changed {
            self.bump_data_epoch();
        }
        Ok(())
    }

    /// The explicit command: replaces the VM of the Probe in `metro` (see
    /// the module doc). The Metro must be in `fleet.metros` and have
    /// exactly one instance. Nothing is recorded if the Cloud refuses.
    pub async fn rebuild_probe(&self, role: &PrimaryRole, metro: &str) -> anyhow::Result<Rebuilt> {
        // The Probe's Alerts are held back while it is replaced (see
        // `crate::silence`).
        let now = self.inner.clock.now();
        let silenced = crate::silence::begin_op(&self.inner.store, "rebuild", metro, now).await;
        let lease = match silenced.as_ref() {
            Ok(s) => Some(
                crate::silence::OperationLease::start(
                    self.inner.store.clone(),
                    s.clone(),
                    self.inner.clock.clone(),
                )
                .await,
            ),
            Err(_) => None,
        };
        let result = self.rebuild_probe_inner(role, metro).await;
        if result.is_ok() {
            self.bump_data_epoch();
        }
        if let Some(lease) = lease {
            lease.stop().await;
        }
        if let Ok(s) = silenced {
            let now = self.inner.clock.now();
            crate::silence::finish_op_reliably(
                &self.inner.store,
                s,
                result.is_ok(),
                now,
                &format!("rebuilding {metro}"),
            )
            .await;
        }
        result
    }

    async fn rebuild_probe_inner(
        &self,
        role: &PrimaryRole,
        metro: &str,
    ) -> anyhow::Result<Rebuilt> {
        let config = &self.inner.config;
        let fleet = &config.fleet;
        let cloud = self
            .inner
            .cloud
            .clone()
            .context("this Controller has no Cloud interface")?;
        anyhow::ensure!(
            !config.probes.iter().any(|p| p.metro == metro),
            "{metro} is a static [[probes]] entry, which has no VM of ours to replace"
        );
        let wanted = fleet
            .metros
            .iter()
            .find(|m| m.id == metro)
            .with_context(|| {
                format!(
                    "{metro} is not in fleet.metros; only a wanted Metro's Probe is rebuilt \
                 (an unwanted one is deleted with `delete-probe`)"
                )
            })?;
        let instances = cloud
            .instances(&fleet.tag)
            .await
            .context("listing the fleet")?;
        let found: Vec<_> = instances.iter().filter(|i| i.region == metro).collect();
        let old = match found.as_slice() {
            [one] => *one,
            [] => anyhow::bail!("no Probe in {metro} to rebuild (the next reconcile creates it)"),
            many => anyhow::bail!(
                "several instances in {metro} ({}); delete the wrong ones by hand first",
                many.iter()
                    .map(|i| i.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        let plan = wanted.plan.clone().unwrap_or_else(|| old.plan.clone());
        let new = new_instance(fleet, metro, &plan);
        let created = cloud
            .replace_instance(role, &old.id, &new)
            .await
            .with_context(|| format!("replacing {} in {metro}", old.id))?;
        let rebuilt_at = self.inner.clock.now();
        let store = &self.inner.store;
        record(
            store,
            &RebuildMark {
                metro: metro.to_string(),
                at: rebuilt_at,
                old_instance_id: old.id.clone(),
                new_instance_id: created.id.clone(),
                plan: created.plan.clone(),
                observed: false,
            },
        )
        .await
        .with_context(|| {
            format!(
                "the VM was replaced ({} is now {}) but the Rebuild could not be recorded; \
                 the next reconcile round records it",
                old.id, created.id
            )
        })?;
        // The Rebuild mark can already change Baselines; do not let an old
        // answer survive for the install that follows.
        self.bump_data_epoch();

        // The Probe is the new instance from now on.
        let fresh = FleetProbe::of(&created);
        let (old_probes, probes) = {
            let mut state = self.inner.fleet.write().unwrap();
            let old_probes = state.probes.clone();
            match state.probes.iter_mut().find(|p| p.metro == metro) {
                Some(p) => *p = fresh,
                None => state.probes.push(fresh),
            }
            (old_probes, state.probes.clone())
        };
        if let Err(e) = save(store, &old_probes, &probes).await {
            eprintln!("pingmesh controller: fleet: storing the fleet: {e:#}");
        }
        let mut notes = Vec::new();
        note(
            &mut notes,
            metro,
            NoteKind::Rebuilt,
            format!("replaced instance {} by {}", old.id, created.id),
        );
        self.install_and_push(role, &probes, &mut notes).await;
        self.inner.fleet.write().unwrap().report = notes.clone();
        Ok(Rebuilt {
            metro: metro.to_string(),
            old_instance_id: old.id.clone(),
            new_instance_id: created.id,
            rebuilt_at,
            notes,
        })
    }
}

impl Controller {
    /// `rebuild-probe --record-only`: records a Rebuild of the Probe in
    /// `metro` whose VM was rebuilt behind the same address (or instance),
    /// without any Cloud call. Then, as after any Rebuild, installs the
    /// Agent on it and pushes every Agent its peer list (a VM that still
    /// refuses SSH is reported and retried by the next reconcile round).
    ///
    /// The mark's `old_instance_id` is the Probe's instance (CSV: its
    /// addresses) and its `new_instance_id` the same followed by `#` and
    /// the time, so that each such Rebuild is a row of its own.
    pub async fn record_rebuild(&self, role: &PrimaryRole, metro: &str) -> anyhow::Result<Rebuilt> {
        anyhow::ensure!(
            !self.inner.config.probes.iter().any(|p| p.metro == metro),
            "{metro} is a static [[probes]] entry, which has no VM of ours to rebuild"
        );
        let probe = self
            .inner
            .fleet
            .read()
            .unwrap()
            .probes
            .iter()
            .find(|p| p.metro == metro)
            .cloned()
            .with_context(|| format!("{metro} is not in the Inventory"))?;
        let rebuilt_at = self.inner.clock.now();
        let new_instance_id = format!("{}#{rebuilt_at}", probe.instance_id);
        record(
            &self.inner.store,
            &RebuildMark {
                metro: metro.to_string(),
                at: rebuilt_at,
                old_instance_id: probe.instance_id.clone(),
                new_instance_id: new_instance_id.clone(),
                plan: probe.plan.clone(),
                observed: false,
            },
        )
        .await
        .context("recording the Rebuild")?;
        // The mark is stored: clear cached read models before the install.
        self.bump_data_epoch();
        let probes = {
            // The VM behind the same instance has no Agent and no config.
            let mut state = self.inner.fleet.write().unwrap();
            state.installed.remove(metro);
            state.pushed.remove(metro);
            state.probes.clone()
        };
        let mut notes = Vec::new();
        note(
            &mut notes,
            metro,
            NoteKind::Rebuilt,
            format!("recorded a Rebuild of {} (record only)", probe.instance_id),
        );
        self.install_and_push(role, &probes, &mut notes).await;
        self.inner.fleet.write().unwrap().report = notes.clone();
        self.bump_data_epoch();
        Ok(Rebuilt {
            metro: metro.to_string(),
            old_instance_id: probe.instance_id,
            new_instance_id,
            rebuilt_at,
            notes,
        })
    }
}

#[derive(Deserialize)]
pub(crate) struct MarksParams {
    /// Comma-separated Metros.
    metro: Option<String>,
    from: Option<i64>,
    to: Option<i64>,
}

/// `GET /api/rebuilds`.
pub(crate) async fn rebuilds_json(
    State(c): State<Controller>,
    Query(q): Query<MarksParams>,
) -> Response {
    let query = MarkQuery {
        metros: q
            .metro
            .iter()
            .flat_map(|m| m.split(','))
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_string)
            .collect(),
        from: q.from,
        to: q.to,
    };
    match marks(&c.inner.store, &query).await {
        Ok(rebuilds) => axum::Json(serde_json::json!({ "rebuilds": rebuilds })).into_response(),
        Err(e) => read_error::json(&e),
    }
}
