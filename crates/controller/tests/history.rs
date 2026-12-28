//! Seam 2: history. Hourly rollups (`windows_hourly`), retention, and the
//! Baseline read from rollups, observed through the Matrix JSON and the
//! Controller's own ClickHouse tables (which operators query directly,
//! spec user story 25).
//!
//! Worked p50s (2%-wide buckets, geometric midpoint, see `degraded.rs`):
//! 7 ms → 6.994, 20 ms → 19.978, 30 ms → 30.280, 40 ms → 39.953,
//! 50 ms → 49.677.

mod support;

use pingmesh_controller::matrix::p50_ms;
use pingmesh_export::{Family, PairWindow, Protocol};
use serde_json::Value;
use support::*;

const DAY: i64 = 86_400;
const HOUR: i64 = 3600;

/// One hourly rollup row, keyed by Pair, Mesh, protocol and hour.
#[derive(Debug, PartialEq)]
struct Rollup {
    windows: u64,
    sent: u64,
    answered: u64,
    histogram: Vec<u64>,
}

fn u64s(v: &Value) -> Vec<u64> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_u64().unwrap())
        .collect()
}

/// Every row of `windows_hourly`, keyed by "src>dst family protocol hour".
async fn rollups(mesh: &TestController) -> std::collections::BTreeMap<String, Rollup> {
    mesh.sql(
        "SELECT source, destination, toString(family) AS family, toString(protocol) AS protocol,
                toInt64(toUnixTimestamp(hour_start)) AS hour_start,
                windows, sent, answered, histogram
         FROM windows_hourly FINAL",
    )
    .await
    .into_iter()
    .map(|r| {
        (
            format!(
                "{}>{} {} {} {}",
                r["source"].as_str().unwrap(),
                r["destination"].as_str().unwrap(),
                r["family"].as_str().unwrap(),
                r["protocol"].as_str().unwrap(),
                r["hour_start"]
            ),
            Rollup {
                windows: r["windows"].as_u64().unwrap(),
                sent: r["sent"].as_u64().unwrap(),
                answered: r["answered"].as_u64().unwrap(),
                histogram: u64s(&r["histogram"]),
            },
        )
    })
    .collect()
}

/// The same, recomputed straight from the one-minute `windows`.
async fn recomputed_from_minutes(
    mesh: &TestController,
) -> std::collections::BTreeMap<String, Rollup> {
    mesh.sql(
        "SELECT source, destination, toString(family) AS family, toString(protocol) AS protocol,
                toInt64(toUnixTimestamp(toStartOfHour(window_start))) AS hour_start,
                count() AS windows, sum(sent) AS sent, sum(answered) AS answered,
                sumForEach(histogram) AS histogram
         FROM windows FINAL
         GROUP BY source, destination, family, protocol, hour_start",
    )
    .await
    .into_iter()
    .map(|r| {
        (
            format!(
                "{}>{} {} {} {}",
                r["source"].as_str().unwrap(),
                r["destination"].as_str().unwrap(),
                r["family"].as_str().unwrap(),
                r["protocol"].as_str().unwrap(),
                r["hour_start"]
            ),
            Rollup {
                windows: r["windows"].as_u64().unwrap(),
                sent: r["sent"].as_u64().unwrap(),
                answered: r["answered"].as_u64().unwrap(),
                histogram: u64s(&r["histogram"]),
            },
        )
    })
    .collect()
}

fn icmp(p: PairWindow) -> PairWindow {
    p.with(Family::Ipv4, Protocol::Icmp)
}

