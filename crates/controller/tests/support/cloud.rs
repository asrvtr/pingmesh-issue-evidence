//! A stub Cloud for Seam 2: an in-memory fleet that records every call.
//!
//! Set it up with the public region list ([`StubCloud::region`]), the plans
//! each Metro offers ([`StubCloud::offer`]), VMs that already exist
//! ([`StubCloud::existing`]) and refusals ([`StubCloud::refuse`]). Then
//! check what the Controller asked for: [`StubCloud::calls`],
//! [`StubCloud::creates`], [`StubCloud::mutating_calls`], and the fleet it
//! left behind ([`StubCloud::fleet`]).
//!
//! Clones share everything, so a test keeps one and hands another to the
//! Controller (`Arc::new(cloud.clone())`). It also holds Firewall Groups
//! (rules as text, see [`rule`]). Later tickets (Rebuild, upgrades) extend it
//! here.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pingmesh_controller::cloud::{
    Cloud, CloudError, ExistingRule, FirewallGroup, FirewallRule, Instance, IpFamily, NewInstance,
    Plan, Region,
};
use pingmesh_controller::primary::PrimaryRole;

/// One call the Controller made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloudCall {
    Regions,
    PlansIn(String),
    Instances(String),
    Create(NewInstance),
    Delete(String),
    /// Replace the instance with this id by a new one (a Rebuild).
    Replace(String, NewInstance),
    /// Listing the Firewall Groups.
    FirewallGroups,
    /// Listing one group's rules.
    FirewallRules(String),
    CreateFirewallGroup(String),
    AddFirewallRule {
        group_id: String,
        rule: FirewallRule,
        notes: String,
    },
    DeleteFirewallRule {
        group_id: String,
        rule_id: String,
    },
    AttachFirewallGroup {
        instance_id: String,
        group_id: String,
    },
    DetachFirewallGroup {
        instance_id: String,
    },
}

impl CloudCall {
    /// Whether the call changes something (as opposed to a read).
    pub fn is_mutating(&self) -> bool {
        matches!(
            self,
            CloudCall::Create(_)
                | CloudCall::Delete(_)
                | CloudCall::Replace(..)
                | CloudCall::CreateFirewallGroup(_)
                | CloudCall::AddFirewallRule { .. }
                | CloudCall::DeleteFirewallRule { .. }
                | CloudCall::AttachFirewallGroup { .. }
                | CloudCall::DetachFirewallGroup { .. }
        )
    }
}

#[derive(Clone, Default)]
pub struct StubCloud {
    inner: Arc<Mutex<Inner>>,
}

#[derive(Default)]
struct Inner {
    regions: Vec<Region>,
    offers: HashMap<String, Vec<Plan>>,
    instances: Vec<Instance>,
    refusals: HashMap<String, String>,
    no_ipv6: HashSet<String>,
    reads_fail: Option<String>,
    calls: Vec<CloudCall>,
    created: u32,
    /// Firewall Groups and their rules, in creation order.
    firewalls: Vec<(FirewallGroup, Vec<ExistingRule>)>,
    firewall_ids: u32,
    firewall_refusal: Option<String>,
    /// Refusal of rule adds only, while attaches still work: proves a
    /// failed add never leads to attaching an incomplete group.
    firewall_add_refusal: Option<String>,
    /// Refusal of the Firewall Group listing read.
    firewall_read_refusal: Option<String>,
}

