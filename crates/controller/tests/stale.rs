//! Seam 2: a Probe the Controller cannot pull shows as Stale (its row only),
//! observed through the Matrix JSON and HTML.

mod support;

use scraper::{Html, Selector};
use support::*;

/// Round 1 (Window `w`): every Probe delivers. Round 2 (Window `w + 60`):
/// fra's transport fails; ams and sjc deliver. Returns the Controller with
/// the clock in Window `w + 60`.
async fn fra_goes_silent() -> (TestController, i64) {
    let w = recent_window_start();
    let clock = ManualClock::at(shown_from(w));
    let mesh = TestController::start(&["ams", "fra", "sjc"], clock.clone()).await;
    let t = &mesh.transport;
    t.serve(
        "ams",
        export_stream(
            &[window(
                "ams",
                w,
                vec![answered("fra", &[20.0]), answered("sjc", &[150.0])],
            )],
            "a1",
        ),
    );
    t.serve(
        "fra",
        export_stream(
            &[window(
                "fra",
                w,
                vec![answered("ams", &[20.0]), answered("sjc", &[140.0])],
            )],
            "f1",
        ),
    );
    t.serve(
        "sjc",
        export_stream(
            &[window(
                "sjc",
                w,
                vec![answered("ams", &[150.0]), answered("fra", &[140.0])],
            )],
            "s1",
        ),
    );
    mesh.collect().await;

    clock.set(shown_from(w + 60));
    t.serve(
        "ams",
        export_stream(
            &[window(
                "ams",
                w + 60,
                vec![unanswered("fra", 60), answered("sjc", &[150.0])],
            )],
            "a2",
        ),
    );
    t.fail("fra", "ssh: connect to host fra.test port 22: timed out");
    t.serve(
        "sjc",
        export_stream(
            &[window(
                "sjc",
                w + 60,
                vec![answered("ams", &[150.0]), answered("fra", &[140.0])],
            )],
            "s2",
        ),
    );
    mesh.collect().await;
    (mesh, w + 60)
}

#[tokio::test]
async fn a_probe_that_cannot_be_pulled_has_a_stale_row_and_its_column_keeps_other_probes_states() {
    let (mesh, w) = fra_goes_silent().await;
    let m = mesh.matrix().await;
    assert_eq!(m["window_start"], w);

    // fra's row: unknown, not an outage, even though fra's previous Window
    // was Healthy.
    for dst in ["ams", "sjc"] {
        let c = cell(&m, "fra", dst);
        assert_eq!(c["state"], "stale", "fra->{dst}: {c}");
        assert!(c["p50_ms"].is_null(), "fra->{dst}: {c}");
        assert_eq!(c["sent"], 0, "fra->{dst}: {c}");
    }
    // Its column still shows what the other Probes measured towards it.
    assert_eq!(cell(&m, "ams", "fra")["state"], "unreachable");
    assert_eq!(cell(&m, "sjc", "fra")["state"], "healthy");
    assert_close(&cell(&m, "sjc", "fra")["p50_ms"], 140.0, 5.0);
    // The other rows are untouched.
    assert_eq!(cell(&m, "ams", "sjc")["state"], "healthy");
    assert_eq!(cell(&m, "sjc", "ams")["state"], "healthy");
}

