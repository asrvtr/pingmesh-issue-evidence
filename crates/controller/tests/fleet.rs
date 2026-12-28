//! Fleet provisioning (ticket 12), at Seam 2: the real Controller with a
//! stub Cloud (in-memory fleet, every call recorded), a fake Agent
//! transport (records installs and config pushes), a manual clock and real
//! ClickHouse. Observed through the stub's calls, the transport's calls,
//! the Probe list (`/api/probes`, `/probes`) and the Matrix.

mod support;

use std::sync::Arc;

use pingmesh_export::{AgentConfig, Peer};
use scraper::{Html, Selector};
use support::cloud::{CloudCall, StubCloud, dedicated, ipv6_only, plan};
use support::*;

/// A fixed time, minute-aligned plus a few seconds.
fn t0() -> i64 {
    recent_window_start() + 5
}

fn creates_by_metro(cloud: &StubCloud) -> Vec<(String, String)> {
    cloud
        .creates()
        .into_iter()
        .map(|n| (n.region, n.plan))
        .collect()
}

fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
    v.iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

#[tokio::test]
async fn missing_metros_get_one_create_each_on_the_cheapest_qualifying_plan_and_a_rerun_creates_nothing()
 {
    let cloud = StubCloud::new()
        .offer(
            "ams",
            vec![
                plan("vc2-1c-2gb", 1000, 2048),
                plan("vhp-1c-1gb-amd", 600, 1024),
                plan("vc2-1c-1gb", 500, 1024),
            ],
        )
        .offer(
            "fra",
            vec![
                plan("vc2-1c-1gb", 500, 1024),
                plan("vc2-1c-0.5gb", 350, 512),
            ],
        )
        .offer("sjc", vec![plan("vc2-1c-1gb", 500, 1024)])
        .existing("sjc", "vc2-1c-1gb");
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![
            metro("ams", "Amsterdam", "Europe"),
            metro("fra", "Frankfurt", "Europe"),
            metro("sjc", "Silicon Valley", "North America"),
        ],
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud.clone()),
        |c| c.primary = true,
    )
    .await;

    c.reconcile().await;

    // One create per missing Metro (sjc already has its Probe), each on
    // the cheapest qualifying plan offered there.
    assert_eq!(
        creates_by_metro(&cloud),
        pairs(&[("ams", "vc2-1c-1gb"), ("fra", "vc2-1c-0.5gb")])
    );
    for new in cloud.creates() {
        assert_eq!(new.os_id, OS_ID, "{new:?}");
        assert_eq!(new.tags, ["pingmesh"], "{new:?}");
        assert!(new.enable_ipv6, "{new:?}");
        assert!(
            new.user_data.starts_with("#cloud-config\n"),
            "{}",
            new.user_data
        );
        for key in CONTROLLER_KEYS {
            assert!(
                new.user_data.contains(key),
                "cloud-init lacks {key}:\n{}",
                new.user_data
            );
        }
        // chrony must be enabled, not merely installed: otherwise the kernel
        // has no NTP discipline and every absolute one-way delay is withheld.
        assert!(
            new.user_data.contains("systemctl enable --now chrony"),
            "cloud-init does not enable chrony:\n{}",
            new.user_data
        );
        // New Probes get the shared kernel tuning script from cloud-init.
        assert!(
            new.user_data
                .contains(pingmesh_controller::fleet::PROBE_TUNING_PATH),
            "cloud-init does not install the Probe tuning script:\n{}",
            new.user_data
        );
        assert!(
            new.user_data
                .contains("net.netfilter.nf_conntrack_max = 65536"),
            "cloud-init lacks the Probe tuning values:\n{}",
            new.user_data
        );
    }

    // Running the reconcile again creates nothing more.
    c.reconcile().await;
    c.reconcile().await;
    assert_eq!(cloud.creates().len(), 2, "{:?}", cloud.calls());
    assert_eq!(cloud.mutating_calls().len(), 2, "{:?}", cloud.calls());
    assert_eq!(cloud.fleet().len(), 3);
}

