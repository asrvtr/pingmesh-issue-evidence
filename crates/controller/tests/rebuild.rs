//! Rebuild (ticket 14), at Seam 2: the real Controller with a stub Cloud
//! (every call recorded), a fake Agent transport (records installs and
//! config pushes), a manual clock and real ClickHouse. Observed through the
//! stub's calls, the transport's calls, the Matrix JSON, the Probe list
//! (`/api/probes`, `/probes`) and `/api/rebuilds`.
//!
//! The scenario most tests share: Probes `ams`, `fra` and `sjc`. Every Pair
//! of `ams` and `fra` has run at 20 ms for hours (the Baseline). `fra` is
//! rebuilt at `x`, 17 minutes into an hour, so that the Baseline's edge cuts
//! through an hourly rollup; the new VM's route is slower, 60 ms. 20 ms and
//! 60 ms are far apart (red is Baseline + max(25%, 15 ms) = about 35 ms) and
//! land in different 2% histogram buckets, so p50s are told apart by 1.5%
//! tolerance.

mod support;

use std::sync::Arc;

use pingmesh_controller::cloud::NewInstance;
use pingmesh_controller::rebuild::Rebuilt;
use scraper::{Html, Selector};
use serde_json::Value;
use support::cloud::{StubCloud, plan};
use support::*;

const DAY: i64 = 86_400;
const HOUR: i64 = 3600;

/// The Rebuild's time: 17 minutes into an hour, three days ago.
fn x() -> i64 {
    hour_of(recent_window_start()) - 3 * DAY + 17 * 60
}

fn cloud() -> StubCloud {
    let mut cloud = StubCloud::new();
    for m in ["ams", "fra", "sjc"] {
        cloud = cloud
            .offer(m, vec![plan("vc2-1c-1gb", 500, 1024)])
            .existing(m, "vc2-1c-1gb");
    }
    cloud
}

fn metros() -> Vec<pingmesh_controller::config::MetroConfig> {
    vec![
        metro("ams", "Amsterdam", "Europe"),
        metro("fra", "Frankfurt", "Europe"),
        metro("sjc", "Silicon Valley", "North America"),
    ]
}

/// The old VMs' Windows: every 10 minutes for 3 hours before `x`, the last
/// one ending a minute before the Rebuild. 60 Pings per Pair at 20 ms.
fn old_windows(agents: &FakeAgents) {
    for k in 0..18 {
        let start = x() - 120 - 600 * k;
        agents.finish(window(
            "ams",
            start,
            vec![
                answered("fra", &times(60, 20.0)),
                answered("sjc", &times(60, 20.0)),
            ],
        ));
        agents.finish(window(
            "fra",
            start,
            vec![answered("ams", &times(60, 20.0))],
        ));
    }
}

/// A Window at 60 ms: `ams` to `fra` and `sjc`, `fra` to `ams`, 10 Pings each.
fn slow_window(agents: &FakeAgents, start: i64) {
    agents.finish(window(
        "ams",
        start,
        vec![
            answered("fra", &times(10, 60.0)),
            answered("sjc", &times(10, 60.0)),
        ],
    ));
    agents.finish(window(
        "fra",
        start,
        vec![answered("ams", &times(10, 60.0))],
    ));
}

/// The windows the new `fra` VM and the rest deliver after the Rebuild, all
/// at 60 ms, plus two with loss on ams -> fra.
fn new_route_windows(agents: &FakeAgents) {
    // Every two hours for the first day.
    for k in 0..12 {
        slow_window(agents, x() + 60 + 2 * HOUR * k);
    }
    // 1% loss (99 of 100 answered) and then 3% (97 of 100), 13 h after.
    let lossy = |start: i64, answered_n: usize, lost: u32| {
        agents.finish(window(
            "ams",
            start,
            vec![with_lost(answered("fra", &times(answered_n, 60.0)), lost)],
        ));
        agents.finish(window(
            "fra",
            start,
            vec![answered("ams", &times(10, 60.0))],
        ));
    };
    lossy(x() + 13 * HOUR, 99, 1);
    lossy(x() + 13 * HOUR + 60, 97, 3);
    // The last Window inside the 24 h and the first one outside them.
    slow_window(agents, x() + DAY - 60);
    slow_window(agents, x() + DAY);
}

