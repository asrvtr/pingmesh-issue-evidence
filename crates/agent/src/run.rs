//! `pingmesh agent run`: the long-running Agent.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pingmesh_export::{AgentConfig, Family, Protocol, Window};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior};

use crate::buffer;
use crate::caps::{Effective, MAX_PAYLOAD_BYTES};
use crate::early::{Candidate, EARLY_TRACE_COUNT, EarlyTracker};
use crate::firewall;
use crate::gate::PingGate;
use crate::health::Sampler;
use crate::icmp;
use crate::lock;
use crate::outbox;
use crate::stamp;
use crate::state::StateDir;
use crate::tcp;
use crate::watchdog::Watchdog;
use crate::windows::{Aggregator, PingResult, Settlement};

/// A Ping not answered within this counts as lost. Shorter than Linux's 1 s
/// initial SYN retransmit, so a retransmitted handshake is never timed.
const PING_TIMEOUT: Duration = Duration::from_millis(900);
/// A Window is complete this long after its end: every Ping sent in it has
/// been answered or has timed out by then (a Payload Ping can take two
/// [`PING_TIMEOUT`]s: the handshake, then the echo).
const CLOSE_AFTER_SECS: i64 = 3;
/// Bytes a Payload Ping sends (and gets back), unless config lowers
/// `max_payload_bytes`: near the usual 1500 B MTU, yet a single segment
/// after IP and TCP headers with options.
const PAYLOAD_BYTES: u32 = 1400;
/// A Payload Ping goes once per this many main Ping intervals: every 10 s
/// at the default 1 s.
const PAYLOAD_EVERY: u32 = 10;
/// The responder keeps a peer's connection open at most this long: enough
/// for a Payload Ping's handshake and echo, each within [`PING_TIMEOUT`].
const ECHO_FOR: Duration = Duration::from_secs(2);
/// Most connections the responder echoes on at once. A Mesh of about 60
/// Probes sends about 12 Payload Pings/s to each Probe, each done within
/// [`ECHO_FOR`].
const MAX_ECHOING: usize = 1024;
/// How often the config is re-read and complete Windows are written.
const TICK: Duration = Duration::from_millis(500);

/// How long a peer that is new to this Agent is left alone before its first
/// Ping. Peer lists reach the Probes one at a time, and a Probe drops a
/// peer's SYNs until its own list holds that peer (ADR-0009): Pings sent in
/// that gap are lost to the rollout, not to the path. A Probe starting with
/// no config at all waits too; one restarting on its stored config does not.
pub const PEER_WARMUP: Duration = Duration::from_secs(120);

/// Runs the Agent until killed. It fails closed after `fail_closed_after`
/// without an export, or after the compiled-in 24 h if that is sooner.
pub fn run(
    dir: StateDir,
    fail_closed_after: Duration,
    peer_warmup: Duration,
    pull_config: Option<std::path::PathBuf>,
) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("starting runtime: {e}"))?;
    runtime.block_on(async {
        let poller = match pull_config {
            Some(path) => {
                let client =
                    crate::config_pull::PullClient::from_file(&path, dir.clone_for_pull())?;
                Some(tokio::spawn(client.run_loop(false)))
            }
            None => None,
        };
        let result = Agent::new(fail_closed_after, peer_warmup).run(dir).await;
        if let Some(task) = poller {
            task.abort();
        }
        result
    })
}

/// What one Pinger task does: Pings from this Probe to one peer address
/// (so one Mesh: IPv4 or IPv6) over one protocol.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Target {
    src_metro: String,
    dst_metro: String,
    protocol: Protocol,
    /// The peer's address, at the port this protocol uses: the Agent's
    /// TCP port for TCP and Payload Pings, its UDP port for STAMP Pings,
    /// and none that matters for ICMP.
    addr: SocketAddr,
}

/// The protocols every peer is pinged over, each at its own rate.
const PROTOCOLS: [Protocol; 4] = [
    Protocol::Tcp,
    Protocol::Icmp,
    Protocol::Payload,
    Protocol::Stamp,
];

