//! Choosing the firewall (ticket 18, ADR-0006), at Seam 2: the real
//! Controller with a stub Cloud (in-memory fleet and Firewall Groups, every
//! call recorded), a fake Agent transport (records every config pushed), a
//! manual clock and real ClickHouse. Observed through the pushed configs,
//! the stub's calls and groups, and the Probe list.
//!
//! The stub gives the Probe in the n-th created Metro `198.51.100.n` and
//! `2001:db8:100::n`.

mod support;

use std::net::IpAddr;
use std::sync::Arc;

use pingmesh_controller::config::{ControllerConfig, FirewallMode};
use pingmesh_export::{HostFirewall, Peer};
use support::cloud::{CloudCall, StubCloud, plan};
use support::*;

/// A fixed time, minute-aligned plus a few seconds.
fn t0() -> i64 {
    recent_window_start() + 5
}

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn controller_ips() -> Vec<IpAddr> {
    vec![ip("203.0.113.200"), ip("2001:db8:c::1")]
}

/// The Controllers' addresses and one admin range per family.
fn with_firewall_settings(c: &mut ControllerConfig) {
    c.fleet.controller_ips = controller_ips();
    c.fleet.admin_cidrs = vec![
        "192.0.2.0/24".parse().unwrap(),
        "2001:db8:ad::/48".parse().unwrap(),
    ];
}

async fn start(
    metros: &[&str],
    cloud: &StubCloud,
    agents: &FakeAgents,
    edit: impl FnOnce(&mut ControllerConfig),
) -> TestController {
    TestController::start_fleet(
        metros.iter().map(|m| metro(m, m, "Europe")).collect(),
        ManualClock::at(t0()),
        agents,
        Arc::new(cloud.clone()),
        edit,
    )
    .await
}

fn metros(list: &[&str]) -> Vec<pingmesh_controller::config::MetroConfig> {
    list.iter().map(|m| metro(m, m, "Europe")).collect()
}

/// The peers of the last config pushed to `metro`, as "metro ipv4 ipv6".
fn peers_pushed_to(c: &TestController, metro: &str) -> Vec<String> {
    let config = c
        .transport
        .last_push_to(metro)
        .unwrap_or_else(|| panic!("nothing pushed to {metro}"));
    config.peers.iter().map(describe).collect()
}

fn describe(p: &Peer) -> String {
    format!(
        "{} {} {}",
        p.metro,
        p.ipv4.map_or("-".into(), |a| a.to_string()),
        p.ipv6.map_or("-".into(), |a| a.to_string())
    )
}

