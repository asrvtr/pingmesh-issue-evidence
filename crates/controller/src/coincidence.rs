//! The coincidence query (ADR-0009): do lost Pings line up in time?
//!
//! Two questions over the stored lost Pings, both asked per second:
//!
//! - **Host bursts.** One source Probe lost Pings to at least `min_peers`
//!   different destinations in the same second. Independent path faults do
//!   not line up like that; a stall of the Probe itself (CPU steal, a full
//!   conntrack table, a paused VM) does.
//! - **Protocol pairs.** On one Pair, a TCP and an ICMP Ping were both lost in
//!   the same second. They share the path but not the Agent's socket code,
//!   so a coincidence points at the path (or the host), not at one protocol.
//!
//! The same SQL is in ADR-0009 for use in `clickhouse-client`.

use serde::{Deserialize, Serialize};

use crate::Controller;

/// How many rows of each kind are returned, newest first.
const LIMIT: usize = 200;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct HostBurst {
    pub source: String,
    /// Unix seconds.
    pub at: i64,
    /// Distinct destinations that lost a Ping in that second.
    pub destinations: u64,
    /// Lost Pings in that second, all protocols.
    pub lost: u64,
    /// Causes seen, `timeout,local`; empty for older Agents.
    pub causes: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ProtocolPair {
    pub source: String,
    pub destination: String,
    pub at: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Coincidence {
    pub since: i64,
    pub min_peers: u64,
    pub host_bursts: Vec<HostBurst>,
    pub protocol_pairs: Vec<ProtocolPair>,
}

impl Controller {
    /// Coincident losses in the last `span_secs` seconds, cached briefly and
    /// coalesced like the other read models (see [`crate::cache`]). A new
    /// collection round invalidates it at once; within the TTL a repeated
    /// request keeps the same `since` and answer.
    pub async fn coincidence(&self, span_secs: i64, min_peers: u64) -> anyhow::Result<Coincidence> {
        let key = crate::cache::ReadKey::Coincidence {
            span_secs,
            min_peers,
        };
        let cached = self
            .inner
            .read_cache
            .get_or_load(key, self.inner.clock.as_ref(), || async {
                Ok(crate::cache::Cached::Coincidence(std::sync::Arc::new(
                    self.coincidence_uncached(span_secs, min_peers).await?,
                )))
            })
            .await?;
        match cached {
            crate::cache::Cached::Coincidence(c) => Ok((*c).clone()),
            _ => unreachable!("a Coincidence key holds Coincidence"),
        }
    }

    async fn coincidence_uncached(
        &self,
        span_secs: i64,
        min_peers: u64,
    ) -> anyhow::Result<Coincidence> {
        let since = self.inner.clock.now() - span_secs;
        let store = &self.inner.store;
        let host_bursts = store
            .select(
                &format!(
                    "SELECT source, toUnixTimestamp(toStartOfSecond(sent_at)) AS at,
                        uniqExact(destination) AS destinations, count() AS lost,
                        arrayStringConcat(arraySort(groupUniqArray(cause)), ',') AS causes
                     FROM lost_pings FINAL
                     WHERE sent_at >= toDateTime64({since}, 3, 'UTC')
                     GROUP BY source, at
                     HAVING destinations >= {min_peers}
                     ORDER BY at DESC, source
                     LIMIT {LIMIT}
                     SETTINGS output_format_json_quote_64bit_integers = 0"
                ),
                &[],
            )
            .await?;
        let protocol_pairs = store
            .select(
                &format!(
                    "SELECT source, destination, toUnixTimestamp(toStartOfSecond(sent_at)) AS at
                     FROM lost_pings FINAL
                     WHERE sent_at >= toDateTime64({since}, 3, 'UTC')
                       AND protocol IN ('tcp', 'icmp')
                     GROUP BY source, destination, family, at
                     HAVING uniqExact(protocol) = 2
                     ORDER BY at DESC, source, destination
                     LIMIT {LIMIT}
                     SETTINGS output_format_json_quote_64bit_integers = 0"
                ),
                &[],
            )
            .await?;
        Ok(Coincidence {
            since,
            min_peers,
            host_bursts,
            protocol_pairs,
        })
    }
}

/// The report as text, for `pingmesh controller loss-coincidence`.
pub fn render_text(c: &Coincidence) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Host bursts: one source lost Pings to {}+ destinations in the same second\n",
        c.min_peers
    ));
    if c.host_bursts.is_empty() {
        out.push_str("  none\n");
    }
    for b in &c.host_bursts {
        out.push_str(&format!(
            "  {} {}  {} destinations, {} lost  causes: {}\n",
            b.at,
            b.source,
            b.destinations,
            b.lost,
            if b.causes.is_empty() {
                "unknown"
            } else {
                &b.causes
            }
        ));
    }
    out.push_str("Protocol pairs: TCP and ICMP lost on one Pair in the same second\n");
    if c.protocol_pairs.is_empty() {
        out.push_str("  none\n");
    }
    for p in &c.protocol_pairs {
        out.push_str(&format!("  {} {} -> {}\n", p.at, p.source, p.destination));
    }
    out
}
