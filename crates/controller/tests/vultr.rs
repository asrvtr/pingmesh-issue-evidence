//! The production Cloud, [`VultrCloud`], against a fake Vultr API on
//! localhost that serves recorded responses and records every request.
//!
//! Fixtures (`tests/fixtures/vultr/`):
//! - `regions.json`, `plans.json`, `availability-*.json`: captured from the
//!   live public API (`GET /v2/regions`, `/v2/plans`,
//!   `/v2/regions/{id}/availability`; no key needed) on 2026-12-19, then
//!   trimmed to a few entries.
//! - `unverified/`: written by hand from the API's documented shapes
//!   (instances, and the Firewall Group endpoints `/firewalls` and
//!   `/firewalls/{id}/rules`), because no API key was available. Not captured responses: replace them
//!   with real ones once a key is available.

mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::IntoResponse;
use base64::Engine;
use pingmesh_controller::VultrCloud;
use pingmesh_controller::cloud::{Cloud, FirewallRule, IpFamily};
use pingmesh_controller::fleet::select_plan;
use serde_json::{Value, json};
use support::*;

fn fixture(name: &str) -> String {
    let path = format!("{}/tests/fixtures/vultr/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// One request the fake API received.
#[derive(Clone, Debug)]
struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    authorization: Option<String>,
    body: String,
}

/// A fake Vultr API: answers `(method, path)` (or `(method, path,
/// cursor)`) from what the test set, 404 otherwise.
#[derive(Clone, Default)]
struct FakeVultr {
    routes: Arc<Mutex<HashMap<String, (u16, String)>>>,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl FakeVultr {
    fn route_key(method: &str, path: &str, cursor: Option<&str>) -> String {
        format!("{method} {path} {}", cursor.unwrap_or(""))
    }

    fn answer(&self, method: &str, path: &str, status: u16, body: impl Into<String>) {
        self.answer_page(method, path, None, status, body);
    }

    fn answer_page(
        &self,
        method: &str,
        path: &str,
        cursor: Option<&str>,
        status: u16,
        body: impl Into<String>,
    ) {
        self.routes
            .lock()
            .unwrap()
            .insert(Self::route_key(method, path, cursor), (status, body.into()));
    }

    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }

    fn requests_to(&self, method: &str, path: &str) -> Vec<Request> {
        self.requests()
            .into_iter()
            .filter(|r| r.method == method && r.path == path)
            .collect()
    }

    /// Serves on a free loopback port; returns the API root (`.../v2`).
    async fn start(&self) -> String {
        let app = axum::Router::new()
            .fallback(handle)
            .with_state(self.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v2", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    }
}

async fn handle(
    State(fake): State<FakeVultr>,
    method: Method,
    uri: Uri,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let path = uri.path().trim_start_matches("/v2").to_string();
    fake.requests.lock().unwrap().push(Request {
        method: method.to_string(),
        path: path.clone(),
        query: query.clone(),
        authorization: headers
            .get("authorization")
            .map(|v| v.to_str().unwrap().to_string()),
        body: String::from_utf8_lossy(&body).into_owned(),
    });
    let routes = fake.routes.lock().unwrap();
    let found = routes
        .get(&FakeVultr::route_key(
            method.as_str(),
            &path,
            query.get("cursor").map(String::as_str),
        ))
        .or_else(|| routes.get(&FakeVultr::route_key(method.as_str(), &path, None)));
    match found {
        Some((status, body)) => (
            StatusCode::from_u16(*status).unwrap(),
            [("content-type", "application/json")],
            body.clone(),
        ),
        None => (
            StatusCode::NOT_FOUND,
            [("content-type", "application/json")],
            json!({"error": "not found", "status": 404}).to_string(),
        ),
    }
}

/// The public listings, as the live API serves them.
fn serve_public(fake: &FakeVultr) {
    fake.answer("GET", "/regions", 200, fixture("regions.json"));
    fake.answer("GET", "/plans", 200, fixture("plans.json"));
    for r in ["ewr", "sao", "sea"] {
        fake.answer(
            "GET",
            &format!("/regions/{r}/availability"),
            200,
            fixture(&format!("availability-{r}.json")),
        );
    }
}

#[tokio::test]
async fn regions_follow_the_cursor_through_every_page_without_a_key() {
    let fake = FakeVultr::default();
    // The captured list, served as two pages the way the API pages it.
    let all: Value = serde_json::from_str(&fixture("regions.json")).unwrap();
    let regions = all["regions"].as_array().unwrap();
    let (first, rest) = regions.split_at(3);
    fake.answer(
        "GET",
        "/regions",
        200,
        json!({"regions": first, "meta": {"total": 5, "links": {"next": "bmV4dF9fYmxy", "prev": ""}}})
            .to_string(),
    );
    fake.answer_page(
        "GET",
        "/regions",
        Some("bmV4dF9fYmxy"),
        200,
        json!({"regions": rest, "meta": {"total": 5, "links": {"next": "", "prev": "cHJldg"}}})
            .to_string(),
    );
    let cloud = VultrCloud::new(&fake.start().await, None).unwrap();

    let got = cloud.regions().await.unwrap();

    let ids: Vec<&str> = got.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["ams", "ewr", "fra", "sao", "sea"]);
    assert_eq!(got[0].city, "Amsterdam");
    assert_eq!(got[0].continent, "Europe");
    assert_eq!(got[3].continent, "South America");
    let reqs = fake.requests_to("GET", "/regions");
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].query.get("cursor"), None);
    assert_eq!(
        reqs[1].query.get("cursor").map(String::as_str),
        Some("bmV4dF9fYmxy")
    );
    assert!(reqs.iter().all(|r| r.query.contains_key("per_page")));
    assert!(reqs.iter().all(|r| r.authorization.is_none()));
}

