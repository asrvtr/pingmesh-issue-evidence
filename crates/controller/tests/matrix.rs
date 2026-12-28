//! Seam 2: the Controller with a scripted Agent transport, a manual Clock and
//! a real ClickHouse, observed only through the Matrix JSON over HTTP.

mod support;

use support::*;

/// ams → fra: 10 Pings, RTTs 3 × 10 ms, 5 × 20 ms, 2 × 80 ms. Sorted, the
/// 5th of 10 (the lower median) is 20 ms. The mean would be 27 ms.
fn ams_to_fra() -> Vec<f64> {
    [times(3, 10.0), times(5, 20.0), times(2, 80.0)].concat()
}

/// fra → ams: 5 Pings, 5, 5, 6, 7, 30 ms. The median (3rd of 5) is 6 ms.
fn fra_to_ams() -> Vec<f64> {
    vec![30.0, 5.0, 7.0, 5.0, 6.0]
}

#[tokio::test]
async fn answered_pairs_show_p50_and_healthy() {
    let w = recent_window_start();
    // 5 s after Window w ends: w is the latest complete Window.
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    mesh.transport.serve(
        "ams",
        export_stream(
            &[window("ams", w, vec![answered("fra", &ams_to_fra())])],
            "a1",
        ),
    );
    mesh.transport.serve(
        "fra",
        export_stream(
            &[window("fra", w, vec![answered("ams", &fra_to_ams())])],
            "f1",
        ),
    );

    mesh.collect().await;
    let m = mesh.matrix().await;

    assert_eq!(m["family"], "ipv4");
    assert_eq!(m["protocol"], "tcp");
    assert_eq!(m["window_start"], w);
    assert_eq!(m["probes"], serde_json::json!(["ams", "fra"]));

    let c = cell(&m, "ams", "fra");
    assert_eq!(c["state"], "healthy");
    assert_eq!(c["sent"], 10);
    assert_eq!(c["answered"], 10);
    // Buckets are 2% wide, so any point in the right bucket is within 1%.
    assert_close(&c["p50_ms"], 20.0, 1.0);
    // Worked by hand: 20 ms falls in [100 µs * 1.02^267, 100 µs * 1.02^268) =
    // [19780.9, 20176.5) µs, whose geometric midpoint is 19780.9 * sqrt(1.02)
    // = 19977.7 µs, reported to the µs.
    assert_eq!(c["p50_ms"], 19.978);

    let c = cell(&m, "fra", "ams");
    assert_eq!(c["state"], "healthy");
    assert_eq!(c["sent"], 5);
    assert_eq!(c["answered"], 5);
    assert_close(&c["p50_ms"], 6.0, 5.0);
}

#[tokio::test]
async fn a_pair_with_every_ping_unanswered_is_unreachable() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    mesh.transport.serve(
        "ams",
        export_stream(&[window("ams", w, vec![unanswered("fra", 60)])], "a1"),
    );
    mesh.transport.serve(
        "fra",
        export_stream(
            &[window("fra", w, vec![answered("ams", &fra_to_ams())])],
            "f1",
        ),
    );

    mesh.collect().await;
    let m = mesh.matrix().await;

    let c = cell(&m, "ams", "fra");
    assert_eq!(c["state"], "unreachable");
    assert_eq!(c["sent"], 60);
    assert_eq!(c["answered"], 0);
    assert!(c["p50_ms"].is_null(), "no p50 without answers: {c}");
    // The reverse Pair is measured independently.
    assert_eq!(cell(&m, "fra", "ams")["state"], "healthy");
}

/// The current Window is the latest one that ended at least the arrival
/// grace ago: `collector.interval_secs` (15 by default) +
/// `ssh.command_timeout_secs` (10) + 5 s = 30 s.
#[tokio::test]
async fn a_window_becomes_current_once_the_arrival_grace_after_its_end_has_passed() {
    let w = recent_window_start();
    let clock = ManualClock::at(w + 30);
    let mesh = TestController::start(&["ams", "fra"], clock.clone()).await;
    mesh.transport.serve(
        "ams",
        export_stream(
            &[
                window("ams", w - 60, vec![unanswered("fra", 60)]),
                window("ams", w, vec![answered("fra", &[20.0])]),
            ],
            "a1",
        ),
    );
    mesh.collect().await;

    // Half-way through Window w, w - 60 ended 30 s ago: it is current.
    let m = mesh.matrix().await;
    assert_eq!(m["window_start"], w - 60);
    assert_eq!(cell(&m, "ams", "fra")["state"], "unreachable");

    // w ended 29 s ago: still within the grace, so w - 60 is still shown.
    clock.set(w + 60 + 29);
    let m = mesh.matrix().await;
    assert_eq!(m["window_start"], w - 60);

    // 30 s after w ended, it is the current Window.
    clock.set(w + 60 + 30);
    let m = mesh.matrix().await;
    assert_eq!(m["window_start"], w);
    assert_eq!(cell(&m, "ams", "fra")["state"], "healthy");

    // A minute later nothing newer has arrived from ams: Stale, not Healthy.
    clock.advance(60);
    let m = mesh.matrix().await;
    assert_eq!(m["window_start"], w + 60);
    assert_eq!(cell(&m, "ams", "fra")["state"], "stale");
    assert!(cell(&m, "ams", "fra")["p50_ms"].is_null());
}

