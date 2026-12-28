//! Window aggregator: Ping results in, complete [`Window`]s out.

use std::collections::BTreeMap;

use pingmesh_export::{
    FORMAT_VERSION, Family, LossDirection, LostCause, LostPing, PairWindow, ProbeHealth, Protocol,
    WINDOW_SECS, Window, sparse_add,
};

use crate::stamp::{OneWay, ReflectedCount};

/// One Ping's outcome.
pub struct PingResult {
    /// Unix seconds at which the Ping was sent; picks its Window.
    pub sent_at: i64,
    pub src_metro: String,
    pub dst_metro: String,
    pub family: Family,
    pub protocol: Protocol,
    /// Round-trip time in microseconds, or None if unanswered.
    pub rtt_us: Option<u64>,
    /// Unix milliseconds at which the Ping was sent: the time of its
    /// lost-Ping record, if it is lost.
    pub sent_at_ms: i64,
    /// The Ping's flow: see [`LostPing::src_port`].
    pub src_port: Option<u16>,
    /// Why it was lost, if it was.
    pub cause: Option<LostCause>,
    /// STAMP only: which Ping of its session this was ([`crate::stamp`]
    /// numbers them from 0), so that a later answer of that session can
    /// say which direction it went missing in.
    pub sequence_number: Option<u32>,
    /// STAMP only: what the far Probe's reflected count is for this
    /// Ping's session. A [`ReflectedCount::Untrusted`] reading clears any
    /// count the Pair's Window already holds: it is stale, not a count.
    pub reflected: ReflectedCount,
    /// STAMP only: what an answered Ping says about each direction on its
    /// own (ticket 29). `None` for every other protocol, a lost Ping, and
    /// an answer whose timestamps could not be believed.
    pub one_way: Option<OneWay>,
}

/// Which direction a lost STAMP Ping went missing in, as a later answer of
/// its session settled it (see [`crate::stamp::Attributor`]).
///
/// The Ping is already recorded by then — it was recorded as
/// [`LossDirection::Unknown`] when it was lost — so this names it again:
/// the Pair, the Mesh, the session (its source port) and its number in
/// that session.
pub struct Settlement {
    /// Unix seconds at which the **answer** that settled it was sent. A
    /// STAMP session lasts exactly one Window, so that is the Window the
    /// Ping it settles is in.
    pub sent_at: i64,
    pub dst_metro: String,
    pub family: Family,
    /// The session's source port, which is the session.
    pub src_port: Option<u16>,
    pub sequence_number: u32,
    pub direction: LossDirection,
}

#[derive(Default)]
pub struct Aggregator {
    open: BTreeMap<i64, OpenWindow>,
    /// Windows starting before this have been taken by [`Self::take_ended`] and are closed for
    /// good: a result that arrives for one is dropped, not allowed to open it again.
    closed_before: i64,
    /// The Probe's health in Windows that have ended, until they are taken.
    health: BTreeMap<i64, ProbeHealth>,
}

struct OpenWindow {
    metro: String,
    pairs: BTreeMap<(String, Family, Protocol), OpenPair>,
    lost_pings: Vec<Lost>,
}

/// One Pair's Window while it is being aggregated, with what its STAMP
/// reflected count currently rests on.
struct OpenPair {
    pair: PairWindow,
    reflected: PairReflected,
}

/// How a Pair Window's reflected count is being tracked.
///
/// A single Pair Window can receive Pings from more than one STAMP session
/// (the peer's address or port changed mid-Window, say), so the summary is
/// kept per session (its source port) and summed, never a stale maximum
/// from whichever session happened to have the highest count. Once any
/// session's count becomes unbelievable, the whole Pair Window's summary
/// is untrusted: only `None` may be exported for it, and no later believable
/// session can restore a stale count.
enum PairReflected {
    /// No STAMP answer has reported a count for this Pair yet. An ordinary
    /// absence, distinct from [`PairReflected::Untrusted`].
    Absent,
    /// The latest count each session (by source port) reported.
    Sessions(BTreeMap<Option<u16>, u32>),
    /// Some session's count became unbelievable: no count is exported for
    /// this Pair Window.
    Untrusted,
}

