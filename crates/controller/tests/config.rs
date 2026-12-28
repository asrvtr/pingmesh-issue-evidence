//! The Controller's TOML config: the `[ssh]` section and per-Probe state dirs.

use pingmesh_controller::config::{ControllerConfig, HostKeyChecking};

const BASE: &str = r#"
[http]
bind = "127.0.0.1:8080"
[clickhouse]
url = "http://127.0.0.1:8123"
database = "pingmesh"
"#;

#[test]
fn ssh_defaults_when_the_section_is_absent() {
    let c = ControllerConfig::from_toml(&format!(
        "{BASE}\n[[probes]]\nmetro = \"ams\"\naddress = \"root@10.0.0.1\"\n"
    ))
    .unwrap();

    assert_eq!(c.ssh.agent_command, "/usr/local/bin/pingmesh");
    assert_eq!(c.ssh.state_dir, "/var/lib/pingmesh-agent");
    assert_eq!(c.ssh.host_key_checking, HostKeyChecking::Yes);
    assert_eq!(c.ssh.identity_file, None);
    assert_eq!(c.probes[0].state_dir, None);
}

#[test]
fn ssh_settings_and_per_probe_state_dirs_are_read() {
    let c = ControllerConfig::from_toml(&format!(
        r#"{BASE}
[ssh]
identity_file = "/etc/pingmesh/id"
port = 2222
known_hosts_file = "/etc/pingmesh/known_hosts"
host_key_checking = "accept-new"
connect_timeout_secs = 3
command_timeout_secs = 20
agent_command = "/opt/pingmesh"
state_dir = "/srv/pm"

[[probes]]
metro = "ams"
address = "root@10.0.0.1"

[[probes]]
metro = "fra"
address = "root@10.0.0.2"
state_dir = "/srv/pm-fra"
"#
    ))
    .unwrap();

    assert_eq!(c.ssh.port, Some(2222));
    assert_eq!(c.ssh.host_key_checking, HostKeyChecking::AcceptNew);
    assert_eq!(c.ssh.command_timeout_secs, 20);
    assert_eq!(c.ssh.agent_command, "/opt/pingmesh");
    assert_eq!(c.probes[0].state_dir, None);
    assert_eq!(c.probes[1].state_dir.as_deref(), Some("/srv/pm-fra"));
}

#[test]
fn an_unknown_ssh_key_is_rejected() {
    let err = ControllerConfig::from_toml(&format!(
        "{BASE}\n[ssh]\nidentity = \"x\"\n\n[[probes]]\nmetro = \"ams\"\naddress = \"a\"\n"
    ))
    .unwrap_err();
    assert!(err.to_string().contains("identity"), "{err}");
}

#[test]
fn the_collector_pulls_every_15_seconds_by_default() {
    let c = ControllerConfig::from_toml(&format!(
        "{BASE}\n[[probes]]\nmetro = \"ams\"\naddress = \"root@10.0.0.1\"\n"
    ))
    .unwrap();
    assert_eq!(c.collector.interval_secs, 15);
    assert_eq!(c.collector.checkpoint_interval_secs, 60);
}

#[test]
fn the_collector_checkpoint_interval_can_be_set() {
    let c = ControllerConfig::from_toml(&format!(
        "{BASE}\n[collector]\ncheckpoint_interval_secs = 5\n\n[[probes]]\nmetro = \"ams\"\naddress = \"root@10.0.0.1\"\n"
    ))
    .unwrap();
    assert_eq!(c.collector.interval_secs, 15);
    assert_eq!(c.collector.checkpoint_interval_secs, 5);
}

