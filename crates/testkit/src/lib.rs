//! Dev-only test harness for Pingmesh's black-box tests.
//!
//! - [`Lab`]: N Linux network namespaces ("nodes") joined by a bridge, each
//!   with one IPv4 address and, if the kernel has IPv6, one IPv6 address.
//!   Torn down on drop, even when a test panics.
//! - [`Node::command`] runs a program inside a node; [`Node::tcp_listener`]
//!   opens a listener inside it from the test process itself.
//! - [`Lab::impair`]: impair traffic between two nodes (see [`Impairment`]).
//! - [`Node::nft`] and [`Node::nft_script`]: read and change a node's
//!   nftables rules (e.g. to check the Agent's host firewall leaves an
//!   operator's own tables alone).
//! - [`pingmesh_binary`]: builds and locates the real `pingmesh` binary.
//! - [`clickhouse`]: a shared real ClickHouse in Docker, one database per test.
//! - [`sshd::Sshd`]: a throwaway OpenSSH server on localhost with generated keys.
//! - [`agent::Agent`]: a real Agent running in a node, driven only through
//!   its command line (`run`, `apply-config`, `export`).
//! - [`stamp::Reflector`]: a stand-in STAMP Session-Reflector in a node,
//!   answering with timestamps the test chooses.
//!
//! Needs root (or CAP_NET_ADMIN + CAP_SYS_ADMIN), iproute2 and nft.

pub mod agent;
pub mod clickhouse;
pub mod sshd;
pub mod stamp;

use std::ffi::OsStr;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// Every namespace this kit creates starts with this, followed by the pid of
/// the test process, so namespaces leaked by a killed test run can be swept.
const PREFIX: &str = "pmtk";

static NEXT_LAB: AtomicU32 = AtomicU32::new(0);

/// A set of network namespaces ("nodes") on one shared L2 segment.
///
/// Node `i` has address `10.77.0.(i+1)/24` on its `eth0` and, if the kernel
/// has IPv6 ([`ipv6_available`]), `fd77::(i+1)/64` too (a namespace-local ULA,
/// added without duplicate address detection so it is usable at once). The bridge lives in
/// a separate hub namespace, so nothing is added to the host's namespace.
/// Names are unique per test process and per Lab, so tests can run in parallel.
pub struct Lab {
    id: String,
    hub: Option<String>,
    nodes: Vec<Node>,
}

/// One network namespace in a [`Lab`].
#[derive(Clone, Debug)]
pub struct Node {
    ns: String,
    addr: Ipv4Addr,
    addr6: Option<Ipv6Addr>,
}