/// A rule from its short text form: `<v4|v6> <tcp|icmp> [port] <ip>/<len>`,
/// e.g. `v4 tcp 7070 198.51.100.1/32` or `v6 icmp ::/0`. The same text
/// [`describe_rule`] gives back, so tests state wanted rules as literals.
pub fn rule(text: &str) -> FirewallRule {
    let parts: Vec<&str> = text.split_whitespace().collect();
    let (family, protocol, port, net) = match parts.as_slice() {
        [f, p, net] => (*f, *p, "", *net),
        [f, p, port, net] => (*f, *p, *port, *net),
        _ => panic!("not a rule: {text:?}"),
    };
    let (ip, len) = net.split_once('/').expect("ip/len");
    FirewallRule {
        family: match family {
            "v4" => IpFamily::V4,
            "v6" => IpFamily::V6,
            other => panic!("family {other}"),
        },
        protocol: protocol.into(),
        port: port.into(),
        subnet: ip.parse().expect("ip"),
        subnet_size: len.parse().expect("len"),
        source: String::new(),
    }
}

/// A rule in the short text form [`rule`] reads.
pub fn describe_rule(r: &FirewallRule) -> String {
    let family = match r.family {
        IpFamily::V4 => "v4",
        IpFamily::V6 => "v6",
    };
    let port = if r.port.is_empty() {
        String::new()
    } else {
        format!(" {}", r.port)
    };
    format!(
        "{family} {}{port} {}/{}",
        r.protocol, r.subnet, r.subnet_size
    )
}

/// A shared-CPU plan with a public IPv4 address: qualifies.
pub fn plan(id: &str, monthly_cost_cents: u64, ram_mb: u64) -> Plan {
    Plan {
        id: id.into(),
        monthly_cost_cents,
        ram_mb,
        shared_cpu: true,
        public_ipv4: true,
    }
}

/// A plan with no public IPv4 address.
pub fn ipv6_only(id: &str, monthly_cost_cents: u64, ram_mb: u64) -> Plan {
    Plan {
        public_ipv4: false,
        ..plan(id, monthly_cost_cents, ram_mb)
    }
}

/// A dedicated-CPU plan.
pub fn dedicated(id: &str, monthly_cost_cents: u64, ram_mb: u64) -> Plan {
    Plan {
        shared_cpu: false,
        ..plan(id, monthly_cost_cents, ram_mb)
    }
}

impl StubCloud {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a public region.
    pub fn region(self, id: &str, city: &str, continent: &str) -> Self {
        self.inner.lock().unwrap().regions.push(Region {
            id: id.into(),
            city: city.into(),
            country: "XX".into(),
            continent: continent.into(),
        });
        self
    }

    /// `metro` offers these plans (public region or not).
    pub fn offer(self, metro: &str, plans: Vec<Plan>) -> Self {
        self.inner
            .lock()
            .unwrap()
            .offers
            .insert(metro.into(), plans);
        self
    }

    /// Creating anything in `metro` fails with `why`.
    pub fn refuse(self, metro: &str, why: &str) -> Self {
        self.inner
            .lock()
            .unwrap()
            .refusals
            .insert(metro.into(), why.into());
        self
    }

    /// VMs created in `metro` get no IPv6 address.
    pub fn without_ipv6(self, metro: &str) -> Self {
        self.inner.lock().unwrap().no_ipv6.insert(metro.into());
        self
    }

    /// A fleet VM that already exists in `metro`, tagged `pingmesh`.
    pub fn existing(self, metro: &str, plan: &str) -> Self {
        {
            let mut inner = self.inner.lock().unwrap();
            let i = inner.new_instance(metro, plan, "pingmesh");
            inner.instances.push(i);
        }
        self
    }

    /// Like [`Self::existing`], at these addresses (e.g. a Lab host).
    pub fn existing_at(
        self,
        metro: &str,
        plan: &str,
        ipv4: Ipv4Addr,
        ipv6: Option<Ipv6Addr>,
    ) -> Self {
        {
            let mut inner = self.inner.lock().unwrap();
            let mut i = inner.new_instance(metro, plan, "pingmesh");
            i.ipv4 = Some(ipv4);
            i.ipv6 = ipv6;
            inner.instances.push(i);
        }
        self
    }

