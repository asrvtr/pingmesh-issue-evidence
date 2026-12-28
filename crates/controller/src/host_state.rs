//! Host-state snapshot stored additively beside a trace (issue #25, ADR-0009).
//!
//! A trace is run by the Primary on the source Probe over SSH (ADR-0010).
//! Immediately after `mtr` finishes, the Controller asks the same Probe for a
//! small, read-only snapshot of the host state that issue #25 needed to
//! attribute packet loss: conntrack occupancy, the `inet pingmesh` counters
//! and firewall apply generation, load and recent CPU steal, softirq/NIC/qdisc
//! drop counters, and the kernel count of conntrack table-full messages.
//!
//! The Probe prints `h<TAB>key<TAB>value` lines (see `HOST_STATE_SCRIPT` in
//! [`crate::ssh`]); the Controller parses them into this bounded structure and
//! stores its JSON in the additive `traces.host_state` column. A missing or
//! failed capture never discards the trace: the column is `''`, as it is on
//! rows stored before issue #25's host-state work. The snapshot is not part of
//! the Agent export stream, so ADR-0005 does not apply.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The largest host-state JSON that is stored with a trace. A normal snapshot
/// is a few hundred bytes; this bound keeps an unexpected ruleset or future
/// field from bloating the 90-day `traces` table.
pub const MAX_HOST_STATE_BYTES: usize = 4096;

/// The most raw Probe output the parser reads, so a runaway command cannot
/// make the Controller process an unbounded response.
pub const MAX_HOST_STATE_OUTPUT_BYTES: usize = 64 * 1024;

/// The most `inet pingmesh` counters kept from one snapshot. The Agent's table
/// has at most a handful; extras are ignored in deterministic order.
pub const MAX_NFT_COUNTERS: usize = 16;

const MAX_COUNTER_KEY_CHARS: usize = 48;

/// One nftables counter line in the Probe's `inet pingmesh` table.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct NftCounter {
    pub packets: u64,
    pub bytes: u64,
}

/// A bounded, additive host-state snapshot. Every field is optional because a
/// Probe may lack a tool, file or permission; absent is not zero.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct HostState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nf_conntrack_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nf_conntrack_max: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load1: Option<f64>,
    /// CPU steal over a short sample at trace completion, in percent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steal_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nft_present: Option<bool>,
    /// nftables' handle for the `inet pingmesh` table, a hint that the table
    /// was recreated (its counters reset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nft_table_handle: Option<u64>,
    /// The Agent's monotonic firewall-apply generation on this Probe
    /// (`firewall-applied` in its state dir), so counter resets are visible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firewall_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firewall_applied_at: Option<i64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub nft_counters: BTreeMap<String, NftCounter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub softnet_dropped: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nic_rx_dropped: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nic_tx_dropped: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nic_rx_errors: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nic_tx_errors: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qdisc_dropped: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qdisc_overlimits: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dmesg_table_full: Option<u64>,
}

impl HostState {
    /// Whether the capture produced any reading at all. An empty snapshot is
    /// stored as `''`, not as `{}`.
    pub fn has_data(&self) -> bool {
        self.nf_conntrack_count.is_some()
            || self.nf_conntrack_max.is_some()
            || self.load1.is_some()
            || self.steal_pct.is_some()
            || self.nft_present.is_some()
            || self.nft_table_handle.is_some()
            || self.firewall_generation.is_some()
            || self.firewall_applied_at.is_some()
            || !self.nft_counters.is_empty()
            || self.softnet_dropped.is_some()
            || self.nic_rx_dropped.is_some()
            || self.nic_tx_dropped.is_some()
            || self.nic_rx_errors.is_some()
            || self.nic_tx_errors.is_some()
            || self.qdisc_dropped.is_some()
            || self.qdisc_overlimits.is_some()
            || self.dmesg_table_full.is_some()
    }
}

