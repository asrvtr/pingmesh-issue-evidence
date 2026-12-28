//! Agent early-trace trigger and bounded budgets (issue #68 Release B1).
//!
//! Fed synchronously from every TCP/STAMP Ping outcome. ICMP and Payload
//! never trigger. The trigger is a rolling 30 s pooled window per
//! `(destination Metro, family)`: `sent >= 8`, `lost >= 4`, and
//! `lost * 100 >= 5 * sent`. Because TCP and STAMP are pooled, a loss on only
//! one protocol needs about **13%** loss (`4/30` Pings at 1/s) to trigger.
//!
//! A per-peer/family 60 s lossy bin uses the stricter per-protocol rule
//! (`lost >= 3` and `lost * 100 >= 5 * sent` in TCP or STAMP independently).
//! Two consecutive complete non-lossy bins (120 s healthy gap) end an early
//! episode. Each episode gets at most one early trace; each peer/family gets
//! at most one per hour; each Agent gets at most three per hour. Budgets are
//! counted when the trace actually starts, after taking the shared host lock,
//! so a `LocalBusy` lock busy does not consume them.

use std::collections::{BTreeMap, VecDeque};

use pingmesh_export::{AgentConfig, Family, Protocol};

pub const EARLY_WINDOW_MS: i64 = 30_000;
pub const EARLY_MIN_SENT: u32 = 8;
pub const EARLY_MIN_LOST: u32 = 4;
pub const EARLY_MIN_LOSS_PCT: u64 = 5;
pub const EPISODE_BIN_MS: i64 = 60_000;
/// Matches the Agent Ping timeout: a bin stays open until every Ping sent in
/// it could have produced its outcome. Results arriving after that are
/// discarded instead of recreating a closed bin.
pub const PING_TIMEOUT_MS: i64 = 900;
pub const HEALTHY_BINS_TO_END: u8 = 2;
pub const HOUR_MS: i64 = 60 * 60 * 1000;
pub const MAX_EARLY_PER_PEER_HOUR: usize = 1;
pub const MAX_EARLY_PER_AGENT_HOUR: usize = 3;
/// Path-report probe count for an early trace (the Controller's default
/// loss count; the fixed-TTL destination probe is always at least 100).
pub const EARLY_TRACE_COUNT: u32 = 30;

/// One eligible pending early trace, chosen worst first.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub peer: String,
    pub family: Family,
    pub episode_key: String,
    /// Trigger/loss time, Unix milliseconds; the actual trace start time is
    /// assigned after the shared host lock is acquired.
    pub triggered_at_ms: i64,
    pub loss_pct: f64,
    pub lost: u32,
}

#[derive(Clone, Copy, Debug, Default)]
struct BinCounts {
    tcp_sent: u32,
    tcp_lost: u32,
    stamp_sent: u32,
    stamp_lost: u32,
}

#[derive(Clone, Debug)]
struct RollingOutcome {
    at_ms: i64,
    lost: bool,
}

#[derive(Clone, Debug)]
struct Episode {
    key: String,
    traced: bool,
}

#[derive(Clone, Debug, Default)]
struct PeerState {
    rolling: VecDeque<RollingOutcome>,
    bins: BTreeMap<i64, BinCounts>,
    last_finalized_bin: Option<i64>,
    active: Option<Episode>,
    healthy_bins: u8,
    /// Trace starts for this peer/family, ms.
    hourly_starts: VecDeque<i64>,
}

#[derive(Default)]
pub struct EarlyTracker {
    source_metro: String,
    enabled: bool,
    allowed: Vec<(String, Family)>,
    peers: BTreeMap<(String, Family), PeerState>,
    agent_hourly_starts: VecDeque<i64>,
    pending: Option<Candidate>,
    running: bool,
    /// Last outcome for observability/tests: `LocalBusy`, `Started`, etc.
    pub last_status: Option<String>,
}

