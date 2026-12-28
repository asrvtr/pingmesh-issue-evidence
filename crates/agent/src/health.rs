//! Probe health sampler: CPU steal, load and clock offset of the Probe's own
//! VM, one reading per Window (see [`pingmesh_export::ProbeHealth`]).
//!
//! The Agent calls [`Sampler::poll`] on its tick. The first poll in a new
//! Window closes the previous one: steal is the share of all CPU time the
//! hypervisor took between the two polls (the `cpu` line of `/proc/stat`
//! at each), load and clock offset are read at that moment. A Window the
//! Agent saw only part of (it started mid-Window) reports that part.
//!
//! Sampling failures are not errors: a reading the kernel or a command does
//! not give is left out. Health is attached to Windows that exist, i.e. ones
//! with Pings in them (see `Aggregator::set_health`).

use std::io::{ErrorKind, Read};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use pingmesh_export::ProbeHealth;

use crate::windows::window_start;

/// Cumulative CPU time from the `cpu` line of `/proc/stat`, in clock ticks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuTimes {
    /// user + nice + system + idle + iowait + irq + softirq + steal. Guest
    /// time is already inside user (and nice), so it is not added again.
    total: u64,
    /// None on a kernel that predates the steal column.
    steal: Option<u64>,
}

/// The aggregate `cpu` line of `/proc/stat`.
pub fn parse_cpu_times(stat: &str) -> Option<CpuTimes> {
    let line = stat.lines().find(|l| l.starts_with("cpu "))?;
    let ticks: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .map(|f| f.parse().ok())
        .collect::<Option<_>>()?;
    // user nice system idle are always there; iowait irq softirq steal
    // came with later kernels.
    if ticks.len() < 4 {
        return None;
    }
    Some(CpuTimes {
        total: ticks.iter().take(8).sum(),
        steal: ticks.get(7).copied(),
    })
}

/// Percent of all CPU time stolen between two readings; None if the kernel
/// reports no steal or no time passed.
pub fn steal_pct(before: &CpuTimes, after: &CpuTimes) -> Option<f64> {
    let total = after.total.checked_sub(before.total).filter(|t| *t > 0)?;
    let steal = after.steal?.checked_sub(before.steal?)?;
    Some((steal as f64 * 100.0 / total as f64).min(100.0))
}

/// The 1-minute load average, the first field of `/proc/loadavg`.
pub fn parse_load1(loadavg: &str) -> Option<f64> {
    loadavg
        .split_whitespace()
        .next()?
        .parse()
        .ok()
        .filter(|l: &f64| l.is_finite() && *l >= 0.0)
}

/// How long the Agent waits for `chronyc tracking` before giving up.
const CHRONY_TIMEOUT: Duration = Duration::from_secs(2);

/// How far ahead of its time source the system clock is, in milliseconds
/// (negative: behind), from chrony's own tracking report. None while chrony
/// says the clock is not synchronised, or if `chronyc` fails, times out or
/// its output cannot be understood.
///
/// Chrony normally runs the kernel PLL off and disciplines the clock by
/// frequency only, so `adjtimex(2)`'s `offset` stays at 0 on a chrony Probe
/// (verified on a production Probe; see
/// `.scratch/pingmesh/issues/09-host-suspect.md`). Its `System time` is the
/// offset that matters. The kernel reading is kept only as a fallback for a
/// host with no `chronyc` binary at all (for example one disciplined by
/// systemd-timesyncd): when `chronyc` exists but fails or reports an
/// unsynchronised clock, `adjtimex`'s zero is not a trustworthy reading.
pub fn clock_offset_ms() -> Option<f64> {
    clock_offset_with("chronyc", CHRONY_TIMEOUT, kernel_clock_offset_ms)
}

fn clock_offset_with(
    chronyc: &str,
    timeout: Duration,
    kernel_fallback: impl FnOnce() -> Option<f64>,
) -> Option<f64> {
    match run_chronyc_tracking(chronyc, timeout) {
        Ok(output) => parse_chronyc_tracking(&output),
        Err(ChronyError::NotFound) => kernel_fallback(),
        Err(ChronyError::Failed) => None,
    }
}