#[tokio::test]
async fn plan_selection_excludes_ipv6_only_and_dedicated_plans_breaks_ties_on_memory_honours_a_pin_and_skips_a_metro_with_no_plan()
 {
    let cloud = StubCloud::new()
        // The IPv6-only and the dedicated plan are cheaper, but don't qualify.
        .offer(
            "ewr",
            vec![
                ipv6_only("vc2-1c-0.5gb-v6", 250, 512),
                dedicated("voc-c-1c-2gb", 200, 2048),
                plan("vc2-1c-0.5gb", 350, 512),
            ],
        )
        // Same price: the smaller memory wins, wherever it is listed.
        .offer(
            "lhr",
            vec![plan("vhf-1c-2gb", 500, 2048), plan("vc2-1c-1gb", 500, 1024)],
        )
        // Pinned in config: overrides the rule.
        .offer(
            "nrt",
            vec![
                plan("vc2-1c-1gb", 500, 1024),
                plan("vhf-2c-4gb", 2400, 4096),
            ],
        )
        // Nothing qualifies.
        .offer(
            "mex",
            vec![
                ipv6_only("vc2-1c-0.5gb-v6", 250, 512),
                dedicated("voc-c-1c-2gb", 2800, 2048),
            ],
        );
    let mut nrt = metro("nrt", "Tokyo", "Asia");
    nrt.plan = Some("vhf-2c-4gb".into());
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![
            metro("ewr", "New Jersey", "North America"),
            metro("mex", "Mexico City", "North America"),
            metro("lhr", "London", "Europe"),
            nrt,
        ],
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud.clone()),
        |c| c.primary = true,
    )
    .await;

    c.reconcile().await;

    assert_eq!(
        creates_by_metro(&cloud),
        pairs(&[
            ("ewr", "vc2-1c-0.5gb"),
            ("lhr", "vc2-1c-1gb"),
            ("nrt", "vhf-2c-4gb"),
        ])
    );
    let list = c.probe_list().await;
    let skipped = notes_of(&list, "skipped");
    assert_eq!(skipped.len(), 1, "{list}");
    assert_eq!(skipped[0].0, "mex");
    assert!(skipped[0].1.contains("no qualifying plan"), "{list}");

    // The Probe list shows each Probe's chosen plan, in JSON and HTML.
    assert_eq!(probe_metros(&list), ["ewr", "lhr", "nrt"]);
    for (m, p) in [
        ("ewr", "vc2-1c-0.5gb"),
        ("lhr", "vc2-1c-1gb"),
        ("nrt", "vhf-2c-4gb"),
    ] {
        assert_eq!(probe_row(&list, m)["plan"], p, "{list}");
    }
    let (html, _) = c.get_text("/probes").await;
    let doc = Html::parse_document(&html);
    for (m, p) in [
        ("ewr", "vc2-1c-0.5gb"),
        ("lhr", "vc2-1c-1gb"),
        ("nrt", "vhf-2c-4gb"),
    ] {
        let sel = Selector::parse(&format!(r#"tr[data-metro="{m}"] td[data-col="plan"]"#)).unwrap();
        let td = doc
            .select(&sel)
            .next()
            .unwrap_or_else(|| panic!("no plan cell for {m}"));
        assert_eq!(td.text().collect::<String>(), p);
    }
    let sel = Selector::parse(r#"#report li[data-metro="mex"][data-kind="skipped"]"#).unwrap();
    let li = doc.select(&sel).next().expect("mex reported as skipped");
    assert!(li.text().collect::<String>().contains("Skipped"));
}

#[tokio::test]
async fn a_metro_the_cloud_refuses_or_cannot_serve_is_reported_and_skipped_and_the_others_are_created()
 {
    let cloud = StubCloud::new()
        .offer("ams", vec![plan("vc2-1c-1gb", 500, 1024)])
        .offer("sao", vec![plan("vc2-1c-1gb", 750, 1024)])
        .refuse("sao", "out of stock in this location")
        .offer("fra", vec![plan("vc2-1c-1gb", 500, 1024)]);
    // `xyz1`: a site added by hand that the Cloud cannot provision yet (it
    // knows no plans there).
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![
            metro("ams", "Amsterdam", "Europe"),
            metro("sao", "São Paulo", "South America"),
            metro("xyz1", "Private site", "Asia"),
            metro("fra", "Frankfurt", "Europe"),
        ],
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud.clone()),
        |c| c.primary = true,
    )
    .await;

    c.reconcile().await;

    let mut regions: Vec<String> = cloud.fleet().into_iter().map(|i| i.region).collect();
    regions.sort();
    assert_eq!(regions, ["ams", "fra"]);
    let list = c.probe_list().await;
    assert_eq!(probe_metros(&list), ["ams", "fra"]);
    let skipped = notes_of(&list, "skipped");
    let metros: Vec<&str> = skipped.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(metros, ["sao", "xyz1"], "{list}");
    assert!(skipped[0].1.contains("out of stock"), "{list}");
}

#[tokio::test]
async fn a_non_primary_controller_makes_no_changing_calls() {
    let cloud = StubCloud::new()
        .offer("ams", vec![plan("vc2-1c-1gb", 500, 1024)])
        .offer("fra", vec![plan("vc2-1c-1gb", 500, 1024)])
        .existing("fra", "vc2-1c-1gb");
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![
            metro("ams", "Amsterdam", "Europe"),
            metro("fra", "Frankfurt", "Europe"),
        ],
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud.clone()),
        |_| {},
    )
    .await;

    c.collect().await;
    c.reconcile().await;
    c.reconcile().await;

    // It reads the fleet, but creates, deletes, installs and pushes nothing.
    assert!(
        cloud
            .calls()
            .iter()
            .any(|c| matches!(c, CloudCall::Instances(_)))
    );
    assert_eq!(cloud.mutating_calls(), [], "{:?}", cloud.calls());
    assert_eq!(c.transport.agent_calls(), []);
    // It still collects and shows the Probe the Primary made.
    assert_eq!(c.matrix().await["probes"], serde_json::json!(["fra"]));
    let list = c.probe_list().await;
    let skipped = notes_of(&list, "skipped");
    assert_eq!(skipped.len(), 1, "{list}");
    assert_eq!(skipped[0].0, "ams");
    assert!(skipped[0].1.contains("the Primary creates it"), "{list}");
}

/// The peers in a pushed config, by Metro.
fn peers(config: &AgentConfig) -> Vec<&Peer> {
    let mut p: Vec<&Peer> = config.peers.iter().collect();
    p.sort_by(|a, b| a.metro.cmp(&b.metro));
    p
}