    /// A Firewall Group named `description` that already exists, with no
    /// rules and nothing attached.
    pub fn with_firewall_group(self, description: &str) -> Self {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.new_group(description);
        }
        self
    }

    /// A rule that already exists in the group `description` (added "by
    /// hand", so no call is recorded).
    pub fn with_firewall_rule(self, description: &str, text: &str) -> Self {
        self.add_rule_by_hand(description, text);
        self
    }

    /// Like [`Self::with_firewall_rule`], once the stub is already in use.
    pub fn add_rule_by_hand(&self, description: &str, text: &str) {
        let mut inner = self.inner.lock().unwrap();
        let idx = inner
            .firewalls
            .iter()
            .position(|(g, _)| g.description == description)
            .unwrap_or_else(|| panic!("no Firewall Group {description}"));
        inner.firewall_ids += 1;
        let id = format!("rule-{}", inner.firewall_ids);
        inner.firewalls[idx].1.push(ExistingRule {
            id,
            rule: rule(text),
        });
    }

    /// Removes the rules of `description` matching `text`, behind the
    /// Controller's back.
    pub fn remove_rule_by_hand(&self, description: &str, text: &str) {
        let mut inner = self.inner.lock().unwrap();
        for (g, rules) in &mut inner.firewalls {
            if g.description == description {
                rules.retain(|r| describe_rule(&r.rule) != text);
            }
        }
    }

    /// Every Firewall Group change fails with `why` (reads still work).
    pub fn refuse_firewall_changes(&self, why: Option<&str>) {
        self.inner.lock().unwrap().firewall_refusal = why.map(str::to_string);
    }

    /// Refuse only `add_firewall_rule` (attaches and deletes still succeed).
    pub fn refuse_firewall_adds(&self, why: Option<&str>) {
        self.inner.lock().unwrap().firewall_add_refusal = why.map(str::to_string);
    }

    /// Refuse only `firewall_groups` (rules, changes and other reads still work).
    pub fn refuse_firewall_group_reads(&self, why: Option<&str>) {
        self.inner.lock().unwrap().firewall_read_refusal = why.map(str::to_string);
    }

    /// Attaches an existing Firewall Group to the VM in `metro` behind the
    /// Controller's back (no call is recorded).
    pub fn attach_firewall_group_by_hand(&self, metro: &str, description: &str) {
        let mut inner = self.inner.lock().unwrap();
        let group_id = inner
            .firewalls
            .iter()
            .find(|(g, _)| g.description == description)
            .unwrap_or_else(|| panic!("no Firewall Group {description}"))
            .0
            .id
            .clone();
        let instance = inner
            .instances
            .iter_mut()
            .find(|i| i.region == metro)
            .unwrap_or_else(|| panic!("no instance in {metro}"));
        instance.firewall_group_id = Some(group_id);
    }

    /// The rules of the group `description`, as text, sorted. Panics if
    /// there is no such group.
    pub fn firewall_rules_of(&self, description: &str) -> Vec<String> {
        let inner = self.inner.lock().unwrap();
        let (_, rules) = inner
            .firewalls
            .iter()
            .find(|(g, _)| g.description == description)
            .unwrap_or_else(|| panic!("no Firewall Group {description}"));
        let mut out: Vec<String> = rules.iter().map(|r| describe_rule(&r.rule)).collect();
        out.sort();
        out
    }

    /// The names of the Firewall Groups that exist.
    pub fn firewall_group_names(&self) -> Vec<String> {
        let inner = self.inner.lock().unwrap();
        inner
            .firewalls
            .iter()
            .map(|(g, _)| g.description.clone())
            .collect()
    }

    /// The name of the Firewall Group attached to the VM in `metro`.
    pub fn firewall_group_of(&self, metro: &str) -> Option<String> {
        let inner = self.inner.lock().unwrap();
        let id = inner
            .instances
            .iter()
            .find(|i| i.region == metro)
            .unwrap_or_else(|| panic!("no instance in {metro}"))
            .firewall_group_id
            .clone()?;
        inner
            .firewalls
            .iter()
            .find(|(g, _)| g.id == id)
            .map(|(g, _)| g.description.clone())
    }

    /// The VM in `metro` is replaced by a new one (new id and addresses, no
    /// Firewall Group), as a Rebuild does. No call is recorded.
    pub fn replace_instance(&self, metro: &str) -> Instance {
        let mut inner = self.inner.lock().unwrap();
        let old = inner
            .instances
            .iter()
            .position(|i| i.region == metro)
            .unwrap_or_else(|| panic!("no instance in {metro}"));
        let plan = inner.instances[old].plan.clone();
        let tag = inner.instances[old].tags[0].clone();
        let fresh = inner.new_instance(metro, &plan, &tag);
        inner.instances[old] = fresh.clone();
        fresh
    }

    /// While set, every read fails (the API is down).
    pub fn set_reads_fail(&self, why: Option<&str>) {
        self.inner.lock().unwrap().reads_fail = why.map(str::to_string);
    }

    /// Every call so far, in order.
    pub fn calls(&self) -> Vec<CloudCall> {
        self.inner.lock().unwrap().calls.clone()
    }

    /// The calls that change something.
    pub fn mutating_calls(&self) -> Vec<CloudCall> {
        self.calls()
            .into_iter()
            .filter(CloudCall::is_mutating)
            .collect()
    }

    /// Every create request, refused or not.
    pub fn creates(&self) -> Vec<NewInstance> {
        self.calls()
            .into_iter()
            .filter_map(|c| match c {
                CloudCall::Create(n) => Some(n),
                _ => None,
            })
            .collect()
    }

    /// Every delete request (instance ids).
    pub fn deletes(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter_map(|c| match c {
                CloudCall::Delete(id) => Some(id),
                _ => None,
            })
            .collect()
    }

    /// Every replace request (old instance id, what to create), refused or not.
    pub fn replaces(&self) -> Vec<(String, NewInstance)> {
        self.calls()
            .into_iter()
            .filter_map(|c| match c {
                CloudCall::Replace(id, n) => Some((id, n)),
                _ => None,
            })
            .collect()
    }

    /// The VMs that exist now.
    pub fn fleet(&self) -> Vec<Instance> {
        self.inner.lock().unwrap().instances.clone()
    }

    /// The VM in `metro`.
    pub fn instance_in(&self, metro: &str) -> Instance {
        self.fleet()
            .into_iter()
            .find(|i| i.region == metro)
            .unwrap_or_else(|| panic!("no instance in {metro}"))
    }
}

