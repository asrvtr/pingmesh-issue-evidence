//! The web UI in a real (headless) browser, at phone widths. Needs `node` with Playwright and
//! Chromium (`require('playwright')`); without them the test says so and passes, unless
//! `PINGMESH_REQUIRE_BROWSER=1`. `PINGMESH_SHOT_DIR=/some/dir` keeps the screenshots.
//! The checks are in `tests/browser/ui.js`.

mod support;

use std::process::Command;

use pingmesh_export::{
    Family, LossDirection, LostCause, LostPing, PairWindow, Protocol, sparse_from_rtts,
};
use support::*;

const METROS: [&str; 14] = [
    "ams", "fra", "lhr", "cdg", "ewr", "ord", "dfw", "lax", "sjc", "sea", "nrt", "sgp", "syd",
    "mia",
];

fn hist(values: &[f64]) -> Vec<(u32, u32)> {
    sparse_from_rtts(values.iter().map(|ms| (ms * 1000.0).round() as u64))
}

fn stamp_pair(
    dst: &str,
    round_ms: f64,
    fwd_ms: f64,
    rev_ms: f64,
    sent: u32,
    answered: u32,
    reflected: Option<u32>,
) -> PairWindow {
    let n = answered as usize;
    PairWindow {
        dst: dst.into(),
        family: Family::Ipv4,
        protocol: Protocol::Stamp,
        sent,
        answered,
        histogram: hist(&vec![round_ms; n]),
        reflected,
        forward_histogram: hist(&vec![fwd_ms; n]),
        reverse_histogram: hist(&vec![rev_ms; n]),
    }
}

fn loss_ping(start: i64, offset: i64, dst: &str, direction: Option<LossDirection>) -> LostPing {
    LostPing {
        at_ms: (start + offset) * 1000 + 250,
        dst: dst.into(),
        family: Family::Ipv4,
        protocol: Protocol::Stamp,
        src_port: Some(40001),
        cause: Some(LostCause::Timeout),
        direction,
    }
}

