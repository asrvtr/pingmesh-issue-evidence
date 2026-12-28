//! Loads upstream's interoperability vectors (`src/vendored/fixtures/interop/`).

use serde_json::Value;

const REQUESTS: &str = include_str!("../vendored/fixtures/interop/requests.json");
const REPLIES: &str = include_str!("../vendored/fixtures/interop/replies.json");

pub(super) fn hex(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2), "odd-length hex");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex digit"))
        .collect()
}

/// One entry of `requests.json`: two packets a Session-Sender put on the wire.
pub(super) struct RequestVector {
    pub id: String,
    pub auth: bool,
    pub sender_clock: String,
    pub ssid: u16,
    /// First packet of the burst, followed by RFC 8972 TLVs.
    pub burst: Vec<u8>,
    /// Second packet, ending in an HMAC TLV.
    pub ordinary: Vec<u8>,
}

pub(super) fn requests() -> Vec<RequestVector> {
    let doc: Value = serde_json::from_str(REQUESTS).unwrap();
    doc["vectors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| RequestVector {
            id: v["id"].as_str().unwrap().to_owned(),
            auth: v["auth"].as_bool().unwrap(),
            sender_clock: v["sender_clock"].as_str().unwrap().to_owned(),
            ssid: v["ssid"].as_u64().unwrap().try_into().unwrap(),
            burst: hex(v["burst_hex"].as_str().unwrap()),
            ordinary: hex(v["ordinary_hex"].as_str().unwrap()),
        })
        .collect()
}

/// One reflected packet from `replies.json`, with the case it was observed in.
pub(super) struct ReplyVector {
    /// Id of the request vector this case answers.
    pub vector: String,
    pub reflector_clock: String,
    pub stateful: bool,
    pub index: usize,
    pub bytes: Vec<u8>,
}

pub(super) fn replies() -> Vec<ReplyVector> {
    let doc: Value = serde_json::from_str(REPLIES).unwrap();
    let mut out = Vec::new();
    for case in doc["cases"].as_array().unwrap() {
        for (index, reply) in case["replies"].as_array().unwrap().iter().enumerate() {
            assert_eq!(reply["direction"], "rx");
            out.push(ReplyVector {
                vector: case["vector"].as_str().unwrap().to_owned(),
                reflector_clock: case["reflector_clock"].as_str().unwrap().to_owned(),
                stateful: case["stateful"].as_bool().unwrap(),
                index,
                bytes: hex(reply["hex"].as_str().unwrap()),
            });
        }
    }
    out
}
