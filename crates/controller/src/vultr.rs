//! The production [`Cloud`]: the Vultr API v2.
//!
//! What is verified and what is not (no API key was available while this
//! was written):
//!
//! - **Verified against the live API** (public, no key): `GET /regions`,
//!   `GET /plans`, `GET /regions/{id}/availability`, the `meta.links.next`
//!   cursor pagination with `per_page` and `cursor`, and the error body
//!   `{"error": "...", "status": 401}`. Trimmed copies of the responses are
//!   the test fixtures in `tests/fixtures/vultr/`.
//! - **Unverified**, built from the API's documented conventions and
//!   exercised only against a local fake server: Bearer auth,
//!   `GET /instances?tag=`, `POST /instances` (`region`, `plan`, `os_id`,
//!   `label`, `hostname`, `tags`, `enable_ipv6`, `user_data` as base64
//!   cloud-init; the reply's `{"instance": {...}}`), `DELETE
//!   /instances/{id}` (a Rebuild is a `POST` then a `DELETE`, see
//!   [`Cloud::replace_instance`]), `PATCH /instances/{id}` (`firewall_group_id`,
//!   including an empty value to detach), and the instance fields read: `id`, `region`,
//!   `plan`, `label`, `tags`, `main_ip` (`"0.0.0.0"` until assigned) and
//!   `v6_main_ip` (`""` or `"::"` until assigned).
//!
//! Plan facts the Cloud interface needs, as read from `/plans` (inferred
//! from the live data and Vultr's product names, not a documented field):
//!
//! - shared CPU: the plan types `vc2` (Cloud Compute), `vhf` (High
//!   Frequency) and `vhp` (High Performance). Every other type (`voc`
//!   optimized, `vx1`, `vcg`/`vdm` GPU, bare metal) is treated as not
//!   shared, so an unknown new type is never chosen by the rule.
//! - IPv6-only: the plan id ends in `-v6` (e.g. `vc2-1c-0.5gb-v6`).
//! - the price in a region: `location_cost[region].monthly_cost` if
//!   present, else `monthly_cost`.
//! - the free-tier plan (id ending in `-free`, one per account) is not
//!   offered: it cannot host a fleet.
//!
//! Plans listed as available in a region but absent from `/plans` (bare
//! metal, `vbm-*`, lives under `/plans-metal`) are left out.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use async_trait::async_trait;
use base64::Engine;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::cloud::{
    Cloud, CloudError, ExistingRule, FirewallGroup, FirewallRule, Instance, IpFamily, NewInstance,
    Plan, Region,
};
use crate::config::VultrConfig;
use crate::primary::PrimaryRole;

/// Plan types with shared vCPUs.
const SHARED_CPU_TYPES: &[&str] = &["vc2", "vhf", "vhp"];

/// Largest page the API serves.
const PER_PAGE: &str = "500";

/// At most this many pages per listing (a guard against a looping cursor).
const MAX_PAGES: usize = 200;

/// The Vultr API v2 as a [`Cloud`].
pub struct VultrCloud {
    http: reqwest::Client,
    base: String,
    api_key: Option<String>,
}

