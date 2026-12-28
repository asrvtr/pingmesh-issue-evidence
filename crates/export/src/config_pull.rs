//! Signed, versioned Agent config envelopes for the push-to-pull migration
//! (issue #36, ADR-0017).
//!
//! A Controller signs an [`AgentConfig`] into a [`ConfigEnvelope`] with an
//! Ed25519 key named by `key_id`. The envelope binds the config to one Probe
//! (`metro`), a monotonically increasing `generation`, the author Controller,
//! an issue time and the exact payload bytes' SHA-256. The Agent verifies the
//! signature, digest, identity, schema and monotonic generation before it
//! changes anything on disk.
//!
//! The payload is carried as a canonical JSON string, so changing whitespace,
//! field order or an unknown field cannot change what was signed without
//! changing the digest. Envelopes are capped in size before any JSON parsing.

use std::collections::BTreeMap;
use std::fmt;

use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};

use crate::AgentConfig;

/// Envelope schema version implemented by this build.
pub const CONFIG_ENVELOPE_SCHEMA_VERSION: u32 = 1;
/// Payload (AgentConfig JSON) schema version implemented by this build.
pub const CONFIG_FORMAT_VERSION: u32 = 1;
/// Hard cap on a whole envelope received over the network.
pub const MAX_CONFIG_ENVELOPE_BYTES: usize = 512 * 1024;
/// Hard cap on the signed AgentConfig JSON payload.
pub const MAX_CONFIG_PAYLOAD_BYTES: usize = 256 * 1024;
/// Domain separation for every signature this protocol makes.
const SIGNING_DOMAIN: &[u8] = b"pingmesh.agent-config.envelope.v1\0";

/// A signed Agent configuration for one Probe at one generation.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConfigEnvelope {
    /// Envelope schema version ([`CONFIG_ENVELOPE_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// AgentConfig payload format version ([`CONFIG_FORMAT_VERSION`]).
    pub format_version: u32,
    /// Target Probe identity (its Metro). A different Probe must refuse it.
    pub metro: String,
    /// Monotonic generation, starting at 1. An Agent only accepts a higher one.
    pub generation: u64,
    /// Controller identity that authored the generation, e.g. `"ewr"`.
    pub author: String,
    /// Unix seconds when the Primary issued this generation.
    pub issued_at: i64,
    /// Signing key identifier trusted by the Agent.
    pub key_id: String,
    /// Lowercase hex SHA-256 of `payload` UTF-8 bytes.
    pub payload_sha256: String,
    /// Canonical JSON text of the signed [`AgentConfig`].
    pub payload: String,
    /// Lowercase hex Ed25519 signature over the signing header.
    pub signature: String,
}

