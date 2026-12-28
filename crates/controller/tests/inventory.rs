//! The CSV Inventory (ticket 19, ADR-0007), at Seam 2: the real Controller
//! with its Probes listed in a CSV file the test writes, a fake Agent
//! transport (records installs and config pushes), a manual clock, real
//! ClickHouse, and a stub Cloud that must never be called. Observed through
//! the transport's calls, the Probe list, the Matrix, Map and Triage JSON
//! and HTML, and the stub's calls.

mod support;

use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use pingmesh_export::{AgentConfig, Peer};
use scraper::{Html, Selector};
use serde_json::{Value, json};
use support::cloud::StubCloud;
use support::inventory::InventoryFile;
use support::*;

/// A fixed time, minute-aligned plus a few seconds.
fn t0() -> i64 {
    recent_window_start() + 5
}

fn v4(s: &str) -> Option<Ipv4Addr> {
    Some(s.parse().unwrap())
}

fn v6(s: &str) -> Option<Ipv6Addr> {
    Some(s.parse().unwrap())
}

fn peer(metro: &str, ipv4: &str, ipv6: Option<&str>) -> Peer {
    Peer {
        metro: metro.into(),
        ipv4: v4(ipv4),
        ipv6: ipv6.and_then(v6),
    }
}

/// The installs, as (Metro, SSH address), sorted.
fn installs_at(t: &FakeTransport) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = t
        .agent_calls()
        .into_iter()
        .filter_map(|c| match c {
            AgentCall::Install { metro, address, .. } => Some((metro, address)),
            _ => None,
        })
        .collect();
    v.sort();
    v
}

fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
    v.iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

/// fra: a public region, nothing but its addresses. xyz1: not a public
/// region, so it gives everything, and has no IPv6. ams: a public region
/// with its own name and position.
const THREE: &str = "\
metro,ipv4,ipv6,name,continent,latitude,longitude
fra,203.0.113.20,2001:db8::20,,,,
xyz1,203.0.113.30,,Lab site,Asia,1.29,103.85
ams,203.0.113.10,2001:db8::10,Amsterdam West,,52.0,5.0
";

