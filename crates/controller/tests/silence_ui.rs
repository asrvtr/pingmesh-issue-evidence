//! Issue #22: the web UI's fixed-24-hour manual Silence control on the
//! Probes page, and lifting a manual Silence early. Seam 2: real HTTP and
//! real ClickHouse, plus the real evaluator for the lift boundary.

mod support;

use pingmesh_controller::Clock;
use pingmesh_controller::config::WebhookFormat;
use pingmesh_controller::silence::{MAX_REASON_CHARS, WEB_SILENCE_SECS};
use pingmesh_controller::upgrade::AgentRelease;
use scraper::{Html, Selector};
use serde_json::Value;
use support::alerts::{Q, WebhookReceiver, at};
use support::*;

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

async fn primary(metros: &[&str], w0: i64, agents: &FakeAgents) -> TestController {
    TestController::start_over_with(metros, ManualClock::at(shown_from(w0)), agents, |c| {
        c.primary = true
    })
    .await
}

fn finish_all(agents: &FakeAgents, w0: i64, k: i64, q: &dyn Fn(&str, &str) -> Q) {
    support::alerts::finish_all(agents, &PROBES, w0, k, q, &[]);
}

async fn round(c: &TestController, w0: i64, k: i64) {
    c.clock.set(shown_from(at(w0, k)));
    c.collect().await;
}

fn sick(probe: &'static str) -> impl Fn(&str, &str) -> Q {
    move |s, d| {
        if s == probe || d == probe {
            Q::Red
        } else {
            Q::Fine
        }
    }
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

#[tokio::test]
async fn the_primary_can_silence_a_probe_for_24_hours_from_probes_and_lift_it_early() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&["ams", "fra"], w0, &agents).await;
    let now = shown_from(w0);

    // The Primary's Probes page has one 24-hour form per Probe, with a
    // required, length-limited reason and no duration field.
    let (page, _) = c.get_text("/probes").await;
    let doc = Html::parse_document(&page);
    let fra_form = doc
        .select(&sel("#silence-fra form[action='/silence']"))
        .next()
        .expect("fra has a create form");
    let reason = fra_form
        .select(&sel("input[name='reason']"))
        .next()
        .expect("reason input");
    assert_eq!(reason.value().attr("required"), Some(""));
    assert_eq!(
        reason.value().attr("pattern"),
        Some(r".*\S.*"),
        "whitespace-only input is refused by the browser too"
    );
    assert_eq!(
        reason.value().attr("maxlength"),
        Some(MAX_REASON_CHARS.to_string().as_str())
    );
    assert_eq!(
        fra_form
            .select(&sel("button[type='submit']"))
            .next()
            .unwrap()
            .value()
            .attr("aria-label"),
        Some("Silence fra for 24 hours"),
        "repeated buttons name their Probe"
    );
    assert_eq!(
        fra_form
            .select(&sel("input[name='metro']"))
            .next()
            .unwrap()
            .value()
            .attr("value"),
        Some("fra")
    );
    assert!(
        fra_form
            .select(&sel(
                "input[name='duration'], input[name='for'], select[name='duration']"
            ))
            .next()
            .is_none(),
        "the web Silence is fixed at 24 hours"
    );
    assert!(page.contains("Silence 24 h"), "{page}");
    assert!(
        !page.contains("<script>"),
        "no script is added to the Probes page"
    );

    // POST creates a 24h manual Silence at the test Clock's now, trimming
    // the reason.
    let (status, location, body) = c
        .post_form(
            "/silence",
            &form(&[("metro", "fra"), ("reason", "  kernel upgrade  ")]),
        )
        .await;
    assert_eq!(status, 303, "{body}");
    assert_eq!(location.as_deref(), Some("/probes#silences"));

    let api = c.get_json("/api/alerts").await;
    let s = &api["silences"][0];
    assert_eq!(s["metro"], "fra");
    assert_eq!(s["source"], "manual");
    assert_eq!(s["reason"], "kernel upgrade");
    assert_eq!(s["from"], now);
    assert_eq!(s["until"], now + WEB_SILENCE_SECS);
    assert!(s["lifted_at"].is_null());
    let list = c.get_json("/api/probes").await;
    assert_eq!(
        probe_row(&list, "fra")["silenced_until"],
        now + WEB_SILENCE_SECS
    );
    assert_eq!(probe_row(&list, "fra")["silence_reason"], "kernel upgrade");
    assert_eq!(probe_row(&list, "ams")["silenced_until"], Value::Null);

    // The page now shows the Silence and a Lift form for fra, not a create
    // form; ams still has its create form.
    let (page, _) = c.get_text("/probes").await;
    let doc = Html::parse_document(&page);
    assert!(page.contains("Silenced until"), "{page}");
    assert!(page.contains("Manual Silence until"), "{page}");
    assert!(page.contains("kernel upgrade"), "{page}");
    assert!(
        doc.select(&sel("#silence-fra form[action='/silence']"))
            .next()
            .is_none()
    );
    let lift_metro = doc
        .select(&sel(
            "#silence-fra form[action='/silence/lift'] input[name='metro']",
        ))
        .next()
        .expect("fra has a lift form");
    assert_eq!(lift_metro.value().attr("value"), Some("fra"));
    assert!(
        doc.select(&sel("#silence-ams form[action='/silence']"))
            .next()
            .is_some()
    );

    // Lift early.
    let (status, location, body) = c.post_form("/silence/lift", "metro=fra").await;
    assert_eq!(status, 303, "{body}");
    assert_eq!(location.as_deref(), Some("/probes#silences"));
    assert_eq!(
        c.get_json("/api/alerts").await["silences"],
        Value::Array(vec![])
    );
    let list = c.get_json("/api/probes").await;
    assert_eq!(probe_row(&list, "fra")["silenced_until"], Value::Null);
    assert_eq!(probe_row(&list, "fra")["silence_reason"], Value::Null);
    let (page, _) = c.get_text("/probes").await;
    assert!(!page.contains("Silenced until"), "{page}");
    assert!(!page.contains("kernel upgrade"), "{page}");
    assert!(page.contains("action=\"/silence\""), "{page}");

    // Lift preserves history: one row, planned until_ts intact, lifted_at
    // set, reason and source unchanged.
    let rows = c
        .sql("SELECT id, source, reason, from_ts, until_ts, ifNull(lifted_at, -1) AS lifted FROM silences FINAL WHERE metro = 'fra'")
        .await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["source"], "manual");
    assert_eq!(rows[0]["reason"], "kernel upgrade");
    assert_eq!(rows[0]["from_ts"], now);
    assert_eq!(rows[0]["until_ts"], now + WEB_SILENCE_SECS);
    assert_eq!(rows[0]["lifted"], now);

    // Lifting again is an idempotent no-op.
    c.clock.advance(10);
    let (status, location, _) = c.post_form("/silence/lift", "metro=fra").await;
    assert_eq!(status, 303);
    assert_eq!(location.as_deref(), Some("/probes#silences"));
    let rows = c
        .sql("SELECT ifNull(lifted_at, -1) AS lifted FROM silences FINAL WHERE metro = 'fra'")
        .await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0]["lifted"], now,
        "a second lift does not move lifted_at"
    );
}

