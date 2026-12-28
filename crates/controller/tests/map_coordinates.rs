//! Map coordinates (ticket 17): the seed command fills them for every
//! public region from the table the Controller ships, and a site added by
//! hand must give its own.

mod support;

use pingmesh_controller::config::ControllerConfig;
use support::cloud::StubCloud;

const CONFIG_HEAD: &str = "[http]\nbind = \"127.0.0.1:8080\"\n\n\
    [clickhouse]\nurl = \"http://127.0.0.1:8123\"\ndatabase = \"pingmesh\"\n\n";

/// A [fleet] section with the given Metro entries (raw TOML).
fn fleet_with(metros: &str) -> String {
    format!(
        "{CONFIG_HEAD}[fleet]\ninventory = \"vultr\"\nos_id = 2284\ncontroller_ssh_keys = [\"ssh-ed25519 AAAA c\"]\n\n{metros}"
    )
}

/// Every public region of the live Vultr API (captured 2026-12, 33 regions).
fn live_regions() -> StubCloud {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/vultr/regions-all.json"
    ))
    .unwrap();
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    let mut cloud = StubCloud::new();
    for r in v["regions"].as_array().unwrap() {
        cloud = cloud.region(
            r["id"].as_str().unwrap(),
            r["city"].as_str().unwrap(),
            r["continent"].as_str().unwrap(),
        );
    }
    cloud
}

#[tokio::test]
async fn the_seed_command_gives_every_public_region_coordinates_on_its_own_continent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("controller.toml");
    std::fs::write(&path, fleet_with("")).unwrap();

    let n = pingmesh_controller::fleet::seed_metros_file(&live_regions(), &path)
        .await
        .unwrap();

    assert_eq!(n, 33);
    // The seeded file is a valid config: every Metro has a position.
    let config = ControllerConfig::load(&path).unwrap();
    let at = |id: &str| {
        let m = config.fleet.metros.iter().find(|m| m.id == id).unwrap();
        (m.latitude.unwrap(), m.longitude.unwrap())
    };
    // Hand-checked cities (degrees north and east, to a hundredth).
    for (id, lat, lon) in [
        ("ams", 52.37, 4.90),
        ("syd", -33.87, 151.21),
        ("sao", -23.55, -46.63),
        ("hnl", 21.31, -157.86),
        ("jnb", -26.20, 28.05),
    ] {
        let (la, lo) = at(id);
        assert!(
            (la - lat).abs() < 0.01 && (lo - lon).abs() < 0.01,
            "{id}: ({la}, {lo}), expected about ({lat}, {lon})"
        );
    }
    // Every region sits in a box around its continent, which catches a
    // swapped or sign-flipped coordinate; and no two share a position.
    /// (continent, (min, max latitude), (min, max longitude))
    type Box6 = (&'static str, (f64, f64), (f64, f64));
    let boxes: [Box6; 6] = [
        ("Europe", (35.0, 72.0), (-12.0, 45.0)),
        ("Asia", (-10.0, 60.0), (25.0, 150.0)),
        ("North America", (15.0, 72.0), (-170.0, -50.0)),
        ("South America", (-56.0, 13.0), (-82.0, -34.0)),
        ("Africa", (-35.0, 37.0), (-20.0, 52.0)),
        ("Australia", (-45.0, -10.0), (110.0, 155.0)),
    ];
    let mut seen = Vec::new();
    for m in &config.fleet.metros {
        let (lat, lon) = (m.latitude.unwrap(), m.longitude.unwrap());
        let (_, (la0, la1), (lo0, lo1)) = boxes
            .iter()
            .find(|(c, ..)| *c == m.continent)
            .unwrap_or_else(|| panic!("{}: continent {}", m.id, m.continent));
        assert!(
            (*la0..=*la1).contains(&lat) && (*lo0..=*lo1).contains(&lon),
            "{} ({}) at ({lat}, {lon}) is outside its continent's box",
            m.id,
            m.continent
        );
        assert!(!seen.contains(&(lat.to_bits(), lon.to_bits())), "{}", m.id);
        seen.push((lat.to_bits(), lon.to_bits()));
    }
}

#[test]
fn a_public_region_needs_no_coordinates_in_the_config_and_its_own_win_if_given() {
    let c = ControllerConfig::from_toml(&fleet_with(
        "[[fleet.metros]]\nid = \"ams\"\nname = \"Amsterdam\"\ncontinent = \"Europe\"\n\n\
         [[fleet.metros]]\nid = \"fra\"\nname = \"Frankfurt\"\ncontinent = \"Europe\"\n\
         latitude = 50.0\nlongitude = 8.5\n",
    ))
    .unwrap();

    use pingmesh_controller::coordinates::position_of;
    assert_eq!(position_of(&c.fleet.metros[0]), Some((52.3676, 4.9041)));
    assert_eq!(position_of(&c.fleet.metros[1]), Some((50.0, 8.5)));
}

#[test]
fn a_manually_added_metro_without_coordinates_is_refused_with_a_clear_error() {
    let err = ControllerConfig::from_toml(&fleet_with(
        "[[fleet.metros]]\nid = \"ams\"\nname = \"Amsterdam\"\ncontinent = \"Europe\"\n\n\
         [[fleet.metros]]\nid = \"xyz1\"\nname = \"Private site\"\ncontinent = \"Asia\"\n",
    ))
    .unwrap_err()
    .to_string();

    assert!(err.contains("xyz1"), "{err}");
    assert!(
        err.contains("latitude") && err.contains("longitude"),
        "{err}"
    );

    // The same site with its coordinates is fine.
    ControllerConfig::from_toml(&fleet_with(
        "[[fleet.metros]]\nid = \"xyz1\"\nname = \"Private site\"\ncontinent = \"Asia\"\n\
         latitude = 1.29\nlongitude = 103.85\n",
    ))
    .unwrap();
}

#[test]
fn coordinates_must_come_in_pairs_and_be_on_the_globe() {
    for (entry, why) in [
        ("latitude = 1.29\n", "only one"),
        ("longitude = 103.85\n", "only one"),
        ("latitude = 91.0\nlongitude = 10.0\n", "out of range"),
        ("latitude = 10.0\nlongitude = 181.0\n", "out of range"),
    ] {
        let err = ControllerConfig::from_toml(&fleet_with(&format!(
            "[[fleet.metros]]\nid = \"xyz1\"\nname = \"Site\"\ncontinent = \"Asia\"\n{entry}"
        )))
        .unwrap_err()
        .to_string();
        assert!(err.contains("xyz1") && err.contains(why), "{entry}: {err}");
    }
}

#[tokio::test]
async fn a_region_the_table_does_not_know_is_seeded_without_coordinates_and_then_refused() {
    // A region Vultr adds after this table was written: the seed does not
    // fail, but the config it writes will not load until the operator adds
    // the position, and says which Metro needs it.
    let cloud = StubCloud::new()
        .region("ams", "Amsterdam", "Europe")
        .region("zzz", "Newtown", "Asia");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("controller.toml");
    std::fs::write(&path, fleet_with("")).unwrap();

    let n = pingmesh_controller::fleet::seed_metros_file(&cloud, &path)
        .await
        .unwrap();

    assert_eq!(n, 2);
    let err = ControllerConfig::load(&path).unwrap_err().to_string();
    assert!(err.contains("zzz") && !err.contains("ams "), "{err}");
}