/// A way to impair traffic from one node to another.
///
/// Implemented with nftables, which works on any kernel: blocking,
/// dropping large packets, and dropping some Pings. Delay will use tc/netem
/// on machines whose kernel has it. Unless a variant names one family, it
/// applies to both.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Impairment {
    /// Drop every new connection or flow `src` starts towards `dst`, i.e.
    /// block the Pair src→dst. Replies to flows `dst` starts are untouched,
    /// so the reverse Pair dst→src keeps working.
    Block,
    /// Like [`Impairment::Block`], but only for ICMP: TCP still gets through.
    BlockIcmp,
    /// Like [`Impairment::Block`], but only for TCP: ICMP still gets through.
    BlockTcp,
    /// Like [`Impairment::Block`], but only for UDP (so STAMP Pings): TCP
    /// and ICMP still get through.
    ///
    /// Matched on the conntrack direction rather than `ct state new`: a
    /// UDP flow is "new" only for its first packet, so `ct state new` would
    /// drop one STAMP Ping of a session and pass the rest. Every packet of
    /// a flow `src` started is in the original direction, and the answers
    /// `src` sends back in flows `dst` started are not, so the reverse Pair
    /// keeps working.
    BlockUdp,
    /// Like [`Impairment::Block`], but only over IPv4: IPv6 still gets through.
    BlockIpv4,
    /// Like [`Impairment::Block`], but only over IPv6: IPv4 still gets
    /// through. Fails if `dst` has no IPv6 address.
    BlockIpv6,
    /// Drop this percentage (0-100), at random, of the Pings `src` sends to
    /// `dst`: TCP handshakes (their SYN), ICMP echo requests and STAMP
    /// requests (UDP flows `src` starts), over both families. Each Ping is
    /// lost or not on its own, like netem loss. STAMP answers in flows `dst`
    /// started are untouched, so only the forward direction loses them.
    LosePings(u8),
    /// Drop the TCP handshakes (SYNs) `src` sends to `dst` from a source
    /// port with every bit of `mask` set, over both families: a black-hole
    /// that hits only some flows, and only flows whose own record says so.
    /// Other ports and ICMP get through.
    ///
    /// A mask of the port's bits rather than a range of ports, because
    /// Linux does not scatter ephemeral ports over its range: it starts
    /// each burst at a hashed offset and walks upwards from there, so sixty
    /// Pings a second apart come from a band only a few hundred ports wide.
    /// A range catches such a band whole or misses it whole — measured on
    /// this kernel, four bursts of sixty gave 60, 0, 60 and 0 ports inside
    /// the lower half of the ephemeral range — which makes "about half the
    /// Pings are lost" a coin toss rather than a fact. Any low bit of the
    /// port cuts across the band instead: the same four bursts gave 32, 34,
    /// 32 and 31 of sixty for `mask` 8.
    DropTcpSourcePortsMasked(u16),
    /// Drop every `nth` STAMP Ping `src` sends to `dst` on `port` (the far
    /// Probe's STAMP port), over both families: Forward loss, the Pings
    /// never reaching the far Session-Reflector, which therefore never
    /// counts them.
    ///
    /// Counted rather than chosen at random ([`Impairment::LosePings`]),
    /// because `nth` of 3 or more guarantees no two lost Pings are
    /// consecutive: every one of them is then bracketed by answered Pings
    /// and so attributable, which is what makes "every lost Ping reads as
    /// Forward" an assertion a test can make.
    ///
    /// It matches the destination port, so `src`'s own *answers* to
    /// `dst`'s Pings — which go **from** `port` — are untouched and the
    /// reverse Pair stays clean. Packet by packet, with no connection
    /// tracking: a UDP flow is "new" only for its first packet, so a
    /// `ct state` match would see one Ping of a session and not the rest.
    DropEveryNthStampPing { port: u16, nth: u32 },
    /// Drop every `nth` STAMP answer `src` sends to `dst` from `port`,
    /// over both families: Reverse loss. The Pings themselves arrive and
    /// `src`'s Session-Reflector counts them, so its count goes on rising
    /// while the Pings it was answering count as lost at the far end —
    /// which is exactly what tells Reverse loss from Forward loss.
    ///
    /// Counted, not random, for the reason
    /// [`Impairment::DropEveryNthStampPing`] gives, and matched on the
    /// source port so that `src`'s own Pings to `dst` — which go **to**
    /// `port` — are untouched.
    DropEveryNthStampReply { port: u16, nth: u32 },
    /// Drop every packet longer than this many bytes (IP header included)
    /// that `src` sends towards `dst` in flows `src` starts, as a path-MTU
    /// black-hole would. Small packets still get through, and so do large
    /// replies in flows `dst` starts, so the reverse Pair is untouched.
    DropLargerThan(u16),
}

/// Whether this kernel has IPv6 (it can be turned off at boot, e.g. with
/// `ipv6.disable=1`). Without it, Lab nodes have IPv4 addresses only.
pub fn ipv6_available() -> bool {
    Path::new("/proc/net/if_inet6").exists()
}