impl Inner {
    /// Instance n gets 198.51.100.n and 2001:db8:100::n.
    fn new_instance(&mut self, metro: &str, plan: &str, tag: &str) -> Instance {
        self.created += 1;
        let n = self.created;
        Instance {
            id: format!("stub-{n:04}"),
            region: metro.into(),
            plan: plan.into(),
            label: format!("{tag}-{metro}"),
            tags: vec![tag.into()],
            firewall_group_id: None,
            ipv4: Some(Ipv4Addr::new(198, 51, 100, n as u8)),
            ipv6: (!self.no_ipv6.contains(metro))
                .then(|| Ipv6Addr::new(0x2001, 0xdb8, 0x100, 0, 0, 0, 0, n as u16)),
        }
    }

    fn new_group(&mut self, description: &str) -> FirewallGroup {
        self.firewall_ids += 1;
        let group = FirewallGroup {
            id: format!("group-{}", self.firewall_ids),
            description: description.into(),
        };
        self.firewalls.push((group.clone(), Vec::new()));
        group
    }

    fn change_refused(&self) -> Result<(), CloudError> {
        match &self.firewall_refusal {
            Some(why) => Err(CloudError::new(why.clone())),
            None => Ok(()),
        }
    }

    fn read(&mut self, call: CloudCall) -> Result<(), CloudError> {
        self.calls.push(call);
        match &self.reads_fail {
            Some(why) => Err(CloudError::new(why.clone())),
            None => Ok(()),
        }
    }
}

