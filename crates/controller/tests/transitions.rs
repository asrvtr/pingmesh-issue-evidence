//! Seam 2: the Primary records a Transition whenever a Pair's state changes
//! between consecutive Windows; a Controller that is not the Primary never
//! does (ADR-0003). Observed through the `transitions` table and the Matrix.
//!
//! Degraded is reached through loss (over 2% is red), so no expected value
//! depends on histogram bucket edges.

mod support;

use support::*;

/// Window `k` after `w0` (each one minute long).
fn at(w0: i64, k: i64) -> i64 {
    w0 + 60 * k
}

/// 60 Pings to `dst`, all answered at 20 ms: Healthy.
fn fine(dst: &str) -> pingmesh_export::PairWindow {
    answered(dst, &times(60, 20.0))
}

/// The same plus 10 lost (14% loss): Degraded, red.
fn lossy(dst: &str) -> pingmesh_export::PairWindow {
    with_lost(fine(dst), 10)
}

/// `metro` finishes Window `k` with these Pairs.
fn finish(
    agents: &FakeAgents,
    w0: i64,
    k: i64,
    metro: &str,
    pairs: Vec<pingmesh_export::PairWindow>,
) {
    agents.finish(window(metro, at(w0, k), pairs));
}

/// Move every Controller's clock to when Window `k` is shown, and run one
/// collection round on each.
async fn round(controllers: &[&TestController], w0: i64, k: i64) {
    for c in controllers {
        c.clock.set(shown_from(at(w0, k)));
        c.collect().await;
    }
}

#[tokio::test]
async fn healthy_degraded_healthy_gives_exactly_two_transitions_and_only_on_the_primary() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let metros = ["ams", "fra"];
    let primary =
        TestController::start_over_with(&metros, ManualClock::at(shown_from(w0)), &agents, |c| {
            c.primary = true
        })
        .await;
    let standby =
        TestController::start_over(&metros, ManualClock::at(shown_from(w0)), &agents).await;

    // ams -> fra: Healthy, Healthy, Degraded, Degraded, Healthy.
    // fra -> ams: Healthy throughout.
    let ams = [
        fine("fra"),
        fine("fra"),
        lossy("fra"),
        lossy("fra"),
        fine("fra"),
    ];
    for (k, pair) in ams.iter().enumerate() {
        finish(&agents, w0, k as i64, "ams", vec![pair.clone()]);
        finish(&agents, w0, k as i64, "fra", vec![fine("ams")]);
        // Windows 0-2 are collected one round each; 3 and 4 by one round
        // that finds both new.
        if k != 3 {
            round(&[&primary, &standby], w0, k as i64).await;
        }
    }

    assert_eq!(
        primary.transitions().await,
        vec![
            Transition::tcp4("ams", "fra", "healthy", "degraded", at(w0, 2)),
            Transition::tcp4("ams", "fra", "degraded", "healthy", at(w0, 4)),
        ]
    );
    assert_eq!(standby.transitions().await, vec![]);

    // The standby still collects and serves the same Matrix.
    for c in [&primary, &standby] {
        c.clock.set(shown_from(at(w0, 3)));
        let m = c.matrix().await;
        assert_eq!(cell(&m, "ams", "fra")["state"], "degraded");
        assert_eq!(cell(&m, "fra", "ams")["state"], "healthy");
    }
}

/// 60 Pings to `dst`, 59 answered at 20 ms (1.7% loss): Degraded, yellow.
fn slightly_lossy(dst: &str) -> pingmesh_export::PairWindow {
    with_lost(answered(dst, &times(59, 20.0)), 1)
}

