//! Whole-run destination probes from a supplementary fixed-TTL mtr run.
//!
//! A normal path report has per-TTL counters and cannot account for every
//! requested sequence when paths have different lengths. Running mtr with
//! equal first and maximum TTLs sends every sequence with enough TTL to reach
//! the destination; these types preserve each sequence's outcome.

use std::collections::HashMap;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};

const MAX_LINE_BYTES: usize = 4096;
const MAX_PROBES: u32 = 100;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DestOutcome {
    Answered,
    NoReply,
    Late,
    Other,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DestProbeResult {
    pub seq: u64,
    pub outcome: DestOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_us: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addr: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DestProbe {
    pub ttl: u32,
    pub requested: u32,
    pub late_ms: u32,
    pub mtr_version: String,
    pub probes: Vec<DestProbeResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub raw: String,
}

impl DestProbe {
    pub fn failure(ttl: u32, requested: u32, late_ms: u32, version: &str, error: String) -> Self {
        Self {
            ttl,
            requested,
            late_ms,
            mtr_version: version.to_string(),
            probes: Vec::new(),
            error: Some(error),
            raw: String::new(),
        }
    }

    /// Whether this run produced a complete destination measurement. A
    /// failed or truncated run (no probes, an error, or a probe count that
    /// does not match the request) is not usable as a trace result.
    pub fn has_usable_result(&self) -> bool {
        self.error.is_none()
            && self.requested > 0
            && self.probes.len() == self.requested as usize
    }
}

/// Parse mtr 0.94--0.97 raw output from a fixed first/max TTL run. Every `x`
/// send must be present exactly once; replies are joined by mtr's sequence
/// token and the latest `h` responder at that raw position.
pub fn parse_dest_probe(
    raw: &str,
    destination: IpAddr,
    requested: u32,
    ttl: u32,
    late_ms: u32,
    version: &str,
) -> DestProbe {
    let destination = destination.to_string();
    let fail = |error: String| {
        let mut p = DestProbe::failure(ttl, requested, late_ms, version, error);
        p.raw = raw.to_string();
        p
    };
    if requested == 0 || requested > MAX_PROBES {
        return fail(format!("invalid requested probe count {requested}"));
    }
    let mut order = Vec::<u64>::new();
    let mut sends = HashMap::<u64, u32>::new();
    let mut responders = HashMap::<u32, String>::new();
    let mut replies = HashMap::<u64, (u32, u64, String)>::new();
    for (line_no, line) in raw.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        if line.len() > MAX_LINE_BYTES {
            return fail(format!("raw line {} is too long", line_no + 1));
        }
        let f: Vec<&str> = line.split_whitespace().collect();
        let number = |s: &str| s.parse::<u64>().ok();
        match f.first().copied() {
            Some("x") if f.len() == 3 => {
                let (Some(pos), Some(seq)) = (number(f[1]), number(f[2])) else {
                    return fail(format!("malformed raw send at line {}", line_no + 1));
                };
                if pos + 1 != u64::from(ttl) || sends.insert(seq, pos as u32).is_some() {
                    return fail(format!(
                        "duplicate or wrong-TTL raw send at line {}",
                        line_no + 1
                    ));
                }
                order.push(seq);
                if order.len() > requested as usize {
                    return fail("more probes were sent than requested".into());
                }
            }
            Some("h") if f.len() == 3 => {
                let Some(pos) = number(f[1]) else {
                    return fail(format!("malformed raw responder at line {}", line_no + 1));
                };
                let Ok(addr) = f[2].parse::<IpAddr>() else {
                    return fail(format!("invalid raw responder at line {}", line_no + 1));
                };
                responders.insert(pos as u32, addr.to_string());
            }
            Some("p") if f.len() == 4 => {
                let (Some(pos), Some(us), Some(seq)) = (number(f[1]), number(f[2]), number(f[3]))
                else {
                    return fail(format!("malformed raw reply at line {}", line_no + 1));
                };
                let Some(sent_pos) = sends.get(&seq).copied() else {
                    return fail(format!("raw reply without a send at line {}", line_no + 1));
                };
                if sent_pos != pos as u32 || replies.contains_key(&seq) {
                    return fail(format!(
                        "duplicate or mismatched raw reply at line {}",
                        line_no + 1
                    ));
                }
                let Some(addr) = responders.get(&(pos as u32)).cloned() else {
                    return fail(format!(
                        "raw reply without a responder at line {}",
                        line_no + 1
                    ));
                };
                replies.insert(seq, (pos as u32, us, addr));
            }
            _ => return fail(format!("unrecognised raw line {}", line_no + 1)),
        }
    }
    if order.len() != requested as usize {
        return fail(format!(
            "{} of {requested} requested probes were recorded",
            order.len()
        ));
    }
    let late_us = u64::from(late_ms) * 1000;
    let probes = order
        .into_iter()
        .map(|seq| {
            if let Some((_, us, addr)) = replies.get(&seq) {
                let (outcome, kept_addr) = if addr != &destination {
                    (DestOutcome::Other, Some(addr.clone()))
                } else if *us >= late_us {
                    (DestOutcome::Late, None)
                } else {
                    (DestOutcome::Answered, None)
                };
                DestProbeResult {
                    seq,
                    outcome,
                    rtt_us: Some(*us),
                    addr: kept_addr,
                }
            } else {
                DestProbeResult {
                    seq,
                    outcome: DestOutcome::NoReply,
                    rtt_us: None,
                    addr: None,
                }
            }
        })
        .collect();
    DestProbe {
        ttl,
        requested,
        late_ms,
        mtr_version: version.to_string(),
        probes,
        error: None,
        raw: raw.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_ttl_raw_accounts_for_every_destination_probe() {
        let raw =
            "x 29 100\nh 29 203.0.113.9\np 29 950000 100\nx 29 101\nx 29 102\np 29 1000 102\n";
        let p = parse_dest_probe(raw, "203.0.113.9".parse().unwrap(), 3, 30, 900, "0.95");
        assert_eq!(p.error, None);
        assert_eq!(p.probes.len(), 3);
        assert_eq!(p.probes[0].outcome, DestOutcome::Late);
        assert_eq!(p.probes[1].outcome, DestOutcome::NoReply);
        assert_eq!(p.probes[2].outcome, DestOutcome::Answered);
    }

    #[test]
    fn fixed_ttl_raw_fails_closed_and_names_other_responders() {
        let missing = parse_dest_probe(
            "x 29 100\n",
            "203.0.113.9".parse().unwrap(),
            2,
            30,
            900,
            "0.95",
        );
        assert!(missing.error.is_some());
        let other = parse_dest_probe(
            "x 29 100\nh 29 192.0.2.1\np 29 1000 100\n",
            "203.0.113.9".parse().unwrap(),
            1,
            30,
            900,
            "0.95",
        );
        assert_eq!(other.error, None);
        assert_eq!(other.probes[0].outcome, DestOutcome::Other);
        assert_eq!(other.probes[0].addr.as_deref(), Some("192.0.2.1"));
    }

    #[test]
    fn malformed_duplicate_and_mismatched_raw_lines_fail_closed() {
        for raw in [
            "x 29 100\nx 29 100\n",
            "x 28 100\n",
            "p 29 1000 100\n",
            "x 29 100\np 29 1000 100\n",
            "x 29 100\nh 29 203.0.113.9\np 29 1000 100\np 29 1000 100\n",
        ] {
            let p = parse_dest_probe(raw, "203.0.113.9".parse().unwrap(), 1, 30, 900, "0.95");
            assert!(p.error.is_some(), "{raw:?}");
        }
    }
}