#[tokio::test]
async fn a_secondary_shows_silence_state_and_explains_but_cannot_silence_or_lift() {
    let w0 = recent_window_start();
    let c = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w0))).await;
    let (status, _, body) = c
        .post_form(
            "/silence",
            &form(&[("metro", "fra"), ("reason", "planned")]),
        )
        .await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("Primary Controller only"), "{body}");
    let (status, _, body) = c.post_form("/silence/lift", "metro=fra").await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("Primary Controller only"), "{body}");
    let (status, _, body) = c
        .post_form("/silence/clear", "metro=fra&id=upgrade:fra:0")
        .await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("Primary Controller only"), "{body}");
    assert_eq!(
        count(&c.sql("SELECT count() AS n FROM silences").await, "n"),
        0
    );

    let (page, _) = c.get_text("/probes").await;
    assert!(!page.contains("action=\"/silence\""), "{page}");
    assert!(!page.contains("action=\"/silence/lift\""), "{page}");
    assert!(!page.contains("action=\"/silence/clear\""), "{page}");
    assert!(page.contains("Primary Controller only"), "{page}");
    assert!(
        page.contains("Primary Controller only (ADR-0003)"),
        "{page}"
    );
    assert!(page.contains("Secondary"), "{page}");

    // A Secondary still shows an existing Silence but offers no lift form.
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let primary = primary(&["ams", "fra"], w0, &agents).await;
    assert_eq!(
        primary
            .post_form("/silence", "metro=fra&reason=planned")
            .await
            .0,
        303
    );
    // Same database, moved to Secondary: restart the Primary without the flag.
    let secondary = primary
        .restart_over_with(&agents, |cfg| cfg.primary = false)
        .await;
    let (page, _) = secondary.get_text("/probes").await;
    assert!(
        page.contains("Silenced until") && page.contains("planned"),
        "{page}"
    );
    assert!(!page.contains("action=\"/silence\""), "{page}");
    assert!(!page.contains("action=\"/silence/lift\""), "{page}");
    assert!(!page.contains("action=\"/silence/clear\""), "{page}");
    assert!(
        page.contains("Primary Controller only (ADR-0003)"),
        "{page}"
    );
}

