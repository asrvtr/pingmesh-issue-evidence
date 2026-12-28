//! The Probe's host firewall (ADR-0006; spec, "Firewall").
//!
//! The Agent owns exactly one nftables table, `inet pingmesh`, and never
//! touches any other. Its input chain drops by default and accepts, for
//! IPv4 and IPv6 alike:
//! - established and related traffic, and loopback;
//! - ICMP and ICMPv6 from anywhere (ICMPv6 includes neighbour discovery);
//! - the Agent's TCP port from the peers' addresses;
//! - the Agent's STAMP port (UDP) from the peers' addresses;
//! - SSH from the Controllers' addresses and the admin ranges.
//!
//! [`apply`] replaces the whole table in one `nft -f` transaction (create,
//! delete and define it again in the same batch), so the host has either
//! the old rules or the new ones, never a mix or none. With the firewall
//! off it deletes the table if there is one.
//!
//! `apply-config` applies the firewall before storing the config, and
//! refuses ([`check_session`]) a firewall that would not let SSH in from
//! the session that pushed it, so a mistyped Controller address cannot lock
//! the Controllers out. `run` applies the stored config's firewall when it
//! starts, which restores the rules after a reboot.

use std::io::{self, Write};
use std::net::IpAddr;
use std::process::{Command, Stdio};

use pingmesh_export::{AgentConfig, HostFirewall};

/// The one nftables table the Agent owns (family `inet`: IPv4 and IPv6).
pub const TABLE: &str = "pingmesh";

/// Refuses `firewall` if it would not let in SSH from the session that
/// pushed it: `ssh_connection` is sshd's `SSH_CONNECTION` ("client-ip
/// client-port server-ip server-port"). `None` (or empty) is a local run,
/// with no session to lock out.
pub fn check_session(firewall: &HostFirewall, ssh_connection: Option<&str>) -> Result<(), String> {
    let Some(conn) = ssh_connection.filter(|c| !c.trim().is_empty()) else {
        return Ok(());
    };
    let fields: Vec<&str> = conn.split_whitespace().collect();
    let parse_ip = |s: &str| {
        // A link-local IPv6 address may carry its zone ("fe80::1%eth0").
        let s = s.split('%').next().unwrap_or(s);
        s.parse::<IpAddr>().ok().map(|ip| ip.to_canonical())
    };
    let [client, _, server, server_port] = fields.as_slice() else {
        return Err(format!(
            "refusing the firewall: cannot tell the pushing session's address from \
             SSH_CONNECTION={conn:?}; keeping the previous rules"
        ));
    };
    let (Some(client), Some(server), Ok(server_port)) = (
        parse_ip(client),
        parse_ip(server),
        server_port.parse::<u16>(),
    ) else {
        return Err(format!(
            "refusing the firewall: cannot tell the pushing session's address from \
             SSH_CONNECTION={conn:?}; keeping the previous rules"
        ));
    };
    if server_port != firewall.ssh_port {
        return Err(format!(
            "refusing the firewall: it opens SSH on port {}, but this config was pushed \
             over SSH on port {server_port}, which it would shut; keeping the previous rules",
            firewall.ssh_port
        ));
    }
    // Loopback, including a session to one of the host's own addresses,
    // is always let in.
    let local = client.is_loopback() || client == server;
    if !local && !firewall.admits_ssh_from(client) {
        return Err(format!(
            "refusing the firewall: it would not let in SSH from {client}, the address this \
             config was pushed from (SSH is open to the Controller IPs {} and the admin \
             ranges {}); keeping the previous rules",
            list(&firewall.controller_ips),
            list(&firewall.admin_cidrs),
        ));
    }
    Ok(())
}

