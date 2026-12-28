//! Firewall Group reconciliation (ticket 13; `fleet.firewall = "vultr"`
//! since ticket 18), at Seam 2: the real
//! Controller with a stub Cloud that holds Firewall Groups and records
//! every call, a fake Agent transport, a manual clock and real ClickHouse.
//! Observed through the stub's groups, rules and calls.
//!
//! Rules are written in the stub's text form (`v4 tcp 7070 198.51.100.1/32`),
//! worked out by hand from the spec: the Agent's TCP port and its STAMP UDP
//! port from Probe IPs only, SSH from Controller IPs only, ICMP from
//! anywhere, both families.
//! The stub gives the Probe in the n-th created Metro `198.51.100.n` and
//! `2001:db8:100::n`.

mod support;

use std::sync::Arc;

use support::cloud::{CloudCall, StubCloud, plan};
use support::*;

/// A fixed time, minute-aligned plus a few seconds.
fn t0() -> i64 {
    recent_window_start() + 5
}

fn texts(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// A Primary managing `metros` through `cloud`, with two Controllers'
/// addresses (one per family) configured.
async fn primary(metros: &[&str], cloud: &StubCloud, agents: &FakeAgents) -> TestController {
    TestController::start_fleet(
        metros.iter().map(|m| metro(m, m, "Europe")).collect(),
        ManualClock::at(t0()),
        agents,
        Arc::new(cloud.clone()),
        |c| {
            c.primary = true;
            c.fleet.firewall = pingmesh_controller::config::FirewallMode::Vultr;
            c.fleet.controller_ips = vec![
                "203.0.113.200".parse().unwrap(),
                "2001:db8:c::1".parse().unwrap(),
            ];
        },
    )
    .await
}

#[tokio::test]
async fn the_group_ends_up_with_exactly_the_wanted_rules_for_both_families_and_every_probe_has_it()
{
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb");
    let agents = FakeAgents::default();
    let c = primary(&["ams", "fra"], &cloud, &agents).await;

    c.reconcile().await;

    assert_eq!(cloud.firewall_group_names(), ["pingmesh"]);
    assert_eq!(
        cloud.firewall_rules_of("pingmesh"),
        texts(&[
            // Sorted as text: v4 before v6; icmp, SSH, then the Agent's TCP
            // and STAMP UDP ports.
            "v4 icmp 0.0.0.0/0",
            "v4 tcp 22 203.0.113.200/32",
            "v4 tcp 7070 198.51.100.1/32",
            "v4 tcp 7070 198.51.100.2/32",
            "v4 udp 7071 198.51.100.1/32",
            "v4 udp 7071 198.51.100.2/32",
            "v6 icmp ::/0",
            "v6 tcp 22 2001:db8:c::1/128",
            "v6 tcp 7070 2001:db8:100::1/128",
            "v6 tcp 7070 2001:db8:100::2/128",
            "v6 udp 7071 2001:db8:100::1/128",
            "v6 udp 7071 2001:db8:100::2/128",
        ])
    );
    assert_eq!(cloud.firewall_group_of("ams").as_deref(), Some("pingmesh"));
    assert_eq!(cloud.firewall_group_of("fra").as_deref(), Some("pingmesh"));
}

const WANTED_AMS_FRA: [&str; 12] = [
    "v4 icmp 0.0.0.0/0",
    "v4 tcp 22 203.0.113.200/32",
    "v4 tcp 7070 198.51.100.1/32",
    "v4 tcp 7070 198.51.100.2/32",
    "v4 udp 7071 198.51.100.1/32",
    "v4 udp 7071 198.51.100.2/32",
    "v6 icmp ::/0",
    "v6 tcp 22 2001:db8:c::1/128",
    "v6 tcp 7070 2001:db8:100::1/128",
    "v6 tcp 7070 2001:db8:100::2/128",
    "v6 udp 7071 2001:db8:100::1/128",
    "v6 udp 7071 2001:db8:100::2/128",
];

#[tokio::test]
async fn adding_a_probe_adds_its_addresses_and_removing_one_removes_them() {
    let cloud = StubCloud::new()
        .offer("sjc", vec![plan("vc2-1c-1gb", 500, 1024)])
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb");
    let agents = FakeAgents::default();
    let c = primary(&["ams", "fra"], &cloud, &agents).await;
    c.reconcile().await;
    assert_eq!(cloud.firewall_rules_of("pingmesh"), texts(&WANTED_AMS_FRA));

    // sjc joins the Metro list: the Primary creates its Probe (the stub
    // gives it 198.51.100.3 and 2001:db8:100::3) and lets it in.
    let c = c
        .restart_fleet(&agents, Arc::new(cloud.clone()), |c| {
            c.fleet
                .metros
                .push(metro("sjc", "San Jose", "North America"));
        })
        .await;
    c.reconcile().await;
    let mut with_sjc = texts(&WANTED_AMS_FRA);
    with_sjc.push("v4 tcp 7070 198.51.100.3/32".into());
    with_sjc.push("v4 udp 7071 198.51.100.3/32".into());
    with_sjc.push("v6 tcp 7070 2001:db8:100::3/128".into());
    with_sjc.push("v6 udp 7071 2001:db8:100::3/128".into());
    with_sjc.sort();
    assert_eq!(cloud.firewall_rules_of("pingmesh"), with_sjc);
    assert_eq!(cloud.firewall_group_of("sjc").as_deref(), Some("pingmesh"));

    // sjc leaves the Metro list: its Probe is no longer part of the fleet,
    // so its addresses lose their rules. (The VM itself is left alone.)
    let c = c
        .restart_fleet(&agents, Arc::new(cloud.clone()), |c| {
            c.fleet.metros.retain(|m| m.id != "sjc");
        })
        .await;
    c.reconcile().await;
    assert_eq!(cloud.firewall_rules_of("pingmesh"), texts(&WANTED_AMS_FRA));
    assert_eq!(cloud.fleet().len(), 3);
}

#[tokio::test]
async fn a_rebuilt_probes_new_addresses_replace_its_old_ones_and_the_new_vm_gets_the_group() {
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb");
    let agents = FakeAgents::default();
    let c = primary(&["ams", "fra"], &cloud, &agents).await;
    c.reconcile().await;

    // ams's VM is replaced: the new one is 198.51.100.3 / 2001:db8:100::3.
    let fresh = cloud.replace_instance("ams");
    assert_eq!(cloud.firewall_group_of("ams"), None);
    c.reconcile().await;

    assert_eq!(
        cloud.firewall_rules_of("pingmesh"),
        texts(&[
            "v4 icmp 0.0.0.0/0",
            "v4 tcp 22 203.0.113.200/32",
            "v4 tcp 7070 198.51.100.2/32",
            "v4 tcp 7070 198.51.100.3/32",
            "v4 udp 7071 198.51.100.2/32",
            "v4 udp 7071 198.51.100.3/32",
            "v6 icmp ::/0",
            "v6 tcp 22 2001:db8:c::1/128",
            "v6 tcp 7070 2001:db8:100::2/128",
            "v6 tcp 7070 2001:db8:100::3/128",
            "v6 udp 7071 2001:db8:100::2/128",
            "v6 udp 7071 2001:db8:100::3/128",
        ])
    );
    assert_eq!(cloud.firewall_group_of("ams").as_deref(), Some("pingmesh"));
    assert!(
        cloud
            .calls()
            .contains(&support::cloud::CloudCall::AttachFirewallGroup {
                instance_id: fresh.id,
                group_id: "group-1".into()
            })
    );
}

#[tokio::test]
async fn rules_added_by_hand_that_are_not_wanted_are_removed_and_wanted_ones_are_kept() {
    // A group that already exists, with the IPv4 ICMP rule we want (twice),
    // the wanted Agent-port rule for ams, and four rules nobody wants: SSH
    // open to the world, a stranger on the Agent port, a web port, and IPv6
    // SSH from a stranger.
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb")
        .with_firewall_group("pingmesh")
        .with_firewall_rule("pingmesh", "v4 icmp 0.0.0.0/0")
        .with_firewall_rule("pingmesh", "v4 icmp 0.0.0.0/0")
        .with_firewall_rule("pingmesh", "v4 tcp 7070 198.51.100.1/32")
        .with_firewall_rule("pingmesh", "v4 tcp 22 0.0.0.0/0")
        .with_firewall_rule("pingmesh", "v4 tcp 7070 192.0.2.99/32")
        .with_firewall_rule("pingmesh", "v4 tcp 80 0.0.0.0/0")
        .with_firewall_rule("pingmesh", "v6 tcp 22 2001:db8:bad::1/128");
    let agents = FakeAgents::default();
    let c = primary(&["ams", "fra"], &cloud, &agents).await;

    c.reconcile().await;

    assert_eq!(cloud.firewall_rules_of("pingmesh"), texts(&WANTED_AMS_FRA));
    // Nothing else was created: the group we found is the group we used.
    assert_eq!(cloud.firewall_group_names(), ["pingmesh"]);
    // The rules that were already right were neither added again nor
    // removed: 10 of the 12 wanted were missing, and 5 of the 7 found were
    // unwanted (4 strangers and the second copy of the ICMP rule).
    let calls = cloud.calls();
    let adds = calls
        .iter()
        .filter(|c| matches!(c, CloudCall::AddFirewallRule { .. }))
        .count();
    let deletes = calls
        .iter()
        .filter(|c| matches!(c, CloudCall::DeleteFirewallRule { .. }))
        .count();
    assert_eq!((adds, deletes), (10, 5), "{calls:?}");

    // A rule added by hand later goes on the next reconcile, and a wanted
    // one removed by hand comes back.
    cloud.add_rule_by_hand("pingmesh", "v6 tcp 7070 ::/0");
    cloud.remove_rule_by_hand("pingmesh", "v4 tcp 22 203.0.113.200/32");
    c.reconcile().await;
    assert_eq!(cloud.firewall_rules_of("pingmesh"), texts(&WANTED_AMS_FRA));
}

#[tokio::test]
async fn a_converged_group_is_left_alone_by_every_later_reconcile() {
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb");
    let agents = FakeAgents::default();
    let c = primary(&["ams", "fra"], &cloud, &agents).await;

    c.reconcile().await;
    let first = cloud.calls().len();
    // The group is in place before any Probe is attached to it, so a Probe
    // never has the group without the rules it needs.
    let calls = cloud.calls();
    let last_add = calls
        .iter()
        .rposition(|c| matches!(c, CloudCall::AddFirewallRule { .. }))
        .unwrap();
    let first_attach = calls
        .iter()
        .position(|c| matches!(c, CloudCall::AttachFirewallGroup { .. }))
        .unwrap();
    assert!(last_add < first_attach, "{calls:?}");

    c.reconcile().await;
    c.reconcile().await;

    let later: Vec<_> = cloud.calls()[first..].to_vec();
    assert!(
        later.iter().all(|c| !c.is_mutating()),
        "a converged fleet needed changes: {later:?}"
    );
    assert_eq!(cloud.firewall_rules_of("pingmesh"), texts(&WANTED_AMS_FRA));
}

#[tokio::test]
async fn the_agent_tcp_and_stamp_udp_ports_come_from_the_fleet_config() {
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb");
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![metro("ams", "ams", "Europe"), metro("fra", "fra", "Europe")],
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud.clone()),
        |c| {
            c.primary = true;
            c.fleet.firewall = pingmesh_controller::config::FirewallMode::Vultr;
            c.fleet.controller_ips = vec!["203.0.113.200".parse().unwrap()];
            c.fleet.agent_tcp_port = 8080;
            c.fleet.agent_udp_port = 8081;
        },
    )
    .await;

    c.reconcile().await;

    let rules = cloud.firewall_rules_of("pingmesh");
    for expected in [
        "v4 tcp 8080 198.51.100.1/32",
        "v4 udp 8081 198.51.100.1/32",
        "v4 tcp 8080 198.51.100.2/32",
        "v4 udp 8081 198.51.100.2/32",
        "v6 tcp 8080 2001:db8:100::1/128",
        "v6 udp 8081 2001:db8:100::1/128",
        "v6 tcp 8080 2001:db8:100::2/128",
        "v6 udp 8081 2001:db8:100::2/128",
    ] {
        assert!(
            rules.iter().any(|r| r == expected),
            "missing {expected}: {rules:?}"
        );
    }
    assert!(
        !rules
            .iter()
            .any(|r| r.contains("7070") || r.contains("7071")),
        "{rules:?}"
    );
    // The pushed AgentConfig carries the same custom ports as the rules.
    let pushed = c.transport.last_push_to("ams").expect("pushed to ams");
    assert_eq!((pushed.tcp_port, pushed.udp_port), (8080, 8081));
    let pushed_fra = c.transport.last_push_to("fra").expect("pushed to fra");
    assert_eq!((pushed_fra.tcp_port, pushed_fra.udp_port), (8080, 8081));
}

