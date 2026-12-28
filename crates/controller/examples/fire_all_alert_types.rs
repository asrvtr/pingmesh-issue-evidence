//! Posts one sample of every kind of Alert the evaluator can produce to a Slack
//! (or Mattermost) incoming webhook, so you can see what each looks like in the channel.
//!
//! ```sh
//! PINGMESH_SLACK_WEBHOOK='https://hooks.slack.com/services/...' \
//!   cargo run --example fire_all_alert_types -p pingmesh-controller
//! ```
//!
//! The URL is read from the environment and never printed. Every message is marked
//! `test: true`, so Slack shows `[TEST]` in front of it.
//!
//! This does not run the evaluator (that needs ClickHouse and Windows of data). It builds
//! each message the way `alerts.rs` does, with the same titles, severities, ids and
//! resolutions, and renders it with the real `AlertMessage::render`. Keep the table below in
//! step with `network_candidate`, `lost_candidates` and the collapse code in `alerts.rs`.
//! `webhook::test_alert` (what `pingmesh controller test-alert` runs) is sent as well.

use std::time::Duration;

use pingmesh_controller::alerts::{AlertKind, AlertSeverity};
use pingmesh_controller::config::{AlertsConfig, WebhookConfig, WebhookFormat};
use pingmesh_controller::webhook::{AlertMessage, PairRef};

struct Sample {
    what: &'static str,
    subject: &'static str,
    kind: AlertKind,
    severity: AlertSeverity,
    title: &'static str,
    probe: Option<&'static str>,
    pair: Option<(&'static str, &'static str)>,
    mesh: Option<&'static str>,
    /// How it later resolves: `recovered` or `superseded by ...`.
    resolution: &'static str,
}

const SAMPLES: &[Sample] = &[
    Sample {
        what: "Pair, unreachable, one way",
        subject: "ipv4/tcp/pair:ams>fra",
        kind: AlertKind::Network,
        severity: AlertSeverity::Unreachable,
        title: "Pair ams -> fra is unreachable",
        probe: None,
        pair: Some(("ams", "fra")),
        mesh: Some("ipv4"),
        resolution: "superseded by Probe fra",
    },
    Sample {
        what: "Pair, red, both directions (IPv6)",
        subject: "ipv6/tcp/pair:lhr>nrt",
        kind: AlertKind::Network,
        severity: AlertSeverity::Red,
        title: "Pair lhr -> nrt is degraded (both directions)",
        probe: None,
        pair: Some(("lhr", "nrt")),
        mesh: Some("ipv6"),
        resolution: "recovered",
    },
    Sample {
        what: "Probe sick, unreachable",
        subject: "ipv4/tcp/probe:fra",
        kind: AlertKind::Network,
        severity: AlertSeverity::Unreachable,
        title: "Probe fra is sick: 118 of 118 Pairs are bad",
        probe: Some("fra"),
        pair: None,
        mesh: Some("ipv4"),
        resolution: "recovered",
    },
    Sample {
        what: "Probe sick, red",
        subject: "ipv4/tcp/probe:sgp",
        kind: AlertKind::Network,
        severity: AlertSeverity::Red,
        title: "Probe sgp is sick: 41 of 118 Pairs are bad",
        probe: Some("sgp"),
        pair: None,
        mesh: Some("ipv4"),
        resolution: "recovered",
    },
    Sample {
        what: "Host-suspect",
        subject: "ipv4/tcp/host_suspect:syd",
        kind: AlertKind::Network,
        severity: AlertSeverity::Red,
        title: "Probe syd is Host-suspect and its outbound Pairs are bad (its host may be the cause)",
        probe: Some("syd"),
        pair: None,
        mesh: Some("ipv4"),
        resolution: "recovered",
    },
    Sample {
        what: "Widespread network problem",
        subject: "ipv4/tcp/widespread",
        kind: AlertKind::Network,
        severity: AlertSeverity::Unreachable,
        title: "Widespread network problem: 20 of 32 Probes are sick",
        probe: None,
        pair: None,
        mesh: Some("ipv4"),
        resolution: "recovered",
    },
    Sample {
        what: "Probe lost",
        subject: "lost:nrt",
        kind: AlertKind::ProbeLost,
        severity: AlertSeverity::Red,
        title: "Probe nrt is lost: the Controller has no Windows from it",
        probe: Some("nrt"),
        pair: None,
        mesh: None,
        resolution: "recovered",
    },
    Sample {
        what: "Most Probes lost",
        subject: "lost:fleet",
        kind: AlertKind::ProbeLost,
        severity: AlertSeverity::Red,
        title: "Most Probes are lost (20 of 32): the Controller has no Windows from them",
        probe: None,
        pair: None,
        mesh: None,
        resolution: "superseded by a widespread problem",
    },
];