#[tokio::test]
async fn silence_input_is_validated_before_anything_is_stored() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&["ams", "fra"], w0, &agents).await;
    let long = "x".repeat(MAX_REASON_CHARS + 1);
    let long_multibyte = "é".repeat(MAX_REASON_CHARS + 1);

    let cases: Vec<(String, u16)> = vec![
        (form(&[("metro", "fra"), ("reason", "")]), 400),
        (form(&[("metro", "fra"), ("reason", "   ")]), 400),
        (form(&[("metro", "fra"), ("reason", &long)]), 400),
        (form(&[("metro", "fra"), ("reason", &long_multibyte)]), 400),
        (form(&[("metro", "xyz"), ("reason", "planned")]), 404),
        (form(&[("reason", "planned")]), 400),
        (form(&[("metro", "   "), ("reason", "planned")]), 400),
        (form(&[("metro", "fra")]), 400),
    ];
    for (body, want) in cases {
        let (status, location, resp_body) = c.post_form("/silence", &body).await;
        assert_eq!(status, want, "{body}: {resp_body}");
        assert_eq!(location, None, "{body}");
    }
    assert_eq!(
        count(&c.sql("SELECT count() AS n FROM silences").await, "n"),
        0,
        "no invalid input created a Silence"
    );

    // Exactly 200 characters is accepted.
    let ok = "x".repeat(MAX_REASON_CHARS);
    let (status, location, body) = c
        .post_form("/silence", &form(&[("metro", "fra"), ("reason", &ok)]))
        .await;
    assert_eq!(status, 303, "{body}");
    assert_eq!(location.as_deref(), Some("/probes#silences"));
    assert_eq!(
        count(&c.sql("SELECT count() AS n FROM silences").await, "n"),
        1
    );
}

#[tokio::test]
async fn cross_site_posts_are_refused_and_same_origin_posts_are_accepted() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&["ams", "fra"], w0, &agents).await;

    let cases: Vec<Vec<(&str, &str)>> = vec![
        vec![("origin", "http://evil.example")],
        vec![("origin", "null")],
        vec![("origin", "http://127.0.0.1:1")],
        vec![("sec-fetch-site", "cross-site")],
        vec![("sec-fetch-site", "same-site")],
        vec![("referer", "http://evil.example/attack.html")],
        vec![],
    ];
    for headers in cases {
        let (status, _, body) = c
            .post_form_with_headers(
                "/silence",
                &form(&[("metro", "fra"), ("reason", "planned")]),
                &headers,
            )
            .await;
        assert_eq!(status, 403, "{headers:?}: {body}");
        assert!(body.contains("cross-site request refused"), "{body}");
        let (status, _, _) = c
            .post_form_with_headers("/silence/lift", "metro=fra", &headers)
            .await;
        assert_eq!(status, 403, "{headers:?} lift");
        let (status, _, _) = c
            .post_form_with_headers("/silence/clear", "metro=fra&id=upgrade:fra:0", &headers)
            .await;
        assert_eq!(status, 403, "{headers:?} clear");
    }
    assert_eq!(
        count(&c.sql("SELECT count() AS n FROM silences").await, "n"),
        0,
        "cross-site requests changed nothing"
    );

    // A matching Referer is accepted; a same-origin Sec-Fetch-Site too.
    let referer = format!("{}/probes", c.base_url);
    let (status, _, body) = c
        .post_form_with_headers(
            "/silence",
            &form(&[("metro", "fra"), ("reason", "planned")]),
            &[("referer", &referer)],
        )
        .await;
    assert_eq!(status, 303, "{body}");
    let (status, _, body) = c
        .post_form_with_headers(
            "/silence",
            &form(&[("metro", "ams"), ("reason", "planned")]),
            &[("sec-fetch-site", "same-origin")],
        )
        .await;
    assert_eq!(status, 303, "{body}");

    // The same guard covers the existing POST /trace too.
    let (status, _, body) = c
        .post_form_with_headers(
            "/trace",
            "src=ams&dst=fra",
            &[("origin", "http://evil.example")],
        )
        .await;
    assert_eq!(status, 403, "{body}");
    assert!(c.transport.trace_calls().is_empty());
    let (status, _, _) = c.post_form("/trace", "src=ams&dst=fra").await;
    assert_eq!(status, 303, "a real same-origin form still works");
}

