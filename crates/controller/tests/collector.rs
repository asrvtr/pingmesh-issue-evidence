//! Seam 2: how the Controller pulls Agents, seen through the requests the
//! fake transport records and the Matrix JSON.

mod support;

use support::*;

#[tokio::test]
async fn a_retried_export_does_not_double_count_and_the_cursor_advances() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let ams_w = window(
        "ams",
        w,
        vec![answered(
            "fra",
            &[times(3, 10.0), times(5, 20.0), times(2, 80.0)].concat(),
        )],
    );
    mesh.transport
        .serve("ams", export_stream(std::slice::from_ref(&ams_w), "a1"));
    // The Agent re-delivers Window w (as after a retry), then the cursor moves on.
    mesh.transport.serve("ams", export_stream(&[ams_w], "a2"));

    mesh.collect().await;
    let first = mesh.matrix().await;
    mesh.collect().await;
    let second = mesh.matrix().await;

    assert_eq!(
        mesh.transport.pulls_of("ams"),
        vec![None, Some("a1".to_string())]
    );
    let c = cell(&second, "ams", "fra");
    assert_eq!(c["sent"], 10, "re-delivered Pings counted once");
    assert_eq!(c["answered"], 10);
    assert_close(&c["p50_ms"], 20.0, 5.0);
    assert_eq!(first, second);
}

#[tokio::test]
async fn the_cursor_survives_a_controller_restart() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams"], ManualClock::at(shown_from(w))).await;
    mesh.transport
        .serve("ams", export_stream(&[window("ams", w, vec![])], "a1"));
    mesh.collect().await;

    let mesh = mesh.restart().await;
    mesh.collect().await;

    assert_eq!(mesh.transport.pulls_of("ams"), vec![Some("a1".to_string())]);
}

#[tokio::test]
async fn a_failing_probe_does_not_stop_the_others_and_keeps_its_cursor() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    mesh.transport.serve("ams", export_stream(&[], "a1"));
    mesh.collect().await;

    mesh.transport.fail(
        "ams",
        "ssh: connect to host ams.test port 22: Connection refused",
    );
    mesh.transport.serve(
        "fra",
        export_stream(&[window("fra", w, vec![answered("ams", &[6.0])])], "f1"),
    );
    mesh.collect().await;
    // A truncated export (no cursor line) is a failure too.
    let truncated = export_stream(&[window("ams", w, vec![unanswered("fra", 60)])], "a9");
    let truncated = truncated.lines().next().unwrap().to_string();
    mesh.transport.serve("ams", truncated);
    mesh.collect().await;
    mesh.transport.serve("ams", export_stream(&[], "a2"));
    mesh.collect().await;

    let m = mesh.matrix().await;
    assert_eq!(cell(&m, "fra", "ams")["state"], "healthy");
    assert_close(&cell(&m, "fra", "ams")["p50_ms"], 6.0, 5.0);
    // Nothing from the truncated export was stored, so ams has no Window...
    assert_eq!(cell(&m, "ams", "fra")["state"], "stale");
    // ...and ams is asked again from its last good cursor each time.
    assert_eq!(
        mesh.transport.pulls_of("ams"),
        vec![
            None,
            Some("a1".to_string()),
            Some("a1".to_string()),
            Some("a1".to_string())
        ]
    );
}

/// Sparse histograms the Controller must refuse: each is stored as nothing
/// and leaves the cursor where it was, like any other broken export.
#[tokio::test]
async fn an_export_with_a_malformed_histogram_is_rejected_whole() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let with = |histogram: Vec<(u32, u32)>, answered_n: u32| {
        let mut pair = answered("fra", &[20.0]);
        pair.sent = answered_n;
        pair.answered = answered_n;
        pair.histogram = histogram;
        export_stream(&[window("ams", w, vec![pair])], "bad")
    };
    let bad = [
        ("index past the last bucket", with(vec![(468, 1)], 1)),
        ("unsorted", with(vec![(300, 1), (100, 1)], 2)),
        ("duplicate index", with(vec![(100, 1), (100, 1)], 2)),
        ("sum below answered", with(vec![(100, 1)], 2)),
        ("sum above answered", with(vec![(100, 3)], 2)),
    ];
    for (why, stream) in bad {
        mesh.transport.serve("ams", stream);
        mesh.collect().await;
        let m = mesh.matrix().await;
        assert_eq!(cell(&m, "ams", "fra")["state"], "stale", "{why}");
    }
    // The last bucket (467) itself is fine.
    mesh.transport.serve("ams", with(vec![(467, 2)], 2));
    mesh.collect().await;
    let m = mesh.matrix().await;
    assert_eq!(cell(&m, "ams", "fra")["answered"], 2);
    // Every pull, bad or good, asked from the start: no bad cursor was kept.
    assert!(mesh.transport.pulls_of("ams").iter().all(Option::is_none));
}
