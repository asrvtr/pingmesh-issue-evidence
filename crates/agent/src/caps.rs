//! Compiled-in safety caps. Config ([`Limits`]) may make the Agent gentler
//! than these, never harsher: a setting beyond a cap is clamped to it.

use std::time::Duration;

use pingmesh_export::Limits;

/// Least time between Pings for the same Pair and protocol.
pub const MIN_PING_INTERVAL: Duration = Duration::from_secs(1);
/// Largest payload any Ping may carry.
pub const MAX_PAYLOAD_BYTES: u32 = 1500;
/// Most Pings sent per second, over every Pair and protocol.
pub const MAX_PINGS_PER_SEC: u32 = 1000;
/// Most bytes of complete Windows kept on disk. A full Mesh of about 60
/// Probes writes roughly 150 MB a day, and the Agent stops pinging after
/// 24 h without an export, so this holds more than that with room to spare.
pub const MAX_BUFFER_BYTES: u64 = 1 << 30;

/// The limits the Agent actually works to: the config's, within the caps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Effective {
    /// Time between Pings for the same Pair and protocol.
    pub ping_interval: Duration,
    pub max_payload_bytes: u32,
    pub max_pings_per_sec: u32,
    pub max_buffer_bytes: u64,
}

impl Default for Effective {
    fn default() -> Effective {
        Effective::within_caps(&Limits::default()).0
    }
}

impl Effective {
    /// The limits `asked` for, each clamped to its cap, plus one log message
    /// per clamp.
    pub fn within_caps(asked: &Limits) -> (Effective, Vec<String>) {
        let mut clamps = Vec::new();
        let mut clamp = |setting: &str, asked: String, cap: String| {
            clamps.push(format!(
                "config asks for {setting} = {asked}, beyond the compiled-in cap; clamped to {cap}"
            ));
        };
        let min_interval_ms = MIN_PING_INTERVAL.as_millis() as u64;
        let ping_interval_ms = match asked.ping_interval_ms {
            Some(ms) if ms < min_interval_ms => {
                clamp(
                    "ping_interval_ms",
                    ms.to_string(),
                    min_interval_ms.to_string(),
                );
                min_interval_ms
            }
            Some(ms) => ms,
            None => min_interval_ms,
        };
        let mut at_most = |setting: &str, asked: Option<u64>, cap: u64| match asked {
            Some(n) if n > cap => {
                clamp(setting, n.to_string(), cap.to_string());
                cap
            }
            Some(n) => n,
            None => cap,
        };
        let max_payload_bytes = at_most(
            "max_payload_bytes",
            asked.max_payload_bytes.map(u64::from),
            MAX_PAYLOAD_BYTES.into(),
        ) as u32;
        let max_pings_per_sec = at_most(
            "max_pings_per_sec",
            asked.max_pings_per_sec.map(u64::from),
            MAX_PINGS_PER_SEC.into(),
        ) as u32;
        let max_buffer_bytes =
            at_most("max_buffer_bytes", asked.max_buffer_bytes, MAX_BUFFER_BYTES);
        let effective = Effective {
            ping_interval: Duration::from_millis(ping_interval_ms),
            max_payload_bytes,
            max_pings_per_sec,
            max_buffer_bytes,
        };
        (effective, clamps)
    }
}