struct Agent {
    config: Option<AgentConfig>,
    /// The config's limits, within the compiled-in caps.
    limits: Effective,
    /// Every Ping goes through this; see [`PingGate::may_send`].
    gate: Arc<PingGate>,
    watchdog: Watchdog,
    listener: Option<(u16, JoinHandle<()>)>,
    /// The Session-Reflector and the UDP port it answers STAMP Pings on.
    reflector: Option<(u16, JoinHandle<()>)>,
    pingers: HashMap<Target, JoinHandle<()>>,
    aggregator: Arc<Mutex<Aggregator>>,
    /// Agent early-trace trigger/budgets (issue #68 Release B1).
    early: Arc<Mutex<EarlyTracker>>,
    /// Samples the Probe's own health once per Window.
    health: Sampler,
    /// Complete Windows not yet written (e.g. after a failed write).
    unwritten: VecDeque<Window>,
    peer_warmup: Duration,
    /// Started with no config on disk: every peer of the first config is new.
    fresh: bool,
}

impl Agent {
    fn new(fail_closed_after: Duration, peer_warmup: Duration) -> Agent {
        Agent {
            config: None,
            limits: Effective::default(),
            gate: Arc::new(PingGate::new(Effective::default())),
            watchdog: Watchdog::new(fail_closed_after),
            listener: None,
            reflector: None,
            pingers: HashMap::new(),
            aggregator: Arc::default(),
            early: Arc::new(Mutex::new(EarlyTracker::new())),
            health: Sampler::new(),
            unwritten: VecDeque::new(),
            peer_warmup,
            fresh: false,
        }
    }

    async fn run(mut self, dir: StateDir) -> Result<(), String> {
        // `apply-config` applied the stored config's firewall when it came;
        // apply it again on start, since a reboot loses the rules.
        match dir.read_config() {
            Ok(Some(config)) => match firewall::apply(&config) {
                Ok(()) => {
                    if let Err(e) = dir.record_firewall_apply(unix_now()) {
                        eprintln!("pingmesh agent: recording the firewall apply: {e}");
                    }
                }
                Err(e) => eprintln!("pingmesh agent: {e}"),
            },
            Ok(None) => self.fresh = true,
            Err(e) => eprintln!("pingmesh agent: reading config: {e}"),
        }
        let mut tick = tokio::time::interval(TICK);
        loop {
            tick.tick().await;
            self.gate
                .set_fail_closed(self.watchdog.check(&dir, unix_now()));
            self.gate.log_refusals();
            match dir.read_config() {
                Ok(Some(config)) if self.config.as_ref() != Some(&config) => {
                    self.apply(config, &dir)
                }
                Ok(_) => {}
                Err(e) => eprintln!("pingmesh agent: reading config: {e}"),
            }
            // Health is sampled even while the Agent is failed closed. Do
            // not hold the Aggregator lock while chronyc runs off-thread.
            let health = self.health.poll_async(unix_now()).await;
            let mut aggregator = self.aggregator.lock().unwrap();
            if let Some((start, health)) = health {
                aggregator.set_health(start, health);
            }
            let ended = aggregator.take_ended(unix_now() - CLOSE_AFTER_SECS);
            drop(aggregator);
            self.unwritten.extend(ended);
            while let Some(window) = self.unwritten.front() {
                if let Err(e) = buffer::store(&dir, window, self.limits.max_buffer_bytes) {
                    eprintln!("pingmesh agent: writing Window {}: {e}", window.start);
                    break;
                }
                self.unwritten.pop_front();
            }
            self.start_early_trace(&dir);
        }
    }

    /// Starts at most one Agent early trace in a blocking worker, never
    /// holding the early mutex, Aggregator mutex or current-thread runtime
    /// across mtr. The shared host lock serializes it with Controller/CLI
    /// traces.
    fn start_early_trace(&self, dir: &StateDir) {
        let now_ms = unix_now_ms();
        let Some(job) = self.early.lock().unwrap().poll_pending(now_ms) else {
            return;
        };
        let dir = dir.clone();
        let early = self.early.clone();
        tokio::task::spawn_blocking(move || run_early_job(dir, early, job));
    }

