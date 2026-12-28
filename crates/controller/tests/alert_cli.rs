//! The alert commands (ticket 20): `test-alert` and `silence`, run through
//! the same entry point as `pingmesh controller ...`, against a real HTTP
//! receiver and a real ClickHouse. And the `[alerts]` config.

mod support;

use std::ffi::OsString;

use pingmesh_controller::Clock;
use pingmesh_controller::config::{ControllerConfig, WebhookFormat};
use support::alerts::WebhookReceiver;
use support::*;

/// Runs `pingmesh controller <args>` (the CLI builds its own runtime, so
/// not on this thread) and says how it exited.
async fn cli(args: &[&str]) -> String {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let code = tokio::task::spawn_blocking(move || pingmesh_controller::cli_main(args))
        .await
        .unwrap();
    format!("{code:?}")
}

fn success() -> String {
    format!("{:?}", std::process::ExitCode::SUCCESS)
}

/// A config file for a Controller like `tc` with `extra` appended.
fn config_file(tc: &TestController, primary: bool, extra: &str) -> tempfile::NamedTempFile {
    let c = &tc.config.clickhouse;
    let mut text = format!(
        "primary = {primary}\n\n[http]\nbind = \"127.0.0.1:0\"\n\n[clickhouse]\nurl = \"{}\"\ndatabase = \"{}\"\nuser = \"{}\"\npassword = \"{}\"\n\n",
        c.url,
        c.database,
        c.user.as_deref().unwrap(),
        c.password.as_deref().unwrap(),
    );
    for p in &tc.config.probes {
        text += &format!(
            "[[probes]]\nmetro = \"{}\"\naddress = \"{}\"\n\n",
            p.metro, p.address
        );
    }
    text += extra;
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), text).unwrap();
    file
}

fn webhook_toml(hooks: &WebhookReceiver, name: &str, format: &str) -> String {
    format!(
        "[[alerts.webhooks]]\nname = \"{name}\"\nurl = \"{}\"\nformat = \"{format}\"\n\n",
        hooks.url(name)
    )
}

#[tokio::test]
async fn test_alert_sends_a_marked_firing_and_resolved_message_and_reports_the_http_status() {
    let hooks = WebhookReceiver::start().await;
    let tc = TestController::start(
        &["ams", "fra"],
        ManualClock::at(shown_from(recent_window_start())),
    )
    .await;
    let extra = format!(
        "{}{}",
        webhook_toml(&hooks, "ops", "json"),
        webhook_toml(&hooks, "chat", "slack")
    );
    let file = config_file(&tc, false, &extra);
    let path = file.path().to_str().unwrap();

    // A Controller that is not the Primary can test a webhook.
    assert_eq!(
        cli(&["test-alert", "--config", path, "--webhook", "ops"]).await,
        success()
    );
    let json = hooks.json("ops");
    assert_eq!(json.len(), 2);
    assert_eq!(json[0]["status"], "firing");
    assert_eq!(json[1]["status"], "resolved");
    assert!(json.iter().all(|m| m["test"] == true));
    assert_eq!(json[0]["id"], json[1]["id"]);

    // Slack's body is marked as a test in its text.
    cli(&["test-alert", "--webhook", "chat", "--config", path]).await;
    let chat = hooks.requests("chat");
    assert_eq!(chat.len(), 2);
    assert!(chat[0].1.contains("[TEST]"), "{}", chat[0].1);

    // The HTTP status is reported, and an error status fails the command.
    let config = ControllerConfig::load(file.path()).unwrap();
    let sent = pingmesh_controller::webhook::test_alert(&config.alerts, "ops")
        .await
        .unwrap();
    assert_eq!(
        sent.iter().map(|s| s.result.clone()).collect::<Vec<_>>(),
        [Ok(200), Ok(200)]
    );
    hooks.answer_with("ops", Some(500));
    let sent = pingmesh_controller::webhook::test_alert(&config.alerts, "ops")
        .await
        .unwrap();
    assert_eq!(sent[0].result, Ok(500));
    assert_ne!(
        cli(&["test-alert", "--config", path, "--webhook", "ops"]).await,
        success()
    );
    // An unknown name is an error that lists the known ones, not the URLs.
    let err = pingmesh_controller::webhook::test_alert(&config.alerts, "nope")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("ops") && err.contains("chat"), "{err}");
    assert!(!err.contains("s3cret"), "{err}");
}

#[tokio::test]
async fn silence_command_silences_a_probe_on_the_primary_only() {
    let tc = TestController::start(
        &["ams", "fra"],
        ManualClock::at(shown_from(recent_window_start())),
    )
    .await;
    let primary = config_file(&tc, true, "");
    let standby = config_file(&tc, false, "");
    let p = primary.path().to_str().unwrap();

    // Flags in any order; a Probe that is not configured is refused.
    assert_ne!(
        cli(&[
            "silence", "--config", p, "--metro", "xyz", "--for", "2h", "--reason", "x"
        ])
        .await,
        success()
    );
    assert_ne!(
        cli(&[
            "silence",
            "--config",
            standby.path().to_str().unwrap(),
            "--metro",
            "fra",
            "--for",
            "2h",
            "--reason",
            "x"
        ])
        .await,
        success(),
        "only the Primary is silenced"
    );
    assert_ne!(
        cli(&[
            "silence", "--config", p, "--metro", "fra", "--for", "soon", "--reason", "x"
        ])
        .await,
        success()
    );
    // A blank reason is refused; the stored reason is trimmed.
    assert_ne!(
        cli(&[
            "silence", "--config", p, "--metro", "fra", "--for", "2h", "--reason", "   "
        ])
        .await,
        success()
    );
    assert_eq!(
        cli(&[
            "silence", "--reason", "fan swap", "--for", "2h", "--metro", "fra", "--config", p
        ])
        .await,
        success()
    );
    // A Probe already manually silenced is refused rather than extended.
    assert_ne!(
        cli(&[
            "silence", "--config", p, "--metro", "fra", "--for", "2h", "--reason", "again"
        ])
        .await,
        success()
    );

    // The command used the real clock; so does the Controller now.
    let now = pingmesh_controller::SystemClock.now();
    tc.clock.set(now);
    let list = tc.probe_list().await;
    let until = probe_row(&list, "fra")["silenced_until"].as_i64().unwrap();
    assert!(
        (now + 7190..=now + 7210).contains(&until),
        "{until} vs {now}"
    );
    assert_eq!(probe_row(&list, "fra")["silence_reason"], "fan swap");
    assert_eq!(
        probe_row(&list, "ams")["silenced_until"],
        serde_json::Value::Null
    );
}

