//! Per-Metro webhook delivery threshold (global N): Alerts stay visible and
//! stateful below N, their individual webhook notifications wait in the
//! queue, and release once one of the Alert's Metros has N firing Alerts.
//! Also covers the Primary-only UI/POST setting and its persistence.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use pingmesh_controller::config::WebhookFormat;
use scraper::{Html, Selector};
use serde_json::Value;
use support::alerts::{Q, WebhookReceiver, at};
use support::*;
use tokio::sync::Notify;

const PROBES: [&str; 5] = ["ams", "fra", "sjc", "nrt", "syd"];

fn sel(css: &str) -> Selector {
    Selector::parse(css).unwrap()
}

fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn finish_all(agents: &FakeAgents, w0: i64, k: i64, q: &dyn Fn(&str, &str) -> Q, silent: &[&str]) {
    support::alerts::finish_all(agents, &PROBES, w0, k, q, silent);
}

async fn round(c: &TestController, w0: i64, k: i64) {
    c.clock.set(shown_from(at(w0, k)));
    c.collect().await;
}

fn fine(_: &str, _: &str) -> Q {
    Q::Fine
}

fn ids(hooks: &WebhookReceiver) -> Vec<String> {
    hooks.events("ops").into_iter().map(|e| e.0).collect()
}

fn count(rows: &[Value], key: &str) -> i64 {
    rows[0][key]
        .as_i64()
        .unwrap_or_else(|| panic!("{key} not an integer in {rows:?}"))
}

/// A ClickHouse HTTP proxy that holds one `INSERT INTO alert_progress`
/// request until the test releases it. Lets a test stop the evaluator
/// between queueing a new notification and publishing its open Alert.
struct PauseProxy {
    url: String,
    state: Arc<ProxyState>,
    task: tokio::task::JoinHandle<()>,
}

struct ProxyState {
    upstream: String,
    client: reqwest::Client,
    pause_progress: AtomicBool,
    blocked: Notify,
    release: Notify,
}

impl Drop for PauseProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl PauseProxy {
    async fn start(upstream: String) -> Self {
        let state = Arc::new(ProxyState {
            upstream,
            client: reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(60))
                .build()
                .unwrap(),
            pause_progress: AtomicBool::new(false),
            blocked: Notify::new(),
            release: Notify::new(),
        });
        let app = Router::new()
            .route("/", any(proxy_request))
            .route("/{*path}", any(proxy_request))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self { url, state, task }
    }

    /// Hold the next `INSERT INTO alert_progress` and signal when it is held.
    fn pause_next_alert_progress(&self) {
        self.state.pause_progress.store(true, Ordering::SeqCst);
    }

    async fn blocked(&self) {
        self.state.blocked.notified().await;
    }

    fn release(&self) {
        self.state.release.notify_one();
    }
}

