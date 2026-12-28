//! Firewall Group reconciliation (spec: "Fleet and firewall reconciliation").
//! Only with `fleet.firewall = "vultr"`; the default is the host firewall
//! ([`crate::host_firewall`], ADR-0006).
//!
//! The Primary keeps one Firewall Group (`fleet.firewall_group`, found by
//! its name) in line with the fleet and attaches it to every Probe. The
//! group drops all other inbound traffic, so it must hold exactly:
//!
//! - the Agent's TCP port (`fleet.agent_tcp_port`) and its STAMP UDP port
//!   (`fleet.agent_udp_port`) from every Probe's addresses only (`/32` for
//!   IPv4, `/128` for IPv6);
//! - SSH (TCP 22) from `fleet.controller_ips` and `fleet.admin_cidrs` only;
//! - ICMP from anywhere (`0.0.0.0/0` and `::/0`).
//!
//! Each round, as part of [`crate::Controller::reconcile_fleet`], after the
//! Probes are known and before the Agents are installed and pushed to:
//!
//! 1. find the group by name, creating it if it is missing;
//! 2. read its rules, add the wanted ones that are missing, then remove
//!    every rule that is not wanted (hand-added rules, rules of Probes that
//!    are gone, duplicates). Adding comes first, so a Probe is never
//!    briefly without a rule it needs;
//! 3. attach the group to every Probe that does not have it.
//!
//! If a wanted rule cannot be added, the round stops before deleting any
//! rule or attaching the group to any Probe: a group missing a rule it
//! needs (Controller SSH, a Probe's Agent port) must not be attached, or it
//! would lock the fleet out. A wanted set over Vultr's 50-rule limit is
//! refused before any change is made. Switching `fleet.firewall` away from
//! `"vultr"` detaches only Pingmesh's own configured group (found by name)
//! from managed Probes that still carry it; Extra instances and an
//! operator's other Firewall Groups are left alone. It keeps checking each
//! round, so a rebuilt or newly managed Probe carrying a stale Pingmesh
//! group is detached too.
//!
//! The wanted rules come from the Probes' actual addresses each round, so
//! a Probe added, removed or rebuilt (new VM, new addresses) is followed
//! without any bookkeeping. A round that finds everything in line makes no
//! changing call, only the reads. Only the Primary changes anything; a
//! round without a [`PrimaryRole`] does not get here.
//!
//! Without `fleet.controller_ips` nothing is done: a group that lacks the
//! Controllers' own addresses would lock the Primary out of its Probes.
//!
//! Things to know:
//! - Vultr limits a Firewall Group to 50 rules (`max_rule_count`). The
//!   fixed rules are two for ICMP and one per Controller address plus one
//!   per admin range; every dual-stack Probe adds four (TCP and STAMP UDP,
//!   for IPv4 and IPv6). With two Controllers' four addresses and one
//!   admin range that is full at 10 Probes, so a fleet over the whole
//!   public region list needs the limit raised through Vultr support (or
//!   the default host firewall). Until it is, the Cloud refuses the extra
//!   rules, which is reported as a `firewall_failed` note each round.
//! - A new Probe's addresses may not be assigned yet when it is created;
//!   its rules follow in the round after the Cloud reports them.

use std::collections::HashMap;
use std::net::IpAddr;

use crate::Controller;
use crate::cloud::{Cloud, FirewallGroup, FirewallRule, Instance, IpFamily};
use crate::config::{FirewallMode, FleetConfig};
use crate::fleet::{FleetNote, FleetProbe, NoteKind};
use crate::primary::PrimaryRole;

const SSH_PORT: &str = "22";
/// Vultr's fixed limit on rules in one Firewall Group.
const VULTR_MAX_RULES: usize = 50;

