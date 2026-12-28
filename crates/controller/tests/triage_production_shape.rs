//! Production-shaped Triage fixture: goldens and deterministic cost counters
//! for issue #69. The fixture and helpers live in
//! `tests/support/triage_production.rs`; this file is handed unchanged to the
//! acceptance suite.

mod support;

use serde_json::Value;
use std::path::PathBuf;

use support::triage_production::*;

fn golden_path(kind: FixtureKind, anchor: Anchor, variant: &str, ext: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/goldens")
        .join(format!(
            "{}_{}_{}.{ext}",
            kind.name(),
            anchor.name(),
            variant
        ))
}

async fn assert_or_update_golden(path: &PathBuf, actual: &str) {
    if std::env::var_os("PINGMESH_UPDATE_GOLDENS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(path).unwrap_or_else(|e| {
        panic!(
            "missing golden {}: {e} (run with PINGMESH_UPDATE_GOLDENS=1)",
            path.display()
        )
    });
    if expected != actual {
        let first = expected
            .lines()
            .zip(actual.lines())
            .position(|(a, b)| a != b)
            .unwrap_or_else(|| expected.lines().count().min(actual.lines().count()));
        panic!(
            "golden {} differs at line {first}:\nexpected: {}\nactual:   {}\n(expected {} bytes, actual {} bytes)",
            path.display(),
            expected.lines().nth(first).unwrap_or("<eof>"),
            actual.lines().nth(first).unwrap_or("<eof>"),
            expected.len(),
            actual.len()
        );
    }
}

/// Both reads (`narrowed` and the `?read=every-pair` oracle) equal the
/// committed goldens at both anchors for every fixture; HTML matches too.
/// Goldens are captured once from unmodified `54d1aaf` and normalised only
/// for relative time.
#[tokio::test]
async fn production_shape_goldens_cover_both_anchors_and_fixtures() {
    let hour0 = wall_hour();
    for kind in FixtureKind::ALL {
        let fixture = ProductionFixture::seed_at(kind, Anchor::Aligned, hour0).await;
        fixture.optimize_final().await;
        // Aligned anchor from the freshly seeded fixture.
        let json_narrowed = fixture.normalize_json(&fixture.get_json("/api/episodes").await);
        let text = serde_json::to_string_pretty(&json_narrowed).unwrap() + "\n";
        assert_or_update_golden(
            &golden_path(kind, Anchor::Aligned, "narrowed", "json"),
            &text,
        )
        .await;
        let json_every =
            fixture.normalize_json(&fixture.get_json("/api/episodes?read=every-pair").await);
        let text = serde_json::to_string_pretty(&json_every).unwrap() + "\n";
        assert_or_update_golden(
            &golden_path(kind, Anchor::Aligned, "every_pair", "json"),
            &text,
        )
        .await;
        let html = fixture.normalize_html(
            &fixture
                .get_html("/triage?family=ipv4&protocol=tcp&range=24h")
                .await,
        );
        assert_or_update_golden(
            &golden_path(kind, Anchor::Aligned, "narrowed", "html"),
            &html,
        )
        .await;

        // Mid-hour anchor on the same database, fresh Controller/cache.
        let mid = fixture.restart_at(Anchor::MidHour).await;
        let json_narrowed = mid.normalize_json(&mid.get_json("/api/episodes").await);
        let text = serde_json::to_string_pretty(&json_narrowed).unwrap() + "\n";
        assert_or_update_golden(
            &golden_path(kind, Anchor::MidHour, "narrowed", "json"),
            &text,
        )
        .await;
        let json_every = mid.normalize_json(&mid.get_json("/api/episodes?read=every-pair").await);
        let text = serde_json::to_string_pretty(&json_every).unwrap() + "\n";
        assert_or_update_golden(
            &golden_path(kind, Anchor::MidHour, "every_pair", "json"),
            &text,
        )
        .await;
        let html = mid.normalize_html(
            &mid.get_html("/triage?family=ipv4&protocol=tcp&range=24h")
                .await,
        );
        assert_or_update_golden(
            &golden_path(kind, Anchor::MidHour, "narrowed", "html"),
            &html,
        )
        .await;
    }
}

