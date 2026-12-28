//! Where the public regions are, for the Map.
//!
//! The Vultr API lists regions with a city and continent but no latitude or
//! longitude (spec, "Fleet and firewall reconciliation"), so the Controller
//! ships this table: the city each public region id is in, as
//! (latitude, longitude) in degrees, north and east positive, with the
//! API's city and continent (which the CSV Inventory uses for rows that
//! give none). The seed
//! command copies these values into `[[fleet.metros]]`, and a Metro that
//! has none of its own in the config falls back to this table.
//!
//! A site that is not a public region has no entry here and must give
//! `latitude` and `longitude` in its `[[fleet.metros]]` entry (the config
//! is refused without them, see [`crate::config::FleetConfig`]).
//!
//! The region ids are those of `GET https://api.vultr.com/v2/regions`
//! (33 regions when this was written); the positions are the cities'
//! well-known locations, not the data centres' street addresses.

use crate::config::MetroConfig;

/// (region id, city, continent, latitude, longitude), sorted by id. The
/// city and continent are the API's own (`GET /v2/regions`).
const PUBLIC_REGIONS: &[(&str, &str, &str, f64, f64)] = &[
    ("ams", "Amsterdam", "Europe", 52.3676, 4.9041),
    ("atl", "Atlanta", "North America", 33.7490, -84.3880),
    ("blr", "Bangalore", "Asia", 12.9716, 77.5946),
    ("bom", "Mumbai", "Asia", 19.0760, 72.8777),
    ("cdg", "Paris", "Europe", 48.8566, 2.3522),
    ("del", "Delhi NCR", "Asia", 28.6139, 77.2090),
    ("dfw", "Dallas", "North America", 32.7767, -96.7970),
    ("ewr", "New Jersey", "North America", 40.7357, -74.1724),
    ("fra", "Frankfurt", "Europe", 50.1109, 8.6821),
    ("hnl", "Honolulu", "North America", 21.3069, -157.8583),
    ("icn", "Seoul", "Asia", 37.5665, 126.9780),
    ("itm", "Osaka", "Asia", 34.6937, 135.5023),
    ("jnb", "Johannesburg", "Africa", -26.2041, 28.0473),
    ("lax", "Los Angeles", "North America", 34.0522, -118.2437),
    ("lhr", "London", "Europe", 51.5074, -0.1278),
    ("mad", "Madrid", "Europe", 40.4168, -3.7038),
    ("man", "Manchester", "Europe", 53.4808, -2.2426),
    ("mel", "Melbourne", "Australia", -37.8136, 144.9631),
    ("mex", "Mexico City", "North America", 19.4326, -99.1332),
    ("mia", "Miami", "North America", 25.7617, -80.1918),
    ("mxp", "Milan", "Europe", 45.4642, 9.1900),
    ("nrt", "Tokyo", "Asia", 35.6762, 139.6503),
    ("ord", "Chicago", "North America", 41.8781, -87.6298),
    ("sao", "São Paulo", "South America", -23.5505, -46.6333),
    ("scl", "Santiago", "South America", -33.4489, -70.6693),
    ("sea", "Seattle", "North America", 47.6062, -122.3321),
    ("sgp", "Singapore", "Asia", 1.3521, 103.8198),
    ("sjc", "Silicon Valley", "North America", 37.3382, -121.8863),
    ("sto", "Stockholm", "Europe", 59.3293, 18.0686),
    ("syd", "Sydney", "Australia", -33.8688, 151.2093),
    ("tlv", "Tel Aviv", "Asia", 32.0853, 34.7818),
    ("waw", "Warsaw", "Europe", 52.2297, 21.0122),
    ("yto", "Toronto", "North America", 43.6532, -79.3832),
];

/// (latitude, longitude) of a public region, if the shipped table has it.
pub fn public_region(id: &str) -> Option<(f64, f64)> {
    public_region_info(id).map(|r| (r.latitude, r.longitude))
}

/// A public region as the shipped table has it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PublicRegion {
    /// The API's city, e.g. "Amsterdam".
    pub name: &'static str,
    /// The API's continent, e.g. "Europe".
    pub continent: &'static str,
    pub latitude: f64,
    pub longitude: f64,
}

/// A public region's city, continent and position, if the shipped table
/// has it (the CSV Inventory falls back to these, see [`crate::inventory`]).
pub fn public_region_info(id: &str) -> Option<PublicRegion> {
    PUBLIC_REGIONS.iter().find(|(r, ..)| *r == id).map(
        |&(_, name, continent, latitude, longitude)| PublicRegion {
            name,
            continent,
            latitude,
            longitude,
        },
    )
}

/// Where a Metro is drawn: its own `latitude` and `longitude` from the
/// config if it has them, otherwise the shipped table's position for its id.
/// `None`: the Metro has no coordinates.
pub fn position_of(metro: &MetroConfig) -> Option<(f64, f64)> {
    match (metro.latitude, metro.longitude) {
        (Some(lat), Some(lon)) => Some((lat, lon)),
        _ => public_region(&metro.id),
    }
}

/// Checks a Metro's coordinates: both or neither of `latitude` and
/// `longitude`, within range, and some position from [`position_of`].
pub(crate) fn check(metro: &MetroConfig) -> anyhow::Result<()> {
    let id = &metro.id;
    match (metro.latitude, metro.longitude) {
        (Some(lat), Some(lon)) => anyhow::ensure!(
            lat.is_finite()
                && lon.is_finite()
                && (-90.0..=90.0).contains(&lat)
                && (-180.0..=180.0).contains(&lon),
            "fleet.metros: Metro {id} has coordinates out of range \
             (latitude {lat}, longitude {lon}): latitude is -90 to 90, longitude -180 to 180"
        ),
        (Some(_), None) | (None, Some(_)) => anyhow::bail!(
            "fleet.metros: Metro {id} gives only one of latitude and longitude; give both"
        ),
        (None, None) => anyhow::ensure!(
            public_region(id).is_some(),
            "fleet.metros: Metro {id} has no coordinates: it is not a public region the \
             Controller knows, so add `latitude` and `longitude` (degrees) to its \
             [[fleet.metros]] entry; the Map needs them"
        ),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_shipped_public_region_continent_is_in_the_canonical_display_order() {
        for &(id, _, continent, _, _) in PUBLIC_REGIONS {
            assert!(
                crate::order::CONTINENT_ORDER.contains(&continent),
                "public region {id} has continent {continent:?}, not in CONTINENT_ORDER"
            );
        }
    }
}