/// The one Firewall Group named `name`. Refuses to guess if the Cloud has
/// several with that description: detaching or editing one of them could
/// touch a group the operator owns.
fn named_group<'a>(
    groups: &'a [FirewallGroup],
    name: &str,
) -> Result<Option<&'a FirewallGroup>, String> {
    let mut matches = groups.iter().filter(|g| g.description == name);
    let Some(first) = matches.next() else {
        return Ok(None);
    };
    let extra = 1 + matches.count();
    if extra > 1 {
        return Err(format!(
            "{extra} Firewall Groups are named {name:?}; rename or delete the extras so the configured group is unambiguous"
        ));
    }
    Ok(Some(first))
}

fn host_rule(addr: IpAddr, protocol: &str, port: String) -> FirewallRule {
    FirewallRule {
        family: IpFamily::of(addr),
        protocol: protocol.into(),
        port,
        subnet: addr,
        subnet_size: match addr {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        },
        source: String::new(),
    }
}

fn anywhere(family: IpFamily) -> FirewallRule {
    FirewallRule {
        family,
        protocol: "icmp".into(),
        port: String::new(),
        subnet: match family {
            IpFamily::V4 => IpAddr::from([0u8; 4]),
            IpFamily::V6 => IpAddr::from([0u8; 16]),
        },
        subnet_size: 0,
        source: String::new(),
    }
}

/// The rules the group must hold, each with the note that labels it in the
/// Cloud's console. In a stable order, without duplicates.
pub(crate) fn wanted_rules(
    fleet: &FleetConfig,
    probes: &[FleetProbe],
) -> Vec<(FirewallRule, String)> {
    let tcp_port = fleet.agent_tcp_port.to_string();
    let udp_port = fleet.agent_udp_port.to_string();
    let mut out: Vec<(FirewallRule, String)> = Vec::new();
    let mut want = |rule: FirewallRule, note: String| {
        if !out.iter().any(|(r, _)| *r == rule) {
            out.push((rule, note));
        }
    };
    want(
        anywhere(IpFamily::V4),
        "pingmesh: ICMP from anywhere".into(),
    );
    want(
        anywhere(IpFamily::V6),
        "pingmesh: ICMP from anywhere".into(),
    );
    for ip in &fleet.controller_ips {
        want(
            host_rule(*ip, "tcp", SSH_PORT.into()),
            "pingmesh: SSH from a Controller".into(),
        );
    }
    for range in &fleet.admin_cidrs {
        want(
            FirewallRule {
                family: IpFamily::of(range.network()),
                protocol: "tcp".into(),
                port: SSH_PORT.into(),
                subnet: range.network(),
                subnet_size: range.prefix_len(),
                source: String::new(),
            },
            "pingmesh: SSH from an admin range".into(),
        );
    }
    for p in probes {
        let addrs = p
            .ipv4
            .map(IpAddr::V4)
            .into_iter()
            .chain(p.ipv6.map(IpAddr::V6));
        for ip in addrs {
            want(
                host_rule(ip, "tcp", tcp_port.clone()),
                format!("pingmesh: Agent port from the {} Probe", p.metro),
            );
            want(
                host_rule(ip, "udp", udp_port.clone()),
                format!("pingmesh: STAMP UDP port from the {} Probe", p.metro),
            );
        }
    }
    out
}

