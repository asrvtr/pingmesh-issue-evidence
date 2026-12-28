//! The production Agent transport, [`SshTransport`], against a real `ssh`
//! client and a throwaway `sshd` on localhost. The "Agent" at the other end
//! is a tiny shell script that prints the arguments it was given, so these
//! tests see exactly what the remote shell received.
//!
//! Needs root, `/usr/sbin/sshd`, `ssh` and `ssh-keygen`.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use pingmesh_controller::config::{HostKeyChecking, ProbeConfig, SshConfig};
use pingmesh_controller::{AgentTransport, SshTransport};
use pingmesh_testkit::sshd::Sshd;

/// Writes an executable shell script into `dir`.
fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// An "Agent" that prints one argument per line.
fn echo_agent(dir: &Path) -> PathBuf {
    script(dir, "echo-agent", r#"printf '%s\n' "$@""#)
}

struct Fixture {
    sshd: Sshd,
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            sshd: Sshd::start().expect("start sshd"),
            dir: tempfile::tempdir().unwrap(),
        }
    }

    /// An SSH config that logs in to the throwaway sshd and runs `agent`.
    fn config(&self, agent: &Path) -> SshConfig {
        SshConfig {
            identity_file: Some(self.sshd.identity_file()),
            port: Some(self.sshd.port()),
            known_hosts_file: Some(self.sshd.known_hosts_file()),
            agent_command: agent.display().to_string(),
            connect_timeout_secs: 5,
            command_timeout_secs: 10,
            ..SshConfig::default()
        }
    }
}

fn probe(state_dir: Option<&str>) -> ProbeConfig {
    ProbeConfig {
        metro: "ams".into(),
        address: "root@127.0.0.1".into(),
        state_dir: state_dir.map(str::to_string),
        ipv6: None,
        continent: None,
    }
}

/// What the "Agent" received: its arguments, one per line.
fn args_of(stdout: &str) -> Vec<&str> {
    stdout.lines().collect()
}

#[tokio::test]
async fn first_pull_runs_export_from_the_beginning_with_an_empty_cursor() {
    let fx = Fixture::new();
    let t = SshTransport::new(fx.config(&echo_agent(fx.dir.path())));

    let out = t.export(&probe(None), None).await.unwrap();

    assert_eq!(
        args_of(&out),
        [
            "agent",
            "export",
            "--state-dir",
            "/var/lib/pingmesh-agent",
            "--since",
            ""
        ]
    );
}

#[tokio::test]
async fn later_pulls_pass_the_cursor_through() {
    let fx = Fixture::new();
    let t = SshTransport::new(fx.config(&echo_agent(fx.dir.path())));

    let out = t.export(&probe(None), Some("1766102460")).await.unwrap();

    assert_eq!(args_of(&out).last(), Some(&"1766102460"));
}

#[tokio::test]
async fn a_cursor_reaches_the_agent_as_one_argument_whatever_it_contains() {
    let fx = Fixture::new();
    let t = SshTransport::new(fx.config(&echo_agent(fx.dir.path())));
    let marker = fx.dir.path().join("injected");
    let nasty = format!(
        "1 2; touch {m} #' \"q\" $(touch {m}) `touch {m}` \\ -x",
        m = marker.display()
    );

    let out = t.export(&probe(None), Some(&nasty)).await.unwrap();

    assert_eq!(args_of(&out).last(), Some(&nasty.as_str()));
    assert!(!marker.exists(), "the cursor was run as shell code");
}

#[tokio::test]
async fn a_probe_can_override_the_state_dir() {
    let fx = Fixture::new();
    let t = SshTransport::new(fx.config(&echo_agent(fx.dir.path())));

    let out = t
        .export(&probe(Some("/var/lib/pingmesh a b")), None)
        .await
        .unwrap();

    assert_eq!(args_of(&out)[3], "/var/lib/pingmesh a b");
}

