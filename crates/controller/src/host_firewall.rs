//! The host firewall (ADR-0006; spec, "Firewall"): with `fleet.firewall =
//! "host"` (the default), every config the Primary pushes carries a
//! [`HostFirewall`], and each Agent applies it to its own host as one
//! nftables table. The Agent's TCP port and its STAMP UDP port are opened
//! to the config's peers, so the rules follow the fleet with the peer lists: a Probe added, removed
//! or rebuilt changes its peers' configs, which are pushed again.
//!
//! SSH is opened to `fleet.controller_ips` and `fleet.admin_cidrs`, on the
//! port the Controllers reach Agents on (`ssh.port`, default 22). Without
//! `controller_ips` no firewall is pushed (an Agent that has one removes
//! it), since rules without the Controllers' own addresses would shut them
//! out; the Primary says so on the Probe list each round. The Agent also
//! refuses rules that would shut out the session pushing them.
//!
//! Only the Primary pushes, so only the Primary ever sends firewall config.

use pingmesh_export::HostFirewall;

use crate::config::{ControllerConfig, FirewallMode};
use crate::fleet::{FleetNote, NoteKind, note};

/// The firewall to push to every Agent, if any. Adds a note to `notes`
/// when the host firewall is chosen but cannot be pushed.
pub(crate) fn wanted(
    config: &ControllerConfig,
    notes: &mut Vec<FleetNote>,
) -> Option<HostFirewall> {
    let fleet = &config.fleet;
    if fleet.firewall != FirewallMode::Host {
        return None;
    }
    if fleet.controller_ips.is_empty() {
        note(
            notes,
            "",
            NoteKind::FirewallNotPushed,
            "host firewall not pushed: fleet.controller_ips is empty, and rules without the \
             Controllers' addresses would shut them out; Probes are left without one"
                .into(),
        );
        return None;
    }
    Some(HostFirewall {
        controller_ips: fleet.controller_ips.clone(),
        admin_cidrs: fleet.admin_cidrs.clone(),
        ssh_port: config.ssh.port.unwrap_or(22),
    })
}
