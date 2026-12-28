//! Seam 2: the Primary rolls a new Agent out to the fleet, either strictly
//! sequentially or in bounded concurrent batches that stop after a failure.
//! Observed through the calls the fake transport records, the rollout's
//! report and the Matrix JSON.

mod support;

use pingmesh_controller::upgrade::AgentRelease;
use support::*;

const METROS: [&str; 4] = ["ams", "fra", "lhr", "sjc"];
const NEW_BINARY: &str = "/opt/pingmesh/release-2/pingmesh";
const NEW_VERSION: &str = "pingmesh 0.3.0 (export format 2)";

fn release() -> AgentRelease {
    AgentRelease {
        binary: NEW_BINARY.into(),
        version: NEW_VERSION.into(),
    }
}

/// Agents that each finished Window `w`, every Pair answered in 10 ms.
fn agents_with_one_window(w: i64) -> FakeAgents {
    let agents = FakeAgents::default();
    for src in METROS {
        let pairs = METROS
            .iter()
            .filter(|&&d| d != src)
            .map(|d| answered(d, &times(60, 10.0)))
            .collect();
        agents.finish(window(src, w, pairs));
    }
    agents
}

#[tokio::test]
async fn a_rollout_upgrades_probes_one_by_one_and_stops_at_the_first_that_fails_its_export() {
    let w = recent_window_start();
    let agents = agents_with_one_window(w);
    let mesh =
        TestController::start_over_with(&METROS, ManualClock::at(shown_from(w)), &agents, |c| {
            c.primary = true
        })
        .await;
    mesh.transport
        .installing_gives_version(NEW_BINARY, NEW_VERSION);
    // The new binary runs on lhr, but its export fails there.
    mesh.transport.fail(
        "lhr",
        "ssh to root@lhr.test failed (exit status: 1): pingmesh agent: reading Windows: Permission denied",
    );

    let rollout = mesh
        .controller
        .upgrade_agents(&release(), None)
        .await
        .unwrap();

    // Each Probe is upgraded, asked its version and pulled before the next
    // one is touched; sjc never is.
    assert_eq!(
        mesh.transport.events(),
        [
            "install ams",
            "version ams",
            "export ams",
            "install fra",
            "version fra",
            "export fra",
            "install lhr",
            "version lhr",
            "export lhr",
        ]
    );
    assert_eq!(rollout.upgraded, ["ams", "fra"]);
    let failed = rollout.failed.as_ref().expect("the rollout stopped");
    assert_eq!(failed.metro, "lhr");
    assert!(
        failed.reason.contains("Permission denied"),
        "{}",
        failed.reason
    );
    assert_eq!(rollout.not_attempted, ["sjc"]);
    // The check after each upgrade was a real pull: what the upgraded
    // Agents exported is stored, and nothing else was pulled.
    let m = mesh.matrix().await;
    assert_eq!(cell(&m, "ams", "lhr")["state"], "healthy");
    assert_eq!(cell(&m, "fra", "sjc")["state"], "healthy");
    assert_eq!(cell(&m, "lhr", "ams")["state"], "stale");
    assert_eq!(cell(&m, "sjc", "ams")["state"], "stale");
}

#[tokio::test]
async fn a_rollout_runs_bounded_concurrent_batches_in_probe_order() {
    let w = recent_window_start();
    let agents = agents_with_one_window(w);
    let mesh =
        TestController::start_over_with(&METROS, ManualClock::at(shown_from(w)), &agents, |c| {
            c.primary = true
        })
        .await;
    mesh.transport
        .installing_gives_version(NEW_BINARY, NEW_VERSION);
    mesh.transport.slow_installs(20);

    let rollout = mesh
        .controller
        .upgrade_agents_with_jobs(&release(), None, 2)
        .await
        .unwrap();

    assert_eq!(rollout.upgraded, METROS);
    assert!(rollout.failed.is_none());
    assert!(rollout.additional_failures.is_empty());
    assert!(rollout.not_attempted.is_empty());
    assert_eq!(mesh.transport.max_installs_in_flight(), 2);

    let err = mesh
        .controller
        .upgrade_agents_with_jobs(&release(), None, 0)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("at least 1 job"));
}

#[tokio::test]
async fn a_failed_batch_finishes_its_in_flight_probes_and_starts_no_later_batch() {
    let w = recent_window_start();
    let agents = agents_with_one_window(w);
    let mesh =
        TestController::start_over_with(&METROS, ManualClock::at(shown_from(w)), &agents, |c| {
            c.primary = true
        })
        .await;
    mesh.transport
        .installing_gives_version(NEW_BINARY, NEW_VERSION);
    mesh.transport.slow_installs(20);
    mesh.transport.cut_off("ams", true);
    mesh.transport.cut_off("fra", true);

    let rollout = mesh
        .controller
        .upgrade_agents_with_jobs(&release(), None, 2)
        .await
        .unwrap();

    assert!(rollout.upgraded.is_empty());
    assert_eq!(rollout.failed.unwrap().metro, "ams");
    assert_eq!(rollout.additional_failures.len(), 1);
    assert_eq!(rollout.additional_failures[0].metro, "fra");
    assert_eq!(rollout.not_attempted, ["lhr", "sjc"]);
    let events = mesh.transport.events();
    assert_eq!(events.len(), 2, "later batches never start: {events:?}");
    assert!(events.contains(&"install ams".to_string()));
    assert!(events.contains(&"install fra".to_string()));
    assert_eq!(mesh.transport.max_installs_in_flight(), 2);
}