#[tokio::test]
async fn plans_in_a_metro_are_its_available_plans_priced_there() {
    let fake = FakeVultr::default();
    serve_public(&fake);
    let cloud = VultrCloud::new(&fake.start().await, None).unwrap();

    // ewr (captured): the IPv6-only plan is cheapest; the bare-metal plan
    // is not in /plans; voc and vx1 are dedicated.
    let ewr = cloud.plans_in("ewr").await.unwrap();
    let summary: Vec<(&str, u64, u64, bool, bool)> = ewr
        .iter()
        .map(|p| {
            (
                p.id.as_str(),
                p.monthly_cost_cents,
                p.ram_mb,
                p.shared_cpu,
                p.public_ipv4,
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("vc2-1c-0.5gb-v6", 250, 512, true, false),
            ("vc2-1c-0.5gb", 350, 512, true, true),
            ("vc2-1c-1gb", 500, 1024, true, true),
            ("vhf-1c-1gb", 600, 1024, true, true),
            ("vhp-1c-1gb-amd", 600, 1024, true, true),
            ("voc-c-1c-2gb-25s-amd", 2800, 2048, false, true),
            ("vx1-c-2c-4g", 2920, 4096, false, true),
        ]
    );
    assert_eq!(select_plan(&ewr).unwrap().id, "vc2-1c-0.5gb");

    // sao has its own prices.
    let sao = cloud.plans_in("sao").await.unwrap();
    let vc2 = sao.iter().find(|p| p.id == "vc2-1c-1gb").unwrap();
    assert_eq!(vc2.monthly_cost_cents, 750);
    assert_eq!(select_plan(&sao).unwrap().id, "vc2-1c-1gb");

    // sea offers the free-tier plan (one per account): not offered here.
    let sea = cloud.plans_in("sea").await.unwrap();
    assert!(sea.iter().all(|p| !p.id.ends_with("-free")), "{sea:?}");
    assert_eq!(select_plan(&sea).unwrap().id, "vc2-1c-1gb");

    // A site the API cannot serve is an error, with the API's message.
    fake.answer(
        "GET",
        "/regions/xyz1/availability",
        401,
        json!({"error": "Invalid API token.", "status": 401}).to_string(),
    );
    let err = cloud.plans_in("xyz1").await.unwrap_err();
    assert!(err.0.contains("Invalid API token."), "{err}");
}

#[tokio::test]
async fn the_fleet_is_listed_with_the_key_by_tag_and_its_addresses_come_from_the_instances() {
    let fake = FakeVultr::default();
    fake.answer(
        "GET",
        "/instances",
        200,
        fixture("unverified/instances.json"),
    );
    let base = fake.start().await;

    let cloud = VultrCloud::new(&base, Some("test-key-not-real".into())).unwrap();
    let fleet = cloud.instances("pingmesh").await.unwrap();

    let reqs = fake.requests_to("GET", "/instances");
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0].authorization.as_deref(),
        Some("Bearer test-key-not-real")
    );
    assert_eq!(
        reqs[0].query.get("tag").map(String::as_str),
        Some("pingmesh")
    );
    // The untagged VM in ams is not a Probe, even if the filter let it through.
    let regions: Vec<&str> = fleet.iter().map(|i| i.region.as_str()).collect();
    assert_eq!(regions, ["ewr", "fra"]);
    assert_eq!(fleet[0].id, "cb676a46-66fd-4dfb-b839-443f2e6c0b60");
    assert_eq!(fleet[0].plan, "vc2-1c-1gb");
    assert_eq!(fleet[0].ipv4, Some("203.0.113.10".parse().unwrap()));
    assert_eq!(
        fleet[0].ipv6,
        Some("2001:db8:1000:0:5400:4ff:fe00:1".parse().unwrap())
    );
    // Still being created: no addresses yet.
    assert_eq!(fleet[1].ipv4, None);
    assert_eq!(fleet[1].ipv6, None);

    // Without a key, the private calls fail before any request.
    let keyless = VultrCloud::new(&base, None).unwrap();
    let err = keyless.instances("pingmesh").await.unwrap_err();
    assert!(err.0.contains("VULTR_API_KEY"), "{err}");
    assert_eq!(fake.requests_to("GET", "/instances").len(), 1);

    // A rejected key is an error with the API's message.
    fake.answer(
        "GET",
        "/instances",
        401,
        json!({"error": "Invalid API token.", "status": 401}).to_string(),
    );
    let err = cloud.instances("pingmesh").await.unwrap_err();
    assert!(err.0.contains("Invalid API token."), "{err}");
}

