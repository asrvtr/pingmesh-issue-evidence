//! The order Metros are listed in, the same in every view: grouped by
//! continent so that regional patterns form blocks in the Matrix.
//!
//! Metros are sorted alphabetically within each continent (case-insensitive,
//! raw Metro id as tiebreak), so neither the config nor the CSV row order
//! decides where a row or column appears, and adding a Probe does not move
//! the existing ones. Continents come in a fixed canonical order, the same
//! one the Map draws ([`crate::map_html::CONTINENTS`]): North America,
//! South America, Europe, Africa, Asia, Australia. Any other named
//! continent follows them, alphabetically. Continents are grouped by their
//! exact spelling after trimming surrounding whitespace (so `"Europe"` and
//! `"europe"` are separate groups, while `" Europe "` is `"Europe"`), but
//! matched to the canonical six case-insensitively. Probes with no continent
//! (or a blank one) form one last group, sorted the same way.
//!
//! Longitude was considered for ordering Metros within a continent, so
//! neighbours on the wire would stay adjacent, but rejected: the Probe
//! config has no coordinates, only the Inventory does, and alphabetical
//! order is stable across re-surveys and new Metros.

use serde::{Deserialize, Serialize};

use crate::config::ProbeConfig;

/// The canonical continent order, west to east, matching the Map's labels.
pub const CONTINENT_ORDER: [&str; 6] = [
    "North America",
    "South America",
    "Europe",
    "Africa",
    "Asia",
    "Australia",
];

/// One continent's Metros, in display order.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct MetroGroup {
    /// The continent from the config; `None` for Probes without one.
    pub continent: Option<String>,
    /// The Metros in it, in display order (alphabetical).
    pub probes: Vec<String>,
}

/// A continent string with surrounding whitespace trimmed; blank becomes no
/// continent at all.
pub(crate) fn trimmed_continent(continent: &str) -> Option<&str> {
    let c = continent.trim();
    (!c.is_empty()).then_some(c)
}

/// A Probe's continent with surrounding whitespace trimmed; blank becomes no
/// continent at all.
fn continent_of(p: &ProbeConfig) -> Option<&str> {
    p.continent.as_deref().and_then(trimmed_continent)
}

/// The sort key: canonical slot (unknown names after the six, none last),
/// folded continent name, exact continent name, folded Metro id, exact
/// Metro id. Every component is determined by the Probe itself, never its
/// position in the input, so any permutation of the input gives the same
/// output.
fn sort_key(p: &ProbeConfig) -> (u8, String, String, String, String) {
    match continent_of(p) {
        None => (
            CONTINENT_ORDER.len() as u8 + 1,
            String::new(),
            String::new(),
            p.metro.to_lowercase(),
            p.metro.clone(),
        ),
        Some(c) => {
            let slot = CONTINENT_ORDER
                .iter()
                .position(|known| known.eq_ignore_ascii_case(c))
                .map_or(CONTINENT_ORDER.len() as u8, |i| i as u8);
            (
                slot,
                c.to_lowercase(),
                c.to_string(),
                p.metro.to_lowercase(),
                p.metro.clone(),
            )
        }
    }
}

/// The Probes in display order.
fn sort_probes(probes: &[ProbeConfig]) -> Vec<&ProbeConfig> {
    let mut sorted: Vec<&ProbeConfig> = probes.iter().collect();
    sorted.sort_by_key(|p| sort_key(p));
    sorted
}

/// The Probes grouped by continent, in display order.
///
/// Metros are expected to be unique; if a duplicate id is passed to this
/// public function it is kept in both its places, not collapsed.
pub fn groups(probes: &[ProbeConfig]) -> Vec<MetroGroup> {
    let mut groups: Vec<MetroGroup> = Vec::new();
    for p in sort_probes(probes) {
        let continent = continent_of(p);
        let starts_group = groups
            .last()
            .is_none_or(|g| g.continent.as_deref() != continent);
        if starts_group {
            groups.push(MetroGroup {
                continent: continent.map(str::to_string),
                probes: vec![p.metro.clone()],
            });
        } else if let Some(g) = groups.last_mut() {
            g.probes.push(p.metro.clone());
        }
    }
    groups
}