#[tokio::test]
async fn a_second_manual_silence_is_refused_until_lifted_and_re_silencing_keeps_history() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&["ams", "fra"], w0, &agents).await;
    let now = shown_from(w0);

    assert_eq!(
        c.post_form("/silence", &form(&[("metro", "fra"), ("reason", "first")]))
            .await
            .0,
        303
    );
    let (status, _, body) = c
        .post_form("/silence", &form(&[("metro", "fra"), ("reason", "second")]))
        .await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("already silenced"), "{body}");
    assert!(body.contains("first"), "{body}");
    let rows = c
        .sql("SELECT reason, from_ts, until_ts, ifNull(lifted_at, -1) AS lifted FROM silences FINAL WHERE metro = 'fra' AND source = 'manual'")
        .await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["reason"], "first");
    assert_eq!(rows[0]["until_ts"], now + WEB_SILENCE_SECS);
    assert_eq!(rows[0]["lifted"], -1);

    // Lift, then silence again in the same second: the new manual Silence
    // gets its own id so the lifted row is kept as history.
    assert_eq!(c.post_form("/silence/lift", "metro=fra").await.0, 303);
    let (status, _, body) = c
        .post_form("/silence", &form(&[("metro", "fra"), ("reason", "second")]))
        .await;
    assert_eq!(status, 303, "{body}");
    let rows = c
        .sql("SELECT id, reason, ifNull(lifted_at, -1) AS lifted FROM silences FINAL WHERE metro = 'fra' AND source = 'manual' ORDER BY id")
        .await;
    assert_eq!(rows.len(), 2, "lifted history is preserved: {rows:?}");
    let reasons: Vec<&str> = rows.iter().map(|r| r["reason"].as_str().unwrap()).collect();
    assert!(reasons.contains(&"first") && reasons.contains(&"second"));
    assert_eq!(
        rows.iter().filter(|r| r["lifted"] == -1).count(),
        1,
        "only the new Silence is in force"
    );
    assert_eq!(rows.iter().filter(|r| r["lifted"] == now).count(), 1);
}

#[tokio::test]
async fn concurrent_manual_silence_requests_create_only_one_active_silence() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&["ams", "fra"], w0, &agents).await;
    let body = form(&[("metro", "fra"), ("reason", "first")]);
    let (a, b) = tokio::join!(
        c.post_form("/silence", &body),
        c.post_form("/silence", &body)
    );
    let statuses = [a.0, b.0];
    assert_eq!(
        statuses.iter().filter(|&&s| s == 303).count(),
        1,
        "exactly one request creates the Silence: {statuses:?}"
    );
    assert_eq!(
        statuses.iter().filter(|&&s| s == 409).count(),
        1,
        "the other is refused with 409: {statuses:?}"
    );
    let rows = c
        .sql("SELECT id, reason FROM silences FINAL WHERE metro = 'fra' AND source = 'manual'")
        .await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["reason"], "first");
}