impl Controller {
    /// One Firewall Group round (see [`crate::firewall`]) for the
    /// Primary. `instances` is the fleet as just listed from the Cloud.
    pub(crate) async fn reconcile_firewall(
        &self,
        role: &PrimaryRole,
        cloud: &dyn Cloud,
        probes: &[FleetProbe],
        instances: &[Instance],
        notes: &mut Vec<FleetNote>,
    ) {
        let fleet = &self.inner.config.fleet;
        let mut fail = |what: String| {
            let message = format!("firewall group {}: {what}", fleet.firewall_group);
            eprintln!("pingmesh controller: fleet: {message}");
            notes.push(FleetNote {
                metro: String::new(),
                kind: NoteKind::FirewallFailed,
                message,
            });
        };
        if fleet.firewall != FirewallMode::Vultr {
            // A Pingmesh group left attached from an earlier "vultr" mode
            // would go on dropping traffic after switching to "host" or
            // "none", and a new Probe added later would be missing from its
            // old rules. Detach only our own configured group, and only from
            // managed Probes: an operator's own group or an Extra instance is
            // none of our business. Checking every round also catches a
            // rebuilt or newly managed Probe carrying a stale group.
            let managed: Vec<(String, &Instance)> = probes
                .iter()
                .filter_map(|p| {
                    instances
                        .iter()
                        .find(|i| i.id == p.instance_id)
                        .map(|i| (p.metro.clone(), i))
                })
                .collect();
            if !managed.iter().any(|(_, i)| i.firewall_group_id.is_some()) {
                return;
            }
            let groups = match cloud.firewall_groups().await {
                Ok(g) => g,
                Err(e) => return fail(format!("listing the groups: {e}")),
            };
            let group = match named_group(&groups, &fleet.firewall_group) {
                Ok(Some(group)) => group,
                Ok(None) => return,
                Err(why) => return fail(why),
            };
            for (_, i) in managed {
                if i.firewall_group_id.as_deref() != Some(group.id.as_str()) {
                    continue;
                }
                if let Err(e) = cloud.detach_firewall_group(role, &i.id).await {
                    fail(format!("detaching it from {} ({}): {e}", i.label, i.id));
                }
            }
            return;
        }
        if fleet.controller_ips.is_empty() {
            return;
        }
        let wanted = wanted_rules(fleet, probes);
        if wanted.len() > VULTR_MAX_RULES {
            return fail(format!(
                "{} wanted rules exceed Vultr's limit of {VULTR_MAX_RULES}; \
                 use fleet.firewall = \"host\" or raise the limit",
                wanted.len()
            ));
        }

        let groups = match cloud.firewall_groups().await {
            Ok(g) => g,
            Err(e) => return fail(format!("listing the groups: {e}")),
        };
        let (group, existing) = match named_group(&groups, &fleet.firewall_group) {
            Ok(Some(g)) => match cloud.firewall_rules(&g.id).await {
                Ok(rules) => (g.clone(), rules),
                Err(e) => return fail(format!("reading its rules: {e}")),
            },
            Ok(None) => match cloud
                .create_firewall_group(role, &fleet.firewall_group)
                .await
            {
                Ok(g) => (g, Vec::new()),
                Err(e) => return fail(format!("creating it: {e}")),
            },
            Err(why) => return fail(why),
        };

        // What is missing, and what is there but not wanted (a second copy
        // of a wanted rule is not wanted either).
        let mut missing = wanted;
        let mut unwanted = Vec::new();
        for e in existing {
            match missing.iter().position(|(r, _)| *r == e.rule) {
                Some(i) => {
                    missing.remove(i);
                }
                None => unwanted.push(e),
            }
        }
        let mut add_failed = false;
        for (rule, note) in &missing {
            if let Err(e) = cloud.add_firewall_rule(role, &group.id, rule, note).await {
                fail(format!("adding a rule: {e}"));
                add_failed = true;
            }
        }
        if add_failed {
            // Never attach a group whose wanted rules are incomplete, and do
            // not delete anything while the round is failing: retry the whole
            // reconciliation next round.
            return;
        }
        for e in &unwanted {
            if let Err(err) = cloud.delete_firewall_rule(role, &group.id, &e.id).await {
                fail(format!("removing rule {}: {err}", e.id));
            }
        }

        let attached: HashMap<&str, Option<&str>> = instances
            .iter()
            .map(|i| (i.id.as_str(), i.firewall_group_id.as_deref()))
            .collect();
        for p in probes {
            if attached.get(p.instance_id.as_str()) == Some(&Some(group.id.as_str())) {
                continue;
            }
            if let Err(e) = cloud
                .attach_firewall_group(role, &p.instance_id, &group.id)
                .await
            {
                fail(format!("attaching it to the {} Probe: {e}", p.metro));
            }
        }
    }
}