async fn proxy_request(State(s): State<Arc<ProxyState>>, req: Request) -> Response {
    let method = req.method().clone();
    let uri = req.uri().to_string();
    let headers = req.headers().clone();
    let body = match axum::body::to_bytes(req.into_body(), 16 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let text = String::from_utf8_lossy(&body);
    let is_alert_progress_insert = text.contains("INSERT INTO alert_progress")
        || (uri.contains("INSERT") && uri.contains("alert_progress"));
    if s.pause_progress.load(Ordering::SeqCst) && is_alert_progress_insert {
        s.pause_progress.store(false, Ordering::SeqCst);
        s.blocked.notify_one();
        s.release.notified().await;
    }
    let method = match reqwest::Method::from_bytes(method.as_str().as_bytes()) {
        Ok(m) => m,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let mut rb = s.client.request(method, format!("{}{uri}", s.upstream));
    for (name, value) in headers.iter() {
        if matches!(
            name.as_str(),
            "host" | "content-length" | "transfer-encoding" | "connection" | "accept-encoding"
        ) {
            continue;
        }
        if let Ok(v) = value.to_str() {
            rb = rb.header(name.as_str(), v);
        }
    }
    let resp = match rb.body(body.to_vec()).send().await {
        Ok(r) => r,
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };
    let mut builder = Response::builder().status(status);
    if let Some(ct) = content_type {
        builder = builder.header("content-type", ct);
    }
    builder.body(Body::from(bytes)).unwrap()
}

async fn primary(
    agents: &FakeAgents,
    hooks: &WebhookReceiver,
    w0: i64,
    threshold: u32,
    edit: impl FnOnce(&mut pingmesh_controller::config::ControllerConfig),
) -> TestController {
    let hook = hooks.webhook("ops", WebhookFormat::Json);
    TestController::start_over_with(&PROBES, ManualClock::at(shown_from(w0)), agents, |c| {
        c.primary = true;
        c.alerts.min_firing_alerts_per_metro = threshold;
        c.alerts.webhooks.push(hook);
        edit(c);
    })
    .await
}

/// ams>fra red from Window 0; everything else fine.
fn ams_fra(_k: i64) -> impl Fn(&str, &str) -> Q {
    |s, d| {
        if (s, d) == ("ams", "fra") {
            Q::Red
        } else {
            Q::Fine
        }
    }
}

#[tokio::test]
async fn the_threshold_is_editable_only_on_the_primary_by_same_origin_post_and_survives_restart() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let hook = hooks.webhook("ops", WebhookFormat::Json);
    let c =
        TestController::start_over_with(&PROBES, ManualClock::at(shown_from(w0)), &agents, |c| {
            c.primary = true;
            c.alerts.webhooks.push(hook.clone());
        })
        .await;

    // Default 1 is shown on the page and in the API, with a number form.
    let api = c.get_json("/api/alerts").await;
    assert_eq!(api["min_firing_alerts_per_metro"], 1);
    let (page, _) = c.get_text("/probes").await;
    let doc = Html::parse_document(&page);
    let field = doc
        .select(&sel(
            "#alert-threshold input[name='min_firing_alerts_per_metro']",
        ))
        .next()
        .expect("threshold field");
    assert_eq!(field.value().attr("type"), Some("number"));
    assert_eq!(field.value().attr("min"), Some("1"));
    assert_eq!(field.value().attr("value"), Some("1"));
    assert!(
        doc.select(&sel("#alert-threshold form[action='/alerts/threshold']"))
            .next()
            .is_some()
    );
    assert!(!page.contains("s3cret"), "{page}");
    assert!(!api.to_string().contains("s3cret"));
    assert_eq!(
        count(&c.sql("SELECT count() AS n FROM alert_settings").await, "n"),
        0,
        "nothing is persisted until the operator saves a value"
    );

    // Invalid input is refused before storage, with an HTML page.
    for body in [
        form(&[("min_firing_alerts_per_metro", "")]),
        form(&[("min_firing_alerts_per_metro", "   ")]),
        form(&[("min_firing_alerts_per_metro", "0")]),
        form(&[("min_firing_alerts_per_metro", "-2")]),
        form(&[("min_firing_alerts_per_metro", "2.5")]),
        form(&[("min_firing_alerts_per_metro", "many")]),
        form(&[("min_firing_alerts_per_metro", "+2")]),
        form(&[("threshold", "0")]),
        String::new(),
    ] {
        let (status, location, resp) = c.post_form("/alerts/threshold", &body).await;
        assert_eq!(status, 400, "{body}: {resp}");
        assert_eq!(location, None);
        assert!(!resp.contains("s3cret"), "{resp}");
        assert_eq!(
            c.get_json("/api/alerts").await["min_firing_alerts_per_metro"],
            1
        );
    }

    // Cross-site/missing same-origin headers are refused.
    for headers in [
        vec![("origin", "http://evil.example")],
        vec![("origin", "null")],
        vec![("sec-fetch-site", "cross-site")],
        vec![("referer", "http://evil.example/x")],
        vec![],
    ] {
        let (status, _, body) = c
            .post_form_with_headers(
                "/alerts/threshold",
                &form(&[("min_firing_alerts_per_metro", "4")]),
                &headers,
            )
            .await;
        assert_eq!(status, 403, "{headers:?}: {body}");
    }
    assert_eq!(
        count(&c.sql("SELECT count() AS n FROM alert_settings").await, "n"),
        0
    );

    // A valid same-origin POST saves 2, updates API/UI, and redirects.
    let (status, location, body) = c
        .post_form(
            "/alerts/threshold",
            &form(&[("min_firing_alerts_per_metro", " 2 ")]),
        )
        .await;
    assert_eq!(status, 303, "{body}");
    assert_eq!(location.as_deref(), Some("/probes#alerts"));
    assert_eq!(
        c.get_json("/api/alerts").await["min_firing_alerts_per_metro"],
        2
    );
    let (page, _) = c.get_text("/probes").await;
    assert!(
        page.contains(r#"id="alert-threshold" data-min-firing-alerts-per-metro="2""#),
        "{page}"
    );
    assert!(page.contains(r#"value="2""#), "{page}");

    // Persisted in ClickHouse and wins over the config default after a restart.
    let rows = c
        .sql("SELECT min_firing_alerts_per_metro FROM alert_settings FINAL WHERE id = 1")
        .await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["min_firing_alerts_per_metro"], 2);

    let c = c
        .restart_over_with(&agents, |cfg| {
            cfg.alerts.min_firing_alerts_per_metro = 7;
        })
        .await;
    assert_eq!(
        c.get_json("/api/alerts").await["min_firing_alerts_per_metro"],
        2
    );
    let (page, _) = c.get_text("/probes").await;
    assert!(
        page.contains(r#"data-min-firing-alerts-per-metro="2""#),
        "{page}"
    );
    assert!(page.contains(r#"value="2""#), "{page}");

    // A Secondary shows the value but has no form and cannot mutate it.
    let secondary = c
        .restart_over_with(&agents, |cfg| cfg.primary = false)
        .await;
    let (page, _) = secondary.get_text("/probes").await;
    assert!(
        page.contains(r#"data-min-firing-alerts-per-metro="2""#),
        "{page}"
    );
    assert!(
        page.contains("threshold is set on the Primary Controller only"),
        "{page}"
    );
    assert!(!page.contains("action=\"/alerts/threshold\""), "{page}");
    let (status, _, body) = secondary
        .post_form(
            "/alerts/threshold",
            &form(&[("min_firing_alerts_per_metro", "5")]),
        )
        .await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("Primary Controller only"), "{body}");
    assert_eq!(
        secondary.get_json("/api/alerts").await["min_firing_alerts_per_metro"],
        2,
        "the Secondary did not change the setting"
    );
}

#[tokio::test]
async fn alerts_below_n_stay_open_and_queue_then_a_metro_reaching_n_sends_one_incident_without_duplicates()
 {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0, 2, |_| {}).await;

    // Only ams>fra is bad: one Alert for ams and fra, below N=2.
    let first = |s: &str, d: &str| {
        if (s, d) == ("ams", "fra") {
            Q::Red
        } else {
            Q::Fine
        }
    };
    for k in 0..3 {
        finish_all(&agents, w0, k, &first, &[]);
        round(&c, w0, k).await;
    }
    let ams_fra = format!("ipv4/tcp/pair:ams>fra@{}", at(w0, 0));
    let api = c.get_json("/api/alerts").await;
    assert_eq!(api["min_firing_alerts_per_metro"], 2);
    assert_eq!(
        api["open"][0]["id"], ams_fra,
        "the Alert is visible and stateful"
    );
    assert_eq!(
        ids(&hooks),
        Vec::<String>::new(),
        "nothing delivered below N"
    );
    assert_eq!(
        api["webhooks"][0]["queued"], 1,
        "its notification is queued"
    );
    let (page, _) = c.get_text("/probes").await;
    assert!(page.contains("Webhook delivery threshold"), "{page}");

    // A second pair involving ams fires: ams now has two firing Alerts.
    // Both ams>fra (queued) and ams>sjc deliver, once each. fra's only
    // alert is the Pair with ams, showing a Pair counts toward both sides.
    let both = |s: &str, d: &str| match (s, d) {
        ("ams", "fra") | ("ams", "sjc") => Q::Red,
        _ => Q::Fine,
    };
    for k in 3..6 {
        finish_all(&agents, w0, k, &both, &[]);
        round(&c, w0, k).await;
    }
    let incident = format!("metro:ams@{}", at(w0, 3));
    let got = ids(&hooks);
    assert_eq!(got, vec![incident.clone()], "{got:?}");
    let json = hooks.json("ops");
    assert_eq!(json.len(), 1, "{json:#?}");
    assert_eq!(json[0]["id"], incident);
    assert_eq!(json[0]["incident"]["metro"], "ams");
    assert_eq!(json[0]["incident"]["impaired_paths"], 2);
    assert_eq!(json[0]["incident"]["total_paths"], 4);
    assert_eq!(json[0]["incident"]["families"], serde_json::json!(["ipv4"]));
    assert_eq!(
        json[0]["title"], "ams: 2 of 4 paths impaired (IPv4)",
        "{json:#?}"
    );
    // Individual alert rows stay open as the audit trail and their own
    // notifications are held while N > 1.
    let ams_sjc = format!("ipv4/tcp/pair:ams>sjc@{}", at(w0, 3));
    let open: Vec<_> = c.get_json("/api/alerts").await["open"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap().to_string())
        .collect();
    assert!(
        open.contains(&ams_fra) && open.contains(&ams_sjc),
        "{open:?}"
    );
    assert_eq!(
        c.get_json("/api/alerts").await["incidents"][0]["id"],
        incident
    );

    // Another Window changes nothing: no duplicate delivery.
    finish_all(&agents, w0, 6, &both, &[]);
    round(&c, w0, 6).await;
    assert_eq!(ids(&hooks), [incident]);
}

#[tokio::test]
async fn paths_are_attributed_once_to_the_metro_with_the_most_of_them() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0, 2, |_| {}).await;

    // ams>fra alone: queued (counts ams=1, fra=1).
    for k in 0..3 {
        finish_all(&agents, w0, k, &ams_fra(k), &[]);
        round(&c, w0, k).await;
    }
    let pair = format!("ipv4/tcp/pair:ams>fra@{}", at(w0, 0));
    let (page, _) = c.get_text("/probes").await;
    assert!(!page.contains(&pair), "webhooks empty, alert not delivered");
    assert_eq!(ids(&hooks), Vec::<String>::new());

    // fra>nrt bad from Window 3: fra count becomes 2 (pair ams>fra counts
    // toward fra too), ams count stays 1. The pair notification releases.
    let q = |s: &str, d: &str| match (s, d) {
        ("ams", "fra") | ("fra", "nrt") => Q::Red,
        _ => Q::Fine,
    };
    for k in 3..6 {
        finish_all(&agents, w0, k, &q, &[]);
        round(&c, w0, k).await;
    }
    let fra_nrt = format!("ipv4/tcp/pair:fra>nrt@{}", at(w0, 3));
    let incident = format!("metro:fra@{}", at(w0, 3));
    assert_eq!(ids(&hooks), vec![incident.clone()]);
    let m = &hooks.json("ops")[0];
    assert_eq!(m["id"], incident);
    assert_eq!(m["status"], "firing");
    assert_eq!(m["incident"]["metro"], "fra");
    assert_eq!(m["incident"]["impaired_paths"], 2);
    assert_eq!(
        m["incident"]["worst_paths"],
        serde_json::json!(["fra-ams", "fra-nrt"]),
        "{m:#?}"
    );
    // Both member Alerts stay open even though their own rows are held.
    let open: Vec<_> = c.get_json("/api/alerts").await["open"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap().to_string())
        .collect();
    assert!(open.contains(&pair) && open.contains(&fra_nrt), "{open:?}");
}

#[tokio::test]
async fn queued_below_threshold_survives_restart_and_resolves_stale_notifications_without_late_firings()
 {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0, 2, |cfg| {
        cfg.alerts.resolve_after_windows = 2;
    })
    .await;

    for k in 0..3 {
        finish_all(&agents, w0, k, &ams_fra(k), &[]);
        round(&c, w0, k).await;
    }
    let pair = format!("ipv4/tcp/pair:ams>fra@{}", at(w0, 0));
    assert_eq!(ids(&hooks), Vec::<String>::new());
    let rows = c
        .sql("SELECT state, status FROM alert_deliveries FINAL WHERE alert_id LIKE 'ipv4/tcp/pair:ams>fra@%'")
        .await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["state"], "pending");
    assert_eq!(rows[0]["status"], "firing");

    // Restart: the open Alert, the pending queue and the threshold all
    // survive. The queued firing is still not delivered.
    let c = c.restart_over_with(&agents, |_| {}).await;
    round(&c, w0, 3).await;
    assert_eq!(ids(&hooks), Vec::<String>::new());
    assert_eq!(c.get_json("/api/alerts").await["open"][0]["id"], pair);

    // Two good Windows resolve the Alert. The queued firing and resolution
    // are both stale: neither is delivered later.
    for k in 4..6 {
        finish_all(&agents, w0, k, &fine, &[]);
        round(&c, w0, k).await;
    }
    assert_eq!(ids(&hooks), Vec::<String>::new());
    let rows = c
        .sql("SELECT state, status FROM alert_deliveries FINAL WHERE alert_id LIKE 'ipv4/tcp/pair:ams>fra@%' ORDER BY seq")
        .await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    for r in &rows {
        assert_eq!(r["state"], "cancelled", "{r}");
    }
    assert_eq!(c.get_json("/api/alerts").await["webhooks"][0]["queued"], 0);

    // A new alert elsewhere reaching N does not release the old stale id.
    let q = |s: &str, d: &str| match (s, d) {
        ("ams", "sjc") | ("ams", "nrt") => Q::Red,
        _ => Q::Fine,
    };
    for k in 6..9 {
        finish_all(&agents, w0, k, &q, &[]);
        round(&c, w0, k).await;
    }
    let got = ids(&hooks);
    assert_eq!(
        got,
        [format!("metro:ams@{}", at(w0, 6))],
        "a new Metro incident, never the old stale pair id: {got:?}"
    );
    assert!(got.iter().all(|id| !id.contains("ams>fra")), "{got:?}");
}

#[tokio::test]
async fn changing_the_threshold_releases_queued_alerts_immediately_and_holds_new_ones_after_raising()
 {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0, 2, |_| {}).await;

    for k in 0..3 {
        finish_all(&agents, w0, k, &ams_fra(k), &[]);
        round(&c, w0, k).await;
    }
    let pair = format!("ipv4/tcp/pair:ams>fra@{}", at(w0, 0));
    assert_eq!(ids(&hooks), Vec::<String>::new());

    // Lowering N from 2 to 1 through the web form delivers the queued
    // notification in the same request, once.
    let (status, _, body) = c
        .post_form(
            "/alerts/threshold",
            &form(&[("min_firing_alerts_per_metro", "1")]),
        )
        .await;
    assert_eq!(status, 303, "{body}");
    assert_eq!(ids(&hooks), vec![pair.clone()]);

    // Raising the threshold does not retract the delivered firing.
    let (status, _, _) = c
        .post_form(
            "/alerts/threshold",
            &form(&[("min_firing_alerts_per_metro", "3")]),
        )
        .await;
    assert_eq!(status, 303);
    assert_eq!(ids(&hooks), vec![pair.clone()]);
    assert_eq!(
        count(
            &c.sql("SELECT count() AS n FROM alert_deliveries FINAL WHERE state = 'delivered'")
                .await,
            "n"
        ),
        1
    );

    // A new Alert while N=3 is queued, not delivered.
    let q = |s: &str, d: &str| match (s, d) {
        ("ams", "fra") | ("ams", "sjc") => Q::Red,
        _ => Q::Fine,
    };
    for k in 3..6 {
        finish_all(&agents, w0, k, &q, &[]);
        round(&c, w0, k).await;
    }
    assert_eq!(ids(&hooks).len(), 1, "new Alert held at N=3");
    assert_eq!(c.get_json("/api/alerts").await["webhooks"][0]["queued"], 1);

    // Raising N after the firing was delivered still lets its resolution
    // close it: a resolution is not gated by the new threshold. Both open
    // Alerts recover; ams>sjc was never delivered, so both its queued
    // firing and resolution are cancelled as stale.
    let c = c
        .restart_over_with(&agents, |cfg| {
            cfg.alerts.resolve_after_windows = 1;
        })
        .await;
    for k in 6..7 {
        finish_all(&agents, w0, k, &fine, &[]);
        round(&c, w0, k).await;
    }
    let json = hooks.json("ops");
    assert_eq!(json.len(), 2, "{json:#?}");
    assert_eq!(json[1]["id"], pair.clone());
    assert_eq!(json[1]["status"], "resolved");
    assert_eq!(
        c.get_json("/api/alerts").await["webhooks"][0]["queued"],
        0,
        "the never-delivered ams>sjc firing and resolution are cancelled as stale"
    );
}

