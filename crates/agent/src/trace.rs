//! `pingmesh agent trace`: a fixed-TTL destination probe, then a path `mtr --report`.
//!
//! The Primary runs this over SSH on the source Probe (ticket 22). The Agent
//! only traces **its peers**: the address comes from the applied config
//! (`--peer METRO`), never from the command line, so the command cannot be
//! used to probe anything outside the Mesh.
//!
//! The path report uses the standard ICMP (`mtr-tiny`) mode, run as
//! `mtr --report --report-wide -n -c COUNT -4|-6 ADDR`. This is the
//! industry-standard form operators attach to vendor fault reports. A run is
//! killed after [`DEADLINE`], so a stuck mtr cannot hold a Probe.
//!
//! Output (one JSON object on stdout):
//!
//! ```json
//! { "format": 1, "peer": "sea", "addr": "203.0.113.9", "family": 4,
//!   "protocol": "icmp", "port": null, "count": 10,
//!   "hops": [ { "ttl": 1, "addr": "10.0.0.1", "loss_pct": 0.0, "sent": 10,
//!               "last_ms": 0.5, "avg_ms": 0.6, "best_ms": 0.4, "worst_ms": 1.0,
//!               "stdev_ms": 0.2 },
//!             { "ttl": 2, "addr": null, "loss_pct": 100.0, ... } ],
//!   "raw": "Start: ...\nHOST: ..." }
//! ```
//!
//! `addr` is `null` for a hop that never answered (`???`), and `addrs` keeps
//! every address that answered at that TTL, including mtr's extra-address
//! lines. `raw` is mtr's own path report, kept as well. `dest_probe` stores
//! each outcome from the fixed-TTL `mtr --raw -f 30 -m 30` run, whose
//! requested sequences all have enough TTL to reach the peer; it is
//! authoritative for whole-run final-host loss when complete.
//!
//! The destination probe runs **first**, then the path report, under one
//! shared [`DEADLINE`]. The trace keeps monotonic trace-start-relative
//! `timing` offsets (`dest_probe_start_ms`, `dest_probe_end_ms`,
//! `path_report_start_ms`, `path_report_end_ms`, `measurement_order =
//! "dest_first"`). Hop diagnostics therefore start later (~20 s) than the
//! authoritative destination sample. A failed path report still returns a
//! valid document with the destination result, empty `hops`/`raw`, and a
//! bounded `path_error`; the Controller stores an empty path hash and never
//! turns that into "did not reach the peer". If the path report fails and the
//! destination probe has no usable result, the command returns a bounded
//! error naming both failures instead of an empty trace. Old Agent JSON and
//! rows keep their existing behaviour.

use std::io::Read;
use std::net::IpAddr;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use pingmesh_export::dest::{DestProbe, parse_dest_probe};
use pingmesh_export::{TraceTiming, bound_path_error};
use serde::Serialize;

use crate::lock;
use crate::state::StateDir;

/// How long one trace may run before mtr is killed.
pub const DEADLINE: Duration = Duration::from_secs(90);
pub const DEFAULT_COUNT: u32 = 10;
pub const MAX_COUNT: u32 = 100;
pub const DEST_TTL: u32 = 30;
/// The fewest packets the destination probe sends, whatever the path run's
/// count. Ten packets see no loss at all in 82% of runs over a path that
/// loses 2%; a hundred do in 13% (issue #64).
pub const DEST_MIN_COUNT: u32 = 100;
pub const DEST_LATE_MS: u32 = 900;

/// Env var naming the mtr binary (tests point it at a stub).
pub const MTR_ENV: &str = "PINGMESH_MTR";

/// Bound on how much of mtr's stdout/stderr is kept: a normal report is a
/// few KiB, so a runaway process cannot make the Agent allocate without
/// bound before [`DEADLINE`] kills it.
pub const MAX_REPORT_BYTES: usize = 1024 * 1024;
pub const MAX_STDERR_BYTES: usize = 64 * 1024;