#[tokio::test]
async fn lifting_a_manual_silence_never_cancels_an_automatic_silence() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let hook = hooks.webhook("ops", WebhookFormat::Json);
    let c = TestController::start_over_with(
        &["ams", "fra"],
        ManualClock::at(shown_from(w0)),
        &agents,
        |c| {
            c.primary = true;
            c.alerts.webhooks.push(hook);
        },
    )
    .await;
    support::alerts::finish_all(&agents, &["ams", "fra"], w0, 0, &fine, &[]);
    c.transport
        .installing_gives_version("/opt/new/pingmesh", "pingmesh 9");
    let release = AgentRelease {
        binary: "/opt/new/pingmesh".into(),
        version: "pingmesh 9".into(),
    };
    let rollout = c
        .controller
        .upgrade_agents(&release, Some("fra"))
        .await
        .unwrap();
    assert!(rollout.failed.is_none(), "{:?}", rollout.failed);

    let api = c.get_json("/api/alerts").await;
    assert_eq!(api["silences"][0]["source"], "upgrade");

    // A manual Silence can coexist with the automatic one.
    let (status, _, body) = c
        .post_form(
            "/silence",
            &form(&[("metro", "fra"), ("reason", "planned work")]),
        )
        .await;
    assert_eq!(status, 303, "{body}");
    let api = c.get_json("/api/alerts").await;
    assert_eq!(api["silences"].as_array().unwrap().len(), 2);
    let (page, _) = c.get_text("/probes").await;
    assert!(page.contains("Also silenced automatically"), "{page}");
    assert!(page.contains("does not cancel"), "{page}");
    assert!(page.contains("action=\"/silence/lift\""), "{page}");

    // Lifting the manual Silence leaves the automatic one in force.
    let (status, _, body) = c.post_form("/silence/lift", "metro=fra").await;
    assert_eq!(status, 303, "{body}");
    let api = c.get_json("/api/alerts").await;
    let silences = api["silences"].as_array().unwrap();
    assert_eq!(silences.len(), 1, "{api}");
    assert_eq!(silences[0]["source"], "upgrade");
    assert!(silences[0]["lifted_at"].is_null());
    let list = c.get_json("/api/probes").await;
    assert!(
        probe_row(&list, "fra")["silenced_until"].as_i64().is_some(),
        "the Probe stays silenced automatically"
    );

    let rows = c
        .sql("SELECT source, ifNull(lifted_at, -1) AS lifted FROM silences FINAL WHERE metro = 'fra' ORDER BY source")
        .await;
    assert_eq!(rows.len(), 2);
    for row in &rows {
        if row["source"] == "upgrade" {
            assert_eq!(row["lifted"], -1, "automatic Silence must not be lifted");
        } else if row["source"] == "manual" {
            assert_ne!(row["lifted"], -1, "manual Silence was lifted");
        } else {
            panic!("unexpected source: {row}");
        }
    }
}