/// What a test needs of the shared scenario.
struct World {
    c: TestController,
    cloud: StubCloud,
    agents: FakeAgents,
}

/// The fleet is up and has been pulled (so the Agents count as installed)
/// and peer lists pushed. The clock is a minute before the Rebuild.
async fn fleet(primary: bool) -> World {
    let cloud = cloud();
    let agents = FakeAgents::default();
    old_windows(&agents);
    let clock = ManualClock::at(shown_from(x() - 120));
    let c = TestController::start_fleet(metros(), clock, &agents, Arc::new(cloud.clone()), |c| {
        c.primary = primary
    })
    .await;
    c.refresh().await;
    c.collect().await;
    c.reconcile().await;
    World { c, cloud, agents }
}

impl TestController {
    /// `pingmesh controller rebuild-probe --metro`, as the Primary.
    async fn rebuild(&self, metro: &str) -> anyhow::Result<Rebuilt> {
        let role = self
            .controller
            .primary_role()
            .expect("this Controller is the Primary");
        self.controller.rebuild_probe(&role, metro).await
    }

    async fn matrix_at(&self, window: i64) -> Value {
        self.get_json(&format!("/api/matrix?window={window}")).await
    }

    /// Moves the clock so that Window `w` is the current Window.
    fn show(&self, w: i64) {
        self.clock.set(shown_from(w));
    }
}

/// (state, level) of a cell, e.g. ("degraded", "yellow") or ("healthy", "").
fn shown(c: &Value) -> (String, String) {
    (
        c["state"].as_str().unwrap().to_string(),
        c["level"].as_str().unwrap_or_default().to_string(),
    )
}

fn is(c: &Value, state: &str, level: &str) -> bool {
    shown(c) == (state.to_string(), level.to_string())
}

#[tokio::test]
async fn a_rebuild_replaces_the_vm_in_one_call_reinstalls_the_agent_and_pushes_peer_lists_with_the_new_ips()
 {
    let World { c, cloud, .. } = fleet(true).await;
    let old = cloud.instance_in("fra");
    let pushes_before = c.transport.pushes().len();
    assert!(cloud.mutating_calls().is_empty(), "{:?}", cloud.calls());
    assert_eq!(c.transport.installs(), Vec::<String>::new());
    c.clock.set(x());

    let rebuilt = c.rebuild("fra").await.expect("the Rebuild works");

    // One replace call, nothing else that changes the Cloud: the new VM is
    // asked for like a created Probe is.
    let replaces = cloud.replaces();
    assert_eq!(replaces.len(), 1, "{:?}", cloud.calls());
    assert_eq!(cloud.mutating_calls().len(), 1, "{:?}", cloud.calls());
    let (replaced_id, new): &(String, NewInstance) = &replaces[0];
    assert_eq!(*replaced_id, old.id);
    assert_eq!(
        (new.region.as_str(), new.plan.as_str()),
        ("fra", "vc2-1c-1gb")
    );
    assert_eq!(new.os_id, OS_ID);
    assert_eq!(new.tags, ["pingmesh"]);
    assert!(new.enable_ipv6);
    for key in CONTROLLER_KEYS {
        assert!(new.user_data.contains(key), "{}", new.user_data);
    }
    let fresh = cloud.instance_in("fra");
    assert_ne!(fresh.id, old.id);
    assert_ne!(
        fresh.ipv4, old.ipv4,
        "the stub gives the new VM new addresses"
    );
    assert_eq!(cloud.fleet().len(), 3);
    assert_eq!(
        (
            &rebuilt.metro,
            &rebuilt.old_instance_id,
            &rebuilt.new_instance_id
        ),
        (&"fra".to_string(), &old.id, &fresh.id)
    );
    assert_eq!(rebuilt.rebuilt_at, x());

    // The Agent is installed on the new VM, at its address.
    assert_eq!(c.transport.installs(), ["fra"]);
    let fresh_v4 = fresh.ipv4.unwrap();
    assert!(c.transport.agent_calls().iter().any(|call| matches!(
        call,
        AgentCall::Install { address, .. } if *address == format!("root@{fresh_v4}")
    )));

    // Every Agent, the new one included, got a peer list with the new IPs.
    let pushed: Vec<String> = c.transport.pushes()[pushes_before..]
        .iter()
        .map(|(m, _)| m.clone())
        .collect();
    for m in ["ams", "fra", "sjc"] {
        assert!(pushed.iter().any(|p| p == m), "no push to {m}: {pushed:?}");
    }
    let ams = cloud.instance_in("ams");
    let sjc = cloud.instance_in("sjc");
    for m in ["ams", "sjc"] {
        let config = c.transport.last_push_to(m).unwrap();
        let peer = config.peers.iter().find(|p| p.metro == "fra").unwrap();
        assert_eq!(
            (peer.ipv4, peer.ipv6),
            (fresh.ipv4, fresh.ipv6),
            "{m}: {config:?}"
        );
    }
    let fra_config = c.transport.last_push_to("fra").unwrap();
    assert_eq!(fra_config.metro, "fra");
    let peers: Vec<_> = fra_config
        .peers
        .iter()
        .map(|p| (&p.metro, p.ipv4))
        .collect();
    assert_eq!(
        peers,
        [
            (&"ams".to_string(), ams.ipv4),
            (&"sjc".to_string(), sjc.ipv4)
        ]
    );

    // A later reconcile has nothing left to do.
    let (calls, installs, pushes) = (
        cloud.mutating_calls().len(),
        c.transport.installs().len(),
        c.transport.pushes().len(),
    );
    c.reconcile().await;
    assert_eq!(cloud.mutating_calls().len(), calls);
    assert_eq!(c.transport.installs().len(), installs);
    assert_eq!(c.transport.pushes().len(), pushes);
}