fn browser_available() -> bool {
    Command::new("node")
        .args(["-e", "require('playwright')"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[tokio::test]
async fn every_page_fits_a_folded_phone_and_a_trace_opens_full_screen() {
    if !browser_available() {
        assert!(
            std::env::var("PINGMESH_REQUIRE_BROWSER").is_err(),
            "no node with Playwright"
        );
        eprintln!("skipped: node with Playwright is not available");
        return;
    }
    // Keep the fixture close enough to wall-clock now that the 90-day
    // retention floor is still inside ClickHouse's real-time TTL.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let w0 = now - now.rem_euclid(60) - 120;
    let oldest = (w0 + 120) - (90 * 24 * 60 - 4) * 60;
    let mesh = TestController::start_over_with(
        &METROS,
        ManualClock::at(shown_from(w0)),
        &FakeAgents::default(),
        |c| c.primary = true,
    )
    .await;
    // Three recent Windows: ams -> fra loses 10 of 60 TCP pings in the last one (red),
    // ams -> lhr answers nothing (unreachable); ams -> mia has a non-stale no-data
    // Window at k=0; STAMP carries directional loss in the last one. Also one Window
    // at the 90-day retention floor so the oldest archive boundary has a chart.
    let mut streams: Vec<(&str, Vec<pingmesh_export::Window>)> = Vec::new();
    for m in METROS {
        let mut windows: Vec<pingmesh_export::Window> = (0..3)
            .map(|k| {
                let mut wins: Vec<PairWindow> = METROS
                    .iter()
                    .filter(|d| **d != m)
                    .filter(|d| !(m == "ams" && **d == "mia" && k == 0))
                    .map(|d| match (m, *d, k) {
                        ("ams", "fra", 2) => with_lost(answered(d, &times(50, 20.0)), 10),
                        ("ams", "lhr", _) => unanswered(d, 60),
                        _ => answered(d, &times(60, 20.0)),
                    })
                    .collect();
                if m == "ams" {
                    let (sent, answered, reflected) = if k == 2 {
                        (60, 54, Some(58))
                    } else {
                        (60, 60, Some(60))
                    };
                    wins.push(stamp_pair(
                        "fra",
                        25.0 + k as f64,
                        10.0 + k as f64 * 0.4,
                        12.0 + k as f64 * 0.2,
                        sent,
                        answered,
                        reflected,
                    ));
                } else if m == "fra" {
                    let (sent, answered, reflected) = if k == 2 {
                        (60, 54, Some(58))
                    } else {
                        (60, 60, Some(60))
                    };
                    wins.push(stamp_pair(
                        "ams",
                        25.0 + k as f64,
                        10.0 + k as f64 * 0.4,
                        12.0 + k as f64 * 0.2,
                        sent,
                        answered,
                        reflected,
                    ));
                }
                let mut win = window(m, w0 + 60 * k, wins);
                if m == "ams" && k == 2 {
                    win.lost_pings = vec![
                        loss_ping(w0 + 120, 5, "fra", Some(LossDirection::Forward)),
                        loss_ping(w0 + 120, 6, "fra", Some(LossDirection::Forward)),
                        loss_ping(w0 + 120, 15, "fra", Some(LossDirection::Reverse)),
                        loss_ping(w0 + 120, 16, "fra", Some(LossDirection::Reverse)),
                        loss_ping(w0 + 120, 25, "fra", Some(LossDirection::Unknown)),
                        loss_ping(w0 + 120, 26, "fra", None),
                    ];
                }
                win
            })
            .collect();
        if m == "ams" {
            windows.push(window(
                "ams",
                oldest,
                vec![answered("fra", &times(10, 20.0))],
            ));
        } else if m == "fra" {
            windows.push(window(
                "fra",
                oldest,
                vec![answered("ams", &times(10, 20.0))],
            ));
        }
        windows.sort_by_key(|w| w.start);
        streams.push((m, windows));
    }
    for (m, windows) in streams {
        let cursor = windows.last().map(|w| w.start.to_string()).unwrap();
        mesh.transport.serve(m, export_stream(&windows, &cursor));
    }
    mesh.clock.set(shown_from(w0 + 120));
    mesh.collect().await;
    // Loss on hop 2 that goes on to the destination, and loss on hop 3 that does not.
    mesh.transport.set_trace_path(
        "ams",
        "fra",
        &["10.0.0.1", "198.51.100.7", "203.0.113.9", "192.0.2.3"],
    );
    mesh.transport
        .set_trace_loss("ams", "fra", &[0.0, 4.0, 40.0, 4.0]);
    mesh.transport
        .set_hostname("198.51.100.7", "edge2.ams.example.net");
    mesh.transport
        .set_hostname("192.0.2.3", "fra-core1.example.net");
    let role = mesh.controller.primary_role().unwrap();
    mesh.controller
        .trace_pair_everything(&role, "ams", "fra", None)
        .await
        .unwrap();
    // Keep two samples in each direction/protocol series so the viewer's
    // older/newer keyboard navigation and hard boundaries are exercised.
    mesh.clock.set(shown_from(w0 + 180));
    mesh.controller
        .trace_pair_everything(&role, "ams", "fra", None)
        .await
        .unwrap();

    // A finished stored automatic operation Silence waiting for the Probe
    // to be healthy: the stale/finished state the Primary's Probes page
    // offers to clear. (A live operation's fresh lease row gets no clear
    // form; that is covered by the integration tests.)
    let auto_now = shown_from(w0 + 180);
    mesh.exec_sql(&format!(
        "INSERT INTO silences (id, metro, source, reason, from_ts, until_ts, until_healthy, finished_at, lifted_at, heartbeat_at, released_at) \
         VALUES ('upgrade:mia:{auto_now}', 'mia', 'upgrade', 'Probe mia is being upgraded by the Primary', {auto_now}, {}, 1, {auto_now}, NULL, NULL, NULL)",
        auto_now + 3600
    ))
    .await;

    if let Ok(secs) = std::env::var("PINGMESH_HOLD_SECS") {
        eprintln!("URL {}", mesh.base_url);
        tokio::time::sleep(std::time::Duration::from_secs(secs.parse().unwrap())).await;
    }
    let ui = format!("{}/tests/browser/ui.js", env!("CARGO_MANIFEST_DIR"));
    let base = mesh.base_url.clone();
    // The server shares this runtime: wait for the browser without blocking it.
    let out = tokio::task::spawn_blocking(move || {
        Command::new("node")
            .arg(ui)
            .arg(base)
            .env(
                "PINGMESH_SHOT_DIR",
                std::env::var("PINGMESH_SHOT_DIR").unwrap_or_default(),
            )
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let report = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "browser checks failed:\n{report}");
}