#[test]
fn thresholds_default_to_adr_0004_and_0008_and_can_be_set_one_by_one() {
    let probes = "\n[[probes]]\nmetro = \"ams\"\naddress = \"a\"\n";
    let c = ControllerConfig::from_toml(&format!("{BASE}{probes}")).unwrap();
    // The SSH timeout default feeds the arrival grace (interval 15 + 10 + 5).
    assert_eq!(c.ssh.command_timeout_secs, 10);
    let t = &c.thresholds;
    assert_eq!(t.baseline_days, 7);
    assert_eq!((t.loss_windows, t.payload_loss_windows), (15, 10));
    assert_eq!(t.loss_min_pings, 300);
    assert_eq!(
        (
            t.yellow_latency_pct,
            t.yellow_latency_floor_ms,
            t.yellow_loss_pct
        ),
        (10.0, 5.0, 0.5)
    );
    assert_eq!(
        (t.red_latency_pct, t.red_latency_floor_ms, t.red_loss_pct),
        (25.0, 15.0, 1.0)
    );
    assert_eq!(t.clock_suspect_offset_ms, 5.0);
    assert_eq!(t.clock_error_ms, 2.0);
    assert_eq!(t.clock_error_fraction, 0.1);

    let c = ControllerConfig::from_toml(&format!(
        "{BASE}\n[thresholds]\nred_loss_pct = 5.0\nclock_suspect_offset_ms = 20.0\nclock_error_ms = 0.5\nclock_error_fraction = 0.25\n{probes}"
    ))
    .unwrap();
    assert_eq!(c.thresholds.red_loss_pct, 5.0);
    assert_eq!(c.thresholds.yellow_loss_pct, 0.5);
    assert_eq!(c.thresholds.clock_suspect_offset_ms, 20.0);
    assert_eq!(c.thresholds.clock_error_ms, 0.5);
    assert_eq!(c.thresholds.clock_error_fraction, 0.25);

    let c =
        ControllerConfig::from_toml(&format!("{BASE}\n[thresholds]\nloss_windows = 1\n{probes}"))
            .unwrap();
    assert_eq!(c.thresholds.loss_windows, 1);
    assert_eq!(c.thresholds.payload_loss_windows, 10);
}

#[test]
fn nonsense_thresholds_are_rejected() {
    let probes = "\n[[probes]]\nmetro = \"ams\"\naddress = \"a\"\n";
    for bad in [
        "yellow_loss_pct = -1.0",
        "baseline_days = 0",
        "payload_loss_windows = 0",
        "loss_windows = 0",
        "red_latency_pct = nan",
        "clock_suspect_offset_ms = -1.0",
        "clock_error_ms = -0.1",
        "clock_error_fraction = nan",
        "yelow_loss_pct = 1.0",
    ] {
        let err = ControllerConfig::from_toml(&format!("{BASE}\n[thresholds]\n{bad}\n{probes}"));
        assert!(err.is_err(), "{bad} was accepted");
    }
}

#[test]
fn a_controller_is_the_primary_only_when_its_config_says_so() {
    let probes = "\n[[probes]]\nmetro = \"ams\"\naddress = \"root@10.0.0.1\"\n";
    let standby = ControllerConfig::from_toml(&format!("{BASE}{probes}")).unwrap();
    assert!(!standby.primary);

    // A top-level key, so it goes before the first section.
    let primary = ControllerConfig::from_toml(&format!("primary = true\n{BASE}{probes}")).unwrap();
    assert!(primary.primary);
}

#[test]
fn the_fleet_section_lists_metros_with_optional_pins_and_defaults_the_rest() {
    let c = ControllerConfig::from_toml(&format!(
        r#"{BASE}
[fleet]
inventory = "vultr"
os_id = 2284
controller_ssh_keys = ["ssh-ed25519 AAAA controller-ewr"]

[[fleet.metros]]
id = "ams"
name = "Amsterdam"
continent = "Europe"

[[fleet.metros]]
id = "xyz1"
name = "Private site"
continent = "Asia"
latitude = 1.29
longitude = 103.85
plan = "vc2-1c-1gb"
"#
    ))
    .unwrap();

    assert!(c.probes.is_empty());
    assert!(c.fleet.is_active());
    assert_eq!(c.fleet.tag, "pingmesh");
    assert_eq!(c.fleet.ssh_user, "root");
    assert_eq!(c.fleet.agent_tcp_port, 7070);
    assert_eq!(c.fleet.agent_udp_port, 7071);
    assert_eq!(c.fleet.vultr.api_url, "https://api.vultr.com/v2");
    assert_eq!(c.fleet.vultr.api_key, None);
    assert_eq!(c.fleet.metros[0].plan, None);
    assert_eq!(c.fleet.metros[1].plan.as_deref(), Some("vc2-1c-1gb"));
    assert_eq!(c.fleet.metros[1].latitude, Some(1.29));
}

