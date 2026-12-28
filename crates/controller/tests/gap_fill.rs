//! Seam 2: after an outage the Controller pulls the Windows it missed, with
//! its own cursor per Agent. The Agents are modelled by [`FakeAgents`] (they
//! keep their Windows and honour the cursor); history is read back by moving
//! the manual Clock to each Window and asking for the Matrix.

mod support;

use support::*;

/// Window `k` after `w0` (each one minute long).
fn at(w0: i64, k: i64) -> i64 {
    w0 + 60 * k
}

/// Window `k` of `metro` towards `dst`: `10 + k` Pings, all answered at 20 ms,
/// so every Window of every Pair has a different, known count.
fn finish_window(agents: &FakeAgents, w0: i64, k: i64, metro: &str, dst: &str) {
    agents.finish(window(
        metro,
        at(w0, k),
        vec![answered(dst, &times(10 + k as usize, 20.0))],
    ));
}

/// Asserts the Matrix of Window `k` shows `10 + k` answered Pings for
/// `src` -> `dst`: it was stored, and only once.
async fn assert_stored_once(mesh: &TestController, w0: i64, k: i64, src: &str, dst: &str) {
    mesh.clock.set(shown_from(at(w0, k)));
    let m = mesh.matrix().await;
    assert_eq!(m["window_start"], at(w0, k));
    let c = cell(&m, src, dst);
    assert_eq!(c["state"], "healthy", "Window {k}: {c}");
    assert_eq!(c["sent"], 10 + k, "Window {k}: {c}");
    assert_eq!(c["answered"], 10 + k, "Window {k}: {c}");
}

#[tokio::test]
async fn windows_missed_during_an_outage_are_stored_once_when_the_transport_recovers() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let mesh =
        TestController::start_over(&["ams", "fra"], ManualClock::at(shown_from(w0)), &agents).await;

    // Window 0 is pulled normally.
    for (src, dst) in [("ams", "fra"), ("fra", "ams")] {
        finish_window(&agents, w0, 0, src, dst);
    }
    mesh.collect().await;

    // ams cannot be pulled while Windows 1-3 finish. fra is fine.
    agents.set_down("ams", true);
    for k in 1..=3 {
        for (src, dst) in [("ams", "fra"), ("fra", "ams")] {
            finish_window(&agents, w0, k, src, dst);
        }
        mesh.clock.set(shown_from(at(w0, k)));
        mesh.collect().await;
    }
    let m = mesh.matrix().await;
    assert_eq!(m["window_start"], at(w0, 3));
    assert_eq!(cell(&m, "ams", "fra")["state"], "stale");
    assert_eq!(cell(&m, "fra", "ams")["state"], "healthy");

    // The transport recovers: one pull brings back everything missed.
    agents.set_down("ams", false);
    mesh.collect().await;
    for k in 0..=3 {
        assert_stored_once(&mesh, w0, k, "ams", "fra").await;
        assert_stored_once(&mesh, w0, k, "fra", "ams").await;
    }

    // Every pull of ams during the outage, and the recovery pull, started
    // from the cursor of the last Window it had stored.
    let w0_cursor = Some(w0.to_string());
    let mut want = vec![None];
    want.extend(vec![w0_cursor; 4]);
    assert_eq!(mesh.transport.pulls_of("ams"), want);
    // The next pull continues after Window 3.
    mesh.collect().await;
    assert_eq!(
        mesh.transport.pulls_of("ams").last().unwrap(),
        &Some(at(w0, 3).to_string())
    );
}

#[tokio::test]
async fn windows_delivered_again_are_not_stored_twice() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let mesh =
        TestController::start_over(&["ams", "fra"], ManualClock::at(shown_from(w0)), &agents).await;
    for k in 0..=2 {
        finish_window(&agents, w0, k, "ams", "fra");
    }
    mesh.collect().await;

    // The Agent sends everything again, e.g. a retry after the cursor was
    // lost.
    agents.replay_everything(true);
    mesh.collect().await;
    mesh.collect().await;

    for k in 0..=2 {
        assert_stored_once(&mesh, w0, k, "ams", "fra").await;
    }
}

#[tokio::test]
async fn a_pull_cut_off_part_way_stores_nothing_and_the_retry_is_complete_and_not_doubled() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let mesh =
        TestController::start_over(&["ams", "fra"], ManualClock::at(shown_from(w0)), &agents).await;
    finish_window(&agents, w0, 0, "ams", "fra");
    mesh.collect().await;
    for k in 1..=3 {
        finish_window(&agents, w0, k, "ams", "fra");
    }

    // Windows 1 and 2 arrive, then the connection drops before Window 3 and
    // the cursor.
    agents.cut_next_export_after("ams", 2);
    mesh.collect().await;
    // The retry starts from the same cursor and delivers all three.
    mesh.collect().await;

    for k in 0..=3 {
        assert_stored_once(&mesh, w0, k, "ams", "fra").await;
    }
    assert_eq!(
        mesh.transport.pulls_of("ams"),
        vec![None, Some(w0.to_string()), Some(w0.to_string())]
    );
}

#[tokio::test]
async fn two_controllers_with_their_own_cursors_both_end_with_the_full_history() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let metros = ["ams", "fra"];
    // `early` pulls from the start; `late` is down until Window 3 is over.
    let early = TestController::start_over(&metros, ManualClock::at(shown_from(w0)), &agents).await;
    let late = TestController::start_over(&metros, ManualClock::at(shown_from(w0)), &agents).await;

    for k in 0..=3 {
        for (src, dst) in [("ams", "fra"), ("fra", "ams")] {
            finish_window(&agents, w0, k, src, dst);
        }
        early.clock.set(shown_from(at(w0, k)));
        early.collect().await;
    }
    late.collect().await;

    for mesh in [&early, &late] {
        for k in 0..=3 {
            assert_stored_once(mesh, w0, k, "ams", "fra").await;
            assert_stored_once(mesh, w0, k, "fra", "ams").await;
        }
    }
    // Each Controller kept its own place: `late`'s first pull started from
    // the beginning although `early` had already pulled everything, and
    // `early`'s cursor advanced one Window at a time.
    assert_eq!(late.transport.pulls_of("ams"), vec![None]);
    assert_eq!(
        early.transport.pulls_of("ams"),
        vec![
            None,
            Some(at(w0, 0).to_string()),
            Some(at(w0, 1).to_string()),
            Some(at(w0, 2).to_string()),
        ]
    );
}