/// The full-Pair `span_select` path (used for Rebuild/no-baseline Pairs)
/// reads sparse packed histograms, not dense 468-count arrays, and its
/// result volume is bounded. Runs on the Rebuild fixture because that sends
/// every Pair touching the rebuilt Probe through `CandidateHours::All`.
/// The fixture has three non-zero buckets per row: dense is ~1.9 kB/row,
/// sparse is well below the 256 bytes/row ceiling.
#[tokio::test]
async fn production_shape_rebuild_span_read_is_sparse_and_bounded() {
    let hour0 = wall_hour();
    let fixture = ProductionFixture::seed_at(FixtureKind::Rebuild, Anchor::Aligned, hour0).await;
    fixture.optimize_final().await;

    let marker = fixture.controller.fixture_log_marker().await;
    let (us, status, bytes, body) = timed_get(&fixture.controller, "/api/episodes").await;
    assert_eq!(status, 200, "cold /api/episodes returned {status}: {body}");
    let value: Value = serde_json::from_str(&body)
        .unwrap_or_else(|e| panic!("body is not JSON ({e}): {}", &body[..body.len().min(500)]));
    assert!(value["count"].as_u64().unwrap_or(0) > 0, "incomplete model");
    assert!(bytes > 1000, "response body was {bytes} bytes");
    let rows = fixture.controller.fixture_query_log(&marker).await;

    let span_rows: Vec<&QueryLogRow> = rows
        .iter()
        .filter(|r| {
            let q = &r.query;
            q.contains("FROM windows FINAL")
                && q.contains("(source, destination) IN")
                && q.contains("answered > 0, histogram")
                && !q.contains("toUnixTimestamp(toStartOfHour(window_start))")
        })
        .collect();
    assert!(
        !span_rows.is_empty(),
        "the Rebuild fixture did not exercise the full-span path: {} queries",
        rows.len()
    );
    let total_rows: u64 = span_rows.iter().map(|r| r.result_rows).sum();
    let total_bytes: u64 = span_rows.iter().map(|r| r.result_bytes).sum();
    println!(
        "rebuild cold /api/episodes: {:.1} ms, span_queries={} rows={} result={:.2}MB ({:.1} bytes/row)",
        us as f64 / 1000.0,
        span_rows.len(),
        total_rows,
        total_bytes as f64 / 1e6,
        total_bytes as f64 / total_rows.max(1) as f64,
    );
    for r in &span_rows {
        assert!(
            r.query.contains("AS hist_len") && r.query.contains("AS nonzero"),
            "full-span query did not project sparse hist_len/nonzero: {}",
            r.query
        );
        assert!(
            !r.query.contains("AS histogram"),
            "full-span query still projects dense AS histogram: {}",
            r.query
        );
        assert!(
            r.result_rows > 0,
            "full-span query returned no rows: {}",
            r.query
        );
        assert!(
            r.result_bytes <= r.result_rows * 256,
            "full-span query returned {} bytes for {} rows ({:.1} bytes/row, ceiling 256): {}",
            r.result_bytes,
            r.result_rows,
            r.result_bytes as f64 / r.result_rows as f64,
            r.query
        );
    }
}