#[test]
fn an_empty_continent_is_refused_for_probes_and_fleet_metros() {
    // Omit continent instead of writing an empty one, so the API's null
    // grouping cannot disagree with the config.
    for continent in ["", "   "] {
        let err = ControllerConfig::from_toml(&format!(
            "{BASE}\n[[probes]]\nmetro = \"ams\"\naddress = \"root@10.0.0.1\"\ncontinent = \"{continent}\"\n"
        ))
        .unwrap_err();
        assert!(err.to_string().contains("continent is empty"), "{err}");

        let err = ControllerConfig::from_toml(&format!(
            "{BASE}\n[fleet]\ninventory = \"vultr\"\nos_id = 1\ncontroller_ssh_keys = [\"ssh-ed25519 AAAA c\"]\n\n\
             [[fleet.metros]]\nid = \"ams\"\nname = \"Amsterdam\"\ncontinent = \"{continent}\"\n"
        ))
        .unwrap_err();
        assert!(err.to_string().contains("empty continent"), "{err}");
    }
}

#[test]
fn a_fleet_needs_an_os_image_and_controller_keys_and_unique_metros() {
    let metro = "[[fleet.metros]]\nid = \"ams\"\nname = \"Amsterdam\"\ncontinent = \"Europe\"\n";
    let keys = "controller_ssh_keys = [\"ssh-ed25519 AAAA c\"]\n";
    for (toml, why) in [
        (
            format!("[fleet]\ninventory = \"vultr\"\n{keys}\n{metro}"),
            "os_id",
        ),
        (
            format!("[fleet]\ninventory = \"vultr\"\nos_id = 1\n\n{metro}"),
            "controller_ssh_keys",
        ),
        (
            format!("[fleet]\ninventory = \"vultr\"\nos_id = 1\n{keys}\n{metro}\n{metro}"),
            "twice",
        ),
    ] {
        let err = ControllerConfig::from_toml(&format!("{BASE}\n{toml}")).unwrap_err();
        assert!(err.to_string().contains(why), "{err}");
    }
    // The API key never shows in debug output.
    let c = ControllerConfig::from_toml(&format!(
        "{BASE}\n[fleet.vultr]\napi_key = \"secret-value\"\n"
    ))
    .unwrap();
    assert!(!format!("{c:?}").contains("secret-value"));
}

#[test]
fn the_fleet_section_takes_the_controllers_addresses_and_names_the_firewall_group() {
    let fleet = |extra: &str| {
        format!(
            "{BASE}\n[fleet]\ninventory = \"vultr\"\nos_id = 1\ncontroller_ssh_keys = [\"ssh-ed25519 AAAA c\"]\n{extra}\n\
             [[fleet.metros]]\nid = \"ams\"\nname = \"Amsterdam\"\ncontinent = \"Europe\"\n"
        )
    };
    let c = ControllerConfig::from_toml(&fleet(
        "controller_ips = [\"203.0.113.10\", \"2001:db8:a::10\"]\nfirewall_group = \"probes\"",
    ))
    .unwrap();
    assert_eq!(
        c.fleet.controller_ips,
        [
            "203.0.113.10".parse::<std::net::IpAddr>().unwrap(),
            "2001:db8:a::10".parse().unwrap()
        ]
    );
    assert_eq!(c.fleet.firewall_group, "probes");

    // Defaults: no addresses (the group is not managed), the group "pingmesh".
    let c = ControllerConfig::from_toml(&fleet("")).unwrap();
    assert!(c.fleet.controller_ips.is_empty());
    assert_eq!(c.fleet.firewall_group, "pingmesh");

    // An address that is not an IP address is rejected.
    assert!(ControllerConfig::from_toml(&fleet("controller_ips = [\"ewr.example.com\"]")).is_err());
}