#[tokio::test]
async fn the_primary_clears_one_automatic_silence_and_keeps_manual_and_sibling_protection() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&["ams", "fra"], w0, &agents).await;
    support::alerts::finish_all(&agents, &["ams", "fra"], w0, 0, &fine, &[]);
    c.transport
        .installing_gives_version("/opt/new/pingmesh", "pingmesh 9");
    let release = AgentRelease {
        binary: "/opt/new/pingmesh".into(),
        version: "pingmesh 9".into(),
    };
    for m in ["fra", "ams"] {
        let rollout = c
            .controller
            .upgrade_agents(&release, Some(m))
            .await
            .unwrap();
        assert!(rollout.failed.is_none(), "{:?}", rollout.failed);
    }
    let now = c.clock.now();
    // A manual Silence coexists with both automatic operation Silences,
    // a same-Metro stored Rebuild operation Silence, and a derived Rebuild
    // Silence from `probe_rebuilds`.
    let (status, _, body) = c
        .post_form(
            "/silence",
            &form(&[("metro", "fra"), ("reason", "planned work")]),
        )
        .await;
    assert_eq!(status, 303, "{body}");
    let sibling_id = format!("rebuild:fra:{now}");
    c.exec_sql(&format!(
        "INSERT INTO silences (id, metro, source, reason, from_ts, until_ts, until_healthy, finished_at, lifted_at, heartbeat_at, released_at) \
         VALUES ('{sibling_id}', 'fra', 'rebuild', 'same-metro stored rebuild sibling', {now}, {}, 1, {now}, NULL, NULL, NULL)",
        now + 3600
    ))
    .await;
    let derived_id = "rebuilt:fra:inst-rebuilt".to_string();
    c.exec_sql(&format!(
        "INSERT INTO probe_rebuilds (metro, rebuilt_at, old_instance_id, new_instance_id, plan, observed) \
         VALUES ('fra', toDateTime({now}, 'UTC'), 'inst-old', 'inst-rebuilt', 'vc2-1c-1gb', 0)"
    ))
    .await;
    let api = c.get_json("/api/alerts").await;
    let silences = api["silences"].as_array().unwrap();
    assert_eq!(silences.len(), 5, "{api}");
    let id_of = |metro: &str, source: &str| {
        silences
            .iter()
            .find(|s| s["metro"] == metro && s["source"] == source)
            .unwrap_or_else(|| panic!("no {source} Silence for {metro} in {api}"))["id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let fra_upgrade = id_of("fra", "upgrade");
    let ams_upgrade = id_of("ams", "upgrade");
    let fra_manual = id_of("fra", "manual");
    assert!(silences.iter().any(|s| s["id"] == sibling_id), "{api}");
    assert!(silences.iter().any(|s| s["id"] == derived_id), "{api}");

    // Each stored automatic Silence has its own clear form with its exact
    // id; the derived Rebuild Silence has no clear form and the manual
    // Silence still has only the lift form.
    let (page, _) = c.get_text("/probes").await;
    let doc = Html::parse_document(&page);
    let fra_clear_ids: Vec<String> = doc
        .select(&sel(
            "#silence-fra form[action='/silence/clear'] input[name='id']",
        ))
        .filter_map(|e| e.value().attr("value").map(str::to_string))
        .collect();
    assert!(fra_clear_ids.contains(&fra_upgrade), "{fra_clear_ids:?}");
    assert!(fra_clear_ids.contains(&sibling_id), "{fra_clear_ids:?}");
    assert!(!fra_clear_ids.contains(&derived_id), "{fra_clear_ids:?}");
    let ams_clear = doc
        .select(&sel(
            "#silence-ams form[action='/silence/clear'] input[name='id']",
        ))
        .next()
        .expect("ams has an automatic clear form");
    assert_eq!(ams_clear.value().attr("value"), Some(ams_upgrade.as_str()));
    assert!(
        doc.select(&sel("#silence-fra form[action='/silence/lift']"))
            .next()
            .is_some()
    );
    assert!(page.contains("Clear stale upgrade Silence"), "{page}");
    assert!(page.contains("Clear stale rebuild Silence"), "{page}");

    // A manual id, a derived Rebuild id, an unknown id, a wrong Metro and
    // a blank id are refused.
    for (body, want, needle) in [
        (
            form(&[("metro", "fra"), ("id", &fra_manual)]),
            400,
            "Automatic Silence only",
        ),
        (
            form(&[("metro", "fra"), ("id", &derived_id)]),
            404,
            "No such Silence",
        ),
        (
            form(&[("metro", "ams"), ("id", &fra_upgrade)]),
            404,
            "No such Silence",
        ),
        (
            form(&[("metro", "fra"), ("id", "upgrade:fra:0")]),
            404,
            "No such Silence",
        ),
        (
            form(&[("metro", "fra"), ("id", "   ")]),
            400,
            "Invalid automatic",
        ),
        (
            form(&[("metro", "xyz"), ("id", &fra_upgrade)]),
            404,
            "No such Probe",
        ),
    ] {
        let (status, location, resp_body) = c.post_form("/silence/clear", &body).await;
        assert_eq!(status, want, "{body}: {resp_body}");
        assert_eq!(location, None, "{body}");
        assert!(resp_body.contains(needle), "{body}: {resp_body}");
    }
    assert_eq!(
        c.get_json("/api/alerts").await["silences"]
            .as_array()
            .unwrap()
            .len(),
        5,
        "refused clears changed nothing"
    );

    // Clear only fra's automatic upgrade Silence.
    let (status, location, body) = c
        .post_form(
            "/silence/clear",
            &form(&[("metro", "fra"), ("id", &fra_upgrade)]),
        )
        .await;
    assert_eq!(status, 303, "{body}");
    assert_eq!(location.as_deref(), Some("/probes#silences"));
    let api = c.get_json("/api/alerts").await;
    let silences = api["silences"].as_array().unwrap();
    assert_eq!(silences.len(), 4, "{api}");
    assert!(silences.iter().all(|s| s["id"] != fra_upgrade), "{api}");
    assert!(silences.iter().any(|s| s["id"] == ams_upgrade), "{api}");
    assert!(silences.iter().any(|s| s["id"] == fra_manual), "{api}");
    assert!(
        silences.iter().any(|s| s["id"] == sibling_id),
        "the same-Metro stored Rebuild Silence stays: {api}"
    );
    assert!(
        silences.iter().any(|s| s["id"] == derived_id),
        "the derived Rebuild Silence stays: {api}"
    );
    let list = c.get_json("/api/probes").await;
    assert_eq!(probe_row(&list, "fra")["silence_reason"], "planned work");
    assert!(
        probe_row(&list, "ams")["silenced_until"].as_i64().is_some(),
        "the sibling automatic Silence stays in force"
    );
    let (page, _) = c.get_text("/probes").await;
    assert!(!page.contains(&fra_upgrade), "{page}");
    assert!(page.contains(&sibling_id), "{page}");
    assert!(page.contains(&derived_id), "{page}");
    assert!(page.contains("Clear stale upgrade Silence"), "{page}");
    assert!(page.contains("Clear stale rebuild Silence"), "{page}");
    assert!(page.contains("Lift Silence"), "{page}");

    // History is preserved on the cleared row: planned until intact, a
    // released event appended, no lift of a non-manual row and the
    // terminal state hides the lease.
    let events = c
        .sql(&format!(
            "SELECT kind, at FROM silence_events WHERE id = '{fra_upgrade}' ORDER BY kind"
        ))
        .await;
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0]["kind"], "finished");
    assert_eq!(events[1]["kind"], "released");
    assert_eq!(events[1]["at"], now);
    let rows = c
        .sql(&format!(
            "SELECT until_ts, ifNull(lifted_at, -1) AS lifted FROM silences FINAL WHERE id = '{fra_upgrade}'"
        ))
        .await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["lifted"], -1);
    assert!(
        rows[0]["until_ts"].as_i64().unwrap() > now,
        "planned until is kept as history"
    );

    // Clearing the same (now released) id again is an idempotent redirect
    // and appends no duplicate event.
    let (status, location, body) = c
        .post_form(
            "/silence/clear",
            &form(&[("metro", "fra"), ("id", &fra_upgrade)]),
        )
        .await;
    assert_eq!(status, 303, "{body}");
    assert_eq!(location.as_deref(), Some("/probes#silences"));
    let events = c
        .sql(&format!(
            "SELECT kind FROM silence_events WHERE id = '{fra_upgrade}'"
        ))
        .await;
    assert_eq!(events.len(), 2, "no duplicate released event: {events:?}");

    // A Controller restarted over the same database as read-only sees the
    // same cleared persistent state and no controls. This is a role change
    // on one database, not a separate Secondary host, which has its own
    // independent ClickHouse (ADR-0003).
    let secondary = c
        .restart_over_with(&agents, |cfg| cfg.primary = false)
        .await;
    let api = secondary.get_json("/api/alerts").await;
    let silences = api["silences"].as_array().unwrap();
    assert_eq!(silences.len(), 4, "{api}");
    assert!(silences.iter().all(|s| s["id"] != fra_upgrade), "{api}");
    let (page, _) = secondary.get_text("/probes").await;
    assert!(!page.contains(&fra_upgrade), "{page}");
    assert!(!page.contains("action=\"/silence/clear\""), "{page}");
}