impl Lab {
    /// Creates `n` connected nodes.
    pub fn new(n: usize) -> io::Result<Lab> {
        assert!(n <= 250, "at most 250 nodes per Lab");
        sweep_leaked_namespaces();
        let id = format!(
            "{PREFIX}-{}-{}",
            std::process::id(),
            NEXT_LAB.fetch_add(1, Ordering::Relaxed)
        );
        let mut lab = Lab {
            id,
            hub: None,
            nodes: Vec::new(),
        };
        // Build step by step: if any step fails, Drop removes what exists.
        let hub = format!("{}-hub", lab.id);
        ip(&["netns", "add", &hub])?;
        lab.hub = Some(hub.clone());
        ip(&["-n", &hub, "link", "add", "br0", "type", "bridge"])?;
        ip(&["-n", &hub, "link", "set", "br0", "up"])?;
        let ipv6 = ipv6_available();
        for i in 0..n {
            let ns = format!("{}-{i}", lab.id);
            ip(&["netns", "add", &ns])?;
            let node = Node {
                ns: ns.clone(),
                addr: Ipv4Addr::new(10, 77, 0, i as u8 + 1),
                addr6: ipv6.then(|| Ipv6Addr::new(0xfd77, 0, 0, 0, 0, 0, 0, i as u16 + 1)),
            };
            lab.nodes.push(node.clone());
            let port = format!("n{i}");
            ip(&[
                "link", "add", "eth0", "netns", &ns, "type", "veth", "peer", "name", &port,
                "netns", &hub,
            ])?;
            ip(&["-n", &hub, "link", "set", &port, "master", "br0", "up"])?;
            ip(&["-n", &ns, "link", "set", "lo", "up"])?;
            ip(&[
                "-n",
                &ns,
                "addr",
                "add",
                &format!("{}/24", node.addr),
                "dev",
                "eth0",
            ])?;
            if let Some(addr6) = node.addr6 {
                ip(&[
                    "-n",
                    &ns,
                    "addr",
                    "add",
                    &format!("{addr6}/64"),
                    "dev",
                    "eth0",
                    "nodad",
                ])?;
            }
            ip(&["-n", &ns, "link", "set", "eth0", "up"])?;
        }
        Ok(lab)
    }

    pub fn node(&self, i: usize) -> &Node {
        &self.nodes[i]
    }

    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }

    /// Impairs traffic from `src` to `dst` until [`Lab::clear_impairment`]
    /// or the Lab is dropped.
    pub fn impair(&self, src: &Node, dst: &Node, how: Impairment) -> io::Result<()> {
        use Impairment::*;
        if let LosePings(_)
        | DropTcpSourcePortsMasked(_)
        | DropEveryNthStampPing { .. }
        | DropEveryNthStampReply { .. } = how
        {
            return drop_some_pings(src, dst, how);
        }
        // What to drop (IPv4, IPv6), after the match on the destination.
        let (drop4, drop6) = match how {
            Block | BlockIpv4 | BlockIpv6 => (
                "ct state new drop".to_string(),
                "ct state new drop".to_string(),
            ),
            BlockIcmp => (
                "meta l4proto icmp ct state new drop".to_string(),
                "meta l4proto ipv6-icmp ct state new drop".to_string(),
            ),
            BlockTcp => (
                "meta l4proto tcp ct state new drop".to_string(),
                "meta l4proto tcp ct state new drop".to_string(),
            ),
            BlockUdp => (
                "ct direction original meta l4proto udp drop".to_string(),
                "ct direction original meta l4proto udp drop".to_string(),
            ),
            DropLargerThan(bytes) => {
                let rule = format!("ct direction original meta length > {bytes} drop");
                (rule.clone(), rule)
            }
            LosePings(_)
            | DropTcpSourcePortsMasked(_)
            | DropEveryNthStampPing { .. }
            | DropEveryNthStampReply { .. } => unreachable!("handled above"),
        };
        if how == BlockIpv6 && dst.addr6.is_none() {
            return Err(io::Error::other(format!("{} has no IPv6 address", dst.ns)));
        }
        let table = impairment_table(dst);
        let mut script = format!(
            "add table inet {table}\n\
             add chain inet {table} out {{ type filter hook output priority 0; }}\n"
        );
        if how != BlockIpv6 {
            script += &format!("add rule inet {table} out ip daddr {} {drop4}\n", dst.addr);
        }
        if let (Some(addr6), false) = (dst.addr6, how == BlockIpv4) {
            // Neighbour discovery must still work, or the reverse Pair breaks.
            script += &format!(
                "add rule inet {table} out ip6 daddr {addr6} icmpv6 type \
                 {{ nd-neighbor-solicit, nd-neighbor-advert }} accept\n\
                 add rule inet {table} out ip6 daddr {addr6} {drop6}\n"
            );
        }
        src.nft_script(&script)
    }

    /// Removes every impairment from `src` to `dst`.
    pub fn clear_impairment(&self, src: &Node, dst: &Node) -> io::Result<()> {
        src.nft_script(&format!("delete table inet {}\n", impairment_table(dst)))
    }
}