impl EarlyTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies the current signed config: only configured peers/families are
    /// eligible, and `early_traces == Some(true)` enables the feature.
    pub fn set_config(&mut self, config: &AgentConfig) {
        let enabled = config.early_traces == Some(true);
        let mut allowed = Vec::new();
        for p in &config.peers {
            if p.ipv4.is_some() {
                allowed.push((p.metro.clone(), Family::Ipv4));
            }
            if p.ipv6.is_some() {
                allowed.push((p.metro.clone(), Family::Ipv6));
            }
        }
        if self.source_metro != config.metro {
            self.peers.clear();
            self.agent_hourly_starts.clear();
            self.pending = None;
            self.source_metro = config.metro.clone();
        }
        self.enabled = enabled;
        self.allowed = allowed;
        if !enabled {
            self.pending = None;
        }
    }

    #[allow(dead_code)]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn source_metro(&self) -> &str {
        &self.source_metro
    }

    fn is_allowed(&self, peer: &str, family: Family) -> bool {
        self.allowed.iter().any(|(p, f)| p == peer && *f == family)
    }

    fn family_str(family: Family) -> &'static str {
        match family {
            Family::Ipv4 => "ipv4",
            Family::Ipv6 => "ipv6",
        }
    }

    fn episode_key_for(source_metro: &str, peer: &str, family: Family, onset_ms: i64) -> String {
        format!(
            "{}>{}|{}|{}|early",
            source_metro,
            peer,
            Self::family_str(family),
            onset_ms.div_euclid(1000)
        )
    }

    /// Observes one Ping outcome whose result arrived at `at_ms` (tests use
    /// the send time as the arrival time too; the Agent passes both).
    #[allow(dead_code)]
    pub fn observe(
        &mut self,
        peer: &str,
        family: Family,
        protocol: Protocol,
        lost: bool,
        at_ms: i64,
    ) {
        self.observe_at(peer, family, protocol, lost, at_ms, at_ms);
    }

    /// Observes one Ping sent at `sent_at_ms` whose outcome became known at
    /// `observed_at_ms`. TCP/STAMP outcomes maintain the rolling window and
    /// 60 s bins; only a lost TCP/STAMP Ping can propose a trace.
    pub fn observe_at(
        &mut self,
        peer: &str,
        family: Family,
        protocol: Protocol,
        lost: bool,
        sent_at_ms: i64,
        observed_at_ms: i64,
    ) {
        if !self.enabled || !self.is_allowed(peer, family) {
            return;
        }
        if !matches!(protocol, Protocol::Tcp | Protocol::Stamp) {
            return;
        }
        let source_metro = self.source_metro.clone();
        let key = (peer.to_string(), family);
        let sent_bin = sent_at_ms.div_euclid(EPISODE_BIN_MS) * EPISODE_BIN_MS;
        let candidate: Option<Candidate>;
        {
            let state = self.peers.entry(key.clone()).or_default();
            if state.last_finalized_bin.is_none() {
                // The bin before the first observation is history; only
                // future complete bins count toward the healthy gap.
                state.last_finalized_bin = Some(sent_bin - EPISODE_BIN_MS);
            }
            // A bin may close only once every Ping sent in it has had time
            // to time out: its end plus PING_TIMEOUT_MS <= observed_at_ms.
            let close_through = (observed_at_ms - EPISODE_BIN_MS - PING_TIMEOUT_MS)
                .div_euclid(EPISODE_BIN_MS)
                * EPISODE_BIN_MS;
            let mut finalized = state
                .last_finalized_bin
                .unwrap_or(sent_bin - EPISODE_BIN_MS);
            while finalized + EPISODE_BIN_MS <= close_through {
                finalized += EPISODE_BIN_MS;
                let counts = state.bins.remove(&finalized).unwrap_or_default();
                let lossy = (counts.tcp_sent > 0
                    && counts.tcp_lost >= 3
                    && counts.tcp_lost * 100 >= 5 * counts.tcp_sent)
                    || (counts.stamp_sent > 0
                        && counts.stamp_lost >= 3
                        && counts.stamp_lost * 100 >= 5 * counts.stamp_sent);
                if lossy {
                    state.healthy_bins = 0;
                    if state.active.is_none() {
                        state.active = Some(Episode {
                            key: Self::episode_key_for(&source_metro, peer, family, finalized),
                            traced: false,
                        });
                    }
                } else if state.active.is_some() {
                    state.healthy_bins = state.healthy_bins.saturating_add(1);
                    if state.healthy_bins >= HEALTHY_BINS_TO_END {
                        state.active = None;
                        state.healthy_bins = 0;
                    }
                } else {
                    state.healthy_bins = 0;
                }
            }
            state.last_finalized_bin = Some(finalized);

            // A result later than its closed bin's timeout is discarded: it
            // must not recreate the bin or leak memory.
            if sent_bin <= finalized {
                return;
            }
            let bin = state.bins.entry(sent_bin).or_default();
            match protocol {
                Protocol::Tcp => {
                    bin.tcp_sent = bin.tcp_sent.saturating_add(1);
                    if lost {
                        bin.tcp_lost = bin.tcp_lost.saturating_add(1);
                    }
                }
                Protocol::Stamp => {
                    bin.stamp_sent = bin.stamp_sent.saturating_add(1);
                    if lost {
                        bin.stamp_lost = bin.stamp_lost.saturating_add(1);
                    }
                }
                _ => {}
            }

            // Keep the rolling deque ordered by Ping send time even when
            // results arrive out of order, and window it at observation time.
            let mut idx = state.rolling.len();
            while idx > 0 && state.rolling[idx - 1].at_ms > sent_at_ms {
                idx -= 1;
            }
            state.rolling.insert(
                idx,
                RollingOutcome {
                    at_ms: sent_at_ms,
                    lost,
                },
            );
            while state
                .rolling
                .front()
                .is_some_and(|o| observed_at_ms.saturating_sub(o.at_ms) > EARLY_WINDOW_MS)
            {
                state.rolling.pop_front();
            }
            let sent = state.rolling.len() as u32;
            let lost_count = state.rolling.iter().filter(|o| o.lost).count() as u32;

            if !lost
                || sent < EARLY_MIN_SENT
                || lost_count < EARLY_MIN_LOST
                || u64::from(lost_count) * 100 < EARLY_MIN_LOSS_PCT * u64::from(sent)
            {
                return;
            }

            if state.active.is_none() {
                state.active = Some(Episode {
                    key: Self::episode_key_for(&source_metro, peer, family, sent_bin),
                    traced: false,
                });
            }
            let Some(episode) = &state.active else {
                return;
            };
            if episode.traced {
                return;
            }
            let episode_key = episode.key.clone();

            // Purge hourly windows at this event time and check budgets.
            while state
                .hourly_starts
                .front()
                .is_some_and(|t| observed_at_ms.saturating_sub(*t) >= HOUR_MS)
            {
                state.hourly_starts.pop_front();
            }
            if state.hourly_starts.len() >= MAX_EARLY_PER_PEER_HOUR {
                return;
            }
            while self
                .agent_hourly_starts
                .front()
                .is_some_and(|t| observed_at_ms.saturating_sub(*t) >= HOUR_MS)
            {
                self.agent_hourly_starts.pop_front();
            }
            if self.agent_hourly_starts.len() >= MAX_EARLY_PER_AGENT_HOUR {
                return;
            }

            candidate = Some(Candidate {
                peer: peer.to_string(),
                family,
                episode_key,
                triggered_at_ms: sent_at_ms,
                loss_pct: f64::from(lost_count) * 100.0 / f64::from(sent),
                lost: lost_count,
            });
        }

        let Some(candidate) = candidate else {
            return;
        };
        // Recheck the held candidate against its current rolling window at
        // compare time; an ended burst must not displace a live one.
        let held = self
            .pending
            .take()
            .and_then(|held| self.refresh_candidate(&held, observed_at_ms));
        match held {
            None => self.pending = Some(candidate),
            Some(held) => {
                if cmp_candidate_severity(&candidate, &held) == std::cmp::Ordering::Greater {
                    self.pending = Some(candidate);
                } else {
                    self.pending = Some(held);
                }
            }
        }
    }

    /// Rechecks a candidate's rolling 30 s trigger and episode against the
    /// current time, dropping it when the burst has ended.
    fn refresh_candidate(&mut self, candidate: &Candidate, now_ms: i64) -> Option<Candidate> {
        if !self.enabled || !self.is_allowed(&candidate.peer, candidate.family) {
            return None;
        }
        let key = (candidate.peer.clone(), candidate.family);
        let state = self.peers.get_mut(&key)?;
        while state
            .rolling
            .front()
            .is_some_and(|o| now_ms.saturating_sub(o.at_ms) > EARLY_WINDOW_MS)
        {
            state.rolling.pop_front();
        }
        let sent = state.rolling.len() as u32;
        let lost_count = state.rolling.iter().filter(|o| o.lost).count() as u32;
        if sent < EARLY_MIN_SENT
            || lost_count < EARLY_MIN_LOST
            || u64::from(lost_count) * 100 < EARLY_MIN_LOSS_PCT * u64::from(sent)
        {
            return None;
        }
        let episode = state.active.as_ref()?;
        if episode.key != candidate.episode_key || episode.traced {
            return None;
        }
        Some(Candidate {
            peer: candidate.peer.clone(),
            family: candidate.family,
            episode_key: candidate.episode_key.clone(),
            triggered_at_ms: candidate.triggered_at_ms,
            loss_pct: f64::from(lost_count) * 100.0 / f64::from(sent),
            lost: lost_count,
        })
    }

    /// Takes the pending candidate if no early trace is running. Rechecks it
    /// at `now_ms` so a burst that has ended while another trace ran is
    /// dropped. Marks the tracker running; the worker must call
    /// `begin_after_lock`, `local_busy` or `finish_running` to clear it.
    pub fn poll_pending(&mut self, now_ms: i64) -> Option<Candidate> {
        if self.running || !self.enabled {
            return None;
        }
        let candidate = self.pending.take()?;
        let Some(candidate) = self.refresh_candidate(&candidate, now_ms) else {
            self.last_status = Some("Stale".into());
            return None;
        };
        self.running = true;
        Some(candidate)
    }

    /// After acquiring the shared host lock and before running mtr: recheck
    /// the rolling 30 s trigger at `started_at_ms`, verify the episode is
    /// still untraced and budgets still allow, then consume the per-episode
    /// and hourly budgets at the actual trace start.
    pub fn begin_after_lock(&mut self, candidate: &Candidate, started_at_ms: i64) -> bool {
        if !self.enabled || !self.is_allowed(&candidate.peer, candidate.family) {
            return false;
        }
        let key = (candidate.peer.clone(), candidate.family);
        let Some(state) = self.peers.get_mut(&key) else {
            return false;
        };
        while state
            .rolling
            .front()
            .is_some_and(|o| started_at_ms.saturating_sub(o.at_ms) > EARLY_WINDOW_MS)
        {
            state.rolling.pop_front();
        }
        let sent = state.rolling.len() as u32;
        let lost_count = state.rolling.iter().filter(|o| o.lost).count() as u32;
        if sent < EARLY_MIN_SENT
            || lost_count < EARLY_MIN_LOST
            || u64::from(lost_count) * 100 < EARLY_MIN_LOSS_PCT * u64::from(sent)
        {
            self.last_status = Some("Stale".into());
            return false;
        }
        while state
            .hourly_starts
            .front()
            .is_some_and(|t| started_at_ms.saturating_sub(*t) >= HOUR_MS)
        {
            state.hourly_starts.pop_front();
        }
        while self
            .agent_hourly_starts
            .front()
            .is_some_and(|t| started_at_ms.saturating_sub(*t) >= HOUR_MS)
        {
            self.agent_hourly_starts.pop_front();
        }
        if state.hourly_starts.len() >= MAX_EARLY_PER_PEER_HOUR
            || self.agent_hourly_starts.len() >= MAX_EARLY_PER_AGENT_HOUR
        {
            return false;
        }
        let Some(episode) = state.active.as_mut() else {
            return false;
        };
        if episode.key != candidate.episode_key || episode.traced {
            return false;
        }
        episode.traced = true;
        state.hourly_starts.push_back(started_at_ms);
        self.agent_hourly_starts.push_back(started_at_ms);
        self.last_status = Some("Started".into());
        true
    }

    /// Early trace found the host lock held: no mtr, no episode/hourly
    /// budget consumed.
    pub fn local_busy(&mut self, candidate: &Candidate) {
        self.running = false;
        self.last_status = Some(format!(
            "LocalBusy: {}->{} {}",
            self.source_metro,
            candidate.peer,
            Self::family_str(candidate.family)
        ));
    }

    pub fn finish_running(&mut self) {
        self.running = false;
    }

    #[allow(dead_code)]
    pub fn is_running(&self) -> bool {
        self.running
    }
}

