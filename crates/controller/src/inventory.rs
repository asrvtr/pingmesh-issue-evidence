//! The Inventory: the list of Probes the Controllers know about, each
//! Metro with its VM's addresses (ADR-0007; spec, "Inventory").
//!
//! `fleet.inventory` picks one of two sources. Everything after it (install,
//! push, collection, the Matrix, Map, Triage, the Probe list, Rebuild marks)
//! sees the same thing, a list of [`FleetProbe`]s and their Metros
//! ([`Listing`]), and does not care where it came from:
//!
//! - **`"csv"` (the default):** a CSV file maintained by hand
//!   (`fleet.inventory_csv`), read by every Controller every reconcile
//!   round. Nothing creates or deletes VMs and no Cloud call is made; the
//!   VMs are provisioned by hand with the Controllers' SSH keys installed.
//! - **`"vultr"`:** the Vultr API (ticket 12, see [`crate::fleet`]): the
//!   wanted Metros are `fleet.metros` and the Primary creates their VMs.
//!
//! ## The CSV file
//!
//! ```text
//! metro,ipv4,ipv6,name,continent,latitude,longitude
//! ams,203.0.113.10,2001:db8::10,,,,
//! fra,203.0.113.20,,,,,
//! xyz1,198.51.100.7,2001:db8:7::7,Example private site,Asia,1.29,103.85
//! ```
//!
//! - A header row, then one row per Metro. The row order in the file does
//!   not decide display order: every view groups by continent and sorts
//!   Metros alphabetically within it (see [`crate::order`]). Columns may
//!   come in any order. Blank lines, lines starting with `#` and spaces
//!   around values are ignored.
//! - Required: `metro` (the Probe's id) and `ipv4`. Optional: `ipv6` (blank:
//!   the Probe is in the IPv4 Mesh only), `name`, `continent`, `latitude`,
//!   `longitude`. Any other column is refused, so a typo is not ignored.
//! - A public region id (see [`crate::coordinates`]) takes its name,
//!   continent and position from the table the Controller ships, unless
//!   the row gives them. Any other id must give all four.
//! - The Controllers log in as `fleet.ssh_user` at `ipv4`.
//!
//! **A malformed file** (a missing or unknown column, a duplicate Metro, a
//! bad address, a non-public Metro without its name, continent or
//! coordinates, ...) is reported on the Probe list, one note per problem
//! with its line number, and the last good Inventory stays in use, also
//! across a restart (it is kept in ClickHouse). A missing or unreadable
//! file is treated the same way.
//!
//! **Identity and Rebuilds.** A CSV Probe's identity is its addresses: its
//! "instance id" (in `probes` and in Rebuild marks) is `ipv4`, or `ipv4
//! ipv6`. A Metro whose `ipv4` or `ipv6` changes between reads is a new VM:
//! the change is recorded as a Rebuild with `observed` set, exactly as for
//! a Vultr instance replaced outside the command (see [`crate::rebuild`]),
//! so the Probe's Baselines restart and the Agent is installed again. For a
//! VM rebuilt behind the same address, `pingmesh controller rebuild-probe
//! --record-only --metro M` records the Rebuild instead
//! ([`crate::Controller::record_rebuild`]).
//!
//! **Removing** a row takes the Probe out of every peer list and view; its
//! history stays in ClickHouse and comes back if the row does.
//!
//! **Static `[[probes]]`** (the older way, see [`crate::config`]) are not
//! part of the Inventory: they are pulled but never installed or pushed.
//! A Metro listed in both is the `[[probes]]` entry.
//!
//! ```sql
//! CREATE TABLE inventory (        -- the last good Inventory's Metros
//!     metros  String,             -- JSON: [MetroConfig], in file order
//!     read_at DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
//! ) ENGINE = ReplacingMergeTree(read_at) ORDER BY tuple();
//! ```

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::Path;

use serde::Deserialize;

use crate::Controller;
use crate::config::MetroConfig;
use crate::coordinates::public_region_info;
use crate::fleet::{FleetNote, FleetProbe, NoteKind, note};
use crate::primary::PrimaryRole;
use crate::store::Store;

const SCHEMA: &[&str] = &["CREATE TABLE IF NOT EXISTS inventory (
        metros  String,
        read_at DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
    ) ENGINE = ReplacingMergeTree(read_at)
    ORDER BY tuple()"];

pub(crate) async fn prepare(store: &Store) -> anyhow::Result<()> {
    for ddl in SCHEMA {
        store.run_ddl(ddl, &[], None, true).await?;
    }
    Ok(())
}

