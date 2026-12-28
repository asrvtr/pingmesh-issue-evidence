//! Seam 2 lifecycle tests for issue #69 (W1): query ids/deadlines in the
//! request shape, bounded GET deadlines and safe 504s, cancellation/KILL
//! cleanup, structured safe logs, batching, POST exemption and bounded
//! banner/error paths.

mod support;

use std::time::{Duration, Instant};

use pingmesh_controller::query_log;
use pingmesh_export::{PairWindow, Window};
use serde_json::Value;
use support::*;
use tokio::io::AsyncWriteExt;

const THREE: [&str; 3] = ["ams", "fra", "sjc"];

fn pair_ok(dst: &str) -> PairWindow {
    answered(dst, &times(60, 10.0))
}

fn mesh_window(metros: &[&str], src: &str, start: i64) -> Window {
    window(
        src,
        start,
        metros
            .iter()
            .filter(|d| **d != src)
            .map(|d| pair_ok(d))
            .collect(),
    )
}

async fn seed_mesh(c: &TestController, metros: &[&str], start: i64) {
    for src in metros {
        c.transport
            .serve(src, export_stream(&[mesh_window(metros, src, start)], "x"));
    }
    c.collect().await;
}

fn query_param(req: &RecordedRequest, name: &str) -> Option<String> {
    req.query_string().split('&').find_map(|p| {
        let (k, v) = p.split_once('=')?;
        if k == name { Some(v.to_string()) } else { None }
    })
}