/// Why an envelope or payload was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigError {
    /// The body exceeded [`MAX_CONFIG_ENVELOPE_BYTES`].
    Oversize { bytes: usize, max: usize },
    /// The envelope was not valid JSON or did not match its schema.
    Malformed(String),
    /// The envelope schema version is not one this build reads.
    UnsupportedSchema(u32),
    /// The config payload format version is not one this build reads.
    UnsupportedFormat(u32),
    /// The envelope was signed for a different Probe.
    WrongProbe { expected: String, got: String },
    /// `key_id` is not in the Agent's trust set.
    UnknownKey(String),
    /// The Ed25519 signature did not verify.
    InvalidSignature,
    /// The payload bytes do not match `payload_sha256`.
    HashMismatch,
    /// The payload is not a valid AgentConfig, or exceeded its size cap.
    MalformedConfig(String),
    /// A field required by the protocol was empty or out of range.
    InvalidField(String),
    /// The envelope is older than the generation already accepted.
    StaleGeneration { got: u64, current: u64 },
    /// The same generation was already accepted with different content (a fork
    /// or replay attack).
    ForkedGeneration { generation: u64 },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Oversize { bytes, max } => {
                write!(f, "oversize config envelope: {bytes} bytes exceeds {max}")
            }
            Self::Malformed(e) => write!(f, "malformed config envelope: {e}"),
            Self::UnsupportedSchema(v) => {
                write!(f, "unsupported config envelope schema version {v}")
            }
            Self::UnsupportedFormat(v) => write!(f, "unsupported config format version {v}"),
            Self::WrongProbe { expected, got } => write!(
                f,
                "wrong Probe identity: envelope is for {got:?}, expected {expected:?}"
            ),
            Self::UnknownKey(id) => write!(f, "unknown config signing key {id:?}"),
            Self::InvalidSignature => f.write_str("invalid config signature"),
            Self::HashMismatch => f.write_str("config payload hash mismatch"),
            Self::MalformedConfig(e) => write!(f, "malformed config payload: {e}"),
            Self::InvalidField(e) => write!(f, "invalid config envelope field: {e}"),
            Self::StaleGeneration { got, current } => write!(
                f,
                "older config generation {got} refused: current generation is {current}"
            ),
            Self::ForkedGeneration { generation } => write!(
                f,
                "replayed or forked config generation {generation} with different content"
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

/// The metadata an Agent persists after accepting a generation. Used for
/// replay/rollback prevention independent of the active config file.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConfigSourceState {
    pub generation: u64,
    pub payload_sha256: String,
    pub key_id: String,
    pub author: String,
    pub issued_at: i64,
}

impl ConfigSourceState {
    pub fn from_envelope(envelope: &ConfigEnvelope) -> Self {
        Self {
            generation: envelope.generation,
            payload_sha256: envelope.payload_sha256.clone(),
            key_id: envelope.key_id.clone(),
            author: envelope.author.clone(),
            issued_at: envelope.issued_at,
        }
    }
}

/// The verified envelope and its parsed config.
#[derive(Clone, Debug, PartialEq)]
pub struct VerifiedConfig {
    pub envelope: ConfigEnvelope,
    pub config: AgentConfig,
}

/// What monotonic generation checking decided.
#[derive(Clone, Debug, PartialEq)]
pub enum GenerationDecision {
    /// Newer generation: apply it (subject to firewall safety).
    Apply(VerifiedConfig),
    /// Same generation and same payload as already accepted: no change.
    Unchanged(VerifiedConfig),
}

/// Signs Agent configs with one Ed25519 key.
pub struct ConfigSigner {
    key_id: String,
    key_pair: Ed25519KeyPair,
    seed: [u8; 32],
}

impl ConfigSigner {
    /// Builds a signer from a 32-byte Ed25519 seed.
    pub fn from_seed(key_id: impl Into<String>, seed: &[u8; 32]) -> Result<Self, ConfigError> {
        let key_id = key_id.into();
        if key_id.trim().is_empty() {
            return Err(ConfigError::InvalidField("key_id is empty".into()));
        }
        let key_pair = Ed25519KeyPair::from_seed_unchecked(seed)
            .map_err(|e| ConfigError::InvalidField(format!("signing seed: {e}")))?;
        Ok(Self {
            key_id,
            key_pair,
            seed: *seed,
        })
    }

    /// Generates a new random signing key.
    pub fn generate(key_id: impl Into<String>) -> Result<Self, ConfigError> {
        let rng = SystemRandom::new();
        let mut seed = [0u8; 32];
        rng.fill(&mut seed)
            .map_err(|_| ConfigError::InvalidField("generating signing key".into()))?;
        Self::from_seed(key_id, &seed)
    }

    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    /// Lowercase hex of the 32-byte Ed25519 public key.
    pub fn public_key_hex(&self) -> String {
        hex_encode(self.key_pair.public_key().as_ref())
    }

    /// The 32-byte seed in lowercase hex, for an operator key file.
    pub fn seed_hex(&self) -> String {
        hex_encode(&self.seed)
    }