#[test]
fn the_fleet_section_chooses_the_firewall_and_takes_admin_ranges() {
    let fleet = |extra: &str, metros: bool| {
        format!(
            "{BASE}\n[fleet]\nos_id = 1\ncontroller_ssh_keys = [\"ssh-ed25519 AAAA c\"]\n{extra}\n{}",
            if metros {
                "inventory = \"vultr\"\n[[fleet.metros]]\nid = \"ams\"\nname = \"Amsterdam\"\ncontinent = \"Europe\"\n"
            } else {
                ""
            }
        )
    };
    use pingmesh_controller::config::FirewallMode;

    // Default: the host firewall, no admin ranges.
    let c = ControllerConfig::from_toml(&fleet("", true)).unwrap();
    assert_eq!(c.fleet.firewall, FirewallMode::Host);
    assert!(c.fleet.admin_cidrs.is_empty());

    let c = ControllerConfig::from_toml(&fleet(
        "firewall = \"vultr\"\nadmin_cidrs = [\"192.0.2.7/24\", \"2001:db8:ad::/48\", \"198.51.100.9\"]",
        true,
    ))
    .unwrap();
    assert_eq!(c.fleet.firewall, FirewallMode::Vultr);
    // Bits past the prefix are dropped; a bare address is just itself.
    assert_eq!(
        c.fleet
            .admin_cidrs
            .iter()
            .map(|r| r.to_string())
            .collect::<Vec<_>>(),
        ["192.0.2.0/24", "2001:db8:ad::/48", "198.51.100.9/32"]
    );
    let c = ControllerConfig::from_toml(&fleet("firewall = \"none\"", false)).unwrap();
    assert_eq!(c.fleet.firewall, FirewallMode::None);

    // The Firewall Group needs the Vultr Inventory.
    let err = ControllerConfig::from_toml(&fleet("firewall = \"vultr\"", false)).unwrap_err();
    assert!(format!("{err:#}").contains("vultr"), "{err:#}");
    // Unknown mechanisms and malformed ranges are rejected.
    assert!(ControllerConfig::from_toml(&fleet("firewall = \"iptables\"", true)).is_err());
    for bad in [
        "10.0.0.0/33",
        "2001:db8::/129",
        "example.com/24",
        "10.0.0.0/x",
    ] {
        assert!(
            ControllerConfig::from_toml(&fleet(&format!("admin_cidrs = [\"{bad}\"]"), true))
                .is_err(),
            "{bad} accepted"
        );
    }
}

#[test]
fn the_inventory_is_a_csv_file_by_default_and_needs_no_vultr_keys() {
    use pingmesh_controller::config::InventorySource;

    // No [fleet] at all: the CSV Inventory at its default path.
    let c = ControllerConfig::from_toml(BASE).unwrap();
    assert_eq!(c.fleet.inventory, InventorySource::Csv);
    assert_eq!(
        c.fleet.inventory_csv,
        std::path::Path::new("/etc/pingmesh/inventory.csv")
    );
    assert!(c.fleet.is_active());

    // Its own path; no OS image, no Controller keys, no API key needed.
    let c = ControllerConfig::from_toml(&format!(
        "{BASE}\n[fleet]\ninventory = \"csv\"\ninventory_csv = \"/srv/pingmesh/probes.csv\"\n"
    ))
    .unwrap();
    assert_eq!(
        c.fleet.inventory_csv,
        std::path::Path::new("/srv/pingmesh/probes.csv")
    );

    // The Vultr Inventory is opt-in.
    let c =
        ControllerConfig::from_toml(&format!("{BASE}\n[fleet]\ninventory = \"vultr\"\n")).unwrap();
    assert_eq!(c.fleet.inventory, InventorySource::Vultr);

    // Metros for the API with the CSV Inventory: refused, saying why.
    let err = ControllerConfig::from_toml(&format!(
        "{BASE}\n[fleet]\nos_id = 1\ncontroller_ssh_keys = [\"ssh-ed25519 AAAA c\"]\n\n\
         [[fleet.metros]]\nid = \"ams\"\nname = \"Amsterdam\"\ncontinent = \"Europe\"\n"
    ))
    .unwrap_err();
    assert!(
        err.to_string().contains("fleet.inventory = \"vultr\""),
        "{err}"
    );
    // Only the two sources exist.
    assert!(
        ControllerConfig::from_toml(&format!("{BASE}\n[fleet]\ninventory = \"api\"\n")).is_err()
    );
}