/// Refuses `firewall` if it would remove the required management access
/// known locally to the Agent (from its pull client config): the local
/// configuration names the Controller management addresses and SSH port,
/// so a pulled generation cannot silently change the SSH port or drop those
/// addresses from the allow list. This is the HTTPS-pull counterpart of
/// [`check_session`] (which stays in force for SSH `apply-config`).
pub fn check_pull_safety(
    firewall: &HostFirewall,
    required_management_ips: &[IpAddr],
    expected_ssh_port: u16,
) -> Result<(), String> {
    if required_management_ips.is_empty() {
        return Err(
            "refusing the pulled firewall: no required management addresses are configured              locally, so management access cannot be proven; keeping the previous rules and config"
                .into(),
        );
    }
    if firewall.ssh_port != expected_ssh_port {
        return Err(format!(
            "refusing the pulled firewall: it opens SSH on port {} but the Probe's required              management SSH port is {expected_ssh_port}; keeping the previous rules and config",
            firewall.ssh_port
        ));
    }
    let missing: Vec<String> = required_management_ips
        .iter()
        .filter(|ip| !firewall.admits_ssh_from(**ip))
        .map(|ip| ip.to_string())
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "refusing the pulled firewall: it would remove required management access from {}              (SSH is open only to the Controller IPs {} and the admin ranges {}); keeping the              previous rules and config",
            missing.join(", "),
            list(&firewall.controller_ips),
            list(&firewall.admin_cidrs),
        ));
    }
    Ok(())
}