/// Pending selection order: a strictly worse network candidate (higher
/// trailing loss %, then higher lost count) replaces the single bounded
/// pending slot; on an exact tie the Metro name prefers ascending (`ams`
/// before `fra`) and IPv4 before IPv6. `Greater` means `a` should replace `b`.
fn cmp_candidate_severity(a: &Candidate, b: &Candidate) -> std::cmp::Ordering {
    a.loss_pct
        .total_cmp(&b.loss_pct)
        .then_with(|| a.lost.cmp(&b.lost))
        .then_with(|| b.peer.cmp(&a.peer))
        .then_with(|| {
            let fa = match a.family {
                Family::Ipv4 => 4,
                Family::Ipv6 => 6,
            };
            let fb = match b.family {
                Family::Ipv4 => 4,
                Family::Ipv6 => 6,
            };
            fb.cmp(&fa)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pingmesh_export::{Limits, Peer};

    fn config(early: bool, peers: &[&str]) -> AgentConfig {
        AgentConfig {
            metro: "ams".into(),
            tcp_port: 7070,
            udp_port: 7071,
            peers: peers
                .iter()
                .map(|m| Peer {
                    metro: (*m).into(),
                    ipv4: Some("203.0.113.9".parse().unwrap()),
                    ipv6: None,
                })
                .collect(),
            limits: Limits::default(),
            firewall: None,
            early_traces: Some(early),
        }
    }

    fn tracker(peers: &[&str]) -> EarlyTracker {
        let mut t = EarlyTracker::new();
        t.set_config(&config(true, peers));
        t
    }

    fn burst(
        t: &mut EarlyTracker,
        peer: &str,
        protocol: Protocol,
        sent: u32,
        lost: u32,
        at_ms: i64,
    ) -> i64 {
        let mut last = at_ms;
        for i in 0..sent {
            last = at_ms + i64::from(i) * 100;
            t.observe(peer, Family::Ipv4, protocol, i < lost, last);
        }
        last
    }

    fn single_peer(t: &EarlyTracker) -> &PeerState {
        t.peers.values().next().unwrap()
    }

    #[test]
    fn disabled_and_icmp_or_payload_never_trigger() {
        let mut off = EarlyTracker::new();
        off.set_config(&config(false, &["fra"]));
        let end = burst(&mut off, "fra", Protocol::Tcp, 30, 30, 1_766_102_400_000);
        assert!(off.poll_pending(end).is_none());

        let mut t = tracker(&["fra"]);
        let end = burst(&mut t, "fra", Protocol::Icmp, 30, 30, 1_766_102_400_000);
        burst(&mut t, "fra", Protocol::Payload, 30, 30, 1_766_102_400_000);
        assert!(t.poll_pending(end).is_none());
    }

    #[test]
    fn trigger_needs_eight_sent_four_lost_five_percent_and_pools_tcp_stamp() {
        let t0 = 1_766_102_400_000;
        // 7 sent: below sent threshold.
        let mut t = tracker(&["fra"]);
        let end = burst(&mut t, "fra", Protocol::Tcp, 7, 7, t0);
        assert!(t.poll_pending(end).is_none());
        // 8 sent with only 3 lost: below lost threshold.
        let mut t = tracker(&["fra"]);
        let end = burst(&mut t, "fra", Protocol::Tcp, 8, 3, t0);
        assert!(t.poll_pending(end).is_none());
        // 4 of 84 = 4.76%, below 5% even with sent>=8 and lost>=4.
        let mut t = tracker(&["fra"]);
        burst(&mut t, "fra", Protocol::Tcp, 80, 0, t0);
        let end = burst(&mut t, "fra", Protocol::Stamp, 4, 4, t0);
        assert!(t.poll_pending(end).is_none(), "4/84 is below 5%");
        // 4 of 80 = exactly 5% with sent>=8 and lost>=4.
        let mut t = tracker(&["fra"]);
        burst(&mut t, "fra", Protocol::Tcp, 76, 0, t0);
        let end = burst(&mut t, "fra", Protocol::Stamp, 4, 4, t0);
        assert!(t.poll_pending(end).is_some(), "4/80 = 5% with lost>=4");
    }

    #[test]
    fn blr_one_of_sixty_is_negative_control_and_unconfigured_peer_ignored() {
        let t0 = 1_766_102_400_000;
        let mut t = tracker(&["fra"]);
        burst(&mut t, "fra", Protocol::Tcp, 59, 0, t0);
        t.observe("fra", Family::Ipv4, Protocol::Tcp, true, t0 + 5_900);
        assert!(
            t.poll_pending(t0 + 6_000).is_none(),
            "1/60 must not trigger"
        );
        let mut t = tracker(&["fra"]);
        let end = burst(&mut t, "sgp", Protocol::Tcp, 30, 30, t0);
        assert!(t.poll_pending(end).is_none(), "unconfigured peer ignored");
    }

    #[test]
    fn one_early_per_episode_then_new_episode_after_120s_healthy() {
        let mut t = tracker(&["fra"]);
        let t0 = 1_766_102_400_000;
        let end = burst(&mut t, "fra", Protocol::Tcp, 30, 30, t0);
        let c = t.poll_pending(end).unwrap();
        assert!(t.begin_after_lock(&c, end));
        t.finish_running();
        // Continuing loss in same episode must not trigger again.
        let end = burst(&mut t, "fra", Protocol::Tcp, 30, 30, t0 + 60_000);
        assert!(t.poll_pending(end).is_none(), "one per episode");
        // Two complete non-lossy bins end the episode.
        burst(&mut t, "fra", Protocol::Tcp, 10, 0, t0 + 120_000);
        burst(&mut t, "fra", Protocol::Tcp, 10, 0, t0 + 180_000);
        // New burst after >1h since first start (also new episode).
        let end = burst(&mut t, "fra", Protocol::Tcp, 30, 30, t0 + 3_700_000);
        assert!(
            t.poll_pending(end).is_some(),
            "new episode after healthy gap"
        );
    }

    #[test]
    fn chronic_peer_consumes_one_hourly_budget_leaving_new_peer_and_agent_cap() {
        let mut t = tracker(&["fra", "lon", "sgp", "nyc"]);
        let t0 = 1_766_102_400_000;
        // Chronic peer triggers, gets one trace.
        let end = burst(&mut t, "fra", Protocol::Tcp, 30, 30, t0);
        let c = t.poll_pending(end).unwrap();
        assert!(t.begin_after_lock(&c, end));
        t.finish_running();
        // Same peer new episode within the hour: blocked by peer/hour budget.
        burst(&mut t, "fra", Protocol::Tcp, 10, 0, t0 + 120_000);
        burst(&mut t, "fra", Protocol::Tcp, 10, 0, t0 + 180_000);
        let end = burst(&mut t, "fra", Protocol::Tcp, 30, 30, t0 + 240_000);
        assert!(t.poll_pending(end).is_none(), "peer/hour cap");
        // New peers still get the remaining two agent/hour slots.
        let end = burst(&mut t, "lon", Protocol::Tcp, 30, 30, t0 + 300_000);
        let c = t.poll_pending(end).unwrap();
        assert!(t.begin_after_lock(&c, end));
        t.finish_running();
        let end = burst(&mut t, "sgp", Protocol::Tcp, 30, 30, t0 + 360_000);
        let c = t.poll_pending(end).unwrap();
        assert!(t.begin_after_lock(&c, end));
        t.finish_running();
        // Fourth burst is over the 3/Agent/hour cap.
        let end = burst(&mut t, "nyc", Protocol::Tcp, 30, 30, t0 + 420_000);
        assert!(t.poll_pending(end).is_none(), "Agent/hour cap");
        // After an hour from the first trace, budget frees again.
        let end = burst(&mut t, "nyc", Protocol::Tcp, 30, 30, t0 + HOUR_MS + 1);
        assert!(t.poll_pending(end).is_some());
    }

    #[test]
    fn stamp_only_storm_is_bounded_and_picks_worst_pending() {
        let mut t = tracker(&["fra", "lon"]);
        let t0 = 1_766_102_400_000;
        // STAMP-only storm: only STAMP lost, TCP clean.
        for i in 0..300 {
            let ts = t0 + i * 1000;
            t.observe("fra", Family::Ipv4, Protocol::Tcp, false, ts);
            t.observe("fra", Family::Ipv4, Protocol::Stamp, true, ts);
        }
        // A worse candidate (100% loss vs 50%) to lon replaces pending.
        let end = burst(&mut t, "lon", Protocol::Tcp, 30, 30, t0 + 299_000);
        let c = t.poll_pending(end).unwrap();
        assert_eq!(c.peer, "lon");
        assert!(t.begin_after_lock(&c, end));
        t.finish_running();
        // More storm on fra cannot trigger >1/hour for fra and only 3/Agent.
        assert!(t.poll_pending(end + 1000).is_none());
    }

    #[test]
    fn continuing_stamp_only_storm_stays_bounded_by_episode_and_hourly_budgets() {
        let peers = ["fra", "lon", "sgp", "nyc", "sea"];
        let mut t = tracker(&peers);
        let t0 = 1_766_102_400_000;
        let mut starts: Vec<(i64, String)> = Vec::new();
        // 90 minutes of continuing STAMP-only loss (TCP always clean), with a
        // two-minute healthy gap every ten minutes so new episodes recur.
        for sec in 0..(90 * 60) {
            let ts = t0 + sec * 1000;
            let healthy = (sec % 600) >= 480;
            for peer in peers {
                t.observe_at(peer, Family::Ipv4, Protocol::Tcp, false, ts, ts);
                t.observe_at(peer, Family::Ipv4, Protocol::Stamp, !healthy, ts, ts);
            }
            if let Some(c) = t.poll_pending(ts) {
                if t.begin_after_lock(&c, ts) {
                    starts.push((ts, c.peer.clone()));
                }
                t.finish_running();
            }
        }
        assert!(!starts.is_empty(), "the storm must actually trigger traces");
        assert!(
            starts.len() <= 2 * MAX_EARLY_PER_AGENT_HOUR,
            "storm must stay bounded by the Agent budget: {starts:?}"
        );
        for (start, peer) in &starts {
            let end = start + HOUR_MS;
            let within: Vec<_> = starts
                .iter()
                .filter(|(at, _)| *at >= *start && *at < end)
                .collect();
            assert!(
                within.len() <= MAX_EARLY_PER_AGENT_HOUR,
                "more than {} starts in one hour: {within:?}",
                MAX_EARLY_PER_AGENT_HOUR
            );
            let same_peer = within.iter().filter(|(_, p)| p == peer).count();
            assert!(
                same_peer <= MAX_EARLY_PER_PEER_HOUR,
                "peer {peer} started more than once in one hour: {within:?}"
            );
        }
    }

    #[test]
    fn local_busy_consumes_no_episode_or_hourly_budget() {
        let mut t = tracker(&["fra"]);
        let t0 = 1_766_102_400_000;
        let end = burst(&mut t, "fra", Protocol::Tcp, 30, 30, t0);
        let c = t.poll_pending(end).unwrap();
        t.local_busy(&c);
        assert!(!t.is_running());
        assert!(t.last_status.as_deref().unwrap().starts_with("LocalBusy"));
        // Same episode can try again and consume budget once lock is free.
        let end = burst(&mut t, "fra", Protocol::Tcp, 30, 30, end + 1000);
        let c2 = t.poll_pending(end).unwrap();
        assert!(t.begin_after_lock(&c2, end));
    }

    #[test]
    fn ended_burst_is_dropped_at_compare_and_poll_while_live_burst_is_chosen() {
        let mut t = tracker(&["fra", "lon"]);
        let t0 = 1_766_102_400_000;
        // Another trace is running while fra has a short 100% burst.
        t.running = true;
        burst(&mut t, "fra", Protocol::Tcp, 30, 30, t0);
        // fra is clean for the next 47 s.
        for s in 4..=51 {
            t.observe("fra", Family::Ipv4, Protocol::Tcp, false, t0 + s * 1000);
        }
        // lon keeps losing 50% throughout the last 30 s.
        for i in 0..30 {
            t.observe(
                "lon",
                Family::Ipv4,
                Protocol::Tcp,
                i % 2 == 0,
                t0 + 21_000 + i * 1000,
            );
        }
        t.running = false;
        let now = t0 + 52_000;
        let c = t.poll_pending(now).expect("live lon burst must be chosen");
        assert_eq!(c.peer, "lon", "ended fra burst must not displace live lon");
        t.finish_running();

        // A candidate whose burst ends before the lock is acquired is dropped
        // at poll and at begin_after_lock without consuming budgets.
        let mut t = tracker(&["fra"]);
        let end = burst(&mut t, "fra", Protocol::Tcp, 30, 30, t0);
        let c = t.poll_pending(end).unwrap();
        t.finish_running();
        assert!(!t.begin_after_lock(&c, end + 31_000));
        assert!(t.agent_hourly_starts.is_empty());
        assert!(single_peer(&t).hourly_starts.is_empty());

        let mut t = tracker(&["fra"]);
        burst(&mut t, "fra", Protocol::Tcp, 30, 30, t0);
        assert!(
            t.poll_pending(t0 + 40_000).is_none(),
            "ended burst dropped at poll"
        );
        assert_eq!(t.last_status.as_deref(), Some("Stale"));
    }

    #[test]
    fn bins_close_only_after_ping_timeout_are_bounded_and_keep_late_third_loss() {
        let t0 = 1_766_102_400_000; // minute-aligned
        let mut t = tracker(&["fra"]);
        // Two losses in the t0 bin.
        t.observe_at(
            "fra",
            Family::Ipv4,
            Protocol::Tcp,
            true,
            t0 + 10_000,
            t0 + 10_100,
        );
        t.observe_at(
            "fra",
            Family::Ipv4,
            Protocol::Tcp,
            true,
            t0 + 20_000,
            t0 + 20_100,
        );
        // A fast next-minute result creates the next bin but must not close
        // t0 before its Ping timeout deadline (t0 + 60 s + 900 ms).
        t.observe_at(
            "fra",
            Family::Ipv4,
            Protocol::Tcp,
            false,
            t0 + 60_100,
            t0 + 60_200,
        );
        assert!(single_peer(&t).bins.contains_key(&t0));
        // A third loss sent at :59.6 and timing out at :60.5 still belongs to t0.
        t.observe_at(
            "fra",
            Family::Ipv4,
            Protocol::Tcp,
            true,
            t0 + 59_600,
            t0 + 60_500,
        );
        // After the timeout deadline, t0 closes with three lost of three sent
        // and starts a lossy episode.
        t.observe_at(
            "fra",
            Family::Ipv4,
            Protocol::Tcp,
            false,
            t0 + 60_600,
            t0 + 61_000,
        );
        {
            let state = single_peer(&t);
            assert!(!state.bins.contains_key(&t0), "closed bin removed");
            assert!(state.active.is_some(), "late third loss made t0 lossy");
            assert!(state.bins.len() <= 2);
        }
        // A result arriving after its bin closed is discarded, not recreated.
        t.observe_at(
            "fra",
            Family::Ipv4,
            Protocol::Tcp,
            true,
            t0 + 59_700,
            t0 + 62_000,
        );
        let state = single_peer(&t);
        assert!(
            !state.bins.contains_key(&t0),
            "late result must not recreate bin"
        );
        assert!(state.bins.len() <= 2);
    }

    #[test]
    fn bins_stay_bounded_over_six_hundred_simulated_minutes() {
        let t0 = 1_766_102_400_000;
        let mut t = tracker(&["fra"]);
        for minute in 0..600 {
            let ts = t0 + minute * 60_000 + 100;
            t.observe_at("fra", Family::Ipv4, Protocol::Tcp, false, ts, ts);
            assert!(
                single_peer(&t).bins.len() <= 2,
                "bins leaked at minute {minute}: {}",
                single_peer(&t).bins.len()
            );
        }
    }
}