#[tokio::test]
async fn while_n_is_above_one_individual_repeats_stay_held_and_the_incident_sends_once() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0, 2, |cfg| {
        cfg.alerts.webhooks[0].repeat_every = Some("4m".into());
    })
    .await;
    let pair = format!("ipv4/tcp/pair:ams>fra@{}", at(w0, 0));

    // Fire at Window 2; two Windows later its 4m repeat has not been due
    // yet. Still below N=2, so the receiver has nothing and one firing is
    // queued.
    for k in 0..5 {
        finish_all(&agents, w0, k, &ams_fra(k), &[]);
        round(&c, w0, k).await;
    }
    assert_eq!(ids(&hooks), Vec::<String>::new());
    assert_eq!(c.get_json("/api/alerts").await["webhooks"][0]["queued"], 1);

    // A second Alert involving ams fires (reaching N=2 distinct paths):
    // one Metro incident delivers; the individual firing and its repeat
    // rows stay held and are never sent as a burst.
    let q = |s: &str, d: &str| match (s, d) {
        ("ams", "fra") | ("ams", "sjc") => Q::Red,
        _ => Q::Fine,
    };
    for k in 5..8 {
        finish_all(&agents, w0, k, &q, &[]);
        round(&c, w0, k).await;
    }
    let incident = format!("metro:ams@{}", at(w0, 5));
    let json = hooks.json("ops");
    assert_eq!(json.len(), 1, "{json:#?}");
    assert_eq!(json[0]["id"], incident);
    assert_eq!(json[0]["repeat"], false);
    assert_eq!(json[0]["status"], "firing");
    assert_eq!(json[0]["incident"]["impaired_paths"], 2);
    assert!(json.iter().all(|m| m["id"] != pair), "{json:#?}");

    // Later rounds keep the incident open and still send nothing more.
    for k in 8..12 {
        finish_all(&agents, w0, k, &q, &[]);
        round(&c, w0, k).await;
    }
    let later = hooks.json("ops");
    assert_eq!(later.len(), 1, "one notification per incident: {later:#?}");
    // The individual rows remain in the queue as the held audit trail.
    assert!(
        count(
            &c.sql("SELECT count() AS n FROM alert_deliveries FINAL WHERE state = 'pending' AND alert_id LIKE 'ipv4/tcp/pair:%'")
                .await,
            "n"
        ) >= 1
    );
}