    fn apply(&mut self, config: AgentConfig, dir: &StateDir) {
        let (limits, clamps) = Effective::within_caps(&config.limits);
        for clamp in clamps {
            eprintln!("pingmesh agent: {clamp}");
        }
        if self.limits.ping_interval != limits.ping_interval {
            // Reschedule every Pinger at the new interval.
            for (_, task) in self.pingers.drain() {
                task.abort();
            }
        }
        if self.limits.max_buffer_bytes > limits.max_buffer_bytes
            && let Err(e) = buffer::trim(dir, limits.max_buffer_bytes)
        {
            eprintln!("pingmesh agent: shrinking the buffer to its new cap: {e}");
        }
        self.limits = limits;
        self.gate.set_limits(limits);
        self.early.lock().unwrap().set_config(&config);

        if self.listener.as_ref().map(|(port, _)| *port) != Some(config.tcp_port) {
            if let Some((_, old)) = self.listener.take() {
                old.abort();
            }
            self.listener = Some((config.tcp_port, tokio::spawn(answer_pings(config.tcp_port))));
        }

        // The Session-Reflector, on its own port (ADR-0013). Like the TCP
        // responder it is not touched by the fail-closed gate: a Probe out
        // of touch with its Controllers must still answer its peers.
        if self.reflector.as_ref().map(|(port, _)| *port) != Some(config.udp_port) {
            if let Some((_, old)) = self.reflector.take() {
                old.abort();
            }
            self.reflector = Some((
                config.udp_port,
                tokio::spawn(stamp::answer_stamp_pings(config.udp_port)),
            ));
        }

        let targets = targets_of(&config);
        // A target the previous config did not have is new (a new peer, or
        // a peer at a new address). The first config of a started-empty
        // Agent makes all of them new; a restart on a stored config, none.
        let known: Option<Vec<Target>> = match &self.config {
            Some(old) => Some(targets_of(old)),
            None if self.fresh => Some(Vec::new()),
            None => None,
        };
        self.pingers.retain(|target, task| {
            let keep = targets.contains(target);
            if !keep {
                task.abort();
            }
            keep
        });
        for target in targets {
            let (gate, aggregator, early) = (
                self.gate.clone(),
                self.aggregator.clone(),
                self.early.clone(),
            );
            let wait = match &known {
                Some(known) if !known.contains(&target) => self.peer_warmup,
                _ => Duration::ZERO,
            };
            if !self.pingers.contains_key(&target) && !wait.is_zero() {
                eprintln!(
                    "pingmesh agent: waiting {} s before the first Ping to new peer {} ({:?}, {})",
                    wait.as_secs(),
                    target.dst_metro,
                    target.protocol,
                    target.addr
                );
            }
            self.pingers
                .entry(target.clone())
                .or_insert_with(|| tokio::spawn(send_pings(target, gate, aggregator, early, wait)));
        }
        self.config = Some(config);
    }
}

/// Each address a peer has puts it in that family's Mesh.
fn targets_of(config: &AgentConfig) -> Vec<Target> {
    config
        .peers
        .iter()
        .flat_map(|p| {
            let addrs = [p.ipv4.map(IpAddr::V4), p.ipv6.map(IpAddr::V6)];
            addrs.into_iter().flatten().map(move |ip| (p, ip))
        })
        .flat_map(|(p, ip)| {
            PROTOCOLS.map(|protocol| Target {
                src_metro: config.metro.clone(),
                dst_metro: p.metro.clone(),
                protocol,
                addr: SocketAddr::new(ip, port_for(protocol, config)),
            })
        })
        .collect()
}

/// The peer port `protocol`'s Pings go to. STAMP has its own UDP port
/// (ADR-0013); ICMP has no port at all and takes the TCP one, which it
/// ignores, so that a Target is one shape.
fn port_for(protocol: Protocol, config: &AgentConfig) -> u16 {
    match protocol {
        Protocol::Stamp => config.udp_port,
        _ => config.tcp_port,
    }
}

fn family_of(ip: IpAddr) -> Family {
    match ip {
        IpAddr::V4(_) => Family::Ipv4,
        IpAddr::V6(_) => Family::Ipv6,
    }
}