#[tokio::test]
async fn a_site_added_by_config_edit_joins_the_mesh_and_leaves_existing_pairs_alone() {
    let w = recent_window_start() - 600;
    let clock = ManualClock::at(shown_from(w));
    let cloud = StubCloud::new()
        .region("ams", "Amsterdam", "Europe")
        .region("fra", "Frankfurt", "Europe")
        .offer("ams", vec![plan("vc2-1c-1gb", 500, 1024)])
        .offer("fra", vec![plan("vc2-1c-1gb", 500, 1024)])
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb")
        // Not a public region; it has no IPv6.
        .offer("lab1", vec![plan("vc2-1c-1gb", 900, 1024)])
        .without_ipv6("lab1");
    let ams = cloud.instance_in("ams");
    let fra = cloud.instance_in("fra");

    // History: ams -> fra at 20 ms for ten Windows (the Baseline), then the
    // current Window at 40 ms (red: Baseline + max(25%, 15 ms) = 35 ms).
    let agents = FakeAgents::default();
    for k in 1..=10 {
        agents.finish(window(
            "ams",
            w - 60 * k,
            vec![answered("fra", &times(60, 20.0))],
        ));
        agents.finish(window(
            "fra",
            w - 60 * k,
            vec![answered("ams", &times(60, 20.0))],
        ));
    }
    agents.finish(window("ams", w, vec![answered("fra", &times(60, 40.0))]));
    agents.finish(window("fra", w, vec![answered("ams", &times(60, 20.0))]));

    let metros = vec![
        metro("ams", "Amsterdam", "Europe"),
        metro("fra", "Frankfurt", "Europe"),
    ];
    let c = TestController::start_fleet(metros, clock, &agents, Arc::new(cloud.clone()), |c| {
        c.primary = true
    })
    .await;
    c.refresh().await;
    c.collect().await;
    c.reconcile().await;
    let before = c.matrix().await;
    assert_eq!(before["probes"], serde_json::json!(["ams", "fra"]));
    let ams_fra = cell(&before, "ams", "fra").clone();
    assert_eq!(ams_fra["state"], "degraded", "{ams_fra}");
    assert_eq!(ams_fra["level"], "red", "{ams_fra}");

    // Add a site that is not in the public region list: a config edit,
    // then the next reconcile.
    let c = c
        .restart_fleet(&agents, Arc::new(cloud.clone()), |c| {
            c.fleet.metros.push(metro("lab1", "Lab site", "Europe"));
        })
        .await;
    c.reconcile().await;

    // Created, on the plan it offers, and the Agent installed on it.
    assert_eq!(creates_by_metro(&cloud), pairs(&[("lab1", "vc2-1c-1gb")]));
    let lab1 = cloud.instance_in("lab1");
    let lab1_v4 = lab1.ipv4.expect("the stub assigns an IPv4 address");
    assert_eq!(c.transport.installs(), ["lab1"]);
    assert!(c.transport.agent_calls().iter().any(|call| matches!(
        call,
        AgentCall::Install { address, binary, .. }
            if *address == format!("root@{lab1_v4}") && binary.to_str() == Some(AGENT_BINARY)
    )));

    // Every Agent got a peer list with every other Probe, IPv6 only where
    // both ends have it, and the Agent's own port.
    let ams_config = c.transport.last_push_to("ams").expect("pushed to ams");
    let fra_config = c.transport.last_push_to("fra").expect("pushed to fra");
    let lab1_config = c.transport.last_push_to("lab1").expect("pushed to lab1");
    let peer = |metro: &str, ipv4, ipv6| Peer {
        metro: metro.into(),
        ipv4,
        ipv6,
    };
    assert_eq!(ams_config.metro, "ams");
    assert_eq!(ams_config.tcp_port, 7070);
    assert_eq!(
        peers(&ams_config),
        [
            &peer("fra", fra.ipv4, fra.ipv6),
            &peer("lab1", lab1.ipv4, None)
        ]
    );
    assert_eq!(
        peers(&fra_config),
        [
            &peer("ams", ams.ipv4, ams.ipv6),
            &peer("lab1", lab1.ipv4, None)
        ]
    );
    assert_eq!(
        peers(&lab1_config),
        [&peer("ams", ams.ipv4, None), &peer("fra", fra.ipv4, None)]
    );

    // A new row and column; the existing Pair's history and Baseline are
    // as they were.
    c.collect().await;
    let after = c.matrix().await;
    assert_eq!(after["probes"], serde_json::json!(["ams", "fra", "lab1"]));
    assert_eq!(cell(&after, "ams", "fra"), &ams_fra);
    assert_eq!(cell(&after, "lab1", "ams")["state"], "stale");
    let v6 = c.get_json("/api/matrix?family=ipv6").await;
    assert_eq!(cell(&v6, "ams", "lab1")["state"], "not_applicable");
    assert_eq!(cell(&v6, "lab1", "fra")["state"], "not_applicable");

    // Nothing more on the next rounds.
    let pushes = c.transport.pushes().len();
    c.reconcile().await;
    c.reconcile().await;
    assert_eq!(cloud.creates().len(), 1);
    assert_eq!(c.transport.installs(), ["lab1"]);
    assert_eq!(c.transport.pushes().len(), pushes);
}

#[tokio::test]
async fn a_new_probe_gets_into_every_peer_list_once_its_agent_is_installed() {
    let cloud = StubCloud::new()
        .offer("ams", vec![plan("vc2-1c-1gb", 500, 1024)])
        .offer("fra", vec![plan("vc2-1c-1gb", 500, 1024)])
        .existing("ams", "vc2-1c-1gb");
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![
            metro("ams", "Amsterdam", "Europe"),
            metro("fra", "Frankfurt", "Europe"),
        ],
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud.clone()),
        |c| c.primary = true,
    )
    .await;
    // ams is already running an Agent (this Controller pulls it), so it is
    // not installed again. fra is new, and refuses SSH while it boots.
    c.refresh().await;
    c.collect().await;
    c.transport.fail_installs("fra", true);

    c.reconcile().await;

    assert_eq!(creates_by_metro(&cloud), pairs(&[("fra", "vc2-1c-1gb")]));
    assert_eq!(c.transport.installs(), ["fra"]);
    let ams_peers: Vec<String> = c
        .transport
        .last_push_to("ams")
        .expect("ams gets a peer list")
        .peers
        .into_iter()
        .map(|p| p.metro)
        .collect();
    assert_eq!(ams_peers, Vec::<String>::new(), "fra has no Agent yet");
    assert_eq!(c.transport.last_push_to("fra"), None);
    let list = c.probe_list().await;
    let failed = notes_of(&list, "install_failed");
    assert_eq!(failed.len(), 1, "{list}");
    assert_eq!(failed[0].0, "fra");

    // Next round fra has booted: installed, and every Agent's peer list
    // includes it.
    c.transport.fail_installs("fra", false);
    c.reconcile().await;

    assert_eq!(c.transport.installs(), ["fra", "fra"]);
    let fra = cloud.instance_in("fra");
    let ams_config = c.transport.last_push_to("ams").unwrap();
    assert!(
        ams_config
            .peers
            .iter()
            .any(|p| p.metro == "fra" && p.ipv4 == fra.ipv4),
        "{ams_config:?}"
    );
    let fra_peers: Vec<String> = c
        .transport
        .last_push_to("fra")
        .expect("fra gets a peer list")
        .peers
        .into_iter()
        .map(|p| p.metro)
        .collect();
    assert_eq!(fra_peers, ["ams"]);
    assert_eq!(cloud.creates().len(), 1);
}