#[tokio::test]
async fn the_primary_creates_probes_and_deletes_extras_through_the_api() {
    let fake = FakeVultr::default();
    serve_public(&fake);
    // The fleet: nothing in ewr yet, and an extra Probe in ams.
    let extra_id = "9b0e5f43-58a0-4a65-9f7e-2a0b0d8e1c11";
    let listing = json!({
        "instances": [{
            "id": extra_id, "region": "ams", "plan": "vc2-1c-1gb", "label": "pingmesh-ams",
            "main_ip": "203.0.113.30", "v6_main_ip": "", "tags": ["pingmesh"], "status": "active"
        }],
        "meta": {"total": 1, "links": {"next": "", "prev": ""}}
    });
    fake.answer("GET", "/instances", 200, listing.to_string());
    fake.answer(
        "POST",
        "/instances",
        202,
        fixture("unverified/create-instance.json"),
    );
    fake.answer("DELETE", &format!("/instances/{extra_id}"), 204, "");
    let base = fake.start().await;
    let cloud = VultrCloud::new(&base, Some("test-key-not-real".into())).unwrap();
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![metro("ewr", "New Jersey", "North America")],
        ManualClock::at(recent_window_start()),
        &agents,
        Arc::new(cloud),
        |c| c.primary = true,
    )
    .await;

    c.reconcile().await;

    let posts = fake.requests_to("POST", "/instances");
    assert_eq!(posts.len(), 1);
    assert_eq!(
        posts[0].authorization.as_deref(),
        Some("Bearer test-key-not-real")
    );
    let body: Value = serde_json::from_str(&posts[0].body).unwrap();
    assert_eq!(body["region"], "ewr");
    assert_eq!(body["plan"], "vc2-1c-0.5gb");
    assert_eq!(body["os_id"], OS_ID);
    assert_eq!(body["label"], "pingmesh-ewr");
    assert_eq!(body["hostname"], "pingmesh-ewr");
    assert_eq!(body["tags"], json!(["pingmesh"]));
    assert_eq!(body["enable_ipv6"], true);
    let user_data = base64::engine::general_purpose::STANDARD
        .decode(body["user_data"].as_str().unwrap())
        .unwrap();
    let user_data = String::from_utf8(user_data).unwrap();
    assert!(user_data.starts_with("#cloud-config\n"), "{user_data}");
    for key in CONTROLLER_KEYS {
        assert!(user_data.contains(key), "{user_data}");
    }
    // Never deleted by the reconcile; only by the command.
    assert_eq!(
        fake.requests()
            .iter()
            .filter(|r| r.method == "DELETE")
            .count(),
        0
    );
    let role = c.controller.primary_role().unwrap();
    let deleted = c.controller.delete_probe(&role, "ams").await.unwrap();
    assert_eq!(deleted, extra_id);
    let deletes = fake.requests_to("DELETE", &format!("/instances/{extra_id}"));
    assert_eq!(deletes.len(), 1);
    assert_eq!(
        deletes[0].authorization.as_deref(),
        Some("Bearer test-key-not-real")
    );
}

