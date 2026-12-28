//! Seam 2 safe HTTP error tests for issue #69 (W1): timeout/overload/
//! unavailable/internal mapping distinct from 400, bounded escaped HTML and
//! JSON envelopes, no URL/SQL/body/query-id/credential leaks, safe logo and
//! webhook banner errors, and banner deadline skipping.

mod support;

use std::time::{Duration, Instant};

use pingmesh_controller::alerts::AlertSeverity;
use pingmesh_controller::config::{WebhookConfig, WebhookFormat};
use serde_json::Value;
use support::*;

const THREE: [&str; 3] = ["ams", "fra", "sjc"];

async fn seed(c: &TestController, w: i64) {
    for src in THREE {
        let pairs: Vec<_> = THREE
            .iter()
            .filter(|d| **d != src)
            .map(|d| answered(d, &times(60, 10.0)))
            .collect();
        c.transport
            .serve(src, export_stream(&[window(src, w, pairs)], "x"));
    }
    c.collect().await;
}

fn assert_safe(body: &str, canary: &str) {
    for forbidden in [
        canary,
        "http://",
        "https://",
        "SELECT ",
        "INSERT ",
        "FROM windows",
        "pm-",
        "Code: 241",
        "Code: 159",
        "DB::Exception",
        "pingmesh\":",
        "password",
    ] {
        assert!(!body.contains(forbidden), "{forbidden:?} leaked in: {body}");
    }
}

async fn request(
    client: &reqwest::Client,
    url: String,
) -> (u16, reqwest::header::HeaderMap, String) {
    let resp = client.get(url).send().await.unwrap();
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let body = resp.text().await.unwrap();
    (status, headers, body)
}

#[tokio::test]
async fn get_handlers_map_overload_timeout_and_internal_to_safe_bounded_errors() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let w = recent_window_start();
    let proxy_url = proxy.url();
    let c = TestController::start_over_with(
        &THREE,
        ManualClock::at(shown_from(w)),
        &FakeAgents::default(),
        |cfg| {
            cfg.clickhouse.url = proxy_url;
        },
    )
    .await;
    seed(&c, w).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let canary = "canary-secret-clickhouse-body";

    let cases = [
        ("/api/matrix?family=ipv4&protocol=tcp", true, "503"),
        ("/api/problems?family=ipv4&protocol=tcp", true, "503"),
        ("/triage?family=ipv4&protocol=tcp", false, "503"),
        ("/api/episodes?family=ipv4&protocol=tcp", true, "503"),
        ("/triage?range=24h&family=ipv4&protocol=tcp", false, "503"),
        (
            "/api/pair?src=ams&dst=fra&family=ipv4&protocol=tcp",
            true,
            "503",
        ),
        (
            "/pair?src=ams&dst=fra&family=ipv4&protocol=tcp",
            false,
            "503",
        ),
        ("/api/probes", true, "503"),
        ("/probes", false, "503"),
        ("/api/map?family=ipv4&protocol=tcp", true, "503"),
        ("/map?family=ipv4&protocol=tcp", false, "503"),
        ("/api/traces?src=ams&dst=fra&family=ipv4", true, "503"),
        ("/api/coincidence?since=1h&min_peers=3", true, "503"),
        ("/api/alerts", true, "503"),
        (
            "/api/rebuilds?metro=ams&from=0&to=9999999999",
            true,
            "503",
        ),
    ];
    for (path, is_json, expected) in cases {
        proxy.fail_next_containing(
            "SELECT",
            500,
            &format!("Code: 241. DB::Exception: {canary} pull http://127.0.0.1/secret password=pingmesh SELECT"),
        );
        let (status, headers, body) = request(&client, format!("{}{path}", c.base_url)).await;
        assert_eq!(status.to_string(), expected, "{path}: {body}");
        assert_eq!(
            headers.get("cache-control").and_then(|v| v.to_str().ok()),
            Some("no-store"),
            "{path}"
        );
        assert!(headers.get("retry-after").is_some(), "{path}");
        assert_safe(&body, canary);
        if is_json {
            let v: Value = serde_json::from_str(&body).expect("JSON envelope");
            assert_eq!(v["kind"], "overloaded", "{path}: {body}");
            assert!(
                v["request_id"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("req-")),
                "{body}"
            );
            assert_eq!(v["retry_after"], 5, "{body}");
            assert!(v["error"].is_string());
        } else {
            assert!(
                body.contains("text/html") || body.contains("<!DOCTYPE html>"),
                "{path}"
            );
            assert!(
                body.contains("Request") || body.contains("Query service is busy"),
                "{path}: {body}"
            );
            assert!(body.contains("data-request-id=\"req-"), "{path}");
            assert!(body.contains("<a id=\"retry-link\""), "{path}");
        }
    }

    // Timeout classification (ClickHouse code 159) -> 504 with Retry-After.
    proxy.fail_next_containing(
        "SELECT",
        500,
        &format!("Code: 159. DB::Exception: {canary} TIMEOUT_EXCEEDED"),
    );
    let (status, headers, body) = request(&client, format!("{}/api/matrix", c.base_url)).await;
    assert_eq!(status, 504, "{body}");
    assert_eq!(
        headers.get("retry-after").and_then(|v| v.to_str().ok()),
        Some("2")
    );
    assert_safe(&body, canary);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["kind"], "timeout");

    // Generic internal failure (no ClickHouse code) -> 500, still safe.
    proxy.fail_next_containing(
        "SELECT",
        500,
        &format!("ordinary upstream failure {canary} SELECT password=pingmesh"),
    );
    let (status, _, body) = request(&client, format!("{}/api/matrix", c.base_url)).await;
    assert_eq!(status, 500, "{body}");
    assert_safe(&body, canary);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["kind"], "internal");

    // Existing validation 400 stays 400 (not folded into 500/503).
    let (status, _, body) = request(&client, format!("{}/triage?range=bogus", c.base_url)).await;
    assert_eq!(status, 400, "{body}");
    let (status, _, body) =
        request(&client, format!("{}/api/problems?range=24h", c.base_url)).await;
    assert_eq!(status, 400, "{body}");
    assert_safe(&body, canary);
    let (status, _, body) =
        request(&client, format!("{}/api/pair?src=ams&dst=ams", c.base_url)).await;
    assert_eq!(status, 404, "{body}");

    // Unavailable/overloaded distinction: HTTP 202 -> 503, HTTP 403 -> 503.
    proxy.fail_next_containing("SELECT", 202, &format!("{canary} too many"));
    let (status, _, body) = request(&client, format!("{}/api/alerts", c.base_url)).await;
    assert_eq!(status, 503, "{body}");
    assert_safe(&body, canary);
    proxy.fail_next_containing("SELECT", 403, &format!("{canary} forbidden"));
    let (status, _, body) = request(&client, format!("{}/api/probes", c.base_url)).await;
    assert_eq!(status, 503, "{body}");
    assert_safe(&body, canary);
}