/// Parses the `h<TAB>key<TAB>value` output of the Controller's Probe command.
/// Invalid, absent (`na`) and unknown lines are ignored; the result is always
/// bounded in bytes and counter count.
pub fn parse_host_state_output(output: &str) -> HostState {
    let mut hs = HostState::default();
    let mut read = 0usize;
    for line in output.lines() {
        read = read.saturating_add(line.len() + 1);
        if read > MAX_HOST_STATE_OUTPUT_BYTES {
            break;
        }
        let Some(rest) = line.strip_prefix("h\t") else {
            continue;
        };
        let Some((key, val)) = rest.split_once('\t') else {
            continue;
        };
        if key == "nft_line" {
            if hs.nft_counters.len() >= MAX_NFT_COUNTERS {
                continue;
            }
            let index = hs.nft_counters.len();
            let Some((packets, bytes)) = parse_nft_counter(val) else {
                continue;
            };
            let base = nft_counter_key(val, index);
            let mut name = base;
            if hs.nft_counters.contains_key(&name) {
                name = format!("{}_{index}", truncate_key(&name));
            }
            hs.nft_counters.insert(name, NftCounter { packets, bytes });
            continue;
        }
        if val.is_empty() || val == "na" {
            continue;
        }
        match key {
            "conntrack_count" => hs.nf_conntrack_count = val.parse::<u64>().ok(),
            "conntrack_max" => hs.nf_conntrack_max = val.parse::<u64>().ok(),
            "load1" => {
                hs.load1 = val
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite() && *v >= 0.0)
            }
            "steal_pct" => {
                hs.steal_pct = val
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite() && (0.0..=100.0).contains(v))
            }
            "nft_present" => {
                hs.nft_present = match val {
                    "1" => Some(true),
                    "0" => Some(false),
                    _ => None,
                }
            }
            "nft_table_handle" => hs.nft_table_handle = val.parse::<u64>().ok(),
            "firewall_generation" => hs.firewall_generation = val.parse::<u64>().ok(),
            "firewall_applied_at" => {
                hs.firewall_applied_at = val.parse::<i64>().ok().filter(|v| *v >= 0)
            }
            "softnet_dropped" => hs.softnet_dropped = val.parse::<u64>().ok(),
            "nic_rx_dropped" => hs.nic_rx_dropped = val.parse::<u64>().ok(),
            "nic_tx_dropped" => hs.nic_tx_dropped = val.parse::<u64>().ok(),
            "nic_rx_errors" => hs.nic_rx_errors = val.parse::<u64>().ok(),
            "nic_tx_errors" => hs.nic_tx_errors = val.parse::<u64>().ok(),
            "qdisc_dropped" => hs.qdisc_dropped = val.parse::<u64>().ok(),
            "qdisc_overlimits" => hs.qdisc_overlimits = val.parse::<u64>().ok(),
            "dmesg_table_full" => hs.dmesg_table_full = val.parse::<u64>().ok(),
            _ => {}
        }
    }
    hs
}

/// `counter packets N bytes M` from an `nft list table inet pingmesh` line.
fn parse_nft_counter(line: &str) -> Option<(u64, u64)> {
    let rest = line.split("counter packets ").nth(1)?;
    let mut words = rest.split_whitespace();
    let packets = words.next()?.parse::<u64>().ok()?;
    while let Some(word) = words.next() {
        if word == "bytes" {
            let bytes = words.next()?.parse::<u64>().ok()?;
            return Some((packets, bytes));
        }
    }
    None
}

fn truncate_key(key: &str) -> String {
    key.chars().take(MAX_COUNTER_KEY_CHARS).collect()
}

/// Stable names for the counters the Agent's firewall defines, with a bounded
/// fallback for any other counter line.
fn nft_counter_key(line: &str, index: usize) -> String {
    if let Some(pos) = line.find("comment \"")
        && let Some(end) = line[pos + 9..].find('"')
    {
        let comment = &line[pos + 9..pos + 9 + end];
        let known = if comment.contains("Agent port from a sender that is not a peer") {
            Some("non_peer_agent_port_dropped")
        } else if comment.contains("STAMP port from a sender that is not a peer") {
            Some("non_peer_stamp_port_dropped")
        } else if comment.contains("no rule matched") {
            Some("policy_dropped")
        } else {
            None
        };
        if let Some(key) = known {
            return key.to_string();
        }
        let slug: String = comment
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .take(MAX_COUNTER_KEY_CHARS)
            .collect();
        let slug = slug.trim_matches('_');
        if !slug.is_empty() {
            return format!("comment_{slug}");
        }
    }
    if line.contains("@probes4") {
        if line.contains("udp") {
            return "peer_stamp_accept_v4".into();
        }
        if line.contains("tcp") {
            return "peer_tcp_accept_v4".into();
        }
    }
    if line.contains("@probes6") {
        if line.contains("udp") {
            return "peer_stamp_accept_v6".into();
        }
        if line.contains("tcp") {
            return "peer_tcp_accept_v6".into();
        }
    }
    format!("rule_{index}")
}