fn message(
    s: &Sample,
    status: &'static str,
    started: i64,
    now: i64,
    repeat: bool,
    resolution: Option<&str>,
) -> AlertMessage {
    AlertMessage {
        id: format!("{}@{started}", s.subject),
        group_key: format!("{}@{started}", s.subject),
        status,
        kind: s.kind,
        severity: s.severity,
        title: s.title.to_string(),
        probe: s.probe.map(String::from),
        pair: s.pair.map(|(a, b)| PairRef {
            source: a.into(),
            destination: b.into(),
        }),
        mesh: s.mesh.map(String::from),
        protocol: s.mesh.map(|_| "tcp".to_string()),
        started_at: started,
        resolved_at: (status == "resolved").then_some(now),
        resolution: resolution.map(String::from),
        repeat,
        test: true,
        links: None,
        // Firing Pair Alerts show what a real one carries: a sample mtr report.
        traces: match (status, s.pair, s.mesh) {
            ("firing", Some((a, b)), Some(mesh)) => vec![pingmesh_controller::webhook::TraceReport {
                source: a.into(),
                destination: b.into(),
                mesh: mesh.into(),
                protocol: "tcp".into(),
                traced_at: started,
                path_changed: false,
                loss_starts_at_hop: Some(3),
                verdict: "2.0% loss to the destination, running on from hop 3: a real loss signal.".into(),
                report: "Start: sample\nHOST: sample                 Loss%   Snt   Last   Avg  Best  Wrst StDev\n  1.|-- 192.0.2.1            0.0%    10    0.4   0.5   0.4   0.9   0.2\n  2.|-- 198.51.100.7         0.0%    10   12.1  12.3  11.9  13.0   0.3\n  3.|-- 198.51.100.20        4.0%    10  141.0 142.2 140.8 150.1   2.9\n  4.|-- 203.0.113.9          4.0%    10  143.1 143.9 142.9 151.0   2.4\n"
                    .into(),
            }],
            _ => Vec::new(),
        },
        incident: None,
        escalation: false,
    }
}

async fn send(client: &reqwest::Client, url: &str, label: &str, body: String) -> bool {
    let r = client
        .post(url)
        .header("Content-Type", "application/json")
        .body(body)
        .timeout(Duration::from_secs(10))
        .send()
        .await;
    let ok = match &r {
        Ok(resp) => resp.status().is_success(),
        Err(_) => false,
    };
    match r {
        Ok(resp) => println!("{:<52} HTTP {}", label, resp.status().as_u16()),
        // Never print the error itself: reqwest puts the URL in it.
        Err(e) => println!(
            "{:<52} failed ({})",
            label,
            if e.is_connect() { "connection refused or blocked" } else if e.is_timeout() { "timed out" } else { "request error" }
        ),
    }
    tokio::time::sleep(Duration::from_millis(1200)).await; // Slack allows about 1 message a second
    ok
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let url = std::env::var("PINGMESH_SLACK_WEBHOOK")
        .map_err(|_| anyhow::anyhow!("set PINGMESH_SLACK_WEBHOOK to the webhook URL"))?;
    let client = reqwest::Client::new();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    let started = now / 60 * 60 - 3 * 60;
    let slack = WebhookFormat::Slack;
    let mut failures = 0;

    send(
        &client,
        &url,
        "announcement",
        serde_json::json!({"text": ":test_tube: Pingmesh: sending one sample of every alert type (all marked [TEST]). Nothing is wrong."}).to_string(),
    )
    .await;

    println!("--- firing, one per alert type");
    for s in SAMPLES {
        let ok = send(&client, &url, &format!("FIRING   {}", s.what), message(s, "firing", started, now, false, None).render(slack)).await;
        failures += usize::from(!ok);
    }
    println!("--- a firing Alert sent again (repeat_every)");
    let ok = send(&client, &url, "FIRING (still)  Probe sick, unreachable", message(&SAMPLES[2], "firing", started, now, true, None).render(slack)).await;
    failures += usize::from(!ok);

    println!("--- resolved: recovered, and superseded");
    for s in SAMPLES {
        let label = format!("RESOLVED {} ({})", s.what, if s.resolution.starts_with("superseded") { "superseded" } else { "recovered" });
        let ok = send(&client, &url, &label, message(s, "resolved", started, now + 300, false, Some(s.resolution)).render(slack)).await;
        failures += usize::from(!ok);
    }

    println!("--- what `pingmesh controller test-alert` sends");
    let cfg = AlertsConfig {
        webhooks: vec![WebhookConfig {
            name: "slack-test".into(),
            url: url.clone(),
            format: slack,
            min_severity: AlertSeverity::Red,
            kinds: vec![AlertKind::Network, AlertKind::ProbeLost],
            repeat_every: None,
            auth_header: None,
        }],
        ..AlertsConfig::default()
    };
    for t in pingmesh_controller::webhook::test_alert(&cfg, "slack-test").await? {
        println!("test-alert {:<41} {:?}", t.status, t.result);
        failures += usize::from(t.result != Ok(200));
    }

    if failures > 0 {
        anyhow::bail!("{failures} message(s) were not accepted");
    }
    println!("all messages accepted");
    Ok(())
}