#[tokio::test]
async fn a_lost_probe_and_collapsed_widespread_or_fleet_alerts_always_deliver_above_n() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0, 2, |_| {}).await;

    // nrt goes silent from Window 1 (Stale). One lost Probe Alert below
    // N=2, visible and queued.
    for k in 0..4 {
        let silent: &[&str] = if k == 0 { &[] } else { &["nrt"] };
        finish_all(&agents, w0, k, &fine, silent);
        round(&c, w0, k).await;
    }
    let lost = format!("lost:nrt@{}", at(w0, 1));
    assert_eq!(c.get_json("/api/alerts").await["open"][0]["id"], lost);
    assert_eq!(
        ids(&hooks),
        vec![lost.clone()],
        "a single lost Probe bypasses N"
    );
    assert_eq!(c.get_json("/api/alerts").await["webhooks"][0]["queued"], 0);
    assert_eq!(hooks.json("ops")[0]["kind"], "probe_lost");

    // Done with this world; a fresh one for collapse cases.

    let hooks2 = WebhookReceiver::start().await;
    let agents2 = FakeAgents::default();
    let c2 = primary(&agents2, &hooks2, w0, 3, |_| {}).await;
    let outage = |s: &str, d: &str| {
        if ["fra", "sjc", "nrt"].contains(&s) || ["fra", "sjc", "nrt"].contains(&d) {
            Q::Unreachable
        } else {
            Q::Fine
        }
    };
    for k in 0..3 {
        finish_all(&agents2, w0, k, &outage, &[]);
        round(&c2, w0, k).await;
    }
    // One collapsed widespread Alert, despite N=3: it is exempt and goes out.
    let wide = format!("ipv4/tcp/widespread@{}", at(w0, 0));
    assert_eq!(ids(&hooks2), [wide]);

    let hooks3 = WebhookReceiver::start().await;
    let agents3 = FakeAgents::default();
    let c3 = primary(&agents3, &hooks3, w0, 3, |_| {}).await;
    // More than half the fleet is lost: collapse into lost:fleet, still
    // delivered despite N=3.
    for k in 0..4 {
        let silent: &[&str] = if k == 0 { &[] } else { &["ams", "fra", "sjc"] };
        finish_all(&agents3, w0, k, &fine, silent);
        round(&c3, w0, k).await;
    }
    let fleet = format!("lost:fleet@{}", at(w0, 1));
    assert_eq!(ids(&hooks3), [fleet]);
}