    /// Signs `config` for `metro` at `generation`.
    pub fn sign(
        &self,
        metro: &str,
        generation: u64,
        author: &str,
        issued_at: i64,
        config: &AgentConfig,
    ) -> Result<ConfigEnvelope, ConfigError> {
        if metro.trim().is_empty() {
            return Err(ConfigError::InvalidField("metro is empty".into()));
        }
        if author.trim().is_empty() {
            return Err(ConfigError::InvalidField("author is empty".into()));
        }
        if generation == 0 {
            return Err(ConfigError::InvalidField(
                "generation must be at least 1".into(),
            ));
        }
        if issued_at <= 0 {
            return Err(ConfigError::InvalidField(
                "issued_at must be positive".into(),
            ));
        }
        if config.metro != metro {
            return Err(ConfigError::WrongProbe {
                expected: metro.to_string(),
                got: config.metro.clone(),
            });
        }
        let payload = serde_json::to_string(config)
            .map_err(|e| ConfigError::MalformedConfig(e.to_string()))?;
        if payload.len() > MAX_CONFIG_PAYLOAD_BYTES {
            return Err(ConfigError::MalformedConfig(format!(
                "payload is {} bytes, above the {MAX_CONFIG_PAYLOAD_BYTES} byte cap",
                payload.len()
            )));
        }
        let payload_sha256 = sha256_hex(payload.as_bytes());
        let header = signing_header(
            CONFIG_ENVELOPE_SCHEMA_VERSION,
            CONFIG_FORMAT_VERSION,
            metro,
            generation,
            author,
            issued_at,
            &self.key_id,
            &payload_sha256,
        )?;
        let signature = self.key_pair.sign(&header);
        let envelope = ConfigEnvelope {
            schema_version: CONFIG_ENVELOPE_SCHEMA_VERSION,
            format_version: CONFIG_FORMAT_VERSION,
            metro: metro.to_string(),
            generation,
            author: author.to_string(),
            issued_at,
            key_id: self.key_id.clone(),
            payload_sha256,
            payload,
            signature: hex_encode(signature.as_ref()),
        };
        Ok(envelope)
    }

    /// Serializes and signs a config into the canonical envelope bytes served
    /// over HTTPS.
    pub fn sealed_bytes(
        &self,
        metro: &str,
        generation: u64,
        author: &str,
        issued_at: i64,
        config: &AgentConfig,
    ) -> Result<Vec<u8>, ConfigError> {
        let envelope = self.sign(metro, generation, author, issued_at, config)?;
        envelope.encode()
    }
}

/// A set of trusted Controller signing keys, keyed by `key_id`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrustedKeys {
    keys: BTreeMap<String, [u8; 32]>,
}

impl TrustedKeys {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a 32-byte Ed25519 public key in lowercase or uppercase hex.
    pub fn insert(
        &mut self,
        key_id: impl Into<String>,
        public_key_hex: &str,
    ) -> Result<(), ConfigError> {
        let key_id = key_id.into();
        if key_id.trim().is_empty() {
            return Err(ConfigError::InvalidField("key_id is empty".into()));
        }
        let bytes = hex_decode(public_key_hex)
            .map_err(|e| ConfigError::InvalidField(format!("public key for {key_id:?}: {e}")))?;
        let key: [u8; 32] = bytes.try_into().map_err(|_| {
            ConfigError::InvalidField(format!(
                "public key for {key_id:?} must be 32 bytes, got {}",
                public_key_hex.len() / 2
            ))
        })?;
        self.keys.insert(key_id, key);
        Ok(())
    }

    pub fn insert_key_bytes(
        &mut self,
        key_id: impl Into<String>,
        key: [u8; 32],
    ) -> Result<(), ConfigError> {
        self.insert(key_id, &hex_encode(&key))
    }

