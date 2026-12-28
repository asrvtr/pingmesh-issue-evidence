//! A real ClickHouse for the Controller tests (Seam 2 and the smoke test), in Docker.
//!
//! One container serves every test run: it is named [`CONTAINER`] and
//! labelled `pingmesh-test=controller`, started on first use on a free
//! loopback port and then left running so later runs skip the start-up
//! cost. Each test gets its own database (see [`fresh_database`]), so tests
//! run in parallel without seeing each other's rows.
//!
//! Remove it with `docker rm -f pingmesh-controller-test-clickhouse-26.11.25.11`.
//!
//! Needs Docker and `curl`. Without Docker, point `PINGMESH_TEST_CLICKHOUSE_URL` at a ClickHouse you
//! run yourself (HTTP interface, e.g. `http://127.0.0.1:8123`, user and password `pingmesh`,
//! `access_management` on for that user); no container is started then.

use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The version is in the name, so changing [`IMAGE`] does not go on using a
/// container left running on the old one.
pub const CONTAINER: &str = "pingmesh-controller-test-clickhouse-26.11.25.11";
/// The version the production Controllers run.
pub const IMAGE: &str = "clickhouse/clickhouse-server:26.11.25.11";
pub const USER: &str = "pingmesh";
pub const PASSWORD: &str = "pingmesh";

/// Where the test ClickHouse listens.
#[derive(Clone, Debug)]
pub struct ClickHouse {
    /// HTTP interface, e.g. `http://127.0.0.1:32768`.
    pub url: String,
}

/// The shared test ClickHouse, started (or found) once per test binary.
pub fn clickhouse() -> ClickHouse {
    static CH: OnceLock<ClickHouse> = OnceLock::new();
    CH.get_or_init(|| {
        if let Ok(url) = std::env::var("PINGMESH_TEST_CLICKHOUSE_URL") {
            let ch = ClickHouse { url };
            wait_ready(&ch);
            return ch;
        }
        if !running() {
            let _ = docker(&["rm", "-f", CONTAINER]);
            let started = docker(&[
                "run",
                "-d",
                "--name",
                CONTAINER,
                "--label",
                "pingmesh-test=controller",
                "-p",
                "127.0.0.1::8123",
                "-e",
                &format!("CLICKHOUSE_USER={USER}"),
                "-e",
                &format!("CLICKHOUSE_PASSWORD={PASSWORD}"),
                IMAGE,
            ]);
            // Another test process may have won the race to create it.
            if started.is_err() && !running() {
                panic!("cannot start ClickHouse container: {started:?}");
            }
        }
        let port = docker(&["port", CONTAINER, "8123/tcp"]).expect("docker port");
        let port = port
            .lines()
            .next()
            .unwrap()
            .rsplit(':')
            .next()
            .unwrap()
            .trim()
            .to_string();
        let ch = ClickHouse {
            url: format!("http://127.0.0.1:{port}"),
        };
        wait_ready(&ch);
        ch
    })
    .clone()
}

/// A database name no other test uses. The Controller creates it.
pub fn fresh_database() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!(
        "t_{}_{}_{}",
        std::process::id(),
        nanos,
        N.fetch_add(1, Ordering::Relaxed)
    )
}

fn running() -> bool {
    docker(&["inspect", "-f", "{{.State.Running}}", CONTAINER]).is_ok_and(|s| s.trim() == "true")
}

fn wait_ready(ch: &ClickHouse) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        // A real query, not just /ping, so the user setup is done too.
        let ok = Command::new("curl")
            .args(["-sf", "--noproxy", "*", "-u", &format!("{USER}:{PASSWORD}")])
            .arg(format!("{}/?query=SELECT%201", ch.url))
            .output()
            .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "1");
        if ok {
            return;
        }
        if Instant::now() > deadline {
            panic!("ClickHouse at {} not ready after 60 s", ch.url);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn docker(args: &[&str]) -> Result<String, String> {
    let out = Command::new("docker")
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}
