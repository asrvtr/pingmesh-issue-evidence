//! End-to-end tests for issue #36's signed HTTPS config pull: real Controller
//! HTTPS listener, real signed envelopes and the real `pingmesh agent
//! pull-config` CLI. No production config or network fleet is touched.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pingmesh_controller::config::ControllerConfig;
use pingmesh_controller::config_pull::{self, spawn_bound};
use pingmesh_export::{AgentConfig, HostFirewall, Peer, config_pull::ConfigSigner};

const CERT_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/config-pull");

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn config(metro: &str, port: u16, peers: &[&str], firewall: Option<HostFirewall>) -> AgentConfig {
    AgentConfig {
        metro: metro.into(),
        tcp_port: port,
        udp_port: 7071,
        peers: peers
            .iter()
            .enumerate()
            .map(|(i, p)| Peer {
                metro: (*p).into(),
                ipv4: Some(([192, 0, 2, 10 + i as u8]).into()),
                ipv6: None,
            })
            .collect(),
        limits: Default::default(),
        firewall,
        early_traces: None,
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    _signer: ConfigSigner,
    key_hex: String,
    seed_file: PathBuf,
    storage: PathBuf,
    tokens: PathBuf,
    cert: PathBuf,
    key: PathBuf,
}

impl Fixture {
    fn new(key_id: &str, seed: [u8; 32]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let signer = ConfigSigner::from_seed(key_id, &seed).unwrap();
        let key_hex = signer.public_key_hex();
        let root = dir.path();
        let seed_file = root.join("signing.seed");
        std::fs::write(&seed_file, signer.seed_hex()).unwrap();
        let storage = root.join("store");
        let tokens = root.join("tokens");
        std::fs::create_dir_all(&tokens).unwrap();
        let cert = Path::new(CERT_DIR).join("localhost.pem");
        let key = Path::new(CERT_DIR).join("localhost-key.pem");
        Self {
            dir,
            _signer: signer,
            key_hex,
            seed_file,
            storage,
            tokens,
            cert,
            key,
        }
    }

    fn write_token(&self, metro: &str, token: &str) {
        std::fs::write(self.tokens.join(format!("{metro}.token")), token).unwrap();
    }

    fn controller_toml(&self, key_id: &str, pub_hex: &str, author: &str) -> String {
        format!(
            r#"primary = true

[http]
bind = "127.0.0.1:0"

[clickhouse]
url = "http://127.0.0.1:1"
database = "unused"

[config_pull]
bind = "127.0.0.1:0"
storage_dir = "{}"
tls_cert = "{}"
tls_key = "{}"
tokens_dir = "{}"
signing_key_file = "{}"
signing_key_id = "{key_id}"
author = "{author}"

[config_pull.trusted_keys]
"{key_id}" = "{pub_hex}"
"#,
            self.storage.display(),
            self.cert.display(),
            self.key.display(),
            self.tokens.display(),
            self.seed_file.display(),
        )
    }

    fn publish(
        &self,
        key_id: &str,
        pub_hex: &str,
        author: &str,
        metro: &str,
        cfg: &AgentConfig,
        issued_at: i64,
    ) -> pingmesh_export::ConfigEnvelope {
        let toml = self.controller_toml(key_id, pub_hex, author);
        let controller = ControllerConfig::from_toml(&toml).unwrap();
        config_pull::publish_from_config(&controller, metro, cfg, issued_at).unwrap()
    }

    fn publish_default(
        &self,
        metro: &str,
        cfg: &AgentConfig,
        issued_at: i64,
    ) -> pingmesh_export::ConfigEnvelope {
        self.publish("ewr-test", &self.key_hex, "ewr", metro, cfg, issued_at)
    }

    fn server_config(&self, trusted_key_id: &str, trusted_pub: &str) -> PingmeshServerConfig {
        PingmeshServerConfig {
            bind: None,
            storage_dir: Some(self.storage.clone()),
            tls_cert: Some(self.cert.clone()),
            tls_key: Some(self.key.clone()),
            tokens_dir: Some(self.tokens.clone()),
            trusted_keys: BTreeMap::from([(trusted_key_id.into(), trusted_pub.into())]),
            signing_key_file: None,
            signing_key_id: None,
            author: None,
            distribution: pingmesh_controller::config::ConfigDistribution::Ssh,
        }
    }
}

type PingmeshServerConfig = pingmesh_controller::config::ConfigPullConfig;

async fn spawn(
    fx: &Fixture,
    trusted_key_id: &str,
    trusted_pub: &str,
) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let cfg = fx.server_config(trusted_key_id, trusted_pub);
    spawn_bound(&cfg, "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap()
}

fn write_pull_config(
    path: &Path,
    metro: &str,
    urls: &[SocketAddr],
    trusted: &[(&str, &str)],
    token_file: &Path,
    shadow: bool,
) {
    let cfg = serde_json::json!({
        "metro": metro,
        "urls": urls.iter().map(|a| format!("https://{a}")).collect::<Vec<_>>(),
        "ca_cert": Path::new(CERT_DIR).join("ca.pem").display().to_string(),
        "token_file": token_file.display().to_string(),
        "trusted_keys": trusted.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<BTreeMap<_, _>>(),
        "poll_interval_secs": 1,
        "jitter_secs": 0,
        "timeout_secs": 5,
        "initial_backoff_secs": 1,
        "max_backoff_secs": 2,
        "required_management_ips": ["192.0.2.10"],
        "management_ssh_port": 22,
        "shadow": shadow,
    });
    std::fs::write(path, serde_json::to_vec_pretty(&cfg).unwrap()).unwrap();
}

fn run_pull(state: &Path, pull_config: &Path, extra: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_pingmesh"))
        .args(["agent", "pull-config", "--state-dir"])
        .arg(state)
        .arg("--config")
        .arg(pull_config)
        .args(extra)
        .output()
        .unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}
fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signed_https_pull_applies_new_generations_and_refuses_stale_firewall_unsafe_and_outage_changes()
 {
    let fx = Fixture::new("ewr-test", [3u8; 32]);
    fx.write_token("ams", "ams-secret");
    let cfg1 = config("ams", 7070, &["fra"], None);
    let env1 = fx.publish_default("ams", &cfg1, now());
    let (addr, _task) = spawn(&fx, "ewr-test", &fx.key_hex).await;

    let state = fx.dir.path().join("state");
    let token_file = fx.dir.path().join("ams.token");
    std::fs::write(&token_file, "ams-secret").unwrap();
    let pull_cfg = fx.dir.path().join("pull.json");
    write_pull_config(
        &pull_cfg,
        "ams",
        &[addr],
        &[("ewr-test", &fx.key_hex)],
        &token_file,
        false,
    );

    // First pull applies generation 1 atomically; the export watchdog marker
    // is not touched by a config pull.
    let out = run_pull(&state, &pull_cfg, &["--once"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(
        stdout(&out).contains("applied generation 1"),
        "{}",
        stdout(&out)
    );
    assert_eq!(
        serde_json::from_slice::<AgentConfig>(&std::fs::read(state.join("config.json")).unwrap())
            .unwrap(),
        cfg1
    );
    let source: pingmesh_export::ConfigSourceState =
        serde_json::from_slice(&std::fs::read(state.join("config-source.json")).unwrap()).unwrap();
    assert_eq!(source.generation, 1);
    assert_eq!(source.payload_sha256, env1.payload_sha256);
    assert!(
        !state.join("last-export").exists(),
        "config pull is not an export"
    );

    // ETag/304: polling again changes nothing.
    let out = run_pull(&state, &pull_cfg, &["--once"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(
        stdout(&out).contains("unchanged at generation 1"),
        "{}",
        stdout(&out)
    );

    // Publish generation 2 and apply it.
    let cfg2 = config("ams", 7072, &["fra", "lhr"], None);
    fx.publish_default("ams", &cfg2, now());
    let out = run_pull(&state, &pull_cfg, &["--once"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(
        stdout(&out).contains("applied generation 2"),
        "{}",
        stdout(&out)
    );
    let active: AgentConfig =
        serde_json::from_slice(&std::fs::read(state.join("config.json")).unwrap()).unwrap();
    assert_eq!(active, cfg2);

    // A Controller that is behind serves gen 1; it is rejected and the
    // active config stays at gen 2.
    let stale = Fixture::new("ewr-test", [3u8; 32]);
    stale.write_token("ams", "ams-secret");
    stale.publish_default("ams", &cfg1, now());
    let (stale_addr, _stale_task) = spawn(&stale, "ewr-test", &stale.key_hex).await;
    let stale_cfg = fx.dir.path().join("stale.json");
    write_pull_config(
        &stale_cfg,
        "ams",
        &[stale_addr],
        &[("ewr-test", &fx.key_hex)],
        &token_file,
        false,
    );
    let out = run_pull(&state, &stale_cfg, &["--once"]);
    assert!(
        !out.status.success(),
        "stale generation should fail: {}",
        stdout(&out)
    );
    assert!(
        stderr(&out).contains("older config generation 1 refused: current generation is 2"),
        "{}",
        stderr(&out)
    );
    let active: AgentConfig =
        serde_json::from_slice(&std::fs::read(state.join("config.json")).unwrap()).unwrap();
    assert_eq!(active, cfg2);

    // A pulled firewall generation that would remove required management
    // access is refused before mutation, leaving config and firewall marker
    // at generation 2.
    let fw_before = std::fs::read_to_string(state.join("firewall-applied")).unwrap();
    let bad_fw = HostFirewall {
        controller_ips: vec!["192.0.2.99".parse().unwrap()],
        admin_cidrs: vec![],
        ssh_port: 22,
    };
    let cfg3 = config("ams", 7072, &["fra", "lhr"], Some(bad_fw));
    fx.publish_default("ams", &cfg3, now());
    let out = run_pull(&state, &pull_cfg, &["--once"]);
    assert!(
        !out.status.success(),
        "unsafe firewall should fail: {}",
        stdout(&out)
    );
    assert!(
        stderr(&out).contains("required management access"),
        "{}",
        stderr(&out)
    );
    let active: AgentConfig =
        serde_json::from_slice(&std::fs::read(state.join("config.json")).unwrap()).unwrap();
    assert_eq!(
        active, cfg2,
        "refused generation must not change active config"
    );
    let source: pingmesh_export::ConfigSourceState =
        serde_json::from_slice(&std::fs::read(state.join("config-source.json")).unwrap()).unwrap();
    assert_eq!(
        (source.generation, source.payload_sha256.as_str()),
        (2, active_hash(&cfg2).as_str())
    );
    assert_eq!(
        std::fs::read_to_string(state.join("firewall-applied")).unwrap(),
        fw_before,
        "firewall must not be mutated when safety proof fails"
    );

    // Controller outage: the last-known-good config stays and pull fails.
    _task.abort();
    let out = run_pull(&state, &pull_cfg, &["--once"]);
    assert!(
        !out.status.success(),
        "outage should fail: {}",
        stdout(&out)
    );
    let active: AgentConfig =
        serde_json::from_slice(&std::fs::read(state.join("config.json")).unwrap()).unwrap();
    assert_eq!(active, cfg2);
    assert!(!state.join("last-export").exists());
}

fn active_hash(cfg: &AgentConfig) -> String {
    let payload = serde_json::to_string(cfg).unwrap();
    pingmesh_export::config_pull::sha256_hex(payload.as_bytes())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_controllers_serve_byte_identical_generations_and_a_wrong_token_is_refused() {
    let fx = Fixture::new("ewr-test", [4u8; 32]);
    fx.write_token("ams", "ams-secret");
    // No firewall: these Probes apply the config without touching nftables.
    let cfg = config("ams", 7070, &["fra"], None);
    let env = fx.publish_default("ams", &cfg, now());
    let server_cfg_primary = fx.server_config("ewr-test", &fx.key_hex);
    let mut server_cfg_secondary = server_cfg_primary.clone();
    server_cfg_secondary.signing_key_file = None;
    server_cfg_secondary.signing_key_id = None;
    server_cfg_secondary.author = None;
    let (addr_a, _ta) = spawn_bound(&server_cfg_primary, "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let (addr_b, _tb) = spawn_bound(&server_cfg_secondary, "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();

    let token_file = fx.dir.path().join("ams.token");
    std::fs::write(&token_file, "ams-secret").unwrap();
    let mut hashes = Vec::new();
    for (name, addr) in [("a", addr_a), ("b", addr_b)] {
        let state = fx.dir.path().join(format!("state-{name}"));
        let pull_cfg = fx.dir.path().join(format!("pull-{name}.json"));
        write_pull_config(
            &pull_cfg,
            "ams",
            &[addr],
            &[("ewr-test", &fx.key_hex)],
            &token_file,
            false,
        );
        let out = run_pull(&state, &pull_cfg, &["--once"]);
        assert!(out.status.success(), "{name}: {}", stderr(&out));
        let source: pingmesh_export::ConfigSourceState =
            serde_json::from_slice(&std::fs::read(state.join("config-source.json")).unwrap())
                .unwrap();
        hashes.push((source.generation, source.payload_sha256));
        assert_eq!(source.generation, env.generation);
    }
    assert_eq!(
        hashes[0], hashes[1],
        "both Controllers served the same generation/hash"
    );

    // A Probe using another Probe's token gets 401 and no config.
    let wrong_token = fx.dir.path().join("wrong.token");
    std::fs::write(&wrong_token, "secret-for-fra").unwrap();
    let state = fx.dir.path().join("state-wrong");
    let pull_cfg = fx.dir.path().join("pull-wrong.json");
    write_pull_config(
        &pull_cfg,
        "ams",
        &[addr_a],
        &[("ewr-test", &fx.key_hex)],
        &wrong_token,
        false,
    );
    let out = run_pull(&state, &pull_cfg, &["--once"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("rejected this Probe's token"),
        "{}",
        stderr(&out)
    );
    assert!(!state.join("config.json").exists());

    // Invalid signature (attacker signs with the right key_id but a different
    // key) is refused and does not replace an existing active config.
    let legit = Fixture::new("ewr-test", [5u8; 32]);
    legit.write_token("ams", "ams-secret");
    let active_seed = legit.dir.path().join("active.json");
    std::fs::write(
        &active_seed,
        serde_json::to_vec(&config("ams", 7099, &["fra"], None)).unwrap(),
    )
    .unwrap();
    let state_attack = legit.dir.path().join("state-attack");
    let apply = std::process::Command::new(env!("CARGO_BIN_EXE_pingmesh"))
        .args(["agent", "apply-config", "--state-dir"])
        .arg(&state_attack)
        .stdin(std::process::Stdio::from(
            std::fs::File::open(&active_seed).unwrap(),
        ))
        .output()
        .unwrap();
    assert!(apply.status.success(), "{}", stderr(&apply));
    let active_before = std::fs::read(state_attack.join("config.json")).unwrap();

    let attacker = Fixture::new("ewr-test", [9u8; 32]);
    attacker.write_token("ams", "ams-secret");
    attacker.publish(
        "ewr-test",
        &attacker.key_hex,
        "evil",
        "ams",
        &config("ams", 7070, &["fra"], None),
        now(),
    );
    let (attack_addr, _t) = spawn(&attacker, "ewr-test", &attacker.key_hex).await;
    let token_file_legit = legit.dir.path().join("ams.token");
    std::fs::write(&token_file_legit, "ams-secret").unwrap();
    let pull_attack = legit.dir.path().join("pull-attack.json");
    write_pull_config(
        &pull_attack,
        "ams",
        &[attack_addr],
        &[("ewr-test", &legit.key_hex)], // Agent trusts the legitimate key
        &token_file_legit,
        false,
    );
    let out = run_pull(&state_attack, &pull_attack, &["--once"]);
    assert!(
        !out.status.success(),
        "invalid signature should fail: {}",
        stdout(&out)
    );
    assert!(
        stderr(&out).contains("invalid config signature"),
        "{}",
        stderr(&out)
    );
    assert_eq!(
        std::fs::read(state_attack.join("config.json")).unwrap(),
        active_before,
        "active config must be unchanged after an invalid signature"
    );
    assert!(!state_attack.join("config-source.json").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shadow_poll_verifies_and_compares_without_mutating_the_active_config() {
    let fx = Fixture::new("ewr-test", [6u8; 32]);
    fx.write_token("ams", "ams-secret");
    let cfg1 = config("ams", 7070, &["fra"], None);
    fx.publish_default("ams", &cfg1, now());
    let (addr, _task) = spawn(&fx, "ewr-test", &fx.key_hex).await;
    let state = fx.dir.path().join("state");
    let input = fx.dir.path().join("active.json");
    std::fs::write(&input, serde_json::to_vec(&cfg1).unwrap()).unwrap();
    let apply = std::process::Command::new(env!("CARGO_BIN_EXE_pingmesh"))
        .args(["agent", "apply-config", "--state-dir"])
        .arg(&state)
        .stdin(Stdio::from(std::fs::File::open(&input).unwrap()))
        .output()
        .unwrap();
    assert!(apply.status.success(), "{}", stderr(&apply));
    let config_before = std::fs::read(state.join("config.json")).unwrap();

    let token_file = fx.dir.path().join("ams.token");
    std::fs::write(&token_file, "ams-secret").unwrap();
    let pull_cfg = fx.dir.path().join("pull.json");
    write_pull_config(
        &pull_cfg,
        "ams",
        &[addr],
        &[("ewr-test", &fx.key_hex)],
        &token_file,
        false,
    );

    // Shadow sees the same config as SSH applied.
    let out = run_pull(&state, &pull_cfg, &["--once", "--shadow"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("shadow generation 1"),
        "{}",
        stdout(&out)
    );
    assert!(stdout(&out).contains("equivalent"), "{}", stdout(&out));
    assert_eq!(
        std::fs::read(state.join("config.json")).unwrap(),
        config_before
    );
    assert!(!state.join("config-source.json").exists());
    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(state.join("shadow-config.json")).unwrap()).unwrap();
    assert_eq!(report["generation"], 1);
    assert_eq!(report["equivalent"], true);

    // A newer generation is reported as different but still not applied.
    let cfg2 = config("ams", 7075, &["fra", "lhr"], None);
    fx.publish_default("ams", &cfg2, now());
    let out = run_pull(&state, &pull_cfg, &["--once", "--shadow"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("shadow generation 2"),
        "{}",
        stdout(&out)
    );
    assert!(stdout(&out).contains("DIFFERENT"), "{}", stdout(&out));
    assert_eq!(
        std::fs::read(state.join("config.json")).unwrap(),
        config_before
    );
    assert!(!state.join("config-source.json").exists());
}

fn wait_for(what: &str, timeout: Duration, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_ports() -> (u16, u16) {
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    (
        tcp.local_addr().unwrap().port(),
        udp.local_addr().unwrap().port(),
    )
}

fn serving_config(metro: &str, tcp_port: u16, udp_port: u16, peers: &[&str]) -> AgentConfig {
    let mut c = config(metro, tcp_port, peers, None);
    c.udp_port = udp_port;
    c
}

fn read_source(state: &Path) -> Option<pingmesh_export::ConfigSourceState> {
    std::fs::read(state.join("config-source.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
}

fn read_shadow(state: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(state.join("shadow-config.json")).unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shadow_poll_refreshes_its_report_on_304_and_recomputes_equivalence() {
    let fx = Fixture::new("ewr-test", [7u8; 32]);
    fx.write_token("ams", "ams-secret");
    let cfg1 = config("ams", 7070, &["fra"], None);
    fx.publish_default("ams", &cfg1, now());
    let (addr, _task) = spawn(&fx, "ewr-test", &fx.key_hex).await;

    let state = fx.dir.path().join("state");
    let input = fx.dir.path().join("active.json");
    std::fs::write(&input, serde_json::to_vec(&cfg1).unwrap()).unwrap();
    let apply = std::process::Command::new(env!("CARGO_BIN_EXE_pingmesh"))
        .args(["agent", "apply-config", "--state-dir"])
        .arg(&state)
        .stdin(Stdio::from(std::fs::File::open(&input).unwrap()))
        .output()
        .unwrap();
    assert!(apply.status.success(), "{}", stderr(&apply));

    let token_file = fx.dir.path().join("ams.token");
    std::fs::write(&token_file, "ams-secret").unwrap();
    let pull_cfg = fx.dir.path().join("pull.json");
    write_pull_config(
        &pull_cfg,
        "ams",
        &[addr],
        &[("ewr-test", &fx.key_hex)],
        &token_file,
        false,
    );

    let out = run_pull(&state, &pull_cfg, &["--once", "--shadow"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let mut report = read_shadow(&state);
    assert_eq!(report["equivalent"], true);
    // Age the report so the next poll has to rewrite it.
    report["fetched_at"] = serde_json::json!(1);
    std::fs::write(
        state.join("shadow-config.json"),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .unwrap();

    // The same generation/payload gets a 304, yet shadow mode must still
    // rewrite the report and advance fetched_at on schedule.
    let out = run_pull(&state, &pull_cfg, &["--once", "--shadow"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("equivalent"), "{}", stdout(&out));
    let report = read_shadow(&state);
    assert_eq!(report["generation"], 1);
    assert_eq!(report["equivalent"], true);
    assert!(
        report["fetched_at"].as_i64().unwrap() > 1,
        "fetched_at did not refresh on a 304 shadow poll: {report}"
    );

    // If the active SSH-applied config changes while the fetched generation
    // stays the same, the next 304 shadow poll flips equivalence to false.
    let drifted = config("ams", 7099, &["fra"], None);
    std::fs::write(&input, serde_json::to_vec(&drifted).unwrap()).unwrap();
    let apply = std::process::Command::new(env!("CARGO_BIN_EXE_pingmesh"))
        .args(["agent", "apply-config", "--state-dir"])
        .arg(&state)
        .stdin(Stdio::from(std::fs::File::open(&input).unwrap()))
        .output()
        .unwrap();
    assert!(apply.status.success(), "{}", stderr(&apply));
    let out = run_pull(&state, &pull_cfg, &["--once", "--shadow"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("DIFFERENT"), "{}", stdout(&out));
    let report = read_shadow(&state);
    assert_eq!(report["generation"], 1);
    assert_eq!(report["equivalent"], false);
    assert_ne!(
        report["active_sha256"].as_str().unwrap(),
        report["payload_sha256"].as_str().unwrap()
    );
    let active: AgentConfig =
        serde_json::from_slice(&std::fs::read(state.join("config.json")).unwrap()).unwrap();
    assert_eq!(active, drifted, "shadow must not apply the fetched config");
    assert!(!state.join("config-source.json").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newer_generation_with_an_identical_payload_is_applied_after_an_ssh_rollback() {
    let fx = Fixture::new("ewr-test", [8u8; 32]);
    fx.write_token("ams", "ams-secret");
    let cfg1 = config("ams", 7070, &["fra"], None);
    let env1 = fx.publish_default("ams", &cfg1, now());
    let (addr, _task) = spawn(&fx, "ewr-test", &fx.key_hex).await;

    let state = fx.dir.path().join("state");
    let token_file = fx.dir.path().join("ams.token");
    std::fs::write(&token_file, "ams-secret").unwrap();
    let pull_cfg = fx.dir.path().join("pull.json");
    write_pull_config(
        &pull_cfg,
        "ams",
        &[addr],
        &[("ewr-test", &fx.key_hex)],
        &token_file,
        false,
    );
    let out = run_pull(&state, &pull_cfg, &["--once"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(read_source(&state).unwrap().generation, 1);

    // Local SSH rollback changes active config.json; config-source.json keeps
    // the generation 1 high-water mark.
    let rolled_back = config("ams", 7088, &["fra"], None);
    let input = fx.dir.path().join("rollback.json");
    std::fs::write(&input, serde_json::to_vec(&rolled_back).unwrap()).unwrap();
    let apply = std::process::Command::new(env!("CARGO_BIN_EXE_pingmesh"))
        .args(["agent", "apply-config", "--state-dir"])
        .arg(&state)
        .stdin(Stdio::from(std::fs::File::open(&input).unwrap()))
        .output()
        .unwrap();
    assert!(apply.status.success(), "{}", stderr(&apply));

    // Publishing the same payload as generation N+1 must not be hidden by a
    // shared payload ETag: it is fetched, applied, and recorded as gen 2.
    let env2 = fx.publish_default("ams", &cfg1, now() + 1);
    assert_eq!(env2.generation, 2);
    assert_eq!(env2.payload_sha256, env1.payload_sha256);
    let out = run_pull(&state, &pull_cfg, &["--once"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("applied generation 2"),
        "{}",
        stdout(&out)
    );
    let active: AgentConfig =
        serde_json::from_slice(&std::fs::read(state.join("config.json")).unwrap()).unwrap();
    assert_eq!(
        active, cfg1,
        "generation 2 must restore the published config"
    );
    let source = read_source(&state).unwrap();
    assert_eq!(source.generation, 2);
    assert_eq!(source.payload_sha256, env1.payload_sha256);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_old_ssh_pushed_and_new_pulling_agents_coexist_during_rollout() {
    let fx = Fixture::new("ewr-test", [9u8; 32]);
    fx.write_token("ams", "ams-secret");
    let cfg1 = config("ams", 7070, &["fra"], None);
    fx.publish_default("ams", &cfg1, now());
    // Both Controllers serve the same canonical store; the Primary's server
    // config carries the signing fields, the Secondary serves read-only.
    let primary = fx.server_config("ewr-test", &fx.key_hex);
    let mut secondary = primary.clone();
    secondary.signing_key_file = None;
    secondary.signing_key_id = None;
    secondary.author = None;
    let (addr_a, _ta) = spawn_bound(&primary, "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let (addr_b, _tb) = spawn_bound(&secondary, "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();

    // The old Agent is configured only by SSH `apply-config`.
    let old_state = fx.dir.path().join("old-state");
    let input = fx.dir.path().join("agent-config.json");
    let ssh_push = |state: &Path, cfg: &AgentConfig| {
        std::fs::write(&input, serde_json::to_vec(cfg).unwrap()).unwrap();
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_pingmesh"))
            .args(["agent", "apply-config", "--state-dir"])
            .arg(state)
            .stdin(Stdio::from(std::fs::File::open(&input).unwrap()))
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
    };
    ssh_push(&old_state, &cfg1);

    // The new Agent pulls from both Controllers with the shared token.
    let new_state = fx.dir.path().join("new-state");
    let token_file = fx.dir.path().join("ams.token");
    std::fs::write(&token_file, "ams-secret").unwrap();
    let pull_cfg = fx.dir.path().join("pull.json");
    write_pull_config(
        &pull_cfg,
        "ams",
        &[addr_a, addr_b],
        &[("ewr-test", &fx.key_hex)],
        &token_file,
        false,
    );
    let out = run_pull(&new_state, &pull_cfg, &["--once"]);
    assert!(out.status.success(), "{}", stderr(&out));

    // Publish generation 2: the old Agent gets it over SSH, the new Agent
    // pulls it from a Controller, and both converge on the same config.
    let cfg2 = config("ams", 7072, &["fra", "lhr"], None);
    fx.publish_default("ams", &cfg2, now() + 1);
    ssh_push(&old_state, &cfg2);
    let out = run_pull(&new_state, &pull_cfg, &["--once"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("applied generation 2"),
        "{}",
        stdout(&out)
    );

    let old_active: AgentConfig =
        serde_json::from_slice(&std::fs::read(old_state.join("config.json")).unwrap()).unwrap();
    let new_active: AgentConfig =
        serde_json::from_slice(&std::fs::read(new_state.join("config.json")).unwrap()).unwrap();
    assert_eq!(old_active, cfg2);
    assert_eq!(new_active, cfg2);
    assert!(
        !old_state.join("config-source.json").exists(),
        "legacy apply-config must not create pull state"
    );
    let source = read_source(&new_state).unwrap();
    assert_eq!(source.generation, 2);
    assert_eq!(source.payload_sha256, active_hash(&cfg2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_run_with_pull_config_applies_generations_and_preserves_new_peer_warmup() {
    let fx = Fixture::new("ewr-test", [10u8; 32]);
    fx.write_token("ams", "ams-secret");
    let (tcp_port, udp_port) = free_ports();
    let cfg1 = serving_config("ams", tcp_port, udp_port, &["fra"]);
    fx.publish_default("ams", &cfg1, now());
    let (addr, _task) = spawn(&fx, "ewr-test", &fx.key_hex).await;

    let state = fx.dir.path().join("state");
    let token_file = fx.dir.path().join("ams.token");
    std::fs::write(&token_file, "ams-secret").unwrap();
    let pull_cfg = fx.dir.path().join("pull.json");
    write_pull_config(
        &pull_cfg,
        "ams",
        &[addr],
        &[("ewr-test", &fx.key_hex)],
        &token_file,
        false,
    );
    let log_path = fx.dir.path().join("agent-run.log");
    let child = std::process::Command::new(env!("CARGO_BIN_EXE_pingmesh"))
        .args([
            "agent",
            "run",
            "--state-dir",
            state.to_str().unwrap(),
            "--pull-config",
            pull_cfg.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(&log_path).unwrap()))
        .spawn()
        .unwrap();
    let _child = ChildGuard(child);
    let log = || std::fs::read_to_string(&log_path).unwrap_or_default();

    wait_for(
        "the running Agent to pull generation 1",
        Duration::from_secs(15),
        || {
            read_source(&state).is_some_and(|s| s.generation == 1)
                && std::fs::read(state.join("config.json"))
                    .ok()
                    .and_then(|b| serde_json::from_slice::<AgentConfig>(&b).ok())
                    == Some(cfg1.clone())
        },
    );
    // Wait for the running Agent's 500 ms config tick to pick up the pulled
    // config and schedule its new peer through PEER_WARMUP.
    wait_for(
        "the Agent to schedule the first config's peer",
        Duration::from_secs(10),
        || log().contains("new peer fra"),
    );
    let log_after_gen1 = log();
    let fra_waits_gen1 = log_after_gen1.matches("new peer fra").count();
    assert!(fra_waits_gen1 > 0, "{log_after_gen1}");
    wait_for("last-export from run start", Duration::from_secs(5), || {
        state.join("last-export").exists()
    });
    let last_export_before = std::fs::read_to_string(state.join("last-export")).unwrap();

    // Publish generation 2 adding lhr. The running Agent polls again, applies
    // the new config, and schedules lhr through PEER_WARMUP (not before).
    let cfg2 = serving_config("ams", tcp_port, udp_port, &["fra", "lhr"]);
    fx.publish_default("ams", &cfg2, now() + 1);
    wait_for(
        "the running Agent to pull generation 2",
        Duration::from_secs(15),
        || {
            read_source(&state).is_some_and(|s| s.generation == 2)
                && std::fs::read(state.join("config.json"))
                    .ok()
                    .and_then(|b| serde_json::from_slice::<AgentConfig>(&b).ok())
                    == Some(cfg2.clone())
        },
    );
    wait_for(
        "the Agent to schedule the new peer",
        Duration::from_secs(10),
        || log().contains("new peer lhr"),
    );
    let log_after_gen2 = log();
    assert!(
        log_after_gen2.contains("config pull applied generation 2"),
        "{log_after_gen2}"
    );
    assert!(
        log_after_gen2.contains("waiting 120 s before the first Ping to new peer lhr"),
        "pulled generation change lost PEER_WARMUP:\n{log_after_gen2}"
    );
    assert_eq!(
        log_after_gen2.matches("new peer fra").count(),
        fra_waits_gen1,
        "the existing peer was wrongly treated as new on the pulled generation:\n{log_after_gen2}"
    );
    assert_eq!(
        std::fs::read_to_string(state.join("last-export")).unwrap(),
        last_export_before,
        "a config pull must not reset the export watchdog"
    );
}
