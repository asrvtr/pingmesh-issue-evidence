//! A throwaway OpenSSH server on 127.0.0.1 (or in a Lab node, see
//! [`Sshd::start_in_node`]), for testing the Controller's
//! SSH transport against real `ssh`.
//!
//! Everything is generated at start-up in a temporary directory and deleted
//! on drop: a host key, a client key (authorized for `root`), and a
//! `known_hosts` file that trusts the host key. No keys are ever committed.
//!
//! Needs root, `/usr/sbin/sshd` and `ssh-keygen`.

use std::fs::{self, File};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;

use crate::Process;

const SSHD: &str = "/usr/sbin/sshd";

/// A running `sshd` that accepts the generated client key for `root`.
pub struct Sshd {
    // Field order matters: the process must die before its directory goes.
    process: Process,
    dir: TempDir,
    port: u16,
}

impl Sshd {
    pub fn start() -> io::Result<Sshd> {
        // sshd refuses to start without its (compiled-in) privilege
        // separation directory, which minimal images do not have.
        fs::create_dir_all("/run/sshd")?;
        let dir = tempfile::Builder::new()
            .prefix("pingmesh-sshd-")
            .tempdir()?;
        let host_key = dir.path().join("host_key");
        let client_key = dir.path().join("client_key");
        keygen(&host_key)?;
        keygen(&client_key)?;

        let authorized = dir.path().join("authorized_keys");
        fs::copy(dir.path().join("client_key.pub"), &authorized)?;

        let host_pub = fs::read_to_string(dir.path().join("host_key.pub"))?;
        let mut host_pub = host_pub.split_whitespace();
        let (key_type, key_data) = (host_pub.next().unwrap_or(""), host_pub.next().unwrap_or(""));
        let config = dir.path().join("sshd_config");
        let log_path = dir.path().join("sshd.log");
        // `free_port` closes its probe socket before sshd binds it, so two
        // tests starting sshd at once can pick the same port: the second
        // sshd exits, and connecting to the first one's port would make a
        // test believe it owns that server until the first test drops it
        // (then "Connection reset by peer"). Check our own sshd is still
        // alive after it listens; on a collision retry on a new port.
        let mut last_error = String::new();
        for _ in 0..8 {
            let port = free_port()?;
            fs::write(
                dir.path().join("known_hosts"),
                format!("[127.0.0.1]:{port} {key_type} {key_data}\n"),
            )?;
            fs::write(
                &config,
                format!(
                    "Port {port}\n\
                     ListenAddress 127.0.0.1\n\
                     HostKey {host_key}\n\
                     AuthorizedKeysFile {authorized}\n\
                     PidFile {pid}\n\
                     PermitRootLogin yes\n\
                     PubkeyAuthentication yes\n\
                     PasswordAuthentication no\n\
                     KbdInteractiveAuthentication no\n\
                     UsePAM no\n\
                     StrictModes no\n\
                     LogLevel ERROR\n",
                    host_key = host_key.display(),
                    authorized = authorized.display(),
                    pid = dir.path().join("sshd.pid").display(),
                ),
            )?;
            let log = File::create(&log_path)?;
            let mut process = Process::spawn(
                Command::new(SSHD)
                    .args(["-D", "-e", "-f"])
                    .arg(&config)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::from(log)),
            )?;
            let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut listening = false;
            while Instant::now() < deadline {
                if !process.is_running()? {
                    break;
                }
                if TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok() {
                    listening = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            // Re-check after listening: an sshd that failed to bind may have
            // exited while the connect above reached a different test's sshd.
            if listening && process.is_running()? {
                return Ok(Sshd { process, dir, port });
            }
            last_error = fs::read_to_string(&log_path).unwrap_or_default();
        }
        Err(io::Error::other(format!(
            "could not start a private sshd after 8 ports: {last_error}"
        )))
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Private key (no passphrase) authorized for `root@127.0.0.1`.
    pub fn identity_file(&self) -> PathBuf {
        self.dir.path().join("client_key")
    }

    /// A `known_hosts` file that trusts this server's host key.
    pub fn known_hosts_file(&self) -> PathBuf {
        self.dir.path().join("known_hosts")
    }

    /// What sshd has logged to stderr so far, for failure messages.
    pub fn log(&self) -> String {
        fs::read_to_string(self.dir.path().join("sshd.log")).unwrap_or_default()
    }
}

fn keygen(path: &Path) -> io::Result<()> {
    let out = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "pingmesh-test", "-f"])
        .arg(path)
        .stdin(Stdio::null())
        .output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "ssh-keygen: {}",
            String::from_utf8_lossy(&out.stderr)
        )))
    }
}