#[tokio::test]
async fn a_non_primary_controller_never_changes_the_firewall_group() {
    // The group is wrong in every way: stranger rules, wanted ones missing,
    // nothing attached. A non-Primary leaves it all as it is.
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb")
        .with_firewall_group("pingmesh")
        .with_firewall_rule("pingmesh", "v4 tcp 22 0.0.0.0/0");
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![metro("ams", "ams", "Europe"), metro("fra", "fra", "Europe")],
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud.clone()),
        |c| {
            c.fleet.firewall = pingmesh_controller::config::FirewallMode::Vultr;
            c.fleet.controller_ips = vec!["203.0.113.200".parse().unwrap()];
        },
    )
    .await;

    c.refresh().await;
    c.reconcile().await;
    c.reconcile().await;

    assert_eq!(cloud.mutating_calls(), [], "{:?}", cloud.calls());
    assert_eq!(
        cloud.firewall_rules_of("pingmesh"),
        texts(&["v4 tcp 22 0.0.0.0/0"])
    );
    assert_eq!(cloud.firewall_group_of("ams"), None);
}

#[tokio::test]
async fn without_controller_addresses_the_group_is_not_touched_because_it_would_lock_the_primary_out()
 {
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb");
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![metro("ams", "ams", "Europe"), metro("fra", "fra", "Europe")],
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud.clone()),
        |c| {
            c.primary = true;
            c.fleet.firewall = pingmesh_controller::config::FirewallMode::Vultr;
        },
    )
    .await;

    c.reconcile().await;

    assert_eq!(cloud.firewall_group_names(), Vec::<String>::new());
    assert_eq!(cloud.mutating_calls(), []);
    assert_eq!(cloud.firewall_group_of("ams"), None);
}