/// `m` at a position (the seed command also writes the Map's coordinates).
fn at(
    m: pingmesh_controller::config::MetroConfig,
    latitude: f64,
    longitude: f64,
) -> pingmesh_controller::config::MetroConfig {
    pingmesh_controller::config::MetroConfig {
        latitude: Some(latitude),
        longitude: Some(longitude),
        ..m
    }
}

#[tokio::test]
async fn the_seed_command_writes_the_public_regions_from_the_api_into_the_config() {
    let fake = FakeVultr::default();
    serve_public(&fake);
    let base = fake.start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("controller.toml");
    std::fs::write(
        &path,
        format!(
            "# The Primary, in ewr.\nprimary = true\n\n[http]\nbind = \"127.0.0.1:0\"\n\n\
             [clickhouse]\nurl = \"http://127.0.0.1:1\"\ndatabase = \"pingmesh\"\n\n\
             [fleet]\ninventory = \"vultr\"\nos_id = 2284 # Ubuntu 24.04\ncontroller_ssh_keys = [\"{}\"]\n\n\
             [fleet.vultr]\napi_url = \"{base}\"\n",
            CONTROLLER_KEYS[0]
        ),
    )
    .unwrap();

    let out = tokio::process::Command::new(pingmesh_testkit::pingmesh_binary())
        .args(["controller", "seed-metros", "--config"])
        .arg(&path)
        .env_remove("VULTR_API_KEY")
        .output()
        .await
        .unwrap();

    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let config = pingmesh_controller::config::ControllerConfig::load(&path).unwrap();
    assert_eq!(
        config.fleet.metros,
        [
            at(metro("ams", "Amsterdam", "Europe"), 52.3676, 4.9041),
            at(
                metro("ewr", "New Jersey", "North America"),
                40.7357,
                -74.1724
            ),
            at(metro("fra", "Frankfurt", "Europe"), 50.1109, 8.6821),
            at(
                metro("sao", "São Paulo", "South America"),
                -23.5505,
                -46.6333
            ),
            at(metro("sea", "Seattle", "North America"), 47.6062, -122.3321),
        ]
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("# The Primary, in ewr."), "{text}");
    assert!(text.contains("# Ubuntu 24.04"), "{text}");
    assert!(config.primary);
    assert!(
        fake.requests().iter().all(|r| r.method == "GET"),
        "{:?}",
        fake.requests()
    );
}