#[tokio::test]
async fn pairs_that_stay_in_the_same_state_record_no_transitions() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let primary = TestController::start_over_with(
        &["ams", "fra", "sjc"],
        ManualClock::at(shown_from(w0)),
        &agents,
        |c| c.primary = true,
    )
    .await;

    for k in 0..4 {
        // ams -> fra stays Healthy and ams -> sjc Unreachable.
        finish(
            &agents,
            w0,
            k,
            "ams",
            vec![fine("fra"), unanswered("sjc", 60)],
        );
        // fra -> ams stays Degraded, going from yellow to red: a change of
        // level, not of state.
        let to_ams = if k < 2 {
            slightly_lossy("ams")
        } else {
            lossy("ams")
        };
        finish(&agents, w0, k, "fra", vec![to_ams]);
        // sjc has no Windows to give: its row stays Stale.
        round(&[&primary], w0, k).await;
    }

    let m = primary.matrix().await;
    assert_eq!(cell(&m, "ams", "fra")["state"], "healthy");
    assert_eq!(cell(&m, "ams", "sjc")["state"], "unreachable");
    assert_eq!(cell(&m, "fra", "ams")["state"], "degraded");
    assert_eq!(cell(&m, "fra", "ams")["level"], "red");
    assert_eq!(cell(&m, "sjc", "ams")["state"], "stale");
    assert_eq!(primary.transitions().await, vec![]);
    // fra -> ams was yellow before.
    primary.clock.set(shown_from(at(w0, 1)));
    let m = primary.matrix().await;
    assert_eq!(cell(&m, "fra", "ams")["level"], "yellow");
}

#[tokio::test]
async fn a_transition_names_the_mesh_and_protocol_it_happened_in() {
    use pingmesh_export::{Family, Protocol};
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let primary = TestController::start_over_with(
        &["ams", "fra"],
        ManualClock::at(shown_from(w0)),
        &agents,
        |c| c.primary = true,
    )
    .await;

    // fra -> ams over IPv6 ICMP stops being answered in Window 1; over
    // IPv4 TCP it stays Healthy.
    for k in 0..2 {
        let icmp6 = if k == 0 {
            fine("ams")
        } else {
            unanswered("ams", 60)
        };
        finish(
            &agents,
            w0,
            k,
            "fra",
            vec![fine("ams"), icmp6.with(Family::Ipv6, Protocol::Icmp)],
        );
        finish(&agents, w0, k, "ams", vec![fine("fra")]);
        round(&[&primary], w0, k).await;
    }

    assert_eq!(
        primary.transitions().await,
        vec![Transition {
            family: "ipv6".into(),
            protocol: "icmp".into(),
            ..Transition::tcp4("fra", "ams", "healthy", "unreachable", at(w0, 1))
        }]
    );
}

#[tokio::test]
async fn a_controller_cut_off_from_a_probe_alone_shows_it_stale() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let metros = ["ams", "fra"];
    let primary =
        TestController::start_over_with(&metros, ManualClock::at(shown_from(w0)), &agents, |c| {
            c.primary = true
        })
        .await;
    let standby =
        TestController::start_over(&metros, ManualClock::at(shown_from(w0)), &agents).await;

    // Every Pair is Healthy in Windows 0-3. The Primary alone cannot reach
    // ams while Windows 1 and 2 become current.
    for k in 0..4 {
        finish(&agents, w0, k, "ams", vec![fine("fra")]);
        finish(&agents, w0, k, "fra", vec![fine("ams")]);
        primary.transport.cut_off("ams", k == 1 || k == 2);
        round(&[&primary, &standby], w0, k).await;
        if k == 2 {
            let cut = primary.matrix().await;
            assert_eq!(cell(&cut, "ams", "fra")["state"], "stale");
            assert_eq!(cell(&cut, "fra", "ams")["state"], "healthy");
            let m = standby.matrix().await;
            assert_eq!(cell(&m, "ams", "fra")["state"], "healthy");
            assert_eq!(cell(&m, "ams", "fra")["sent"], 60);
            assert_eq!(cell(&m, "fra", "ams")["state"], "healthy");
        }
    }

    // The Primary records what it saw: ams -> fra went Stale and came back
    // once ams could be pulled again, even though the pull that came back
    // also filled in Windows 1 and 2.
    assert_eq!(
        primary.transitions().await,
        vec![
            Transition::tcp4("ams", "fra", "healthy", "stale", at(w0, 1)),
            Transition::tcp4("ams", "fra", "stale", "healthy", at(w0, 3)),
        ]
    );
    assert_eq!(standby.transitions().await, vec![]);
    primary.clock.set(shown_from(at(w0, 1)));
    assert_eq!(
        cell(&primary.matrix().await, "ams", "fra")["state"],
        "healthy"
    );
}