/// [`Impairment::LosePings`], [`Impairment::DropTcpSourcePortsMasked`],
/// [`Impairment::DropEveryNthStampPing`] and
/// [`Impairment::DropEveryNthStampReply`]: drop matching Ping or answer
/// packets, packet by packet (no connection tracking), in `src`'s output
/// chain.
fn drop_some_pings(src: &Node, dst: &Node, how: Impairment) -> io::Result<()> {
    let table = impairment_table(dst);
    let syn = "tcp flags & (syn | ack) == syn";
    // (destination match, ICMP echo request match) per family.
    let mut families = vec![(format!("ip daddr {}", dst.addr), "icmp type echo-request")];
    if let Some(addr6) = dst.addr6 {
        families.push((format!("ip6 daddr {addr6}"), "icmpv6 type echo-request"));
    }
    let mut script = format!(
        "add table inet {table}\n\
         add chain inet {table} out {{ type filter hook output priority 0; }}\n"
    );
    for (daddr, echo) in &families {
        let rules = match how {
            Impairment::LosePings(pct) => {
                let lose = format!("numgen random mod 100 < {pct} drop");
                vec![
                    format!("{syn} {lose}"),
                    format!("{echo} {lose}"),
                    format!("ct direction original meta l4proto udp {lose}"),
                ]
            }
            Impairment::DropTcpSourcePortsMasked(mask) => {
                vec![format!("tcp sport & {mask} == {mask} {syn} drop")]
            }
            // `numgen inc mod n == 0` counts the packets this rule sees
            // and drops every nth of them.
            Impairment::DropEveryNthStampPing { port, nth } => {
                vec![format!("udp dport {port} numgen inc mod {nth} == 0 drop")]
            }
            Impairment::DropEveryNthStampReply { port, nth } => {
                vec![format!("udp sport {port} numgen inc mod {nth} == 0 drop")]
            }
            _ => unreachable!("only partial drops"),
        };
        for rule in rules {
            script += &format!("add rule inet {table} out {daddr} {rule}\n");
        }
    }
    src.nft_script(&script)
}

fn impairment_table(dst: &Node) -> String {
    format!("{PREFIX}_to_{}", dst.addr.to_string().replace('.', "_"))
}

impl Drop for Lab {
    fn drop(&mut self) {
        for node in &self.nodes {
            delete_namespace(&node.ns);
        }
        if let Some(hub) = &self.hub {
            delete_namespace(hub);
        }
    }
}

impl Node {
    /// The namespace name.
    pub fn name(&self) -> &str {
        &self.ns
    }

    /// The node's IPv4 address.
    pub fn addr(&self) -> Ipv4Addr {
        self.addr
    }

    /// The node's IPv6 address, if the kernel has IPv6 ([`ipv6_available`]).
    pub fn addr6(&self) -> Option<Ipv6Addr> {
        self.addr6
    }

