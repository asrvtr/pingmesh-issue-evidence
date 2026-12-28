//! Parsing of `mtr --report` text, shared by the Agent that runs a trace and
//! the Controller that reads one back (issue #32).
//!
//! mtr prints one main line per TTL (`  3.|-- 198.51.100.7  0.0%  10 ...`)
//! and, when more than one address answered for that TTL, an indented line
//! per extra address. Older mtr versions mark the extra line with `|--` on
//! an indented line; mtr 0.95 and later print the address alone, indented to
//! the address column. Both are read here and kept on the hop, in the order
//! mtr printed them, the main line's address first.
//!
//! The parser is bounded and fails closed: a report larger than a normal
//! trace, a malformed hop line, a duplicate TTL, or more responding
//! addresses for a TTL than we keep marks every parsed hop `incomplete`, so
//! the Controller can call the sample inconclusive instead of treating a
//! truncated parse as a whole-run measurement.

use std::collections::HashSet;
use std::net::IpAddr;

/// Longest line a real `mtr --report` prints; a longer one is not a hop.
const MAX_LINE_BYTES: usize = 4096;
/// IPv4/IPv6 TTL is 8 bits; mtr prints at most 255 hops. One extra for TTL 0
/// never used, so a real report never reaches this bound.
const MAX_HOPS: usize = 256;
/// Every responding address kept for one TTL (ECMP groups are far smaller).
pub const MAX_ADDRS_PER_HOP: usize = 64;

/// One hop of an `mtr --report`.
#[derive(Clone, Debug, PartialEq)]
pub struct MtrHop {
    pub ttl: u32,
    /// The address on the main `N.|--` line, `None` for `???`.
    pub addr: Option<String>,
    /// Every address that answered at this TTL, the main line's `addr`
    /// first and the extra-address lines after it. Empty for a hop that
    /// never answered.
    pub addrs: Vec<String>,
    pub loss_pct: f64,
    pub sent: u32,
    pub last_ms: f64,
    pub avg_ms: f64,
    pub best_ms: f64,
    pub worst_ms: f64,
    pub stdev_ms: f64,
    /// Set on every hop of a report the parser could not fully account for
    /// (malformed hop line, duplicate TTL, too many addresses, huge line),
    /// so classification fails closed to inconclusive.
    pub incomplete: bool,
}

/// Reads the hops of an `mtr --report`, including the extra responding
/// addresses mtr prints on indented lines below a hop. Header lines and
/// anything that is neither a hop nor an extra address are skipped (they
/// stay in the trace's `raw`).
pub fn parse_report(report: &str) -> Vec<MtrHop> {
    let mut hops: Vec<MtrHop> = Vec::new();
    let mut current: Option<usize> = None;
    let mut report_incomplete = false;
    let mut seen_ttls: HashSet<u32> = HashSet::new();
    for line in report.lines() {
        let trimmed = line.trim();
        if line.len() > MAX_LINE_BYTES {
            if line.starts_with(char::is_whitespace) || looks_like_main_hop(line) {
                report_incomplete = true;
            }
            current = None;
            continue;
        }
        if trimmed.is_empty() {
            current = None;
            continue;
        }
        if let Some(hop) = parse_line(line) {
            if !seen_ttls.insert(hop.ttl) || hops.len() >= MAX_HOPS {
                report_incomplete = true;
                current = None;
                continue;
            }
            hops.push(hop);
            current = Some(hops.len() - 1);
            continue;
        }
        if looks_like_main_hop(line) {
            // A line shaped like a hop that did not parse (wrong number of
            // fields, invalid loss/sent/timings): do not let it hide a
            // responder or make the rest look complete.
            report_incomplete = true;
            current = None;
            continue;
        }
        if line.starts_with(char::is_whitespace) {
            if let Some(addr) = parse_extra_address(line) {
                if let Some(i) = current {
                    let hop = &mut hops[i];
                    if !hop.addrs.contains(&addr) {
                        if hop.addrs.len() >= MAX_ADDRS_PER_HOP {
                            report_incomplete = true;
                        } else {
                            hop.addrs.push(addr);
                        }
                    }
                }
                // An indented address before any hop is ignored.
                continue;
            }
            // Indented decoration (MPLS labels, ASN/IP info) is not a
            // responder; keep the current hop so a later extra line still
            // belongs to it.
            continue;
        }
        // Header or other non-indented text ends the current hop's extras.
        current = None;
    }
    if report_incomplete {
        for h in &mut hops {
            h.incomplete = true;
        }
    }
    hops
}

fn looks_like_main_hop(line: &str) -> bool {
    let line = line.trim_start();
    let Some((ttl, _)) = line.split_once(".|--") else {
        return false;
    };
    !ttl.is_empty() && ttl.bytes().all(|b| b.is_ascii_digit())
}

