//! The Primary's Agent install and `apply-config` push over real SSH: the
//! production [`SshTransport`] and a throwaway `sshd` on localhost, the
//! real `pingmesh` binary as what gets installed, a stub Cloud whose one
//! Probe is at 127.0.0.1, and real ClickHouse. Wiring only: what to
//! install and push is covered with fakes in `fleet.rs`.
//!
//! The install puts the binary, the unit and the state dir in a temporary
//! directory, and runs a recording script instead of `systemctl` (this
//! sandbox has no systemd). Needs root, `/usr/sbin/sshd`, `ssh`,
//! `ssh-keygen` and Docker.

mod support;

use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use pingmesh_controller::config::ControllerConfig;
use pingmesh_controller::upgrade::AgentRelease;
use pingmesh_controller::{Controller, SshTransport};
use pingmesh_export::AgentConfig;
use pingmesh_testkit::pingmesh_binary;
use pingmesh_testkit::sshd::Sshd;
use support::cloud::{StubCloud, plan};
use support::*;

#[tokio::test]
async fn the_primary_installs_the_agent_and_pushes_its_config_over_ssh() {
    let sshd = Sshd::start().expect("start sshd");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let systemctl = root.join("systemctl");
    let systemctl_log = root.join("systemctl.log");
    std::fs::write(
        &systemctl,
        format!("#!/bin/sh\necho \"$@\" >> '{}'\n", systemctl_log.display()),
    )
    .unwrap();
    std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o755)).unwrap();
    let agent_command = root.join("bin/pingmesh");
    let unit = root.join("units/pingmesh-agent.service");
    let state_dir = root.join("state");

    let ch = clickhouse::clickhouse();
    // The "Probe" is this machine's own network namespace: never firewall it.
    let config = ControllerConfig::from_toml(&format!(
        "primary = true\n\n[http]\nbind = \"127.0.0.1:0\"\n\n\
         [clickhouse]\nurl = {:?}\ndatabase = {:?}\nuser = {:?}\npassword = {:?}\n\n\
         [ssh]\nidentity_file = {:?}\nport = {}\nknown_hosts_file = {:?}\n\
         connect_timeout_secs = 5\ncommand_timeout_secs = 20\n\
         agent_command = {:?}\nstate_dir = {:?}\nagent_unit_path = {:?}\nsystemctl_command = {:?}\n\n\
         [fleet]\ninventory = \"vultr\"\nos_id = {OS_ID}\ncontroller_ssh_keys = [{:?}]\nagent_binary = {:?}\nfirewall = \"none\"\n\n\
         [[fleet.metros]]\nid = \"ams\"\nname = \"Amsterdam\"\ncontinent = \"Europe\"\n",
        ch.url,
        clickhouse::fresh_database(),
        clickhouse::USER,
        clickhouse::PASSWORD,
        sshd.identity_file().display().to_string(),
        sshd.port(),
        sshd.known_hosts_file().display().to_string(),
        agent_command.display().to_string(),
        state_dir.display().to_string(),
        unit.display().to_string(),
        systemctl.display().to_string(),
        CONTROLLER_KEYS[0],
        pingmesh_binary().display().to_string(),
    ))
    .unwrap();
    let cloud = StubCloud::new()
        .offer("ams", vec![plan("vc2-1c-1gb", 500, 1024)])
        .existing_at("ams", "vc2-1c-1gb", "127.0.0.1".parse().unwrap(), None);
    let controller = Controller::start_with_cloud(
        config.clone(),
        Arc::new(SshTransport::new(config.ssh.clone())),
        Arc::new(ManualClock::at(recent_window_start())),
        Arc::new(cloud.clone()),
    )
    .await
    .unwrap();

    let notes = controller.reconcile_fleet().await;

    assert!(notes.is_empty(), "{notes:?}\nsshd log:\n{}", sshd.log());
    // The binary, byte for byte, and executable.
    assert_eq!(
        std::fs::read(&agent_command).unwrap(),
        std::fs::read(pingmesh_binary()).unwrap()
    );
    let mode = std::fs::metadata(&agent_command)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o111, 0o111, "{mode:o}");
    // The unit the binary prints, enabled and (re)started.
    let printed = std::process::Command::new(pingmesh_binary())
        .args(["agent", "systemd-unit"])
        .output()
        .unwrap();
    assert!(printed.status.success());
    assert_eq!(std::fs::read(&unit).unwrap(), printed.stdout);
    assert_eq!(
        std::fs::read_to_string(&systemctl_log).unwrap(),
        "daemon-reload\nenable pingmesh-agent.service\nrestart pingmesh-agent.service\n"
    );
    // The config, written by the installed Agent's `apply-config`.
    let pushed: AgentConfig =
        serde_json::from_str(&std::fs::read_to_string(state_dir.join("config.json")).unwrap())
            .unwrap();
    assert_eq!(pushed.metro, "ams");
    assert_eq!(pushed.tcp_port, 7070);
    assert_eq!(pushed.peers, []);
}