#[tokio::test]
async fn clear_automatic_silence_command_clears_one_stored_operation_row_on_the_primary_only() {
    let tc = TestController::start(
        &["ams", "fra"],
        ManualClock::at(shown_from(recent_window_start())),
    )
    .await;
    let now = pingmesh_controller::SystemClock.now();
    let id = format!("upgrade:fra:{now}");
    tc.exec_sql(&format!(
        "INSERT INTO silences (id, metro, source, reason, from_ts, until_ts, until_healthy, finished_at, lifted_at, heartbeat_at, released_at) \
         VALUES ('{id}', 'fra', 'upgrade', 'test operation', {now}, {}, 1, {now}, NULL, NULL, NULL)",
        now + 3600
    ))
    .await;
    let primary = config_file(&tc, true, "");
    let standby = config_file(&tc, false, "");
    let p = primary.path().to_str().unwrap();
    assert_ne!(
        cli(&[
            "clear-automatic-silence",
            "--config",
            standby.path().to_str().unwrap(),
            "--metro",
            "fra",
            "--id",
            &id
        ])
        .await,
        success(),
        "only the Primary clears automatic Silences"
    );
    assert_eq!(
        cli(&[
            "clear-automatic-silence",
            "--config",
            p,
            "--metro",
            "fra",
            "--id",
            &id
        ])
        .await,
        success()
    );
    let events = tc
        .sql(&format!(
            "SELECT kind, at FROM silence_events WHERE id = '{id}' ORDER BY kind"
        ))
        .await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["kind"], "released");
    assert!(events[0]["at"].as_i64().unwrap() > 0);
    let rows = tc
        .sql(&format!(
            "SELECT ifNull(lifted_at, -1) AS lifted FROM silences FINAL WHERE id = '{id}'"
        ))
        .await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["lifted"], -1);
    assert_ne!(
        cli(&[
            "clear-automatic-silence",
            "--config",
            p,
            "--metro",
            "fra",
            "--id",
            "upgrade:fra:0"
        ])
        .await,
        success()
    );
}

#[test]
fn the_alerts_config_has_defaults_and_rejects_nonsense_without_echoing_secrets() {
    let base =
        "[http]\nbind = \"127.0.0.1:1\"\n[clickhouse]\nurl = \"http://x\"\ndatabase = \"d\"\n";
    let c = ControllerConfig::from_toml(&format!(
        "{base}[alerts]\nheartbeat_url = \"https://hb.example/ping/s3cret\"\n\n[[alerts.webhooks]]\nname = \"a\"\nurl = \"https://chat.example/hook/s3cret\"\nformat = \"slack\"\n"
    ))
    .unwrap();
    let a = &c.alerts;
    assert_eq!(
        (
            a.fire_after_windows,
            a.resolve_after_windows,
            a.probe_lost_after_windows
        ),
        (3, 15, 3)
    );
    let w = &a.webhooks[0];
    assert_eq!(w.format, WebhookFormat::Slack);
    assert_eq!(
        w.min_severity,
        pingmesh_controller::alerts::AlertSeverity::Red
    );
    assert_eq!(w.kinds.len(), 2);
    assert_eq!(w.repeat_every, None);
    assert_eq!(a.min_firing_alerts_per_metro, 1);
    assert!(!format!("{c:?}").contains("s3cret"), "Debug hides the URLs");

    let c = ControllerConfig::from_toml(&format!(
        "{base}[alerts]\nmin_firing_alerts_per_metro = 4\n"
    ))
    .unwrap();
    assert_eq!(c.alerts.min_firing_alerts_per_metro, 4);

    for bad in [
        "[alerts]\nmin_firing_alerts_per_metro = 0\n",
        "[[alerts.webhooks]]\nname = \"a\"\nurl = \"ftp://x\"\nformat = \"json\"\n",
        "[[alerts.webhooks]]\nname = \"a\"\nurl = \"http://x\"\nformat = \"json\"\nrepeat_every = \"often\"\n",
        "[[alerts.webhooks]]\nname = \"a\"\nurl = \"http://x\"\nformat = \"xml\"\n",
        "[[alerts.webhooks]]\nname = \"a\"\nurl = \"http://x\"\nformat = \"json\"\n[[alerts.webhooks]]\nname = \"a\"\nurl = \"http://y\"\nformat = \"json\"\n",
        "[alerts]\nfire_after_windows = 0\n",
    ] {
        assert!(
            ControllerConfig::from_toml(&format!("{base}{bad}")).is_err(),
            "{bad}"
        );
    }
}