impl OpenPair {
    /// Turns this open Pair into its exported form, deriving the Window's
    /// summary count from its sessions. A summary that would contradict the
    /// Pair's own sent/answered counts is withheld rather than exported.
    fn into_pair_window(self) -> PairWindow {
        let mut pair = self.pair;
        pair.reflected = match self.reflected {
            PairReflected::Absent | PairReflected::Untrusted => None,
            PairReflected::Sessions(sessions) => {
                let total: u64 = sessions.values().map(|&count| u64::from(count)).sum();
                u32::try_from(total)
                    .ok()
                    .filter(|total| pair.answered <= *total && *total <= pair.sent)
            }
        };
        pair
    }
}

/// A lost-Ping record while its Window is open, with what is needed to
/// find it again when a later answer settles its direction.
struct Lost {
    record: LostPing,
    /// STAMP only: which Ping of its session it was.
    sequence_number: Option<u32>,
}

/// A direction's reading in the microseconds the histograms count. A
/// reading below zero — the two clocks disagreeing by more than the path's
/// delay — is counted as zero, which lands in the lowest bucket: a
/// histogram of delays has no bucket for less than nothing, and the last
/// bucket takes everything above its edge in the same way. Dropping the
/// Ping instead would leave the two histograms counting different Pings.
fn delay_us(ns: i64) -> u64 {
    u64::try_from(ns / 1000).unwrap_or(0)
}

/// Start of the Window holding Unix time `t`.
pub fn window_start(t: i64) -> i64 {
    t.div_euclid(WINDOW_SECS) * WINDOW_SECS
}

impl Aggregator {
    /// Adds a Ping's outcome to its Window. Returns false, recording nothing, if that Window has
    /// already been taken: its result came in later than [`crate::run`]'s grace period (the
    /// runtime stalled, or the clock stepped back). Recording it would open the same Window again
    /// with this one Ping in it, and that Window would replace the complete one when it is stored
    /// and again at the Controller, reading as "1 sent, none answered" for the Pair.
    #[must_use]
    pub fn record(&mut self, ping: PingResult) -> bool {
        if window_start(ping.sent_at) < self.closed_before {
            return false;
        }
        let window = self
            .open
            .entry(window_start(ping.sent_at))
            .or_insert_with(|| OpenWindow {
                metro: ping.src_metro.clone(),
                pairs: BTreeMap::new(),
                lost_pings: Vec::new(),
            });
        window.metro = ping.src_metro;
        let open_pair = window
            .pairs
            .entry((ping.dst_metro.clone(), ping.family, ping.protocol))
            .or_insert_with(|| OpenPair {
                pair: PairWindow {
                    dst: ping.dst_metro.clone(),
                    family: ping.family,
                    protocol: ping.protocol,
                    sent: 0,
                    answered: 0,
                    histogram: Vec::new(),
                    reflected: None,
                    forward_histogram: Vec::new(),
                    reverse_histogram: Vec::new(),
                },
                reflected: PairReflected::Absent,
            });
        open_pair.pair.sent += 1;
        match ping.reflected {
            ReflectedCount::Absent => {}
            ReflectedCount::Untrusted => {
                // A stale count must not survive: whatever this Pair Window
                // had collected for the lost session is no longer a count.
                open_pair.reflected = PairReflected::Untrusted;
                open_pair.pair.reflected = None;
            }
            ReflectedCount::Count(count) => {
                if matches!(open_pair.reflected, PairReflected::Untrusted) {
                    // Untrusted is sticky for this Pair Window: another
                    // session's believable count cannot make the stale
                    // summary trustworthy again.
                } else if matches!(open_pair.reflected, PairReflected::Absent) {
                    let mut sessions = BTreeMap::new();
                    sessions.insert(ping.src_port, count);
                    open_pair.reflected = PairReflected::Sessions(sessions);
                } else if let PairReflected::Sessions(sessions) = &mut open_pair.reflected {
                    // Within a session the far Probe's count only rises,
                    // and a Ping's result can be recorded out of order:
                    // keep the highest count for that session, then sum
                    // the sessions in `into_pair_window` rather than
                    // taking a stale maximum.
                    let held = sessions.entry(ping.src_port).or_insert(0);
                    *held = (*held).max(count);
                }
            }
        }
        let pair = &mut open_pair.pair;
        match ping.rtt_us {
            Some(rtt) => {
                pair.answered += 1;
                sparse_add(&mut pair.histogram, rtt);
                // Both directions or neither: they are read off the same
                // timestamps, and a histogram holding a Ping the other
                // does not would not be comparable with it.
                if let Some(one_way) = ping.one_way {
                    sparse_add(&mut pair.forward_histogram, delay_us(one_way.forward_ns));
                    sparse_add(&mut pair.reverse_histogram, delay_us(one_way.reverse_ns));
                }
            }
            None => window.lost_pings.push(Lost {
                record: LostPing {
                    at_ms: ping.sent_at_ms,
                    dst: ping.dst_metro,
                    family: ping.family,
                    protocol: ping.protocol,
                    src_port: ping.src_port,
                    cause: ping.cause,
                    // Unknown until a later answer of the session settles
                    // it, and for good if none ever does: the one
                    // protocol that can tell always says so, and never
                    // guesses (ADR-0013).
                    direction: (ping.protocol == Protocol::Stamp).then_some(LossDirection::Unknown),
                },
                sequence_number: ping.sequence_number,
            }),
        }
        true
    }