#[tokio::test]
async fn a_probe_in_a_metro_removed_from_config_is_reported_never_deleted_until_the_delete_command()
{
    let cloud = StubCloud::new()
        .offer("ams", vec![plan("vc2-1c-1gb", 500, 1024)])
        .offer("fra", vec![plan("vc2-1c-1gb", 500, 1024)])
        .offer("sjc", vec![plan("vc2-1c-1gb", 500, 1024)])
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb")
        .existing("sjc", "vc2-1c-1gb");
    let sjc = cloud.instance_in("sjc");
    let agents = FakeAgents::default();
    // sjc was in the Metro list, and is taken out of it.
    let c = TestController::start_fleet(
        vec![
            metro("ams", "Amsterdam", "Europe"),
            metro("fra", "Frankfurt", "Europe"),
        ],
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud.clone()),
        |c| c.primary = true,
    )
    .await;

    c.reconcile().await;
    c.reconcile().await;

    assert_eq!(cloud.mutating_calls(), [], "{:?}", cloud.calls());
    assert_eq!(cloud.fleet().len(), 3);
    let list = c.probe_list().await;
    let extra = notes_of(&list, "extra");
    assert_eq!(extra.len(), 1, "{list}");
    assert_eq!(extra[0].0, "sjc");
    assert!(extra[0].1.contains(&sjc.id), "{list}");
    assert!(extra[0].1.contains("delete-probe"), "{list}");
    // It has left the Mesh: not a row, not anyone's peer.
    assert_eq!(probe_metros(&list), ["ams", "fra"]);
    assert_eq!(
        c.matrix().await["probes"],
        serde_json::json!(["ams", "fra"])
    );
    assert!(
        c.transport
            .pushes()
            .iter()
            .all(|(_, cfg)| cfg.peers.iter().all(|p| p.metro != "sjc"))
    );

    // The explicit command deletes it, and only it. A wanted Metro's Probe
    // is refused.
    let role = c.controller.primary_role().expect("the Primary");
    let refused = c.controller.delete_probe(&role, "ams").await;
    assert!(refused.is_err());
    assert_eq!(cloud.mutating_calls(), []);
    let deleted = c.controller.delete_probe(&role, "sjc").await.unwrap();
    assert_eq!(deleted, sjc.id);
    assert_eq!(cloud.deletes(), std::slice::from_ref(&sjc.id));
    let mut left: Vec<String> = cloud.fleet().into_iter().map(|i| i.region).collect();
    left.sort();
    assert_eq!(left, ["ams", "fra"]);
}