#[derive(Serialize, Debug, PartialEq)]
pub struct Hop {
    pub ttl: u32,
    /// The address on the main `N.|--` line, `None` for `???`.
    pub addr: Option<String>,
    /// Every address that answered at this TTL, including mtr's
    /// extra-address lines (issue #32). Empty for a hop that never answered;
    /// older Agents did not write this field.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub addrs: Vec<String>,
    pub loss_pct: f64,
    pub sent: u32,
    pub last_ms: f64,
    pub avg_ms: f64,
    pub best_ms: f64,
    pub worst_ms: f64,
    pub stdev_ms: f64,
    /// The stored report could not be fully parsed (see the shared parser);
    /// older Agents did not write this field.
    #[serde(skip_serializing_if = "is_false")]
    pub incomplete: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl From<pingmesh_export::mtr::MtrHop> for Hop {
    fn from(h: pingmesh_export::mtr::MtrHop) -> Self {
        Self {
            ttl: h.ttl,
            addr: h.addr,
            addrs: h.addrs,
            loss_pct: h.loss_pct,
            sent: h.sent,
            last_ms: h.last_ms,
            avg_ms: h.avg_ms,
            best_ms: h.best_ms,
            worst_ms: h.worst_ms,
            stdev_ms: h.stdev_ms,
            incomplete: h.incomplete,
        }
    }
}

#[derive(Serialize, Debug)]
struct Trace<'a> {
    format: u32,
    peer: &'a str,
    addr: String,
    family: u8,
    protocol: &'a str,
    port: Option<u16>,
    count: u32,
    hops: Vec<Hop>,
    raw: String,
    dest_probe: DestProbe,
    #[serde(skip_serializing_if = "Option::is_none")]
    path_error: Option<String>,
    timing: TraceTiming,
}

/// Why a CLI/Agent trace did not produce a document. `Busy` is the distinct
/// host-lock contention outcome (CLI exit 75, Controller `Busy` requeue).
#[derive(Debug)]
pub enum TraceError {
    Busy,
    Failed(String),
}