#[tokio::test]
async fn a_refused_change_is_reported_and_retried_on_the_next_round() {
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb");
    cloud.refuse_firewall_changes(Some("rule limit reached"));
    let agents = FakeAgents::default();
    let c = primary(&["ams", "fra"], &cloud, &agents).await;

    c.reconcile().await;

    let list = c.probe_list().await;
    let failed = notes_of(&list, "firewall_failed");
    assert_eq!(failed.len(), 1, "{list}");
    assert!(failed[0].1.contains("rule limit reached"), "{list}");
    assert!(failed[0].1.contains("pingmesh"), "{list}");
    // The rest of the round still happened: the Agents were installed.
    assert_eq!(c.transport.installs().len(), 2);

    // The Cloud recovers; the next round finishes the job.
    cloud.refuse_firewall_changes(None);
    c.reconcile().await;
    assert_eq!(cloud.firewall_rules_of("pingmesh"), texts(&WANTED_AMS_FRA));
    assert_eq!(cloud.firewall_group_of("fra").as_deref(), Some("pingmesh"));
    assert_eq!(notes_of(&c.probe_list().await, "firewall_failed"), []);
}

#[tokio::test]
async fn a_failed_rule_add_never_attaches_an_incomplete_group_to_any_probe() {
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb");
    // Rule adds fail, but the stub would still allow attaches: the old code
    // attached the group anyway and locked the fleet out of SSH/Agent ports.
    cloud.refuse_firewall_adds(Some("rule limit reached"));
    let agents = FakeAgents::default();
    let c = primary(&["ams", "fra"], &cloud, &agents).await;

    c.reconcile().await;

    let list = c.probe_list().await;
    let failed = notes_of(&list, "firewall_failed");
    assert!(!failed.is_empty(), "{list}");
    assert!(failed[0].1.contains("rule limit reached"), "{list}");
    assert_eq!(cloud.firewall_group_of("ams"), None);
    assert_eq!(cloud.firewall_group_of("fra"), None);
    assert!(
        !cloud
            .calls()
            .iter()
            .any(|call| matches!(call, CloudCall::AttachFirewallGroup { .. })),
        "an incomplete group was attached: {:?}",
        cloud.calls()
    );
    assert!(
        !cloud
            .calls()
            .iter()
            .any(|call| matches!(call, CloudCall::DeleteFirewallRule { .. })),
        "a failed add round must not delete rules either: {:?}",
        cloud.calls()
    );

    // The Cloud recovers; the next round converges and attaches.
    cloud.refuse_firewall_adds(None);
    c.reconcile().await;
    assert_eq!(cloud.firewall_rules_of("pingmesh"), texts(&WANTED_AMS_FRA));
    assert_eq!(cloud.firewall_group_of("ams").as_deref(), Some("pingmesh"));
    assert_eq!(cloud.firewall_group_of("fra").as_deref(), Some("pingmesh"));
    assert_eq!(notes_of(&c.probe_list().await, "firewall_failed"), []);
}