#[async_trait]
impl Cloud for StubCloud {
    async fn regions(&self) -> Result<Vec<Region>, CloudError> {
        let mut inner = self.inner.lock().unwrap();
        inner.read(CloudCall::Regions)?;
        Ok(inner.regions.clone())
    }

    async fn plans_in(&self, region: &str) -> Result<Vec<Plan>, CloudError> {
        let mut inner = self.inner.lock().unwrap();
        inner.read(CloudCall::PlansIn(region.into()))?;
        inner
            .offers
            .get(region)
            .cloned()
            .ok_or_else(|| CloudError::new(format!("unknown region {region}")))
    }

    async fn instances(&self, tag: &str) -> Result<Vec<Instance>, CloudError> {
        let mut inner = self.inner.lock().unwrap();
        inner.read(CloudCall::Instances(tag.into()))?;
        Ok(inner
            .instances
            .iter()
            .filter(|i| i.tags.iter().any(|t| t == tag))
            .cloned()
            .collect())
    }

    async fn create_instance(
        &self,
        _role: &PrimaryRole,
        new: &NewInstance,
    ) -> Result<Instance, CloudError> {
        let mut inner = self.inner.lock().unwrap();
        inner.calls.push(CloudCall::Create(new.clone()));
        if let Some(why) = inner.refusals.get(&new.region) {
            return Err(CloudError::new(why.clone()));
        }
        let offered = inner
            .offers
            .get(&new.region)
            .is_some_and(|plans| plans.iter().any(|p| p.id == new.plan));
        if !offered {
            return Err(CloudError::new(format!(
                "plan {} is not available in {}",
                new.plan, new.region
            )));
        }
        let tag = new.tags.first().cloned().unwrap_or_default();
        let mut i = inner.new_instance(&new.region, &new.plan, &tag);
        i.label = new.label.clone();
        i.tags = new.tags.clone();
        inner.instances.push(i.clone());
        Ok(i)
    }

    async fn delete_instance(&self, _role: &PrimaryRole, id: &str) -> Result<(), CloudError> {
        let mut inner = self.inner.lock().unwrap();
        inner.calls.push(CloudCall::Delete(id.into()));
        let before = inner.instances.len();
        inner.instances.retain(|i| i.id != id);
        if inner.instances.len() == before {
            return Err(CloudError::new(format!("no instance {id}")));
        }
        Ok(())
    }

    async fn replace_instance(
        &self,
        _role: &PrimaryRole,
        id: &str,
        new: &NewInstance,
    ) -> Result<Instance, CloudError> {
        let mut inner = self.inner.lock().unwrap();
        inner.calls.push(CloudCall::Replace(id.into(), new.clone()));
        if let Some(why) = inner.refusals.get(&new.region) {
            return Err(CloudError::new(why.clone()));
        }
        let Some(at) = inner.instances.iter().position(|i| i.id == id) else {
            return Err(CloudError::new(format!("no instance {id}")));
        };
        inner.instances.remove(at);
        let tag = new.tags.first().cloned().unwrap_or_default();
        let mut i = inner.new_instance(&new.region, &new.plan, &tag);
        i.label = new.label.clone();
        i.tags = new.tags.clone();
        inner.instances.push(i.clone());
        Ok(i)
    }

    async fn firewall_groups(&self) -> Result<Vec<FirewallGroup>, CloudError> {
        let mut inner = self.inner.lock().unwrap();
        inner.read(CloudCall::FirewallGroups)?;
        if let Some(why) = &inner.firewall_read_refusal {
            return Err(CloudError::new(why.clone()));
        }
        Ok(inner.firewalls.iter().map(|(g, _)| g.clone()).collect())
    }

