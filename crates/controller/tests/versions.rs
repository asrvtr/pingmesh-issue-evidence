//! Seam 2: export format versions. A Controller reads the current version
//! and the one before it, so a fleet keeps working while Agents are
//! upgraded one at a time; anything else is refused whole, except a
//! protocol it does not know, which is ignored (ADR-0005, ADR-0013).
//!
//! The current version is 2 and the previous one is the real version 1:
//! the streams below are written by hand in the shape of each, as an Agent
//! of that release would print them. (A Controller of the release before
//! this one, which read version 1 only, is stood in for in `pingmesh_export`'s
//! own tests, by a reader told which versions to read.)

mod support;

use pingmesh_export::{FORMAT_VERSION, Family, Protocol};
use support::*;

/// One line of a version 1 export: a Window from `metro` with an IPv4 TCP
/// Pair to `dst`, `sent` Pings of which `answered` came back, every answer
/// taking `rtt_ms`, and one lost-Ping record. Version 1 has no STAMP.
fn v1_window_line(
    metro: &str,
    start: i64,
    dst: &str,
    sent: u32,
    answered: u32,
    rtt_ms: f64,
) -> String {
    let bucket = pingmesh_export::bucket_index((rtt_ms * 1000.0) as u64);
    format!(
        r#"{{"type":"window","version":1,"metro":"{metro}","start":{start},"pairs":[{{"dst":"{dst}","family":"ipv4","protocol":"tcp","sent":{sent},"answered":{answered},"histogram":[[{bucket},{answered}]]}}],"lost_pings":[{{"at_ms":{},"dst":"{dst}","family":"ipv4","protocol":"tcp","src_port":40001}}]}}"#,
        (start + 1) * 1000
    )
}

#[tokio::test]
async fn exports_in_the_current_and_the_previous_format_version_are_both_stored() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    // ams has been upgraded: it exports version 2.
    let ams = window(
        "ams",
        w,
        vec![with_lost(answered("fra", &times(57, 10.0)), 3)],
    );
    assert_eq!(ams.version, 2);
    mesh.transport.serve("ams", export_stream(&[ams], "a1"));
    // fra still runs the previous Agent: version 1.
    mesh.transport.serve(
        "fra",
        format!(
            "{}\n{{\"type\":\"cursor\",\"cursor\":\"f1\"}}\n",
            v1_window_line("fra", w, "ams", 60, 60, 12.0)
        ),
    );

    let results = mesh.controller.collect_once().await;

    for r in &results {
        assert_eq!(r.result, Ok(1), "{}", r.metro);
    }
    let m = mesh.matrix().await;
    let current = cell(&m, "ams", "fra");
    assert_eq!(
        (current["sent"].as_u64(), current["answered"].as_u64()),
        (Some(60), Some(57))
    );
    assert_close(&current["p50_ms"], 10.0, 2.0);
    // 3 of 60 lost is 5%: over the 2% red line.
    assert_eq!(current["state"], "degraded");
    let previous = cell(&m, "fra", "ams");
    assert_eq!(
        (previous["sent"].as_u64(), previous["answered"].as_u64()),
        (Some(60), Some(60))
    );
    assert_close(&previous["p50_ms"], 12.0, 2.0);
    assert_eq!(previous["state"], "healthy");
    // The version 1 Window's lost-Ping record was read too.
    let pair = mesh.get_json("/api/pair?src=fra&dst=ams").await;
    assert_eq!(
        pair["forward"]["lost_pings"]["recent"][0]["src_port"],
        40001
    );
    // Both cursors moved on.
    mesh.transport.serve("ams", export_stream(&[], "a1"));
    mesh.transport.serve("fra", export_stream(&[], "f1"));
    mesh.collect().await;
    assert_eq!(mesh.transport.pulls_of("ams"), [None, Some("a1".into())]);
    assert_eq!(mesh.transport.pulls_of("fra"), [None, Some("f1".into())]);
}

#[tokio::test]
async fn a_format_version_this_controller_does_not_read_is_refused_with_a_clear_error_and_nothing_is_stored()
 {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    // An Agent newer than this Controller: a good Window, then one in a
    // version the Controller does not know.
    let mut newer = window("fra", w + 60, vec![answered("ams", &times(60, 12.0))]);
    newer.version = FORMAT_VERSION + 1;
    let good = window("fra", w, vec![answered("ams", &times(60, 12.0))]);
    mesh.transport
        .serve("fra", export_stream(&[good.clone(), newer], "f2"));
    mesh.transport.serve(
        "ams",
        export_stream(&[window("ams", w, vec![answered("fra", &[10.0])])], "a1"),
    );

    let results = mesh.controller.collect_once().await;

    let fra = results.iter().find(|r| r.metro == "fra").unwrap();
    let err = fra.result.as_ref().unwrap_err();
    assert!(
        err.contains(&format!(
            "line 2: unsupported export format version {}",
            FORMAT_VERSION + 1
        )),
        "{err}"
    );
    assert!(
        err.contains(&format!(
            "this Controller reads versions {} and {FORMAT_VERSION}",
            FORMAT_VERSION - 1
        )),
        "{err}"
    );
    assert!(
        err.contains("upgrade the Controllers before the Agents"),
        "{err}"
    );
    // Not even the good Window was stored: fra's row is Stale.
    let m = mesh.matrix().await;
    assert_eq!(cell(&m, "fra", "ams")["state"], "stale");
    assert_eq!(cell(&m, "ams", "fra")["state"], "healthy");
    // And the cursor stayed, so an upgraded Controller pulls it all again.
    mesh.transport.serve("fra", export_stream(&[good], "f1"));
    mesh.collect().await;
    assert_eq!(mesh.transport.pulls_of("fra"), [None, None]);
    let m = mesh.matrix().await;
    assert_eq!(cell(&m, "fra", "ams")["state"], "healthy");
}