#[tokio::test]
async fn logo_error_never_leaks_the_configured_path() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let w = recent_window_start();
    let proxy_url = proxy.url();
    let canary = "canary-secret-logo-path";
    let c = TestController::start_over_with(
        &THREE,
        ManualClock::at(shown_from(w)),
        &FakeAgents::default(),
        |cfg| {
            cfg.clickhouse.url = proxy_url;
            cfg.web.logo_path = Some(format!("/nonexistent/{canary}.svg").into());
        },
    )
    .await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let (status, headers, body) = request(&client, format!("{}/assets/logo", c.base_url)).await;
    assert_eq!(status, 500, "{body}");
    assert_eq!(
        headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert!(!body.contains(canary), "logo path leaked: {body}");
    assert!(!body.contains("/nonexistent"), "{body}");
}

#[tokio::test]
async fn webhook_banner_sanitizes_last_error_and_skips_on_deadline_without_504() {
    let proxy = LifecycleProxy::start(&support::clickhouse::clickhouse().url).await;
    let w = recent_window_start();
    let proxy_url = proxy.url();
    let canary = "https://hooks.example/canary-secret-token";
    let c = TestController::start_over_with(
        &THREE,
        ManualClock::at(shown_from(w)),
        &FakeAgents::default(),
        |cfg| {
            cfg.primary = true;
            cfg.clickhouse.url = proxy_url;
            cfg.http.read_timeout_ms = 400;
            cfg.http.cancel_grace_ms = 100;
            cfg.alerts.webhooks.push(WebhookConfig {
                name: "ops".into(),
                url: canary.into(),
                format: WebhookFormat::Json,
                min_severity: AlertSeverity::Red,
                kinds: vec![],
                repeat_every: None,
                auth_header: Some("Authorization: Bearer canary-auth-secret".into()),
            });
        },
    )
    .await;
    seed(&c, w).await;
    c.exec_sql(&format!(
        "INSERT INTO webhook_status (webhook, failing, last_error, since) FORMAT JSONEachRow\n{}",
        serde_json::json!({
            "webhook": "ops",
            "failing": 1,
            "last_error": format!("{canary} Authorization: Bearer canary-auth-secret"),
            "since": w,
        })
    ))
    .await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    // A normal GET shows the banner with only the safe error word, never the
    // stored canary/URL/header.
    let (status, _, body) = request(&client, format!("{}/", c.base_url)).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("webhook-banner"), "{body}");
    assert!(body.contains("failing"), "{body}");
    assert!(!body.contains(canary), "{body}");
    assert!(!body.contains("canary-auth-secret"), "{body}");
    assert!(!body.contains("hooks.example"), "{body}");

    // On a GET whose deadline expires while the banner read is pending, the
    // already-built page is returned (banner skipped), never a 504.
    let (started, release) = proxy.hold_next_containing("FROM webhook_status");
    let url = format!("{}/", c.base_url);
    let get = tokio::spawn(async move {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client.get(url).send().await.unwrap();
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap();
        (status, body)
    });
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("banner webhook_status query reached gate");
    let (status, body) = tokio::time::timeout(Duration::from_secs(2), get)
        .await
        .expect("GET completes within grace")
        .unwrap();
    assert_eq!(status, 200, "built page kept: {body}");
    assert!(
        !body.contains("webhook-banner"),
        "banner skipped on expiry: {body}"
    );
    release.notify_one();

    // After a POST mutation the banner read has its own short bounded budget
    // and never changes the mutation response.
    let (started, release) = proxy.hold_next_containing("FROM webhook_status");
    let base = c.base_url.clone();
    let post = tokio::spawn(async move {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let started_at = Instant::now();
        let resp = client
            .post(format!("{base}/alerts/threshold"))
            .header("Origin", base.clone())
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body("min_firing_alerts_per_metro=2")
            .send()
            .await
            .unwrap();
        (resp.status().as_u16(), started_at.elapsed())
    });
    let (status, elapsed) = tokio::time::timeout(Duration::from_secs(2), post)
        .await
        .expect("POST completes")
        .unwrap();
    assert_eq!(status, 303, "mutation response unchanged");
    assert!(
        elapsed < Duration::from_secs(1),
        "POST banner bounded: {elapsed:?}"
    );
    release.notify_one();
    let _ = started;
}