#[tokio::test]
async fn hourly_rollups_merge_histograms_and_match_the_one_minute_windows() {
    let w = recent_window_start();
    let h = hour_of(w) - 3 * HOUR;
    let agents = FakeAgents::default();
    let mesh =
        TestController::start_over(&["ams", "fra"], ManualClock::at(shown_from(w)), &agents).await;

    // ams -> fra over the whole hour: 30 minutes of 10 Pings at 20 ms, then
    // 30 minutes of 11 at 50 ms, and 2 lost in the last minute. Merged,
    // 330 of 630 answered Pings are at 50 ms, so the hour's p50 is 50 ms
    // (an average of the minutes' p50s would be about 35 ms).
    for m in 0..60 {
        let pair = if m < 30 {
            answered("fra", &times(10, 20.0))
        } else if m < 59 {
            answered("fra", &times(11, 50.0))
        } else {
            with_lost(answered("fra", &times(11, 50.0)), 2)
        };
        agents.finish(window("ams", h + m * 60, vec![pair]));
    }
    // fra -> ams over ICMP, only the first 5 minutes: 10 Pings at 7 ms each.
    for m in 0..5 {
        agents.finish(window(
            "fra",
            h + m * 60,
            vec![icmp(answered("ams", &times(10, 7.0)))],
        ));
    }
    mesh.collect().await;

    let got = rollups(&mesh).await;
    let tcp = &got[&format!("ams>fra ipv4 tcp {h}")];
    assert_eq!(
        (tcp.windows, tcp.sent, tcp.answered),
        (60, 632, 630),
        "{tcp:?}"
    );
    assert_eq!(p50_ms(&tcp.histogram), Some(49.677));
    let ic = &got[&format!("fra>ams ipv4 icmp {h}")];
    assert_eq!((ic.windows, ic.sent, ic.answered), (5, 50, 50));
    assert_eq!(p50_ms(&ic.histogram), Some(6.994));
    assert_eq!(got, recomputed_from_minutes(&mesh).await);

    // Ten more minutes of that hour arrive late (e.g. after an outage), at
    // 40 ms: the rollup is redone. 100 of 150 Pings are now at 40 ms.
    let late: Vec<_> = (5..15)
        .map(|m| {
            window(
                "fra",
                h + m * 60,
                vec![icmp(answered("ams", &times(10, 40.0)))],
            )
        })
        .collect();
    mesh.transport
        .serve("fra", export_stream(&late, &(h + 14 * 60).to_string()));
    mesh.collect().await;

    let got = rollups(&mesh).await;
    let ic = &got[&format!("fra>ams ipv4 icmp {h}")];
    assert_eq!((ic.windows, ic.sent, ic.answered), (15, 150, 150));
    assert_eq!(p50_ms(&ic.histogram), Some(39.953));
    assert_eq!(got, recomputed_from_minutes(&mesh).await);
}

/// Each Pair's Baseline for the Window at `ws`, recomputed from one-minute
/// Windows only: the p50 of their histograms merged over the trailing 7
/// days. Keyed by "src>dst".
async fn minute_baselines(
    mesh: &TestController,
    ws: i64,
    family: &str,
    protocol: &str,
) -> std::collections::BTreeMap<String, f64> {
    mesh.sql(&format!(
        "SELECT source, destination, sumForEach(histogram) AS histogram FROM windows FINAL
         WHERE family = '{family}' AND protocol = '{protocol}' AND answered > 0
           AND window_start >= toDateTime({from}, 'UTC') AND window_start < toDateTime({ws}, 'UTC')
         GROUP BY source, destination",
        from = ws - 7 * DAY,
    ))
    .await
    .into_iter()
    .filter_map(|r| {
        let key = format!(
            "{}>{}",
            r["source"].as_str().unwrap(),
            r["destination"].as_str().unwrap()
        );
        Some((key, p50_ms(&u64s(&r["histogram"]))?))
    })
    .collect()
}

/// The `baseline_ms` of every measured cell of the Matrix, keyed by "src>dst".
fn matrix_baselines(m: &Value) -> std::collections::BTreeMap<String, f64> {
    let mut out = std::collections::BTreeMap::new();
    for row in m["rows"].as_array().unwrap() {
        for c in row["cells"].as_array().unwrap() {
            if let Some(b) = c["baseline_ms"].as_f64() {
                out.insert(
                    format!("{}>{}", row["source"], c["destination"]).replace('"', ""),
                    b,
                );
            }
        }
    }
    out
}