impl std::fmt::Display for TraceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TraceError::Busy => f.write_str("busy: trace lock held"),
            TraceError::Failed(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for TraceError {}

/// Runs the trace under the shared host trace lock and returns the JSON
/// document. A held lock returns [`TraceError::Busy`] without running mtr.
pub fn run(
    dir: &StateDir,
    peer: &str,
    family: u8,
    protocol: &str,
    count: u32,
) -> Result<String, TraceError> {
    if family != 4 && family != 6 {
        return Err(TraceError::Failed("--family must be 4 or 6".into()));
    }
    if protocol != "icmp" {
        return Err(TraceError::Failed("--proto must be icmp".into()));
    }
    let _lock = match lock::try_acquire(dir) {
        Ok(Some(lock)) => lock,
        Ok(None) => return Err(TraceError::Busy),
        Err(e) => return Err(TraceError::Failed(format!("taking trace lock: {e}"))),
    };
    run_unlocked(dir, peer, family, protocol, count).map_err(TraceError::Failed)
}

/// Runs a trace when the caller already holds [`crate::lock::TraceLock`],
/// without re-taking the lock (avoiding a self-deadlock).
pub fn run_unlocked(
    dir: &StateDir,
    peer: &str,
    family: u8,
    protocol: &str,
    count: u32,
) -> Result<String, String> {
    if family != 4 && family != 6 {
        return Err("--family must be 4 or 6".into());
    }
    if protocol != "icmp" {
        return Err("--proto must be icmp".into());
    }
    let count = count.clamp(1, MAX_COUNT);
    let config = dir
        .read_config()
        .map_err(|e| format!("reading the config: {e}"))?
        .ok_or("no config applied yet: no peers to trace")?;
    let p = config
        .peers
        .iter()
        .find(|p| p.metro == peer)
        .ok_or_else(|| format!("{peer:?} is not a peer of this Agent"))?;
    let addr: IpAddr = if family == 4 {
        p.ipv4.map(IpAddr::V4)
    } else {
        p.ipv6.map(IpAddr::V6)
    }
    .ok_or_else(|| format!("peer {peer} has no IPv{family} address in this Agent's config"))?;
    let started = Instant::now();
    let deadline = started + DEADLINE;
    let bin = std::env::var(MTR_ENV).unwrap_or_else(|_| "mtr".into());
    run_trace_commands(addr, peer, family, protocol, count, started, deadline, &bin)
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Runs the fixed-TTL destination probe first and the path report second
/// under one shared deadline. The destination run is authoritative for
/// final-host loss; a failed path report still returns the destination
/// measurement with a bounded `path_error`, empty hops and no raw report.
fn run_trace_commands(
    addr: IpAddr,
    peer: &str,
    family: u8,
    protocol: &str,
    count: u32,
    started: Instant,
    deadline: Instant,
    bin: &str,
) -> Result<String, String> {
    let dest_count = count.max(DEST_MIN_COUNT);
    let dest_start = elapsed_ms(started);
    let dest_probe = run_dest_probe(addr, family, dest_count, deadline, bin);
    let dest_end = elapsed_ms(started);
    let path_start = elapsed_ms(started);
    let path_result = run_mtr(addr, family, count, deadline, bin);
    let path_end = elapsed_ms(started);
    let (hops, raw, path_error) = match path_result {
        Ok(raw) => (parse_report(&raw), raw, None),
        Err(error) if !dest_probe.has_usable_result() => {
            return Err(both_failures_error(&error, dest_probe.error.as_deref()));
        }
        Err(error) => (Vec::new(), String::new(), Some(bound_path_error(&error))),
    };
    let timing = TraceTiming {
        dest_probe_start_ms: dest_start,
        dest_probe_end_ms: dest_end,
        path_report_start_ms: path_start,
        path_report_end_ms: path_end,
        measurement_order: "dest_first".into(),
    };
    let doc = Trace {
        format: 1,
        peer,
        addr: addr.to_string(),
        family,
        protocol,
        port: None,
        count,
        hops,
        raw,
        dest_probe,
        path_error,
        timing,
    };
    serde_json::to_string(&doc).map_err(|e| e.to_string())
}

/// A bounded error naming both failures when the path report failed and the
/// destination probe has no usable result. Each part is clipped so a long
/// mtr stderr cannot push the other failure out of the 512-byte bound.
fn both_failures_error(path_error: &str, dest_error: Option<&str>) -> String {
    fn clip(text: &str) -> String {
        let text = text.trim();
        if text.len() <= 200 {
            return text.to_string();
        }
        let mut end = 200;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &text[..end])
    }
    bound_path_error(&format!(
        "path report failed: {}; destination probe has no usable result: {}",
        clip(path_error),
        clip(dest_error.unwrap_or("no probes recorded"))
    ))
}

fn run_mtr(
    addr: IpAddr,
    family: u8,
    count: u32,
    deadline: Instant,
    bin: &str,
) -> Result<String, String> {
    let mut args = vec![
        "--report".into(),
        "--report-wide".into(),
        "-n".into(),
        "-c".into(),
        count.to_string(),
        if family == 4 {
            "-4".into()
        } else {
            "-6".into()
        },
    ];
    args.extend(["--".into(), addr.to_string()]);
    run_command(&args, deadline, bin)
}

fn run_dest_probe(addr: IpAddr, family: u8, count: u32, deadline: Instant, bin: &str) -> DestProbe {
    let failure = |error: String, version: &str| {
        DestProbe::failure(DEST_TTL, count, DEST_LATE_MS, version, error)
    };
    let version_out = match run_command(&["--version".into()], deadline, bin) {
        Ok(v) => v,
        Err(e) => return failure(format!("reading mtr version: {e}"), "unknown"),
    };
    let version = version_out
        .split_whitespace()
        .find(|s| s.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .unwrap_or("unknown");
    // Five packets a second, so a hundred take about 20 s. Before 0.97 mtr
    // divides the interval by the maximum TTL (30) even when one TTL is
    // probed: 6 / 30 = 0.2 s, measured on 0.95.
    let interval = match version {
        v if v.starts_with("0.94") || v.starts_with("0.95") || v.starts_with("0.96") => "6",
        v if v.starts_with("0.97") => "0.2",
        _ => return failure(format!("unsupported mtr version {version}"), version),
    };
    let mut args = vec![
        "--raw".into(),
        "-n".into(),
        "-c".into(),
        count.to_string(),
        "-f".into(),
        DEST_TTL.to_string(),
        "-m".into(),
        DEST_TTL.to_string(),
        "-i".into(),
        interval.into(),
        "-Z".into(),
        "1".into(),
        "-G".into(),
        "2".into(),
        if family == 4 {
            "-4".into()
        } else {
            "-6".into()
        },
    ];
    args.extend(["--".into(), addr.to_string()]);
    match run_command(&args, deadline, bin) {
        Ok(raw) => parse_dest_probe(&raw, addr, count, DEST_TTL, DEST_LATE_MS, version),
        Err(e) => failure(e, version),
    }
}

fn run_command(args: &[String], deadline: Instant, bin: &str) -> Result<String, String> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("{bin} is not installed on this Probe (apt-get install mtr-tiny)")
        } else {
            format!("running {bin}: {e}")
        }
    })?;
    let mut out = child.stdout.take().expect("piped");
    let mut err = child.stderr.take().expect("piped");
    let out_t = std::thread::spawn(move || read_limited(&mut out, MAX_REPORT_BYTES));
    let err_t = std::thread::spawn(move || read_limited(&mut err, MAX_STDERR_BYTES));
    let status = loop {
        match child
            .try_wait()
            .map_err(|e| format!("waiting for mtr: {e}"))?
        {
            Some(s) => break s,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "mtr was killed at the {} s shared deadline",
                    DEADLINE.as_secs()
                ));
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    let stdout = out_t
        .join()
        .unwrap_or_else(|_| Err("reading mtr stdout panicked".into()))?;
    let stderr = err_t.join().ok().and_then(|r| r.ok()).unwrap_or_default();
    if !status.success() {
        return Err(format!("mtr failed ({status}): {}", stderr.trim()));
    }
    Ok(stdout)
}