impl VultrCloud {
    /// `api_url` is the API root, e.g. `https://api.vultr.com/v2`. Without
    /// a key, only the public reads (regions, plans) work.
    pub fn new(api_url: &str, api_key: Option<String>) -> anyhow::Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(60))
                .user_agent("pingmesh-controller")
                .build()?,
            base: api_url.trim_end_matches('/').to_string(),
            api_key: api_key.filter(|k| !k.is_empty()),
        })
    }

    /// From `[fleet.vultr]`; the key falls back to `VULTR_API_KEY`.
    pub fn from_config(config: &VultrConfig) -> anyhow::Result<Self> {
        let key = config
            .api_key
            .clone()
            .or_else(|| std::env::var("VULTR_API_KEY").ok());
        Self::new(&config.api_url, key)
    }

    fn key(&self) -> Result<&str, CloudError> {
        self.api_key.as_deref().ok_or_else(|| {
            CloudError::new("no Vultr API key: set fleet.vultr.api_key or VULTR_API_KEY")
        })
    }

    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
        auth: bool,
    ) -> Result<String, CloudError> {
        let what = format!("{method} {path}");
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.base))
            .query(query);
        if auth {
            req = req.bearer_auth(self.key()?);
        }
        if let Some(body) = body {
            req = req
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.to_string());
        }
        let resp = req
            .send()
            .await
            .map_err(|e| CloudError::new(format!("Vultr API {what}: {e}")))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| CloudError::new(format!("Vultr API {what}: {e}")))?;
        if !status.is_success() {
            let message = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"].as_str().map(str::to_string))
                .unwrap_or_else(|| text.trim().to_string());
            return Err(CloudError::new(format!(
                "Vultr API {what}: {status}: {message}"
            )));
        }
        Ok(text)
    }

    /// Every item of a paginated listing: the array `key` of each page,
    /// following `meta.links.next` as the `cursor`.
    async fn list<T: DeserializeOwned>(
        &self,
        path: &str,
        key: &str,
        query: &[(&str, &str)],
        auth: bool,
    ) -> Result<Vec<T>, CloudError> {
        let mut out = Vec::new();
        let mut cursor = String::new();
        for _ in 0..MAX_PAGES {
            let mut q: Vec<(&str, &str)> = query.to_vec();
            q.push(("per_page", PER_PAGE));
            if !cursor.is_empty() {
                q.push(("cursor", &cursor));
            }
            let text = self
                .send(reqwest::Method::GET, path, &q, None, auth)
                .await?;
            let mut page: Value = serde_json::from_str(&text)
                .map_err(|e| CloudError::new(format!("Vultr API GET {path}: {e}")))?;
            let items = page[key].take();
            let items: Vec<T> = serde_json::from_value(items)
                .map_err(|e| CloudError::new(format!("Vultr API GET {path}: {key}: {e}")))?;
            out.extend(items);
            let next = page["meta"]["links"]["next"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            if next.is_empty() || next == cursor {
                return Ok(out);
            }
            cursor = next;
        }
        Err(CloudError::new(format!(
            "Vultr API GET {path}: more than {MAX_PAGES} pages"
        )))
    }
}

#[derive(Deserialize)]
struct VultrRegion {
    id: String,
    #[serde(default)]
    city: String,
    #[serde(default)]
    country: String,
    #[serde(default)]
    continent: String,
}

#[derive(Deserialize)]
struct VultrPlan {
    id: String,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    ram: u64,
    #[serde(default)]
    monthly_cost: f64,
    #[serde(default)]
    location_cost: HashMap<String, VultrLocationCost>,
}

#[derive(Deserialize)]
struct VultrLocationCost {
    monthly_cost: f64,
}

#[derive(Deserialize)]
struct VultrInstance {
    id: String,
    #[serde(default)]
    region: String,
    #[serde(default)]
    plan: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    main_ip: String,
    #[serde(default)]
    v6_main_ip: String,
    #[serde(default)]
    firewall_group_id: String,
}

impl From<VultrInstance> for Instance {
    fn from(i: VultrInstance) -> Self {
        Self {
            id: i.id,
            region: i.region,
            plan: i.plan,
            label: i.label,
            tags: i.tags,
            firewall_group_id: Some(i.firewall_group_id).filter(|g| !g.is_empty()),
            ipv4: i
                .main_ip
                .parse::<Ipv4Addr>()
                .ok()
                .filter(|a| !a.is_unspecified()),
            ipv6: i
                .v6_main_ip
                .parse::<Ipv6Addr>()
                .ok()
                .filter(|a| !a.is_unspecified()),
        }
    }
}

/// A path segment we put in a URL: an id as Vultr writes them.
fn segment(id: &str) -> Result<&str, CloudError> {
    if !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Ok(id)
    } else {
        Err(CloudError::new(format!("not a valid Vultr id: {id:?}")))
    }
}

fn cents(dollars: f64) -> u64 {
    (dollars * 100.0).round().max(0.0) as u64
}

#[async_trait]
impl Cloud for VultrCloud {
    async fn regions(&self) -> Result<Vec<Region>, CloudError> {
        let regions: Vec<VultrRegion> = self.list("/regions", "regions", &[], false).await?;
        Ok(regions
            .into_iter()
            .map(|r| Region {
                id: r.id,
                city: r.city,
                country: r.country,
                continent: r.continent,
            })
            .collect())
    }