#[tokio::test]
async fn the_probe_list_shows_every_probe_with_its_addresses_last_pull_and_cursor_lag() {
    let w = recent_window_start();
    let t1 = w + 60 + 20;
    let clock = ManualClock::at(t1);
    let cloud = StubCloud::new()
        .offer("ams", vec![plan("vc2-1c-1gb", 500, 1024)])
        .offer("fra", vec![plan("vc2-1c-1gb", 500, 1024)])
        .offer("sjc", vec![plan("vc2-1c-1gb", 500, 1024)])
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-2gb")
        .existing("sjc", "vc2-1c-1gb");
    let (ams, fra) = (cloud.instance_in("ams"), cloud.instance_in("fra"));
    let agents = FakeAgents::default();
    agents.finish(window("ams", w - 120, vec![]));
    agents.finish(window("ams", w - 60, vec![]));
    agents.finish(window("ams", w, vec![]));
    agents.set_down("sjc", true);
    let c = TestController::start_fleet(
        vec![
            metro("ams", "Amsterdam", "Europe"),
            metro("fra", "Frankfurt", "Europe"),
            metro("sjc", "Silicon Valley", "North America"),
        ],
        clock.clone(),
        &agents,
        Arc::new(cloud.clone()),
        |_| {},
    )
    .await;
    c.reconcile().await;

    // t1: ams delivers three Windows; fra answers with none yet; sjc is
    // never reached.
    c.collect().await;
    // t2 = t1 + 100: ams is pulled again; fra fails.
    clock.advance(100);
    agents.set_down("fra", true);
    c.collect().await;
    let t2 = t1 + 100;

    let list = c.probe_list().await;
    assert_eq!(list["now"], t2);
    assert_eq!(probe_metros(&list), ["sjc", "ams", "fra"]);
    let row = probe_row(&list, "ams");
    assert_eq!(row["ipv4"], ams.ipv4.unwrap().to_string());
    assert_eq!(row["ipv6"], ams.ipv6.unwrap().to_string());
    assert_eq!(row["instance_id"], ams.id);
    assert_eq!(row["name"], "Amsterdam");
    assert_eq!(row["last_pull"], t2);
    // Its newest Window ended at w + 60.
    assert_eq!(row["cursor_lag_secs"], t2 - (w + 60));
    let row = probe_row(&list, "fra");
    assert_eq!(row["ipv4"], fra.ipv4.unwrap().to_string());
    assert_eq!(row["plan"], "vc2-1c-2gb");
    assert_eq!(row["last_pull"], t1);
    assert_eq!(row["cursor_lag_secs"], serde_json::Value::Null);
    let row = probe_row(&list, "sjc");
    assert_eq!(row["last_pull"], serde_json::Value::Null);
    assert_eq!(row["cursor_lag_secs"], serde_json::Value::Null);

    // The page shows the same, in the Vultr theme, with words, not colour alone.
    let (html, content_type) = c.get_text("/probes").await;
    assert!(content_type.starts_with("text/html"), "{content_type}");
    let doc = Html::parse_document(&html);
    let text_of = |metro: &str, col: &str| {
        let sel =
            Selector::parse(&format!(r#"tr[data-metro="{metro}"] [data-col="{col}"]"#)).unwrap();
        let el = doc
            .select(&sel)
            .next()
            .unwrap_or_else(|| panic!("no {col} for {metro}"));
        (
            el.value().attr("data-value").map(str::to_string),
            el.text().collect::<String>(),
        )
    };
    assert_eq!(
        text_of("ams", "last_pull").0.as_deref(),
        Some(t2.to_string().as_str())
    );
    assert_eq!(
        text_of("ams", "cursor_lag").0.as_deref(),
        Some((t2 - (w + 60)).to_string().as_str())
    );
    assert_eq!(text_of("ams", "ipv4").1, ams.ipv4.unwrap().to_string());
    assert_eq!(
        text_of("fra", "last_pull").0.as_deref(),
        Some(t1.to_string().as_str())
    );
    assert!(text_of("fra", "last_pull").1.contains("100 s ago"));
    assert!(text_of("sjc", "last_pull").1.contains("never"));
    assert!(text_of("fra", "cursor_lag").1.contains("no Window yet"));
    assert!(html.contains("VULTR"), "the page has the wordmark");
    assert!(html.contains("--brand"), "the page uses the theme");
    // The Matrix links to it.
    let (matrix, _) = c.get_text("/").await;
    assert!(matrix.contains(r#"href="/probes""#));
}

#[tokio::test]
async fn a_restarted_controller_keeps_the_last_known_fleet_while_the_cloud_is_down() {
    let cloud = StubCloud::new()
        .offer("ams", vec![plan("vc2-1c-1gb", 500, 1024)])
        .offer("fra", vec![plan("vc2-1c-1gb", 500, 1024)])
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb");
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![
            metro("ams", "Amsterdam", "Europe"),
            metro("fra", "Frankfurt", "Europe"),
        ],
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud.clone()),
        |_| {},
    )
    .await;
    c.reconcile().await;
    assert_eq!(
        c.matrix().await["probes"],
        serde_json::json!(["ams", "fra"])
    );

    cloud.set_reads_fail(Some("503 Service Unavailable"));
    let c = c
        .restart_fleet(&agents, Arc::new(cloud.clone()), |_| {})
        .await;
    c.reconcile().await;
    c.collect().await;

    assert_eq!(
        c.matrix().await["probes"],
        serde_json::json!(["ams", "fra"])
    );
    assert_eq!(c.transport.pulls_of("ams").len(), 1);
    let list = c.probe_list().await;
    let errors = notes_of(&list, "cloud_error");
    assert_eq!(errors.len(), 1, "{list}");
    assert!(errors[0].1.contains("503"), "{list}");
}

#[tokio::test]
async fn fleet_probes_are_grouped_by_the_continent_in_their_metro_list() {
    let cloud = StubCloud::new()
        .offer("ams", vec![plan("vc2-1c-1gb", 500, 1024)])
        .offer("ewr", vec![plan("vc2-1c-1gb", 500, 1024)])
        .offer("fra", vec![plan("vc2-1c-1gb", 500, 1024)])
        .offer("lab1", vec![plan("vc2-1c-1gb", 500, 1024)]);
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![
            metro("ams", "Amsterdam", "Europe"),
            metro("ewr", "New Jersey", "North America"),
            metro("lab1", "Lab site", " North America "),
            metro("fra", "Frankfurt", "Europe"),
        ],
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud.clone()),
        |c| c.primary = true,
    )
    .await;

    c.reconcile().await;

    let m = c.matrix().await;
    assert_eq!(
        m["probes"],
        serde_json::json!(["ewr", "lab1", "ams", "fra"])
    );
    assert_eq!(
        m["groups"],
        serde_json::json!([
            {"continent": "North America", "probes": ["ewr", "lab1"]},
            {"continent": "Europe", "probes": ["ams", "fra"]},
        ])
    );
    let list = c.probe_list().await;
    assert_eq!(probe_metros(&list), ["ewr", "lab1", "ams", "fra"]);
    // Grouping trims surrounding whitespace; the Probe list and Map agree.
    assert_eq!(probe_row(&list, "lab1")["continent"], "North America");
    let map = c.get_json("/api/map").await;
    let lab1 = map["metros"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["metro"] == "lab1")
        .unwrap();
    assert_eq!(lab1["continent"], "North America");
}

/// `m` at a position (the seed command also writes the Map's coordinates).
fn at(
    m: pingmesh_controller::config::MetroConfig,
    latitude: f64,
    longitude: f64,
) -> pingmesh_controller::config::MetroConfig {
    pingmesh_controller::config::MetroConfig {
        latitude: Some(latitude),
        longitude: Some(longitude),
        ..m
    }
}