fn query_ids(reqs: &[RecordedRequest]) -> Vec<String> {
    reqs.iter()
        .filter_map(|r| query_param(r, "query_id"))
        .collect()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = |b: u8| match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                };
                if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    out.push(hi * 16 + lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The SQL statement of a recorded request: the body for SELECT/DDL/KILL
/// (no body data), or the URL `query` parameter when the body is INSERT data.
fn req_sql(req: &RecordedRequest) -> String {
    if req.body.starts_with("INSERT INTO")
        || req.body.starts_with("SELECT")
        || req.body.starts_with("CREATE")
        || req.body.starts_with("KILL")
    {
        return req.body.clone();
    }
    if let Some(q) = query_param(req, "query") {
        return percent_decode(&q);
    }
    req.body.clone()
}

const LONG_SQL: &str = "SELECT sleep(1) FROM numbers(5) SETTINGS max_block_size=1";
const LONG_SQL_2: &str = "SELECT sleep(1) FROM numbers(2) SETTINGS max_block_size=1";

fn request_id_of_query_id(qid: &str) -> String {
    let rest = qid.strip_prefix("pm-").expect("pm- prefix");
    rest.rsplit_once('-')
        .map(|(rid, _)| rid)
        .unwrap()
        .to_string()
}

async fn direct_ch(sql: &str) -> String {
    let ch = support::clickhouse::clickhouse();
    let resp = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
        .post(&ch.url)
        .header("X-ClickHouse-User", support::clickhouse::USER)
        .header("X-ClickHouse-Key", support::clickhouse::PASSWORD)
        .body(sql.to_string())
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let text = resp.text().await.unwrap();
    assert!(status.is_success(), "{sql}: {status}: {text}");
    text
}

async fn active_processes(query_id: &str) -> u64 {
    let out = direct_ch(&format!(
        "SELECT count() FROM system.processes WHERE query_id = '{query_id}'"
    ))
    .await;
    out.trim().parse().unwrap_or(0)
}

async fn wait_process_gone(query_id: &str, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    loop {
        if active_processes(query_id).await == 0 {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

async fn wait_for<F, Fut>(mut f: F, within: Duration) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + within;
    loop {
        if f().await {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

fn events_for(request_id: &str) -> Vec<Value> {
    query_log::captured_events()
        .into_iter()
        .filter(|e| e["request_id"] == request_id)
        .collect()
}

// ---------------------------------------------------------------- request shape

#[tokio::test]
async fn every_category_carries_generated_id_server_deadline_and_budget() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let w = recent_window_start();
    let proxy_url = proxy.url();
    let c = TestController::start_over_with(
        &THREE,
        ManualClock::at(shown_from(w)),
        &FakeAgents::default(),
        |cfg| {
            cfg.clickhouse.url = proxy_url;
            cfg.clickhouse.read_timeout_ms = 7_000;
            cfg.clickhouse.write_timeout_ms = 5_000;
            cfg.clickhouse.ddl_timeout_ms = 9_000;
            cfg.http.read_timeout_ms = 7_000;
        },
    )
    .await;
    // Startup DDL carries the DDL budget, no read cancel flag.
    let startup = proxy.recorded();
    let ddl = startup
        .iter()
        .find(|r| r.sql().trim_start().starts_with("CREATE TABLE"))
        .expect("startup DDL recorded");
    assert!(
        query_param(ddl, "query_id").is_some(),
        "{}",
        ddl.path_and_query
    );
    assert!(!ddl.query_string().contains("readonly="));
    assert!(
        !ddl.query_string()
            .contains("cancel_http_readonly_queries_on_client_close")
    );
    let ddl_max: f64 = query_param(ddl, "max_execution_time")
        .expect("DDL max_execution_time")
        .parse()
        .unwrap();
    assert!((8.0..=9.0).contains(&ddl_max), "DDL budget {ddl_max}");
    assert_eq!(
        query_param(ddl, "timeout_overflow_mode").as_deref(),
        Some("throw")
    );

    // A write uses the write budget and no read cancel flag.
    for src in THREE {
        c.transport.serve(
            src,
            export_stream(
                &[
                    mesh_window(&THREE, src, w - 120),
                    mesh_window(&THREE, src, w),
                ],
                "x",
            ),
        );
    }
    proxy.clear_recorded();
    c.collect().await;
    let write_reqs = proxy.recorded();
    let ins = write_reqs
        .iter()
        .find(|r| req_sql(r).starts_with("INSERT INTO windows ("))
        .expect("insert windows recorded");
    assert!(!ins.query_string().contains("readonly="));
    assert!(
        !ins.query_string()
            .contains("cancel_http_readonly_queries_on_client_close")
    );
    let write_max: f64 = query_param(ins, "max_execution_time")
        .expect("write max_execution_time")
        .parse()
        .unwrap();
    assert!((4.0..=5.0).contains(&write_max), "write budget {write_max}");
    let qid = query_param(ins, "query_id").unwrap();
    assert!(qid.starts_with("pm-bg-"), "collector query id {qid}");

    // A read uses the interactive read budget, read-only cancel shape and a
    // generated request query id.
    proxy.clear_recorded();
    let (_, _) = c.get_text("/api/matrix").await;
    let read_reqs = proxy.recorded();
    let sel = read_reqs
        .iter()
        .find(|r| r.sql().contains("FROM windows"))
        .expect("windows SELECT recorded");
    let qid = query_param(sel, "query_id").expect("read query_id");
    assert!(qid.starts_with("pm-req-"), "read query id {qid}");
    assert!(
        qid.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    );
    assert_eq!(query_param(sel, "readonly").as_deref(), Some("2"));
    assert_eq!(
        query_param(sel, "cancel_http_readonly_queries_on_client_close").as_deref(),
        Some("1")
    );
    assert_eq!(
        query_param(sel, "timeout_overflow_mode").as_deref(),
        Some("throw")
    );
    let read_max: f64 = query_param(sel, "max_execution_time")
        .expect("read max_execution_time")
        .parse()
        .unwrap();
    assert!(read_max > 6.0 && read_max <= 7.0, "read budget {read_max}");
}

// ---------------------------------------------------------------- deadlines and safe errors

#[tokio::test]
async fn triage_day_deadline_returns_safe_504_kills_query_and_does_not_cache() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let w = recent_window_start();
    let proxy_url = proxy.url();
    let c = TestController::start_over_with(
        &THREE,
        ManualClock::at(shown_from(w)),
        &FakeAgents::default(),
        |cfg| {
            cfg.clickhouse.url = proxy_url;
            cfg.triage.day_timeout_ms = 600;
            cfg.http.cancel_grace_ms = 100;
            cfg.http.read_timeout_ms = 1_500;
            cfg.clickhouse.cancel_timeout_ms = 1_500;
        },
    )
    .await;
    seed_mesh(&c, &THREE, w).await;
    proxy.clear_recorded();
    proxy.rewrite_and_strip_next_containing("FROM windows", LONG_SQL);
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let started = Instant::now();
    let resp = client
        .get(format!(
            "{}/api/episodes?family=ipv4&protocol=tcp",
            c.base_url
        ))
        .send()
        .await
        .unwrap();
    let elapsed = started.elapsed();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp.text().await.unwrap();
    assert_eq!(status.as_u16(), 504, "{body}");
    assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
    assert_eq!(
        headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert!(headers.get("retry-after").is_some());
    let json: Value = serde_json::from_str(&body).expect("JSON 504 envelope");
    let request_id = json["request_id"].as_str().expect("request_id").to_string();
    assert!(request_id.starts_with("req-"), "{request_id}");
    assert!(json["retry_after"].is_number());
    for forbidden in [
        "sleep",
        "http://",
        "SELECT",
        "pm-",
        "ClickHouse",
        "canary",
        "pingmesh\":",
    ] {
        assert!(!body.contains(forbidden), "{forbidden} leaked in {body}");
    }
    // The timed-out query was killed by exact generated id, and the server
    // process is gone within a short bounded poll.
    let recorded = proxy.recorded();
    let kill = recorded
        .iter()
        .find(|r| r.sql().starts_with("KILL QUERY WHERE query_id IN ("))
        .expect("KILL cleanup recorded");
    assert!(!kill.sql().contains("WHERE 1"), "{}", kill.sql());
    let timed_qid = events_for(&request_id)
        .iter()
        .find_map(|e| {
            (e["event"] == "query_timeout")
                .then(|| e["query_id"].as_str().map(str::to_string))
                .flatten()
        })
        .expect("timed-out query id");
    assert!(
        kill.sql().contains(&format!("'{timed_qid}'")),
        "{}",
        kill.sql()
    );
    assert!(
        wait_process_gone(&timed_qid, Duration::from_secs(2)).await,
        "orphan query {timed_qid} remained"
    );
    // Structured safe logs: query timeout, http request 504, cancel outcome
    // and kill outcome, with no SQL/URL/body/query-id leak in error messages.
    let events = events_for(&request_id);
    assert!(
        events.iter().any(|e| e["event"] == "query_timeout"
            && e["query_id"] == timed_qid.as_str()
            && e["outcome"] == "timeout"
            && e["route"] == "/api/episodes"
            && e["operation"] == "episodes_day"
            && e["params"]["family"] == "ipv4"
            && e["params"]["protocol"] == "tcp"),
        "{events:#?}"
    );
    assert!(
        events.iter().any(|e| e["event"] == "http_request"
            && e["route"] == "/api/episodes"
            && e["status"] == 504),
        "{events:#?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e["event"] == "cancel_outcome" && e["reason"] == "deadline"),
        "{events:#?}"
    );
    let kill_events = query_log::captured_events();
    assert!(
        kill_events
            .iter()
            .any(|e| e["event"] == "kill_outcome" && e["outcome"] == "ok"),
        "kill outcome logged"
    );
    // HTML page: safe escaped themed 504 with the retry link and request id.
    // Run before any successful day read so no cached Episodes answer serves
    // the page without touching ClickHouse.
    proxy.rewrite_and_strip_next_containing("FROM windows", LONG_SQL);
    let resp = client
        .get(format!(
            "{}/triage?range=24h&family=ipv4&protocol=tcp",
            c.base_url
        ))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp.text().await.unwrap();
    assert_eq!(status.as_u16(), 504, "{body}");
    assert_eq!(
        headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert!(body.contains("Request timed out"), "{body}");
    assert!(body.contains("req-"), "{body}");
    assert!(body.contains("Try again"), "{body}");
    assert!(body.contains("href=\"/triage?"), "{body}");
    assert!(
        body.contains("family=ipv4") && body.contains("protocol=tcp") && body.contains("range=24h"),
        "{body}"
    );
    for forbidden in ["sleep", "http://", "SELECT", "pm-", "ClickHouse", "canary"] {
        assert!(!body.contains(forbidden), "{forbidden} leaked in {body}");
    }
    // Errors are never cached: a fresh request succeeds.
    let resp = client
        .get(format!(
            "{}/api/episodes?family=ipv4&protocol=tcp",
            c.base_url
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
}

#[tokio::test]
async fn every_pair_read_has_its_own_longer_timeout_budget() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let w = recent_window_start();
    let proxy_url = proxy.url();
    let c = TestController::start_over_with(
        &THREE,
        ManualClock::at(shown_from(w)),
        &FakeAgents::default(),
        |cfg| {
            cfg.clickhouse.url = proxy_url;
            cfg.triage.day_timeout_ms = 400;
            cfg.triage.every_pair_timeout_ms = 3_000;
            cfg.http.cancel_grace_ms = 100;
            cfg.http.read_timeout_ms = 1_000;
        },
    )
    .await;
    seed_mesh(&c, &THREE, w).await;
    proxy.clear_recorded();
    let (started, release) = proxy.hold_next_containing("FROM windows");
    let url = format!(
        "{}/api/episodes?family=ipv4&protocol=tcp&read=every-pair",
        c.base_url
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(6))
        .build()
        .unwrap();
    let get = tokio::spawn(async move {
        let resp = client.get(url).send().await.unwrap();
        (resp.status().as_u16(), resp.text().await.unwrap())
    });
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("every-pair read reached the gate");
    // Hold longer than the narrowed day deadline (400 ms), shorter than the
    // every-pair budget (3000 ms).
    tokio::time::sleep(Duration::from_millis(800)).await;
    release.notify_one();
    let (status, body) = tokio::time::timeout(Duration::from_secs(4), get)
        .await
        .expect("request completes")
        .unwrap();
    assert_eq!(status, 200, "{body}");
    // The URL deadline sent with the held query comes from every_pair_timeout_ms.
    let recorded = proxy.recorded();
    let held = recorded
        .iter()
        .find(|r| r.contains("FROM windows"))
        .expect("held query recorded");
    let max: f64 = query_param(held, "max_execution_time")
        .expect("max_execution_time")
        .parse()
        .unwrap();
    assert!(max > 2.0 && max <= 3.0, "every-pair budget {max}");
}

#[tokio::test]
async fn raw_tcp_disconnect_drops_the_read_and_cleans_up_within_2s() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let w = recent_window_start();
    let proxy_url = proxy.url();
    let c = TestController::start_over_with(
        &THREE,
        ManualClock::at(shown_from(w)),
        &FakeAgents::default(),
        |cfg| {
            cfg.clickhouse.url = proxy_url;
            cfg.triage.day_timeout_ms = 25_000;
            cfg.http.read_timeout_ms = 30_000;
            cfg.http.cancel_grace_ms = 150;
            cfg.clickhouse.cancel_timeout_ms = 1_500;
        },
    )
    .await;
    seed_mesh(&c, &THREE, w).await;
    proxy.clear_recorded();
    proxy.rewrite_and_strip_next_containing("FROM windows", LONG_SQL);
    let addr = c.base_url.strip_prefix("http://").unwrap().to_string();
    let mut sock = tokio::net::TcpStream::connect(&addr).await.unwrap();
    sock.write_all(
        b"GET /api/episodes?family=ipv4&protocol=tcp HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    // Wait for the rewritten query to be recorded (and thus running in CH).
    let recorded_ok = wait_for(
        || async { proxy.recorded().iter().any(|r| r.contains("FROM windows")) },
        Duration::from_secs(2),
    )
    .await;
    assert!(recorded_ok, "read query reached ClickHouse");
    let recorded = proxy.recorded();
    let q = recorded
        .iter()
        .find(|r| r.contains("FROM windows"))
        .unwrap();
    let qid = query_param(q, "query_id").expect("query id");
    let request_id = request_id_of_query_id(&qid);
    // Close the raw TCP socket without reading a response.
    drop(sock);
    assert!(
        wait_process_gone(&qid, Duration::from_secs(2)).await,
        "query {qid} still running after client disconnect"
    );
    let has_log = wait_for(
        || async {
            events_for(&request_id)
                .iter()
                .any(|e| e["event"] == "client_disconnected" && e["route"] == "/api/episodes")
        },
        Duration::from_secs(2),
    )
    .await;
    assert!(has_log, "client_disconnected log missing");
    let log = events_for(&request_id);
    let dis = log
        .iter()
        .find(|e| e["event"] == "client_disconnected")
        .unwrap();
    assert_eq!(dis["origin"], "http_get");
    let line = dis.to_string();
    assert!(!line.contains("SELECT") && !line.contains("http://") && !line.contains("sleep"));
}

#[tokio::test]
async fn forced_kill_fallback_kills_only_the_exact_query_and_keeps_unrelated() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let w = recent_window_start();
    let proxy_url = proxy.url();
    let c = TestController::start_over_with(
        &THREE,
        ManualClock::at(shown_from(w)),
        &FakeAgents::default(),
        |cfg| {
            cfg.clickhouse.url = proxy_url;
            cfg.triage.day_timeout_ms = 500;
            cfg.http.cancel_grace_ms = 100;
            cfg.http.read_timeout_ms = 1_000;
            cfg.clickhouse.cancel_timeout_ms = 1_500;
        },
    )
    .await;
    seed_mesh(&c, &THREE, w).await;
    // An unrelated long query on the same ClickHouse server must survive.
    let unrelated = "pm-unrelated-canary-1";
    let ch_url = support::clickhouse::clickhouse().url;
    let unrelated_task = {
        let url = format!("{ch_url}/?query_id={unrelated}&timeout_overflow_mode=throw");
        tokio::spawn(async move {
            let _ = reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .post(url)
                .header("X-ClickHouse-User", support::clickhouse::USER)
                .header("X-ClickHouse-Key", support::clickhouse::PASSWORD)
                .body("SELECT sleep(1) FROM numbers(4) SETTINGS max_block_size=1")
                .send()
                .await;
        })
    };
    assert!(
        wait_for(
            || async { active_processes(unrelated).await > 0 },
            Duration::from_secs(2)
        )
        .await,
        "unrelated query running"
    );
    proxy.clear_recorded();
    proxy.rewrite_and_strip_next_containing("FROM windows", LONG_SQL);
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(4))
        .build()
        .unwrap();
    let resp = client
        .get(format!(
            "{}/api/episodes?family=ipv4&protocol=tcp",
            c.base_url
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 504);
    let _ = resp.text().await;
    let recorded = proxy.recorded();
    let q = recorded
        .iter()
        .find(|r| r.contains("FROM windows"))
        .expect("rewritten query recorded");
    let qid = query_param(q, "query_id").unwrap();
    let kills: Vec<&RecordedRequest> = recorded
        .iter()
        .filter(|r| r.sql().starts_with("KILL QUERY WHERE query_id IN ("))
        .collect();
    assert!(!kills.is_empty(), "KILL fallback recorded");
    for k in &kills {
        assert!(k.sql().contains(&format!("'{qid}'")), "{}", k.sql());
        assert!(
            !k.sql().contains(unrelated),
            "unrelated query killed: {}",
            k.sql()
        );
        assert!(!k.sql().contains("WHERE 1"), "{}", k.sql());
        let kqid = query_param(k, "query_id").expect("KILL has its own query_id");
        assert!(
            kqid.starts_with("pm-kill-") && kqid.contains("-bg-"),
            "KILL query id {kqid}"
        );
        let kmax: f64 = query_param(k, "max_execution_time")
            .expect("KILL has its own deadline")
            .parse()
            .unwrap();
        assert!(kmax > 0.0 && kmax <= 1.5, "KILL cancel budget {kmax}");
        assert_eq!(
            query_param(k, "timeout_overflow_mode").as_deref(),
            Some("throw")
        );
        assert!(!k.query_string().contains("readonly="));
    }
    assert!(
        wait_process_gone(&qid, Duration::from_secs(2)).await,
        "target did not die"
    );
    assert!(
        active_processes(unrelated).await > 0,
        "unrelated query was affected"
    );
    // Clean up the unrelated test query.
    let _ = direct_ch(&format!("KILL QUERY WHERE query_id = '{unrelated}' SYNC")).await;
    let _ = tokio::time::timeout(Duration::from_secs(1), unrelated_task).await;
}

#[tokio::test]
async fn kill_worker_rechecks_code_785_after_delayed_registration() {
    // A KILL that runs before the read has registered in ClickHouse gets
    // code 785 (not running). The original read can then start right after
    // that 785; the worker must issue one bounded exact-ID recheck within
    // cancel_timeout_ms before declaring 785 benign, and the victim must
    // leave system.processes without any manual cleanup in the test.
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let w = recent_window_start();
    let proxy_url = proxy.url();
    let c = TestController::start_over_with(
        &THREE,
        ManualClock::at(shown_from(w)),
        &FakeAgents::default(),
        |cfg| {
            cfg.clickhouse.url = proxy_url;
            cfg.triage.day_timeout_ms = 350;
            cfg.http.cancel_grace_ms = 100;
            cfg.http.read_timeout_ms = 1_000;
            cfg.clickhouse.cancel_timeout_ms = 1_500;
        },
    )
    .await;
    seed_mesh(&c, &THREE, w).await;
    proxy.clear_recorded();
    // Hold the original read before forwarding (so it has not registered in
    // ClickHouse yet) and strip its server deadline/cancel flags.
    let long = "SELECT sleep(2) FROM numbers(5) SETTINGS max_block_size=1";
    let (held, release) = proxy.hold_and_strip_next_containing("FROM windows", long);
    let first_kill_fired = proxy.fail_next_containing_with_notify(
        "KILL QUERY WHERE query_id IN (",
        500,
        "Code: 785. DB::Exception: query is not running",
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let get = tokio::spawn(async move {
        let resp = client
            .get(format!(
                "{}/api/episodes?family=ipv4&protocol=tcp",
                c.base_url
            ))
            .send()
            .await
            .unwrap();
        (resp.status().as_u16(), resp.text().await.unwrap())
    });
    tokio::time::timeout(Duration::from_secs(2), held.notified())
        .await
        .expect("original read reached the hold");
    let recorded = proxy.recorded();
    let q = recorded
        .iter()
        .find(|r| r.contains("FROM windows"))
        .expect("held read recorded");
    let qid = query_param(q, "query_id").expect("generated query id");
    let rid = request_id_of_query_id(&qid);
    // Wait for the deadline KILL to run while the read is still held (so
    // ClickHouse answers the first KILL with 785), then let the read start.
    tokio::time::timeout(Duration::from_secs(2), first_kill_fired.notified())
        .await
        .expect("first KILL returned 785");
    release.notify_one();
    // The second, exact-ID recheck must kill the delayed registration and
    // log the actual KILL outcome.
    let killed_logged = wait_for(
        || async {
            events_for(&rid).iter().any(|e| {
                e["event"] == "kill_outcome"
                    && e["query_id"] == qid.as_str()
                    && e["outcome"] == "ok"
            })
        },
        Duration::from_secs(3),
    )
    .await;
    assert!(
        killed_logged,
        "delayed-registration victim was not KILLed: {:#?}",
        events_for(&rid)
    );
    assert!(
        wait_process_gone(&qid, Duration::from_secs(2)).await,
        "victim {qid} remained after delayed registration (no manual cleanup)"
    );
    let (status, body) = tokio::time::timeout(Duration::from_secs(3), get)
        .await
        .expect("request completes")
        .expect("GET task");
    assert_eq!(status, 504, "{body}");
    let recorded = proxy.recorded();
    let kills: Vec<&RecordedRequest> = recorded
        .iter()
        .filter(|r| r.sql().starts_with("KILL QUERY WHERE query_id IN ("))
        .collect();
    assert!(
        kills.len() >= 2,
        "expected the 785 recheck KILL, got {}: {kills:#?}",
        kills.len()
    );
    for k in &kills {
        assert!(k.sql().contains(&format!("'{qid}'")), "{}", k.sql());
        assert!(
            query_param(k, "query_id")
                .is_some_and(|id| id.starts_with("pm-kill-")),
            "KILL has its own generated query id"
        );
    }
    let log_ok = wait_for(
        || async {
            let events = events_for(&rid);
            let dropped = events.iter().any(|e| {
                e["event"] == "query_cancel"
                    && e["query_id"] == qid.as_str()
                    && e["outcome"] == "dropped"
                    && e["route"] == "/api/episodes"
                    && e["operation"] == "episodes_day"
            });
            let killed = events.iter().any(|e| {
                e["event"] == "kill_outcome"
                    && e["query_id"] == qid.as_str()
                    && e["outcome"] == "ok"
                    && e["route"] == "/api/episodes"
                    && e["operation"] == "episodes_day"
            });
            dropped && killed
        },
        Duration::from_secs(2),
    )
    .await;
    assert!(log_ok, "victim cancel/KILL outcome not logged: {:#?}", events_for(&rid));
}

#[tokio::test]
async fn kill_worker_logs_403_394_and_202_kill_rejection_outcomes() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let w = recent_window_start();
    let proxy_url = proxy.url();
    let c = TestController::start_over_with(
        &THREE,
        ManualClock::at(shown_from(w)),
        &FakeAgents::default(),
        |cfg| {
            cfg.clickhouse.url = proxy_url;
            cfg.triage.day_timeout_ms = 350;
            cfg.http.cancel_grace_ms = 100;
            cfg.http.read_timeout_ms = 1_000;
            cfg.clickhouse.cancel_timeout_ms = 1_000;
        },
    )
    .await;
    seed_mesh(&c, &THREE, w).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    for (status, body, expected) in [
        (500u16, "Code: 403. DB::Exception: KILL denied", "forbidden"),
        (500, "Code: 394. DB::Exception: already cancelled", "already_finished"),
        (202, "Code: 202. DB::Exception: too many simultaneous queries", "overloaded"),
    ] {
        proxy.clear_recorded();
        proxy.rewrite_and_strip_next_containing("FROM windows", LONG_SQL_2);
        proxy.fail_next_containing("KILL QUERY WHERE query_id IN (", status, body);
        let resp = client
            .get(format!(
                "{}/api/episodes?family=ipv4&protocol=tcp",
                c.base_url
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 504);
        let body_text = resp.text().await.unwrap();
        let json: Value = serde_json::from_str(&body_text).expect("safe JSON 504");
        let rid = json["request_id"].as_str().unwrap().to_string();
        assert!(
            wait_for(
                || async {
                    events_for(&rid)
                        .iter()
                        .any(|e| e["event"] == "kill_outcome" && e["outcome"] == expected)
                },
                Duration::from_secs(2),
            )
            .await,
            "expected kill outcome {expected} for HTTP {status} {body}"
        );
        // Clean up any rewritten long read query still running (not the
        // KILL batch's own id, which is already finished). Earlier fast
        // day-read queries for the same request may already have finished,
        // so a KILL for them can legitimately answer NOTHING_TO_KILL.
        let qids: Vec<String> = query_ids(&proxy.recorded())
            .into_iter()
            .filter(|qid| qid.starts_with("pm-req-"))
            .collect();
        for qid in qids {
            if active_processes(&qid).await > 0 {
                let ch = support::clickhouse::clickhouse();
                let _ = reqwest::Client::builder()
                    .no_proxy()
                    .timeout(Duration::from_secs(10))
                    .build()
                    .unwrap()
                    .post(&ch.url)
                    .header("X-ClickHouse-User", support::clickhouse::USER)
                    .header("X-ClickHouse-Key", support::clickhouse::PASSWORD)
                    .body(format!("KILL QUERY WHERE query_id = '{qid}' SYNC"))
                    .send()
                    .await;
            }
        }
    }
}

// ---------------------------------------------------------------- POST exemption and batching

#[tokio::test]
async fn post_reads_use_clickhouse_read_budget_not_http_read_timeout() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let w = recent_window_start();
    let proxy_url = proxy.url();
    let c = TestController::start_over_with(
        &THREE,
        ManualClock::at(shown_from(w)),
        &FakeAgents::default(),
        |cfg| {
            cfg.primary = true;
            cfg.clickhouse.url = proxy_url;
            cfg.http.read_timeout_ms = 200;
            cfg.clickhouse.read_timeout_ms = 3_000;
            cfg.clickhouse.write_timeout_ms = 3_000;
        },
    )
    .await;
    proxy.clear_recorded();
    let (started, release) = proxy.hold_next_containing("FROM alert_settings");
    let base = c.base_url.clone();
    let post = tokio::spawn(async move {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let resp = client
            .post(format!("{base}/alerts/threshold"))
            .header("Origin", base.clone())
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body("min_firing_alerts_per_metro=2")
            .send()
            .await
            .unwrap();
        resp.status().as_u16()
    });
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("POST read reached gate");
    tokio::time::sleep(Duration::from_millis(700)).await;
    release.notify_one();
    let status = tokio::time::timeout(Duration::from_secs(3), post)
        .await
        .expect("POST completes")
        .unwrap();
    assert_eq!(status, 303);
    let recorded = proxy.recorded();
    let sel = recorded
        .iter()
        .find(|r| r.contains("FROM alert_settings"))
        .expect("threshold read recorded");
    let max: f64 = query_param(sel, "max_execution_time")
        .unwrap()
        .parse()
        .unwrap();
    assert!(max > 2.0 && max <= 3.0, "POST read budget {max}");
    let ins = recorded
        .iter()
        .find(|r| req_sql(r).contains("INSERT INTO alert_settings"))
        .expect("threshold write recorded");
    assert!(!ins.query_string().contains("readonly="));
    assert!(
        !ins.query_string()
            .contains("cancel_http_readonly_queries_on_client_close")
    );
    let wmax: f64 = query_param(ins, "max_execution_time")
        .unwrap()
        .parse()
        .unwrap();
    assert!(wmax > 2.0 && wmax <= 3.0, "write budget {wmax}");
    let rows = c
        .sql("SELECT min_firing_alerts_per_metro FROM alert_settings FINAL WHERE id = 1")
        .await;
    assert_eq!(rows[0]["min_firing_alerts_per_metro"], 2);
}

#[tokio::test]
async fn raw_tcp_post_disconnect_does_not_kill_the_write_and_logs() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let w = recent_window_start();
    let proxy_url = proxy.url();
    let c = TestController::start_over_with(
        &THREE,
        ManualClock::at(shown_from(w)),
        &FakeAgents::default(),
        |cfg| {
            cfg.primary = true;
            cfg.clickhouse.url = proxy_url;
        },
    )
    .await;
    proxy.clear_recorded();
    let (started, release) = proxy.hold_next_containing("INSERT INTO alert_settings");
    let addr = c.base_url.strip_prefix("http://").unwrap().to_string();
    let origin = c.base_url.clone();
    let body = "min_firing_alerts_per_metro=3";
    let req = format!(
        "POST /alerts/threshold HTTP/1.1\r\nHost: {addr}\r\nOrigin: {origin}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut sock = tokio::net::TcpStream::connect(&addr).await.unwrap();
    sock.write_all(req.as_bytes()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("POST write reached gate");
    let recorded = proxy.recorded();
    let write_qid = recorded
        .iter()
        .find(|r| req_sql(r).contains("INSERT INTO alert_settings"))
        .and_then(|r| query_param(r, "query_id"))
        .expect("write query id");
    let request_id = request_id_of_query_id(&write_qid);
    drop(sock);
    release.notify_one();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let after = proxy.recorded();
    assert!(
        !after.iter().any(|r| r.sql().starts_with("KILL QUERY")),
        "a write guard drop must never KILL"
    );
    let has_log = wait_for(
        || async {
            events_for(&request_id)
                .iter()
                .any(|e| e["event"] == "client_disconnected" && e["route"] == "/alerts/threshold")
        },
        Duration::from_secs(1),
    )
    .await;
    assert!(has_log, "client_disconnected log for POST missing");
}

#[tokio::test]
async fn insert_windows_error_invalidates_cache_and_retry_is_idempotent() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let w = recent_window_start();
    let proxy_url = proxy.url();
    let c = TestController::start_over_with(
        &THREE,
        ManualClock::at(shown_from(w)),
        &FakeAgents::default(),
        |cfg| {
            cfg.clickhouse.url = proxy_url;
            cfg.clickhouse.write_timeout_ms = 4_000;
            cfg.http.read_timeout_ms = 5_000;
        },
    )
    .await;
    // Warm a cached view first.
    c.get_text("/api/matrix").await;
    let before = c.controller.cache_stats().invalidations;
    proxy.clear_recorded();
    proxy.fail_next_containing(
        "\"source\":\"fra\"",
        500,
        "Code: 241. DB::Exception: canary-overload",
    );
    seed_mesh(&c, &THREE, w).await;
    let invalidated_after_error = c.controller.cache_stats().invalidations;
    assert!(
        invalidated_after_error > before,
        "failed insert must invalidate cached views"
    );
    let recorded = proxy.recorded();
    let inserts: Vec<&RecordedRequest> = recorded
        .iter()
        .filter(|r| req_sql(r).starts_with("INSERT INTO windows ("))
        .collect();
    assert!(!inserts.is_empty(), "insert recorded");
    for ins in &inserts {
        assert!(!ins.query_string().contains("readonly="));
        assert!(
            !ins.query_string()
                .contains("cancel_http_readonly_queries_on_client_close")
        );
        let max: f64 = query_param(ins, "max_execution_time")
            .unwrap()
            .parse()
            .unwrap();
        assert!(max > 3.0 && max <= 4.0, "write budget {max}");
    }
    // A retry succeeds and the ReplacingMergeTree keeps one row per key.
    seed_mesh(&c, &THREE, w).await;
    let count = c
        .sql(&format!(
            "SELECT count() AS n FROM windows FINAL WHERE window_start = toDateTime({w}, 'UTC')"
        ))
        .await;
    assert_eq!(count[0]["n"], 6, "retry is idempotent: {count:?}");
}

// ---------------------------------------------------------------- structured log safety

#[tokio::test]
async fn structured_logs_are_always_on_safe_and_allowlisted() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let w = recent_window_start();
    let proxy_url = proxy.url();
    let c = TestController::start_over_with(
        &THREE,
        ManualClock::at(shown_from(w)),
        &FakeAgents::default(),
        |cfg| {
            cfg.http.server_timing = false;
            cfg.clickhouse.url = proxy_url;
        },
    )
    .await;
    seed_mesh(&c, &THREE, w).await;
    let resp = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!(
            "{}/api/matrix?family=ipv4&protocol=tcp&secret_canary=do-not-log",
            c.base_url
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let body = resp.text().await.unwrap();
    assert!(!body.contains("secret_canary"));
    let events = query_log::captured_events();
    let req_event = events
        .iter()
        .find(|e| {
            e["event"] == "http_request"
                && e["route"] == "/api/matrix"
                && e["params"]["family"] == "ipv4"
                && e["params"]["protocol"] == "tcp"
        })
        .expect("always-on http_request even with server_timing off");
    assert_eq!(req_event["origin"], "http_get");
    assert!(req_event["params"].get("secret_canary").is_none());
    let dumped = serde_json::to_string(&events).unwrap();
    for canary in [
        "do-not-log",
        "SELECT source",
        "FROM windows",
        "host.docker.internal",
        "pingmesh\":",
    ] {
        assert!(
            !dumped.contains(canary),
            "{canary} leaked in logs: {dumped}"
        );
    }
    assert!(events.iter().any(|e| {
        e["event"] == "http_request"
            && e["request_id"]
                .as_str()
                .is_some_and(|s| s.starts_with("req-"))
    }));
}

// ---------------------------------------------------------------- spawned chunk scope

async fn seed_nine(c: &TestController, metros: &[&str], w: i64) {
    for src in metros {
        c.transport
            .serve(src, export_stream(&[mesh_window(metros, src, w)], "x"));
    }
    c.collect().await;
}

#[tokio::test]
async fn spawned_chunk_tasks_inherit_request_scope_even_with_timing_off() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let w = recent_window_start();
    let proxy_url = proxy.url();
    let metros = [
        "ams", "fra", "sjc", "lhr", "nrt", "syd", "sin", "ord", "dfw",
    ];
    let c = TestController::start_over_with(
        &metros,
        ManualClock::at(shown_from(w)),
        &FakeAgents::default(),
        |cfg| {
            cfg.http.server_timing = false;
            cfg.clickhouse.url = proxy_url;
            cfg.triage.every_pair_timeout_ms = 5_000;
            cfg.http.read_timeout_ms = 5_000;
        },
    )
    .await;
    seed_nine(&c, &metros, w).await;
    proxy.clear_recorded();
    let resp = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(8))
        .build()
        .unwrap()
        .get(format!(
            "{}/api/episodes?family=ipv4&protocol=tcp&read=every-pair",
            c.base_url
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let _ = resp.text().await.unwrap();
    let recorded = proxy.recorded();
    let chunk_reqs: Vec<&RecordedRequest> = recorded
        .iter()
        .filter(|r| r.body.contains("IN {pairs:Array(Tuple(String, String))}"))
        .collect();
    assert!(
        chunk_reqs.len() >= 2,
        "9 Probes / 72 Pairs must split into multiple chunk queries: {}",
        chunk_reqs.len()
    );
    let rid = request_id_of_query_id(&query_param(chunk_reqs[0], "query_id").unwrap());
    assert!(rid.starts_with("req-"), "{rid}");
    for req in &chunk_reqs {
        let qid = query_param(req, "query_id").expect("chunk query_id");
        assert_eq!(
            request_id_of_query_id(&qid),
            rid,
            "same request scope: {qid}"
        );
        assert_eq!(query_param(req, "readonly").as_deref(), Some("2"));
        assert_eq!(
            query_param(req, "cancel_http_readonly_queries_on_client_close").as_deref(),
            Some("1")
        );
        assert!(query_param(req, "max_execution_time").is_some());
    }
}

#[tokio::test]
async fn chunk_timeout_cancels_kills_and_logs_all_sibling_queries() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let w = recent_window_start();
    let proxy_url = proxy.url();
    let metros = [
        "ams", "fra", "sjc", "lhr", "nrt", "syd", "sin", "ord", "dfw",
    ];
    let c = TestController::start_over_with(
        &metros,
        ManualClock::at(shown_from(w)),
        &FakeAgents::default(),
        |cfg| {
            cfg.http.server_timing = false;
            cfg.clickhouse.url = proxy_url;
            cfg.triage.every_pair_timeout_ms = 700;
            cfg.http.cancel_grace_ms = 100;
            cfg.http.read_timeout_ms = 1_500;
            cfg.clickhouse.cancel_timeout_ms = 1_500;
        },
    )
    .await;
    seed_nine(&c, &metros, w).await;
    proxy.clear_recorded();
    // Rewrite every chunk query to a long stripped query so all siblings are
    // still running in ClickHouse when the deadline fires.
    for _ in 0..4 {
        proxy
            .rewrite_and_strip_next_containing("IN {pairs:Array(Tuple(String, String))}", LONG_SQL);
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let started_at = Instant::now();
    let resp = client
        .get(format!(
            "{}/api/episodes?family=ipv4&protocol=tcp&read=every-pair",
            c.base_url
        ))
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap();
    assert_eq!(status, 504, "{body}");
    assert!(started_at.elapsed() < Duration::from_secs(2));
    let recorded = proxy.recorded();
    let chunk_reqs: Vec<&RecordedRequest> = recorded
        .iter()
        .filter(|r| r.body.contains("IN {pairs:Array(Tuple(String, String))}"))
        .collect();
    assert!(
        chunk_reqs.len() >= 2,
        "expected multiple chunk queries, got {}",
        chunk_reqs.len()
    );
    let rids: std::collections::HashSet<String> = chunk_reqs
        .iter()
        .map(|r| request_id_of_query_id(&query_param(r, "query_id").unwrap()))
        .collect();
    assert_eq!(rids.len(), 1, "all chunks share one request id: {rids:?}");
    let rid = rids.into_iter().next().unwrap();
    let qids: Vec<String> = chunk_reqs
        .iter()
        .map(|r| query_param(r, "query_id").unwrap())
        .collect();
    let kill_text: String = recorded
        .iter()
        .filter(|r| r.sql().starts_with("KILL QUERY WHERE query_id IN ("))
        .map(|r| r.sql().to_string())
        .collect::<Vec<_>>()
        .join("\n");
    for qid in &qids {
        assert!(
            wait_process_gone(qid, Duration::from_secs(2)).await,
            "sibling {qid} still running"
        );
        assert!(
            kill_text.contains(&format!("'{qid}'")),
            "KILL batch must name exact sibling {qid}: {kill_text}"
        );
    }
    // Sibling cancellation is logged with the request id and stage.
    let log_ok = wait_for(
        || async {
            events_for(&rid).iter().any(|e| {
                e["event"] == "cancel_outcome"
                    && e["stage"] == "chunks"
                    && e["siblings_cancelled"].as_u64().unwrap_or(0) >= 1
            })
        },
        Duration::from_secs(2),
    )
    .await;
    assert!(log_ok, "sibling cancellation log missing");
    // No new query with this request id starts after cancellation.
    let count_before = recorded
        .iter()
        .filter(|r| query_param(r, "query_id").is_some_and(|q| request_id_of_query_id(&q) == rid))
        .count();
    tokio::time::sleep(Duration::from_millis(250)).await;
    let count_after = proxy
        .recorded()
        .iter()
        .filter(|r| query_param(r, "query_id").is_some_and(|q| request_id_of_query_id(&q) == rid))
        .count();
    assert_eq!(
        count_before, count_after,
        "no new query may start for the cancelled request"
    );
}

#[tokio::test]
async fn raw_tcp_disconnect_cancels_and_kills_all_sibling_chunks_and_logs_each() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let w = recent_window_start();
    let proxy_url = proxy.url();
    let metros = [
        "ams", "fra", "sjc", "lhr", "nrt", "syd", "sin", "ord", "dfw",
    ];
    let c = TestController::start_over_with(
        &metros,
        ManualClock::at(shown_from(w)),
        &FakeAgents::default(),
        |cfg| {
            cfg.http.server_timing = false;
            cfg.clickhouse.url = proxy_url;
            cfg.triage.every_pair_timeout_ms = 25_000;
            cfg.http.cancel_grace_ms = 150;
            cfg.http.read_timeout_ms = 30_000;
            cfg.clickhouse.cancel_timeout_ms = 1_500;
        },
    )
    .await;
    seed_nine(&c, &metros, w).await;
    proxy.clear_recorded();
    let long = "SELECT sleep(2) FROM numbers(5) SETTINGS max_block_size=1";
    for _ in 0..4 {
        proxy.rewrite_and_strip_next_containing(
            "IN {pairs:Array(Tuple(String, String))}",
            long,
        );
    }
    let addr = c.base_url.strip_prefix("http://").unwrap().to_string();
    let mut sock = tokio::net::TcpStream::connect(&addr).await.unwrap();
    sock.write_all(
        b"GET /api/episodes?family=ipv4&protocol=tcp&read=every-pair HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    let chunk_needle = "IN {pairs:Array(Tuple(String, String))}";
    let chunk_qids = |reqs: &[RecordedRequest]| -> Vec<String> {
        reqs.iter()
            .filter(|r| r.body.contains(chunk_needle))
            .filter_map(|r| query_param(r, "query_id"))
            .collect()
    };
    // Wait until at least two sibling chunk queries are recorded by the
    // proxy, then let all spawned chunks reach ClickHouse and register.
    let recorded_ok = wait_for(
        || async { chunk_qids(&proxy.recorded()).len() >= 2 },
        Duration::from_secs(3),
    )
    .await;
    assert!(recorded_ok, "chunk queries reached the proxy");
    let active_ok = wait_for(
        || async {
            let qids = chunk_qids(&proxy.recorded());
            if qids.len() < 2 {
                return false;
            }
            let mut all_active = true;
            for qid in &qids {
                if active_processes(qid).await == 0 {
                    all_active = false;
                    break;
                }
            }
            all_active
        },
        Duration::from_secs(3),
    )
    .await;
    assert!(active_ok, "sibling chunk queries running in ClickHouse");
    tokio::time::sleep(Duration::from_millis(80)).await;
    let qids = chunk_qids(&proxy.recorded());
    assert!(qids.len() >= 2, "expected sibling chunks: {qids:?}");
    let rid = request_id_of_query_id(&qids[0]);
    // Direct HTTP/1.1 disconnect, no response read.
    drop(sock);
    for qid in &qids {
        assert!(
            wait_process_gone(qid, Duration::from_secs(3)).await,
            "sibling {qid} still running after client disconnect"
        );
    }
    let log_ok = wait_for(
        || async {
            let events = events_for(&rid);
            let disconnected = events.iter().any(|e| {
                e["event"] == "client_disconnected"
                    && e["route"] == "/api/episodes"
                    && e["params"]["family"] == "ipv4"
                    && e["params"]["protocol"] == "tcp"
                    && e["params"]["read"] == "every-pair"
            });
            if !disconnected {
                return false;
            }
            qids.iter().all(|qid| {
                events.iter().any(|e| {
                    e["event"] == "query_cancel"
                        && e["query_id"] == qid.as_str()
                        && e["outcome"] == "dropped"
                        && e["route"] == "/api/episodes"
                        && e["operation"] == "episodes_day"
                        && e["stage"] == "chunks.span_select"
                }) && events.iter().any(|e| {
                    e["event"] == "kill_outcome"
                        && e["query_id"] == qid.as_str()
                        && matches!(
                            e["outcome"].as_str(),
                            Some("ok" | "already_finished")
                        )
                        && e["operation"] == "episodes_day"
                })
            })
        },
        Duration::from_secs(3),
    )
    .await;
    assert!(log_ok, "sibling disconnect logs missing: {:#?}", events_for(&rid));
    // No new query with this request id starts after disconnect.
    let before: std::collections::HashSet<String> = proxy
        .recorded()
        .iter()
        .filter_map(|r| query_param(r, "query_id"))
        .filter(|q| request_id_of_query_id(q) == rid)
        .collect();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let after: Vec<String> = proxy
        .recorded()
        .iter()
        .filter_map(|r| query_param(r, "query_id"))
        .filter(|q| request_id_of_query_id(q) == rid)
        .collect();
    for qid in &after {
        assert!(
            before.contains(qid),
            "new query {qid} started for disconnected request"
        );
    }
}