#[tokio::test]
async fn the_matrix_row_and_its_history_stay_under_the_same_metro() {
    let World { c, agents, .. } = fleet(true).await;
    let before = c.matrix_at(x() - 120).await;
    assert!(is(cell(&before, "fra", "ams"), "healthy", ""), "{before}");
    c.clock.set(x());
    c.rebuild("fra").await.unwrap();

    // The new VM's Agent reports under the same Metro.
    slow_window(&agents, x() + 60);
    c.show(x() + 60);
    c.collect().await;

    let now = c.matrix().await;
    assert_eq!(now["window_start"], x() + 60);
    assert_eq!(now["probes"], before["probes"], "same rows and columns");
    assert_eq!(now["probes"], serde_json::json!(["sjc", "ams", "fra"]));
    assert!(is(cell(&now, "fra", "ams"), "healthy", ""), "{now}");
    assert_close(&cell(&now, "fra", "ams")["p50_ms"], 60.0, 1.5);
    assert!(is(cell(&now, "ams", "fra"), "healthy", ""), "{now}");

    // The Windows from before the Rebuild are still there, as they were.
    assert_eq!(c.matrix_at(x() - 120).await, before);
}

#[tokio::test]
async fn the_rebuild_is_recorded_and_shown_on_the_probe_list_and_to_pair_timelines() {
    let World { c, cloud, .. } = fleet(true).await;
    let old = cloud.instance_in("fra");
    c.clock.set(x());
    c.rebuild("fra").await.unwrap();
    let fresh = cloud.instance_in("fra");

    // The Probe list: the new instance, and the Rebuild in its history.
    let list = c.probe_list().await;
    let fra = probe_row(&list, "fra");
    assert_eq!(fra["instance_id"], fresh.id, "{list}");
    let rebuilds = fra["rebuilds"].as_array().expect("rebuilds");
    assert_eq!(rebuilds.len(), 1, "{fra}");
    assert_eq!(rebuilds[0]["at"], x());
    assert_eq!(rebuilds[0]["old_instance_id"], old.id);
    assert_eq!(rebuilds[0]["new_instance_id"], fresh.id);
    assert_eq!(rebuilds[0]["observed"], false);
    assert_eq!(probe_row(&list, "ams")["rebuilds"], serde_json::json!([]));
    assert_eq!(notes_of(&list, "rebuilt").len(), 1, "{list}");

    // The HTML says it too, in words and with the time.
    let (html, _) = c.get_text("/probes").await;
    let doc = Html::parse_document(&html);
    let cell_of = |metro: &str| {
        let sel = Selector::parse(&format!(
            r#"tr[data-metro="{metro}"] td[data-col="rebuilds"]"#
        ))
        .unwrap();
        doc.select(&sel)
            .next()
            .unwrap_or_else(|| panic!("no rebuilds cell for {metro}"))
            .text()
            .collect::<String>()
    };
    let text = cell_of("fra");
    assert!(text.contains("Rebuilt"), "{text}");
    assert!(
        text.contains(&format!("{} UTC", expected_date(x()))),
        "{text}"
    );
    assert!(!cell_of("ams").contains("Rebuilt"));

    // A Pair's timeline asks for the Rebuilds of its two Probes in the
    // range it draws.
    let marks = c.get_json("/api/rebuilds?metro=ams,fra").await;
    let marks = marks["rebuilds"].as_array().unwrap();
    assert_eq!(marks.len(), 1, "{marks:?}");
    assert_eq!(marks[0]["metro"], "fra");
    assert_eq!(marks[0]["at"], x());
    let none = c.get_json("/api/rebuilds?metro=ams,sjc").await;
    assert_eq!(none["rebuilds"], serde_json::json!([]));
    let later = c
        .get_json(&format!("/api/rebuilds?metro=ams,fra&from={}", x() + 1))
        .await;
    assert_eq!(later["rebuilds"], serde_json::json!([]));
    let upto = c
        .get_json(&format!(
            "/api/rebuilds?metro=ams,fra&from={}&to={}",
            x(),
            x() + 1
        ))
        .await;
    assert_eq!(upto["rebuilds"].as_array().unwrap().len(), 1);
}