    pub fn contains(&self, key_id: &str) -> bool {
        self.keys.contains_key(key_id)
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Verifies `envelope` cryptographically and structurally for `expected_metro`.
    /// Does not apply monotonic generation checking (see [`decide_generation`]).
    pub fn verify(
        &self,
        envelope: &ConfigEnvelope,
        expected_metro: &str,
    ) -> Result<VerifiedConfig, ConfigError> {
        self.verify_at(envelope, expected_metro, None)
    }

    /// Like [`Self::verify`], and checks `issued_at` is not more than
    /// `max_future_skew_secs` ahead of `now` (a future-dated envelope cannot
    /// pin the Agent ahead of later generations). Pass `None` to skip the
    /// clock check, e.g. when verifying archived generations.
    pub fn verify_at(
        &self,
        envelope: &ConfigEnvelope,
        expected_metro: &str,
        now_and_skew: Option<(i64, i64)>,
    ) -> Result<VerifiedConfig, ConfigError> {
        if envelope.schema_version != CONFIG_ENVELOPE_SCHEMA_VERSION {
            return Err(ConfigError::UnsupportedSchema(envelope.schema_version));
        }
        if envelope.format_version != CONFIG_FORMAT_VERSION {
            return Err(ConfigError::UnsupportedFormat(envelope.format_version));
        }
        if envelope.metro != expected_metro {
            return Err(ConfigError::WrongProbe {
                expected: expected_metro.to_string(),
                got: envelope.metro.clone(),
            });
        }
        if envelope.generation == 0 {
            return Err(ConfigError::InvalidField(
                "generation must be at least 1".into(),
            ));
        }
        if envelope.author.trim().is_empty() {
            return Err(ConfigError::InvalidField("author is empty".into()));
        }
        if envelope.issued_at <= 0 {
            return Err(ConfigError::InvalidField(
                "issued_at must be positive".into(),
            ));
        }
        if let Some((now, skew)) = now_and_skew
            && envelope.issued_at > now.saturating_add(skew)
        {
            return Err(ConfigError::InvalidField(format!(
                "issued_at {} is more than {skew} s in the future",
                envelope.issued_at
            )));
        }
        if envelope.payload.len() > MAX_CONFIG_PAYLOAD_BYTES {
            return Err(ConfigError::MalformedConfig(format!(
                "payload is {} bytes, above the {MAX_CONFIG_PAYLOAD_BYTES} byte cap",
                envelope.payload.len()
            )));
        }
        let actual_hash = sha256_hex(envelope.payload.as_bytes());
        if actual_hash != envelope.payload_sha256 {
            return Err(ConfigError::HashMismatch);
        }
        let public_key = self
            .keys
            .get(&envelope.key_id)
            .ok_or_else(|| ConfigError::UnknownKey(envelope.key_id.clone()))?;
        let signature = hex_decode(&envelope.signature)
            .map_err(|e| ConfigError::Malformed(format!("signature: {e}")))?;
        if signature.len() != 64 {
            return Err(ConfigError::InvalidSignature);
        }
        let header = signing_header(
            envelope.schema_version,
            envelope.format_version,
            &envelope.metro,
            envelope.generation,
            &envelope.author,
            envelope.issued_at,
            &envelope.key_id,
            &envelope.payload_sha256,
        )?;
        UnparsedPublicKey::new(&ED25519, public_key)
            .verify(&header, &signature)
            .map_err(|_| ConfigError::InvalidSignature)?;
        let config: AgentConfig = serde_json::from_str(&envelope.payload)
            .map_err(|e| ConfigError::MalformedConfig(e.to_string()))?;
        if config.metro != envelope.metro {
            return Err(ConfigError::WrongProbe {
                expected: envelope.metro.clone(),
                got: config.metro.clone(),
            });
        }
        Ok(VerifiedConfig {
            envelope: envelope.clone(),
            config,
        })
    }
}

/// Decides whether a verified envelope is newer than the last accepted
/// generation. An equal generation with the same payload is a harmless
/// repeat (`Unchanged`); an equal generation with different payload is refused
/// as a fork/replay.
pub fn decide_generation(
    previous: Option<&ConfigSourceState>,
    verified: VerifiedConfig,
) -> Result<GenerationDecision, ConfigError> {
    let Some(prev) = previous else {
        return Ok(GenerationDecision::Apply(verified));
    };
    match verified.envelope.generation.cmp(&prev.generation) {
        std::cmp::Ordering::Less => Err(ConfigError::StaleGeneration {
            got: verified.envelope.generation,
            current: prev.generation,
        }),
        std::cmp::Ordering::Equal => {
            if verified.envelope.payload_sha256 == prev.payload_sha256 {
                Ok(GenerationDecision::Unchanged(verified))
            } else {
                Err(ConfigError::ForkedGeneration {
                    generation: verified.envelope.generation,
                })
            }
        }
        std::cmp::Ordering::Greater => Ok(GenerationDecision::Apply(verified)),
    }
}

impl ConfigEnvelope {
    /// Decodes canonical envelope bytes with the size cap applied before JSON
    /// parsing.
    pub fn decode(bytes: &[u8]) -> Result<Self, ConfigError> {
        if bytes.len() > MAX_CONFIG_ENVELOPE_BYTES {
            return Err(ConfigError::Oversize {
                bytes: bytes.len(),
                max: MAX_CONFIG_ENVELOPE_BYTES,
            });
        }
        serde_json::from_slice(bytes).map_err(|e| ConfigError::Malformed(e.to_string()))
    }

