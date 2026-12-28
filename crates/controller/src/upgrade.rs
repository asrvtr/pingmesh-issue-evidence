//! Agent upgrades (Primary only): a rolling rollout of a new Agent binary
//! over the fleet, in bounded concurrent batches.
//!
//! For each Probe, in the Controller's Probe order:
//! 0. **Rollback preparation (only with `rollback`):** [`AgentTransport::clear_agent_windows`]
//!    stops the Agent and removes only its buffered `windows/*.json` files,
//!    preserving `config.json` and `last-export`, before an older Agent that
//!    cannot decode the new export format is installed.
//! 1. **Install:** [`AgentTransport::install_agent`] copies the binary,
//!    rewrites the systemd unit it prints and restarts the service.
//! 2. **Version:** the binary now on the Probe must answer `pingmesh agent
//!    version` with exactly the release's version.
//! 3. **Export:** an ordinary pull of the Probe (stored, cursor moved on,
//!    as in a collection round) must succeed.
//!
//! At most `jobs` Probes are upgraded at once. A batch finishes before the
//! next starts. If any Probe in a batch fails, no later batch starts: the
//! other in-flight Probes finish, every failure is reported, and Probes never
//! started are named. Run it again once the cause is fixed: installing the
//! same release twice is harmless. `jobs = 1` retains the original strictly
//! sequential, stop-at-the-first-failure behaviour.
//!
//! A mixed fleet keeps working meanwhile, because a Controller reads the
//! current export format version and the one before it
//! ([`pingmesh_export::versions`]). That is also why Controllers are
//! upgraded before Agents.
//!
//! The checks show that the new binary runs on the Probe and that its
//! state dir can still be exported. They do not prove the restarted
//! service stays up: an Agent that crashes in `run` shows as a Stale row on
//! the Matrix from the next Window on.
//!
//! [`AgentTransport::install_agent`]: crate::AgentTransport::install_agent

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::Serialize;

use crate::Controller;
use crate::config::ProbeConfig;
use crate::primary::PrimaryRole;

/// The default maximum number of concurrent Probe upgrades from the CLI and
/// deployment scripts. One Probe performs only one SSH operation at a time.
pub const DEFAULT_UPGRADE_JOBS: usize = 4;

/// The Agent being rolled out.
#[derive(Clone, Debug)]
pub struct AgentRelease {
    /// The `pingmesh` binary to install, a local path.
    pub binary: PathBuf,
    /// What it answers to `pingmesh agent version`.
    pub version: String,
}