#[test]
fn traces_default_on_with_a_six_hour_baseline_and_each_key_can_be_set_alone() {
    let d = ControllerConfig::from_toml(BASE).unwrap().traces;
    assert!(d.enabled);
    assert_eq!(
        (
            d.count,
            d.periodic_hours,
            d.min_interval_secs,
            d.max_per_probe,
            d.max_in_fleet
        ),
        (10, 6, 600, 2, 20)
    );
    let c =
        ControllerConfig::from_toml(&format!("{BASE}\n[traces]\nperiodic_hours = 0\n")).unwrap();
    assert_eq!(c.traces.periodic_hours, 0);
    assert_eq!(c.traces.count, 10, "the other keys keep their defaults");
    assert!(ControllerConfig::from_toml(&format!("{BASE}\n[traces]\nperiodic_hour = 3\n")).is_err());
    assert_eq!(d.early_enabled, pingmesh_controller::config::EarlyEnabled::Off);
    let all = ControllerConfig::from_toml(&format!("{BASE}\n[traces]\nearly_enabled = \"all\"\n")).unwrap();
    assert_eq!(all.traces.early_enabled, pingmesh_controller::config::EarlyEnabled::All);
    let list = ControllerConfig::from_toml(&format!("{BASE}\n[traces]\nearly_enabled = [\"fra\", \"ams\"]\n")).unwrap();
    assert_eq!(list.traces.early_enabled, pingmesh_controller::config::EarlyEnabled::Metros(vec!["fra".into(), "ams".into()]));
    assert!(ControllerConfig::from_toml(&format!("{BASE}\n[traces]\nearly_enabled = []\n")).is_err());
    assert!(ControllerConfig::from_toml(&format!("{BASE}\n[traces]\nearly_enabled = [\"\"]\n")).is_err());
    assert!(ControllerConfig::from_toml(&format!("{BASE}\n[traces]\nearly_enabled = \"bogus\"\n")).is_err());
}

#[test]
fn alerts_protocols_default_to_tcp_and_stamp_and_may_name_one() {
    use pingmesh_export::Protocol;

    let probes = "\n[[probes]]\nmetro = \"ams\"\naddress = \"root@10.0.0.1\"\n";
    let c = ControllerConfig::from_toml(&format!("{BASE}{probes}")).unwrap();
    assert_eq!(c.alerts.protocols, [Protocol::Tcp, Protocol::Stamp]);

    let c = ControllerConfig::from_toml(&format!(
        "{BASE}\n[alerts]\nprotocols = [\"tcp\", \"stamp\"]\n{probes}"
    ))
    .unwrap();
    assert_eq!(c.alerts.protocols, [Protocol::Tcp, Protocol::Stamp]);
}

#[test]
fn alerts_protocols_refuse_a_protocol_nobody_knows() {
    let err = ControllerConfig::from_toml(&format!(
        "{BASE}\n[alerts]\nprotocols = [\"tcp\", \"sctp\"]\n\n[[probes]]\nmetro = \"ams\"\naddress = \"root@10.0.0.1\"\n"
    ))
    .unwrap_err();
    let err = format!("{err:#}");
    assert!(err.contains("unknown protocol \"sctp\""), "{err}");
    assert!(err.contains("tcp, icmp, payload, stamp"), "{err}");
}