#[tokio::test]
async fn the_seed_command_writes_every_public_region_into_the_metro_list_and_nothing_else() {
    let cloud = StubCloud::new()
        .region("ams", "Amsterdam", "Europe")
        .region("ewr", "New Jersey", "North America")
        .region("sgp", "Singapore", "Asia")
        // Not public regions: a site with plans, and a VM somewhere else.
        .offer("lab1", vec![plan("vc2-1c-1gb", 500, 1024)])
        .existing("xyz9", "vc2-1c-1gb");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("controller.toml");
    let original = format!(
        "# Controller in ewr\nprimary = true\n\n[http]\nbind = \"127.0.0.1:8080\"\n\n\
         [clickhouse]\nurl = \"http://127.0.0.1:8123\"\ndatabase = \"pingmesh\"\n\n\
         [fleet]\ninventory = \"vultr\"\nos_id = {OS_ID} # the image\ncontroller_ssh_keys = [\"{}\"]\n",
        CONTROLLER_KEYS[0]
    );
    std::fs::write(&path, &original).unwrap();

    let n = pingmesh_controller::fleet::seed_metros_file(&cloud, &path)
        .await
        .unwrap();

    assert_eq!(n, 3);
    let config = pingmesh_controller::config::ControllerConfig::load(&path).unwrap();
    assert_eq!(
        config.fleet.metros,
        [
            at(metro("ams", "Amsterdam", "Europe"), 52.3676, 4.9041),
            at(
                metro("ewr", "New Jersey", "North America"),
                40.7357,
                -74.1724
            ),
            at(metro("sgp", "Singapore", "Asia"), 1.3521, 103.8198),
        ]
    );
    // The rest of the file is as it was, comments included.
    let seeded = std::fs::read_to_string(&path).unwrap();
    assert!(seeded.starts_with(&original), "{seeded}");
    assert!(config.primary);
    assert_eq!(cloud.calls(), [CloudCall::Regions]);

    // Seeding again would overwrite the list (and any site added by hand):
    // refused, file untouched.
    let again = pingmesh_controller::fleet::seed_metros_file(&cloud, &path).await;
    assert!(again.is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), seeded);
}

const CONFIG_PULL_CERT_DIR: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/config-pull");

fn fleet_config_pull(
    dir: &std::path::Path,
    signer: &pingmesh_export::config_pull::ConfigSigner,
    seed_file: std::path::PathBuf,
    distribution: pingmesh_controller::config::ConfigDistribution,
) -> pingmesh_controller::config::ConfigPullConfig {
    pingmesh_controller::config::ConfigPullConfig {
        bind: Some("127.0.0.1:0".parse().unwrap()),
        storage_dir: Some(dir.join("store")),
        tls_cert: Some(std::path::Path::new(CONFIG_PULL_CERT_DIR).join("localhost.pem")),
        tls_key: Some(std::path::Path::new(CONFIG_PULL_CERT_DIR).join("localhost-key.pem")),
        tokens_dir: Some(dir.join("tokens")),
        trusted_keys: std::collections::BTreeMap::from([(
            "ewr-test".into(),
            signer.public_key_hex(),
        )]),
        signing_key_file: Some(seed_file),
        signing_key_id: Some("ewr-test".into()),
        author: Some("ewr".into()),
        distribution,
    }
}

fn fleet_with_two_existing_probes() -> StubCloud {
    StubCloud::new()
        .offer("ams", vec![plan("vc2-1c-1gb", 500, 1024)])
        .offer("fra", vec![plan("vc2-1c-1gb", 500, 1024)])
        .existing("ams", "vc2-1c-1gb")
        .existing("fra", "vc2-1c-1gb")
}

fn stored_generation(store: &std::path::Path, metro: &str) -> u64 {
    let bytes = std::fs::read(store.join(metro).join("current.json")).unwrap();
    pingmesh_export::config_pull::ConfigEnvelope::decode(&bytes)
        .unwrap()
        .generation
}

#[tokio::test]
async fn distribution_ssh_keeps_pushing_over_ssh_and_publishes_no_generation() {
    let dir = tempfile::tempdir().unwrap();
    let signer =
        pingmesh_export::config_pull::ConfigSigner::from_seed("ewr-test", &[11u8; 32]).unwrap();
    let seed = dir.path().join("seed");
    std::fs::write(&seed, signer.seed_hex()).unwrap();
    let pull = fleet_config_pull(
        dir.path(),
        &signer,
        seed,
        pingmesh_controller::config::ConfigDistribution::Ssh,
    );
    let cloud = fleet_with_two_existing_probes();
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![
            metro("ams", "Amsterdam", "Europe"),
            metro("fra", "Frankfurt", "Europe"),
        ],
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud),
        |c| {
            c.primary = true;
            c.config_pull = pull;
        },
    )
    .await;

    c.reconcile().await;
    assert_eq!(c.transport.pushes().len(), 2, "ssh mode pushes every Probe");
    assert!(!dir.path().join("store/ams/current.json").exists());
    assert!(!dir.path().join("store/fra/current.json").exists());
}