impl AgentRelease {
    /// The release of the binary at `binary`: runs it locally to learn its
    /// version (Controllers and Probes run the same platform).
    pub async fn of_binary(binary: &Path) -> anyhow::Result<Self> {
        let out = tokio::process::Command::new(binary)
            .args(["agent", "version"])
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .with_context(|| format!("running {} agent version", binary.display()))?;
        if !out.status.success() {
            bail!(
                "{} agent version failed ({}): {}",
                binary.display(),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(Self {
            binary: binary.to_path_buf(),
            version: String::from_utf8_lossy(&out.stdout).trim().to_string(),
        })
    }

    /// The export format version named by this release's `agent version`
    /// line (`pingmesh x.y.z (export format N)`), if it names one.
    pub fn export_format(&self) -> Option<u32> {
        let rest = self.version.split("(export format ").nth(1)?;
        rest.split(')').next()?.trim().parse().ok()
    }
}

/// What a rollout did.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Rollout {
    /// Probes now running the release, in Probe config order.
    pub upgraded: Vec<String>,
    /// The first failed Probe in Probe config order, if any.
    pub failed: Option<RolloutFailure>,
    /// Other failures from the same concurrent batch, in Probe config order.
    /// Kept additive to the original report shape so the first failure remains
    /// available to existing callers.
    pub additional_failures: Vec<RolloutFailure>,
    /// Probes never started because a batch failed before their turn.
    pub not_attempted: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RolloutFailure {
    pub metro: String,
    pub reason: String,
}

impl Controller {
    /// Rolls `release` out strictly one Probe at a time, preserving the
    /// original API and stop-at-the-first-failure behaviour.
    pub async fn upgrade_agents(
        &self,
        release: &AgentRelease,
        only: Option<&str>,
    ) -> anyhow::Result<Rollout> {
        self.upgrade_agents_with_jobs(release, only, 1).await
    }

    /// Rolls `release` out to every Probe, or only to the Probe in `only`,
    /// with at most `jobs` Probes in flight (see [`crate::upgrade`]). Refuses
    /// unless this Controller is the Primary, before touching any Probe. A
    /// Probe that fails is reported in the [`Rollout`], not as an error.
    pub async fn upgrade_agents_with_jobs(
        &self,
        release: &AgentRelease,
        only: Option<&str>,
        jobs: usize,
    ) -> anyhow::Result<Rollout> {
        self.upgrade_agents_with_options(release, only, jobs, false)
            .await
    }

    /// Like [`Controller::upgrade_agents_with_jobs`], but with `rollback`
    /// clear of each Probe's buffered Windows before installing `release`.
    /// Used for a probe-first rollback across an export-format bump, while
    /// the newer Controllers keep reading the older Agents' export format.
    pub async fn upgrade_agents_with_options(
        &self,
        release: &AgentRelease,
        only: Option<&str>,
        jobs: usize,
        rollback: bool,
    ) -> anyhow::Result<Rollout> {
        anyhow::ensure!(jobs > 0, "the Probe rollout needs at least 1 job");
        if let Some(format) = release.export_format()
            && !pingmesh_export::versions::readable_versions().contains(&format)
        {
            bail!(
                "the Agent being rolled out writes export format {format}, \
                 but this Controller reads versions {:?}",
                pingmesh_export::versions::readable_versions()
            );
        }
        let role = self
            .primary_role()
            .context("only the Primary upgrades Agents (set `primary = true` on it)")?;
        let mut probes = self.probes();
        if let Some(metro) = only {
            probes.retain(|p| p.metro == metro);
            if probes.is_empty() {
                bail!("no Probe in {metro}");
            }
        }
        let mut rollout = Rollout::default();
        let mut next = 0;
        while next < probes.len() {
            let end = (next + jobs).min(probes.len());
            let batch = &probes[next..end];
            let results = futures_util::future::join_all(
                batch
                    .iter()
                    .map(|probe| self.upgrade_one(&role, probe, release, rollback)),
            )
            .await;
            let mut stop = false;
            for (probe, result) in batch.iter().zip(results) {
                match result {
                    Ok(()) => rollout.upgraded.push(probe.metro.clone()),
                    Err(reason) => {
                        stop = true;
                        let failure = RolloutFailure {
                            metro: probe.metro.clone(),
                            reason,
                        };
                        if rollout.failed.is_none() {
                            rollout.failed = Some(failure);
                        } else {
                            rollout.additional_failures.push(failure);
                        }
                    }
                }
            }
            next = end;
            if stop {
                rollout.not_attempted = probes[next..].iter().map(|p| p.metro.clone()).collect();
                break;
            }
        }
        // Verification pulls advanced this short-lived Controller's
        // in-memory cursors; persist them as a normal graceful shutdown
        // would, so the fleet is not refetched from an older checkpoint.
        // A failed checkpoint is reported but must not discard the Rollout
        // report: the rollout work itself already happened, and the next
        // pull refetches from the last successful checkpoint anyway.
        if let Err(e) = self.checkpoint_ingest().await {
            eprintln!("pingmesh controller: checkpointing after Agent upgrade: {e:#}");
        }
        Ok(rollout)
    }

    async fn upgrade_one(
        &self,
        role: &PrimaryRole,
        probe: &ProbeConfig,
        release: &AgentRelease,
        rollback: bool,
    ) -> Result<(), String> {
        // The Probe's Alerts are held back while it is upgraded (see
        // `crate::silence`); a failed upgrade ends the Silence at once.
        let silenced = crate::silence::begin_op(
            &self.inner.store,
            "upgrade",
            &probe.metro,
            self.inner.clock.now(),
        )
        .await;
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
        let result = self.upgrade_one_inner(role, probe, release, rollback).await;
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
                &format!("upgrading {}", probe.metro),
            )
            .await;
        }
        result
    }

    async fn upgrade_one_inner(
        &self,
        role: &PrimaryRole,
        probe: &ProbeConfig,
        release: &AgentRelease,
        rollback: bool,
    ) -> Result<(), String> {
        let transport = &self.inner.transport;
        if rollback {
            transport
                .clear_agent_windows(role, probe)
                .await
                .map_err(|e| format!("clearing buffered Windows: {e}"))?;
        }
        transport
            .install_agent(role, probe, &release.binary)
            .await
            .map_err(|e| format!("installing: {e}"))?;
        let version = transport
            .agent_version(probe)
            .await
            .map_err(|e| format!("asking the Agent its version: {e}"))?;
        if version != release.version {
            return Err(format!(
                "the Agent answers {version:?}, not {:?}",
                release.version
            ));
        }
        self.collect_probe(probe)
            .await
            .map_err(|e| format!("exporting: {e:#}"))?;
        Ok(())
    }
}