fn list<T: std::fmt::Display>(items: &[T]) -> String {
    if items.is_empty() {
        return "(none)".into();
    }
    items
        .iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Makes the host's firewall what `config` says: replaces the Agent's table
/// with the config's rules, or removes it if the firewall is off.
pub fn apply(config: &AgentConfig) -> Result<(), String> {
    match &config.firewall {
        Some(firewall) => nft_script(&ruleset(config, firewall))
            .map_err(|e| format!("applying the firewall: {e}")),
        None => remove(),
    }
}

/// Deletes the Agent's table, if there is one. A host without nft, or
/// where it cannot be listed, cannot have the table.
fn remove() -> Result<(), String> {
    let listed = Command::new("nft")
        .args(["list", "table", "inet", TABLE])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match listed {
        Ok(status) if status.success() => nft_script(&format!("delete table inet {TABLE}\n"))
            .map_err(|e| format!("removing the firewall: {e}")),
        _ => Ok(()),
    }
}

/// The nftables batch that replaces the Agent's table with `firewall`'s
/// rules for `config`'s peers and port.
fn ruleset(config: &AgentConfig, firewall: &HostFirewall) -> String {
    let probes4: Vec<String> = config
        .peers
        .iter()
        .filter_map(|p| p.ipv4)
        .map(|a| a.to_string())
        .collect();
    let probes6: Vec<String> = config
        .peers
        .iter()
        .filter_map(|p| p.ipv6)
        .map(|a| a.to_string())
        .collect();
    let mut ssh4 = Vec::new();
    let mut ssh6 = Vec::new();
    for ip in &firewall.controller_ips {
        match ip.to_canonical() {
            IpAddr::V4(a) => ssh4.push(a.to_string()),
            IpAddr::V6(a) => ssh6.push(a.to_string()),
        }
    }
    for range in &firewall.admin_cidrs {
        match range.network() {
            IpAddr::V4(_) => ssh4.push(range.to_string()),
            IpAddr::V6(_) => ssh6.push(range.to_string()),
        }
    }
    let set = |name: &str, kind: &str, elements: &[String]| {
        // Interval sets with auto-merge take ranges, and overlapping or
        // repeated entries.
        let mut s = format!("set {name} {{ type {kind}; flags interval; auto-merge;");
        if !elements.is_empty() {
            s += &format!(" elements = {{ {} }};", elements.join(", "));
        }
        s + " }\n"
    };
    let (port, udp, ssh) = (config.tcp_port, config.udp_port, firewall.ssh_port);
    format!(
        "add table inet {TABLE}\n\
         delete table inet {TABLE}\n\
         table inet {TABLE} {{\n\
         {}{}{}{}\
         chain input {{\n\
           type filter hook input priority filter; policy drop;\n\
           ct state established,related accept\n\
           iif lo accept\n\
           meta l4proto icmp accept\n\
           meta l4proto ipv6-icmp accept\n\
           tcp dport {port} ip saddr @probes4 counter accept\n\
           tcp dport {port} ip6 saddr @probes6 counter accept\n\
           udp dport {udp} ip saddr @probes4 counter accept\n\
           udp dport {udp} ip6 saddr @probes6 counter accept\n\
           tcp dport {ssh} ip saddr @ssh4 accept\n\
           tcp dport {ssh} ip6 saddr @ssh6 accept\n\
           tcp dport {port} counter comment \"Agent port from a sender that is not a peer: dropped\"\n\
           udp dport {udp} counter comment \"STAMP port from a sender that is not a peer: dropped\"\n\
           counter comment \"no rule matched: dropped by policy\"\n\
         }}\n\
         }}\n",
        set("probes4", "ipv4_addr", &probes4),
        set("probes6", "ipv6_addr", &probes6),
        set("ssh4", "ipv4_addr", &ssh4),
        set("ssh6", "ipv6_addr", &ssh6),
    )
}

/// Runs `nft -f -` with `script`: one transaction, all or nothing.
fn nft_script(script: &str) -> io::Result<()> {
    let mut child = Command::new("nft")
        .args(["-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| io::Error::new(e.kind(), format!("running nft: {e}")))?;
    child
        .stdin
        .take()
        .expect("piped")
        .write_all(script.as_bytes())?;
    let out = child.wait_with_output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "nft: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pingmesh_export::Cidr;

    fn fw(controller_ips: &[&str], admin: &[&str], ssh_port: u16) -> HostFirewall {
        HostFirewall {
            controller_ips: controller_ips.iter().map(|s| s.parse().unwrap()).collect(),
            admin_cidrs: admin.iter().map(|s| s.parse::<Cidr>().unwrap()).collect(),
            ssh_port,
        }
    }

    #[test]
    fn pull_safety_refuses_a_firewall_that_drops_management_access_before_mutation() {
        let required = vec!["192.0.2.10".parse::<IpAddr>().unwrap()];
        let good = fw(&["192.0.2.10"], &[], 22);
        assert_eq!(check_pull_safety(&good, &required, 22), Ok(()));
        // An admin range that covers the required address is also acceptable.
        let via_admin = fw(&[], &["192.0.2.0/24"], 22);
        assert_eq!(check_pull_safety(&via_admin, &required, 22), Ok(()));
        // A changed SSH port would shut out management just as surely.
        let wrong_port = fw(&["192.0.2.10"], &[], 2222);
        let err = check_pull_safety(&wrong_port, &required, 22).unwrap_err();
        assert!(err.contains("2222") && err.contains("22"), "{err}");
        // Dropping the Controller address is refused.
        let mistyped = fw(&["192.0.2.99"], &[], 22);
        let err = check_pull_safety(&mistyped, &required, 22).unwrap_err();
        assert!(err.contains("192.0.2.10"), "{err}");
        assert!(err.contains("required management access"), "{err}");
        // No local proof is not enough to apply a firewall from a pull.
        let err = check_pull_safety(&good, &[], 22).unwrap_err();
        assert!(err.contains("cannot be proven"), "{err}");
    }

    #[test]
    fn ssh_session_safety_still_refuses_a_changed_session_port_or_client() {
        let f = fw(&["192.0.2.10"], &["10.0.0.0/8"], 22);
        assert!(check_session(&f, Some("192.0.2.10 40000 192.0.2.20 22")).is_ok());
        assert!(check_session(&f, Some("192.0.2.99 40000 192.0.2.20 22")).is_err());
        assert!(check_session(&f, Some("192.0.2.10 40000 192.0.2.20 2222")).is_err());
    }
}