    /// A command that runs `program` inside this node's namespace.
    pub fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut cmd = Command::new("ip");
        cmd.args(["netns", "exec", &self.ns]).arg(program);
        cmd
    }

    /// A TCP listener on this node's address, opened in the node's namespace
    /// by the test process itself (the socket keeps its namespace for life).
    pub fn tcp_listener(&self, port: u16) -> io::Result<TcpListener> {
        self.tcp_listener_at(SocketAddrV4::new(self.addr, port).into())
    }

    /// Like [`Node::tcp_listener`], on any address of this node (e.g. its
    /// IPv6 address).
    pub fn tcp_listener_at(&self, addr: SocketAddr) -> io::Result<TcpListener> {
        self.in_namespace(|| TcpListener::bind(addr))
    }

    /// Runs `f` with this node's network namespace, in a throwaway thread
    /// (setns only affects the calling thread). A socket `f` opens keeps the
    /// namespace for life, so it can be used from the test process after.
    fn in_namespace<T: Send>(&self, f: impl FnOnce() -> io::Result<T> + Send) -> io::Result<T> {
        let ns_file = std::fs::File::open(Path::new("/var/run/netns").join(&self.ns))?;
        std::thread::scope(|s| {
            s.spawn(|| {
                nix::sched::setns(ns_file.as_fd(), nix::sched::CloneFlags::CLONE_NEWNET)
                    .map_err(io::Error::from)?;
                f()
            })
            .join()
            .expect("namespace thread panicked")
        })
    }

    /// Opens a TCP connection from this node to `addr`, as a peer's TCP
    /// Ping would: Ok once the handshake completes.
    pub fn tcp_connect(&self, addr: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
        self.in_namespace(|| TcpStream::connect_timeout(&addr, timeout))
    }

    /// A UDP socket on this node's address, opened in the node's namespace
    /// by the test process itself (the socket keeps its namespace for life).
    /// This is how a stand-in Session-Reflector listens; see [`crate::stamp`].
    pub fn udp_socket(&self, port: u16) -> io::Result<UdpSocket> {
        self.udp_socket_at(SocketAddrV4::new(self.addr, port).into())
    }

    /// Like [`Node::udp_socket`], on any address of this node (e.g. its
    /// IPv6 address).
    pub fn udp_socket_at(&self, addr: SocketAddr) -> io::Result<UdpSocket> {
        self.in_namespace(|| UdpSocket::bind(addr))
    }

    /// Starts counting the ICMP echo requests (ICMP Pings) that arrive at
    /// this node from `src`, with an nftables counter in this node.
    pub fn count_icmp_echo_requests_from(&self, src: &Node) -> io::Result<PacketCounter> {
        self.count_arriving_from(src, "echo", "icmp type echo-request")
    }

    /// Starts counting the UDP packets (STAMP Pings) that arrive at this
    /// node from `src` for `port`, with an nftables counter in this node.
    pub fn count_udp_to_port_from(&self, src: &Node, port: u16) -> io::Result<PacketCounter> {
        self.count_arriving_from(src, &format!("udp{port}"), &format!("udp dport {port}"))
    }

    /// A counter in this node's input chain over packets from `src` that
    /// `matches` (an nftables match). `what` names its table and counter.
    fn count_arriving_from(
        &self,
        src: &Node,
        what: &str,
        matches: &str,
    ) -> io::Result<PacketCounter> {
        let table = format!(
            "{PREFIX}_{what}_from_{}",
            src.addr.to_string().replace('.', "_")
        );
        self.nft_script(&format!(
            "add table inet {table}\n\
             add counter inet {table} seen\n\
             add chain inet {table} in {{ type filter hook input priority 0; }}\n\
             add rule inet {table} in ip saddr {} {matches} counter name seen\n",
            src.addr
        ))?;
        Ok(PacketCounter {
            node: self.clone(),
            table,
        })
    }

    /// Runs `nft` with `args` in this node and returns what it printed,
    /// e.g. `["list", "ruleset"]`.
    pub fn nft(&self, args: &[&str]) -> io::Result<String> {
        let out = self
            .command("nft")
            .args(args)
            .stdin(Stdio::null())
            .output()?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        check(out, &format!("nft {}", args.join(" ")))?;
        Ok(text)
    }

    /// Runs an nftables script (`nft -f -`) in this node, as one transaction.
    pub fn nft_script(&self, script: &str) -> io::Result<()> {
        use std::io::Write;
        let mut child = self
            .command("nft")
            .args(["-f", "-"])
            .stdin(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .expect("piped")
            .write_all(script.as_bytes())?;
        check(child.wait_with_output()?, "nft")
    }
}