#[tokio::test]
async fn distribution_dual_keeps_ssh_when_publish_fails_then_heals_and_keeps_ssh_after_success() {
    let dir = tempfile::tempdir().unwrap();
    let signer =
        pingmesh_export::config_pull::ConfigSigner::from_seed("ewr-test", &[12u8; 32]).unwrap();
    // The signing seed is missing initially, so publishing fails while the
    // canonical store is unavailable.
    let seed = dir.path().join("seed");
    let pull = fleet_config_pull(
        dir.path(),
        &signer,
        seed.clone(),
        pingmesh_controller::config::ConfigDistribution::Dual,
    );
    let cloud = fleet_with_two_existing_probes();
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![
            metro("ams", "Amsterdam", "Europe"),
            metro("fra", "Frankfurt", "Europe"),
        ],
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud),
        |c| {
            c.primary = true;
            c.config_pull = pull;
        },
    )
    .await;

    c.reconcile().await;
    // Dual mode notes the publish failure but still runs SSH apply-config.
    let pushes_after_failure = c.transport.pushes().len();
    assert_eq!(
        pushes_after_failure, 2,
        "dual must keep the SSH rollback push"
    );
    let list = c.probe_list().await;
    let failed = notes_of(&list, "push_failed");
    assert!(
        failed
            .iter()
            .any(|(m, msg)| m == "ams" && msg.contains("publishing the signed config generation")),
        "{list}"
    );
    assert!(!dir.path().join("store/ams/current.json").exists());

    // Once the seed exists the next reconcile retries publishing (because
    // the failed round did not cache the push), publishes generation 1 and
    // still pushes over SSH.
    std::fs::write(&seed, signer.seed_hex()).unwrap();
    c.reconcile().await;
    assert_eq!(stored_generation(&dir.path().join("store"), "ams"), 1);
    assert_eq!(stored_generation(&dir.path().join("store"), "fra"), 1);
    assert!(
        c.transport.pushes().len() > pushes_after_failure,
        "SSH push must continue in dual mode after a successful publish"
    );

    // A further unchanged reconcile is idempotent: no new generation, no new
    // SSH push.
    let pushes = c.transport.pushes().len();
    c.reconcile().await;
    assert_eq!(stored_generation(&dir.path().join("store"), "ams"), 1);
    assert_eq!(c.transport.pushes().len(), pushes);
}

#[tokio::test]
async fn distribution_pull_publishes_without_calling_ssh_apply_config() {
    let dir = tempfile::tempdir().unwrap();
    let signer =
        pingmesh_export::config_pull::ConfigSigner::from_seed("ewr-test", &[13u8; 32]).unwrap();
    let seed = dir.path().join("seed");
    std::fs::write(&seed, signer.seed_hex()).unwrap();
    let pull = fleet_config_pull(
        dir.path(),
        &signer,
        seed,
        pingmesh_controller::config::ConfigDistribution::Pull,
    );
    let cloud = fleet_with_two_existing_probes();
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![
            metro("ams", "Amsterdam", "Europe"),
            metro("fra", "Frankfurt", "Europe"),
        ],
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud),
        |c| {
            c.primary = true;
            c.config_pull = pull;
        },
    )
    .await;

    c.reconcile().await;
    assert_eq!(
        stored_generation(&dir.path().join("store"), "ams"),
        1,
        "pull mode publishes a signed generation"
    );
    assert_eq!(stored_generation(&dir.path().join("store"), "fra"), 1);
    assert!(
        c.transport.pushes().is_empty(),
        "pull mode retires routine SSH apply-config"
    );

    c.reconcile().await;
    assert_eq!(stored_generation(&dir.path().join("store"), "ams"), 1);
    assert!(c.transport.pushes().is_empty());
}

#[tokio::test]
async fn early_enabled_canary_resolves_only_selected_metros_in_pushed_configs() {
    use pingmesh_controller::config::EarlyEnabled;

    let cases: Vec<(EarlyEnabled, Option<bool>, Option<bool>)> = vec![
        (EarlyEnabled::Off, None, None),
        (
            EarlyEnabled::Metros(vec!["fra".into()]),
            None,
            Some(true),
        ),
        (EarlyEnabled::All, Some(true), Some(true)),
    ];
    for (early_enabled, want_ams, want_fra) in cases {
        let cloud = fleet_with_two_existing_probes();
        let agents = FakeAgents::default();
        let c = TestController::start_fleet(
            vec![
                metro("ams", "Amsterdam", "Europe"),
                metro("fra", "Frankfurt", "Europe"),
            ],
            ManualClock::at(t0()),
            &agents,
            Arc::new(cloud),
            move |c| {
                c.primary = true;
                c.traces.early_enabled = early_enabled;
            },
        )
        .await;
        c.reconcile().await;
        assert_eq!(
            c.transport.last_push_to("ams").unwrap().early_traces,
            want_ams,
            "ams canary"
        );
        assert_eq!(
            c.transport.last_push_to("fra").unwrap().early_traces,
            want_fra,
            "fra canary"
        );
    }
}

#[tokio::test]
async fn early_enabled_canary_resolves_selected_metros_in_signed_config_pull_generation() {
    let dir = tempfile::tempdir().unwrap();
    let signer =
        pingmesh_export::config_pull::ConfigSigner::from_seed("ewr-test", &[14u8; 32]).unwrap();
    let seed = dir.path().join("seed");
    std::fs::write(&seed, signer.seed_hex()).unwrap();
    let pull = fleet_config_pull(
        dir.path(),
        &signer,
        seed,
        pingmesh_controller::config::ConfigDistribution::Pull,
    );
    let cloud = fleet_with_two_existing_probes();
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![
            metro("ams", "Amsterdam", "Europe"),
            metro("fra", "Frankfurt", "Europe"),
        ],
        ManualClock::at(t0()),
        &agents,
        Arc::new(cloud),
        move |c| {
            c.primary = true;
            c.config_pull = pull;
            c.traces.early_enabled = pingmesh_controller::config::EarlyEnabled::Metros(vec![
                "fra".into(),
            ]);
        },
    )
    .await;
    c.reconcile().await;
    let payload = |metro: &str| -> AgentConfig {
        let bytes = std::fs::read(dir.path().join("store").join(metro).join("current.json"))
            .unwrap();
        let env = pingmesh_export::config_pull::ConfigEnvelope::decode(&bytes).unwrap();
        serde_json::from_str(&env.payload).unwrap()
    };
    assert_eq!(payload("ams").early_traces, None);
    assert_eq!(payload("fra").early_traces, Some(true));
    assert!(c.transport.pushes().is_empty());
}