#[tokio::test]
async fn a_rebuild_creates_the_new_vm_first_and_deletes_the_old_one_only_once_it_exists() {
    let old_id = "9b0e5f43-58a0-4a65-9f7e-2a0b0d8e1c22";
    let listing = json!({
        "instances": [{
            "id": old_id, "region": "ewr", "plan": "vc2-1c-0.5gb", "label": "pingmesh-ewr",
            "main_ip": "203.0.113.40", "v6_main_ip": "", "tags": ["pingmesh"], "status": "active"
        }],
        "meta": {"total": 1, "links": {"next": "", "prev": ""}}
    });
    let start = |fake: FakeVultr| async move {
        let c = TestController::start_fleet(
            vec![metro("ewr", "New Jersey", "North America")],
            ManualClock::at(recent_window_start()),
            &FakeAgents::default(),
            Arc::new(
                VultrCloud::new(&fake.start().await, Some("test-key-not-real".into())).unwrap(),
            ),
            |c| c.primary = true,
        )
        .await;
        let role = c.controller.primary_role().unwrap();
        (c, role)
    };

    // The create works: POST, then DELETE of the old one.
    let fake = FakeVultr::default();
    fake.answer("GET", "/instances", 200, listing.to_string());
    fake.answer(
        "POST",
        "/instances",
        202,
        fixture("unverified/create-instance.json"),
    );
    fake.answer("DELETE", &format!("/instances/{old_id}"), 204, "");
    let (c, role) = start(fake.clone()).await;
    let done = c.controller.rebuild_probe(&role, "ewr").await.unwrap();
    assert_eq!(done.old_instance_id, old_id);
    assert_eq!(done.new_instance_id, "d1e2f3a4-0000-4000-8000-000000000001");
    let order: Vec<(String, String)> = fake
        .requests()
        .into_iter()
        .filter(|r| r.method != "GET")
        .map(|r| (r.method, r.path))
        .collect();
    assert_eq!(
        order,
        [
            ("POST".to_string(), "/instances".to_string()),
            ("DELETE".to_string(), format!("/instances/{old_id}")),
        ]
    );
    let body: Value =
        serde_json::from_str(&fake.requests_to("POST", "/instances")[0].body).unwrap();
    // The same plan as the VM it replaces, in the same Metro.
    assert_eq!(
        (body["region"].as_str(), body["plan"].as_str()),
        (Some("ewr"), Some("vc2-1c-0.5gb"))
    );

    // The create fails: the old VM is not touched.
    let fake = FakeVultr::default();
    fake.answer("GET", "/instances", 200, listing.to_string());
    fake.answer(
        "POST",
        "/instances",
        400,
        json!({"error": "Server add failed: plan unavailable", "status": 400}).to_string(),
    );
    fake.answer("DELETE", &format!("/instances/{old_id}"), 204, "");
    let (c, role) = start(fake.clone()).await;
    let err = c.controller.rebuild_probe(&role, "ewr").await.unwrap_err();
    assert!(format!("{err:#}").contains("plan unavailable"), "{err:#}");
    assert!(
        fake.requests_to("DELETE", &format!("/instances/{old_id}"))
            .is_empty()
    );

    // The delete fails after the create: the error names both VMs, and no
    // Rebuild is recorded (the next reconcile notices the new instance).
    let fake = FakeVultr::default();
    fake.answer("GET", "/instances", 200, listing.to_string());
    fake.answer(
        "POST",
        "/instances",
        202,
        fixture("unverified/create-instance.json"),
    );
    fake.answer(
        "DELETE",
        &format!("/instances/{old_id}"),
        500,
        json!({"error": "boom", "status": 500}).to_string(),
    );
    let (c, role) = start(fake.clone()).await;
    let err = format!(
        "{:#}",
        c.controller.rebuild_probe(&role, "ewr").await.unwrap_err()
    );
    assert!(
        err.contains(old_id) && err.contains("d1e2f3a4-0000-4000-8000-000000000001"),
        "{err}"
    );
}

const GROUP_ID: &str = "5e6a1f0c-2d3b-4c4d-8e9f-0a1b2c3d4e5f";

fn tcp_rule(ip: &str, size: u8, port: &str) -> FirewallRule {
    let subnet: std::net::IpAddr = ip.parse().unwrap();
    FirewallRule {
        family: IpFamily::of(subnet),
        protocol: "tcp".into(),
        port: port.into(),
        subnet,
        subnet_size: size,
        source: String::new(),
    }
}

#[tokio::test]
async fn firewall_groups_and_their_rules_are_read_with_ids_families_and_sources() {
    let fake = FakeVultr::default();
    fake.answer(
        "GET",
        "/firewalls",
        200,
        fixture("unverified/firewall-groups.json"),
    );
    fake.answer(
        "GET",
        &format!("/firewalls/{GROUP_ID}/rules"),
        200,
        fixture("unverified/firewall-rules.json"),
    );
    let cloud = VultrCloud::new(&fake.start().await, Some("test-key-not-real".into())).unwrap();

    let groups = cloud.firewall_groups().await.unwrap();
    let rules = cloud.firewall_rules(GROUP_ID).await.unwrap();

    let named: Vec<(&str, &str)> = groups
        .iter()
        .map(|g| (g.id.as_str(), g.description.as_str()))
        .collect();
    assert_eq!(
        named,
        [
            ("1b2c3d4e-0000-4000-8000-00000000aaaa", "web"),
            (GROUP_ID, "pingmesh")
        ]
    );
    // Rule ids are numbers in the API; they come back as text.
    let ids: Vec<&str> = rules.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["1", "2", "3", "4"]);
    assert_eq!(rules[0].rule, tcp_rule("203.0.113.10", 32, "7070"));
    // ICMP has no port; "anywhere" is the unspecified address with size 0.
    assert_eq!(rules[1].rule.protocol, "icmp");
    assert_eq!(rules[1].rule.port, "");
    assert_eq!(rules[1].rule.family, IpFamily::V6);
    assert_eq!(
        rules[1].rule.subnet,
        "::".parse::<std::net::IpAddr>().unwrap()
    );
    assert_eq!(rules[1].rule.subnet_size, 0);
    // A rule for a named source (no subnet) is not an address rule: the
    // source is kept, so it never equals a rule we want.
    assert_eq!(rules[2].rule.source, "cloudflare");
    assert_eq!(rules[3].rule, tcp_rule("2001:db8:a::10", 128, "22"));
    for path in [
        "/firewalls".to_string(),
        format!("/firewalls/{GROUP_ID}/rules"),
    ] {
        let reqs = fake.requests_to("GET", &path);
        assert_eq!(reqs.len(), 1, "{path}");
        assert_eq!(
            reqs[0].authorization.as_deref(),
            Some("Bearer test-key-not-real")
        );
        assert!(reqs[0].query.contains_key("per_page"));
    }
}