    /// Canonical envelope bytes (compact JSON with struct field order).
    pub fn encode(&self) -> Result<Vec<u8>, ConfigError> {
        let bytes = serde_json::to_vec(self)
            .map_err(|e| ConfigError::Malformed(format!("serializing envelope: {e}")))?;
        if bytes.len() > MAX_CONFIG_ENVELOPE_BYTES {
            return Err(ConfigError::Oversize {
                bytes: bytes.len(),
                max: MAX_CONFIG_ENVELOPE_BYTES,
            });
        }
        Ok(bytes)
    }

    /// The HTTP ETag value for this envelope. It names both the generation and
    /// the signed payload digest so a conditional request cannot hide a newer
    /// generation that reuses the same payload, and both Controllers return the
    /// same ETag for the same generation.
    pub fn etag(&self) -> String {
        etag_for(self.generation, &self.payload_sha256)
    }
}

/// The quoted HTTP ETag for a generation and payload digest. Deliberately
/// includes the generation: a newer generation with an unchanged payload must
/// still be fetched and applied (and recorded in `config-source.json`).
pub fn etag_for(generation: u64, payload_sha256: &str) -> String {
    format!("\"{generation:020}-{payload_sha256}\"")
}

/// Lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(digest(&SHA256, bytes).as_ref())
}

/// Constant-time equality for bearer tokens.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    // Fold the length difference and every byte difference into one value;
    // black_box keeps the compiler from turning this into an early-exit
    // comparison. Used only for short bearer-token equality.
    let mut diff = a.len() ^ b.len();
    let len = a.len().max(b.len());
    for i in 0..len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    std::hint::black_box(diff) == 0
}

/// Lowercase hex encoding.
pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Hex decoding, accepting upper or lower case.
pub fn hex_decode(text: &str) -> Result<Vec<u8>, String> {
    let text = text.trim();
    if text.len() % 2 != 0 {
        return Err("hex text has an odd number of characters".into());
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    let bytes = text.as_bytes();
    for pair in bytes.chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("invalid hex character {:?}", b as char)),
    }
}