/// A count of matching packets arriving at a node: see
/// [`Node::count_icmp_echo_requests_from`] and
/// [`Node::count_udp_to_port_from`]. Counts until the Lab drops.
pub struct PacketCounter {
    node: Node,
    table: String,
}

impl PacketCounter {
    /// Packets counted so far.
    pub fn get(&self) -> io::Result<u64> {
        let out = self
            .node
            .command("nft")
            .args(["list", "counter", "inet", &self.table, "seen"])
            .stdin(Stdio::null())
            .output()?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        check(out, "nft list counter")?;
        let mut words = text.split_whitespace();
        while let Some(word) = words.next() {
            if word == "packets" {
                return words
                    .next()
                    .and_then(|n| n.parse().ok())
                    .ok_or_else(|| io::Error::other(format!("unreadable counter: {text}")));
            }
        }
        Err(io::Error::other(format!("no packet count in: {text}")))
    }
}

/// A child process killed (and reaped) on drop.
pub struct Process(Option<Child>);

impl Process {
    /// Spawns `cmd` (e.g. from [`Node::command`]); it is killed on drop.
    pub fn spawn(cmd: &mut Command) -> io::Result<Process> {
        Ok(Process(Some(cmd.spawn()?)))
    }

    pub fn id(&self) -> u32 {
        self.0.as_ref().expect("running").id()
    }

    /// Whether the child is still running (false once it has exited, reaped
    /// here if so).
    pub(crate) fn is_running(&mut self) -> io::Result<bool> {
        match &mut self.0 {
            Some(child) => Ok(child.try_wait()?.is_none()),
            None => Ok(false),
        }
    }
}

impl Process {
    /// No process; for replacing one (which kills it).
    pub(crate) fn none() -> Process {
        Process(None)
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Path to the real `pingmesh` binary, built (once per test process) with
/// the same profile as the running test and the `test-knobs` feature, then
/// given a name of this test process's own. `PINGMESH_BIN` overrides it,
/// and is then taken as it is.
///
/// That second name is the point. `cargo build` *uplifts* whatever it built
/// to one fixed path, `target/debug/pingmesh`, whichever feature set it was
/// asked for; that path is shared mutable state across the whole workspace.
/// A plain `cargo build -p pingmesh`, or `cargo test --workspace` building
/// the `pingmesh` crate's own tests, overwrites it with a build that has no
/// `test-knobs`. An Agent started from one of those dies on its first
/// argument ("unexpected argument `--test-peer-warmup-secs`"), leaving a
/// test to wait out its timeout for Windows that will never come — which is
/// exactly what the Agent's suites used to do when run beside anything
/// else. Running from a name of our own means nothing can swap the binary
/// out from under a test that is already running.
pub fn pingmesh_binary() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        if let Some(path) = std::env::var_os("PINGMESH_BIN") {
            return PathBuf::from(path);
        }
        // The name can still be taken from an overwritten uplift, if
        // another cargo command lands between the build and the link. That
        // is a race nothing here can lock out, so check what was linked
        // and, if it is the wrong build, build and link again.
        let mut built = PathBuf::new();
        for _ in 0..3 {
            built = build_pingmesh();
            let mine = link_binary_for_this_process(&built);
            if has_test_knobs(&mine) {
                return mine;
            }
        }
        panic!(
            "{} keeps being overwritten by a build without the `test-knobs` \
             feature; run the Agent's tests without another cargo command on \
             this workspace, or set PINGMESH_BIN",
            built.display()
        )
    })
}

/// Builds `pingmesh` with `test-knobs` and returns the path cargo uplifted
/// it to (see [`pingmesh_binary`] for why that path is not used directly).
fn build_pingmesh() -> PathBuf {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(&workspace)
        .args([
            "build",
            "--quiet",
            "-p",
            "pingmesh",
            "--bin",
            "pingmesh",
            // Test-only `run` settings; see `agent::RunOptions`.
            "--features",
            "test-knobs",
            "--message-format=json",
        ])
        .stderr(Stdio::inherit());
    if !cfg!(debug_assertions) {
        cmd.arg("--release");
    }
    let out = cmd.output().expect("run cargo build");
    assert!(out.status.success(), "cargo build -p pingmesh failed");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|m| m["reason"] == "compiler-artifact" && m["target"]["name"] == "pingmesh")
        .find_map(|m| m["executable"].as_str().map(PathBuf::from))
        .expect("cargo reported no pingmesh executable")
}