    async fn plans_in(&self, region: &str) -> Result<Vec<Plan>, CloudError> {
        let path = format!("/regions/{}/availability", segment(region)?);
        let text = self
            .send(reqwest::Method::GET, &path, &[], None, false)
            .await?;
        #[derive(Deserialize)]
        struct Availability {
            available_plans: Vec<String>,
        }
        let available: Availability = serde_json::from_str(&text)
            .map_err(|e| CloudError::new(format!("Vultr API GET {path}: {e}")))?;
        let plans: Vec<VultrPlan> = self
            .list("/plans", "plans", &[("type", "all")], false)
            .await?;
        let by_id: HashMap<&str, &VultrPlan> = plans.iter().map(|p| (p.id.as_str(), p)).collect();
        Ok(available
            .available_plans
            .iter()
            .filter_map(|id| by_id.get(id.as_str()))
            .filter(|p| !p.id.ends_with("-free"))
            .map(|p| Plan {
                id: p.id.clone(),
                monthly_cost_cents: cents(
                    p.location_cost
                        .get(region)
                        .map_or(p.monthly_cost, |c| c.monthly_cost),
                ),
                ram_mb: p.ram,
                shared_cpu: SHARED_CPU_TYPES.contains(&p.kind.as_str()),
                public_ipv4: !p.id.ends_with("-v6"),
            })
            .collect())
    }

    async fn instances(&self, tag: &str) -> Result<Vec<Instance>, CloudError> {
        let found: Vec<VultrInstance> = self
            .list("/instances", "instances", &[("tag", tag)], true)
            .await?;
        // The filter is the API's; check it here too, so an instance
        // without the tag is never taken for a Probe.
        Ok(found
            .into_iter()
            .map(Instance::from)
            .filter(|i| i.tags.iter().any(|t| t == tag))
            .collect())
    }

    async fn create_instance(
        &self,
        _role: &PrimaryRole,
        new: &NewInstance,
    ) -> Result<Instance, CloudError> {
        let body = serde_json::json!({
            "region": new.region,
            "plan": new.plan,
            "os_id": new.os_id,
            "label": new.label,
            "hostname": new.hostname,
            "tags": new.tags,
            "enable_ipv6": new.enable_ipv6,
            "user_data": base64::engine::general_purpose::STANDARD.encode(&new.user_data),
        });
        let text = self
            .send(reqwest::Method::POST, "/instances", &[], Some(body), true)
            .await?;
        #[derive(Deserialize)]
        struct Created {
            instance: VultrInstance,
        }
        let created: Created = serde_json::from_str(&text)
            .map_err(|e| CloudError::new(format!("Vultr API POST /instances: {e}")))?;
        Ok(created.instance.into())
    }

    async fn delete_instance(&self, _role: &PrimaryRole, id: &str) -> Result<(), CloudError> {
        let path = format!("/instances/{}", segment(id)?);
        self.send(reqwest::Method::DELETE, &path, &[], None, true)
            .await?;
        Ok(())
    }

    /// Vultr has no replace call, so a Rebuild creates the new VM first
    /// and deletes the old one only once the new one exists: if the create
    /// fails the Probe is untouched. If the delete then fails, both VMs
    /// exist in the Metro and the error names them, so a person can delete
    /// the old one (the Controller reports the second instance as an
    /// extra until then).
    async fn replace_instance(
        &self,
        role: &PrimaryRole,
        id: &str,
        new: &NewInstance,
    ) -> Result<Instance, CloudError> {
        segment(id)?;
        let created = self.create_instance(role, new).await?;
        if let Err(e) = self.delete_instance(role, id).await {
            return Err(CloudError::new(format!(
                "created the new VM {} but could not delete the old one {id}: {e}; \
                 delete {id} by hand",
                created.id
            )));
        }
        Ok(created)
    }

    async fn firewall_groups(&self) -> Result<Vec<FirewallGroup>, CloudError> {
        let groups: Vec<VultrFirewallGroup> = self
            .list("/firewalls", "firewall_groups", &[], true)
            .await?;
        Ok(groups.into_iter().map(FirewallGroup::from).collect())
    }

    async fn firewall_rules(&self, group_id: &str) -> Result<Vec<ExistingRule>, CloudError> {
        let path = format!("/firewalls/{}/rules", segment(group_id)?);
        let rules: Vec<VultrFirewallRule> = self.list(&path, "firewall_rules", &[], true).await?;
        Ok(rules.into_iter().map(ExistingRule::from).collect())
    }

    async fn create_firewall_group(
        &self,
        _role: &PrimaryRole,
        description: &str,
    ) -> Result<FirewallGroup, CloudError> {
        let body = serde_json::json!({ "description": description });
        let text = self
            .send(reqwest::Method::POST, "/firewalls", &[], Some(body), true)
            .await?;
        #[derive(Deserialize)]
        struct Created {
            firewall_group: VultrFirewallGroup,
        }
        let created: Created = serde_json::from_str(&text)
            .map_err(|e| CloudError::new(format!("Vultr API POST /firewalls: {e}")))?;
        Ok(created.firewall_group.into())
    }