enum ChronyError {
    /// No `chronyc` executable on this host.
    NotFound,
    /// The command could not be run, timed out, or exited unsuccessful.
    Failed,
}

fn run_chronyc_tracking(bin: &str, timeout: Duration) -> Result<String, ChronyError> {
    let mut child = Command::new(bin)
        // Suppress the reverse DNS lookup that stalled SGP for 17-36 s.
        .arg("-n")
        .arg("tracking")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                ChronyError::NotFound
            } else {
                ChronyError::Failed
            }
        })?;
    let mut out = child.stdout.take().expect("piped");
    let mut err = child.stderr.take().expect("piped");
    let out_t = thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let err_t = thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ChronyError::Failed);
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ChronyError::Failed);
            }
        }
    };
    let stdout = out_t.join().unwrap_or_default();
    let _stderr = err_t.join().unwrap_or_default();
    if status.success() {
        Ok(stdout)
    } else {
        Err(ChronyError::Failed)
    }
}

/// Reads `System time` (seconds fast or slow of NTP time) and `Leap status`
/// from `chronyc tracking`. None unless chrony says the clock is
/// synchronised and the offset line is well formed.
fn parse_chronyc_tracking(output: &str) -> Option<f64> {
    let mut system_time = None;
    let mut leap_status = None;
    for line in output.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        match key.trim() {
            "System time" => system_time = parse_system_time(value),
            "Leap status" => leap_status = Some(value.trim()),
            _ => {}
        }
    }
    if !matches!(leap_status?, "Normal" | "Insert second" | "Delete second") {
        return None;
    }
    system_time
}

fn parse_system_time(value: &str) -> Option<f64> {
    let mut words = value.split_whitespace();
    let seconds: f64 = words.next()?.parse().ok()?;
    if !seconds.is_finite() || words.next()? != "seconds" {
        return None;
    }
    let sign = match words.next()? {
        "fast" => 1.0,
        "slow" => -1.0,
        _ => return None,
    };
    if words.next()? != "of"
        || words.next()? != "NTP"
        || words.next()? != "time"
        || words.next().is_some()
    {
        return None;
    }
    Some(sign * seconds * 1000.0)
}

/// The older kernel-PLL reading, kept only as a fallback for hosts without
/// `chronyc`. `adjtimex(2)`'s `offset` is what is still to be added to the
/// clock, so the clock is ahead by its negation. None while the kernel clock
/// is unsynchronised (`TIME_ERROR` or `STA_UNSYNC`), or if the call fails.
fn kernel_clock_offset_ms() -> Option<f64> {
    // SAFETY: timex is plain data; modes = 0 only reads.
    let mut tx: libc::timex = unsafe { std::mem::zeroed() };
    let state = unsafe { libc::adjtimex(&mut tx) };
    if state == -1 || state == libc::TIME_ERROR || tx.status & libc::STA_UNSYNC != 0 {
        return None;
    }
    let ns_per_unit = if tx.status & libc::STA_NANO != 0 {
        1.0
    } else {
        1000.0
    };
    Some(-(tx.offset as f64) * ns_per_unit / 1e6)
}

pub struct Sampler {
    /// The Window the Agent is in, and its CPU times when it began (or when
    /// the Agent started, if that was later).
    current: Option<(i64, Option<CpuTimes>)>,
}

impl Sampler {
    pub fn new() -> Sampler {
        Sampler { current: None }
    }

    /// As [`Self::poll`], but runs the external chrony command on Tokio's
    /// blocking pool. The Agent has a current-thread runtime, so awaiting
    /// this must let the Session-Reflector and all Ping tasks keep running.
    pub async fn poll_async(&mut self, now: i64) -> Option<(i64, ProbeHealth)> {
        let (start, mut health) = self.poll_with(now, read_cpu_times, read_load1, || None)?;
        health.clock_offset_ms = tokio::task::spawn_blocking(clock_offset_ms)
            .await
            .unwrap_or(None);
        Some((start, health))
    }