#[tokio::test]
async fn a_probe_still_answering_with_another_version_stops_the_rollout() {
    let w = recent_window_start();
    let agents = agents_with_one_window(w);
    let mesh =
        TestController::start_over_with(&METROS, ManualClock::at(shown_from(w)), &agents, |c| {
            c.primary = true
        })
        .await;
    mesh.transport
        .installing_gives_version(NEW_BINARY, NEW_VERSION);
    // The copy "succeeds" on fra, but fra keeps running its old Agent.
    mesh.transport.installs_change_nothing_on("fra");

    let rollout = mesh
        .controller
        .upgrade_agents(&release(), None)
        .await
        .unwrap();

    assert_eq!(
        mesh.transport.events(),
        [
            "install ams",
            "version ams",
            "export ams",
            "install fra",
            "version fra",
        ]
    );
    assert_eq!(rollout.upgraded, ["ams"]);
    let failed = rollout.failed.as_ref().expect("the rollout stopped");
    assert_eq!(failed.metro, "fra");
    assert_eq!(
        failed.reason,
        format!("the Agent answers {OLD_AGENT_VERSION:?}, not {NEW_VERSION:?}")
    );
    assert_eq!(rollout.not_attempted, ["lhr", "sjc"]);
}

#[tokio::test]
async fn a_rollout_can_be_limited_to_one_probe() {
    let w = recent_window_start();
    let agents = agents_with_one_window(w);
    let mesh =
        TestController::start_over_with(&METROS, ManualClock::at(shown_from(w)), &agents, |c| {
            c.primary = true
        })
        .await;
    mesh.transport
        .installing_gives_version(NEW_BINARY, NEW_VERSION);

    let rollout = mesh
        .controller
        .upgrade_agents(&release(), Some("lhr"))
        .await
        .unwrap();

    assert_eq!(
        mesh.transport.events(),
        ["install lhr", "version lhr", "export lhr"]
    );
    assert_eq!(rollout.upgraded, ["lhr"]);
    assert!(rollout.failed.is_none());
    assert!(rollout.not_attempted.is_empty());
    let err = mesh
        .controller
        .upgrade_agents(&release(), Some("nrt"))
        .await
        .unwrap_err();
    assert_eq!(format!("{err:#}"), "no Probe in nrt");
}

#[tokio::test]
async fn a_non_primary_controller_never_upgrades_agents() {
    let w = recent_window_start();
    let agents = agents_with_one_window(w);
    let mesh = TestController::start_over(&METROS, ManualClock::at(shown_from(w)), &agents).await;
    mesh.transport
        .installing_gives_version(NEW_BINARY, NEW_VERSION);

    let err = mesh
        .controller
        .upgrade_agents(&release(), None)
        .await
        .unwrap_err();

    assert!(
        format!("{err:#}").contains("only the Primary upgrades Agents"),
        "{err:#}"
    );
    assert_eq!(mesh.transport.events(), Vec::<String>::new());
}

#[tokio::test]
async fn a_rollback_clears_buffered_windows_on_each_probe_before_installing_the_older_agent() {
    let w = recent_window_start();
    let agents = agents_with_one_window(w);
    let mesh =
        TestController::start_over_with(&METROS, ManualClock::at(shown_from(w)), &agents, |c| {
            c.primary = true
        })
        .await;
    let old_binary = "/opt/pingmesh/release-1/pingmesh";
    mesh.transport
        .installing_gives_version(old_binary, OLD_AGENT_VERSION);
    let old_release = AgentRelease {
        binary: old_binary.into(),
        version: OLD_AGENT_VERSION.into(),
    };

    let rollout = mesh
        .controller
        .upgrade_agents_with_options(&old_release, Some("ams"), 1, true)
        .await
        .unwrap();

    assert_eq!(rollout.upgraded, ["ams"]);
    assert_eq!(
        mesh.transport.events(),
        [
            "clear-windows ams",
            "install ams",
            "version ams",
            "export ams"
        ],
        "windows must be cleared while the new Agent is stopped, before the old one is installed"
    );
    // The stale buffered Window is gone, so the old Agent's export has no data.
    let m = mesh.matrix().await;
    assert_eq!(cell(&m, "fra", "ams")["state"], "stale");
}

#[tokio::test]
async fn an_agent_release_this_controller_cannot_read_is_refused_before_touching_any_probe() {
    let w = recent_window_start();
    let agents = agents_with_one_window(w);
    let mesh =
        TestController::start_over_with(&METROS, ManualClock::at(shown_from(w)), &agents, |c| {
            c.primary = true
        })
        .await;
    let release = AgentRelease {
        binary: NEW_BINARY.into(),
        version: "pingmesh 0.4.0 (export format 3)".into(),
    };

    let err = mesh
        .controller
        .upgrade_agents_with_options(&release, None, 1, false)
        .await
        .unwrap_err();

    let message = format!("{err:#}");
    assert!(message.contains("export format 3"), "{message}");
    assert!(message.contains("reads versions"), "{message}");
    assert!(mesh.transport.events().is_empty(), "nothing was touched");
}