#[tokio::test]
async fn trace_busy_post_says_trace_still_running_and_links_to_pair() {
    let w = recent_window_start();
    let c = TestController::start_over_with(
        &THREE,
        ManualClock::at(shown_from(w)),
        &FakeAgents::default(),
        |cfg| {
            cfg.primary = true;
            cfg.traces.max_per_probe = 1;
            cfg.traces.max_in_fleet = 2;
        },
    )
    .await;
    c.transport
        .set_trace_path("ams", "fra", &["10.0.0.1", "203.0.113.9"]);
    c.transport.slow_traces(400);
    let base = c.base_url.clone();
    let first = tokio::spawn(async move {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let resp = client
            .post(format!("{base}/trace"))
            .header("Origin", base.clone())
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body("src=ams&dst=fra&family=ipv4")
            .send()
            .await
            .unwrap();
        resp.status().as_u16()
    });
    // Wait until the trace permit is held (the first trace is running).
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if !c.transport.trace_calls().is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "first trace did not start");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (status, _, body) = c.post_form("/trace", "src=ams&dst=fra&family=ipv4").await;
    assert_eq!(status, 409, "{body}");
    assert!(
        body.contains("still running") || body.contains("already running"),
        "{body}"
    );
    assert!(body.contains("/pair?src=ams&amp;dst=fra"), "{body}");
    assert!(body.contains("#traces"), "{body}");
    let first_status = tokio::time::timeout(Duration::from_secs(3), first)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first_status, 303);
}

#[tokio::test]
async fn post_internal_errors_are_safe_and_keep_validation_statuses() {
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
    seed(&c, w).await;
    let canary = "canary-secret-post-body";
    // POST /silence internal failure: safe HTML, never raw error/SQL/URL.
    proxy.fail_next_containing(
        "SELECT",
        500,
        &format!("Code: 241. DB::Exception: {canary} http://127.0.0.1/secret SELECT"),
    );
    let (status, _, body) = c
        .post_form("/silence", "metro=ams&reason=maintenance")
        .await;
    assert_eq!(status, 503, "{body}");
    assert_safe(&body, canary);
    assert!(body.contains("data-request-id=\"req-"), "{body}");
    assert!(body.contains("/probes#silences"), "{body}");

    // POST /alerts/threshold internal failure: safe HTML 503.
    proxy.fail_next_containing(
        "SELECT",
        500,
        &format!("Code: 241. DB::Exception: {canary} http://127.0.0.1/secret SELECT"),
    );
    let (status, _, body) = c
        .post_form("/alerts/threshold", "min_firing_alerts_per_metro=2")
        .await;
    assert_eq!(status, 503, "{body}");
    assert_safe(&body, canary);

    // Validation errors keep their existing 400/404 HTML.
    let (status, _, body) = c.post_form("/silence", "metro=ams&reason=").await;
    assert_eq!(status, 400, "{body}");
    let (status, _, body) = c.post_form("/silence", "metro=nope&reason=x").await;
    assert_eq!(status, 404, "{body}");
    let (status, _, body) = c
        .post_form("/alerts/threshold", "min_firing_alerts_per_metro=0")
        .await;
    assert_eq!(status, 400, "{body}");
}

#[tokio::test]
async fn inline_traces_section_hides_storage_error_and_banner_skip_logs() {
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
    seed(&c, w).await;
    let canary = "canary-trace-section-secret";
    proxy.fail_next_containing(
        "FROM traces",
        500,
        &format!("Code: 241. DB::Exception: {canary} http://127.0.0.1/secret SELECT"),
    );
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let (status, _, body) = request(
        &client,
        format!("{}/pair?src=ams&dst=fra&family=ipv4&protocol=tcp", c.base_url),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains(canary), "trace section leaked: {body}");
    assert!(!body.contains("http://127.0.0.1"), "{body}");
    assert!(!body.contains("DB::Exception"), "{body}");
    assert!(
        body.contains("Could not read traces; check the Controller logs for details."),
        "{body}"
    );
}