/// Gives `built` a second name, this test process's own, beside it.
///
/// A hard link, not a copy: it costs no space (a debug build of `pingmesh`
/// is well over 100 MB) and it is what makes this work. Cargo uplifts by
/// removing `target/debug/pingmesh` and linking the new build into its
/// place, so a link taken here goes on naming the build we just checked
/// however often that path is rewritten afterwards. Copying is only the
/// fallback for a filesystem that will not link. Made under a temporary
/// name and renamed, so no one ever sees a half-written file; swept by
/// later runs once this process is gone.
fn link_binary_for_this_process(built: &Path) -> PathBuf {
    let dir = built.parent().expect("cargo's binary is in a directory");
    sweep_leaked_binaries(dir);
    let pid = std::process::id();
    let mine = dir.join(format!("{PREFIX}-pingmesh-{pid}"));
    let partial = dir.join(format!("{PREFIX}-pingmesh-{pid}.partial"));
    let _ = std::fs::remove_file(&partial);
    if std::fs::hard_link(built, &partial).is_err() {
        std::fs::copy(built, &partial).expect("copy the pingmesh binary");
    }
    std::fs::rename(&partial, &mine).expect("name the pingmesh binary");
    mine
}

/// Whether this binary is a `test-knobs` build, i.e. the one the testkit
/// drives: [`agent::RunOptions`] is passed to `run` as these flags.
fn has_test_knobs(bin: &Path) -> bool {
    Command::new(bin)
        .args(["agent", "run", "--help"])
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("--test-peer-warmup-secs"))
}

/// Deletes binary copies left behind by test processes that no longer exist
/// (e.g. killed before they could clean up), as
/// [`sweep_leaked_namespaces`] does for namespaces.
fn sweep_leaked_binaries(dir: &Path) {
    let prefix = format!("{PREFIX}-pingmesh-");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(rest) = name.strip_prefix(&prefix) else {
            continue;
        };
        let pid = rest.strip_suffix(".partial").unwrap_or(rest);
        if pid
            .parse::<u32>()
            .is_ok_and(|pid| !Path::new(&format!("/proc/{pid}")).exists())
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn ip(args: &[&str]) -> io::Result<()> {
    let out = Command::new("ip")
        .args(args)
        .stdin(Stdio::null())
        .output()?;
    check(out, &format!("ip {}", args.join(" ")))
}

fn check(out: std::process::Output, what: &str) -> io::Result<()> {
    if out.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{what}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

/// Kills whatever still runs in the namespace, then deletes it.
fn delete_namespace(ns: &str) {
    if let Ok(out) = Command::new("ip").args(["netns", "pids", ns]).output() {
        for pid in String::from_utf8_lossy(&out.stdout).split_whitespace() {
            if let Ok(pid) = pid.parse::<i32>() {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid),
                    nix::sys::signal::SIGKILL,
                );
            }
        }
    }
    let _ = Command::new("ip")
        .args(["netns", "del", ns])
        .stderr(Stdio::null())
        .status();
}

/// Deletes namespaces left behind by test processes that no longer exist
/// (e.g. killed before their Labs could drop).
fn sweep_leaked_namespaces() {
    static SWEPT: OnceLock<()> = OnceLock::new();
    SWEPT.get_or_init(|| {
        let Ok(out) = Command::new("ip").args(["netns", "list"]).output() else {
            return;
        };
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let Some(ns) = line.split_whitespace().next() else {
                continue;
            };
            let mut parts = ns.split('-');
            if parts.next() != Some(PREFIX) {
                continue;
            }
            let Some(pid) = parts.next().and_then(|p| p.parse::<u32>().ok()) else {
                continue;
            };
            if !Path::new(&format!("/proc/{pid}")).exists() {
                delete_namespace(ns);
            }
        }
    });
}