#[test]
fn the_triage_day_range_defaults_to_a_five_window_gap_and_twenty_episodes() {
    let d = ControllerConfig::from_toml(BASE).unwrap().triage;
    assert_eq!(
        (
            d.episode_gap_windows,
            d.episode_limit,
            d.unreachable_weight,
            d.red_weight,
            d.yellow_weight
        ),
        (5, 20, 10, 4, 1)
    );
    let c = ControllerConfig::from_toml(&format!("{BASE}\n[triage]\nepisode_limit = 5\n")).unwrap();
    assert_eq!(c.triage.episode_limit, 5);
    assert_eq!(
        c.triage.episode_gap_windows, 5,
        "the other keys keep their defaults"
    );
    // A gap or a limit of zero would mean no Episodes at all.
    for bad in ["episode_gap_windows = 0", "episode_limit = 0", "gap = 3"] {
        assert!(
            ControllerConfig::from_toml(&format!("{BASE}\n[triage]\n{bad}\n")).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn the_stale_weight_defaults_to_two_and_can_be_set_on_its_own() {
    let d = ControllerConfig::from_toml(BASE).unwrap().triage;
    assert_eq!(d.stale_weight, 2);
    let c = ControllerConfig::from_toml(&format!("{BASE}\n[triage]\nstale_weight = 7\n")).unwrap();
    assert_eq!(c.triage.stale_weight, 7);
    assert_eq!(
        (
            c.triage.unreachable_weight,
            c.triage.red_weight,
            c.triage.yellow_weight
        ),
        (10, 4, 1),
        "the other weights keep their defaults"
    );
}

#[test]
fn http_allowed_hosts_are_optional_and_must_be_bare_host_names() {
    let probes = "\n[[probes]]\nmetro = \"ams\"\naddress = \"root@10.0.0.1\"\n";
    let c = ControllerConfig::from_toml(&format!(
        "[http]\nbind = \"127.0.0.1:8080\"\nallowed_hosts = [\"pingmesh.example.net\", \"ui.internal\"]\n[clickhouse]\nurl = \"http://127.0.0.1:8123\"\ndatabase = \"pingmesh\"\n{probes}"
    ))
    .unwrap();
    assert_eq!(
        c.http.allowed_hosts,
        ["pingmesh.example.net", "ui.internal"]
    );

    let default = ControllerConfig::from_toml(&format!("{BASE}{probes}")).unwrap();
    assert!(default.http.allowed_hosts.is_empty());

    for bad in ["\"\"", "\"http://x\"", "\"x:8080\"", "\"x/y\"", "\"a b\""] {
        let err = ControllerConfig::from_toml(&format!(
            "[http]\nbind = \"127.0.0.1:8080\"\nallowed_hosts = [{bad}]\n[clickhouse]\nurl = \"http://127.0.0.1:8123\"\ndatabase = \"pingmesh\"\n{probes}"
        ));
        assert!(err.is_err(), "{bad} was accepted");
    }
}

#[test]
fn config_pull_is_off_until_a_bind_is_configured_and_validates_as_a_group() {
    let key = "ab".repeat(32);
    let probes = "\n[[probes]]\nmetro = \"ams\"\naddress = \"a\"\n";
    let base = ControllerConfig::from_toml(&format!("{BASE}{probes}")).unwrap();
    assert!(!base.config_pull.is_enabled());

    // Any config_pull file without bind is refused rather than silently ignored.
    let err = ControllerConfig::from_toml(&format!(
        "{BASE}\n[config_pull]\nstorage_dir = \"/tmp/cfg\"\n{probes}"
    ))
    .unwrap_err();
    assert!(err.to_string().contains("set bind to enable"), "{err}");

    let full = format!(
        r#"primary = true
{BASE}
[config_pull]
bind = "127.0.0.1:8443"
storage_dir = "/tmp/cfg"
tls_cert = "/tmp/cert.pem"
tls_key = "/tmp/key.pem"
tokens_dir = "/tmp/tokens"
signing_key_file = "/tmp/seed"
signing_key_id = "ewr-2026"
author = "ewr"

[config_pull.trusted_keys]
"ewr-2026" = "{key}"
{probes}"#
    );
    let c = ControllerConfig::from_toml(&full).unwrap();
    assert!(c.config_pull.is_enabled());
    assert_eq!(c.config_pull.trusted_keys.len(), 1);

    // A signing key on a Secondary would allow a silent fork.
    let secondary = full.replace("primary = true\n", "");
    let err = ControllerConfig::from_toml(&secondary).unwrap_err();
    assert!(err.to_string().contains("only the Primary"), "{err}");

    // A key id missing from trusted_keys is refused.
    let missing_key = full.replace(
        r#"signing_key_id = "ewr-2026""#,
        r#"signing_key_id = "other""#,
    );
    let err = ControllerConfig::from_toml(&missing_key).unwrap_err();
    assert!(err.to_string().contains("not in trusted_keys"), "{err}");

    // Malformed / wrong-length public keys are refused.
    let bad_key = full.replace(&key, "abcd");
    let err = ControllerConfig::from_toml(&bad_key).unwrap_err();
    assert!(err.to_string().contains("32-byte"), "{err}");
}

// ---------------------------------------------------------------- issue #69 lifecycle config

const LIFECYCLE_KEYS: &[&str] = &[
    "triage.day_timeout_ms",
    "triage.every_pair_timeout_ms",
    "http.read_timeout_ms",
    "http.slow_request_ms",
    "http.cancel_grace_ms",
    "clickhouse.connect_timeout_ms",
    "clickhouse.read_timeout_ms",
    "clickhouse.write_timeout_ms",
    "clickhouse.ddl_timeout_ms",
    "clickhouse.migration_timeout_ms",
    "clickhouse.slow_query_ms",
    "clickhouse.cancel_timeout_ms",
];

/// Build a v0.16.2-style config with optional extra keys appended to one
/// of `[http]`, `[clickhouse]` or `[triage]` (without repeating a table).
fn config_with(section: &str, extra: &str) -> String {
    let mut text = String::new();
    text.push_str("[http]\nbind = \"127.0.0.1:8080\"\n");
    if section == "http" {
        text.push_str(extra);
        text.push('\n');
    }
    text.push_str("[clickhouse]\nurl = \"http://127.0.0.1:8123\"\ndatabase = \"pingmesh\"\n");
    if section == "clickhouse" {
        text.push_str(extra);
        text.push('\n');
    }
    if section == "triage" {
        text.push_str("[triage]\n");
        text.push_str(extra);
        text.push('\n');
    }
    if section == "extra" {
        text.push_str(extra);
        text.push('\n');
    }
    text.push_str("[[probes]]\nmetro = \"ams\"\naddress = \"root@10.0.0.1\"\n");
    text
}

#[test]
fn lifecycle_budgets_default_to_the_0a_contract() {
    let c = ControllerConfig::from_toml(&config_with("clickhouse", "")).unwrap();
    assert_eq!(c.triage.day_timeout_ms, 25_000);
    assert_eq!(c.triage.every_pair_timeout_ms, 60_000);
    assert_eq!(c.http.read_timeout_ms, 30_000);
    assert_eq!(c.http.slow_request_ms, 5_000);
    assert_eq!(c.http.cancel_grace_ms, 250);
    let ch = &c.clickhouse;
    assert_eq!(ch.connect_timeout_ms, 2_000);
    assert_eq!(ch.read_timeout_ms, 120_000);
    assert_eq!(ch.write_timeout_ms, 120_000);
    assert_eq!(ch.ddl_timeout_ms, 300_000);
    assert_eq!(ch.migration_timeout_ms, 21_600_000);
    assert_eq!(ch.slow_query_ms, 1_000);
    assert_eq!(ch.cancel_timeout_ms, 2_000);
    // The hard deadline is above the measured <=10 s target, the every-pair
    // oracle has its own longer diagnostic budget, and migration is distinct
    // from write/DDL with a finite 6-hour default.
    assert!(ch.migration_timeout_ms > ch.ddl_timeout_ms && ch.ddl_timeout_ms > ch.write_timeout_ms);
    assert_eq!(ch.migration_timeout_ms, 6 * 60 * 60 * 1000);
    assert!(c.triage.every_pair_timeout_ms > c.triage.day_timeout_ms);
}

#[test]
fn lifecycle_zero_and_unsafe_budgets_are_rejected() {
    let bad = [
        ("triage", "day_timeout_ms = 0", "day_timeout_ms"),
        (
            "triage",
            "every_pair_timeout_ms = 0",
            "every_pair_timeout_ms",
        ),
        ("http", "read_timeout_ms = 0", "read_timeout_ms"),
        ("http", "slow_request_ms = 0", "slow_request_ms"),
        ("http", "cancel_grace_ms = 0", "cancel_grace_ms"),
        ("clickhouse", "connect_timeout_ms = 0", "connect_timeout_ms"),
        ("clickhouse", "read_timeout_ms = 0", "read_timeout_ms"),
        ("clickhouse", "write_timeout_ms = 0", "write_timeout_ms"),
        ("clickhouse", "ddl_timeout_ms = 0", "ddl_timeout_ms"),
        (
            "clickhouse",
            "migration_timeout_ms = 0",
            "migration_timeout_ms",
        ),
        ("clickhouse", "slow_query_ms = 0", "slow_query_ms"),
        ("clickhouse", "cancel_timeout_ms = 0", "cancel_timeout_ms"),
    ];
    for (section, kv, needle) in bad {
        let text = config_with(section, kv);
        let err = ControllerConfig::from_toml(&text).unwrap_err().to_string();
        assert!(err.contains(needle), "{kv}: {err}");
    }
    for (section, kv) in [
        ("triage", "day_timeout_ms = -1"),
        ("http", "read_timeout_ms = -1"),
        ("clickhouse", "migration_timeout_ms = -1"),
    ] {
        assert!(
            ControllerConfig::from_toml(&config_with(section, kv)).is_err(),
            "accepted negative budget: {kv}"
        );
    }
}

#[test]
fn lifecycle_rollback_key_list_matches_every_new_key_and_unknown_fields_stay_rejected() {
    let c = ControllerConfig::from_toml(&config_with("", "")).unwrap();
    let value = toml::Value::try_from(&c).unwrap();
    let mut actual: Vec<String> = Vec::new();
    for table in ["triage", "http", "clickhouse"] {
        let section = value
            .get(table)
            .and_then(|v| v.as_table())
            .unwrap_or_else(|| panic!("missing {table} section"));
        for key in section.keys() {
            actual.push(format!("{table}.{key}"));
        }
    }
    let old_keys: Vec<&str> = vec![
        "triage.episode_gap_windows",
        "triage.episode_limit",
        "triage.unreachable_weight",
        "triage.red_weight",
        "triage.yellow_weight",
        "triage.stale_weight",
        "http.bind",
        "http.allowed_hosts",
        "http.server_timing",
        "clickhouse.url",
        "clickhouse.database",
        "clickhouse.user",
        "clickhouse.password",
    ];
    let mut new_keys: Vec<String> = actual
        .into_iter()
        .filter(|k| !old_keys.contains(&k.as_str()))
        .collect();
    new_keys.sort();
    let mut expected: Vec<String> = LIFECYCLE_KEYS.iter().map(|k| k.to_string()).collect();
    expected.sort();
    assert_eq!(
        new_keys, expected,
        "every new lifecycle config key must be listed for rollback removal"
    );
    assert_eq!(expected.len(), 12);

    // deny_unknown_fields is unchanged for all three sections.
    for (section, kv) in [
        ("triage", "bogus_key = 1"),
        ("http", "bogus_key = 1"),
        ("clickhouse", "bogus_key = 1"),
    ] {
        let text = config_with(section, kv);
        assert!(
            ControllerConfig::from_toml(&text).is_err(),
            "unknown field accepted:\n{kv}"
        );
    }
}

#[test]
fn lifecycle_config_with_one_new_key_at_a_time_parses() {
    let cases: &[(&str, &str)] = &[
        ("triage", "day_timeout_ms = 20000"),
        ("triage", "every_pair_timeout_ms = 55000"),
        ("http", "read_timeout_ms = 25000"),
        ("http", "slow_request_ms = 4000"),
        ("http", "cancel_grace_ms = 200"),
        ("clickhouse", "connect_timeout_ms = 1500"),
        ("clickhouse", "read_timeout_ms = 110000"),
        ("clickhouse", "write_timeout_ms = 110000"),
        ("clickhouse", "ddl_timeout_ms = 250000"),
        ("clickhouse", "migration_timeout_ms = 10800000"),
        ("clickhouse", "slow_query_ms = 900"),
        ("clickhouse", "cancel_timeout_ms = 1500"),
    ];
    assert_eq!(cases.len(), 12);
    for (section, kv) in cases {
        ControllerConfig::from_toml(&config_with(section, kv))
            .unwrap_or_else(|e| panic!("{section}.{kv} rejected: {e}"));
    }
}

#[test]
fn v0_16_2_style_config_without_new_keys_parses_with_defaults() {
    // Venue config using only v0.16.2 keys: the new optional tables/keys are
    // absent and every default applies.
    let c = ControllerConfig::from_toml(
        r#"
[http]
bind = "127.0.0.1:8080"
[clickhouse]
url = "http://127.0.0.1:8123"
database = "pingmesh"
[[probes]]
metro = "ams"
address = "root@10.0.0.1"
"#,
    )
    .unwrap();
    assert_eq!(c.triage.day_timeout_ms, 25_000);
    assert_eq!(c.clickhouse.migration_timeout_ms, 21_600_000);
    assert_eq!(c.http.cancel_grace_ms, 250);
}