fn parse_line(line: &str) -> Option<MtrHop> {
    let line = line.trim_start();
    let (ttl, rest) = line.split_once(".|--")?;
    let ttl: u32 = ttl.trim().parse().ok()?;
    if !(1..=255).contains(&ttl) {
        return None;
    }
    let f: Vec<&str> = rest.split_whitespace().collect();
    if f.len() != 8 {
        return None;
    }
    let num = |s: &str| s.trim_end_matches('%').parse::<f64>().ok();
    let loss = num(f[1])?;
    if !loss.is_finite() || !(0.0..=100.0).contains(&loss) {
        return None;
    }
    let time = |s: &str| -> Option<f64> {
        let v = num(s)?;
        (v.is_finite() && v >= 0.0).then_some(v)
    };
    let last_ms = time(f[3])?;
    let avg_ms = time(f[4])?;
    let best_ms = time(f[5])?;
    let worst_ms = time(f[6])?;
    let stdev_ms = time(f[7])?;
    let addr = (f[0] != "???").then(|| f[0].to_string());
    Some(MtrHop {
        ttl,
        addrs: addr.iter().cloned().collect(),
        addr,
        loss_pct: loss,
        sent: f[2].parse().ok()?,
        last_ms,
        avg_ms,
        best_ms,
        worst_ms,
        stdev_ms,
        incomplete: false,
    })
}