    /// Settles which direction one already-recorded lost STAMP Ping went
    /// missing in. Does nothing if its Window has been taken, or if the
    /// Ping it names is not in it (it was never recorded as lost).
    pub fn settle(&mut self, settlement: Settlement) {
        let Some(window) = self.open.get_mut(&window_start(settlement.sent_at)) else {
            return;
        };
        // Newest first: an answer settles the Pings just before it.
        let Some(lost) = window.lost_pings.iter_mut().rev().find(|l| {
            l.sequence_number == Some(settlement.sequence_number)
                && l.record.protocol == Protocol::Stamp
                && l.record.dst == settlement.dst_metro
                && l.record.family == settlement.family
                && l.record.src_port == settlement.src_port
        }) else {
            return;
        };
        lost.record.direction = Some(settlement.direction);
    }

    /// The Probe's health over the Window starting at `start`. It goes into
    /// that Window when it is taken; a Window with no Pings is never taken,
    /// and the reading is dropped with the older ones.
    pub fn set_health(&mut self, start: i64, health: ProbeHealth) {
        self.health.insert(start, health);
    }

    /// Removes and returns, oldest first, every Window that ended at or
    /// before `before` (Unix seconds).
    pub fn take_ended(&mut self, before: i64) -> Vec<Window> {
        self.closed_before = self.closed_before.max(before - WINDOW_SECS + 1);
        let still_open = self.open.split_off(&(before - WINDOW_SECS + 1));
        let mut health = std::mem::take(&mut self.health);
        // Readings of Windows still open stay for when they end.
        self.health = health.split_off(&(before - WINDOW_SECS + 1));
        std::mem::replace(&mut self.open, still_open)
            .into_iter()
            .map(|(start, w)| {
                // Pings finish out of order; export them in time order.
                let mut lost_pings: Vec<LostPing> =
                    w.lost_pings.into_iter().map(|l| l.record).collect();
                lost_pings.sort_by(|a, b| {
                    (a.at_ms, &a.dst, a.family, a.protocol, a.src_port)
                        .cmp(&(b.at_ms, &b.dst, b.family, b.protocol, b.src_port))
                });
                Window {
                    version: FORMAT_VERSION,
                    metro: w.metro,
                    start,
                    pairs: w
                        .pairs
                        .into_values()
                        .map(OpenPair::into_pair_window)
                        .collect(),
                    lost_pings,
                    health: health.remove(&start),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ping(sent_at: i64, rtt_us: Option<u64>) -> PingResult {
        PingResult {
            sent_at,
            src_metro: "ams".into(),
            dst_metro: "fra".into(),
            family: Family::Ipv4,
            protocol: Protocol::Tcp,
            rtt_us,
            sent_at_ms: sent_at * 1000,
            src_port: Some(40000),
            cause: rtt_us.is_none().then_some(LostCause::Timeout),
            sequence_number: None,
            reflected: ReflectedCount::Absent,
            one_way: None,
        }
    }

    /// An answered STAMP Ping with these readings, in microseconds.
    fn stamp_answered(sent_at: i64, rtt_us: u64, forward_us: i64, reverse_us: i64) -> PingResult {
        PingResult {
            protocol: Protocol::Stamp,
            sequence_number: Some(sent_at as u32),
            one_way: Some(OneWay {
                forward_ns: forward_us * 1000,
                reverse_ns: reverse_us * 1000,
            }),
            ..ping(sent_at, Some(rtt_us))
        }
    }

    /// Criterion 1 at the Aggregator: an answered STAMP Ping's two
    /// directions are counted into histograms of their own, in the same
    /// sparse buckets as the round trip's, and leave the round-trip
    /// histogram exactly as it was.
    #[test]
    fn a_stamp_pings_two_directions_go_into_histograms_of_their_own_beside_the_round_trip() {
        let mut a = Aggregator::default();
        // Forward 23 ms, 23 ms, 30 ms; Reverse always 7 ms.
        assert!(a.record(stamp_answered(120, 30_000, 23_000, 7_000)));
        assert!(a.record(stamp_answered(121, 30_000, 23_000, 7_000)));
        assert!(a.record(stamp_answered(122, 37_000, 30_000, 7_000)));
        let w = &a.take_ended(180)[0];
        let pair = &w.pairs[0];
        assert_eq!(
            pair.histogram,
            pingmesh_export::sparse_from_rtts([30_000, 30_000, 37_000]),
            "the round-trip histogram is what it was"
        );
        assert_eq!(
            pair.forward_histogram,
            pingmesh_export::sparse_from_rtts([23_000, 23_000, 30_000])
        );
        assert_eq!(
            pair.reverse_histogram,
            pingmesh_export::sparse_from_rtts([7_000, 7_000, 7_000])
        );
    }

    /// A histogram of delays has no bucket for less than nothing, so a
    /// reading below zero goes in the lowest one, where the last bucket
    /// likewise takes everything above it. Both histograms still count
    /// the same Pings.
    #[test]
    fn a_direction_below_zero_is_counted_in_the_lowest_bucket_and_not_dropped() {
        let mut a = Aggregator::default();
        assert!(a.record(stamp_answered(120, 2_000, -3_000, 5_000)));
        let pair = &a.take_ended(180)[0].pairs[0];
        assert_eq!(pair.forward_histogram, [(0, 1)], "{pair:?}");
        assert_eq!(
            pair.reverse_histogram,
            pingmesh_export::sparse_from_rtts([5_000])
        );
    }

    /// Only a Ping with both readings is in either histogram, and only an
    /// answered STAMP Ping can have them: the Windows of every other
    /// protocol, and a STAMP Ping whose answer could not be read, carry no
    /// direction histogram at all.
    #[test]
    fn a_ping_with_no_direction_reading_is_in_the_round_trip_histogram_alone() {
        let mut a = Aggregator::default();
        assert!(a.record(ping(120, Some(20_000))));
        assert!(a.record(PingResult {
            protocol: Protocol::Stamp,
            sequence_number: Some(0),
            ..ping(121, Some(9_000))
        }));
        assert!(a.record(stamp_answered(122, 9_000, 4_000, 5_000)));
        let w = &a.take_ended(180)[0];
        let (tcp, stamp) = (&w.pairs[0], &w.pairs[1]);
        assert_eq!(
            (tcp.protocol, stamp.protocol),
            (Protocol::Tcp, Protocol::Stamp)
        );
        assert!(tcp.forward_histogram.is_empty() && tcp.reverse_histogram.is_empty());
        assert_eq!(stamp.answered, 2, "both answered Pings are counted");
        assert_eq!(
            (
                stamp.forward_histogram.clone(),
                stamp.reverse_histogram.clone()
            ),
            (
                pingmesh_export::sparse_from_rtts([4_000]),
                pingmesh_export::sparse_from_rtts([5_000])
            ),
            "only the Ping that could be read is in them"
        );
    }

    #[test]
    fn a_result_for_a_window_already_taken_is_dropped_not_stored_as_a_new_window() {
        let mut a = Aggregator::default();
        for t in 120..180 {
            assert!(a.record(ping(t, Some(20_000))));
        }
        let taken = a.take_ended(180);
        assert_eq!(taken.len(), 1);
        assert_eq!((taken[0].start, taken[0].pairs[0].sent), (120, 60));
        // A Ping of that Window finishes late: it must not open Window 120 again.
        assert!(!a.record(ping(179, None)));
        assert!(a.take_ended(180).is_empty());
        // The next Window is unaffected.
        assert!(a.record(ping(181, Some(20_000))));
        assert_eq!(a.take_ended(300).len(), 1);
    }

    /// A lost STAMP Ping goes in as unknown and a later answer of its
    /// session names it; a lost Ping of any other protocol carries no
    /// direction at all, which is not the same thing.
    #[test]
    fn a_lost_stamp_ping_is_recorded_unknown_until_a_settlement_names_it() {
        let mut a = Aggregator::default();
        let stamp = |sent_at: i64, sequence_number: u32, rtt_us: Option<u64>| PingResult {
            protocol: Protocol::Stamp,
            sequence_number: Some(sequence_number),
            reflected: rtt_us.map_or(ReflectedCount::Absent, |_| ReflectedCount::Count(sequence_number + 1)),
            ..ping(sent_at, rtt_us)
        };
        assert!(a.record(stamp(120, 0, Some(9_000))));
        assert!(a.record(stamp(121, 1, None)));
        assert!(a.record(stamp(122, 2, Some(9_000))));
        // A TCP Ping lost in the same Window: no direction to tell.
        assert!(a.record(ping(123, None)));
        a.settle(Settlement {
            sent_at: 122,
            dst_metro: "fra".into(),
            family: Family::Ipv4,
            src_port: Some(40000),
            sequence_number: 1,
            direction: LossDirection::Forward,
        });

        let w = &a.take_ended(180)[0];
        let directions: Vec<(Protocol, Option<LossDirection>)> = w
            .lost_pings
            .iter()
            .map(|l| (l.protocol, l.direction))
            .collect();
        assert_eq!(
            directions,
            [
                (Protocol::Stamp, Some(LossDirection::Forward)),
                (Protocol::Tcp, None),
            ],
            "a settled STAMP Ping is named; a TCP one is never asked"
        );
        let stamp_pair = w
            .pairs
            .iter()
            .find(|p| p.protocol == Protocol::Stamp)
            .expect("a STAMP Pair");
        assert_eq!(
            stamp_pair.reflected,
            Some(3),
            "the highest count the far Probe sent: {stamp_pair:?}"
        );
    }

    /// Nothing settles it, so it stays unknown — never a guess, and never
    /// a record with no direction in it.
    #[test]
    fn a_lost_stamp_ping_nothing_settles_stays_unknown() {
        let mut a = Aggregator::default();
        assert!(a.record(PingResult {
            protocol: Protocol::Stamp,
            sequence_number: Some(0),
            reflected: ReflectedCount::Absent,
            ..ping(120, None)
        }));
        // A settlement for a Ping of another session leaves it alone.
        a.settle(Settlement {
            sent_at: 120,
            dst_metro: "fra".into(),
            family: Family::Ipv4,
            src_port: Some(49999),
            sequence_number: 0,
            direction: LossDirection::Reverse,
        });
        let w = &a.take_ended(180)[0];
        assert_eq!(w.lost_pings[0].direction, Some(LossDirection::Unknown));
        assert_eq!(w.pairs[0].reflected, None, "nothing came back to say");
    }

    #[test]
    fn a_window_still_open_keeps_accepting_results() {
        let mut a = Aggregator::default();
        assert!(a.record(ping(130, Some(1_000))));
        assert!(a.take_ended(150).is_empty()); // Window 120 ends at 180: not taken yet
        assert!(a.record(ping(170, None)));
        let w = &a.take_ended(180)[0];
        assert_eq!((w.pairs[0].sent, w.pairs[0].answered), (2, 1));
    }

    /// One answered STAMP Ping with the given reflected state.
    fn stamp_with(
        sent_at: i64,
        sequence_number: u32,
        src_port: u16,
        reflected: ReflectedCount,
    ) -> PingResult {
        PingResult {
            protocol: Protocol::Stamp,
            sequence_number: Some(sequence_number),
            src_port: Some(src_port),
            reflected,
            ..stamp_answered(sent_at, 9_000, 4_000, 5_000)
        }
    }

    /// A believable STAMP Window exports the far Probe's reflected count.
    #[test]
    fn a_stamp_window_reports_the_count_its_session_sent() {
        let mut a = Aggregator::default();
        for n in 0..20u32 {
            assert!(a.record(stamp_with(
                120 + i64::from(n),
                n,
                40000,
                ReflectedCount::Count(n + 1)
            )));
        }
        let w = &a.take_ended(180)[0];
        let pair = &w.pairs[0];
        assert_eq!(
            (pair.sent, pair.answered, pair.reflected),
            (20, 20, Some(20))
        );
    }

    /// The exact stale-20 case: a Window has 20 answered Pings with
    /// reflected 1..=20, then 30 more answered Pings whose session became
    /// unbelievable (`reflected: Untrusted`, the old `None`). The Window
    /// must not keep exporting the stale 20.
    #[test]
    fn a_window_does_not_keep_a_stale_reflected_count_after_its_session_becomes_untrusted()
    {
        let mut a = Aggregator::default();
        for n in 0..20u32 {
            assert!(a.record(stamp_with(
                120 + i64::from(n),
                n,
                40000,
                ReflectedCount::Count(n + 1)
            )));
        }
        for n in 20..50u32 {
            assert!(a.record(stamp_with(
                120 + i64::from(n),
                n,
                40000,
                ReflectedCount::Untrusted
            )));
        }
        let w = &a.take_ended(180)[0];
        let pair = &w.pairs[0];
        assert_eq!((pair.sent, pair.answered), (50, 50));
        assert_eq!(
            pair.reflected, None,
            "a stale count of 20 must not survive an unbelievable session"
        );
    }

    /// An ordinary absent count (a Ping that came before any answer) is
    /// not an untrusted count: it does not clear a later valid count, and
    /// a later answer can still supply one.
    #[test]
    fn an_absent_count_is_not_an_untrusted_one() {
        let mut a = Aggregator::default();
        // Loss before the session's first answer: absent, no count yet.
        assert!(a.record(PingResult {
            protocol: Protocol::Stamp,
            sequence_number: Some(0),
            src_port: Some(40000),
            rtt_us: None,
            cause: Some(LostCause::Timeout),
            reflected: ReflectedCount::Absent,
            ..ping(120, None)
        }));
        // The next answer supplies the count.
        assert!(a.record(stamp_with(121, 1, 40000, ReflectedCount::Count(2))));
        // Another absent reading (a lost Ping of a second session before
        // its first answer) leaves the valid count alone.
        assert!(a.record(PingResult {
            protocol: Protocol::Stamp,
            sequence_number: Some(0),
            src_port: Some(40001),
            rtt_us: None,
            cause: Some(LostCause::Timeout),
            reflected: ReflectedCount::Absent,
            ..ping(122, None)
        }));
        let w = &a.take_ended(180)[0];
        let pair = &w.pairs[0];
        assert_eq!(
            pair.reflected,
            Some(2),
            "only an untrusted count clears the summary; absent does not"
        );
    }

    /// A stale count is cleared even when the later untrusted Pings were
    /// lost rather than answered: the stale count would still satisfy
    /// `answered <= reflected <= sent`, so only honouring `Untrusted`
    /// itself removes it.
    #[test]
    fn a_window_drops_a_stale_count_even_when_later_pings_are_lost() {
        let mut a = Aggregator::default();
        for n in 0..20u32 {
            assert!(a.record(stamp_with(
                120 + i64::from(n),
                n,
                40000,
                ReflectedCount::Count(n + 1)
            )));
        }
        for n in 20..50u32 {
            assert!(a.record(PingResult {
                protocol: Protocol::Stamp,
                sequence_number: Some(n),
                src_port: Some(40000),
                rtt_us: None,
                cause: Some(LostCause::Timeout),
                reflected: ReflectedCount::Untrusted,
                ..ping(120 + i64::from(n), None)
            }));
        }
        let w = &a.take_ended(180)[0];
        let pair = &w.pairs[0];
        assert_eq!((pair.sent, pair.answered), (50, 20));
        assert_eq!(
            pair.reflected, None,
            "the stale reachable-bounds count of 20 must still be dropped"
        );
    }

    /// Once one session's count is untrusted, a later believable count
    /// from another session cannot restore a stale summary for the Window
    /// — even when the remaining believable counts would pass the
    /// sent/answered sanity bounds on their own.
    #[test]
    fn an_untrusted_count_is_sticky_within_the_pair_window() {
        let mut a = Aggregator::default();
        assert!(a.record(stamp_with(120, 0, 40000, ReflectedCount::Count(1))));
        // This Ping is lost (so answered stays 1, sent becomes 2).
        assert!(a.record(PingResult {
            protocol: Protocol::Stamp,
            sequence_number: Some(1),
            src_port: Some(40000),
            rtt_us: None,
            cause: Some(LostCause::Timeout),
            reflected: ReflectedCount::Untrusted,
            ..ping(121, None)
        }));
        // A second session's believable count would make the summed
        // summary 2 for 2 answered of 3 sent, which is in bounds.
        assert!(a.record(stamp_with(122, 0, 40001, ReflectedCount::Count(1))));
        let w = &a.take_ended(180)[0];
        let pair = &w.pairs[0];
        assert_eq!((pair.sent, pair.answered), (3, 2));
        assert_eq!(
            pair.reflected, None,
            "untrusted stays sticky: another session cannot restore a count"
        );
    }

    /// The duplicate-packet sequence at the Aggregator: [Ok(0), Ok(1),
    /// Ok(3), Ok(4)] makes the session untrusted, so the Window exports no
    /// reflected count instead of the stale count it saw before the
    /// duplicate.
    #[test]
    fn a_duplicated_packet_sequence_leaves_no_stale_count_in_the_window() {
        use crate::stamp::Attributor;

        let mut a = Aggregator::default();
        let mut attributor = Attributor::new();
        for (sequence_number, reflected) in [0u32, 1, 3, 4].into_iter().enumerate() {
            let sequence_number = sequence_number as u32;
            attributor.answered(sequence_number, reflected);
            assert!(a.record(stamp_with(
                120 + i64::from(sequence_number),
                sequence_number,
                40000,
                attributor.reflected(),
            )));
        }
        assert_eq!(attributor.reflected(), ReflectedCount::Untrusted);
        let w = &a.take_ended(180)[0];
        let pair = &w.pairs[0];
        assert_eq!((pair.sent, pair.answered), (4, 4));
        assert_eq!(pair.reflected, None);
    }

    /// A far Agent restarting mid-Window resets its count; the Window must
    /// export no stale count from before the restart, while the rest of
    /// the Window (its answered count and RTTs) stays intact.
    #[test]
    fn a_far_agent_restart_mid_window_leaves_no_stale_count() {
        use crate::stamp::Attributor;

        let mut a = Aggregator::default();
        let mut attributor = Attributor::new();
        // 20 answered Pings (counts 0..=19), then the restarted reflector
        // answers Ping 20 with count 0.
        for (sequence_number, reflected) in (0..20u32).map(|n| (n, n)).chain([(20, 0)]) {
            attributor.answered(sequence_number, reflected);
            assert!(a.record(stamp_with(
                120 + i64::from(sequence_number),
                sequence_number,
                40000,
                attributor.reflected(),
            )));
        }
        assert_eq!(attributor.reflected(), ReflectedCount::Untrusted);
        let w = &a.take_ended(180)[0];
        let pair = &w.pairs[0];
        assert_eq!((pair.sent, pair.answered), (21, 21));
        assert_eq!(
            pair.reflected, None,
            "the pre-restart count of 20 is stale and not exported"
        );
    }

    /// A peer address/port change mid-Window starts a second STAMP session
    /// for the same Pair. The Window sums the two sessions' counts rather
    /// than keeping the stale maximum of the first one.
    #[test]
    fn a_second_stamp_session_in_one_window_adds_its_count_not_a_stale_max() {
        let mut a = Aggregator::default();
        for n in 0..20u32 {
            assert!(a.record(stamp_with(
                120 + i64::from(n),
                n,
                40000,
                ReflectedCount::Count(n + 1)
            )));
        }
        for n in 0..10u32 {
            assert!(a.record(stamp_with(
                140 + i64::from(n),
                n,
                40001,
                ReflectedCount::Count(n + 1)
            )));
        }
        let w = &a.take_ended(180)[0];
        let pair = &w.pairs[0];
        assert_eq!((pair.sent, pair.answered), (30, 30));
        assert_eq!(
            pair.reflected,
            Some(30),
            "20 from the first session plus 10 from the second"
        );
    }

    /// If the second session (address/port changed mid-Window) becomes
    /// untrusted, the whole Pair Window drops its summary rather than
    /// keeping the first session's now-stale count.
    #[test]
    fn an_untrusted_second_session_drops_the_whole_windows_count() {
        let mut a = Aggregator::default();
        for n in 0..20u32 {
            assert!(a.record(stamp_with(
                120 + i64::from(n),
                n,
                40000,
                ReflectedCount::Count(n + 1)
            )));
        }
        assert!(a.record(stamp_with(140, 0, 40001, ReflectedCount::Count(1))));
        assert!(a.record(stamp_with(141, 1, 40001, ReflectedCount::Untrusted)));
        let w = &a.take_ended(180)[0];
        let pair = &w.pairs[0];
        assert_eq!((pair.sent, pair.answered), (22, 22));
        assert_eq!(pair.reflected, None);
    }
}