#[tokio::test]
async fn a_live_automatic_silence_shows_its_lease_and_has_no_one_click_clear() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&["ams", "fra"], w0, &agents).await;
    let now = c.clock.now();
    let live_id = format!("upgrade:fra:{now}");
    let finished_id = format!("upgrade:ams:{now}");
    c.exec_sql(&format!(
        "INSERT INTO silences (id, metro, source, reason, from_ts, until_ts, until_healthy, finished_at, lifted_at, heartbeat_at, released_at) \
         VALUES ('{live_id}', 'fra', 'upgrade', 'running operation', {now}, {}, 1, NULL, NULL, NULL, NULL)",
        now + 3600
    ))
    .await;
    c.exec_sql(&format!(
        "INSERT INTO silences (id, metro, source, reason, from_ts, until_ts, until_healthy, finished_at, lifted_at, heartbeat_at, released_at) \
         VALUES ('{finished_id}', 'ams', 'upgrade', 'finished operation', {now}, {}, 1, {now}, NULL, NULL, NULL)",
        now + 3600
    ))
    .await;
    c.exec_sql(&format!(
        "INSERT INTO silence_leases (id, heartbeat_at) VALUES ('{live_id}', {now})"
    ))
    .await;

    let api = c.get_json("/api/alerts").await;
    let live = api["silences"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == live_id)
        .unwrap_or_else(|| panic!("live Silence missing: {api}"));
    assert_eq!(live["heartbeat_at"], now);

    let (page, _) = c.get_text("/probes").await;
    let doc = Html::parse_document(&page);
    let fra = doc
        .select(&sel("#silence-fra"))
        .next()
        .expect("fra section");
    assert_eq!(
        fra.select(&sel("form[action='/silence/clear']")).count(),
        0,
        "a live operation's Silence has no one-click clear form: {page}"
    );
    let fra_auto = fra
        .select(&sel(".silence-auto"))
        .next()
        .expect("fra live automatic Silence");
    assert_eq!(fra_auto.value().attr("data-state"), Some("running"));
    let fra_text = fra.text().collect::<String>();
    assert!(fra_text.contains("Operation running"), "{fra_text}");
    assert!(fra_text.contains("lease heartbeat"), "{fra_text}");
    assert_eq!(
        fra_auto
            .select(&sel(".silence-lease"))
            .next()
            .unwrap()
            .value()
            .attr("data-age"),
        Some("0")
    );

    let ams = doc
        .select(&sel("#silence-ams"))
        .next()
        .expect("ams section");
    let ams_auto = ams
        .select(&sel(".silence-auto"))
        .next()
        .expect("ams finished automatic Silence");
    assert_eq!(ams_auto.value().attr("data-state"), Some("finished"));
    assert_eq!(
        ams.select(&sel("form[action='/silence/clear']")).count(),
        1,
        "a finished operation's stale Silence can still be cleared"
    );
    let ams_text = ams.text().collect::<String>();
    assert!(ams_text.contains("Operation finished"), "{ams_text}");
}