/// Unix time in milliseconds.
fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Answers Pings on `port`, over IPv4 and IPv6. On a host without IPv6 it
/// listens on IPv4 only. The kernel answers a TCP Ping's SYN; each accepted
/// connection is then handed to [`echo`], which answers Payload Pings.
async fn answer_pings(port: u16) {
    let listener = loop {
        let bound = match listen_dual_stack(port) {
            Ok(l) => Ok(l),
            Err(_) => TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await,
        };
        match bound {
            Ok(l) => break l,
            Err(e) => {
                eprintln!("pingmesh agent: listening on port {port}: {e}; retrying");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    };
    let echoing = Arc::new(Semaphore::new(MAX_ECHOING));
    loop {
        match listener.accept().await {
            // Past MAX_ECHOING, a connection is dropped at once: its
            // handshake (a TCP Ping) was still answered.
            Ok((stream, _)) => {
                if let Ok(permit) = echoing.clone().try_acquire_owned() {
                    tokio::spawn(async move {
                        echo(stream).await;
                        drop(permit);
                    });
                }
            }
            Err(e) => {
                eprintln!("pingmesh agent: accept: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// Echoes the first [`MAX_PAYLOAD_BYTES`] a peer sends (a Payload Ping) and
/// discards the rest, until the peer closes or [`ECHO_FOR`] has passed. A
/// TCP Ping resets the connection right after the handshake, which ends
/// this at once. The peer closes first, so no TIME_WAIT is left here.
async fn echo(mut stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let mut left = MAX_PAYLOAD_BYTES as usize;
    let mut buf = [0u8; 2048];
    let _ = tokio::time::timeout(ECHO_FOR, async {
        loop {
            let n = match stream.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            let echoed = n.min(left);
            if echoed > 0 && stream.write_all(&buf[..echoed]).await.is_err() {
                return;
            }
            left -= echoed;
        }
    })
    .await;
}

/// A listener on `[::]:port` that takes IPv4 handshakes too.
fn listen_dual_stack(port: u16) -> std::io::Result<TcpListener> {
    let socket = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None)?;
    socket.set_only_v6(false)?;
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port).into())?;
    socket.listen(1024)?;
    TcpListener::from_std(socket.into())
}

/// Sends one Ping per [`PingGate::ping_interval`] to `target` (one Payload
/// Ping per [`PAYLOAD_EVERY`] of them), as far as the gate allows, and
/// records each result.
async fn send_pings(
    target: Target,
    gate: Arc<PingGate>,
    aggregator: Arc<Mutex<Aggregator>>,
    early: Arc<Mutex<EarlyTracker>>,
    wait: Duration,
) {
    if !wait.is_zero() {
        tokio::time::sleep(wait).await;
    }
    let interval = match target.protocol {
        Protocol::Payload => gate.ping_interval() * PAYLOAD_EVERY,
        _ => gate.ping_interval(),
    };
    let mut ticks = tokio::time::interval(interval);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // STAMP only: the session this Window's Pings go from (see
    // [`stamp::Session`]), and the Window it belongs to.
    let mut session: Option<(i64, stamp::Session)> = None;
    loop {
        ticks.tick().await;
        // Config may lower the payload, down to none at all.
        let payload_bytes = PAYLOAD_BYTES.min(gate.max_payload_bytes()) as usize;
        if target.protocol == Protocol::Payload && payload_bytes == 0 {
            continue;
        }
        if !gate.may_send() {
            continue;
        }
        let sent_at = unix_now();
        let sent_at_ms = unix_now_ms();
        // A STAMP Ping is sent and awaited here rather than in a task of
        // its own: its session is one socket with a sequence number, and
        // one Ping of it is in flight at a time ([`PING_TIMEOUT`] is
        // shorter than the interval between Pings).
        if target.protocol == Protocol::Stamp {
            let window = crate::windows::window_start(sent_at);
            if session.as_ref().map(|(w, _)| *w) != Some(window) {
                // A new Window is a new session: a new source port, so this
                // Window's Pings take their own path over ECMP.
                session = match stamp::Session::open(target.addr).await {
                    Ok(opened) => Some((window, opened)),
                    Err(e) => {
                        // Not a Ping: nothing left this Probe.
                        eprintln!("pingmesh agent: opening a socket for {}: {e}", target.addr);
                        None
                    }
                };
            }
            let Some((_, session)) = session.as_mut() else {
                continue;
            };
            let ping = session.ping(PING_TIMEOUT).await;
            let src_port = ping.outcome.1;
            record(
                &aggregator,
                &early,
                &target,
                sent_at,
                sent_at_ms,
                ping.outcome,
                Some((ping.sequence_number, ping.reflected, ping.one_way)),
            );
            // This answer may say which direction earlier Pings of the
            // session went missing in. They are recorded already, as
            // unknown; this names them (ticket 28).
            if !ping.settled.is_empty() {
                let mut aggregator = aggregator.lock().unwrap();
                for settled in ping.settled {
                    aggregator.settle(Settlement {
                        sent_at,
                        dst_metro: target.dst_metro.clone(),
                        family: family_of(target.addr.ip()),
                        src_port,
                        sequence_number: settled.sequence_number,
                        direction: settled.direction,
                    });
                }
            }
            continue;
        }
        let (target, aggregator, early) = (target.clone(), aggregator.clone(), early.clone());
        tokio::spawn(async move {
            let ping = match target.protocol {
                Protocol::Icmp => icmp::ping(target.addr.ip(), PING_TIMEOUT).await,
                Protocol::Payload => payload_ping(target.addr, payload_bytes).await,
                Protocol::Tcp => tcp::ping(target.addr, PING_TIMEOUT).await,
                // STAMP is sent above; a protocol this build does not know
                // is not one to send.
                Protocol::Stamp | Protocol::Unknown => return,
            };
            let outcome = match ping {
                Ok(outcome) => outcome,
                Err(e) => {
                    // Not a Ping: nothing left this Probe.
                    eprintln!("pingmesh agent: opening a socket for {}: {e}", target.addr);
                    return;
                }
            };
            record(
                &aggregator,
                &early,
                &target,
                sent_at,
                sent_at_ms,
                outcome,
                None,
            );
        });
    }
}

/// Puts one Ping's outcome into its Window. `stamp` is what only a STAMP
/// Ping has: its number in its session, how many of that session's Pings
/// the far Probe is known to have reflected, and what its answer says
/// about each direction.
fn record(
    aggregator: &Mutex<Aggregator>,
    early: &Mutex<EarlyTracker>,
    target: &Target,
    sent_at: i64,
    sent_at_ms: i64,
    (rtt, src_port, cause): crate::tcp::Outcome,
    stamp: Option<(u32, stamp::ReflectedCount, Option<stamp::OneWay>)>,
) {
    let lost = rtt.is_none();
    let family = family_of(target.addr.ip());
    let recorded = aggregator.lock().unwrap().record(PingResult {
        sent_at,
        src_metro: target.src_metro.clone(),
        dst_metro: target.dst_metro.clone(),
        family,
        protocol: target.protocol,
        rtt_us: rtt.map(|d| d.as_micros() as u64),
        sent_at_ms,
        src_port,
        cause,
        sequence_number: stamp.map(|(sequence_number, _, _)| sequence_number),
        reflected: stamp
            .map(|(_, reflected, _)| reflected)
            .unwrap_or(stamp::ReflectedCount::Absent),
        one_way: stamp.and_then(|(_, _, one_way)| one_way),
    });
    // Synchronous feed; ICMP/Payload are ignored inside the tracker. The
    // outcome arrives now, which may be up to one Ping timeout after send.
    early.lock().unwrap().observe_at(
        &target.dst_metro,
        family,
        target.protocol,
        lost,
        sent_at_ms,
        unix_now_ms(),
    );
    if !recorded {
        // The Window was already written: see `Aggregator::record`.
        eprintln!("pingmesh agent: dropped a late Ping result for Window {sent_at}");
    }
}

/// Runs one Agent early trace on a blocking worker. The shared host lock is
/// acquired before consuming episode/hourly budgets; `LocalBusy` leaves them
/// untouched. Outbox failures are logged and never touch Window state.
fn run_early_job(dir: StateDir, early: Arc<Mutex<EarlyTracker>>, job: Candidate) {
    let trace_lock = match lock::try_acquire(&dir) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            eprintln!(
                "pingmesh agent: early trace LocalBusy (trace lock held) for {}",
                job.peer
            );
            early.lock().unwrap().local_busy(&job);
            return;
        }
        Err(e) => {
            eprintln!("pingmesh agent: early trace taking trace lock: {e}");
            early.lock().unwrap().finish_running();
            return;
        }
    };
    let started_at_ms = outbox::now_ms();
    let source = {
        let mut tracker = early.lock().unwrap();
        if !tracker.begin_after_lock(&job, started_at_ms) {
            tracker.finish_running();
            return;
        }
        tracker.source_metro().to_string()
    };
    let family = match job.family {
        Family::Ipv4 => 4u8,
        Family::Ipv6 => 6u8,
    };
    let result = crate::trace::run_unlocked(&dir, &job.peer, family, "icmp", EARLY_TRACE_COUNT);
    match result {
        Ok(json) => match build_outbox_entry(&source, &job, started_at_ms, &json) {
            Ok(entry) => {
                if let Err(e) = outbox::append(entry, &dir) {
                    eprintln!("pingmesh agent: writing early trace to outbox: {e}");
                }
            }
            Err(e) => eprintln!("pingmesh agent: building early trace outbox entry: {e}"),
        },
        Err(e) => eprintln!(
            "pingmesh agent: early trace {} -> {} failed: {e}",
            source, job.peer
        ),
    }
    drop(trace_lock);
    early.lock().unwrap().finish_running();
}

fn build_outbox_entry(
    source: &str,
    job: &Candidate,
    started_at_ms: i64,
    json: &str,
) -> Result<pingmesh_export::TraceOutboxEntry, String> {
    use pingmesh_export::{
        EARLY_ORIGIN, OUTBOX_FORMAT, TraceOutboxEntry, TraceTiming, early_trace_id, family_number,
    };
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("parsing trace JSON: {e}"))?;
    let timing: TraceTiming = serde_json::from_value(
        v.get("timing")
            .cloned()
            .ok_or("trace JSON has no timing object")?,
    )
    .map_err(|e| format!("trace timing: {e}"))?;
    let id = early_trace_id(source, started_at_ms, &job.peer, job.family);
    Ok(TraceOutboxEntry {
        outbox_format: OUTBOX_FORMAT,
        sequence: 0,
        id: id.clone(),
        trace_id: id,
        origin: EARLY_ORIGIN.into(),
        episode_key: job.episode_key.clone(),
        started_at_ms,
        peer: job.peer.clone(),
        addr: v
            .get("addr")
            .and_then(|a| a.as_str())
            .unwrap_or("")
            .to_string(),
        family: family_number(job.family),
        protocol: v
            .get("protocol")
            .and_then(|p| p.as_str())
            .unwrap_or("icmp")
            .to_string(),
        port: v.get("port").and_then(|p| p.as_u64()).map(|p| p as u16),
        count: v
            .get("count")
            .and_then(|c| c.as_u64())
            .unwrap_or(EARLY_TRACE_COUNT as u64) as u32,
        hops: v
            .get("hops")
            .cloned()
            .unwrap_or_else(|| serde_json::json!([])),
        raw: v
            .get("raw")
            .and_then(|r| r.as_str())
            .unwrap_or("")
            .to_string(),
        dest_probe: v.get("dest_probe").cloned().unwrap_or_else(|| {
            serde_json::json!({
                "ttl": 30, "requested": 0, "late_ms": 900,
                "mtr_version": "unknown", "probes": []
            })
        }),
        path_error: v
            .get("path_error")
            .and_then(|e| e.as_str())
            .map(str::to_string),
        timing,
    })
}

/// One Payload Ping: a TCP handshake as in [`tcp::ping`], then `bytes` of
/// payload, timed from sending it until all of its echo is back. The RTT is
/// None if the handshake or the echo is not complete within
/// [`PING_TIMEOUT`] each, or the echo differs; the source port is the
/// handshake's. Err if no socket could be set up.
///
/// A payload segment lost once but retransmitted in time counts as
/// answered, with the longer RTT. A size-dependent drop loses every copy.
async fn payload_ping(addr: SocketAddr, bytes: usize) -> std::io::Result<crate::tcp::Outcome> {
    static NEXT_PING: AtomicU8 = AtomicU8::new(0);
    let (stream, port, cause) = tcp::connect(addr, PING_TIMEOUT).await?;
    let Some((mut stream, _handshake)) = stream else {
        return Ok((None, port, cause));
    };
    stream.set_nodelay(true)?;
    // A pattern of its own per Ping, so a stray echo can't pass for this one.
    let seed = NEXT_PING.fetch_add(1, Ordering::Relaxed);
    let payload: Vec<u8> = (0..bytes)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect();
    let mut echo = vec![0u8; bytes];
    let start = Instant::now();
    let echoed = tokio::time::timeout(PING_TIMEOUT, async {
        stream.write_all(&payload).await?;
        stream.read_exact(&mut echo).await
    })
    .await;
    let (rtt, cause) = match echoed {
        Ok(Ok(_)) if echo == payload => (Some(start.elapsed()), None),
        // The handshake worked but the echo did not come back whole in time.
        _ => (None, Some(pingmesh_export::LostCause::Timeout)),
    };
    Ok((rtt, port, cause))
}