#[tokio::test]
async fn a_csv_of_three_metros_gives_three_probes_installed_pushed_and_shown_in_every_view() {
    let csv = InventoryFile::new(THREE);
    let cloud = StubCloud::new();
    let agents = FakeAgents::default();
    let w = recent_window_start();
    for m in ["fra", "xyz1", "ams"] {
        agents.finish(window(m, w, vec![]));
    }
    let c = TestController::start_csv(
        &csv.path(),
        ManualClock::at(shown_from(w)),
        &agents,
        Arc::new(cloud.clone()),
        |c| c.primary = true,
    )
    .await;

    c.reconcile().await;
    c.collect().await;

    // The Primary installs the Agent on each, over SSH to its IPv4 address.
    assert_eq!(
        installs_at(&c.transport),
        pairs(&[
            ("ams", "root@203.0.113.10"),
            ("fra", "root@203.0.113.20"),
            ("xyz1", "root@203.0.113.30"),
        ])
    );
    // Each gets the other two as peers, with IPv6 only when both ends have it.
    let config = |metro: &str, peers: Vec<Peer>| AgentConfig {
        metro: metro.into(),
        tcp_port: 7070,
        udp_port: pingmesh_export::DEFAULT_UDP_PORT,
        peers,
        limits: Default::default(),
        firewall: None,
        early_traces: None,
    };
    assert_eq!(
        c.transport.last_push_to("fra"),
        Some(config(
            "fra",
            vec![
                peer("xyz1", "203.0.113.30", None),
                peer("ams", "203.0.113.10", Some("2001:db8::10")),
            ]
        ))
    );
    assert_eq!(
        c.transport.last_push_to("xyz1"),
        Some(config(
            "xyz1",
            vec![
                peer("fra", "203.0.113.20", None),
                peer("ams", "203.0.113.10", None),
            ]
        ))
    );
    assert_eq!(
        c.transport.last_push_to("ams"),
        Some(config(
            "ams",
            vec![
                peer("fra", "203.0.113.20", Some("2001:db8::20")),
                peer("xyz1", "203.0.113.30", None),
            ]
        ))
    );
    assert_eq!(c.transport.pushes().len(), 3);
    // Each is pulled at its address.
    assert_eq!(c.transport.pulls_of("ams"), [None]);
    // No API: the Cloud is never called.
    assert_eq!(cloud.calls(), []);

    // The Matrix: continents in the canonical order, alphabetical within
    // each, from the CSV (xyz1) or the built-in table (fra, ams).
    let matrix = c.matrix().await;
    assert_eq!(
        matrix["groups"],
        json!([
            {"continent": "Europe", "probes": ["ams", "fra"]},
            {"continent": "Asia", "probes": ["xyz1"]},
        ])
    );
    assert_eq!(cell(&matrix, "fra", "ams")["state"], "no_data");
    // The IPv6 Mesh: xyz1 has no IPv6 address.
    let matrix6 = c.get_json("/api/matrix?family=ipv6").await;
    assert_eq!(cell(&matrix6, "fra", "xyz1")["state"], "not_applicable");
    assert_eq!(cell(&matrix6, "fra", "ams")["state"], "no_data");

    // The Probe list.
    let list = c.probe_list().await;
    assert_eq!(probe_metros(&list), ["ams", "fra", "xyz1"]);
    let row = probe_row(&list, "fra");
    assert_eq!(row["name"], "Frankfurt");
    assert_eq!(row["continent"], "Europe");
    assert_eq!(row["ipv4"], "203.0.113.20");
    assert_eq!(row["ipv6"], "2001:db8::20");
    assert_eq!(row["source"], "csv");
    assert_eq!(row["plan"], Value::Null);
    assert_eq!(row["last_pull"], shown_from(w));
    let row = probe_row(&list, "ams");
    assert_eq!(row["name"], "Amsterdam West");
    assert_eq!(row["continent"], "Europe");
    let row = probe_row(&list, "xyz1");
    assert_eq!(row["name"], "Lab site");
    assert_eq!(row["continent"], "Asia");
    assert_eq!(row["ipv6"], Value::Null);
    let (html, _) = c.get_text("/probes").await;
    let doc = Html::parse_document(&html);
    let sel = Selector::parse(r#"tr[data-metro="xyz1"] [data-col="name"]"#).unwrap();
    assert_eq!(
        doc.select(&sel).next().unwrap().text().collect::<String>(),
        "Lab site"
    );

    // The Map: positions from the CSV (ams, xyz1) or the table (fra).
    let map = c.get_json("/api/map").await;
    let at = |metro: &str| {
        let m = map["metros"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["metro"] == metro)
            .unwrap_or_else(|| panic!("no {metro} in {map}"));
        (
            m["name"].clone(),
            m["latitude"].clone(),
            m["longitude"].clone(),
            m["drawn"].clone(),
        )
    };
    assert_eq!(
        at("fra"),
        (
            json!("Frankfurt"),
            json!(50.1109),
            json!(8.6821),
            json!(true)
        )
    );
    assert_eq!(
        at("ams"),
        (
            json!("Amsterdam West"),
            json!(52.0),
            json!(5.0),
            json!(true)
        )
    );
    assert_eq!(
        at("xyz1"),
        (json!("Lab site"), json!(1.29), json!(103.85), json!(true))
    );

    // Triage: every Probe in the thumbnail, in Matrix order.
    let problems = c.get_json("/api/problems").await;
    assert_eq!(
        problems["thumbnail"]["probes"],
        json!(["ams", "fra", "xyz1"])
    );
}

/// The Metros of every config pushed to `metro`, in order.
fn peer_lists_of(t: &FakeTransport, metro: &str) -> Vec<Vec<String>> {
    t.pushes()
        .into_iter()
        .filter(|(m, _)| m == metro)
        .map(|(_, c)| c.peers.into_iter().map(|p| p.metro).collect())
        .collect()
}

#[tokio::test]
async fn adding_a_row_adds_a_probe_and_removing_one_takes_it_out_of_peer_lists_and_views_keeping_its_history()
 {
    let w = recent_window_start() - 600;
    let agents = FakeAgents::default();
    agents.finish(window("ams", w, vec![answered("fra", &times(60, 20.0))]));
    agents.finish(window("fra", w, vec![answered("ams", &times(60, 22.0))]));
    let csv = InventoryFile::new(
        "metro,ipv4,ipv6\nams,203.0.113.10,2001:db8::10\nfra,203.0.113.20,2001:db8::20\n",
    );
    let cloud = StubCloud::new();
    let c = TestController::start_csv(
        &csv.path(),
        ManualClock::at(shown_from(w)),
        &agents,
        Arc::new(cloud.clone()),
        |c| c.primary = true,
    )
    .await;
    c.reconcile().await;
    c.collect().await;
    assert_close(&cell(&c.matrix().await, "ams", "fra")["p50_ms"], 20.0, 1.5);

    // A row is added: the next round installs it and every Agent's peer
    // list gets it.
    csv.write(
        "metro,ipv4,ipv6\nams,203.0.113.10,2001:db8::10\nfra,203.0.113.20,2001:db8::20\n\
         sjc,203.0.113.30,2001:db8::30\n",
    );
    c.reconcile().await;
    assert_eq!(c.transport.installs(), ["ams", "fra", "sjc"]);
    assert_eq!(
        peer_lists_of(&c.transport, "ams"),
        [vec!["fra"], vec!["fra", "sjc"]]
    );
    assert_eq!(
        peer_lists_of(&c.transport, "fra"),
        [vec!["ams"], vec!["ams", "sjc"]]
    );
    assert_eq!(peer_lists_of(&c.transport, "sjc"), [vec!["ams", "fra"]]);
    assert_eq!(probe_metros(&c.probe_list().await), ["sjc", "ams", "fra"]);
    assert_eq!(c.matrix().await["probes"], json!(["sjc", "ams", "fra"]));

    // fra's row is removed: it leaves the peer lists, the Matrix, Map,
    // Triage and Probe list, and gets no more pushes or pulls.
    csv.write("metro,ipv4,ipv6\nams,203.0.113.10,2001:db8::10\nsjc,203.0.113.30,2001:db8::30\n");
    c.reconcile().await;
    assert_eq!(
        peer_lists_of(&c.transport, "ams").last().unwrap(),
        &vec!["sjc"]
    );
    assert_eq!(
        peer_lists_of(&c.transport, "sjc").last().unwrap(),
        &vec!["ams"]
    );
    assert_eq!(peer_lists_of(&c.transport, "fra").len(), 2);
    assert_eq!(probe_metros(&c.probe_list().await), ["sjc", "ams"]);
    assert_eq!(c.matrix().await["probes"], json!(["sjc", "ams"]));
    assert_eq!(
        c.get_json("/api/problems").await["thumbnail"]["probes"],
        json!(["sjc", "ams"])
    );
    let map = c.get_json("/api/map").await;
    let on_map: Vec<&str> = map["metros"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["metro"].as_str().unwrap())
        .collect();
    assert_eq!(on_map, ["sjc", "ams"]);
    let pulls_before = c.transport.pulls_of("fra").len();
    c.collect().await;
    assert_eq!(c.transport.pulls_of("fra").len(), pulls_before);

    // Its history is kept: put back at the same address, its old Window is
    // there again, and that is not a Rebuild.
    csv.write(
        "metro,ipv4,ipv6\nams,203.0.113.10,2001:db8::10\nsjc,203.0.113.30,2001:db8::30\n\
         fra,203.0.113.20,2001:db8::20\n",
    );
    c.reconcile().await;
    let past = c.get_json(&format!("/api/matrix?window={w}")).await;
    assert_close(&cell(&past, "fra", "ams")["p50_ms"], 22.0, 1.5);
    assert_eq!(c.get_json("/api/rebuilds").await["rebuilds"], json!([]));

    // No API, at any point.
    assert_eq!(cloud.calls(), []);
}

const DAY: i64 = 86_400;
const HOUR: i64 = 3600;

/// When fra's VM is replaced: 17 minutes into an hour, three days ago.
fn x() -> i64 {
    hour_of(recent_window_start()) - 3 * DAY + 17 * 60
}

/// ams, fra and sjc, as the scenario starts.
const BEFORE: &str = "\
metro,ipv4,ipv6
ams,203.0.113.10,2001:db8::10
fra,203.0.113.20,2001:db8::20
sjc,203.0.113.30,2001:db8::30
";

/// fra's VM was replaced by one with another IPv4 address (same IPv6).
const FRA_MOVED: &str = "\
metro,ipv4,ipv6
ams,203.0.113.10,2001:db8::10
fra,198.51.100.20,2001:db8::20
sjc,203.0.113.30,2001:db8::30
";

/// ... and then sjc's by one with another IPv6 address (same IPv4).
const SJC_MOVED: &str = "\
metro,ipv4,ipv6
ams,203.0.113.10,2001:db8::10
fra,198.51.100.20,2001:db8::20
sjc,203.0.113.30,2001:db8:5::30
";

/// The Windows before `x`: every 10 minutes for 3 hours, ams to fra and
/// sjc and fra to ams at 20 ms, 60 Pings each.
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

/// ams to fra and sjc at 60 ms (fra's new VM routes differently, and so
/// does the path to sjc), `lost` more Pings to fra unanswered.
fn slow_window(agents: &FakeAgents, start: i64, lost: u32) {
    agents.finish(window(
        "ams",
        start,
        vec![
            with_lost(answered("fra", &times(97, 60.0)), lost),
            answered("sjc", &times(97, 60.0)),
        ],
    ));
}

fn marks(v: &Value) -> Vec<(String, i64, String, String, bool)> {
    v["rebuilds"]
        .as_array()
        .unwrap_or_else(|| panic!("no rebuilds in {v}"))
        .iter()
        .map(|m| {
            (
                m["metro"].as_str().unwrap().to_string(),
                m["at"].as_i64().unwrap(),
                m["old_instance_id"].as_str().unwrap().to_string(),
                m["new_instance_id"].as_str().unwrap().to_string(),
                m["observed"].as_bool().unwrap(),
            )
        })
        .collect()
}

fn mark(
    metro: &str,
    at: i64,
    old: &str,
    new: &str,
    observed: bool,
) -> (String, i64, String, String, bool) {
    (metro.into(), at, old.into(), new.into(), observed)
}

#[tokio::test]
async fn a_metro_whose_address_changes_is_rebuilt_its_baselines_restart_and_the_rebuild_is_marked()
{
    let agents = FakeAgents::default();
    old_windows(&agents);
    let csv = InventoryFile::new(BEFORE);
    let cloud = StubCloud::new();
    let clock = ManualClock::at(shown_from(x() - 120));
    let c = TestController::start_csv(
        &csv.path(),
        clock.clone(),
        &agents,
        Arc::new(cloud.clone()),
        |c| c.primary = true,
    )
    .await;
    c.reconcile().await;
    c.collect().await;
    let before = c.matrix().await;
    assert_close(&cell(&before, "ams", "fra")["baseline_ms"], 20.0, 1.5);

    // fra's VM is replaced and its new address goes into the CSV.
    clock.set(x());
    csv.write(FRA_MOVED);
    c.reconcile().await;

    // The Agent goes onto the new VM, and every peer list has its new address.
    let installs: Vec<String> = c
        .transport
        .agent_calls()
        .into_iter()
        .filter_map(|call| match call {
            AgentCall::Install { address, .. } => Some(address),
            _ => None,
        })
        .collect();
    assert_eq!(installs.last().unwrap(), "root@198.51.100.20");
    assert_eq!(installs.len(), 4);
    for m in ["ams", "sjc"] {
        let fra = c
            .transport
            .last_push_to(m)
            .unwrap()
            .peers
            .into_iter()
            .find(|p| p.metro == "fra")
            .unwrap();
        assert_eq!(fra.ipv4, v4("198.51.100.20"), "{m}'s peer list");
    }
    assert_eq!(c.transport.last_push_to("fra").unwrap().metro, "fra");
    // Recorded as a Rebuild that was noticed, with both addresses.
    let fra_mark = mark(
        "fra",
        x(),
        "203.0.113.20 2001:db8::20",
        "198.51.100.20 2001:db8::20",
        true,
    );
    assert_eq!(
        marks(&c.get_json("/api/rebuilds").await),
        std::slice::from_ref(&fra_mark)
    );

    // The new route, then loss, then the day after.
    for k in 0..12 {
        slow_window(&agents, x() + 60 + 2 * HOUR * k, 0);
    }
    slow_window(&agents, x() + 13 * HOUR, 0);
    slow_window(&agents, x() + 13 * HOUR + 60, 3);
    slow_window(&agents, x() + DAY, 0);
    clock.set(shown_from(x() + DAY));
    c.collect().await;
    c.reconcile().await;

    // 13 h after: fra's Pairs have no Baseline, so 60 ms is Healthy; ams ->
    // sjc still has its 20 ms Baseline, so 60 ms is red.
    let m = c
        .get_json(&format!("/api/matrix?window={}", x() + 13 * HOUR))
        .await;
    let ams_fra = cell(&m, "ams", "fra");
    assert_eq!(ams_fra["state"], "healthy", "{ams_fra}");
    assert_eq!(ams_fra["baseline_ms"], Value::Null, "{ams_fra}");
    let ams_sjc = cell(&m, "ams", "sjc");
    assert_eq!(
        (&ams_sjc["state"], &ams_sjc["level"]),
        (&json!("degraded"), &json!("red"))
    );
    assert_close(&ams_sjc["baseline_ms"], 20.0, 1.5);
    // Loss still counts: 3 of 100 lost is red.
    let m = c
        .get_json(&format!("/api/matrix?window={}", x() + 13 * HOUR + 60))
        .await;
    let ams_fra = cell(&m, "ams", "fra");
    assert_eq!(
        (&ams_fra["state"], &ams_fra["level"]),
        (&json!("degraded"), &json!("red"))
    );
    // 24 h after: the Baseline is from the new VM's Windows only.
    let m = c
        .get_json(&format!("/api/matrix?window={}", x() + DAY))
        .await;
    let ams_fra = cell(&m, "ams", "fra");
    assert_eq!(ams_fra["state"], "healthy", "{ams_fra}");
    assert_close(&ams_fra["baseline_ms"], 60.0, 1.5);
    // The Window before the Rebuild is judged as it was.
    let m = c
        .get_json(&format!("/api/matrix?window={}", x() - 120))
        .await;
    assert_close(&cell(&m, "ams", "fra")["baseline_ms"], 20.0, 1.5);

    // A change of the IPv6 address alone is a Rebuild too.
    let y = x() + DAY + 120;
    clock.set(y);
    csv.write(SJC_MOVED);
    c.reconcile().await;
    let sjc_mark = mark(
        "sjc",
        y,
        "203.0.113.30 2001:db8::30",
        "203.0.113.30 2001:db8:5::30",
        true,
    );
    assert_eq!(
        marks(&c.get_json("/api/rebuilds").await),
        [fra_mark.clone(), sjc_mark.clone()]
    );
    // Reading the same file again changes nothing.
    c.reconcile().await;
    assert_eq!(marks(&c.get_json("/api/rebuilds").await).len(), 2);

    // Marked on the Probe list and on the Pair's timelines.
    let list = c.probe_list().await;
    assert_eq!(probe_row(&list, "fra")["rebuilds"][0]["at"], x());
    assert_eq!(probe_row(&list, "fra")["rebuilds"][0]["observed"], true);
    let (html, _) = c.get_text("/probes").await;
    let doc = Html::parse_document(&html);
    let sel = Selector::parse(r#"tr[data-metro="sjc"] [data-col="rebuilds"] .rebuild"#).unwrap();
    let shown: Vec<String> = doc.select(&sel).map(|e| e.text().collect()).collect();
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert!(
        shown[0].contains("Rebuilt") && shown[0].contains("(noticed)"),
        "{shown:?}"
    );
    let w = x() + 1800;
    let pair = c
        .get_json(&format!("/api/pair?src=ams&dst=fra&window={w}"))
        .await;
    assert_eq!(pair["rebuilds"][0]["metro"], "fra");
    assert_eq!(pair["rebuilds"][0]["at"], x());

    assert_eq!(cloud.calls(), []);
}

#[tokio::test]
async fn record_only_marks_a_vm_rebuilt_behind_the_same_address_as_a_rebuild() {
    let agents = FakeAgents::default();
    old_windows(&agents);
    let csv = InventoryFile::new(BEFORE);
    let cloud = StubCloud::new();
    let clock = ManualClock::at(shown_from(x() - 120));
    let c = TestController::start_csv(
        &csv.path(),
        clock.clone(),
        &agents,
        Arc::new(cloud.clone()),
        |c| c.primary = true,
    )
    .await;
    c.reconcile().await;
    c.collect().await;
    let calls_before = c.transport.agent_calls().len();

    // fra's VM was reinstalled behind its address; the operator says so.
    clock.set(x());
    let role = c.controller.primary_role().unwrap();
    let done = c.controller.record_rebuild(&role, "fra").await.unwrap();
    assert_eq!(done.metro, "fra");
    assert_eq!(done.rebuilt_at, x());

    // Recorded as made by the command, not noticed.
    let got = marks(&c.get_json("/api/rebuilds").await);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!((got[0].0.as_str(), got[0].1, got[0].4), ("fra", x(), false));
    assert_eq!(got[0].2, "203.0.113.20 2001:db8::20");
    // The new VM has no Agent: it is installed at the same address, and
    // gets its peer list again.
    let after: Vec<AgentCall> = c.transport.agent_calls()[calls_before..].to_vec();
    assert!(
        matches!(&after[0], AgentCall::Install { metro, address, .. }
            if metro == "fra" && address == "root@203.0.113.20"),
        "{after:?}"
    );
    assert!(
        after
            .iter()
            .any(|call| matches!(call, AgentCall::ApplyConfig { metro, .. } if metro == "fra")),
        "{after:?}"
    );
    assert_eq!(
        after
            .iter()
            .filter(|call| matches!(call, AgentCall::Install { .. }))
            .count(),
        1
    );

    // fra's Pairs restart their Baselines.
    slow_window(&agents, x() + HOUR, 0);
    clock.set(shown_from(x() + HOUR));
    c.collect().await;
    let m = c.matrix().await;
    let ams_fra = cell(&m, "ams", "fra");
    assert_eq!(ams_fra["baseline_ms"], Value::Null, "{ams_fra}");
    assert_eq!(ams_fra["state"], "healthy", "{ams_fra}");
    assert_close(&cell(&m, "ams", "sjc")["baseline_ms"], 20.0, 1.5);

    // A second one behind the same address is a second mark.
    clock.set(x() + 2 * HOUR);
    c.controller.record_rebuild(&role, "fra").await.unwrap();
    assert_eq!(marks(&c.get_json("/api/rebuilds").await).len(), 2);
    // A Metro that is not in the Inventory has nothing to rebuild.
    let err = c.controller.record_rebuild(&role, "nrt").await.unwrap_err();
    assert!(err.to_string().contains("nrt"), "{err}");
    assert_eq!(marks(&c.get_json("/api/rebuilds").await).len(), 2);

    assert_eq!(cloud.calls(), []);
}

#[tokio::test]
async fn a_row_that_cannot_be_reached_is_reported_and_retried_and_the_others_carry_on() {
    let csv = InventoryFile::new(BEFORE);
    let agents = FakeAgents::default();
    let c = TestController::start_csv(
        &csv.path(),
        ManualClock::at(t0()),
        &agents,
        Arc::new(StubCloud::new()),
        |c| c.primary = true,
    )
    .await;
    // fra's VM refuses SSH (not booted yet, or its keys are missing).
    c.transport.fail_installs("fra", true);
    c.reconcile().await;

    // ams and sjc are installed and peer each other; fra is left out.
    assert_eq!(peer_lists_of(&c.transport, "ams"), [vec!["sjc"]]);
    assert_eq!(peer_lists_of(&c.transport, "sjc"), [vec!["ams"]]);
    assert!(peer_lists_of(&c.transport, "fra").is_empty());
    // The Probe list reports it, in JSON and HTML, and still lists it.
    let list = c.probe_list().await;
    let failed = notes_of(&list, "install_failed");
    assert_eq!(failed.len(), 1, "{list}");
    assert_eq!(failed[0].0, "fra");
    assert!(failed[0].1.contains("retrying next round"), "{failed:?}");
    assert_eq!(probe_metros(&list), ["sjc", "ams", "fra"]);
    let (html, _) = c.get_text("/probes").await;
    let doc = Html::parse_document(&html);
    let sel =
        Selector::parse(r#"#report li[data-metro="fra"][data-kind="install_failed"]"#).unwrap();
    let li = doc.select(&sel).next().expect("the note is on the page");
    assert!(li.text().collect::<String>().contains("Install failed"));

    // The next round tries again, and once it gets in, fra joins the Mesh.
    c.reconcile().await;
    assert_eq!(c.transport.installs(), ["ams", "fra", "sjc", "fra"]);
    c.transport.fail_installs("fra", false);
    c.reconcile().await;
    assert_eq!(c.transport.installs(), ["ams", "fra", "sjc", "fra", "fra"]);
    assert_eq!(peer_lists_of(&c.transport, "fra"), [vec!["ams", "sjc"]]);
    assert_eq!(
        peer_lists_of(&c.transport, "ams").last().unwrap(),
        &vec!["fra", "sjc"]
    );
    assert!(notes_of(&c.probe_list().await, "install_failed").is_empty());
}

#[tokio::test]
async fn a_malformed_csv_is_reported_with_its_line_and_the_last_good_inventory_stays_in_use() {
    let csv = InventoryFile::new(THREE);
    let agents = FakeAgents::default();
    let cloud = StubCloud::new();
    let c = TestController::start_csv(
        &csv.path(),
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud.clone()),
        |c| c.primary = true,
    )
    .await;
    c.reconcile().await;
    let pushes = c.transport.pushes().len();
    let path = csv.path().display().to_string();

    for (text, want) in [
        // A missing column.
        (
            "metro,ipv6\nams,2001:db8::10\n",
            "line 1: missing column ipv4",
        ),
        // A misspelt one.
        (
            "metro,ipv4,contnent\nams,203.0.113.10,Europe\n",
            "line 1: unknown column \"contnent\"",
        ),
        // A duplicate Metro, after a blank line and a comment.
        (
            "metro,ipv4\nams,203.0.113.10\n\n# the old one:\nams,203.0.113.11\n",
            "line 5: Metro ams is listed twice (also on line 2)",
        ),
        // A bad IPv4 address.
        (
            "metro,ipv4\nams,203.0.113.10\nfra,203.0.113.300\n",
            "line 3: Metro fra: ipv4 \"203.0.113.300\" is not an IPv4 address",
        ),
        // A bad IPv6 address.
        (
            "metro,ipv4,ipv6\nams,203.0.113.10,203.0.113.11\n",
            "line 2: Metro ams: ipv6 \"203.0.113.11\" is not an IPv6 address",
        ),
        // A Metro that is not a public region, without coordinates.
        (
            "metro,ipv4,name,continent\nams,203.0.113.10,,\nxyz1,203.0.113.30,Lab site,Asia\n",
            "line 3: Metro xyz1 is not a public region the Controller knows, so it needs \
             latitude, longitude",
        ),
        // ... or without anything.
        (
            "metro,ipv4\nxyz1,203.0.113.30\n",
            "line 2: Metro xyz1 is not a public region the Controller knows, so it needs \
             name, continent, latitude, longitude",
        ),
        // A position off the globe.
        (
            "metro,ipv4,latitude,longitude\nams,203.0.113.10,95,4.9\n",
            "line 2: Metro ams has coordinates out of range",
        ),
        // More values than columns.
        (
            "metro,ipv4\nams,203.0.113.10,2001:db8::10\n",
            "line 2: 3 values, but the header names 2 columns",
        ),
    ] {
        csv.write(text);
        c.reconcile().await;
        let list = c.probe_list().await;
        let errors: Vec<String> = notes_of(&list, "inventory_error")
            .into_iter()
            .map(|(_, m)| m)
            .collect();
        assert!(
            errors
                .iter()
                .any(|e| e.starts_with(&format!("{path}: {want}"))),
            "{text:?}: {errors:?}"
        );
        assert!(
            errors
                .last()
                .unwrap()
                .contains("keeping the last good Inventory (3 Probes)"),
            "{errors:?}"
        );
        // The last good Inventory is still the Mesh, untouched.
        assert_eq!(probe_metros(&list), ["ams", "fra", "xyz1"], "{text:?}");
        assert_eq!(probe_row(&list, "ams")["ipv4"], "203.0.113.10");
        assert_eq!(c.transport.pushes().len(), pushes, "{text:?}");
    }
    // A missing file is kept the same way.
    std::fs::remove_file(csv.path()).unwrap();
    c.reconcile().await;
    let list = c.probe_list().await;
    let errors = notes_of(&list, "inventory_error");
    assert!(
        errors[0].1.starts_with(&format!("{path}: reading it")),
        "{errors:?}"
    );
    assert_eq!(probe_metros(&list), ["ams", "fra", "xyz1"]);
    let (html, _) = c.get_text("/probes").await;
    assert!(html.contains("Inventory error"), "{html}");

    // A restart while the file is still bad keeps it too, with its
    // continents and names.
    csv.write("metro,ipv4\nams,not an address\n");
    let c = c.restart_csv(&agents, Arc::new(cloud.clone())).await;
    c.refresh().await;
    let list = c.probe_list().await;
    assert_eq!(probe_metros(&list), ["ams", "fra", "xyz1"]);
    assert_eq!(probe_row(&list, "xyz1")["name"], "Lab site");
    assert_eq!(
        c.matrix().await["groups"],
        json!([
            {"continent": "Europe", "probes": ["ams", "fra"]},
            {"continent": "Asia", "probes": ["xyz1"]},
        ])
    );
    assert_eq!(notes_of(&list, "inventory_error").len(), 2);

    // Fixed: the next round takes it.
    csv.write("metro,ipv4\nams,203.0.113.10\n");
    c.reconcile().await;
    let list = c.probe_list().await;
    assert_eq!(probe_metros(&list), ["ams"]);
    assert!(notes_of(&list, "inventory_error").is_empty());
    assert_eq!(cloud.calls(), []);
}

#[tokio::test]
async fn a_non_primary_controller_reads_the_csv_and_pulls_it_but_never_installs_or_pushes() {
    let w = recent_window_start();
    let agents = FakeAgents::default();
    agents.finish(window("ams", w, vec![answered("fra", &times(60, 20.0))]));
    let csv = InventoryFile::new(BEFORE);
    let cloud = StubCloud::new();
    let c = TestController::start_csv(
        &csv.path(),
        ManualClock::at(shown_from(w)),
        &agents,
        Arc::new(cloud.clone()),
        |_| {},
    )
    .await;

    c.reconcile().await;
    c.collect().await;
    csv.write(FRA_MOVED);
    c.reconcile().await;

    assert_eq!(c.transport.agent_calls(), []);
    assert_eq!(cloud.calls(), []);
    // It knows the Probes, pulls them and shows them.
    let list = c.probe_list().await;
    assert_eq!(probe_metros(&list), ["sjc", "ams", "fra"]);
    assert_eq!(probe_row(&list, "fra")["ipv4"], "198.51.100.20");
    assert_eq!(c.transport.pulls_of("ams"), [None]);
    assert_close(&cell(&c.matrix().await, "ams", "fra")["p50_ms"], 20.0, 1.5);
    // It notices the new address as a Rebuild too (its Baselines restart).
    let got = marks(&c.get_json("/api/rebuilds").await);
    assert_eq!(got.len(), 1);
    assert_eq!((got[0].0.as_str(), got[0].4), ("fra", true));
    // It cannot record one by hand.
    assert!(c.controller.primary_role().is_none());
}

#[tokio::test]
async fn a_record_only_rebuild_the_command_could_not_finish_is_finished_by_the_running_primary() {
    let agents = FakeAgents::default();
    old_windows(&agents);
    let csv = InventoryFile::new(BEFORE);
    let cloud = StubCloud::new();
    let clock = ManualClock::at(shown_from(x() - 120));
    let running = TestController::start_csv(
        &csv.path(),
        clock.clone(),
        &agents,
        Arc::new(cloud.clone()),
        |c| c.primary = true,
    )
    .await;
    running.reconcile().await;
    running.collect().await;
    assert_eq!(running.transport.installs(), ["ams", "fra", "sjc"]);

    // The command runs in its own process while fra's new VM still
    // refuses SSH: it records the Rebuild, and the install fails.
    clock.set(x());
    let command = running
        .second_process(&agents, Arc::new(cloud.clone()))
        .await;
    command.refresh().await;
    command.transport.fail_installs("fra", true);
    let role = command.controller.primary_role().unwrap();
    let done = command
        .controller
        .record_rebuild(&role, "fra")
        .await
        .unwrap();
    assert!(
        done.notes
            .iter()
            .any(|n| n.metro == "fra" && n.message.contains("retrying")),
        "{:?}",
        done.notes
    );

    // The running Primary installed fra before the Rebuild, so it installs
    // it again on its next round, and pushes its peer list.
    clock.set(x() + 300);
    running.reconcile().await;
    assert_eq!(running.transport.installs(), ["ams", "fra", "sjc", "fra"]);
    assert_eq!(
        peer_lists_of(&running.transport, "fra"),
        [vec!["ams", "sjc"], vec!["ams", "sjc"]]
    );
    // And only once.
    running.reconcile().await;
    assert_eq!(running.transport.installs().len(), 4);
}

/// Runs `pingmesh controller <args>`; (success, stderr).
fn cli(args: &[&str]) -> (bool, String) {
    let out = std::process::Command::new(pingmesh_testkit::pingmesh_binary())
        .arg("controller")
        .args(args)
        .env_remove("VULTR_API_KEY")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[tokio::test]
async fn the_record_only_command_records_a_rebuild_on_the_primary_without_any_api() {
    let csv = InventoryFile::new("metro,ipv4\nams,127.0.0.1\nfra,127.0.0.2\nsjc,127.0.0.3\n");
    let agents = FakeAgents::default();
    let c = TestController::start_csv(
        &csv.path(),
        ManualClock::at(t0()),
        &agents,
        Arc::new(StubCloud::new()),
        |c| c.primary = true,
    )
    .await;
    // The config file the command reads: the same database; no SSH server
    // answers at the Probes' addresses; an API URL nothing answers at.
    let closed_port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let ch = &c.config.clickhouse;
    let toml = |primary: bool| {
        format!(
            "primary = {primary}\n\n[http]\nbind = \"127.0.0.1:0\"\n\n\
             [clickhouse]\nurl = {:?}\ndatabase = {:?}\nuser = {:?}\npassword = {:?}\n\n\
             [ssh]\nport = {closed_port}\nconnect_timeout_secs = 2\nhost_key_checking = \"no\"\n\n\
             [fleet]\ninventory_csv = {:?}\n\n[fleet.vultr]\napi_url = \"http://127.0.0.1:9/v2\"\n",
            ch.url,
            ch.database,
            ch.user.as_deref().unwrap(),
            ch.password.as_deref().unwrap(),
            csv.path().display().to_string(),
        )
    };
    let dir = tempfile::tempdir().unwrap();
    let (primary, standby) = (
        dir.path().join("primary.toml"),
        dir.path().join("standby.toml"),
    );
    std::fs::write(&primary, toml(true)).unwrap();
    std::fs::write(&standby, toml(false)).unwrap();
    let primary = primary.display().to_string();
    let standby = standby.display().to_string();

    // Not on the Controller that is not the Primary.
    let (ok, err) = cli(&[
        "rebuild-probe",
        "--config",
        &standby,
        "--record-only",
        "--metro",
        "fra",
    ]);
    assert!(!ok);
    assert!(err.contains("only the Primary"), "{err}");
    // Without --record-only, the CSV Inventory has no way to replace a VM.
    let (ok, err) = cli(&["rebuild-probe", "--config", &primary, "--metro", "fra"]);
    assert!(!ok);
    assert!(err.contains("--record-only"), "{err}");
    // Nor to delete one.
    let (ok, err) = cli(&["delete-probe", "--config", &primary, "--metro", "fra"]);
    assert!(!ok);
    assert!(err.contains("remove fra's row"), "{err}");
    assert_eq!(c.get_json("/api/rebuilds").await["rebuilds"], json!([]));

    // On the Primary: recorded, then the install over SSH is tried (and
    // here fails, which the running Controller retries).
    let (ok, err) = cli(&[
        "rebuild-probe",
        "--config",
        &primary,
        "--record-only",
        "--metro",
        "fra",
    ]);
    assert!(ok, "{err}");
    assert!(
        err.contains("recorded a Rebuild of the Probe in fra (127.0.0.2)"),
        "{err}"
    );
    assert!(err.contains("fra: installing the Agent"), "{err}");
    let got = marks(&c.get_json("/api/rebuilds").await);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(
        (got[0].0.as_str(), got[0].2.as_str(), got[0].4),
        ("fra", "127.0.0.2", false)
    );
}

/// A fleet reconcile round that adopts the same Inventory (even after a
/// malformed CSV keeps the last good one) must not clear cached read models;
/// a real change to an address, IPv6 or the Metro set must.
#[tokio::test]
async fn a_no_op_fleet_reconcile_keeps_cached_views_and_a_real_fleet_change_clears_them() {
    let csv = InventoryFile::new(THREE);
    let agents = FakeAgents::default();
    let cloud = StubCloud::new();
    let w = recent_window_start();
    for m in ["fra", "xyz1", "ams"] {
        agents.finish(window(m, w, vec![]));
    }
    let c = TestController::start_csv(
        &csv.path(),
        ManualClock::at(shown_from(w)),
        &agents,
        Arc::new(cloud.clone()),
        |c| c.primary = true,
    )
    .await;
    c.reconcile().await;
    c.collect().await;

    // Populate the cached views (Matrix, Problems, Episodes) for w.
    for path in ["/api/matrix", "/api/problems", "/api/episodes"] {
        c.get_json(path).await;
    }
    let entries = c.controller.cache_stats().entries;
    let invalidations = c.controller.cache_stats().invalidations;
    assert!(entries >= 3, "the views are cached: {entries}");

    // Re-reading the same valid CSV around a reconcile interval is a no-op.
    c.reconcile().await;
    assert_eq!(
        c.controller.cache_stats().entries,
        entries,
        "a no-op fleet reconcile kept the cached views"
    );
    assert_eq!(
        c.controller.cache_stats().invalidations,
        invalidations,
        "a no-op fleet reconcile did not invalidate the cache"
    );

    // A malformed CSV keeps the last good Inventory: still a no-op for the
    // cache, not a structural change.
    csv.write("metro,ipv4\nams,not an address\n");
    c.reconcile().await;
    assert_eq!(
        c.controller.cache_stats().entries,
        entries,
        "keeping the last good Inventory kept the cached views"
    );
    assert_eq!(
        c.controller.cache_stats().invalidations,
        invalidations,
        "keeping the last good Inventory did not invalidate the cache"
    );

    // A changed Metro metadata line (name) with the same Probes is still a
    // fleet change and clears the cached views.
    csv.write(&THREE.replace("Amsterdam West", "Amsterdam East"));
    c.reconcile().await;
    assert_eq!(
        c.controller.cache_stats().entries,
        0,
        "a changed Metro cleared the cached views"
    );
    assert!(
        c.controller.cache_stats().invalidations > invalidations,
        "a changed Metro invalidated the cache"
    );

    // Re-cache, then change only ams's IPv6 address: a fleet change clears
    // the cached views.
    for path in ["/api/matrix", "/api/problems", "/api/episodes"] {
        c.get_json(path).await;
    }
    let entries = c.controller.cache_stats().entries;
    let invalidations = c.controller.cache_stats().invalidations;
    assert!(entries >= 3);
    csv.write(&THREE.replace("2001:db8::10", "2001:db8:5::10"));
    c.reconcile().await;
    assert_eq!(
        c.controller.cache_stats().entries,
        0,
        "a changed IPv6 address cleared the cached views"
    );
    assert!(c.controller.cache_stats().invalidations > invalidations);

    // Re-cache, then remove xyz1 from the Metro set (its Probe goes too):
    // the Metro set change clears the cached views.
    for path in ["/api/matrix", "/api/problems", "/api/episodes"] {
        c.get_json(path).await;
    }
    let invalidations = c.controller.cache_stats().invalidations;
    let two = "\
metro,ipv4,ipv6,name,continent,latitude,longitude
fra,203.0.113.20,2001:db8::20,,,,
ams,203.0.113.10,2001:db8:5::10,,,,
";
    csv.write(two);
    c.reconcile().await;
    assert_eq!(
        c.controller.cache_stats().entries,
        0,
        "a changed Metro set cleared the cached views"
    );
    assert!(c.controller.cache_stats().invalidations > invalidations);
}