#[tokio::test]
async fn an_active_silence_takes_precedence_and_silenced_paths_do_not_count_toward_n() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0, 2, |_| {}).await;
    let role = c.controller.primary_role().unwrap();

    // ams>fra fires while unsilenced: queued at N=2 (counts ams=1, fra=1).
    for k in 0..3 {
        finish_all(&agents, w0, k, &ams_fra(k), &[]);
        round(&c, w0, k).await;
    }
    let pair = format!("ipv4/tcp/pair:ams>fra@{}", at(w0, 0));
    assert_eq!(ids(&hooks), Vec::<String>::new());

    // Silence fra: the Pair Alert now touches a silenced Metro, so silence
    // takes precedence: it is held and does not count toward ams either.
    c.controller
        .silence(&role, "fra", 24 * 3600, "planned work")
        .await
        .unwrap();

    // A new ams>sjc Alert fires. ams has only that one counted Alert (the
    // pair with silenced fra is excluded), so ams is still below N=2.
    let q = |s: &str, d: &str| match (s, d) {
        ("ams", "fra") | ("ams", "sjc") => Q::Red,
        _ => Q::Fine,
    };
    for k in 3..6 {
        finish_all(&agents, w0, k, &q, &[]);
        round(&c, w0, k).await;
    }
    let ams_sjc = format!("ipv4/tcp/pair:ams>sjc@{}", at(w0, 3));
    assert_eq!(
        ids(&hooks),
        Vec::<String>::new(),
        "neither the silenced pair nor the singleton ams alert delivered"
    );
    let open: Vec<_> = c.get_json("/api/alerts").await["open"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap().to_string())
        .collect();
    assert!(open.contains(&pair) && open.contains(&ams_sjc), "{open:?}");

    // Lift fra: both are no longer silenced, ams reaches 2 -> both deliver.
    c.controller
        .lift_manual_silence(&role, "fra")
        .await
        .unwrap();
    // A Window after the lift arrives so the evaluator and delivery pass run.
    finish_all(&agents, w0, 7, &q, &[]);
    round(&c, w0, 7).await;
    let incident = format!("metro:ams@{}", at(w0, 7));
    let got = ids(&hooks);
    assert_eq!(got, vec![incident.clone()], "{got:?}");
    let m = &hooks.json("ops")[0];
    assert_eq!(m["incident"]["metro"], "ams");
    assert_eq!(m["incident"]["impaired_paths"], 2);
    assert!(m["incident"]["worst_paths"].is_array(), "{m:#?}");
    let open: Vec<_> = c.get_json("/api/alerts").await["open"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap().to_string())
        .collect();
    assert!(open.contains(&pair) && open.contains(&ams_sjc), "{open:?}");
}

