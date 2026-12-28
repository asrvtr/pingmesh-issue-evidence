//! The coincidence query (ADR-0009): lost Pings that line up in time.

mod support;

use pingmesh_export::{Family, LostCause, LostPing, Protocol, Window};
use serde_json::json;
use support::*;

fn lost(dst: &str, protocol: Protocol, w: i64, ms_in: i64, cause: LostCause) -> LostPing {
    LostPing {
        cause: Some(cause),
        at_ms: w * 1000 + ms_in,
        dst: dst.into(),
        family: Family::Ipv4,
        protocol,
        src_port: None,
        direction: None,
    }
}

fn with_lost_pings(mut w: Window, lost: Vec<LostPing>) -> Window {
    w.lost_pings = lost;
    w
}

#[tokio::test]
async fn it_finds_a_source_losing_to_many_destinations_in_one_second_and_tcp_with_icmp() {
    let w = recent_window_start();
    let mesh = TestController::start(
        &["ams", "fra", "lhr", "sjc"],
        ManualClock::at(shown_from(w)),
    )
    .await;
    // ams loses a Ping to fra, lhr and sjc all at second 10 of the Window
    // (a stall of ams itself), and fra alone loses one at second 30 (one
    // path). ams → fra also loses an ICMP Ping in second 10.
    let ams = vec![with_lost_pings(
        window("ams", w, vec![answered("fra", &times(50, 20.0))]),
        vec![
            lost("fra", Protocol::Tcp, w, 10_100, LostCause::Local),
            lost("lhr", Protocol::Tcp, w, 10_400, LostCause::Timeout),
            lost("sjc", Protocol::Tcp, w, 10_900, LostCause::Timeout),
            lost("fra", Protocol::Icmp, w, 10_500, LostCause::Timeout),
            lost("fra", Protocol::Tcp, w, 30_000, LostCause::Timeout),
        ],
    )];
    mesh.transport.serve("ams", export_stream(&ams, "a1"));
    mesh.collect().await;

    let r = mesh.get_json("/api/coincidence?since=1h&min_peers=3").await;
    assert_eq!(
        r["host_bursts"],
        json!([{
            "source": "ams", "at": w + 10, "destinations": 3, "lost": 4,
            "causes": "local,timeout"
        }])
    );
    assert_eq!(
        r["protocol_pairs"],
        json!([{ "source": "ams", "destination": "fra", "at": w + 10 }])
    );

    // A higher bar leaves no burst; the TCP+ICMP pair is unaffected.
    let r = mesh.get_json("/api/coincidence?since=1h&min_peers=4").await;
    assert_eq!(r["host_bursts"], json!([]));
    assert_eq!(r["protocol_pairs"].as_array().unwrap().len(), 1);
}