    async fn add_firewall_rule(
        &self,
        _role: &PrimaryRole,
        group_id: &str,
        rule: &FirewallRule,
        notes: &str,
    ) -> Result<ExistingRule, CloudError> {
        let path = format!("/firewalls/{}/rules", segment(group_id)?);
        let mut body = serde_json::json!({
            "ip_type": match rule.family {
                IpFamily::V4 => "v4",
                IpFamily::V6 => "v6",
            },
            "protocol": rule.protocol,
            "subnet": rule.subnet.to_string(),
            "subnet_size": rule.subnet_size,
            "notes": notes,
        });
        // Optional in the API: no port for ICMP, no source for a subnet.
        if !rule.port.is_empty() {
            body["port"] = rule.port.clone().into();
        }
        if !rule.source.is_empty() {
            body["source"] = rule.source.clone().into();
        }
        let text = self
            .send(reqwest::Method::POST, &path, &[], Some(body), true)
            .await?;
        #[derive(Deserialize)]
        struct Created {
            firewall_rule: VultrFirewallRule,
        }
        let created: Created = serde_json::from_str(&text)
            .map_err(|e| CloudError::new(format!("Vultr API POST {path}: {e}")))?;
        Ok(created.firewall_rule.into())
    }

    async fn delete_firewall_rule(
        &self,
        _role: &PrimaryRole,
        group_id: &str,
        rule_id: &str,
    ) -> Result<(), CloudError> {
        let path = format!(
            "/firewalls/{}/rules/{}",
            segment(group_id)?,
            segment(rule_id)?
        );
        self.send(reqwest::Method::DELETE, &path, &[], None, true)
            .await?;
        Ok(())
    }

    async fn attach_firewall_group(
        &self,
        _role: &PrimaryRole,
        instance_id: &str,
        group_id: &str,
    ) -> Result<(), CloudError> {
        let path = format!("/instances/{}", segment(instance_id)?);
        let body = serde_json::json!({ "firewall_group_id": segment(group_id)? });
        self.send(reqwest::Method::PATCH, &path, &[], Some(body), true)
            .await?;
        Ok(())
    }

    async fn detach_firewall_group(
        &self,
        _role: &PrimaryRole,
        instance_id: &str,
    ) -> Result<(), CloudError> {
        let path = format!("/instances/{}", segment(instance_id)?);
        // Vultr removes a Firewall Group from an instance by PATCHing an
        // empty `firewall_group_id` (the API has no separate detach call).
        let body = serde_json::json!({ "firewall_group_id": "" });
        self.send(reqwest::Method::PATCH, &path, &[], Some(body), true)
            .await?;
        Ok(())
    }
}

#[derive(Deserialize)]
struct VultrFirewallGroup {
    id: String,
    #[serde(default)]
    description: String,
}

impl From<VultrFirewallGroup> for FirewallGroup {
    fn from(g: VultrFirewallGroup) -> Self {
        Self {
            id: g.id,
            description: g.description,
        }
    }
}

#[derive(Deserialize)]
struct VultrFirewallRule {
    /// A number in the API; text is accepted too.
    id: Value,
    #[serde(default)]
    ip_type: String,
    /// The older name of `ip_type`, sent by the API as well.
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    protocol: String,
    #[serde(default)]
    port: String,
    #[serde(default)]
    subnet: String,
    #[serde(default)]
    subnet_size: u8,
    #[serde(default)]
    source: String,
}

impl From<VultrFirewallRule> for ExistingRule {
    fn from(r: VultrFirewallRule) -> Self {
        let family = match if r.ip_type.is_empty() {
            &r.kind
        } else {
            &r.ip_type
        }
        .as_str()
        {
            "v6" => IpFamily::V6,
            _ => IpFamily::V4,
        };
        let unspecified = match family {
            IpFamily::V4 => IpAddr::from(Ipv4Addr::UNSPECIFIED),
            IpFamily::V6 => IpAddr::from(Ipv6Addr::UNSPECIFIED),
        };
        let mut source = r.source;
        let subnet = match r.subnet.parse::<IpAddr>() {
            Ok(ip) if IpFamily::of(ip) == family => ip,
            // A named source (e.g. cloudflare) has no subnet. Anything
            // else we cannot read must never look like "anywhere".
            _ => {
                if source.is_empty() {
                    source = format!("unreadable subnet {:?}", r.subnet);
                }
                unspecified
            }
        };
        let id = match r.id {
            Value::String(s) => s,
            other => other.to_string(),
        };
        Self {
            id,
            rule: FirewallRule {
                family,
                protocol: r.protocol,
                port: r.port,
                subnet,
                subnet_size: r.subnet_size,
                source,
            },
        }
    }
}