/// Reads to EOF, keeping at most `limit` bytes; a longer stream is drained
/// (so the child cannot block on a full pipe) and then reported as an error.
fn read_limited(r: &mut impl Read, limit: usize) -> Result<String, String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut too_big = false;
    loop {
        let n = r
            .read(&mut chunk)
            .map_err(|e| format!("reading mtr output: {e}"))?;
        if n == 0 {
            break;
        }
        if buf.len() + n > limit {
            too_big = true;
        } else {
            buf.extend_from_slice(&chunk[..n]);
        }
    }
    if too_big {
        return Err(format!("mtr output exceeded {limit} bytes"));
    }
    String::from_utf8(buf).map_err(|_| "mtr output is not valid UTF-8".to_string())
}

/// Reads the hops of an `mtr --report` (`  3.|-- 10.0.0.1  0.0%  10 ...`),
/// keeping every responding address per hop, including the extra-address
/// lines mtr prints when more than one address answered at a TTL (issue
/// #32). Header lines and unparsed lines are skipped (they stay in `raw`).
pub fn parse_report(report: &str) -> Vec<Hop> {
    pingmesh_export::mtr::parse_report(report)
        .into_iter()
        .map(Hop::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPORT: &str = "Start: 2026-12-20T10:00:00+0000
HOST: itm                         Loss%   Snt   Last   Avg  Best  Wrst StDev
  1.|-- 10.1.0.1                   0.0%    10    0.5   0.6   0.4   1.0   0.2
  2.|-- ???                      100.0    10    0.0   0.0   0.0   0.0   0.0
  3.|-- 198.51.100.7               0.0%    10  140.1 141.0 139.9 150.2   3.1
      |  `|-- 198.51.100.8
  4.|-- 203.0.113.9                2.0%    10  290.0 291.5 288.0 300.1   4.4
";

    /// The raw report pattern from issue #32 (trace 1797910660): TTL 15's
    /// extra-address line is the destination, which also answers at TTL 16
    /// with only 8 of the 10 requested probes.
    const ISSUE_32: &str = "Start: 2026-12-22T03:37:24+0000
HOST: ord                                  Loss%   Snt   Last   Avg  Best  Wrst StDev
 15.|-- 66.55.132.245                       10.0%    10   80.1  81.0  79.5  90.2   2.1
        64.176.215.47
 16.|-- 64.176.215.47                       12.5%     8   82.0  83.2  81.1  95.0   3.4
";

    #[test]
    fn reads_hops_and_unanswering_hops_and_keeps_extra_addresses() {
        let hops = parse_report(REPORT);
        assert_eq!(hops.len(), 4, "an extra-address line is not a hop");
        assert_eq!(hops[0].addr.as_deref(), Some("10.1.0.1"));
        assert_eq!(hops[0].addrs, ["10.1.0.1"]);
        assert_eq!(hops[1].addr, None);
        assert!(hops[1].addrs.is_empty());
        assert_eq!(hops[1].loss_pct, 100.0);
        assert_eq!(hops[2].ttl, 3);
        // The main-line address stays the hop's `addr`; the extra responder
        // is kept beside it instead of being skipped.
        assert_eq!(hops[2].addr.as_deref(), Some("198.51.100.7"));
        assert_eq!(hops[2].addrs, ["198.51.100.7", "198.51.100.8"]);
        assert_eq!(hops[3].loss_pct, 2.0);
        assert_eq!(hops[3].worst_ms, 300.1);
    }

    #[test]
    fn reads_the_issue_32_extra_address_line_and_partial_last_hop() {
        let hops = parse_report(ISSUE_32);
        assert_eq!(hops.len(), 2);
        assert_eq!(hops[0].ttl, 15);
        assert_eq!(hops[0].addr.as_deref(), Some("66.55.132.245"));
        assert_eq!(hops[0].addrs, ["66.55.132.245", "64.176.215.47"]);
        assert_eq!(hops[0].sent, 10);
        assert_eq!(hops[1].ttl, 16);
        assert_eq!(hops[1].addr.as_deref(), Some("64.176.215.47"));
        assert_eq!(hops[1].addrs, ["64.176.215.47"]);
        assert_eq!(hops[1].sent, 8, "only 8 of the 10 requested probes");
        assert_eq!(hops[1].loss_pct, 12.5);
    }

    #[test]
    fn parses_the_full_issue_32_trace_report() {
        let raw = include_str!("../../controller/tests/fixtures/trace-1797910660.txt");
        let hops = parse_report(raw);
        assert_eq!(hops.len(), 16);
        assert_eq!(hops[14].ttl, 15);
        assert_eq!(hops[14].addrs, ["66.55.132.245", "64.176.215.47"]);
        assert_eq!(hops[15].ttl, 16);
        assert_eq!(hops[15].sent, 8);
        assert_eq!(hops[15].loss_pct, 12.5);
        assert!(!hops.iter().any(|h| h.incomplete));
    }

    #[test]
    fn garbage_gives_no_hops() {
        assert!(parse_report("mtr: unknown host\n").is_empty());
    }

    #[test]
    fn destination_and_path_share_one_deadline_and_destination_runs_first() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("mtr-stub");
        std::fs::write(
            &stub,
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "mtr 0.95"
  exit 0
fi
if [ "$1" = "--raw" ]; then
  sleep 0.2
  i=0
  while [ $i -lt 100 ]; do
    echo "x 29 $((33000 + i))"
    echo "h 29 203.0.113.9"
    echo "p 29 1000 $((33000 + i))"
    i=$((i + 1))
  done
  exit 0
fi
sleep 3
echo "path report should have been killed" >&2
exit 1
"#,
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = Instant::now();
        let deadline = started + Duration::from_millis(1500);
        let out = run_trace_commands(
            "203.0.113.9".parse().unwrap(),
            "sea",
            4,
            "icmp",
            10,
            started,
            deadline,
            stub.to_str().unwrap(),
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(2600),
            "the path report must share the destination run's deadline, took {elapsed:?}"
        );
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v["dest_probe"]["error"].is_null(), "{v}");
        assert_eq!(v["dest_probe"]["probes"].as_array().unwrap().len(), 100);
        let error = v["path_error"].as_str().expect("path_error");
        assert!(error.contains("shared deadline"), "{error}");
        assert!(!error.contains("should have been killed"), "{error}");
        assert_eq!(v["timing"]["measurement_order"], "dest_first");
        let dest_end = v["timing"]["dest_probe_end_ms"].as_u64().unwrap();
        let path_start = v["timing"]["path_report_start_ms"].as_u64().unwrap();
        let path_end = v["timing"]["path_report_end_ms"].as_u64().unwrap();
        assert!(dest_end <= path_start, "{v}");
        assert!(path_start < path_end, "{v}");
        assert!(
            path_end < 2600,
            "path timing is bounded by the shared deadline: {v}"
        );
    }
}
