//! Seam 2 support for alert webhooks: a real HTTP receiver on 127.0.0.1
//! that records what it is sent and can be told to fail, so tests see the
//! Controller's real HTTP requests (no mocked client).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use pingmesh_controller::config::{WebhookConfig, WebhookFormat};
use serde_json::Value;

use super::{FakeAgents, answered, times, unanswered, window, with_lost};

#[derive(Default)]
struct Inner {
    /// Per webhook: (Authorization header if any, body, answered 2xx) of
    /// every request.
    requests: HashMap<String, Vec<(Option<String>, String, bool)>>,
    /// Per webhook: the status it answers with (200 if absent).
    answer: HashMap<String, u16>,
    heartbeats: usize,
}

/// A fake webhook endpoint: `POST /hook/<name>` and `GET /heartbeat`.
pub struct WebhookReceiver {
    base: String,
    inner: Arc<Mutex<Inner>>,
    task: tokio::task::JoinHandle<()>,
}

type Shared = Arc<Mutex<Inner>>;

async fn hook(
    State(s): State<Shared>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: String,
) -> StatusCode {
    let mut i = s.lock().unwrap();
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let status = *i.answer.get(&name).unwrap_or(&200);
    i.requests
        .entry(name)
        .or_default()
        .push((auth, body, (200..300).contains(&status)));
    StatusCode::from_u16(status).unwrap()
}

async fn heartbeat(State(s): State<Shared>) -> StatusCode {
    s.lock().unwrap().heartbeats += 1;
    StatusCode::OK
}

impl WebhookReceiver {
    pub async fn start() -> Self {
        let inner = Shared::default();
        let app = Router::new()
            .route("/hook/{name}", post(hook))
            .route("/heartbeat", get(heartbeat))
            .with_state(inner.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self { base, inner, task }
    }

    /// The URL of the webhook `name` (it holds a made-up secret).
    pub fn url(&self, name: &str) -> String {
        format!("{}/hook/{name}?token=s3cret-{name}", self.base)
    }

    pub fn heartbeat_url(&self) -> String {
        format!("{}/heartbeat?key=hb-s3cret", self.base)
    }

    /// A webhook config for `name` pointing here.
    pub fn webhook(&self, name: &str, format: WebhookFormat) -> WebhookConfig {
        WebhookConfig {
            name: name.into(),
            url: self.url(name),
            format,
            min_severity: pingmesh_controller::alerts::AlertSeverity::Red,
            kinds: vec![
                pingmesh_controller::alerts::AlertKind::Network,
                pingmesh_controller::alerts::AlertKind::ProbeLost,
            ],
            repeat_every: None,
            auth_header: None,
        }
    }

    /// Answer `name`'s requests with `status` (`None`: 200 again).
    pub fn answer_with(&self, name: &str, status: Option<u16>) {
        let mut i = self.inner.lock().unwrap();
        match status {
            Some(s) => i.answer.insert(name.to_string(), s),
            None => i.answer.remove(name),
        };
    }

    /// How many requests `name` got, answered or not.
    pub fn attempts(&self, name: &str) -> usize {
        self.inner
            .lock()
            .unwrap()
            .requests
            .get(name)
            .map_or(0, Vec::len)
    }

    /// The requests `name` got and answered 2xx, as (Authorization, body).
    pub fn requests(&self, name: &str) -> Vec<(Option<String>, String)> {
        self.inner
            .lock()
            .unwrap()
            .requests
            .get(name)
            .into_iter()
            .flatten()
            .filter(|(_, _, ok)| *ok)
            .map(|(a, b, _)| (a.clone(), b.clone()))
            .collect()
    }

    /// The JSON bodies `name` got (json format), oldest first.
    pub fn json(&self, name: &str) -> Vec<Value> {
        self.requests(name)
            .into_iter()
            .map(|(_, b)| serde_json::from_str(&b).expect("a JSON body"))
            .collect()
    }

    /// `(id, status, resolution)` of each json message `name` got.
    pub fn events(&self, name: &str) -> Vec<(String, String, Option<String>)> {
        self.json(name)
            .iter()
            .map(|m| {
                (
                    m["id"].as_str().unwrap().to_string(),
                    m["status"].as_str().unwrap().to_string(),
                    m["resolution"].as_str().map(str::to_string),
                )
            })
            .collect()
    }

    pub fn heartbeats(&self) -> usize {
        self.inner.lock().unwrap().heartbeats
    }
}

impl Drop for WebhookReceiver {
    fn drop(&mut self) {
        self.task.abort();
    }
}

// ---------------------------------------------------------------- scenarios

/// How a Pair did in a Window. Red is 14% loss, Yellow 1.7%, so no
/// expected value depends on histogram bucket edges.
#[derive(Clone, Copy, PartialEq)]
pub enum Q {
    Fine,
    Yellow,
    Red,
    Unreachable,
}

pub fn pair(dst: &str, q: Q) -> pingmesh_export::PairWindow {
    let fine = answered(dst, &times(60, 20.0));
    match q {
        Q::Fine => fine,
        Q::Yellow => with_lost(answered(dst, &times(59, 20.0)), 1),
        Q::Red => with_lost(fine, 10),
        Q::Unreachable => unanswered(dst, 60),
    }
}

/// The start of Window `k` after `w0`.
pub fn at(w0: i64, k: i64) -> i64 {
    w0 + 60 * k
}

/// Every Probe of `probes` not in `silent` finishes Window `k` with a Pair
/// to each of the others; `quality(src, dst)` says how each did.
pub fn finish_all(
    agents: &FakeAgents,
    probes: &[&str],
    w0: i64,
    k: i64,
    quality: &dyn Fn(&str, &str) -> Q,
    silent: &[&str],
) {
    for src in probes {
        if silent.contains(src) {
            continue;
        }
        let pairs = probes
            .iter()
            .filter(|d| *d != src)
            .map(|d| pair(d, quality(src, d)))
            .collect();
        agents.finish(window(src, at(w0, k), pairs));
    }
}