#[tokio::test]
async fn the_state_dir_and_agent_command_are_configurable() {
    let fx = Fixture::new();
    let mut config = fx.config(&echo_agent(fx.dir.path()));
    config.state_dir = "/srv/pm".into();
    let t = SshTransport::new(config);

    let out = t.export(&probe(None), None).await.unwrap();

    assert_eq!(args_of(&out)[3], "/srv/pm");
}

#[tokio::test]
async fn a_failing_agent_is_an_error_carrying_its_stderr() {
    let fx = Fixture::new();
    let agent = script(
        fx.dir.path(),
        "failing-agent",
        "echo 'pingmesh agent: reading Windows: disk on fire' >&2; exit 1",
    );
    let t = SshTransport::new(fx.config(&agent));

    let err = t.export(&probe(None), None).await.unwrap_err();

    assert!(err.0.contains("disk on fire"), "{err}");
}

#[tokio::test]
async fn a_hung_agent_times_out_instead_of_stalling_the_collection() {
    let fx = Fixture::new();
    let agent = script(fx.dir.path(), "hung-agent", "exec sleep 8");
    let mut config = fx.config(&agent);
    config.command_timeout_secs = 1;
    let t = SshTransport::new(config);

    let started = Instant::now();
    let err = t.export(&probe(None), None).await.unwrap_err();

    assert!(started.elapsed() < Duration::from_secs(6), "took too long");
    assert!(err.0.contains("timed out"), "{err}");
}

#[tokio::test]
async fn an_unreachable_probe_is_an_error() {
    let fx = Fixture::new();
    let mut config = fx.config(&echo_agent(fx.dir.path()));
    // Nothing listens here: the sshd we started is shut down.
    let dead_port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    config.port = Some(dead_port);
    let t = SshTransport::new(config);

    let err = t.export(&probe(None), None).await.unwrap_err();

    assert!(err.0.to_lowercase().contains("refused"), "{err}");
}

#[tokio::test]
async fn an_unknown_host_key_is_rejected_by_default() {
    let fx = Fixture::new();
    let empty_known_hosts = fx.dir.path().join("known_hosts");
    std::fs::write(&empty_known_hosts, "").unwrap();
    let mut config = fx.config(&echo_agent(fx.dir.path()));
    config.known_hosts_file = Some(empty_known_hosts.clone());
    let t = SshTransport::new(config.clone());

    let err = t.export(&probe(None), None).await.unwrap_err();
    assert!(err.0.contains("Host key verification failed"), "{err}");

    // accept-new trusts it on first use and records it.
    config.host_key_checking = HostKeyChecking::AcceptNew;
    let t = SshTransport::new(config);
    t.export(&probe(None), None).await.unwrap();
    // (Possibly hashed, so only check that something was recorded.)
    assert!(
        !std::fs::read_to_string(&empty_known_hosts)
            .unwrap()
            .is_empty(),
        "host key was not recorded"
    );
}

#[tokio::test]
async fn a_trace_runs_the_agents_trace_command_with_its_arguments_as_words() {
    let f = Fixture::new();
    let agent = echo_agent(f.dir.path());
    let t = SshTransport::new(f.config(&agent));
    let out = t
        .trace(
            &probe(Some("/data/a b")),
            "sea",
            6,
            pingmesh_controller::TraceProtocol::Icmp,
            7,
        )
        .await
        .unwrap();
    assert_eq!(
        args_of(&out),
        [
            "agent", "trace", "--state-dir", "/data/a b", "--peer", "sea", "--family", "6",
            "--proto", "icmp", "--count", "7"
        ]
    );
}

#[tokio::test]
async fn a_peer_name_cannot_inject_shell_into_a_trace() {
    let f = Fixture::new();
    let agent = echo_agent(f.dir.path());
    let t = SshTransport::new(f.config(&agent));
    let out = t
        .trace(
            &probe(None),
            "x'; touch /tmp/pwned; '",
            4,
            pingmesh_controller::TraceProtocol::Icmp,
            3,
        )
        .await
        .unwrap();
    assert!(args_of(&out).contains(&"x'; touch /tmp/pwned; '"));
}