#[tokio::test]
async fn a_wanted_set_over_vultrs_fifty_rule_limit_is_refused_before_any_change() {
    let names: Vec<&str> = vec![
        "m01", "m02", "m03", "m04", "m05", "m06", "m07", "m08", "m09", "m10", "m11", "m12",
    ];
    let mut cloud = StubCloud::new();
    for m in &names {
        cloud = cloud.existing(m, "vc2-1c-1gb");
    }
    let agents = FakeAgents::default();
    let c = primary(&names, &cloud, &agents).await;

    c.reconcile().await;

    let list = c.probe_list().await;
    let failed = notes_of(&list, "firewall_failed");
    assert_eq!(failed.len(), 1, "{list}");
    assert!(failed[0].1.contains("50"), "{list}");
    assert_eq!(cloud.firewall_group_names(), Vec::<String>::new());
    assert!(
        !cloud.calls().iter().any(|call| matches!(
            call,
            CloudCall::CreateFirewallGroup(_)
                | CloudCall::AddFirewallRule { .. }
                | CloudCall::DeleteFirewallRule { .. }
                | CloudCall::AttachFirewallGroup { .. }
                | CloudCall::DetachFirewallGroup { .. }
        )),
        "an over-limit round must not mutate anything: {:?}",
        cloud.calls()
    );
    assert_eq!(cloud.firewall_group_of("m01"), None);
}

