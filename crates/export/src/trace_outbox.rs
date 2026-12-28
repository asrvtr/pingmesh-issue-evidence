//! Versioned Agent early-trace outbox contract (issue #68 Release B1).
//!
//! The outbox is separate from the Window export and does not change
//! [`crate::FORMAT_VERSION`] or ADR-0005. Each entry is one self-contained
//! early trace document with stable identity and bounded schema. Entries are
//! exported as NDJSON after a cursor `<outbox_id>:<sequence>`, followed by one
//! final [`TraceExportLine::Cursor`]. Reads are cursor-based and
//! non-destructive.

use serde::{Deserialize, Serialize};

use crate::{Family, TraceTiming};

/// Version of the local early-trace outbox entry format.
pub const OUTBOX_FORMAT: u32 = 1;
/// At most this many entries are kept in one Probe's outbox.
pub const MAX_OUTBOX_ENTRIES: usize = 64;
/// At most this many bytes of entries are kept in one Probe's outbox.
pub const MAX_OUTBOX_BYTES: usize = 2 * 1024 * 1024;
/// Entries older than this are pruned on append/export.
pub const OUTBOX_TTL_SECS: i64 = 6 * 60 * 60;
/// Largest single serialized entry accepted (also fits inside the 2 MiB cap).
pub const MAX_OUTBOX_ENTRY_BYTES: usize = MAX_OUTBOX_BYTES;
/// Most entries one `export-traces` pull returns, and most the Controller
/// accepts in one pull. A larger outbox is drained over successive pulls.
pub const MAX_OUTBOX_EXPORT_ENTRIES: usize = 32;
/// Stable origin label carried by Agent-triggered early traces.
pub const EARLY_ORIGIN: &str = "agent_early";

/// Stable id for one early trace: `early:<metro>:<started_at_ms>:<peer>:<family>`.
/// The same burst attempt gets the same `trace_id` across repeated pulls and a
/// Rebuild, so Controller ingestion can deduplicate it.
pub fn early_trace_id(
    source_metro: &str,
    started_at_ms: i64,
    peer: &str,
    family: Family,
) -> String {
    let family = family_number(family);
    format!("early:{source_metro}:{started_at_ms}:{peer}:{family}")
}

pub fn family_number(family: Family) -> u8 {
    match family {
        Family::Ipv4 => 4,
        Family::Ipv6 => 6,
    }
}

pub fn family_from_number(family: u8) -> Option<Family> {
    match family {
        4 => Some(Family::Ipv4),
        6 => Some(Family::Ipv6),
        _ => None,
    }
}

fn default_hops() -> serde_json::Value {
    serde_json::Value::Array(Vec::new())
}

fn default_dest_probe() -> serde_json::Value {
    serde_json::json!({
        "ttl": 30, "requested": 0, "late_ms": 900,
        "mtr_version": "unknown", "probes": []
    })
}

/// One outbox entry: the A3 Agent trace document fields plus stable identity
/// and early-trigger metadata. Additive fields are read with serde defaults.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TraceOutboxEntry {
    /// Must be [`OUTBOX_FORMAT`].
    pub outbox_format: u32,
    /// Monotonic sequence assigned by the Agent when written (>= 1).
    pub sequence: u64,
    /// Stable entry id, same as [`Self::trace_id`].
    pub id: String,
    /// Stable trace id used by the Controller for deduplication.
    pub trace_id: String,
    /// `agent_early`.
    pub origin: String,
    /// Early episode identity `(source, dest, family, onset, kind)`.
    pub episode_key: String,
    /// When the trace actually started, Unix milliseconds.
    pub started_at_ms: i64,
    /// Destination Metro (peer named in the Agent's signed config).
    pub peer: String,
    /// Destination address from the Agent's config.
    pub addr: String,
    /// 4 or 6.
    pub family: u8,
    /// Protocol name; early traces are `icmp`.
    pub protocol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Path probes per hop.
    pub count: u32,
    /// mtr hop array (A3 Agent JSON).
    #[serde(default = "default_hops")]
    pub hops: serde_json::Value,
    /// mtr raw path report, bounded by the Agent.
    #[serde(default)]
    pub raw: String,
    /// Fixed-TTL destination sample (A3 Agent JSON).
    #[serde(default = "default_dest_probe")]
    pub dest_probe: serde_json::Value,
    /// Bounded path failure error, when the path report failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_error: Option<String>,
    /// A3 monotonic trace-start-relative phase timing.
    pub timing: TraceTiming,
}