    async fn firewall_rules(&self, group_id: &str) -> Result<Vec<ExistingRule>, CloudError> {
        let mut inner = self.inner.lock().unwrap();
        inner.read(CloudCall::FirewallRules(group_id.into()))?;
        inner
            .firewalls
            .iter()
            .find(|(g, _)| g.id == group_id)
            .map(|(_, rules)| rules.clone())
            .ok_or_else(|| CloudError::new(format!("no Firewall Group {group_id}")))
    }

    async fn create_firewall_group(
        &self,
        _role: &PrimaryRole,
        description: &str,
    ) -> Result<FirewallGroup, CloudError> {
        let mut inner = self.inner.lock().unwrap();
        inner
            .calls
            .push(CloudCall::CreateFirewallGroup(description.into()));
        inner.change_refused()?;
        Ok(inner.new_group(description))
    }

    async fn add_firewall_rule(
        &self,
        _role: &PrimaryRole,
        group_id: &str,
        rule: &FirewallRule,
        notes: &str,
    ) -> Result<ExistingRule, CloudError> {
        let mut inner = self.inner.lock().unwrap();
        inner.calls.push(CloudCall::AddFirewallRule {
            group_id: group_id.into(),
            rule: rule.clone(),
            notes: notes.into(),
        });
        inner.change_refused()?;
        if let Some(why) = &inner.firewall_add_refusal {
            return Err(CloudError::new(why.clone()));
        }
        inner.firewall_ids += 1;
        let added = ExistingRule {
            id: format!("rule-{}", inner.firewall_ids),
            rule: rule.clone(),
        };
        let (_, rules) = inner
            .firewalls
            .iter_mut()
            .find(|(g, _)| g.id == group_id)
            .ok_or_else(|| CloudError::new(format!("no Firewall Group {group_id}")))?;
        rules.push(added.clone());
        Ok(added)
    }

    async fn delete_firewall_rule(
        &self,
        _role: &PrimaryRole,
        group_id: &str,
        rule_id: &str,
    ) -> Result<(), CloudError> {
        let mut inner = self.inner.lock().unwrap();
        inner.calls.push(CloudCall::DeleteFirewallRule {
            group_id: group_id.into(),
            rule_id: rule_id.into(),
        });
        inner.change_refused()?;
        let (_, rules) = inner
            .firewalls
            .iter_mut()
            .find(|(g, _)| g.id == group_id)
            .ok_or_else(|| CloudError::new(format!("no Firewall Group {group_id}")))?;
        let before = rules.len();
        rules.retain(|r| r.id != rule_id);
        if rules.len() == before {
            return Err(CloudError::new(format!("no rule {rule_id}")));
        }
        Ok(())
    }

    async fn attach_firewall_group(
        &self,
        _role: &PrimaryRole,
        instance_id: &str,
        group_id: &str,
    ) -> Result<(), CloudError> {
        let mut inner = self.inner.lock().unwrap();
        inner.calls.push(CloudCall::AttachFirewallGroup {
            instance_id: instance_id.into(),
            group_id: group_id.into(),
        });
        inner.change_refused()?;
        if !inner.firewalls.iter().any(|(g, _)| g.id == group_id) {
            return Err(CloudError::new(format!("no Firewall Group {group_id}")));
        }
        let instance = inner
            .instances
            .iter_mut()
            .find(|i| i.id == instance_id)
            .ok_or_else(|| CloudError::new(format!("no instance {instance_id}")))?;
        instance.firewall_group_id = Some(group_id.into());
        Ok(())
    }

    async fn detach_firewall_group(
        &self,
        _role: &PrimaryRole,
        instance_id: &str,
    ) -> Result<(), CloudError> {
        let mut inner = self.inner.lock().unwrap();
        inner.calls.push(CloudCall::DetachFirewallGroup {
            instance_id: instance_id.into(),
        });
        inner.change_refused()?;
        let instance = inner
            .instances
            .iter_mut()
            .find(|i| i.id == instance_id)
            .ok_or_else(|| CloudError::new(format!("no instance {instance_id}")))?;
        instance.firewall_group_id = None;
        Ok(())
    }
}