/// The Inventory as one source has it: the Metros and their Probes, in
/// Inventory order.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Listing {
    pub metros: Vec<MetroConfig>,
    pub probes: Vec<FleetProbe>,
}

/// The columns a CSV Inventory may have.
const COLUMNS: [&str; 7] = [
    "metro",
    "ipv4",
    "ipv6",
    "name",
    "continent",
    "latitude",
    "longitude",
];

/// A CSV Probe's identity, stored as its instance id: its addresses.
pub(crate) fn csv_identity(ipv4: Ipv4Addr, ipv6: Option<Ipv6Addr>) -> String {
    match ipv6 {
        Some(v6) => format!("{ipv4} {v6}"),
        None => ipv4.to_string(),
    }
}

/// Parses a CSV Inventory. `Err`: every problem found, each as `line N:
/// what`, counting every line of the file.
///
/// Each line is one record (a value cannot span lines), so that line
/// numbers are those of the file even with blank and comment lines.
pub(crate) fn parse_csv(text: &str) -> Result<Listing, Vec<String>> {
    let mut lines = text
        .lines()
        .enumerate()
        .map(|(i, l)| (i as u64 + 1, l))
        .filter(|(_, l)| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
        .map(|(n, l)| (n, record(l)));
    let mut problems = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut header_line = 1;
    let header = match lines.next() {
        None => vec![],
        Some((n, Err(e))) => return Err(vec![format!("line {n}: {e}")]),
        Some((n, Ok(header))) => {
            header_line = n;
            for (i, h) in header.iter().enumerate() {
                if !COLUMNS.contains(&h.as_str()) {
                    problems.push(format!(
                        "line {n}: unknown column {h:?} (the columns are {})",
                        COLUMNS.join(", ")
                    ));
                } else if index.insert(h.clone(), i).is_some() {
                    problems.push(format!("line {n}: column {h} is given twice"));
                }
            }
            header
        }
    };
    for required in ["metro", "ipv4"] {
        if !index.contains_key(required) {
            problems.push(format!(
                "line {header_line}: missing column {required} (the header must name at \
                 least metro and ipv4)"
            ));
        }
    }
    if !problems.is_empty() {
        return Err(problems);
    }

    let mut listing = Listing {
        metros: Vec::new(),
        probes: Vec::new(),
    };
    let mut first_line: HashMap<String, u64> = HashMap::new();
    for (line, record) in lines {
        let record = match record {
            Ok(r) => r,
            Err(e) => {
                problems.push(format!("line {line}: {e}"));
                continue;
            }
        };
        if record.len() > header.len() {
            problems.push(format!(
                "line {line}: {} values, but the header names {} columns",
                record.len(),
                header.len()
            ));
            continue;
        }
        let field = |name: &str| {
            index
                .get(name)
                .and_then(|&i| record.get(i))
                .map(String::as_str)
                .filter(|v| !v.is_empty())
        };
        match parse_row(&field, line, &mut first_line) {
            Ok((metro, probe)) => {
                listing.metros.push(metro);
                listing.probes.push(probe);
            }
            Err(p) => problems.push(format!("line {line}: {p}")),
        }
    }
    if problems.is_empty() {
        Ok(listing)
    } else {
        Err(problems)
    }
}

/// One line's values, trimmed.
fn record(line: &str) -> Result<Vec<String>, String> {
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .trim(csv::Trim::All)
        .from_reader(line.as_bytes());
    match reader.records().next() {
        Some(Ok(r)) => Ok(r.iter().map(str::to_string).collect()),
        Some(Err(e)) => Err(e.to_string()),
        None => Ok(Vec::new()),
    }
}

fn parse_row<'a>(
    field: &dyn Fn(&str) -> Option<&'a str>,
    line: u64,
    first_line: &mut HashMap<String, u64>,
) -> Result<(MetroConfig, FleetProbe), String> {
    let id = field("metro").ok_or("no metro")?.to_string();
    if let Some(first) = first_line.get(&id) {
        return Err(format!("Metro {id} is listed twice (also on line {first})"));
    }
    first_line.insert(id.clone(), line);
    let ipv4: Ipv4Addr = match field("ipv4") {
        None => return Err(format!("Metro {id} has no ipv4")),
        Some(a) => a
            .parse()
            .map_err(|_| format!("Metro {id}: ipv4 {a:?} is not an IPv4 address"))?,
    };
    let ipv6: Option<Ipv6Addr> = field("ipv6")
        .map(|a| {
            a.parse()
                .map_err(|_| format!("Metro {id}: ipv6 {a:?} is not an IPv6 address"))
        })
        .transpose()?;
    let number = |name: &str| {
        field(name)
            .map(|v| {
                v.parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite())
                    .ok_or_else(|| format!("Metro {id}: {name} {v:?} is not a number"))
            })
            .transpose()
    };
    let (latitude, longitude) = (number("latitude")?, number("longitude")?);
    let public = public_region_info(&id);
    let name = field("name")
        .map(str::to_string)
        .or_else(|| public.map(|r| r.name.to_string()));
    let continent = field("continent")
        .map(str::to_string)
        .or_else(|| public.map(|r| r.continent.to_string()));
    let missing: Vec<&str> = [
        ("name", name.is_none()),
        ("continent", continent.is_none()),
        ("latitude", latitude.is_none() && public.is_none()),
        ("longitude", longitude.is_none() && public.is_none()),
    ]
    .into_iter()
    .filter_map(|(n, missing)| missing.then_some(n))
    .collect();
    if !missing.is_empty() {
        return Err(format!(
            "Metro {id} is not a public region the Controller knows, so it needs {}",
            missing.join(", ")
        ));
    }
    let metro = MetroConfig {
        id: id.clone(),
        name: name.unwrap_or_default(),
        continent: continent.unwrap_or_default(),
        latitude,
        longitude,
        plan: None,
    };
    crate::coordinates::check(&metro).map_err(|e| e.to_string().replace("fleet.metros: ", ""))?;
    let probe = FleetProbe {
        metro: id,
        instance_id: csv_identity(ipv4, ipv6),
        plan: String::new(),
        ipv4: Some(ipv4),
        ipv6,
    };
    Ok((metro, probe))
}