#[tokio::test]
async fn concurrent_delivery_passes_send_each_pending_notification_once() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0, 1, |_| {}).await;

    // The first delivery fails, leaving a non-empty pending queue.
    hooks.answer_with("ops", Some(500));
    for k in 0..3 {
        finish_all(&agents, w0, k, &ams_fra(k), &[]);
        round(&c, w0, k).await;
    }
    let pair = format!("ipv4/tcp/pair:ams>fra@{}", at(w0, 0));
    assert_eq!(ids(&hooks), Vec::<String>::new());
    assert_eq!(
        count(
            &c.sql("SELECT count() AS n FROM alert_deliveries FINAL WHERE state = 'pending'")
                .await,
            "n"
        ),
        1
    );

    // Once the receiver recovers and the backoff is due, race many delivery
    // passes over that same non-empty eligible queue: the mutex makes one
    // pass send and the others see it already delivered.
    hooks.answer_with("ops", None);
    c.clock.advance(60);
    let role = c.controller.primary_role().unwrap();
    let futures = (0..8).map(|_| c.controller.deliver_alerts(&role));
    let results = futures_util::future::join_all(futures).await;
    for r in results {
        r.unwrap();
    }
    assert_eq!(ids(&hooks), vec![pair.clone()]);
    assert_eq!(
        count(
            &c.sql("SELECT count() AS n FROM alert_deliveries FINAL WHERE state = 'delivered'")
                .await,
            "n"
        ),
        1
    );
}

