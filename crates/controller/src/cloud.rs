//! The Cloud interface: how the Controller sees and changes the fleet of
//! Probe VMs. In production it is the Vultr API ([`crate::VultrCloud`]); in
//! tests, an in-memory stub that records every call.
//!
//! Reads (regions, plans, instances) are open to every Controller: the
//! non-Primary uses them to learn which Probes exist and where. Every
//! operation that changes something takes a [`PrimaryRole`], so only the
//! Primary can reach it (ADR-0003).

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use async_trait::async_trait;
use serde::Serialize;

use crate::primary::PrimaryRole;

/// A location the Cloud lists publicly (a Metro candidate).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Region {
    /// The Cloud's id for it, e.g. `ams`. Used as the Metro id.
    pub id: String,
    pub city: String,
    pub country: String,
    pub continent: String,
}

/// A VM size the Cloud offers in one Metro, priced for that Metro.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Plan {
    pub id: String,
    /// Monthly cost in that Metro, in US cents.
    pub monthly_cost_cents: u64,
    /// Memory in MB.
    pub ram_mb: u64,
    /// Shared vCPUs (not dedicated cores).
    pub shared_cpu: bool,
    /// Comes with a public IPv4 address (an IPv6-only plan does not).
    pub public_ipv4: bool,
}

/// One VM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Instance {
    pub id: String,
    /// Where it runs: the Metro id.
    pub region: String,
    pub plan: String,
    pub label: String,
    pub tags: Vec<String>,
    /// Main public IPv4 address, once the Cloud has assigned one.
    pub ipv4: Option<Ipv4Addr>,
    /// Main public IPv6 address, once assigned (and if IPv6 is enabled).
    pub ipv6: Option<Ipv6Addr>,
    /// The Firewall Group attached to it, if any.
    pub firewall_group_id: Option<String>,
}

/// What to create.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NewInstance {
    pub region: String,
    pub plan: String,
    /// The OS image.
    pub os_id: u32,
    pub label: String,
    pub hostname: String,
    pub tags: Vec<String>,
    /// Cloud-init user data, as plain text (the adapter encodes it).
    pub user_data: String,
    pub enable_ipv6: bool,
}

/// A Firewall Group: a named set of inbound rules that can be attached to
/// instances. Found by its `description`, which is its name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FirewallGroup {
    pub id: String,
    pub description: String,
}

/// The address family a Firewall rule applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub enum IpFamily {
    V4,
    V6,
}

impl IpFamily {
    pub fn of(addr: IpAddr) -> Self {
        match addr {
            IpAddr::V4(_) => IpFamily::V4,
            IpAddr::V6(_) => IpFamily::V6,
        }
    }
}

/// One inbound accept rule of a Firewall Group (the group drops all other
/// inbound traffic). It is the same value whether wanted or found: two
/// rules are the same rule if everything but `notes` is equal.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct FirewallRule {
    pub family: IpFamily,
    /// `tcp`, `icmp`, ...
    pub protocol: String,
    /// A port, or `""` for protocols without ports (ICMP).
    pub port: String,
    /// The allowed source network, e.g. `203.0.113.10` with `subnet_size`
    /// 32, or `0.0.0.0` with 0 for anywhere.
    pub subnet: IpAddr,
    pub subnet_size: u8,
    /// A source the Cloud names instead of a subnet (e.g. Vultr's
    /// `cloudflare`). Empty for every rule we want.
    pub source: String,
}

/// A rule as it exists in a group, with the Cloud's id for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ExistingRule {
    pub id: String,
    pub rule: FirewallRule,
}

/// A Cloud call failed or was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudError(pub String);

impl CloudError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

impl fmt::Display for CloudError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CloudError {}

/// The Controller's view of the cloud provider.
#[async_trait]
pub trait Cloud: Send + Sync {
    /// Every public region.
    async fn regions(&self) -> Result<Vec<Region>, CloudError>;

    /// The plans that can be deployed in `region` now, priced for it. An
    /// error if the Cloud cannot tell (e.g. a site it cannot serve yet).
    async fn plans_in(&self, region: &str) -> Result<Vec<Plan>, CloudError>;

    /// Every instance carrying `tag`.
    async fn instances(&self, tag: &str) -> Result<Vec<Instance>, CloudError>;

    /// Creates an instance. Its addresses may not be assigned yet.
    async fn create_instance(
        &self,
        role: &PrimaryRole,
        new: &NewInstance,
    ) -> Result<Instance, CloudError>;

    /// Destroys an instance.
    async fn delete_instance(&self, role: &PrimaryRole, id: &str) -> Result<(), CloudError>;

    /// Replaces the VM `id` by a new one made as `new` says, in the same
    /// Metro (a Rebuild): one call, so the adapter decides how to make it
    /// safe. The new VM has its own id and addresses (which may not be
    /// assigned yet). If it fails, the old VM is still there.
    async fn replace_instance(
        &self,
        role: &PrimaryRole,
        id: &str,
        new: &NewInstance,
    ) -> Result<Instance, CloudError>;

    /// Every Firewall Group.
    async fn firewall_groups(&self) -> Result<Vec<FirewallGroup>, CloudError>;

    /// The rules of one Firewall Group.
    async fn firewall_rules(&self, group_id: &str) -> Result<Vec<ExistingRule>, CloudError>;

    /// Creates an empty Firewall Group named `description`.
    async fn create_firewall_group(
        &self,
        role: &PrimaryRole,
        description: &str,
    ) -> Result<FirewallGroup, CloudError>;

    /// Adds a rule to a group. `notes` is a label for people looking at
    /// the group in the Cloud's console; it plays no part in what the rule
    /// is.
    async fn add_firewall_rule(
        &self,
        role: &PrimaryRole,
        group_id: &str,
        rule: &FirewallRule,
        notes: &str,
    ) -> Result<ExistingRule, CloudError>;

    /// Removes a rule from a group.
    async fn delete_firewall_rule(
        &self,
        role: &PrimaryRole,
        group_id: &str,
        rule_id: &str,
    ) -> Result<(), CloudError>;

    /// Attaches a Firewall Group to an instance (replacing any other group
    /// on it).
    async fn attach_firewall_group(
        &self,
        role: &PrimaryRole,
        instance_id: &str,
        group_id: &str,
    ) -> Result<(), CloudError>;

    /// Detaches whatever Firewall Group is attached to an instance, if any.
    async fn detach_firewall_group(
        &self,
        role: &PrimaryRole,
        instance_id: &str,
    ) -> Result<(), CloudError>;
}
