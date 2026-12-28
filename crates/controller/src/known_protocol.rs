//! Protocol names that come from a person (a URL, the config file), not
//! from an Agent. The export reads a name it does not know as
//! [`Protocol::Unknown`] so that a protocol added later is not a format bump;
//! here an unknown name is a mistake to report, never a view to show.

use pingmesh_export::Protocol;
use serde::de::{Deserialize, Deserializer, Error};

fn known<E: Error>(p: Protocol, name: &str) -> Result<Protocol, E> {
    if p.is_known() {
        Ok(p)
    } else {
        let known: Vec<&str> = Protocol::KNOWN.iter().map(|p| p.as_str()).collect();
        Err(E::custom(format!(
            "unknown protocol {name:?}: one of {}",
            known.join(", ")
        )))
    }
}

/// For `#[serde(default, deserialize_with = ...)]` on an optional protocol.
pub(crate) fn option<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Protocol>, D::Error> {
    // `Protocol` forgets the name it was given, so read it as text first.
    let Some(name) = Option::<String>::deserialize(d)? else {
        return Ok(None);
    };
    let p = Protocol::deserialize(serde::de::value::StrDeserializer::<D::Error>::new(&name))?;
    known(p, &name).map(Some)
}

/// For a list of protocols.
pub(crate) fn list<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Protocol>, D::Error> {
    Vec::<String>::deserialize(d)?
        .iter()
        .map(|name| {
            let p =
                Protocol::deserialize(serde::de::value::StrDeserializer::<D::Error>::new(name))?;
            known(p, name)
        })
        .collect()
}