#[tokio::test]
async fn a_lift_keeps_the_window_in_progress_silenced_and_alerts_resume_from_the_next_window() {
    let hooks = WebhookReceiver::start().await;
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let hook = hooks.webhook("ops", WebhookFormat::Json);
    let c =
        TestController::start_over_with(&PROBES, ManualClock::at(shown_from(w0)), &agents, |c| {
            c.primary = true;
            c.alerts.webhooks.push(hook);
        })
        .await;

    // Silence fra for 24 hours through the web form at Window 0's arrival.
    assert_eq!(
        c.post_form(
            "/silence",
            &form(&[("metro", "fra"), ("reason", "kernel upgrade")])
        )
        .await
        .0,
        303
    );
    let q = sick("fra");
    for k in 0..3 {
        finish_all(&agents, w0, k, &q);
        round(&c, w0, k).await;
    }
    assert_eq!(
        ids(&hooks),
        Vec::<String>::new(),
        "fra's Alerts are held back"
    );

    // Lift at Window 2's arrival (clock w0+210, mid-Window 3 which starts
    // w0+180). Window 3 remains silenced; Window 4 starts after the lift.
    let lift_at = shown_from(at(w0, 2));
    assert_eq!(c.clock.now(), lift_at);
    assert_eq!(c.post_form("/silence/lift", "metro=fra").await.0, 303);

    for k in 3..4 {
        finish_all(&agents, w0, k, &q);
        round(&c, w0, k).await;
    }
    assert_eq!(
        ids(&hooks),
        Vec::<String>::new(),
        "the Window in progress at the lift is still silenced"
    );
    for k in 4..7 {
        finish_all(&agents, w0, k, &q);
        round(&c, w0, k).await;
    }
    assert_eq!(
        ids(&hooks),
        [format!("ipv4/tcp/probe:fra@{}", at(w0, 0))],
        "Alerts resume at the next Window after the lift, from the real start"
    );
}

#[tokio::test]
async fn a_reason_is_escaped_on_the_probes_page() {
    let w0 = recent_window_start();
    let agents = FakeAgents::default();
    let c = primary(&["ams", "fra"], w0, &agents).await;
    let hostile = r#"<script>alert("x")</script> & <b>bold</b>"#;
    let (status, _, body) = c
        .post_form("/silence", &form(&[("metro", "fra"), ("reason", hostile)]))
        .await;
    assert_eq!(status, 303, "{body}");

    let (page, _) = c.get_text("/probes").await;
    assert!(!page.contains("<script>alert"), "{page}");
    assert!(
        page.contains(
            "&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt; &amp; &lt;b&gt;bold&lt;/b&gt;"
        ),
        "{page}"
    );
    assert!(
        !page.contains("http://") && !page.contains("https://"),
        "{page}"
    );
}