fn deserialize_pushed_config(config: &AgentConfig) -> (String, AgentConfig) {
    let json = serde_json::to_string(config).unwrap();
    let decoded: AgentConfig = serde_json::from_str(&json).unwrap();
    (json, decoded)
}

#[tokio::test]
async fn early_enabled_canary_list_or_all_to_off_clears_ssh_pushed_agent_config() {
    use pingmesh_controller::config::EarlyEnabled;

    let cases: Vec<(EarlyEnabled, Option<bool>, Option<bool>)> = vec![
        (
            EarlyEnabled::Metros(vec!["fra".into()]),
            None,
            Some(true),
        ),
        (EarlyEnabled::All, Some(true), Some(true)),
    ];
    for (enabled, before_ams, before_fra) in cases {
        let cloud = Arc::new(fleet_with_two_existing_probes());
        let agents = FakeAgents::default();
        let c = TestController::start_fleet(
            vec![
                metro("ams", "Amsterdam", "Europe"),
                metro("fra", "Frankfurt", "Europe"),
            ],
            ManualClock::at(t0()),
            &agents,
            cloud.clone(),
            move |c| {
                c.primary = true;
                c.traces.early_enabled = enabled;
            },
        )
        .await;
        c.reconcile().await;
        let (_, ams_before) = deserialize_pushed_config(&c.transport.last_push_to("ams").unwrap());
        let (_, fra_before) = deserialize_pushed_config(&c.transport.last_push_to("fra").unwrap());
        assert_eq!(ams_before.early_traces, before_ams, "ams before off");
        assert_eq!(fra_before.early_traces, before_fra, "fra before off");

        let c = c
            .restart_fleet(&agents, cloud, |c| {
                c.traces.early_enabled = EarlyEnabled::Off;
            })
            .await;
        c.reconcile().await;
        for metro in ["ams", "fra"] {
            let pushed = c
                .transport
                .last_push_to(metro)
                .unwrap_or_else(|| panic!("no push to {metro} after disabling the canary"));
            let (json, decoded) = deserialize_pushed_config(&pushed);
            assert_eq!(
                decoded.early_traces, None,
                "{metro} deserialized early_traces must be None after list/all -> off: {json}"
            );
            assert!(
                !json.contains("\"early_traces\""),
                "{metro} must omit early_traces when off: {json}"
            );
        }
    }
}

#[tokio::test]
async fn early_enabled_canary_list_or_all_to_off_clears_signed_config_pull_generation() {
    use pingmesh_controller::config::EarlyEnabled;

    let cases: Vec<(EarlyEnabled, Option<bool>, Option<bool>)> = vec![
        (
            EarlyEnabled::Metros(vec!["fra".into()]),
            None,
            Some(true),
        ),
        (EarlyEnabled::All, Some(true), Some(true)),
    ];
    for (enabled, before_ams, before_fra) in cases {
        let dir = tempfile::tempdir().unwrap();
        let signer =
            pingmesh_export::config_pull::ConfigSigner::from_seed("ewr-test", &[15u8; 32]).unwrap();
        let seed = dir.path().join("seed");
        std::fs::write(&seed, signer.seed_hex()).unwrap();
        let pull = fleet_config_pull(
            dir.path(),
            &signer,
            seed,
            pingmesh_controller::config::ConfigDistribution::Pull,
        );
        let cloud = Arc::new(fleet_with_two_existing_probes());
        let agents = FakeAgents::default();
        let c = TestController::start_fleet(
            vec![
                metro("ams", "Amsterdam", "Europe"),
                metro("fra", "Frankfurt", "Europe"),
            ],
            ManualClock::at(t0()),
            &agents,
            cloud.clone(),
            move |c| {
                c.primary = true;
                c.config_pull = pull;
                c.traces.early_enabled = enabled;
            },
        )
        .await;
        c.reconcile().await;
        let payload = |metro: &str| -> (String, AgentConfig) {
            let bytes =
                std::fs::read(dir.path().join("store").join(metro).join("current.json")).unwrap();
            let env = pingmesh_export::config_pull::ConfigEnvelope::decode(&bytes).unwrap();
            let decoded: AgentConfig = serde_json::from_str(&env.payload).unwrap();
            (env.payload, decoded)
        };
        let (_, ams_before) = payload("ams");
        let (_, fra_before) = payload("fra");
        assert_eq!(ams_before.early_traces, before_ams, "ams before off");
        assert_eq!(fra_before.early_traces, before_fra, "fra before off");
        assert_eq!(stored_generation(&dir.path().join("store"), "ams"), 1);
        assert_eq!(stored_generation(&dir.path().join("store"), "fra"), 1);

        let c = c
            .restart_fleet(&agents, cloud, |c| {
                c.traces.early_enabled = EarlyEnabled::Off;
            })
            .await;
        c.reconcile().await;
        for (metro, was_enabled) in [("ams", before_ams), ("fra", before_fra)] {
            let (text, decoded) = payload(metro);
            assert_eq!(
                decoded.early_traces, None,
                "{metro} deserialized early_traces must be None after list/all -> off: {text}"
            );
            assert!(
                !text.contains("\"early_traces\""),
                "{metro} must omit early_traces when off: {text}"
            );
            assert_eq!(
                stored_generation(&dir.path().join("store"), metro),
                if was_enabled == Some(true) { 2 } else { 1 },
                "{metro} generation after off"
            );
        }
    }
}