/// Serializes a snapshot to the stored JSON, trimming counter entries if it
/// would exceed [`MAX_HOST_STATE_BYTES`]. Fixed fields are small enough that
/// the result always fits.
pub fn encode_host_state(hs: &HostState) -> String {
    let mut bounded = hs.clone();
    loop {
        let json = serde_json::to_string(&bounded).unwrap_or_default();
        if json.len() <= MAX_HOST_STATE_BYTES {
            return json;
        }
        let Some(last) = bounded.nft_counters.keys().next_back().cloned() else {
            // The fixed fields cannot approach the bound; fail closed to empty.
            return String::new();
        };
        bounded.nft_counters.remove(&last);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "h\tconntrack_count\t2345\n\
h\tconntrack_max\t7680\n\
h\tload1\t0.42\n\
h\tsteal_pct\t1.25\n\
h\tnft_present\t1\n\
h\tnft_table_handle\t7\n\
h\tfirewall_generation\t4\n\
h\tfirewall_applied_at\t1766300000\n\
h\tsoftnet_dropped\t0\n\
h\tnic_rx_dropped\t0\n\
h\tnic_tx_dropped\t2\n\
h\tnic_rx_errors\t1\n\
h\tnic_tx_errors\t0\n\
h\tqdisc_dropped\t0\n\
h\tqdisc_overlimits\t0\n\
h\tdmesg_table_full\t13\n\
h\tnft_line\ttcp dport 7070 ip saddr @probes4 counter packets 10 bytes 600 accept\n\
h\tnft_line\ttcp dport 7070 ip6 saddr @probes6 counter packets 11 bytes 660 accept\n\
h\tnft_line\tudp dport 7071 ip saddr @probes4 counter packets 12 bytes 720 accept\n\
h\tnft_line\tudp dport 7071 ip6 saddr @probes6 counter packets 13 bytes 780 accept\n\
h\tnft_line\ttcp dport 7070 counter packets 3 bytes 180 comment \"Agent port from a sender that is not a peer: dropped\"\n\
h\tnft_line\tudp dport 7071 counter packets 2 bytes 120 comment \"STAMP port from a sender that is not a peer: dropped\"\n\
h\tnft_line\tcounter packets 20000 bytes 1200000 comment \"no rule matched: dropped by policy\"\n";

    #[test]
    fn parses_every_snapshot_field_and_names_the_firewall_counters() {
        let hs = parse_host_state_output(SAMPLE);
        assert!(hs.has_data());
        assert_eq!(hs.nf_conntrack_count, Some(2345));
        assert_eq!(hs.nf_conntrack_max, Some(7680));
        assert_eq!(hs.load1, Some(0.42));
        assert_eq!(hs.steal_pct, Some(1.25));
        assert_eq!(hs.nft_present, Some(true));
        assert_eq!(hs.nft_table_handle, Some(7));
        assert_eq!(hs.firewall_generation, Some(4));
        assert_eq!(hs.firewall_applied_at, Some(1766300000));
        assert_eq!(hs.softnet_dropped, Some(0));
        assert_eq!(hs.nic_rx_dropped, Some(0));
        assert_eq!(hs.nic_tx_dropped, Some(2));
        assert_eq!(hs.nic_rx_errors, Some(1));
        assert_eq!(hs.qdisc_dropped, Some(0));
        assert_eq!(hs.qdisc_overlimits, Some(0));
        assert_eq!(hs.dmesg_table_full, Some(13));
        assert_eq!(hs.nft_counters.len(), 7);
        assert_eq!(
            hs.nft_counters["peer_tcp_accept_v4"],
            NftCounter {
                packets: 10,
                bytes: 600
            }
        );
        assert_eq!(hs.nft_counters["peer_tcp_accept_v6"].packets, 11);
        assert_eq!(hs.nft_counters["peer_stamp_accept_v4"].packets, 12);
        assert_eq!(hs.nft_counters["peer_stamp_accept_v6"].packets, 13);
        assert_eq!(hs.nft_counters["non_peer_agent_port_dropped"].packets, 3);
        assert_eq!(hs.nft_counters["non_peer_stamp_port_dropped"].packets, 2);
        assert_eq!(hs.nft_counters["policy_dropped"].packets, 20000);
        let json = encode_host_state(&hs);
        let round: HostState = serde_json::from_str(&json).unwrap();
        assert_eq!(round, hs);
        assert!(json.len() < MAX_HOST_STATE_BYTES);
    }

    #[test]
    fn absent_or_invalid_values_are_ignored_not_treated_as_zero() {
        let hs = parse_host_state_output(
            "h\tconntrack_count\tna\nh\tload1\t-1\nh\tsteal_pct\tnan\nh\tnft_present\t2\n\
             garbage\nh\tnft_line\tnot a counter\n",
        );
        assert!(!hs.has_data());
        assert_eq!(hs.nf_conntrack_count, None);
        assert_eq!(hs.load1, None);
        assert_eq!(hs.steal_pct, None);
        assert_eq!(hs.nft_present, None);
        assert!(!parse_host_state_output("").has_data());
    }

    #[test]
    fn parsing_and_serialization_are_bounded() {
        let mut huge = String::new();
        for i in 0..100 {
            huge.push_str(&format!(
                "h\tnft_line\tcounter packets {i} bytes {i} comment \"{}-{i}\"\n",
                "x".repeat(200)
            ));
        }
        let hs = parse_host_state_output(&huge);
        assert_eq!(hs.nft_counters.len(), MAX_NFT_COUNTERS);
        let json = encode_host_state(&hs);
        assert!(json.len() <= MAX_HOST_STATE_BYTES, "{}", json.len());
        // A raw response over the output bound stops at the bound.
        let big = format!(
            "h\tload1\t0.5\n{}",
            "x".repeat(MAX_HOST_STATE_OUTPUT_BYTES + 100)
        );
        assert_eq!(parse_host_state_output(&big).load1, Some(0.5));
    }
}