/// An indented extra-address line: either mtr's `ADDR` alone or the older
/// indented line marked with `|--`. Only a real IP address is accepted, so a
/// header, MPLS label line or a malformed hop line is never taken for one.
fn parse_extra_address(line: &str) -> Option<String> {
    if !line.starts_with(char::is_whitespace) {
        return None;
    }
    let trimmed = line.trim();
    if trimmed.is_empty() || looks_like_main_hop(line) {
        return None;
    }
    let candidate = match trimmed.rsplit_once("|--") {
        Some((_, after)) => after.trim(),
        None => trimmed,
    };
    let token = candidate.split_whitespace().next()?;
    token.parse::<IpAddr>().ok()?;
    Some(token.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ISSUE_32_REPORT: &str = "Start: 2026-12-22T03:37:24+0000
HOST: ord                                  Loss%   Snt   Last   Avg  Best  Wrst StDev
 15.|-- 66.55.132.245                       10.0%    10   80.1  81.0  79.5  90.2   2.1
        64.176.215.47
 16.|-- 64.176.215.47                       12.5%     8   82.0  83.2  81.1  95.0   3.4
";

    const FULL_ISSUE_32: &str =
        include_str!("../../controller/tests/fixtures/trace-1797910660.txt");

    #[test]
    fn keeps_the_extra_address_lines_on_the_hop_that_printed_them() {
        let hops = parse_report(ISSUE_32_REPORT);
        assert_eq!(hops.len(), 2, "extra-address lines are not hops");
        assert_eq!(hops[0].ttl, 15);
        assert_eq!(hops[0].addr.as_deref(), Some("66.55.132.245"));
        assert_eq!(hops[0].addrs, ["66.55.132.245", "64.176.215.47"]);
        assert_eq!(hops[0].sent, 10);
        assert_eq!(hops[1].ttl, 16);
        assert_eq!(hops[1].addr.as_deref(), Some("64.176.215.47"));
        assert_eq!(hops[1].addrs, ["64.176.215.47"]);
        assert_eq!(hops[1].sent, 8);
        assert_eq!(hops[1].loss_pct, 12.5);
        assert!(!hops.iter().any(|h| h.incomplete));
    }

    #[test]
    fn parses_the_full_issue_32_report_with_silent_hops_trailing_spaces_and_dot_floats() {
        let hops = parse_report(FULL_ISSUE_32);
        assert_eq!(hops.len(), 16);
        assert_eq!(hops[2].ttl, 3);
        assert_eq!(hops[2].addrs, ["10.67.2.9", "10.67.0.245"]);
        // Silent hops keep `???` and get no extras.
        assert_eq!(hops[3].ttl, 4);
        assert_eq!(hops[3].addr, None);
        assert!(hops[3].addrs.is_empty());
        assert_eq!(hops[12].ttl, 13);
        assert_eq!(hops[12].addr, None);
        // Multiple extras and a trailing-dot timing value.
        assert_eq!(hops[5].ttl, 6);
        assert_eq!(
            hops[5].addrs,
            ["10.67.4.101", "10.67.4.105", "10.67.4.113", "10.67.4.117"]
        );
        assert_eq!(hops[5].avg_ms, 118.4);
        assert_eq!(hops[5].worst_ms, 1054.0);
        // TTL 15 has the destination as its extra address; TTL 16 has 8 of
        // the 10 requested probes.
        assert_eq!(hops[14].ttl, 15);
        assert_eq!(hops[14].addr.as_deref(), Some("66.55.132.245"));
        assert_eq!(hops[14].addrs, ["66.55.132.245", "64.176.215.47"]);
        assert_eq!(hops[14].sent, 10);
        assert_eq!(hops[15].ttl, 16);
        assert_eq!(hops[15].addr.as_deref(), Some("64.176.215.47"));
        assert_eq!(hops[15].sent, 8);
        assert_eq!(hops[15].loss_pct, 12.5);
        assert!(!hops.iter().any(|h| h.incomplete));
        let extras: usize = hops.iter().map(|h| h.addrs.len().saturating_sub(1)).sum();
        assert_eq!(extras, 10, "the issue raw has 10 extra-address lines");
    }

    #[test]
    fn reads_the_older_backtick_pipe_extra_address_lines() {
        let report = "  3.|-- 198.51.100.7               0.0%    10  140.1 141.0 139.9 150.2   3.1
      |  `|-- 198.51.100.8
  4.|-- 203.0.113.9                2.0%    10  290.0 291.5 288.0 300.1   4.4
";
        let hops = parse_report(report);
        assert_eq!(hops.len(), 2);
        assert_eq!(hops[0].addr.as_deref(), Some("198.51.100.7"));
        assert_eq!(hops[0].addrs, ["198.51.100.7", "198.51.100.8"]);
        assert_eq!(hops[1].addrs, ["203.0.113.9"]);
        assert!(!hops.iter().any(|h| h.incomplete));
    }

    #[test]
    fn silent_hops_and_headers_are_not_extra_addresses() {
        let report = "Start: 2026-12-20T10:00:00+0000
HOST: itm                         Loss%   Snt   Last   Avg  Best  Wrst StDev
        192.0.2.99
  1.|-- 10.1.0.1                   0.0%    10    0.5   0.6   0.4   1.0   0.2
  2.|-- ???                      100.0    10    0.0   0.0   0.0   0.0   0.0
  3.|-- not-an-ip                  0.0%    10    0.5   0.6   0.4   1.0   0.2
        2001:db8::1
";
        let hops = parse_report(report);
        assert_eq!(hops.len(), 3);
        assert!(hops[1].addrs.is_empty());
        assert_eq!(hops[2].addrs, ["not-an-ip", "2001:db8::1"]);
        assert!(!hops.iter().any(|h| h.incomplete));
        assert!(parse_report("mtr: unknown host\n").is_empty());
    }

    #[test]
    fn stray_continuation_after_a_header_or_blank_does_not_attach_to_the_previous_hop() {
        let report = "  1.|-- 10.1.0.1  0.0% 10 0.5 0.6 0.4 1.0 0.2

        192.0.2.1
HOST: x   Loss% Snt Last Avg Best Wrst StDev
        192.0.2.2
  2.|-- 203.0.113.9 0.0% 10 0.5 0.6 0.4 1.0 0.2
";
        let hops = parse_report(report);
        assert_eq!(hops.len(), 2);
        assert_eq!(hops[0].addrs, ["10.1.0.1"]);
    }

    #[test]
    fn malformed_rows_stats_and_duplicates_mark_the_report_incomplete() {
        for bad in [
            "  1.|-- 10.0.0.1 NaN% 10 1 1 1 1 1\n",
            "  1.|-- 10.0.0.1 120.0% 10 1 1 1 1 1\n",
            "  1.|-- 10.0.0.1 -1.0% 10 1 1 1 1 1\n",
            "  1.|-- 10.0.0.1 0.0% 10 -1 1 1 1 1\n",
            "  1.|-- 10.0.0.1 0.0% 10 1 1 1 1\n",
            "  0.|-- 10.0.0.1 0.0% 10 1 1 1 1 1\n",
            "  1.|-- 10.0.0.1 0.0% 10 1 1 1 1 1\n  1.|-- 10.0.0.2 0.0% 10 1 1 1 1 1\n",
        ] {
            let hops = parse_report(bad);
            assert!(
                hops.is_empty() || hops.iter().any(|h| h.incomplete),
                "{bad:?}: {hops:?}"
            );
        }
        // Decoration (MPLS labels) is ignored without making the
        // report incomplete.
        let mpls = "  1.|-- 10.0.0.1 0.0% 10 1 1 1 1 1\n      |  |-- [MPLS: Label 1234]\n  2.|-- 203.0.113.9 0.0% 10 1 1 1 1 1\n";
        let hops = parse_report(mpls);
        assert_eq!(hops.len(), 2);
        assert!(!hops.iter().any(|h| h.incomplete));
    }

    #[test]
    fn too_many_extra_addresses_and_huge_lines_are_bounded_and_fail_closed() {
        let mut report = String::from("  1.|-- 10.0.0.1 0.0% 10 1 1 1 1 1\n");
        for i in 0..(MAX_ADDRS_PER_HOP + 5) {
            report.push_str(&format!("        192.0.2.{}\n", i + 1));
        }
        let hops = parse_report(&report);
        assert_eq!(hops.len(), 1);
        assert_eq!(hops[0].addrs.len(), MAX_ADDRS_PER_HOP);
        assert!(hops[0].incomplete);
        // A huge line is skipped and marks the report incomplete; no panic.
        let huge = format!(
            "  1.|-- 10.0.0.1 0.0% 10 1 1 1 1 1\n        192.0.2.1{}\n",
            " ".repeat(MAX_LINE_BYTES)
        );
        let hops = parse_report(&huge);
        assert_eq!(hops.len(), 1);
        assert!(hops[0].incomplete);
        assert_eq!(hops[0].addrs, ["10.0.0.1"]);
    }
}