#[tokio::test]
async fn switching_away_from_vultr_detaches_the_group_from_every_probe() {
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb");
    let agents = FakeAgents::default();
    let c = primary(&["ams", "fra"], &cloud, &agents).await;
    c.reconcile().await;
    assert_eq!(cloud.firewall_group_of("ams").as_deref(), Some("pingmesh"));
    assert_eq!(cloud.firewall_group_of("fra").as_deref(), Some("pingmesh"));

    // Switch to the host firewall: the stale Vultr group must come off every
    // instance still carrying it, or it keeps dropping traffic at the cloud
    // layer (including the new Probe's traffic).
    let c = c
        .restart_fleet(&agents, Arc::new(cloud.clone()), |c| {
            c.fleet.firewall = pingmesh_controller::config::FirewallMode::Host;
        })
        .await;
    c.reconcile().await;

    assert_eq!(cloud.firewall_group_of("ams"), None);
    assert_eq!(cloud.firewall_group_of("fra"), None);
    let detaches: Vec<String> = cloud
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            CloudCall::DetachFirewallGroup { instance_id } => Some(instance_id),
            _ => None,
        })
        .collect();
    assert_eq!(detaches.len(), 2, "both Probes detached: {detaches:?}");

    // Already detached: a later round makes no mutating firewall call.
    let before = cloud.calls().len();
    c.reconcile().await;
    assert!(
        cloud.calls()[before..]
            .iter()
            .all(|call| !matches!(call, CloudCall::DetachFirewallGroup { .. })),
        "{:?}",
        &cloud.calls()[before..]
    );
}