async fn assert_baselines_match_minutes(mesh: &TestController, ws: i64) {
    for (family, protocol) in [("ipv4", "tcp"), ("ipv6", "icmp")] {
        let m = mesh
            .get_json(&format!(
                "/api/matrix?family={family}&protocol={protocol}&window={ws}"
            ))
            .await;
        assert_eq!(m["window_start"], ws);
        assert_eq!(
            matrix_baselines(&m),
            minute_baselines(mesh, ws, family, protocol).await,
            "{family} {protocol} at {ws}"
        );
    }
}

#[tokio::test]
async fn the_baseline_read_through_hourly_rollups_equals_the_one_minute_baseline() {
    // The current Window w0 starts on the hour. The sweep below asks for
    // the eleven Windows ws = w0 - 1 h + k * 6 min (k = 0..=10), so the
    // start of each 7-day Baseline (ws - 7 d) moves through the hour E and
    // its end through the hour N: those hours are partly in the span and
    // must not be taken whole.
    let w0 = hour_of(recent_window_start());
    let n = w0 - HOUR;
    let e = n - 7 * DAY;
    let mid = w0 - 3 * DAY - 5 * HOUR;
    let agents = FakeAgents::default();
    let mesh =
        TestController::start_over(&["ams", "fra"], ManualClock::at(shown_from(w0)), &agents).await;
    let v6icmp = |p: PairWindow| p.with(Family::Ipv6, Protocol::Icmp);

    // ams -> fra, IPv4 TCP:
    // - hours E - 1 h and E: 3 Pings at 100 ms every minute;
    // - one middle hour: 150 Pings at 20 ms (the first 50 minutes, 3 each);
    // - hour N: 2 Pings at 30 ms every minute.
    // fra -> ams: unanswered for the middle hour, 50 ms in hours E and N.
    // IPv6 ICMP, ams -> fra: 1 Ping at 40 ms every minute of E and N, and
    // 7 ms during the middle hour.
    for m in 0..60 {
        let t = m * 60;
        agents.finish(window(
            "ams",
            e - HOUR + t,
            vec![answered("fra", &times(3, 100.0))],
        ));
        agents.finish(window(
            "ams",
            e + t,
            vec![
                answered("fra", &times(3, 100.0)),
                v6icmp(answered("fra", &[40.0])),
            ],
        ));
        let mut middle = vec![v6icmp(answered("fra", &[7.0]))];
        if m < 50 {
            middle.push(answered("fra", &times(3, 20.0)));
        }
        agents.finish(window("ams", mid + t, middle));
        agents.finish(window("fra", mid + t, vec![unanswered("ams", 10)]));
        agents.finish(window("fra", e + t, vec![answered("ams", &[50.0])]));
    }
    // Every Window of the sweep (hour N and w0 itself) has both Probes'
    // Pairs, so every cell shows its Baseline.
    for m in 0..=60 {
        let t = m * 60;
        agents.finish(window(
            "ams",
            n + t,
            vec![
                answered("fra", &times(2, 30.0)),
                v6icmp(answered("fra", &[40.0])),
            ],
        ));
        agents.finish(window("fra", n + t, vec![answered("ams", &[50.0])]));
    }
    // One round rolls up a week at most, so after the first one hour N is
    // not rolled up yet: Baselines read it from one-minute Windows.
    mesh.collect().await;
    let at = |k: i64| n + k * 360;
    assert!(
        !rollups(&mesh)
            .await
            .contains_key(&format!("ams>fra ipv4 tcp {n}"))
    );
    for k in [0, 10] {
        assert_baselines_match_minutes(&mesh, at(k)).await;
    }
    for _ in 0..2 {
        mesh.collect().await;
    }
    let rolled = rollups(&mesh).await;
    for hour in [e - HOUR, e, mid, n] {
        assert!(
            rolled.contains_key(&format!("ams>fra ipv4 tcp {hour}")),
            "hour {hour} is rolled up: {:?}",
            rolled.keys()
        );
    }

    // Hand-worked: in span k, 180 - 18k Pings at 100 ms, 150 at 20 ms and
    // 12k at 30 ms. k = 0: the p50 is at 100 ms; k = 1 and 2: 30 ms
    // (rank 162 of 324, rank 159 of 318); k = 5: 20 ms (rank 150 of 300).
    let tcp_at = |m: &Value| cell(m, "ams", "fra")["baseline_ms"].as_f64().unwrap();
    let m0 = mesh
        .get_json(&format!("/api/matrix?window={}", at(0)))
        .await;
    assert!(tcp_at(&m0) > 95.0, "{}", tcp_at(&m0));
    for (k, want) in [(1, 30.28), (2, 30.28), (5, 19.978)] {
        let m = mesh
            .get_json(&format!("/api/matrix?window={}", at(k)))
            .await;
        assert_eq!(tcp_at(&m), want, "k = {k}");
    }

    for k in 0..=10 {
        assert_baselines_match_minutes(&mesh, at(k)).await;
    }

    // 200 more Pings at 100 ms arrive late in the middle hour, after it was
    // rolled up: the Baselines still agree.
    let late: Vec<_> = (50..60)
        .map(|m| {
            window(
                "ams",
                mid + m * 60,
                vec![
                    answered("fra", &times(20, 100.0)),
                    v6icmp(answered("fra", &[7.0])),
                ],
            )
        })
        .collect();
    mesh.transport
        .serve("ams", export_stream(&late, &w0.to_string()));
    mesh.collect().await;
    for k in [0, 3, 7, 10] {
        assert_baselines_match_minutes(&mesh, at(k)).await;
    }
    let m = mesh
        .get_json(&format!("/api/matrix?window={}", at(5)))
        .await;
    assert!(tcp_at(&m) > 95.0, "the late Pings count: {}", tcp_at(&m));
}