impl TraceOutboxEntry {
    /// Whether the entry schema is safe to store/ingest. Validation is
    /// deliberately bounded and independent of the Controller's inventory.
    pub fn validate(&self) -> Result<(), String> {
        if self.outbox_format != OUTBOX_FORMAT {
            return Err(format!(
                "unsupported outbox_format {} (expected {OUTBOX_FORMAT})",
                self.outbox_format
            ));
        }
        if self.sequence == 0 {
            return Err("outbox sequence must be >= 1".into());
        }
        if self.id.is_empty() || self.trace_id.is_empty() {
            return Err("empty outbox/trace id".into());
        }
        if self.id != self.trace_id {
            return Err("outbox id and trace_id differ".into());
        }
        if !self.id.starts_with("early:") || self.id.len() > 256 {
            return Err("invalid early trace id".into());
        }
        if self.origin != EARLY_ORIGIN {
            return Err(format!("unexpected origin {:?}", self.origin));
        }
        if self.episode_key.is_empty() || self.episode_key.len() > 512 {
            return Err("invalid episode_key".into());
        }
        if self.peer.is_empty() || self.peer.len() > 128 {
            return Err("invalid peer".into());
        }
        if self.addr.is_empty() || self.addr.len() > 64 {
            return Err("invalid addr".into());
        }
        if family_from_number(self.family).is_none() {
            return Err(format!("invalid family {}", self.family));
        }
        if self.protocol != "icmp" {
            return Err(format!(
                "unexpected early trace protocol {:?}",
                self.protocol
            ));
        }
        if self.count == 0 || self.count > crate::MAX_TRACE_COUNT {
            return Err(format!("invalid trace count {}", self.count));
        }
        if self.started_at_ms <= 0 {
            return Err("invalid started_at_ms".into());
        }
        if self.raw.len() > 1024 * 1024 {
            return Err("raw report exceeds 1 MiB".into());
        }
        if let Some(e) = &self.path_error
            && e.len() > crate::MAX_PATH_ERROR_BYTES
        {
            return Err("path_error exceeds bound".into());
        }
        if self.timing.measurement_order != "dest_first" {
            return Err("unexpected measurement_order".into());
        }
        let _ = &self.hops;
        let _ = &self.dest_probe;
        Ok(())
    }
}

/// One line of `pingmesh agent export-traces` output.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TraceExportLine {
    Trace(TraceOutboxEntry),
    Cursor { cursor: String },
}

/// Parses a cursor `<outbox_id>:<sequence>`. No colon means an unknown/
/// malformed cursor, treated as a different outbox id and read from start.
pub fn parse_outbox_cursor(cursor: &str) -> Option<(&str, u64)> {
    let (id, seq) = cursor.rsplit_once(':')?;
    if id.is_empty() {
        return None;
    }
    let seq = seq.parse::<u64>().ok()?;
    Some((id, seq))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> TraceOutboxEntry {
        TraceOutboxEntry {
            outbox_format: OUTBOX_FORMAT,
            sequence: 1,
            id: early_trace_id("ams", 1_766_102_400_000, "fra", Family::Ipv4),
            trace_id: early_trace_id("ams", 1_766_102_400_000, "fra", Family::Ipv4),
            origin: EARLY_ORIGIN.into(),
            episode_key: "ams>fra|ipv4|1766102400|early".into(),
            started_at_ms: 1_766_102_400_000,
            peer: "fra".into(),
            addr: "203.0.113.9".into(),
            family: 4,
            protocol: "icmp".into(),
            port: None,
            count: 30,
            hops: serde_json::json!([]),
            raw: String::new(),
            dest_probe: default_dest_probe(),
            path_error: None,
            timing: TraceTiming {
                dest_probe_start_ms: 0,
                dest_probe_end_ms: 20_000,
                path_report_start_ms: 20_000,
                path_report_end_ms: 30_000,
                measurement_order: "dest_first".into(),
            },
        }
    }

    #[test]
    fn stable_early_id_and_validation() {
        let e = sample();
        assert_eq!(e.id, "early:ams:1766102400000:fra:4");
        assert!(e.validate().is_ok());
        let mut bad = e.clone();
        bad.outbox_format = 2;
        assert!(bad.validate().is_err());
        let mut bad = e.clone();
        bad.protocol = "tcp".into();
        assert!(bad.validate().is_err());
    }

    #[test]
    fn cursor_round_trip_and_malformed() {
        assert_eq!(parse_outbox_cursor("abc:12"), Some(("abc", 12)));
        assert_eq!(parse_outbox_cursor(":12"), None);
        assert_eq!(parse_outbox_cursor("abc"), None);
        assert_eq!(parse_outbox_cursor("abc:x"), None);
    }
}