/// The Probes in display order: [`groups`], flattened.
pub fn display_order(probes: &[ProbeConfig]) -> Vec<&ProbeConfig> {
    sort_probes(probes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(metro: &str, continent: Option<&str>) -> ProbeConfig {
        ProbeConfig {
            metro: metro.to_string(),
            address: format!("root@{metro}.test"),
            state_dir: None,
            ipv6: None,
            continent: continent.map(str::to_string),
        }
    }

    fn metros(ps: &[ProbeConfig]) -> Vec<String> {
        display_order(ps)
            .into_iter()
            .map(|p| p.metro.clone())
            .collect()
    }

    fn group_metros(ps: &[ProbeConfig]) -> Vec<(Option<String>, Vec<String>)> {
        groups(ps)
            .into_iter()
            .map(|g| (g.continent, g.probes))
            .collect()
    }

    fn group(continent: Option<&str>, probes: &[&str]) -> (Option<String>, Vec<String>) {
        (
            continent.map(str::to_string),
            probes.iter().map(|p| p.to_string()).collect(),
        )
    }

    fn issue_fixture() -> Vec<ProbeConfig> {
        vec![
            probe("ewr", Some("North America")),
            probe("sjc", Some("North America")),
            probe("fra", Some("Europe")),
            probe("ams", Some("Europe")),
            probe("sgp", Some("Asia")),
            probe("zzz", None),
        ]
    }

    #[test]
    fn config_order_does_not_change_the_display_order() {
        let original = issue_fixture();
        let expected_order = ["ewr", "sjc", "ams", "fra", "sgp", "zzz"];
        let expected_groups = [
            group(Some("North America"), &["ewr", "sjc"]),
            group(Some("Europe"), &["ams", "fra"]),
            group(Some("Asia"), &["sgp"]),
            group(None, &["zzz"]),
        ];
        // The original, its reverse, and a rotation must all produce the
        // same Matrix order (issue #23: two differently ordered configs
        // must draw the same Matrix).
        let mut reversed = original.clone();
        reversed.reverse();
        let mut rotated = original.clone();
        rotated.rotate_left(3);
        for (name, ps) in [
            ("original", &original),
            ("reversed", &reversed),
            ("rotated", &rotated),
        ] {
            assert_eq!(metros(ps), expected_order, "{name}");
            assert_eq!(group_metros(ps), expected_groups, "{name}");
            let flattened: Vec<String> = groups(ps).into_iter().flat_map(|g| g.probes).collect();
            assert_eq!(flattened, expected_order, "{name}");
        }
    }

    #[test]
    fn metros_are_alphabetical_within_their_continent() {
        let ps = vec![
            probe("sjc", Some("North America")),
            probe("ewr", Some("North America")),
            probe("fra", Some("Europe")),
            probe("ams", Some("Europe")),
        ];
        assert_eq!(metros(&ps), ["ewr", "sjc", "ams", "fra"]);
        assert_eq!(
            group_metros(&ps),
            [
                group(Some("North America"), &["ewr", "sjc"]),
                group(Some("Europe"), &["ams", "fra"])
            ]
        );
    }

    #[test]
    fn continents_use_the_canonical_order_not_first_appearance() {
        let ps = vec![
            probe("syd", Some("Australia")),
            probe("sgp", Some("Asia")),
            probe("jnb", Some("Africa")),
            probe("fra", Some("Europe")),
            probe("sao", Some("South America")),
            probe("ewr", Some("North America")),
        ];
        assert_eq!(
            continent_names(&ps),
            [
                "North America",
                "South America",
                "Europe",
                "Africa",
                "Asia",
                "Australia"
            ]
        );
    }

    fn continent_names(ps: &[ProbeConfig]) -> Vec<String> {
        groups(ps)
            .into_iter()
            .map(|g| g.continent.unwrap())
            .collect()
    }

    #[test]
    fn unknown_continents_follow_the_canonical_six_alphabetically() {
        let ps = vec![
            probe("zz1", Some("Zealandia")),
            probe("an1", Some("Antarctica")),
            probe("ams", Some("Europe")),
            probe("ewr", Some("North America")),
        ];
        assert_eq!(metros(&ps), ["ewr", "ams", "an1", "zz1"]);
        assert_eq!(
            continent_names(&ps),
            ["North America", "Europe", "Antarctica", "Zealandia"]
        );
    }

    #[test]
    fn uncategorised_metros_form_one_last_group_sorted_alphabetically() {
        let ps = vec![
            probe("zzz", None),
            probe("ams", Some("Europe")),
            probe("mmm", None),
            probe("aaa", None),
            probe("fra", Some("Europe")),
        ];
        assert_eq!(metros(&ps), ["ams", "fra", "aaa", "mmm", "zzz"]);
        assert_eq!(
            group_metros(&ps),
            [
                group(Some("Europe"), &["ams", "fra"]),
                group(None, &["aaa", "mmm", "zzz"])
            ]
        );
    }

    #[test]
    fn case_ties_are_deterministic_and_do_not_depend_on_input_order() {
        let forward = vec![
            probe("ams", Some("Europe")),
            probe("Ams", Some("Europe")),
            probe("fra", Some("europe")),
            probe("lhr", Some("Europe")),
        ];
        let mut reversed = forward.clone();
        reversed.reverse();
        // Exact "Europe" sorts before exact "europe" (both in the Europe
        // slot); within a group "Ams" sorts before "ams".
        let expected_groups = [
            group(Some("Europe"), &["Ams", "ams", "lhr"]),
            group(Some("europe"), &["fra"]),
        ];
        for ps in [&forward, &reversed] {
            assert_eq!(group_metros(ps), expected_groups);
            assert_eq!(metros(ps), ["Ams", "ams", "lhr", "fra"]);
        }
    }

    #[test]
    fn blank_continents_are_treated_as_uncategorised() {
        let ps = vec![
            probe("fra", Some("Europe")),
            probe("zzz", Some("")),
            probe("mmm", Some("   ")),
            probe("ams", Some("Europe")),
        ];
        assert_eq!(metros(&ps), ["ams", "fra", "mmm", "zzz"]);
        assert_eq!(
            group_metros(&ps),
            [
                group(Some("Europe"), &["ams", "fra"]),
                group(None, &["mmm", "zzz"])
            ]
        );
    }

    #[test]
    fn whitespace_around_a_named_continent_is_trimmed() {
        let ps = vec![
            probe("fra", Some(" Europe ")),
            probe("ams", Some("Europe")),
            probe("sgp", Some("\tAsia\n")),
            probe("zzz", Some("   ")),
        ];
        assert_eq!(metros(&ps), ["ams", "fra", "sgp", "zzz"]);
        assert_eq!(
            group_metros(&ps),
            [
                group(Some("Europe"), &["ams", "fra"]),
                group(Some("Asia"), &["sgp"]),
                group(None, &["zzz"])
            ]
        );
    }

    #[test]
    fn duplicate_metro_ids_are_kept_in_order_not_collapsed() {
        let ps = vec![
            probe("ams", Some("Europe")),
            probe("ams", Some("Asia")),
            probe("fra", Some("Europe")),
        ];
        let order = metros(&ps);
        assert_eq!(order, ["ams", "fra", "ams"]);
        assert_eq!(
            group_metros(&ps),
            [
                group(Some("Europe"), &["ams", "fra"]),
                group(Some("Asia"), &["ams"])
            ]
        );
        let mut reversed = ps.clone();
        reversed.reverse();
        assert_eq!(metros(&reversed), order);
        // The flattening in display_order keeps every entry (no string
        // round-trip find that returns the first Metro twice).
        assert_eq!(display_order(&ps).len(), ps.len());
    }

    #[test]
    fn no_probes_gives_no_groups_or_order() {
        let empty: Vec<ProbeConfig> = Vec::new();
        assert!(groups(&empty).is_empty());
        assert!(display_order(&empty).is_empty());
    }

    #[test]
    fn canonical_continents_match_the_map_table() {
        assert_eq!(
            CONTINENT_ORDER,
            crate::map_html::CONTINENTS.map(|(name, ..)| name)
        );
    }
}