#[tokio::test]
async fn switching_away_from_vultr_detaches_only_its_own_group_from_managed_probes() {
    // ams carries an operator's group (not Pingmesh's); fra carries Pingmesh's
    // own group; sjc is an Extra instance not in fleet.metros and carries
    // Pingmesh's own group. Only fra may be detached.
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb")
        .existing("sjc", "vc2-1c-1gb")
        .with_firewall_group("ops")
        .with_firewall_group("pingmesh");
    cloud.attach_firewall_group_by_hand("ams", "ops");
    cloud.attach_firewall_group_by_hand("fra", "pingmesh");
    cloud.attach_firewall_group_by_hand("sjc", "pingmesh");
    let fra_id = cloud.instance_in("fra").id;
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![metro("ams", "ams", "Europe"), metro("fra", "fra", "Europe")],
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud.clone()),
        |c| {
            c.primary = true;
            c.fleet.firewall = pingmesh_controller::config::FirewallMode::Host;
        },
    )
    .await;

    c.reconcile().await;

    assert_eq!(cloud.firewall_group_of("ams").as_deref(), Some("ops"));
    assert_eq!(cloud.firewall_group_of("fra"), None);
    assert_eq!(cloud.firewall_group_of("sjc").as_deref(), Some("pingmesh"));
    let detaches: Vec<String> = cloud
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            CloudCall::DetachFirewallGroup { instance_id } => Some(instance_id),
            _ => None,
        })
        .collect();
    assert_eq!(detaches, [fra_id], "only the managed Probe is detached");
}

#[tokio::test]
async fn leaving_vultr_never_detaches_an_operators_own_group_even_with_no_firewall() {
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .with_firewall_group("ops");
    cloud.attach_firewall_group_by_hand("ams", "ops");
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![metro("ams", "ams", "Europe")],
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud.clone()),
        |c| {
            c.primary = true;
            c.fleet.firewall = pingmesh_controller::config::FirewallMode::None;
        },
    )
    .await;

    c.reconcile().await;

    assert_eq!(cloud.firewall_group_of("ams").as_deref(), Some("ops"));
    assert!(
        !cloud
            .calls()
            .iter()
            .any(|call| matches!(call, CloudCall::DetachFirewallGroup { .. })),
        "an operator's group was detached: {:?}",
        cloud.calls()
    );
}

#[tokio::test]
async fn a_failed_detach_is_reported_and_retried_on_the_next_round() {
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .with_firewall_group("pingmesh");
    cloud.attach_firewall_group_by_hand("ams", "pingmesh");
    cloud.refuse_firewall_changes(Some("API busy"));
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![metro("ams", "ams", "Europe")],
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud.clone()),
        |c| {
            c.primary = true;
            c.fleet.firewall = pingmesh_controller::config::FirewallMode::Host;
        },
    )
    .await;

    c.reconcile().await;

    let list = c.probe_list().await;
    let failed = notes_of(&list, "firewall_failed");
    assert_eq!(failed.len(), 1, "{list}");
    assert!(failed[0].1.contains("API busy"), "{list}");
    assert!(failed[0].1.contains("detaching"), "{list}");
    assert_eq!(cloud.firewall_group_of("ams").as_deref(), Some("pingmesh"));

    cloud.refuse_firewall_changes(None);
    c.reconcile().await;
    assert_eq!(cloud.firewall_group_of("ams"), None);
    assert_eq!(notes_of(&c.probe_list().await, "firewall_failed"), []);
}