#[tokio::test]
async fn moving_primary_to_the_other_controller_moves_recording_without_duplicates() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let metros = ["ams", "fra"];
    let is_primary =
        |on: bool| move |c: &mut pingmesh_controller::config::ControllerConfig| c.primary = on;
    let mut ewr = TestController::start_over_with(
        &metros,
        ManualClock::at(shown_from(w0)),
        &agents,
        is_primary(true),
    )
    .await;
    let mut fra =
        TestController::start_over(&metros, ManualClock::at(shown_from(w0)), &agents).await;

    // ams -> fra alternates every Window: Healthy, Degraded, Healthy,
    // Degraded, Healthy. fra -> ams stays Healthy.
    let to_fra = |k: i64| {
        if k % 2 == 0 {
            fine("fra")
        } else {
            lossy("fra")
        }
    };
    for k in 0..2 {
        finish(&agents, w0, k, "ams", vec![to_fra(k)]);
        finish(&agents, w0, k, "fra", vec![fine("ams")]);
        round(&[&ewr, &fra], w0, k).await;
    }

    // The role moves from ewr to fra, both restarted, within Window 1. Both
    // collect again straight away.
    ewr = ewr.restart_over_with(&agents, is_primary(false)).await;
    fra = fra.restart_over_with(&agents, is_primary(true)).await;
    round(&[&ewr, &fra], w0, 1).await;

    finish(&agents, w0, 2, "ams", vec![to_fra(2)]);
    finish(&agents, w0, 2, "fra", vec![fine("ams")]);
    round(&[&ewr, &fra], w0, 2).await;

    // fra restarts and stays the Primary. It is down while Window 3
    // becomes current, and carries on where it stopped.
    fra = fra.restart_over_with(&agents, is_primary(true)).await;
    finish(&agents, w0, 3, "ams", vec![to_fra(3)]);
    finish(&agents, w0, 3, "fra", vec![fine("ams")]);
    round(&[&ewr, &fra], w0, 3).await;

    // The role moves back to ewr. It records from here on and does not
    // backfill Windows 2 and 3, which fra recorded.
    ewr = ewr.restart_over_with(&agents, is_primary(true)).await;
    fra = fra.restart_over_with(&agents, is_primary(false)).await;
    round(&[&ewr, &fra], w0, 3).await;
    finish(&agents, w0, 4, "ams", vec![to_fra(4)]);
    finish(&agents, w0, 4, "fra", vec![fine("ams")]);
    round(&[&ewr, &fra], w0, 4).await;

    assert_eq!(
        ewr.transitions().await,
        vec![
            Transition::tcp4("ams", "fra", "healthy", "degraded", at(w0, 1)),
            Transition::tcp4("ams", "fra", "degraded", "healthy", at(w0, 4)),
        ]
    );
    assert_eq!(
        fra.transitions().await,
        vec![
            Transition::tcp4("ams", "fra", "degraded", "healthy", at(w0, 2)),
            Transition::tcp4("ams", "fra", "healthy", "degraded", at(w0, 3)),
        ]
    );
}

#[tokio::test]
async fn a_primary_that_was_down_for_a_long_time_catches_up_over_several_rounds() {
    let w0 = recent_window_start() - 120 * 60;
    let agents = FakeAgents::default();
    let primary = TestController::start_over_with(
        &["ams", "fra"],
        ManualClock::at(shown_from(w0)),
        &agents,
        |c| c.primary = true,
    )
    .await;
    finish(&agents, w0, 0, "ams", vec![fine("fra")]);
    round(&[&primary], w0, 0).await;

    // 100 Windows pass with no collection round. ams -> fra is Degraded
    // in Windows 30-79.
    for k in 1..=100 {
        let pair = if (30..80).contains(&k) {
            lossy("fra")
        } else {
            fine("fra")
        };
        finish(&agents, w0, k, "ams", vec![pair]);
    }
    primary.clock.set(shown_from(at(w0, 100)));
    for _ in 0..3 {
        primary.collect().await;
    }

    assert_eq!(
        primary.transitions().await,
        vec![
            Transition::tcp4("ams", "fra", "healthy", "degraded", at(w0, 30)),
            Transition::tcp4("ams", "fra", "degraded", "healthy", at(w0, 80)),
        ]
    );
}