/// Reads and parses the CSV Inventory at `path`.
fn read_csv(path: &Path) -> Result<Listing, Vec<String>> {
    let text = std::fs::read_to_string(path).map_err(|e| vec![format!("reading it: {e}")])?;
    parse_csv(&text)
}

/// The Metros of the last good CSV Inventory, as last stored.
pub(crate) async fn stored_metros(store: &Store) -> anyhow::Result<Vec<MetroConfig>> {
    #[derive(Deserialize)]
    struct Row {
        metros: String,
    }
    let rows: Vec<Row> = store
        .select(
            "SELECT metros FROM inventory FINAL ORDER BY read_at DESC LIMIT 1",
            &[],
        )
        .await?;
    match rows.into_iter().next() {
        Some(r) => Ok(serde_json::from_str(&r.metros)?),
        None => Ok(Vec::new()),
    }
}

async fn store_metros(store: &Store, metros: &[MetroConfig]) -> anyhow::Result<()> {
    let body = serde_json::json!({ "metros": serde_json::to_string(metros)? }).to_string();
    store
        .run_write(
            "INSERT INTO inventory (metros) FORMAT JSONEachRow",
            &[],
            Some(body),
            true,
        )
        .await?;
    Ok(())
}

impl Controller {
    /// One round with the CSV Inventory (see the module doc): read the
    /// file, adopt it (or keep the last good one), and on the Primary
    /// install and push. Never calls the Cloud.
    pub(crate) async fn reconcile_csv(&self, role: Option<PrimaryRole>) -> Vec<FleetNote> {
        let path = &self.inner.config.fleet.inventory_csv;
        let mut notes = Vec::new();
        match read_csv(path) {
            Ok(listing) => {
                let metros_changed = self.inner.fleet.read().unwrap().metros != listing.metros;
                if metros_changed
                    && let Err(e) = store_metros(&self.inner.store, &listing.metros).await
                {
                    eprintln!("pingmesh controller: fleet: storing the Inventory: {e:#}");
                }
                self.adopt(listing).await;
            }
            Err(problems) => {
                for p in problems {
                    note(
                        &mut notes,
                        "",
                        NoteKind::InventoryError,
                        format!("{}: {p}", path.display()),
                    );
                }
                let kept = self.inner.fleet.read().unwrap().probes.len();
                note(
                    &mut notes,
                    "",
                    NoteKind::InventoryError,
                    format!("keeping the last good Inventory ({kept} Probes)"),
                );
            }
        }
        if let Some(role) = &role {
            let probes = self.inner.fleet.read().unwrap().probes.clone();
            self.install_and_push(role, &probes, &mut notes).await;
        }
        self.inner.fleet.write().unwrap().report = notes.clone();
        notes
    }
}