/// Deterministic red/green cost gate on the production-shaped dense fixture
/// at both anchors. Every counter comes from ClickHouse's own
/// `system.query_log` (NetworkSendBytes/result_bytes) and the Controller's
/// response, so it does not depend on the noisy wall clock of a shared
/// laptop/container host.
///
/// Frozen from the v0.16.2 (`54d1aaf`) baseline on this production-shaped
/// fixture (33 Probes / 1,056 Pairs, 750 candidate Pairs, 4,500 Episodes):
/// the red run on unmodified `54d1aaf` measured **1,785.1 MB** aligned /
/// **1,826.4 MB** mid-hour of ClickHouse response bytes for one cold
/// `/api/episodes`, a 96.4 MB screening response (97.2 MB result bytes),
/// 138.7 MB chunk-hourly responses and 1,537.4 MB chunk-minute responses,
/// with 24 queries still carrying the old-day counts-only union branch.
/// The fixed tree measures 66.0 MB aligned / 68.6 MB mid-hour on the
/// integrated branch after the sparse RowBinary histogram decoder (screening
/// 4.0 MB net / 2.4 MB result, chunk hourly 3.0 MB, chunk minute 43-44 MB,
/// no tagged old-day branch). With the day read no longer computing the
/// shown Window's Matrix it measures 70-71 queries and 2 baseline-merge data
/// queries (the first pass's eight-day U and the second pass's trailing
/// seven days), so the ceilings below are far under the red run and hold
/// with headroom on the fixed tree.
#[tokio::test]
async fn production_shape_cost_counters_are_bounded() {
    let hour0 = wall_hour();
    let fixture = ProductionFixture::seed_at(FixtureKind::Dense, Anchor::Aligned, hour0).await;
    fixture.optimize_final().await;

    async fn measure(f: &ProductionFixture) -> Vec<QueryLogRow> {
        let marker = f.controller.fixture_log_marker().await;
        let (us, status, bytes, body) = timed_get(&f.controller, "/api/episodes").await;
        assert_eq!(status, 200, "cold /api/episodes returned {status}: {body}");
        let value: Value = serde_json::from_str(&body)
            .unwrap_or_else(|e| panic!("body is not JSON ({e}): {}", &body[..body.len().min(500)]));
        println!(
            "measured cold /api/episodes: {:.1} ms, {bytes} bytes, count={} pairs_read={}",
            us as f64 / 1000.0,
            value["count"],
            value["pairs_read"]
        );
        assert!(value["count"].as_u64().unwrap_or(0) > 0, "incomplete model");
        assert!(bytes > 1000, "response body was {bytes} bytes");
        f.controller.fixture_query_log(&marker).await
    }

    fn net(rows: &[QueryLogRow]) -> u64 {
        rows.iter().map(|r| r.network_send_bytes).sum()
    }

    fn is_screening_hourly(r: &QueryLogRow) -> bool {
        let q = &r.query;
        (q.contains("FROM windows_hourly FINAL") || q.contains("FROM windows_hourly AS h FINAL"))
            && !q.contains("(source, destination) IN")
            && !q.contains("sumForEach")
            && !q.contains("count() AS n")
            && !q.contains("toUnixTimestamp(toStartOfHour(window_start))")
    }

    fn is_chunk_hourly(r: &QueryLogRow) -> bool {
        let q = &r.query;
        (q.contains("FROM windows_hourly FINAL") || q.contains("FROM windows_hourly AS h FINAL"))
            && q.contains("(source, destination) IN")
    }

    fn is_chunk_minute(r: &QueryLogRow) -> bool {
        let q = &r.query;
        q.contains("FROM windows FINAL")
            && q.contains("(source, destination) IN")
            && q.contains("answered > 0, histogram")
            && q.contains("toUnixTimestamp(toStartOfHour(window_start))")
    }

    let aligned_rows = measure(&fixture).await;
    let mid = fixture.restart_at(Anchor::MidHour).await;
    let mid_rows = measure(&mid).await;

    for (anchor, rows) in [("aligned", &aligned_rows), ("mid_hour", &mid_rows)] {
        let total_net = net(rows);
        let screening: Vec<&QueryLogRow> = rows.iter().filter(|r| is_screening_hourly(r)).collect();
        assert!(!screening.is_empty(), "{anchor}: no screening query observed");
        let screening_result_max = screening
            .iter()
            .map(|r| r.result_bytes)
            .max()
            .unwrap_or(0);
        let screening_net_max = screening
            .iter()
            .map(|r| r.network_send_bytes)
            .max()
            .unwrap_or(0);
        let tagged_old: Vec<&QueryLogRow> = rows
            .iter()
            .filter(|r| r.query.contains("emptyArrayUInt64() AS histogram"))
            .collect();
        let chunk_hourly: Vec<&QueryLogRow> =
            rows.iter().filter(|r| is_chunk_hourly(r)).collect();
        let chunk_hourly_net: u64 = chunk_hourly.iter().map(|r| r.network_send_bytes).sum();
        let chunk_minute: Vec<&QueryLogRow> =
            rows.iter().filter(|r| is_chunk_minute(r)).collect();
        let chunk_minute_net: u64 = chunk_minute.iter().map(|r| r.network_send_bytes).sum();
        let screening_min: Vec<&QueryLogRow> = rows
            .iter()
            .filter(|r| r.query.contains("arraySum(arraySlice"))
            .filter(|r| r.query.contains("FROM windows AS w FINAL"))
            .collect();
        let screening_minute_result_max = screening_min
            .iter()
            .map(|r| r.result_bytes)
            .max()
            .unwrap_or(0);

        println!(
            "{anchor}: queries={} total_net={:.1}MB screening_net_max={:.1}MB screening_result_max={:.1}MB \
             chunk_hourly={} ({:.1}MB net) chunk_minute={} ({:.1}MB net) \
             tagged_old={} screening_minute_result_max={:.2}MB",
            rows.len(),
            total_net as f64 / 1e6,
            screening_net_max as f64 / 1e6,
            screening_result_max as f64 / 1e6,
            chunk_hourly.len(),
            chunk_hourly_net as f64 / 1e6,
            chunk_minute.len(),
            chunk_minute_net as f64 / 1e6,
            tagged_old.len(),
            screening_minute_result_max as f64 / 1e6,
        );

        let shown_window_matrix: Vec<&QueryLogRow> = rows
            .iter()
            .filter(|r| {
                let q = &r.query;
                q.contains("SELECT source, destination, sent, answered, histogram FROM windows FINAL")
            })
            .collect();
        let merge_rows: Vec<&QueryLogRow> = rows
            .iter()
            .filter(|r| {
                let q = &r.query;
                q.contains("sumForEach(histogram) AS histogram")
                    && q.contains("GROUP BY source, destination")
            })
            .collect();
        let merge_ms: f64 = merge_rows.iter().map(|r| r.query_duration_ms).sum();
        println!(
            "{anchor}: baseline_merge_queries={} total_merge_ms={merge_ms:.1} queries={}",
            merge_rows.len(),
            rows.len()
        );
        assert!(
            rows.len() <= 90,
            "{anchor}: cold read ran {} ClickHouse queries (ceiling 90)",
            rows.len()
        );
        assert!(
            shown_window_matrix.is_empty(),
            "{anchor}: cold day read still ran {} shown-window Matrix histogram query/queries",
            shown_window_matrix.len()
        );
        assert!(
            merge_rows.len() <= 2,
            "{anchor}: cold read ran {} 7-day baseline merge data queries (ceiling 2)",
            merge_rows.len()
        );
        // Red at 54d1aaf: 1,785.1 MB aligned (screening 96.4 MB, chunk hourly
        // 138.7 MB, chunk minute 1,537.4 MB) on this production-shaped
        // fixture. These ceilings sit far below that and above the green
        // measurement with headroom, so they fail on regression but not noise.
        assert!(
            total_net <= 260_000_000,
            "{anchor}: cold read moved {total_net} bytes from ClickHouse (ceiling 260 MB)"
        );
        assert!(
            screening_result_max <= 8_000_000,
            "{anchor}: screening query result was {screening_result_max} bytes (ceiling 8 MB)"
        );
        assert!(
            screening_net_max <= 16_000_000,
            "{anchor}: screening query response was {screening_net_max} bytes (ceiling 16 MB)"
        );
        assert!(
            tagged_old.is_empty(),
            "{anchor}: {} chunk query/queries still carry the old-day counts-only union branch",
            tagged_old.len()
        );
        assert!(
            !chunk_hourly.is_empty(),
            "{anchor}: no chunk hourly query observed"
        );
        assert!(
            chunk_hourly_net <= 25_000_000,
            "{anchor}: chunk hourly queries moved {chunk_hourly_net} bytes (ceiling 25 MB)"
        );
        assert!(
            !chunk_minute.is_empty(),
            "{anchor}: no chunk minute query observed"
        );
        assert!(
            chunk_minute_net <= 220_000_000,
            "{anchor}: chunk minute queries moved {chunk_minute_net} bytes (ceiling 220 MB)"
        );
        assert!(
            screening_minute_result_max <= 1_000_000,
            "{anchor}: unrolled-hour screening result was {screening_minute_result_max} bytes (ceiling 1 MB)"
        );
    }
}