#[tokio::test]
async fn one_minute_data_is_kept_90_days_and_hourly_rollups_2_years() {
    let w = recent_window_start();
    let agents = FakeAgents::default();
    let mesh =
        TestController::start_over(&["ams", "fra"], ManualClock::at(shown_from(w)), &agents).await;
    let old = w - 91 * DAY;
    let kept = w - 89 * DAY;
    agents.finish(window("ams", old, vec![answered("fra", &[20.0])]));
    agents.finish(window("ams", kept, vec![answered("fra", &[20.0])]));
    agents.finish(window("ams", w, vec![answered("fra", &[20.0])]));
    mesh.collect().await;

    // A Window older than 90 days is not kept: that Window reads as Stale.
    let m = mesh.get_json(&format!("/api/matrix?window={old}")).await;
    assert_eq!(cell(&m, "ams", "fra")["state"], "stale");
    let m = mesh.get_json(&format!("/api/matrix?window={kept}")).await;
    assert_eq!(cell(&m, "ams", "fra")["state"], "healthy");
    assert!(
        rollups(&mesh)
            .await
            .contains_key(&format!("ams>fra ipv4 tcp {}", hour_of(kept)))
    );

    // The tables' TTLs, as an operator would check them.
    let ttl = |table: &'static str| {
        let mesh = &mesh;
        async move {
            let rows = mesh
                .sql(&format!(
                    "SELECT engine_full FROM system.tables
                     WHERE database = currentDatabase() AND name = '{table}'"
                ))
                .await;
            rows.first()
                .map(|r| r["engine_full"].as_str().unwrap().to_string())
        }
    };
    for table in ["windows", "received_windows"] {
        let engine = ttl(table)
            .await
            .unwrap_or_else(|| panic!("no table {table}"));
        assert!(
            engine.contains("TTL window_start + toIntervalDay(90)"),
            "{table}: {engine}"
        );
    }
    let engine = ttl("windows_hourly").await.expect("windows_hourly exists");
    assert!(
        engine.contains("TTL hour_start + toIntervalYear(2)"),
        "windows_hourly: {engine}"
    );
    // Lost Pings and Probe health keep 90 days too.
    for table in ["lost_pings", "probe_health"] {
        let engine = ttl(table)
            .await
            .unwrap_or_else(|| panic!("no table {table}"));
        assert!(engine.contains("toIntervalDay(90)"), "{table}: {engine}");
    }
}