/// A loopback port nothing listens on right now.
fn free_port() -> io::Result<u16> {
    Ok(TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port())
}

/// One host key and one client key, shared by several [`Sshd`]s started
/// with [`Sshd::start_in_node`]: as on a fleet of Probes provisioned by
/// hand, where every VM has the Controllers' one public key installed.
/// Deleted on drop.
pub struct SshKeys {
    dir: TempDir,
}

impl SshKeys {
    pub fn new() -> io::Result<SshKeys> {
        let dir = tempfile::Builder::new()
            .prefix("pingmesh-sshkeys-")
            .tempdir()?;
        keygen(&dir.path().join("host_key"))?;
        keygen(&dir.path().join("client_key"))?;
        fs::copy(
            dir.path().join("client_key.pub"),
            dir.path().join("authorized_keys"),
        )?;
        Ok(SshKeys { dir })
    }

    /// The client's private key (no passphrase), authorized for `root` on
    /// every server using these keys.
    pub fn identity_file(&self) -> PathBuf {
        self.dir.path().join("client_key")
    }

    /// Writes a `known_hosts` file that trusts the shared host key at each
    /// of `hosts` on `port`, and returns its path.
    pub fn known_hosts(&self, hosts: &[std::net::IpAddr], port: u16) -> io::Result<PathBuf> {
        let host_pub = fs::read_to_string(self.dir.path().join("host_key.pub"))?;
        let mut host_pub = host_pub.split_whitespace();
        let (key_type, key_data) = (host_pub.next().unwrap_or(""), host_pub.next().unwrap_or(""));
        let path = self.dir.path().join("known_hosts");
        let text: String = hosts
            .iter()
            .map(|h| format!("[{h}]:{port} {key_type} {key_data}\n"))
            .collect();
        fs::write(&path, text)?;
        Ok(path)
    }
}

impl Sshd {
    /// An `sshd` inside `node`'s network namespace, listening on its IPv4
    /// address at `port`, with the shared `keys`: a Probe's SSH server.
    ///
    /// With `disk = Some((own, at))`, the server and every session and
    /// process it starts see the directory `own` at the path `at` (a bind
    /// mount in a mount namespace of their own; `at` must exist), so that
    /// several "VMs" on this one machine can each have their own files at
    /// the same paths.
    pub fn start_in_node(
        node: &crate::Node,
        port: u16,
        keys: &SshKeys,
        disk: Option<(&Path, &Path)>,
    ) -> io::Result<Sshd> {
        fs::create_dir_all("/run/sshd")?;
        let dir = tempfile::Builder::new()
            .prefix("pingmesh-sshd-")
            .tempdir()?;
        let config = dir.path().join("sshd_config");
        fs::write(
            &config,
            format!(
                "Port {port}\n\
                 ListenAddress {addr}\n\
                 HostKey {host_key}\n\
                 AuthorizedKeysFile {authorized}\n\
                 PidFile {pid}\n\
                 PermitRootLogin yes\n\
                 PubkeyAuthentication yes\n\
                 PasswordAuthentication no\n\
                 KbdInteractiveAuthentication no\n\
                 UsePAM no\n\
                 StrictModes no\n\
                 LogLevel ERROR\n",
                addr = node.addr(),
                host_key = keys.dir.path().join("host_key").display(),
                authorized = keys.dir.path().join("authorized_keys").display(),
                pid = dir.path().join("sshd.pid").display(),
            ),
        )?;
        let log = File::create(dir.path().join("sshd.log"))?;
        let mut cmd = match disk {
            None => {
                let mut cmd = node.command(SSHD);
                cmd.args(["-D", "-e", "-f"]).arg(&config);
                cmd
            }
            Some((own, at)) => {
                let mut cmd = node.command("unshare");
                cmd.args(["--mount", "--propagation", "private", "sh", "-c"])
                    .arg("mount --bind \"$1\" \"$2\" && exec \"$3\" -D -e -f \"$4\"")
                    .arg("sh")
                    .arg(own)
                    .arg(at)
                    .arg(SSHD)
                    .arg(&config);
                cmd
            }
        };
        let process = Process::spawn(
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::from(log)),
        )?;
        let sshd = Sshd { process, dir, port };
        let addr = SocketAddr::from((node.addr(), port));
        let deadline = Instant::now() + Duration::from_secs(10);
        while node.tcp_connect(addr, Duration::from_millis(200)).is_err() {
            if Instant::now() > deadline {
                return Err(io::Error::other(format!(
                    "sshd (pid {}) not listening on {addr} in {} after 10 s: {}",
                    sshd.process.id(),
                    node.name(),
                    sshd.log()
                )));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(sshd)
    }
}
