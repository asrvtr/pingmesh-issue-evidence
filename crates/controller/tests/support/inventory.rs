//! Seam 2 support for the CSV Inventory (ticket 19): a Controller whose
//! Probes come from a CSV file the test writes, as an operator would.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use pingmesh_controller::config::{ControllerConfig, FirewallMode, FleetConfig, InventorySource};

use super::{AGENT_BINARY, FakeAgents, FakeTransport, ManualClock, TestController};

/// The CSV Inventory file of one test, in its own temporary directory.
pub struct InventoryFile {
    dir: tempfile::TempDir,
}

impl InventoryFile {
    /// A file holding `text`.
    pub fn new(text: &str) -> Self {
        let file = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        file.write(text);
        file
    }

    pub fn path(&self) -> PathBuf {
        self.dir.path().join("inventory.csv")
    }

    /// Replaces the file's contents, as an operator editing it would.
    pub fn write(&self, text: &str) {
        std::fs::write(self.path(), text).unwrap();
    }
}

impl TestController {
    /// A Controller with the default Inventory, a CSV file at `csv`,
    /// pulling `agents`. `cloud` is attached only to check that nothing
    /// calls it. Not the Primary unless `edit` makes it one.
    pub async fn start_csv(
        csv: &Path,
        clock: ManualClock,
        agents: &FakeAgents,
        cloud: Arc<dyn pingmesh_controller::cloud::Cloud>,
        edit: impl FnOnce(&mut ControllerConfig),
    ) -> Self {
        let mut config = Self::config_for(&[], Default::default());
        config.fleet = FleetConfig {
            inventory_csv: csv.to_path_buf(),
            agent_binary: Some(AGENT_BINARY.into()),
            // The host firewall has its own tests (host_firewall.rs).
            firewall: FirewallMode::None,
            ..Default::default()
        };
        assert_eq!(config.fleet.inventory, InventorySource::Csv, "the default");
        edit(&mut config);
        Self::start_with_cloud(config, FakeTransport::over(agents.clone()), clock, cloud).await
    }

    /// Stop this Controller and start it again on the same config,
    /// database and clock, with a fresh transport over `agents`.
    pub async fn restart_csv(
        self,
        agents: &FakeAgents,
        cloud: Arc<dyn pingmesh_controller::cloud::Cloud>,
    ) -> Self {
        self.controller
            .checkpoint_ingest()
            .await
            .expect("graceful shutdown checkpoints ingest state");
        self.server.abort();
        let (config, clock) = (self.config.clone(), self.clock.clone());
        Self::start_with_cloud(config, FakeTransport::over(agents.clone()), clock, cloud).await
    }
}

impl TestController {
    /// Another Controller process on the same config and database, while
    /// this one keeps running: e.g. `pingmesh controller rebuild-probe`
    /// run next to `pingmesh controller run`.
    pub async fn second_process(
        &self,
        agents: &FakeAgents,
        cloud: Arc<dyn pingmesh_controller::cloud::Cloud>,
    ) -> Self {
        Self::start_with_cloud(
            self.config.clone(),
            FakeTransport::over(agents.clone()),
            self.clock.clone(),
            cloud,
        )
        .await
    }
}