#[tokio::test]
async fn a_failed_group_listing_while_detaching_is_reported_and_retried() {
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .with_firewall_group("pingmesh");
    cloud.attach_firewall_group_by_hand("ams", "pingmesh");
    cloud.refuse_firewall_group_reads(Some("groups unavailable"));
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![metro("ams", "ams", "Europe")],
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud.clone()),
        |c| {
            c.primary = true;
            c.fleet.firewall = pingmesh_controller::config::FirewallMode::Host;
        },
    )
    .await;

    c.reconcile().await;

    let list = c.probe_list().await;
    let failed = notes_of(&list, "firewall_failed");
    assert_eq!(failed.len(), 1, "{list}");
    assert!(failed[0].1.contains("groups unavailable"), "{list}");
    assert_eq!(cloud.firewall_group_of("ams").as_deref(), Some("pingmesh"));
    assert!(
        !cloud
            .calls()
            .iter()
            .any(|call| matches!(call, CloudCall::DetachFirewallGroup { .. })),
        "detached without knowing which group is ours: {:?}",
        cloud.calls()
    );

    cloud.refuse_firewall_group_reads(None);
    c.reconcile().await;
    assert_eq!(cloud.firewall_group_of("ams"), None);
    assert_eq!(notes_of(&c.probe_list().await, "firewall_failed"), []);
}

#[tokio::test]
async fn a_stale_own_group_on_a_rebuilt_probe_is_detached_even_after_leaving_vultr() {
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb");
    let agents = FakeAgents::default();
    let c = primary(&["ams", "fra"], &cloud, &agents).await;
    c.reconcile().await;

    let c = c
        .restart_fleet(&agents, Arc::new(cloud.clone()), |c| {
            c.fleet.firewall = pingmesh_controller::config::FirewallMode::Host;
        })
        .await;
    c.reconcile().await;
    assert_eq!(cloud.firewall_group_of("ams"), None);
    assert_eq!(cloud.firewall_group_of("fra"), None);

    // The rebuilt VM is a new instance that still carries Pingmesh's group.
    let fresh = cloud.replace_instance("ams");
    cloud.attach_firewall_group_by_hand("ams", "pingmesh");
    c.reconcile().await;

    assert_eq!(cloud.firewall_group_of("ams"), None);
    assert_eq!(cloud.firewall_group_of("fra"), None);
    assert!(
        cloud.calls().contains(&CloudCall::DetachFirewallGroup {
            instance_id: fresh.id
        }),
        "rebuilt Probe's stale pingmesh group was not detached: {:?}",
        cloud.calls()
    );
}

#[tokio::test]
async fn duplicate_group_names_refuse_to_guess_when_detaching_or_reconciling() {
    let cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .with_firewall_group("pingmesh")
        .with_firewall_group("pingmesh");
    cloud.attach_firewall_group_by_hand("ams", "pingmesh");
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![metro("ams", "ams", "Europe")],
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud.clone()),
        |c| {
            c.primary = true;
            c.fleet.firewall = pingmesh_controller::config::FirewallMode::Host;
        },
    )
    .await;

    c.reconcile().await;
    let list = c.probe_list().await;
    let failed = notes_of(&list, "firewall_failed");
    assert_eq!(failed.len(), 1, "{list}");
    assert!(failed[0].1.contains("2 Firewall Groups"), "{list}");
    assert_eq!(
        cloud.firewall_group_of("ams").as_deref(),
        Some("pingmesh"),
        "nothing is detached while the group identity is ambiguous"
    );
    assert!(
        !cloud
            .calls()
            .iter()
            .any(|call| matches!(call, CloudCall::DetachFirewallGroup { .. })),
        "{:?}",
        cloud.calls()
    );

    // In vultr mode too, do not edit or attach either ambiguous group.
    let vultr_cloud = StubCloud::new()
        .existing("ams", "vc2-1c-1gb")
        .with_firewall_group("pingmesh")
        .with_firewall_group("pingmesh");
    let c = primary(&["ams"], &vultr_cloud, &agents).await;
    c.reconcile().await;
    let list = c.probe_list().await;
    let failed = notes_of(&list, "firewall_failed");
    assert_eq!(failed.len(), 1, "{list}");
    assert!(failed[0].1.contains("2 Firewall Groups"), "{list}");
    assert!(
        !vultr_cloud.calls().iter().any(|call| matches!(
            call,
            CloudCall::CreateFirewallGroup(_)
                | CloudCall::AddFirewallRule { .. }
                | CloudCall::DeleteFirewallRule { .. }
                | CloudCall::AttachFirewallGroup { .. }
                | CloudCall::DetachFirewallGroup { .. }
        )),
        "{:?}",
        vultr_cloud.calls()
    );
    assert_eq!(vultr_cloud.firewall_group_of("ams"), None);
}
