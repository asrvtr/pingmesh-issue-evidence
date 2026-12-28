//! The one check every Pinger makes before sending a Ping, whatever its
//! protocol: [`PingGate::may_send`].
//!
//! Pingers schedule each Pair's Pings [`PingGate::ping_interval`] apart (the
//! cap: at least 1 s per Pair per protocol) and keep payloads within
//! [`Effective::max_payload_bytes`]. The gate itself enforces the total rate
//! cap and fail-closed.

use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

use crate::caps::Effective;

/// How often Pings refused for the total rate cap are logged (if any).
const LOG_REFUSALS_EVERY: Duration = Duration::from_secs(60);

pub struct PingGate {
    state: Mutex<State>,
}

struct State {
    limits: Effective,
    fail_closed: bool,
    /// Token bucket for the total rate; holds up to [`bucket_size`] Pings.
    tokens: f64,
    refilled_at: Instant,
    /// Pings refused for the rate cap since `refusals_logged_at`.
    refused: u64,
    refusals_logged_at: Instant,
}

impl PingGate {
    pub fn new(limits: Effective) -> PingGate {
        PingGate {
            state: Mutex::new(State {
                limits,
                fail_closed: false,
                tokens: limits.max_pings_per_sec as f64,
                refilled_at: Instant::now(),
                refused: 0,
                refusals_logged_at: Instant::now(),
            }),
        }
    }

    /// Whether a Pinger may send one Ping now. If true, the Ping counts
    /// against the total rate, so send it; if false, don't send or record it.
    pub fn may_send(&self) -> bool {
        let mut s = self.state.lock().unwrap();
        if s.fail_closed {
            return false;
        }
        let now = Instant::now();
        let rate = s.limits.max_pings_per_sec as f64;
        let elapsed = now.duration_since(s.refilled_at).as_secs_f64();
        s.tokens = (s.tokens + elapsed * rate).min(bucket_size(rate));
        s.refilled_at = now;
        if s.tokens >= 1.0 {
            s.tokens -= 1.0;
            true
        } else {
            s.refused += 1;
            false
        }
    }

    /// Time between Pings for the same Pair and protocol.
    pub fn ping_interval(&self) -> Duration {
        self.state.lock().unwrap().limits.ping_interval
    }

    /// Largest payload a Ping may carry, in bytes.
    pub fn max_payload_bytes(&self) -> u32 {
        self.state.lock().unwrap().limits.max_payload_bytes
    }

    pub fn set_limits(&self, limits: Effective) {
        let mut s = self.state.lock().unwrap();
        s.tokens = s.tokens.min(bucket_size(limits.max_pings_per_sec as f64));
        s.limits = limits;
    }

    /// Stops (true) or resumes (false) all sending.
    pub fn set_fail_closed(&self, fail_closed: bool) {
        self.state.lock().unwrap().fail_closed = fail_closed;
    }

    /// Logs how many Pings the rate cap refused, at most once a minute.
    /// Call it often.
    pub fn log_refusals(&self) {
        let mut s = self.state.lock().unwrap();
        if s.refusals_logged_at.elapsed() < LOG_REFUSALS_EVERY {
            return;
        }
        s.refusals_logged_at = Instant::now();
        let refused = std::mem::take(&mut s.refused);
        if refused > 0 {
            eprintln!(
                "pingmesh agent: max_pings_per_sec ({}/s) refused {refused} Pings in the last {} s",
                s.limits.max_pings_per_sec,
                LOG_REFUSALS_EVERY.as_secs()
            );
        }
    }
}

/// Most tokens the bucket holds at `rate` Pings/s: one second's worth, plus
/// one so that Pingers ticking together at the same moment each second don't
/// lose the fraction of a token left over from the last round.
fn bucket_size(rate: f64) -> f64 {
    if rate == 0.0 { 0.0 } else { rate + 1.0 }
}