#[tokio::test]
async fn the_primary_creates_groups_adds_and_removes_rules_and_attaches_through_the_api() {
    let fake = FakeVultr::default();
    fake.answer(
        "POST",
        "/firewalls",
        201,
        fixture("unverified/create-firewall-group.json"),
    );
    fake.answer(
        "POST",
        &format!("/firewalls/{GROUP_ID}/rules"),
        201,
        fixture("unverified/create-firewall-rule.json"),
    );
    fake.answer("DELETE", &format!("/firewalls/{GROUP_ID}/rules/3"), 204, "");
    fake.answer("PATCH", "/instances/vm-1", 202, "");
    let cloud = VultrCloud::new(&fake.start().await, Some("test-key-not-real".into())).unwrap();
    let primary = TestController::start_fleet(
        vec![],
        ManualClock::at(recent_window_start()),
        &FakeAgents::default(),
        Arc::new(support::cloud::StubCloud::new()),
        |c| c.primary = true,
    )
    .await;
    let role = primary.controller.primary_role().unwrap();

    let group = cloud
        .create_firewall_group(&role, "pingmesh")
        .await
        .unwrap();
    let rule = cloud
        .add_firewall_rule(
            &role,
            &group.id,
            &tcp_rule("203.0.113.10", 32, "7070"),
            "pingmesh: Agent port from the ewr Probe",
        )
        .await
        .unwrap();
    let icmp = FirewallRule {
        family: IpFamily::V6,
        protocol: "icmp".into(),
        port: String::new(),
        subnet: "::".parse().unwrap(),
        subnet_size: 0,
        source: String::new(),
    };
    cloud
        .add_firewall_rule(&role, &group.id, &icmp, "pingmesh: ICMP from anywhere")
        .await
        .unwrap();
    cloud
        .delete_firewall_rule(&role, &group.id, "3")
        .await
        .unwrap();
    cloud
        .attach_firewall_group(&role, "vm-1", &group.id)
        .await
        .unwrap();
    cloud.detach_firewall_group(&role, "vm-1").await.unwrap();

    assert_eq!(
        (group.id.as_str(), group.description.as_str()),
        (GROUP_ID, "pingmesh")
    );
    assert_eq!(rule.id, "5");
    let bodies = |method: &str, path: &str| -> Vec<Value> {
        fake.requests_to(method, path)
            .iter()
            .map(|r| {
                assert_eq!(r.authorization.as_deref(), Some("Bearer test-key-not-real"));
                serde_json::from_str(&r.body).unwrap_or(Value::Null)
            })
            .collect()
    };
    assert_eq!(
        bodies("POST", "/firewalls"),
        [json!({"description": "pingmesh"})]
    );
    assert_eq!(
        bodies("POST", &format!("/firewalls/{GROUP_ID}/rules")),
        [
            json!({"ip_type": "v4", "protocol": "tcp", "subnet": "203.0.113.10",
                   "subnet_size": 32, "port": "7070",
                   "notes": "pingmesh: Agent port from the ewr Probe"}),
            // No port for ICMP, no source for a subnet rule.
            json!({"ip_type": "v6", "protocol": "icmp", "subnet": "::",
                   "subnet_size": 0, "notes": "pingmesh: ICMP from anywhere"}),
        ]
    );
    assert_eq!(
        fake.requests_to("DELETE", &format!("/firewalls/{GROUP_ID}/rules/3"))
            .len(),
        1
    );
    assert_eq!(
        bodies("PATCH", "/instances/vm-1"),
        [
            json!({"firewall_group_id": GROUP_ID}),
            json!({"firewall_group_id": ""})
        ],
        "attach then detach (PATCH with an empty firewall_group_id)"
    );

    // An id that could escape the path is refused before any request.
    let before = fake.requests().len();
    assert!(
        cloud
            .delete_firewall_rule(&role, &group.id, "../3")
            .await
            .is_err()
    );
    assert!(
        cloud
            .attach_firewall_group(&role, "a/b", &group.id)
            .await
            .is_err()
    );
    assert!(cloud.detach_firewall_group(&role, "a/b").await.is_err());
    assert_eq!(fake.requests().len(), before);
}