/// `YYYY-MM-DD HH:MM` (UTC) of a Unix time, from the system `date`.
fn expected_date(unix: i64) -> String {
    let out = std::process::Command::new("date")
        .args(["-u", "-d", &format!("@{unix}"), "+%Y-%m-%d %H:%M"])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[tokio::test]
async fn after_a_rebuild_only_loss_counts_for_24_h_and_then_the_baseline_uses_only_windows_after_it()
 {
    let World { c, agents, .. } = fleet(true).await;
    c.clock.set(x());
    c.rebuild("fra").await.unwrap();
    new_route_windows(&agents);
    c.show(x() + DAY);
    c.collect().await;

    // Before the Rebuild nothing had changed: the old Baseline, 20 ms.
    let past = c.matrix_at(x() - 120).await;
    let pre = cell(&past, "ams", "fra");
    assert!(is(pre, "healthy", ""), "{pre}");
    assert_close(&pre["baseline_ms"], 20.0, 1.5);

    // 12 h after: 60 ms against a 20 ms history is a large shift with no
    // loss, and stays Healthy, with no Baseline, in both directions.
    let w1 = x() + 60 + 6 * 2 * HOUR;
    let m = c.matrix_at(w1).await;
    for (src, dst) in [("ams", "fra"), ("fra", "ams")] {
        let cell = cell(&m, src, dst);
        assert!(is(cell, "healthy", ""), "{src}->{dst}: {cell}");
        assert_close(&cell["p50_ms"], 60.0, 1.5);
        assert_eq!(cell["baseline_ms"], Value::Null, "{src}->{dst}: {cell}");
    }
    // A Pair that does not touch fra keeps its Baseline and is Degraded by
    // the same shift.
    let control = cell(&m, "ams", "sjc");
    assert!(is(control, "degraded", "red"), "{control}");
    assert_close(&control["baseline_ms"], 20.0, 1.5);

    // Loss over the limits still makes the Pair Degraded: 1% is yellow,
    // 3% is red.
    let yellow = c.matrix_at(x() + 13 * HOUR).await;
    assert!(
        is(cell(&yellow, "ams", "fra"), "degraded", "yellow"),
        "{}",
        cell(&yellow, "ams", "fra")
    );
    let red = c.matrix_at(x() + 13 * HOUR + 60).await;
    assert!(
        is(cell(&red, "ams", "fra"), "degraded", "red"),
        "{}",
        cell(&red, "ams", "fra")
    );

    // The last Window inside the 24 h has no Baseline ...
    let inside = c.matrix_at(x() + DAY - 60).await;
    assert_eq!(cell(&inside, "ams", "fra")["baseline_ms"], Value::Null);
    // ... and exactly 24 h after, the Baseline is the p50 of the Windows
    // after the Rebuild: 60 ms. The 18 old Windows (1,080 Pings at 20 ms)
    // outnumber them, so a Baseline that let them in would be 20 ms and
    // this Pair red.
    let after = c.matrix().await;
    assert_eq!(after["window_start"], x() + DAY);
    for (src, dst) in [("ams", "fra"), ("fra", "ams")] {
        let cell = cell(&after, src, dst);
        assert!(is(cell, "healthy", ""), "{src}->{dst}: {cell}");
        assert_close(&cell["baseline_ms"], 60.0, 1.5);
    }
    // Still the control's 7 days, whose Windows from before the Rebuild
    // count.
    let control = cell(&after, "ams", "sjc");
    assert_close(&control["baseline_ms"], 20.0, 1.5);
    assert!(is(control, "degraded", "red"), "{control}");
}

#[tokio::test]
async fn a_pair_restarts_at_the_later_of_its_two_probes_rebuilds() {
    // ams is rebuilt at x, fra 30 h later. Between the two, ams <-> fra
    // run at 60 ms (30 hourly Windows); after fra's Rebuild at 100 ms.
    let World { c, agents, .. } = fleet(true).await;
    let both = |start: i64, ms: f64| {
        agents.finish(window("ams", start, vec![answered("fra", &times(10, ms))]));
        agents.finish(window("fra", start, vec![answered("ams", &times(10, ms))]));
    };
    let x2 = x() + 30 * HOUR;
    c.clock.set(x());
    c.rebuild("ams").await.unwrap();
    for k in 0..30 {
        both(x() + 60 + HOUR * k, 60.0);
    }
    c.show(x2 - 60);
    c.collect().await;
    c.clock.set(x2);
    c.rebuild("fra").await.unwrap();
    for k in 0..12 {
        both(x2 + 60 + 2 * HOUR * k, 100.0);
    }
    let w1 = x2 + 60 + 2 * HOUR * 6;
    let w2 = x2 + DAY;
    both(w2, 100.0);
    c.show(w2);
    c.collect().await;

    // 12 h after fra's Rebuild, 30 h after ams': ams' own 24 h are over, but
    // the Pair has no Baseline until fra's are.
    let m = c.matrix_at(w1).await;
    let pair = cell(&m, "ams", "fra");
    assert!(is(pair, "healthy", ""), "{pair}");
    assert_eq!(pair["baseline_ms"], Value::Null);
    // 24 h after fra's Rebuild the Baseline is the 100 ms of the Windows
    // since. The 30 Windows (300 Pings) at 60 ms from before it outnumber
    // them (130 Pings): a Baseline that started at ams' Rebuild would be
    // 60 ms and this Pair red.
    let m = c.matrix_at(w2).await;
    for (src, dst) in [("ams", "fra"), ("fra", "ams")] {
        let pair = cell(&m, src, dst);
        assert!(is(pair, "healthy", ""), "{src}->{dst}: {pair}");
        assert_close(&pair["baseline_ms"], 100.0, 1.5);
    }
}

#[tokio::test]
async fn a_non_primary_controller_cannot_rebuild_but_notices_a_replaced_vm_and_restarts_its_baselines()
 {
    // The Primary and a second Controller with its own database over the
    // same Cloud and Agents.
    let primary = fleet(true).await;
    let cloud = primary.cloud.clone();
    let agents = primary.agents.clone();
    let standby = TestController::start_fleet(
        metros(),
        ManualClock::at(shown_from(x() - 120)),
        &agents,
        Arc::new(cloud.clone()),
        |c| c.primary = false,
    )
    .await;
    standby.refresh().await;
    standby.collect().await;
    standby.reconcile().await;
    assert!(
        standby.controller.primary_role().is_none(),
        "only the Primary can take a PrimaryRole, which every Rebuild needs"
    );

    // The Primary rebuilds fra.
    primary.c.clock.set(x());
    primary.c.rebuild("fra").await.unwrap();
    new_route_windows(&agents);
    let calls_before = cloud.calls().len();

    // The standby's clock is a little later: it sees the new VM on its next
    // look at the Cloud, and sets the Rebuild at that time.
    let seen = x() + 4 * 60;
    standby.clock.set(seen);
    standby.refresh().await;
    let list = standby.probe_list().await;
    let rebuilds = probe_row(&list, "fra")["rebuilds"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(rebuilds.len(), 1, "{list}");
    assert_eq!(rebuilds[0]["at"], seen);
    assert_eq!(rebuilds[0]["observed"], true);

    // It looked, and changed nothing.
    let later = &cloud.calls()[calls_before..];
    assert!(later.iter().all(|c| !c.is_mutating()), "{later:?}");
    assert_eq!(standby.transport.installs(), Vec::<String>::new());
    assert_eq!(standby.transport.pushes().len(), 0);

    // Its own states restart too: 60 ms against 20 ms, no loss, and no
    // Baseline for the day after it noticed.
    standby.show(x() + 12 * HOUR + 60);
    standby.collect().await;
    let m = standby.matrix_at(x() + 12 * HOUR + 60).await;
    let pair = cell(&m, "ams", "fra");
    assert!(is(pair, "healthy", ""), "{pair}");
    assert_eq!(pair["baseline_ms"], Value::Null);
}

#[tokio::test]
async fn a_vm_replaced_outside_the_command_is_installed_and_counts_as_a_rebuild() {
    let World { c, cloud, .. } = fleet(true).await;
    // A person replaces fra in the Vultr console.
    let fresh = cloud.replace_instance("fra");
    c.clock.set(x());

    c.reconcile().await;

    // The Controller sees a new instance in the Metro: it installs the
    // Agent on it and gives every Agent the new peer list, ...
    assert_eq!(c.transport.installs(), ["fra"]);
    let ams_config = c.transport.last_push_to("ams").unwrap();
    let peer = ams_config.peers.iter().find(|p| p.metro == "fra").unwrap();
    assert_eq!(peer.ipv4, fresh.ipv4);
    // ... and records the Rebuild at the time it noticed.
    let list = c.probe_list().await;
    let rebuilds = probe_row(&list, "fra")["rebuilds"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(rebuilds.len(), 1, "{list}");
    assert_eq!(rebuilds[0]["at"], x());
    assert_eq!(rebuilds[0]["new_instance_id"], fresh.id);
    assert_eq!(rebuilds[0]["observed"], true);
    // Noticing it again changes nothing.
    c.reconcile().await;
    c.reconcile().await;
    let list = c.probe_list().await;
    assert_eq!(
        probe_row(&list, "fra")["rebuilds"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(c.transport.installs(), ["fra"]);
}

#[tokio::test]
async fn an_agent_this_controller_installed_is_installed_again_on_the_replacement_vm() {
    // fra does not exist yet: this Controller creates it and installs the
    // Agent itself (it never pulls it, so the pulls cannot tell).
    let cloud = StubCloud::new()
        .offer("ams", vec![plan("vc2-1c-1gb", 500, 1024)])
        .offer("fra", vec![plan("vc2-1c-1gb", 500, 1024)])
        .offer("sjc", vec![plan("vc2-1c-1gb", 500, 1024)])
        .existing("ams", "vc2-1c-1gb")
        .existing("sjc", "vc2-1c-1gb");
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        metros(),
        ManualClock::at(shown_from(x() - 120)),
        &agents,
        Arc::new(cloud.clone()),
        |c| c.primary = true,
    )
    .await;
    c.refresh().await;
    c.collect().await;
    c.reconcile().await;
    assert_eq!(c.transport.installs(), ["fra"], "created and installed");

    let fresh = cloud.replace_instance("fra");
    c.clock.set(x());
    c.reconcile().await;

    assert_eq!(c.transport.installs(), ["fra", "fra"]);
    let list = c.probe_list().await;
    assert_eq!(probe_row(&list, "fra")["instance_id"], fresh.id);
}

#[tokio::test]
async fn the_next_reconcile_after_a_rebuild_puts_the_new_ips_in_the_firewall_rules_and_attaches_the_group()
 {
    let cloud = cloud();
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        metros(),
        ManualClock::at(shown_from(x() - 120)),
        &agents,
        Arc::new(cloud.clone()),
        |c| {
            c.primary = true;
            c.fleet.firewall = pingmesh_controller::config::FirewallMode::Vultr;
            c.fleet.controller_ips = vec!["203.0.113.200".parse().unwrap()];
        },
    )
    .await;
    c.refresh().await;
    c.collect().await;
    c.reconcile().await;
    let old = cloud.instance_in("fra");
    let old_rule = format!("v4 tcp 7070 {}/32", old.ipv4.unwrap());
    let old_udp_rule = format!("v4 udp 7071 {}/32", old.ipv4.unwrap());
    assert!(cloud.firewall_rules_of("pingmesh").contains(&old_rule));
    assert!(cloud.firewall_rules_of("pingmesh").contains(&old_udp_rule));
    assert_eq!(cloud.firewall_group_of("fra").as_deref(), Some("pingmesh"));

    c.clock.set(x());
    c.rebuild("fra").await.unwrap();
    let fresh = cloud.instance_in("fra");
    // The new VM starts without the group ...
    assert_eq!(cloud.firewall_group_of("fra"), None);
    c.reconcile().await;

    // ... and the next round attaches it and swaps the Probe's rules.
    assert_eq!(cloud.firewall_group_of("fra").as_deref(), Some("pingmesh"));
    let rules = cloud.firewall_rules_of("pingmesh");
    assert!(!rules.contains(&old_rule), "{rules:?}");
    assert!(!rules.contains(&old_udp_rule), "{rules:?}");
    assert!(
        rules.contains(&format!("v4 tcp 7070 {}/32", fresh.ipv4.unwrap())),
        "{rules:?}"
    );
    assert!(
        rules.contains(&format!("v4 udp 7071 {}/32", fresh.ipv4.unwrap())),
        "{rules:?}"
    );
}

#[tokio::test]
async fn a_rebuild_that_cannot_be_done_is_refused_and_changes_nothing() {
    let World { c, cloud, agents } = fleet(true).await;

    // A Metro that is not in the fleet's Metro list: that is an extra
    // Probe, which only the delete command removes.
    let err = c.rebuild("lhr").await.unwrap_err();
    assert!(format!("{err:#}").contains("lhr"), "{err:#}");
    assert!(cloud.replaces().is_empty());

    // The Cloud refuses the replacement: the Probe stays as it was.
    let cloud = cloud.refuse("fra", "plan sold out");
    let old = cloud.instance_in("fra");
    c.clock.set(x());
    let err = c.rebuild("fra").await.unwrap_err();
    assert!(format!("{err:#}").contains("plan sold out"), "{err:#}");

    assert_eq!(cloud.instance_in("fra"), old);
    assert_eq!(cloud.replaces().len(), 1);
    assert_eq!(c.transport.installs(), Vec::<String>::new());
    let list = c.probe_list().await;
    assert_eq!(probe_row(&list, "fra")["rebuilds"], serde_json::json!([]));
    assert_eq!(probe_row(&list, "fra")["instance_id"], old.id);
    // Nothing restarted: 60 ms against the old Baseline is red.
    slow_window(&agents, x() + 60);
    c.show(x() + 60);
    c.collect().await;
    let m = c.matrix().await;
    let pair = cell(&m, "ams", "fra");
    assert!(is(pair, "degraded", "red"), "{pair}");
    assert_close(&pair["baseline_ms"], 20.0, 1.5);
}

#[tokio::test]
async fn rebuilds_of_either_probe_are_marked_on_the_pair_page_timeline() {
    let World { c, cloud, .. } = fleet(true).await;
    // fra is rebuilt with the command at x; ten minutes later a person
    // replaces ams in the Vultr console and the Controller notices.
    c.clock.set(x());
    c.rebuild("fra").await.unwrap();
    cloud.replace_instance("ams");
    c.clock.set(x() + 600);
    c.reconcile().await;

    // The page two hours back from x + 30 min: both Rebuilds are in it.
    let w = x() + 1800;
    c.show(w);
    let pair = c
        .get_json(&format!("/api/pair?src=ams&dst=fra&window={w}"))
        .await;
    let marks: Vec<(String, i64, bool)> = pair["rebuilds"]
        .as_array()
        .unwrap_or_else(|| panic!("no rebuilds in {pair}"))
        .iter()
        .map(|m| {
            (
                m["metro"].as_str().unwrap().to_string(),
                m["at"].as_i64().unwrap(),
                m["observed"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        marks,
        [
            ("fra".to_string(), x(), false),
            ("ams".to_string(), x() + 600, true)
        ]
    );
    // The reverse direction is the same Pair's page: the same two marks.
    let reverse = c
        .get_json(&format!("/api/pair?src=fra&dst=ams&window={w}"))
        .await;
    assert_eq!(reverse["rebuilds"], pair["rebuilds"]);
    // A Pair with only one of them has only that one's mark.
    let ams_only = c
        .get_json(&format!("/api/pair?src=sjc&dst=ams&window={w}"))
        .await;
    assert_eq!(
        ams_only["rebuilds"].as_array().unwrap().len(),
        1,
        "only ams's: {ams_only}"
    );
    let sjc_fra = c
        .get_json(&format!("/api/pair?src=sjc&dst=fra&window={w}"))
        .await;
    assert_eq!(sjc_fra["rebuilds"].as_array().unwrap().len(), 1);
    let later = x() + 3 * HOUR;
    c.show(later);
    let after = c
        .get_json(&format!("/api/pair?src=ams&dst=fra&window={later}"))
        .await;
    assert_eq!(after["rebuilds"], serde_json::json!([]), "{after}");

    // HTML: the marks are listed in words, and drawn on every chart of
    // both directions at the Rebuild's time. The history is 120 slots from
    // w - 119 min, so fra's mark (x, slot 89) is at 36 + 89 * 298 / 120.
    c.show(w);
    let (html, _) = c
        .get_text(&format!("/pair?src=ams&dst=fra&window={w}"))
        .await;
    let page = Html::parse_document(&html);
    let sel = |css: &str| Selector::parse(css).unwrap();
    let listed: Vec<String> = page
        .select(&sel("aside ul.rebuilds li"))
        .map(|li| li.text().collect::<Vec<_>>().join(" "))
        .collect();
    assert_eq!(listed.len(), 2, "{listed:?}");
    assert!(listed[0].contains("fra") && listed[0].contains("Rebuilt"));
    assert!(
        listed[0].contains(&format!("{} UTC", expected_date(x()))),
        "{}",
        listed[0]
    );
    assert!(!listed[0].contains("noticed"));
    assert!(listed[1].contains("ams") && listed[1].contains("noticed"));
    for direction in ["forward", "reverse"] {
        let lines: Vec<(String, f64)> = page
            .select(&sel(&format!(
                r#"aside [data-direction="{direction}"] figure.chart svg line.rebuild"#
            )))
            .map(|l| {
                (
                    l.value().attr("data-metro").unwrap().to_string(),
                    l.value().attr("x1").unwrap().parse().unwrap(),
                )
            })
            .collect();
        assert_eq!(lines.len(), 2, "{direction}: {lines:?}");
        assert_eq!(lines[0].0, "fra");
        assert!((lines[0].1 - 257.02).abs() < 0.1, "{lines:?}");
        assert_eq!(lines[1].0, "ams");
        // 10 minutes (10 slots of 2.4833) later.
        assert!((lines[1].1 - lines[0].1 - 24.83).abs() < 0.1, "{lines:?}");
        // Issue #50: the server-rendered enlarged chart carries the same
        // Rebuild markers at its own wide geometry; derive the slot scale
        // from the SVG's own plot bounds rather than restating constants.
        let large_svg = page
            .select(&sel(&format!(
                r#"aside [data-direction="{direction}"] #graph-{direction}-tcp .chart-large svg"#
            )))
            .next()
            .expect("enlarged SVG");
        let num = |name: &str| -> f64 { large_svg.value().attr(name).unwrap().parse().unwrap() };
        let plot_left = num("data-plot-left");
        let slot_w = num("data-plot-width") / 120.0;
        let large: Vec<(String, f64)> = page
            .select(&sel(&format!(
                r#"aside [data-direction="{direction}"] #graph-{direction}-tcp .chart-large svg line.rebuild"#
            )))
            .map(|l| {
                (
                    l.value().attr("data-metro").unwrap().to_string(),
                    l.value().attr("x1").unwrap().parse().unwrap(),
                )
            })
            .collect();
        assert_eq!(large.len(), 2, "{direction} enlarged: {large:?}");
        assert_eq!(large[0].0, "fra");
        let expected = plot_left + 89.0 * slot_w;
        assert!(
            (large[0].1 - expected).abs() < 0.1,
            "{large:?} vs {expected}"
        );
        assert!(
            (large[1].1 - large[0].1 - 10.0 * slot_w).abs() < 0.1,
            "{large:?}"
        );
    }
}