#[tokio::test]
async fn the_html_matrix_greys_the_stale_row_and_says_so() {
    let (mesh, _) = fra_goes_silent().await;
    let json = mesh.matrix().await;
    let (html, _) = mesh.get_text("/").await;
    let page = Html::parse_document(&html);
    let td = |src: &str, dst: &str| {
        let sel = Selector::parse(&format!(r#"td[data-src="{src}"][data-dst="{dst}"]"#)).unwrap();
        let td = page.select(&sel).next().expect("cell");
        (
            td.value().attr("data-state").unwrap().to_string(),
            td.text().collect::<String>(),
        )
    };

    for dst in ["ams", "sjc"] {
        let (state, text) = td("fra", dst);
        assert_eq!(state, cell(&json, "fra", dst)["state"]);
        assert_eq!(state, "stale");
        // Spelled out, not only grey.
        assert!(text.contains("Stale"), "{text}");
    }
    let (state, text) = td("ams", "fra");
    assert_eq!(state, "unreachable");
    assert!(text.contains("Unreachable"), "{text}");
    assert!(
        html.contains("Stale:"),
        "the legend explains Stale: not a network fault"
    );
}

#[tokio::test]
async fn a_silent_probe_is_stale_not_unreachable_even_if_its_last_window_was_an_outage() {
    let w = recent_window_start();
    let clock = ManualClock::at(shown_from(w));
    let mesh = TestController::start(&["ams", "fra"], clock.clone()).await;
    mesh.transport.serve(
        "ams",
        export_stream(&[window("ams", w, vec![unanswered("fra", 60)])], "a1"),
    );
    mesh.collect().await;
    assert_eq!(
        cell(&mesh.matrix().await, "ams", "fra")["state"],
        "unreachable"
    );

    // The next Window ends and ams cannot be pulled.
    clock.set(shown_from(w + 60));
    mesh.transport.fail("ams", "ssh: Connection refused");
    mesh.collect().await;

    let c = cell(&mesh.matrix().await, "ams", "fra").clone();
    assert_eq!(c["state"], "stale", "{c}");
    assert_eq!(c["sent"], 0, "{c}");
}

#[tokio::test]
async fn a_probe_whose_window_holds_no_pings_is_not_stale() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    // ams delivered its Window, but it measured nothing (no peers yet).
    mesh.transport
        .serve("ams", export_stream(&[window("ams", w, vec![])], "a1"));
    mesh.collect().await;

    let m = mesh.matrix().await;
    assert_eq!(cell(&m, "ams", "fra")["state"], "no_data");
    assert_eq!(cell(&m, "fra", "ams")["state"], "stale");
}

/// The minute-boundary flicker: a Window ends, but the collector has not
/// pulled it yet. Agents finish each Window the second it ends; the
/// collector pulls every `collector.interval_secs`, here in the worst
/// phase, 1 s before each minute boundary. Every second for three minutes
/// no row may be Stale, while the Matrix still moves on to new Windows.
#[tokio::test]
async fn rows_are_not_stale_just_after_a_minute_boundary_before_the_next_pull() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let metros = ["ams", "fra"];
    let finish = |start: i64| {
        agents.finish(window("ams", start, vec![answered("fra", &[20.0])]));
        agents.finish(window("fra", start, vec![answered("ams", &[20.0])]));
    };
    // The Agents have been running for a while.
    for k in 1..=3 {
        finish(w0 - 60 * k);
    }
    let clock = ManualClock::at(w0 - 1);
    let mesh = TestController::start_over(&metros, clock.clone(), &agents).await;
    let interval = mesh.config.collector.interval_secs as i64;
    mesh.collect().await;

    let mut shown = Vec::new();
    for t in w0..=w0 + 180 {
        clock.set(t);
        if t % 60 == 0 {
            // Window t - 60 has just ended; its Agents can export it now.
            finish(t - 60);
        }
        if (t - (w0 - 1)) % interval == 0 {
            mesh.collect().await;
        }
        let m = mesh.matrix().await;
        for (src, dst) in [("ams", "fra"), ("fra", "ams")] {
            let c = cell(&m, src, dst);
            assert_eq!(c["state"], "healthy", "at {}: {src}->{dst}: {c}", t - w0);
        }
        let start = m["window_start"].as_i64().unwrap();
        if shown.last() != Some(&start) {
            shown.push(start);
        }
    }
    // Each Window is shown from 30 s after it ends (w0 - 60 from w0 + 30,
    // w0 from w0 + 90, w0 + 60 from w0 + 150).
    assert_eq!(shown, [w0 - 120, w0 - 60, w0, w0 + 60]);
}