#[tokio::test]
async fn the_controller_keeps_the_firewall_group_in_line_through_the_api() {
    let fake = FakeVultr::default();
    serve_public(&fake);
    // One Probe, in ewr, with both addresses (it is the first instance of
    // the captured-shape listing); no Firewall Group exists yet.
    fake.answer(
        "GET",
        "/instances",
        200,
        fixture("unverified/instances.json"),
    );
    fake.answer(
        "GET",
        "/firewalls",
        200,
        json!({"firewall_groups": [], "meta": {"total": 0, "links": {"next": "", "prev": ""}}})
            .to_string(),
    );
    fake.answer(
        "POST",
        "/firewalls",
        201,
        fixture("unverified/create-firewall-group.json"),
    );
    fake.answer(
        "POST",
        &format!("/firewalls/{GROUP_ID}/rules"),
        201,
        fixture("unverified/create-firewall-rule.json"),
    );
    fake.answer(
        "PATCH",
        "/instances/cb676a46-66fd-4dfb-b839-443f2e6c0b60",
        202,
        "",
    );
    let cloud = VultrCloud::new(&fake.start().await, Some("test-key-not-real".into())).unwrap();
    let agents = FakeAgents::default();
    let c = TestController::start_fleet(
        vec![metro("ewr", "New Jersey", "North America")],
        ManualClock::at(recent_window_start()),
        &agents,
        Arc::new(cloud),
        |c| {
            c.primary = true;
            c.fleet.firewall = pingmesh_controller::config::FirewallMode::Vultr;
            c.fleet.controller_ips = vec!["203.0.113.200".parse().unwrap()];
        },
    )
    .await;

    c.reconcile().await;

    let mut rules: Vec<Value> = fake
        .requests_to("POST", &format!("/firewalls/{GROUP_ID}/rules"))
        .iter()
        .map(|r| {
            let mut b: Value = serde_json::from_str(&r.body).unwrap();
            b.as_object_mut().unwrap().remove("notes");
            b
        })
        .collect();
    rules.sort_by_key(|r| r.to_string());
    let mut want = vec![
        json!({"ip_type": "v4", "protocol": "icmp", "subnet": "0.0.0.0", "subnet_size": 0}),
        json!({"ip_type": "v6", "protocol": "icmp", "subnet": "::", "subnet_size": 0}),
        json!({"ip_type": "v4", "protocol": "tcp", "port": "22",
               "subnet": "203.0.113.200", "subnet_size": 32}),
        json!({"ip_type": "v4", "protocol": "tcp", "port": "7070",
               "subnet": "203.0.113.10", "subnet_size": 32}),
        json!({"ip_type": "v4", "protocol": "udp", "port": "7071",
               "subnet": "203.0.113.10", "subnet_size": 32}),
        json!({"ip_type": "v6", "protocol": "tcp", "port": "7070",
               "subnet": "2001:db8:1000:0:5400:4ff:fe00:1", "subnet_size": 128}),
        json!({"ip_type": "v6", "protocol": "udp", "port": "7071",
               "subnet": "2001:db8:1000:0:5400:4ff:fe00:1", "subnet_size": 128}),
    ];
    want.sort_by_key(|r| r.to_string());
    assert_eq!(rules, want);
    let patches = fake.requests_to("PATCH", "/instances/cb676a46-66fd-4dfb-b839-443f2e6c0b60");
    assert_eq!(patches.len(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(&patches[0].body).unwrap(),
        json!({"firewall_group_id": GROUP_ID})
    );
    // The reply to GET /firewalls was empty, so the new group was created
    // exactly once, and nothing was deleted.
    assert_eq!(fake.requests_to("POST", "/firewalls").len(), 1);
    assert!(fake.requests().iter().all(|r| r.method != "DELETE"));
}