#[tokio::test]
async fn a_threshold_save_racing_new_alert_publication_does_not_cancel_the_firing() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let upstream = clickhouse::clickhouse().url;
    let proxy = PauseProxy::start(upstream).await;
    let proxy_url = proxy.url.clone();
    let c = primary(&agents, &hooks, w0, 2, move |cfg| {
        cfg.clickhouse.url = proxy_url;
    })
    .await;

    // Two bad Windows, not yet enough to fire the Alert.
    for k in 0..2 {
        finish_all(&agents, w0, k, &ams_fra(k), &[]);
        round(&c, w0, k).await;
    }
    assert_eq!(ids(&hooks), Vec::<String>::new());
    assert_eq!(
        count(
            &c.sql("SELECT count() AS n FROM alert_deliveries").await,
            "n"
        ),
        0
    );

    // Hold the publication of the new open-Alert state, so the new firing
    // row is queued while `alert_progress` still has the old state.
    proxy.pause_next_alert_progress();
    finish_all(&agents, w0, 2, &ams_fra(2), &[]);
    c.clock.set(shown_from(at(w0, 2)));
    let controller = c.controller.clone();
    let collecting = tokio::spawn(async move { controller.collect_once().await });

    // The proxy signals once the evaluator is trying to write progress,
    // after enqueue returned (with the delivery lock still held).
    tokio::time::timeout(Duration::from_secs(10), proxy.blocked())
        .await
        .expect("the evaluator reached set_progress");
    let pair = format!("ipv4/tcp/pair:ams>fra@{}", at(w0, 0));
    assert_eq!(
        count(
            &c.sql("SELECT count() AS n FROM alert_deliveries FINAL WHERE alert_id LIKE 'ipv4/tcp/pair:ams>fra@%' AND status = 'firing' AND state = 'pending'")
                .await,
            "n"
        ),
        1
    );
    let published = c
        .sql("SELECT last_window_start FROM alert_progress FINAL")
        .await;
    assert_eq!(
        published[0]["last_window_start"],
        at(w0, 1),
        "the new open Alert must not be published yet: {published:?}"
    );

    // Start lowering N while publication is held. With serialisation the
    // save waits for the evaluator to publish; a pass seeing stale progress
    // would instead run immediately and cancel the new row as stale.
    let started = Arc::new(Notify::new());
    let saving_started = started.clone();
    let mut saving = {
        let controller = c.controller.clone();
        tokio::spawn(async move {
            let role = controller.primary_role().unwrap();
            saving_started.notify_one();
            controller.set_min_firing_alerts_per_metro(&role, 1).await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("the threshold save started");
    let early = tokio::time::timeout(Duration::from_secs(2), &mut saving).await;
    let completed_before_publication = early.is_ok();
    let early_result = early.ok();

    // Release publication so both tasks can finish even when the test is
    // about to fail on a missing lock.
    proxy.release();
    tokio::time::timeout(Duration::from_secs(30), collecting)
        .await
        .expect("collection round finished")
        .expect("collection task did not panic");
    let saved = match early_result {
        Some(r) => r
            .expect("threshold task did not panic")
            .expect("threshold save succeeded early"),
        None => tokio::time::timeout(Duration::from_secs(30), saving)
            .await
            .expect("threshold save finished")
            .expect("threshold task did not panic")
            .expect("threshold save succeeded"),
    };
    assert_eq!(saved, 1);
    assert!(
        !completed_before_publication,
        "a threshold save must wait for an in-flight Alert publication"
    );

    assert_eq!(ids(&hooks), vec![pair.clone()]);
    let rows = c
        .sql("SELECT state, status FROM alert_deliveries FINAL WHERE alert_id LIKE 'ipv4/tcp/pair:ams>fra@%'")
        .await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["state"], "delivered", "{rows:?}");
    assert_eq!(rows[0]["status"], "firing", "{rows:?}");
}

#[tokio::test]
async fn a_notification_held_below_n_for_a_day_expires_instead_of_arriving_stale() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&agents, &hooks, w0, 2, |_| {}).await;

    for k in 0..3 {
        finish_all(&agents, w0, k, &ams_fra(k), &[]);
        round(&c, w0, k).await;
    }
    assert_eq!(ids(&hooks), Vec::<String>::new());
    // A day passes while the alert is still open and below N=2.
    c.clock.advance(25 * 3600);
    let (status, _, _) = c
        .post_form(
            "/alerts/threshold",
            &form(&[("min_firing_alerts_per_metro", "1")]),
        )
        .await;
    assert_eq!(status, 303);
    assert_eq!(
        ids(&hooks),
        Vec::<String>::new(),
        "the day-old firing is stale"
    );
    let rows = c
        .sql("SELECT state FROM alert_deliveries FINAL WHERE alert_id LIKE 'ipv4/tcp/pair:ams>fra@%'")
        .await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["state"], "expired");
    assert_eq!(c.get_json("/api/alerts").await["webhooks"][0]["queued"], 0);
}