    fn poll_with(
        &mut self,
        now: i64,
        cpu: impl FnOnce() -> Option<CpuTimes>,
        load: impl FnOnce() -> Option<f64>,
        clock: impl FnOnce() -> Option<f64>,
    ) -> Option<(i64, ProbeHealth)> {
        let window = window_start(now);
        let at_start = |cpu_now: Option<CpuTimes>| Some((window, cpu_now));
        let Some((started, before)) = self.current else {
            self.current = at_start(cpu());
            return None;
        };
        if started == window {
            return None;
        }
        let after = cpu();
        self.current = at_start(after);
        Some((
            started,
            ProbeHealth {
                steal_pct: before.zip(after).and_then(|(b, a)| steal_pct(&b, &a)),
                load1: load(),
                clock_offset_ms: clock(),
            },
        ))
    }
}

fn read_cpu_times() -> Option<CpuTimes> {
    parse_cpu_times(&std::fs::read_to_string("/proc/stat").ok()?)
}

fn read_load1() -> Option<f64> {
    parse_load1(&std::fs::read_to_string("/proc/loadavg").ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAT_A: &str = "cpu  100 0 50 800 10 0 5 35 0 0\ncpu0 50 0 25 400 5 0 2 20 0 0\nintr 1\n";
    const STAT_B: &str = "cpu  200 0 100 1600 20 0 10 70 0 0\ncpu0 1 1 1 1 1 1 1 1 0 0\n";

    #[test]
    fn steal_is_its_share_of_all_cpu_time_between_two_readings() {
        let (a, b) = (
            parse_cpu_times(STAT_A).unwrap(),
            parse_cpu_times(STAT_B).unwrap(),
        );
        // Between them: user 100, system 50, idle 800, iowait 10, softirq 5
        // and steal 35 ticks = 1000 in all, so 3.5% (the per-CPU lines
        // are not used).
        assert_eq!(steal_pct(&a, &b), Some(3.5));
        // No time passed: nothing to say.
        assert_eq!(steal_pct(&a, &a), None);
    }

    #[test]
    fn guest_time_is_not_counted_twice_and_a_missing_steal_column_is_no_reading() {
        // guest (last two columns) is inside user already.
        let a = parse_cpu_times("cpu  10 0 10 80 0 0 0 0 500 500\n").unwrap();
        let b = parse_cpu_times("cpu  20 0 20 160 0 0 0 20 900 900\n").unwrap();
        // 10 + 10 + 80 + 20 = 120 ticks in all, of which 20 stolen.
        assert_eq!(steal_pct(&a, &b), Some(100.0 * 20.0 / 120.0));
        let old = parse_cpu_times("cpu  10 0 10 80\n").unwrap();
        let older = parse_cpu_times("cpu  20 0 20 160\n").unwrap();
        assert_eq!(steal_pct(&old, &older), None);
        assert_eq!(parse_cpu_times("intr 1 2 3\n"), None);
    }

    #[test]
    fn load_is_the_first_loadavg_field() {
        assert_eq!(parse_load1("6.57 3.89 3.95 8/1024 18287\n"), Some(6.57));
        assert_eq!(parse_load1("garbage"), None);
    }

    #[test]
    fn a_window_is_reported_by_the_first_poll_after_it_with_its_own_steal() {
        let mut s = Sampler::new();
        let t = |secs: i64| 1_766_102_400 + secs; // a minute boundary
        let a = parse_cpu_times(STAT_A);
        let b = parse_cpu_times(STAT_B);
        let c = parse_cpu_times("cpu  300 0 150 2400 30 0 15 70 0 0\n"); // no more steal
        // Mid-way through the first Window: nothing to report yet.
        assert!(s.poll_with(t(10), || a, || None, || None).is_none());
        assert!(s.poll_with(t(40), || b, || None, || None).is_none());
        // Into the next Window: the first one's steal is A→B's.
        let (start, h) = s
            .poll_with(t(60), || b, || Some(0.5), || Some(-1.25))
            .unwrap();
        assert_eq!(start, t(0));
        assert_eq!(
            h,
            ProbeHealth {
                steal_pct: Some(3.5),
                load1: Some(0.5),
                clock_offset_ms: Some(-1.25)
            }
        );
        // The Window after: B→C, with no steal in it.
        let (start, h) = s.poll_with(t(121), || c, || None, || None).unwrap();
        assert_eq!(start, t(60));
        assert_eq!(h.steal_pct, Some(0.0));
        assert_eq!((h.load1, h.clock_offset_ms), (None, None));
    }

    // Captured read-only from production Probe ams (45.77.138.160) on
    // 2026-12-21 23:18 UTC. Its kernel `adjtimex` offset was exactly
    // +0.000000 ms at the same time; chrony's own System time is the real
    // reading.
    const AMS_TRACKING: &str = "Reference ID    : C16F207B (ntp02.cobytes.io)\n\
Stratum         : 3\n\
Ref time (UTC)  : Mon Dec 21 23:08:47 2026\n\
System time     : 0.000055390 seconds fast of NTP time\n\
Last offset     : -0.000062949 seconds\n\
RMS offset      : 0.000041949 seconds\n\
Frequency       : 0.618 ppm slow\n\
Residual freq   : -0.003 ppm\n\
Skew            : 0.018 ppm\n\
Root delay      : 0.006895559 seconds\n\
Root dispersion : 0.001017749 seconds\n\
Update interval : 1037.8 seconds\n\
Leap status     : Normal\n";

    #[test]
    fn chrony_tracking_gives_the_signed_offset_in_ms() {
        let fast = parse_chronyc_tracking(AMS_TRACKING).unwrap();
        assert!((fast - 0.055390).abs() < 1e-9, "{fast}");
        let slow = parse_chronyc_tracking(
            "System time     : 0.250000000 seconds slow of NTP time\nLeap status     : Normal\n",
        );
        assert_eq!(slow, Some(-250.0));
        // A leap-second announcement is still a synchronised clock.
        let leap = parse_chronyc_tracking(
            "System time     : 0.001000000 seconds fast of NTP time\nLeap status     : Insert second\n",
        );
        assert_eq!(leap, Some(1.0));
    }

    #[test]
    fn unsynchronised_or_broken_chrony_output_gives_no_reading() {
        let unsynced = AMS_TRACKING.replace(
            "Leap status     : Normal",
            "Leap status     : Not synchronised",
        );
        assert_eq!(parse_chronyc_tracking(&unsynced), None);
        // Missing or unknown leap status is no proof of synchronisation.
        assert_eq!(
            parse_chronyc_tracking("System time     : 0.000001000 seconds fast of NTP time\n"),
            None
        );
        assert_eq!(
            parse_chronyc_tracking(
                "System time     : 0.000001000 seconds fast of NTP time\nLeap status     : Unknown\n"
            ),
            None
        );
        // Malformed offset lines and an empty/failed report give nothing.
        assert_eq!(
            parse_chronyc_tracking("System time     : n/a\nLeap status     : Normal\n"),
            None
        );
        assert_eq!(
            parse_chronyc_tracking(
                "System time     : 0.000001000 seconds fast of NTP\nLeap status     : Normal\n"
            ),
            None
        );
        assert_eq!(parse_chronyc_tracking("506 Cannot talk to daemon\n"), None);
        assert_eq!(parse_chronyc_tracking(""), None);
    }

    #[test]
    fn a_failed_or_timed_out_chronyc_never_falls_back_to_the_kernel_reading() {
        // /bin/false exists and exits non-zero: a failed command, not a
        // missing binary. The fallback must not be used.
        assert_eq!(
            clock_offset_with("/bin/false", Duration::from_secs(2), || panic!(
                "kernel fallback used after a failed chronyc"
            ),),
            None
        );
        // Only a missing chronyc executable uses the older kernel reading.
        assert_eq!(
            clock_offset_with(
                "/nonexistent/pingmesh-chronyc",
                Duration::from_secs(2),
                || Some(1.25),
            ),
            Some(1.25)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_wedged_chronyc_is_killed_at_the_timeout() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("chronyc");
        std::fs::write(&script, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let start = Instant::now();
        let got = clock_offset_with(script.to_str().unwrap(), Duration::from_millis(150), || {
            panic!("kernel fallback used after a timed-out chronyc")
        });
        assert_eq!(got, None);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "chronyc was not killed promptly: {:?}",
            start.elapsed()
        );
    }
}