#[allow(clippy::too_many_arguments)]
fn signing_header(
    schema_version: u32,
    format_version: u32,
    metro: &str,
    generation: u64,
    author: &str,
    issued_at: i64,
    key_id: &str,
    payload_sha256: &str,
) -> Result<Vec<u8>, ConfigError> {
    #[derive(Serialize)]
    struct Header<'a> {
        schema_version: u32,
        format_version: u32,
        metro: &'a str,
        generation: u64,
        author: &'a str,
        issued_at: i64,
        key_id: &'a str,
        payload_sha256: &'a str,
    }
    let json = serde_json::to_vec(&Header {
        schema_version,
        format_version,
        metro,
        generation,
        author,
        issued_at,
        key_id,
        payload_sha256,
    })
    .map_err(|e| ConfigError::Malformed(format!("signing header: {e}")))?;
    let mut out = Vec::with_capacity(SIGNING_DOMAIN.len() + json.len());
    out.extend_from_slice(SIGNING_DOMAIN);
    out.extend_from_slice(&json);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HostFirewall, Peer};

    const SEED_A: [u8; 32] = [1u8; 32];
    const SEED_B: [u8; 32] = [2u8; 32];

    fn sample_config(metro: &str) -> AgentConfig {
        AgentConfig {
            metro: metro.into(),
            tcp_port: 7070,
            udp_port: 7071,
            peers: vec![Peer {
                metro: "fra".into(),
                ipv4: Some("192.0.2.2".parse().unwrap()),
                ipv6: None,
            }],
            limits: Default::default(),
            firewall: Some(HostFirewall {
                controller_ips: vec!["192.0.2.10".parse().unwrap()],
                admin_cidrs: vec!["10.0.0.0/8".parse().unwrap()],
                ssh_port: 22,
            }),
            early_traces: None,
        }
    }

    fn signer() -> ConfigSigner {
        ConfigSigner::from_seed("ewr-2026", &SEED_A).unwrap()
    }

    fn trusted() -> TrustedKeys {
        let s = signer();
        let mut t = TrustedKeys::new();
        t.insert("ewr-2026", &s.public_key_hex()).unwrap();
        t
    }

    #[test]
    fn a_signed_envelope_verifies_and_is_byte_canonical() {
        let s = signer();
        let env = s
            .sign("ams", 3, "ewr", 1_786_000_000, &sample_config("ams"))
            .unwrap();
        let bytes = env.encode().unwrap();
        assert_eq!(
            bytes,
            s.sealed_bytes("ams", 3, "ewr", 1_786_000_000, &sample_config("ams"))
                .unwrap()
        );
        let decoded = ConfigEnvelope::decode(&bytes).unwrap();
        assert_eq!(decoded, env);
        let verified = trusted().verify(&decoded, "ams").unwrap();
        assert_eq!(verified.config, sample_config("ams"));
        assert_eq!(decoded.etag(), etag_for(3, &decoded.payload_sha256));
        assert_ne!(
            etag_for(3, &decoded.payload_sha256),
            etag_for(4, &decoded.payload_sha256),
            "a newer generation with the same payload has a different ETag"
        );
    }

    #[test]
    fn tampered_payload_metadata_and_signature_are_rejected() {
        let s = signer();
        let env = s
            .sign("ams", 1, "ewr", 1_786_000_000, &sample_config("ams"))
            .unwrap();
        let t = trusted();

        let mut tampered = env.clone();
        tampered.payload = tampered.payload.replace("7070", "7072");
        assert_eq!(
            t.verify(&tampered, "ams").unwrap_err(),
            ConfigError::HashMismatch
        );

        let mut tampered = env.clone();
        tampered.generation = 2;
        assert_eq!(
            t.verify(&tampered, "ams").unwrap_err(),
            ConfigError::InvalidSignature
        );

        let mut tampered = env.clone();
        tampered.issued_at += 1;
        assert_eq!(
            t.verify(&tampered, "ams").unwrap_err(),
            ConfigError::InvalidSignature
        );

        let mut tampered = env.clone();
        tampered.signature.replace_range(0..2, "00");
        assert_eq!(
            t.verify(&tampered, "ams").unwrap_err(),
            ConfigError::InvalidSignature
        );
    }

    #[test]
    fn wrong_probe_unknown_key_and_unsupported_versions_are_rejected() {
        let s = signer();
        let env = s
            .sign("ams", 1, "ewr", 1_786_000_000, &sample_config("ams"))
            .unwrap();
        let t = trusted();
        assert_eq!(
            t.verify(&env, "fra").unwrap_err(),
            ConfigError::WrongProbe {
                expected: "fra".into(),
                got: "ams".into()
            }
        );
        let mut unknown = env.clone();
        unknown.key_id = "other-key".into();
        assert_eq!(
            t.verify(&unknown, "ams").unwrap_err(),
            ConfigError::UnknownKey("other-key".into())
        );
        let mut schema = env.clone();
        schema.schema_version = 2;
        assert_eq!(
            t.verify(&schema, "ams").unwrap_err(),
            ConfigError::UnsupportedSchema(2)
        );
        let mut format = env.clone();
        format.format_version = 2;
        assert_eq!(
            t.verify(&format, "ams").unwrap_err(),
            ConfigError::UnsupportedFormat(2)
        );
    }

    #[test]
    fn key_rotation_selects_by_key_id_and_unknown_keys_fail_closed() {
        let a = ConfigSigner::from_seed("ewr-2025", &SEED_A).unwrap();
        let b = ConfigSigner::from_seed("ewr-2026", &SEED_B).unwrap();
        let mut t = TrustedKeys::new();
        t.insert("ewr-2025", &a.public_key_hex()).unwrap();
        t.insert("ewr-2026", &b.public_key_hex()).unwrap();
        for (s, key) in [(&a, "ewr-2025"), (&b, "ewr-2026")] {
            let env = s
                .sign("ams", 1, "ewr", 1_786_000_000, &sample_config("ams"))
                .unwrap();
            assert_eq!(env.key_id, key);
            assert!(t.verify(&env, "ams").is_ok());
        }
        let old = ConfigSigner::from_seed("ewr-2025", &SEED_A).unwrap();
        let mut old_env = old.sign("ams", 1, "ewr", 1, &sample_config("ams")).unwrap();
        old_env.key_id = "ewr-2027".into();
        assert_eq!(
            t.verify(&old_env, "ams").unwrap_err(),
            ConfigError::UnknownKey("ewr-2027".into())
        );
    }

    #[test]
    fn oversize_and_malformed_envelopes_are_refused_before_use() {
        let big = vec![b' '; MAX_CONFIG_ENVELOPE_BYTES + 1];
        assert!(matches!(
            ConfigEnvelope::decode(&big),
            Err(ConfigError::Oversize { .. })
        ));
        assert!(matches!(
            ConfigEnvelope::decode(b"{not json"),
            Err(ConfigError::Malformed(_))
        ));

        let s = signer();
        let mut env = s
            .sign("ams", 1, "ewr", 1_786_000_000, &sample_config("ams"))
            .unwrap();
        env.payload = "{\"metro\":".to_string();
        env.payload_sha256 = sha256_hex(env.payload.as_bytes());
        // Even with a matching digest, the header signature does not cover the
        // altered payload hash, so this is refused at signature verification.
        assert_eq!(
            trusted().verify(&env, "ams").unwrap_err(),
            ConfigError::InvalidSignature
        );
    }

    #[test]
    fn malformed_signed_payload_is_refused() {
        let s = signer();
        // Sign a payload that is valid JSON but not an AgentConfig, proving
        // the parser refuses it after the signature has verified.
        let payload = "{\"metro\":\"ams\",\"tcp_port\":\"not-a-number\"}".to_string();
        let hash = sha256_hex(payload.as_bytes());
        let header = signing_header(
            CONFIG_ENVELOPE_SCHEMA_VERSION,
            CONFIG_FORMAT_VERSION,
            "ams",
            1,
            "ewr",
            1_786_000_000,
            &s.key_id,
            &hash,
        )
        .unwrap();
        let signature = s.key_pair.sign(&header);
        let env = ConfigEnvelope {
            schema_version: CONFIG_ENVELOPE_SCHEMA_VERSION,
            format_version: CONFIG_FORMAT_VERSION,
            metro: "ams".into(),
            generation: 1,
            author: "ewr".into(),
            issued_at: 1_786_000_000,
            key_id: s.key_id.clone(),
            payload_sha256: hash,
            payload,
            signature: hex_encode(signature.as_ref()),
        };
        assert!(matches!(
            trusted().verify(&env, "ams"),
            Err(ConfigError::MalformedConfig(_))
        ));
    }

    #[test]
    fn signer_refuses_an_oversize_payload_and_different_probe_config() {
        let s = signer();
        let mut big = sample_config("ams");
        big.peers = (0..40_000)
            .map(|i| Peer {
                metro: format!("peer-{i}"),
                ipv4: Some("192.0.2.2".parse().unwrap()),
                ipv6: None,
            })
            .collect();
        assert!(matches!(
            s.sign("ams", 1, "ewr", 1_786_000_000, &big),
            Err(ConfigError::MalformedConfig(_))
        ));
        assert!(matches!(
            s.sign("fra", 1, "ewr", 1_786_000_000, &sample_config("ams")),
            Err(ConfigError::WrongProbe { .. })
        ));
        assert!(matches!(
            s.sign("ams", 0, "ewr", 1_786_000_000, &sample_config("ams")),
            Err(ConfigError::InvalidField(_))
        ));
    }

    #[test]
    fn generations_must_increase_and_same_generation_must_match() {
        let s = signer();
        let t = trusted();
        let v1 = t
            .verify(
                &s.sign("ams", 1, "ewr", 1_786_000_000, &sample_config("ams"))
                    .unwrap(),
                "ams",
            )
            .unwrap();
        let state = ConfigSourceState::from_envelope(&v1.envelope);
        assert!(matches!(
            decide_generation(None, v1.clone()),
            Ok(GenerationDecision::Apply(_))
        ));

        let repeated = t
            .verify(
                &s.sign("ams", 1, "ewr", 1_786_000_000, &sample_config("ams"))
                    .unwrap(),
                "ams",
            )
            .unwrap();
        assert!(matches!(
            decide_generation(Some(&state), repeated),
            Ok(GenerationDecision::Unchanged(_))
        ));

        let mut config = sample_config("ams");
        config.tcp_port = 7072;
        let fork = t
            .verify(
                &s.sign("ams", 1, "ewr", 1_786_000_001, &config).unwrap(),
                "ams",
            )
            .unwrap();
        assert_eq!(
            decide_generation(Some(&state), fork).unwrap_err(),
            ConfigError::ForkedGeneration { generation: 1 }
        );

        let newer = t
            .verify(
                &s.sign("ams", 2, "ewr", 1_786_000_002, &config).unwrap(),
                "ams",
            )
            .unwrap();
        let state2 = ConfigSourceState::from_envelope(&newer.envelope);
        assert!(matches!(
            decide_generation(Some(&state), newer),
            Ok(GenerationDecision::Apply(_))
        ));

        let older = t
            .verify(
                &s.sign("ams", 1, "ewr", 1_786_000_003, &sample_config("ams"))
                    .unwrap(),
                "ams",
            )
            .unwrap();
        assert_eq!(
            decide_generation(Some(&state2), older).unwrap_err(),
            ConfigError::StaleGeneration { got: 1, current: 2 }
        );
    }

    #[test]
    fn hex_and_constant_time_helpers_round_trip() {
        let bytes = [0u8, 1, 0xaf, 0xff];
        let hex = hex_encode(&bytes);
        assert_eq!(hex, "0001afff");
        assert_eq!(hex_decode("0001AFFF").unwrap(), bytes);
        assert!(hex_decode("xyz").is_err());
        assert!(constant_time_eq(b"token", b"token"));
        assert!(!constant_time_eq(b"token", b"tokens"));
    }
}