fn texts(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn firewall_calls(cloud: &StubCloud) -> Vec<CloudCall> {
    cloud
        .calls()
        .into_iter()
        .filter(|c| {
            matches!(
                c,
                CloudCall::FirewallGroups
                    | CloudCall::FirewallRules(_)
                    | CloudCall::CreateFirewallGroup(_)
                    | CloudCall::AddFirewallRule { .. }
                    | CloudCall::DeleteFirewallRule { .. }
                    | CloudCall::AttachFirewallGroup { .. }
            )
        })
        .collect()
}

#[tokio::test]
async fn with_the_host_firewall_every_push_carries_the_controllers_and_admin_ranges_and_peers_follow_the_fleet()
 {
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb")
        .offer("sjc", vec![plan("vc2-1c-1gb", 500, 1024)]);
    let agents = FakeAgents::default();
    let c = start(&["ams", "fra"], &cloud, &agents, |c| {
        c.primary = true;
        with_firewall_settings(c);
    })
    .await;

    c.reconcile().await;

    // The default mechanism is the host firewall: every Agent gets it, with
    // SSH on the port the Controllers use (ssh's default, 22).
    let want = HostFirewall {
        controller_ips: controller_ips(),
        admin_cidrs: vec![
            "192.0.2.0/24".parse().unwrap(),
            "2001:db8:ad::/48".parse().unwrap(),
        ],
        ssh_port: 22,
    };
    for m in ["ams", "fra"] {
        assert_eq!(
            c.transport.last_push_to(m).unwrap().firewall,
            Some(want.clone()),
            "{m}"
        );
    }
    assert_eq!(
        peers_pushed_to(&c, "ams"),
        ["fra 198.51.100.2 2001:db8:100::2"]
    );
    // The Firewall Group is not used at all.
    assert_eq!(firewall_calls(&cloud), []);

    // A Probe is added: everyone's peer list (and so their rules) gets it.
    let c = c
        .restart_fleet(&agents, Arc::new(cloud.clone()), |c| {
            c.fleet.metros = metros(&["ams", "fra", "sjc"])
        })
        .await;
    c.reconcile().await;
    assert_eq!(
        peers_pushed_to(&c, "ams"),
        [
            "fra 198.51.100.2 2001:db8:100::2",
            "sjc 198.51.100.3 2001:db8:100::3"
        ]
    );
    assert_eq!(
        peers_pushed_to(&c, "sjc"),
        [
            "ams 198.51.100.1 2001:db8:100::1",
            "fra 198.51.100.2 2001:db8:100::2"
        ]
    );
    assert_eq!(
        c.transport.last_push_to("sjc").unwrap().firewall,
        Some(want.clone())
    );

    // fra is rebuilt (a new VM, new addresses): its peers let in the new ones.
    let fresh = cloud.replace_instance("fra");
    c.reconcile().await;
    let fra_now = format!("fra {} {}", fresh.ipv4.unwrap(), fresh.ipv6.unwrap());
    assert_ne!(fra_now, "fra 198.51.100.2 2001:db8:100::2");
    assert_eq!(
        peers_pushed_to(&c, "ams"),
        [fra_now.as_str(), "sjc 198.51.100.3 2001:db8:100::3"]
    );

    // A Probe is removed from the fleet: it leaves every peer list.
    let c = c
        .restart_fleet(&agents, Arc::new(cloud.clone()), |c| {
            c.fleet.metros = metros(&["ams", "sjc"])
        })
        .await;
    c.reconcile().await;
    assert_eq!(
        peers_pushed_to(&c, "ams"),
        ["sjc 198.51.100.3 2001:db8:100::3"]
    );
    assert_eq!(
        peers_pushed_to(&c, "sjc"),
        ["ams 198.51.100.1 2001:db8:100::1"]
    );
    assert_eq!(
        c.transport.last_push_to("ams").unwrap().firewall,
        Some(want)
    );
    assert_eq!(firewall_calls(&cloud), []);
}

#[tokio::test]
async fn the_host_firewall_opens_ssh_on_the_port_the_controllers_use() {
    let cloud = StubCloud::new().existing("ams", "vc2-1c-1gb");
    let agents = FakeAgents::default();
    let c = start(&["ams"], &cloud, &agents, |c| {
        c.primary = true;
        with_firewall_settings(c);
        c.ssh.port = Some(2222);
    })
    .await;

    c.reconcile().await;

    let pushed = c.transport.last_push_to("ams").unwrap().firewall.unwrap();
    assert_eq!(pushed.ssh_port, 2222);
}

#[tokio::test]
async fn without_controller_addresses_no_host_firewall_is_pushed_and_the_probe_list_says_why() {
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb");
    let agents = FakeAgents::default();
    let c = start(&["ams", "fra"], &cloud, &agents, |c| {
        c.primary = true;
        c.fleet.admin_cidrs = vec!["192.0.2.0/24".parse().unwrap()];
    })
    .await;

    c.reconcile().await;

    // Peers are still pushed, without a firewall (so an Agent that had
    // one removes it).
    for m in ["ams", "fra"] {
        let pushed = c.transport.last_push_to(m).unwrap();
        assert_eq!(pushed.firewall, None, "{m}");
        assert_eq!(pushed.peers.len(), 1, "{m}");
    }
    let list = c.probe_list().await;
    let notes = notes_of(&list, "firewall_not_pushed");
    assert_eq!(notes.len(), 1, "{list}");
    assert!(notes[0].1.contains("controller_ips"), "{list}");
    let (html, _) = c.get_text("/probes").await;
    assert!(html.contains("Firewall not pushed"), "{html}");
    assert_eq!(firewall_calls(&cloud), []);
}

#[tokio::test]
async fn with_the_vultr_firewall_the_group_is_kept_with_the_admin_ranges_and_no_host_firewall_is_pushed()
 {
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb");
    let agents = FakeAgents::default();
    let c = start(&["ams", "fra"], &cloud, &agents, |c| {
        c.primary = true;
        c.fleet.firewall = FirewallMode::Vultr;
        with_firewall_settings(c);
    })
    .await;

    c.reconcile().await;

    assert_eq!(
        cloud.firewall_rules_of("pingmesh"),
        texts(&[
            "v4 icmp 0.0.0.0/0",
            "v4 tcp 22 192.0.2.0/24",
            "v4 tcp 22 203.0.113.200/32",
            "v4 tcp 7070 198.51.100.1/32",
            "v4 tcp 7070 198.51.100.2/32",
            "v4 udp 7071 198.51.100.1/32",
            "v4 udp 7071 198.51.100.2/32",
            "v6 icmp ::/0",
            "v6 tcp 22 2001:db8:ad::/48",
            "v6 tcp 22 2001:db8:c::1/128",
            "v6 tcp 7070 2001:db8:100::1/128",
            "v6 tcp 7070 2001:db8:100::2/128",
            "v6 udp 7071 2001:db8:100::1/128",
            "v6 udp 7071 2001:db8:100::2/128",
        ])
    );
    assert_eq!(cloud.firewall_group_of("ams").as_deref(), Some("pingmesh"));
    for m in ["ams", "fra"] {
        assert_eq!(c.transport.last_push_to(m).unwrap().firewall, None, "{m}");
    }
    assert_eq!(notes_of(&c.probe_list().await, "firewall_not_pushed"), []);
}

#[tokio::test]
async fn with_no_firewall_neither_mechanism_is_used() {
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb");
    let agents = FakeAgents::default();
    let c = start(&["ams", "fra"], &cloud, &agents, |c| {
        c.primary = true;
        c.fleet.firewall = FirewallMode::None;
        with_firewall_settings(c);
    })
    .await;

    c.reconcile().await;

    assert_eq!(firewall_calls(&cloud), []);
    for m in ["ams", "fra"] {
        let pushed = c.transport.last_push_to(m).unwrap();
        assert_eq!(pushed.firewall, None, "{m}");
        assert_eq!(pushed.peers.len(), 1, "{m}");
    }
    assert_eq!(notes_of(&c.probe_list().await, "firewall_not_pushed"), []);
}

#[tokio::test]
async fn a_non_primary_controller_never_pushes_firewall_config() {
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb");
    let agents = FakeAgents::default();
    let c = start(&["ams", "fra"], &cloud, &agents, with_firewall_settings).await;

    c.refresh().await;
    c.reconcile().await;
    c.reconcile().await;

    assert_eq!(c.transport.pushes(), []);
    assert_eq!(cloud.mutating_calls(), []);
    // Nothing to report either: this Controller pushes nothing anyway.
    assert_eq!(notes_of(&c.probe_list().await, "firewall_not_pushed"), []);
}