/// The rollout over real SSH: the release's binary goes to the Probe, the
/// service is restarted, the Probe's `pingmesh agent version` is checked
/// against the release and the Probe is pulled. Then a release whose
/// version the Probe does not answer with stops there.
#[tokio::test]
async fn the_primary_upgrades_an_agent_over_ssh_and_checks_its_version_and_export() {
    let sshd = Sshd::start().expect("start sshd");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let systemctl = root.join("systemctl");
    let systemctl_log = root.join("systemctl.log");
    std::fs::write(
        &systemctl,
        format!("#!/bin/sh\necho \"$@\" >> '{}'\n", systemctl_log.display()),
    )
    .unwrap();
    std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o755)).unwrap();
    let agent_command = root.join("bin/pingmesh");
    let state_dir = root.join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let ch = clickhouse::clickhouse();
    let config = ControllerConfig::from_toml(&format!(
        "primary = true\n\n[http]\nbind = \"127.0.0.1:0\"\n\n\
         [clickhouse]\nurl = {:?}\ndatabase = {:?}\nuser = {:?}\npassword = {:?}\n\n\
         [ssh]\nidentity_file = {:?}\nport = {}\nknown_hosts_file = {:?}\n\
         connect_timeout_secs = 5\ncommand_timeout_secs = 20\n\
         agent_command = {:?}\nagent_unit_path = {:?}\nsystemctl_command = {:?}\n\n\
         [[probes]]\nmetro = \"ams\"\naddress = \"root@127.0.0.1\"\nstate_dir = {:?}\n",
        ch.url,
        clickhouse::fresh_database(),
        clickhouse::USER,
        clickhouse::PASSWORD,
        sshd.identity_file().display().to_string(),
        sshd.port(),
        sshd.known_hosts_file().display().to_string(),
        agent_command.display().to_string(),
        root.join("units/pingmesh-agent.service")
            .display()
            .to_string(),
        systemctl.display().to_string(),
        state_dir.display().to_string(),
    ))
    .unwrap();
    let controller = Controller::start(
        config.clone(),
        Arc::new(SshTransport::new(config.ssh.clone())),
        Arc::new(ManualClock::at(recent_window_start())),
    )
    .await
    .unwrap();
    let release = AgentRelease::of_binary(pingmesh_binary()).await.unwrap();
    assert!(
        release.version.starts_with("pingmesh ") && release.version.ends_with(")"),
        "{release:?}"
    );

    let rollout = controller.upgrade_agents(&release, None).await.unwrap();

    assert!(
        rollout.failed.is_none(),
        "{rollout:?}\nsshd log:\n{}",
        sshd.log()
    );
    assert_eq!(rollout.upgraded, ["ams"]);
    assert_eq!(
        std::fs::read(&agent_command).unwrap(),
        std::fs::read(pingmesh_binary()).unwrap()
    );
    assert_eq!(
        std::fs::read_to_string(&systemctl_log).unwrap(),
        "daemon-reload\nenable pingmesh-agent.service\nrestart pingmesh-agent.service\n"
    );
    // The pull after the upgrade counted as an export on the Probe.
    assert!(state_dir.join("last-export").exists());

    let other = AgentRelease {
        version: "pingmesh 9.9.9 (export format 2)".into(),
        ..release.clone()
    };
    let rollout = controller.upgrade_agents(&other, None).await.unwrap();
    let failed = rollout.failed.expect("stopped at ams");
    assert_eq!(failed.metro, "ams");
    assert_eq!(
        failed.reason,
        format!(
            "the Agent answers {:?}, not \"pingmesh 9.9.9 (export format 2)\"",
            release.version
        )
    );
}