#[tokio::test]
async fn every_configured_probe_is_a_row_and_a_column_in_display_order() {
    let w = recent_window_start();
    let mesh = TestController::start(&["sjc", "ams", "fra"], ManualClock::at(shown_from(w))).await;
    mesh.transport.serve(
        "fra",
        export_stream(&[window("fra", w, vec![answered("sjc", &[150.0])])], "f1"),
    );
    mesh.collect().await;

    let m = mesh.matrix().await;
    assert_eq!(m["probes"], serde_json::json!(["ams", "fra", "sjc"]));
    let sources: Vec<_> = m["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["source"].clone())
        .collect();
    assert_eq!(sources, ["ams", "fra", "sjc"]);
    for row in m["rows"].as_array().unwrap() {
        let dsts: Vec<_> = row["cells"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["destination"].clone())
            .collect();
        assert_eq!(dsts, ["ams", "fra", "sjc"]);
    }
    // Probes that exported nothing still have their row, Stale; a Probe's
    // own diagonal cell is not a Pair.
    assert_eq!(cell(&m, "sjc", "fra")["state"], "stale");
    assert_eq!(cell(&m, "ams", "ams")["state"], "no_data");
    assert_eq!(cell(&m, "fra", "sjc")["state"], "healthy");
}

#[tokio::test]
async fn the_mesh_and_protocol_are_chosen_by_query() {
    use pingmesh_export::{Family, Protocol};
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let v4_tcp = answered("fra", &[20.0]);
    let v6_tcp = answered("fra", &[40.0]).with(Family::Ipv6, Protocol::Tcp);
    let v4_icmp = unanswered("fra", 60).with(Family::Ipv4, Protocol::Icmp);
    mesh.transport.serve(
        "ams",
        export_stream(&[window("ams", w, vec![v4_tcp, v6_tcp, v4_icmp])], "a1"),
    );
    mesh.collect().await;

    let m = mesh.get_json("/api/matrix?family=ipv6").await;
    assert_eq!(
        (m["family"].as_str(), m["protocol"].as_str()),
        (Some("ipv6"), Some("tcp"))
    );
    assert_close(&cell(&m, "ams", "fra")["p50_ms"], 40.0, 5.0);

    let m = mesh.get_json("/api/matrix?family=ipv4&protocol=icmp").await;
    assert_eq!(cell(&m, "ams", "fra")["state"], "unreachable");

    let m = mesh.get_json("/api/matrix?protocol=payload").await;
    assert_eq!(cell(&m, "ams", "fra")["state"], "no_data");

    let m = mesh.matrix().await;
    assert_close(&cell(&m, "ams", "fra")["p50_ms"], 20.0, 5.0);
}

#[tokio::test]
async fn the_tcp_and_icmp_views_are_each_coloured_by_their_own_pings() {
    use pingmesh_export::{Family, PairWindow, Protocol};
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra", "lhr"], ManualClock::at(shown_from(w))).await;
    let icmp = |p: PairWindow| p.with(Family::Ipv4, Protocol::Icmp);
    // ams → fra loses only ICMP; ams → lhr loses only TCP.
    let pairs = vec![
        answered("fra", &[20.0]),
        icmp(unanswered("fra", 60)),
        unanswered("lhr", 60),
        icmp(answered("lhr", &[9.0])),
    ];
    mesh.transport
        .serve("ams", export_stream(&[window("ams", w, pairs)], "a1"));
    mesh.collect().await;

    let tcp = mesh.matrix().await;
    assert_eq!(tcp["protocol"], "tcp", "TCP is the default view");
    assert_eq!(cell(&tcp, "ams", "fra")["state"], "healthy");
    assert_close(&cell(&tcp, "ams", "fra")["p50_ms"], 20.0, 5.0);
    assert_eq!(cell(&tcp, "ams", "lhr")["state"], "unreachable");

    let icmp = mesh.get_json("/api/matrix?protocol=icmp").await;
    assert_eq!(cell(&icmp, "ams", "fra")["state"], "unreachable");
    assert_eq!(cell(&icmp, "ams", "lhr")["state"], "healthy");
    assert_close(&cell(&icmp, "ams", "lhr")["p50_ms"], 9.0, 5.0);
}

/// The grace is the collector interval plus the SSH command timeout plus
/// 5 s, so a pull that takes nearly the whole timeout and still succeeds is
/// never shown Stale.
#[tokio::test]
async fn the_arrival_grace_follows_the_collector_interval_and_the_ssh_timeout() {
    let w = recent_window_start();
    let clock = ManualClock::at(w);
    let mesh = TestController::start(&["ams", "fra"], clock.clone()).await;
    let mesh = mesh
        .restart_with_toml("[collector]\ninterval_secs = 20\n\n[ssh]\ncommand_timeout_secs = 12\n")
        .await;

    // 20 + 12 + 5 = 37 s after Window w ends.
    clock.set(w + 60 + 36);
    assert_eq!(mesh.matrix().await["window_start"], w - 60);
    clock.set(w + 60 + 37);
    assert_eq!(mesh.matrix().await["window_start"], w);
}