#[tokio::test]
async fn a_window_for_a_protocol_this_build_does_not_know_is_ignored_and_the_rest_is_collected() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    // An Agent from the future: next to its TCP and STAMP Pairs it measures
    // a protocol that has not been invented yet, and a lost Ping of it.
    let mut line = serde_json::to_value(pingmesh_export::ExportLine::Window(window(
        "ams",
        w,
        vec![
            answered("fra", &times(60, 20.0)),
            answered("fra", &times(60, 40.0)).with(Family::Ipv4, Protocol::Stamp),
            answered("fra", &times(60, 99.0)).with(Family::Ipv4, Protocol::Payload),
        ],
    )))
    .unwrap();
    line["pairs"][2]["protocol"] = "sctp".into();
    line["lost_pings"] = serde_json::json!([
        { "at_ms": (w + 1) * 1000, "dst": "fra", "family": "ipv4", "protocol": "sctp", "src_port": 1 },
    ]);
    // A second Window with nothing but the unknown protocol still counts as
    // received: its Probe is not Stale.
    let mut only_unknown = serde_json::to_value(pingmesh_export::ExportLine::Window(window(
        "ams",
        w - 60,
        vec![answered("fra", &times(60, 99.0))],
    )))
    .unwrap();
    only_unknown["pairs"][0]["protocol"] = "sctp".into();
    mesh.transport.serve(
        "ams",
        format!("{only_unknown}\n{line}\n{{\"type\":\"cursor\",\"cursor\":\"a1\"}}\n"),
    );

    let results = mesh.controller.collect_once().await;

    let ams = results.iter().find(|r| r.metro == "ams").unwrap();
    assert_eq!(ams.result, Ok(2), "both Windows are collected");
    let m = mesh.matrix().await;
    assert_close(&cell(&m, "ams", "fra")["p50_ms"], 20.0, 3.0);
    let m = mesh.get_json("/api/matrix?protocol=stamp").await;
    assert_close(&cell(&m, "ams", "fra")["p50_ms"], 40.0, 3.0);
    // What the unknown Pair said was kept nowhere, least of all as Payload.
    let m = mesh.get_json("/api/matrix?protocol=payload").await;
    assert_eq!(cell(&m, "ams", "fra")["state"], "no_data");
    let pair = mesh.get_json("/api/pair?src=ams&dst=fra").await;
    assert_eq!(pair["forward"]["lost_pings"]["total"], 0);
    // The cursor moved on.
    mesh.transport.serve("ams", export_stream(&[], "a1"));
    mesh.collect().await;
    assert_eq!(mesh.transport.pulls_of("ams"), [None, Some("a1".into())]);
}

#[tokio::test]
async fn any_other_error_still_rejects_the_whole_export_even_next_to_an_unknown_protocol() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let with_unknown = |start: i64, dst_protocol: &str, histogram: &str| {
        format!(
            r#"{{"type":"window","version":2,"metro":"ams","start":{start},"pairs":[{{"dst":"fra","family":"ipv4","protocol":"{dst_protocol}","sent":2,"answered":2,"histogram":{histogram}}}]}}"#
        )
    };
    let cursor = "{\"type\":\"cursor\",\"cursor\":\"a1\"}";
    let results_for = async |stream: String| {
        mesh.transport.serve("ams", stream);
        let results = mesh.controller.collect_once().await;
        results
            .into_iter()
            .find(|r| r.metro == "ams")
            .unwrap()
            .result
    };

    // A good Window with an unknown protocol, then a Window whose histogram
    // does not add up to `answered`.
    let err = results_for(format!(
        "{}\n{}\n{cursor}\n",
        with_unknown(w, "sctp", "[[268,2]]"),
        with_unknown(w + 60, "tcp", "[[268,1]]"),
    ))
    .await
    .unwrap_err();
    assert!(err.contains("line 2"), "{err}");
    // A Pair of a known protocol with a bad histogram.
    let err = results_for(format!(
        "{}\n{cursor}\n",
        with_unknown(w, "tcp", "[[999,2]]"),
    ))
    .await
    .unwrap_err();
    assert!(err.contains("histogram"), "{err}");
    // A truncated export (no cursor line) and a line that is not JSON.
    let err = results_for(format!("{}\n", with_unknown(w, "sctp", "[[268,2]]")))
        .await
        .unwrap_err();
    assert!(err.contains("without a cursor"), "{err}");
    let err = results_for(format!(
        "{}\nnot json\n{cursor}\n",
        with_unknown(w, "sctp", "[[268,2]]")
    ))
    .await
    .unwrap_err();
    assert!(err.contains("line 2"), "{err}");
    // An unknown protocol in a version this build does not read is refused
    // for its version first.
    let err = results_for(format!(
        "{}\n{cursor}\n",
        with_unknown(w, "sctp", "[[268,2]]").replace("\"version\":2", "\"version\":3"),
    ))
    .await
    .unwrap_err();
    assert!(err.contains("unsupported export format version 3"), "{err}");

    // Nothing was stored and the cursor never moved.
    assert_eq!(cell(&mesh.matrix().await, "ams", "fra")["state"], "stale");
    assert_eq!(
        mesh.transport.pulls_of("ams"),
        [None, None, None, None, None]
    );
}
