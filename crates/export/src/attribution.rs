//! Which direction a lost STAMP Ping went missing in (ticket 28).
//!
//! Shared by the Agent's sender model and the black-box test harness, so
//! the tests cannot drift from the production attribution rules.

use std::collections::HashSet;

use crate::LossDirection;

/// What an answered STAMP Ping can say about how many of its session's
/// Pings the far Probe has reflected.
///
/// [`ReflectedCount::Absent`] and [`ReflectedCount::Untrusted`] both export as no
/// stored count, but they are not the same thing: an absent count is an
/// ordinary "nothing has come back yet" that a later answer may fill in,
/// while an untrusted count means the far Probe's numbers went impossible
/// on this session. A Window holding a stale count from before that point
/// must forget it, not keep exporting it as if it were still true.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReflectedCount {
    /// No answer has come back on this session yet, so there is no count
    /// to report. Ordinary absence, not a rejected count.
    Absent,
    /// The far Probe has reflected this many of the session's Pings. A
    /// floor: it counts up to the last answered Ping, so Pings sent after
    /// that one are not in it.
    Count(u32),
    /// The far Probe's count stopped being believable on this session.
    /// Whatever count the Window already held is stale and must be
    /// dropped, and no later count of this session can restore it.
    Untrusted,
}

/// One lost Ping of a session and the direction a later answer settled it
/// in. [`LossDirection::Unknown`] is a settlement like any other: it says
/// the question was asked and could not be answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settled {
    /// Which Ping of its session (a session numbers them from 0).
    pub sequence_number: u32,
    pub direction: LossDirection,
}

/// Which direction the lost Pings of one STAMP session went missing in.
///
/// The far Probe's Session-Reflector counts the Pings it reflects on a
/// session and puts that count in every answer (ADR-0013, ticket 27).
/// Between two answered Pings, then, two gaps are known: how many Pings
/// this Probe sent in between, and how many of them the far Probe
/// counted. If it counted none of them, none arrived and they went missing
/// **Forward**; if it counted all of them, they all arrived and their
/// answers went missing, which is **Reverse**.
///
/// Anything else is not guessed at:
///
/// - **A run of consecutive losses it counted some of.** The count says
///   how many got through and nothing says which, so each Ping of the run
///   is [`LossDirection::Unknown`]. The number that got through is still
///   reported, as [`Attributor::reflected`].
/// - **A Ping lost as the last of its Window.** A session lasts one Window
///   (ADR-0013), so no later answer of it can ever settle that Ping: only
///   the next Window's first answer could, and that is a different session
///   with a count of its own. It stays Unknown for good.
/// - **A far end whose count cannot be believed.** It can never have
///   reflected more of this session's Pings than were sent, so a count
///   that outruns this Probe's own numbering is not about this session —
///   an ephemeral source port reused while the far end still held state
///   for it, say. Nor can it have reflected fewer than the late answers
///   this Probe actually saw. Nothing is settled from it, and no reflected
///   count is reported.
/// - **A reply that arrives after its Ping's timeout.** The far Probe did
///   reflect that Ping and its answer did come back, only late. It is
///   settled [`LossDirection::Unknown`], never Reverse, because the delay
///   could have been on either path.
///
/// What it cannot see: RFC 8762 lets a Session-Reflector be stateless,
/// echoing the sender's sequence number instead of counting, and nothing
/// on the wire says which kind answered (there is no Session ID without
/// RFC 8972 TLVs). A stateless far end's echo rises exactly as our own
/// numbering does, so every loss would read as Reverse. Every Probe's
/// reflector is stateful from ticket 27 and an older one answers nothing
/// at all, so inside the Mesh the case does not arise.
///
/// Nor can a count-only sender separate a duplicate packet or a far-end
/// restart/eviction from ordinary loss when the bad count stays inside the
/// believable range: a duplicate that offsets a lost Ping, or a restarted
/// reflector that counts the losses it did reflect with a lower number,
/// produces the same wire transcript as legitimate loss and no error on
/// the counter. Those cases can mislabel direction and report an
/// in-bounds count that is off by the duplicate/restart; only per-Ping
/// identities and reflector-side dedup (RFC 8972 Session ID/TLVs) could
/// tell them apart.
pub struct Attributor {
    /// The last answered Ping: its sequence number and the count the far
    /// Probe sent with it. `(-1, -1)` before the first answer, which is
    /// the session's own start: nothing sent, nothing reflected.
    anchor: (i64, i64),
    /// Pings lost since the anchor, in order: what the next answer settles.
    pending: Vec<u32>,
    /// Pending Pings for which a late answer was actually seen. They
    /// reached the far Probe and its answer did come back, so their
    /// direction is never guessed from the count: it is Unknown.
    late: HashSet<u32>,
    /// Pings already settled as Forward or Reverse, so a late answer that
    /// arrives afterwards can correct them back to Unknown.
    attributed: HashSet<u32>,
    /// False once the far Probe's count has said something impossible.
    believable: bool,
}

impl Attributor {
    /// A session with nothing sent yet.
    pub fn new() -> Attributor {
        Attributor {
            anchor: (-1, -1),
            pending: Vec::new(),
            late: HashSet::new(),
            attributed: HashSet::new(),
            believable: true,
        }
    }

    /// Records that the Ping numbered `sequence_number` was never
    /// answered. It is settled by the next answer, or never.
    pub fn lost(&mut self, sequence_number: u32) {
        self.pending.push(sequence_number);
    }

    /// Records that a reply for `sequence_number` arrived after that
    /// Ping's timeout: the far Probe reflected it and its answer came back
    /// late. It is a real reply, not loss on one guessed direction, so if
    /// it is still pending the next answer settles it Unknown; if it was
    /// already settled Forward or Reverse, the correction is returned.
    pub fn late(&mut self, sequence_number: u32) -> Option<Settled> {
        if self.pending.contains(&sequence_number) {
            self.late.insert(sequence_number);
            return None;
        }
        self.attributed.remove(&sequence_number).then_some(Settled {
            sequence_number,
            direction: LossDirection::Unknown,
        })
    }

    /// Records an answer to the Ping numbered `sequence_number` carrying
    /// the far Probe's count `reflected` (the number of this session's
    /// Pings it had already reflected), and settles every Ping lost since
    /// the last answer.
    pub fn answered(&mut self, sequence_number: u32, reflected: u32) -> Vec<Settled> {
        let (sent, counted) = (i64::from(sequence_number), i64::from(reflected));
        let (anchor_sent, anchor_counted) = self.anchor;
        // Pings sent since the last answer, and how many of them the far
        // Probe counted. Both gaps exclude the two answered Pings
        // themselves, which arrived by definition.
        let sent_between = sent - anchor_sent - 1;
        let counted_between = counted - anchor_counted - 1;
        let late_between = self
            .pending
            .iter()
            .filter(|sequence_number| self.late.contains(sequence_number))
            .count() as i64;
        // What the far Probe cannot be saying, if it is counting this
        // session's Pings: that it has reflected more than were sent, or
        // that it went backwards, or that it counted more Pings between
        // the two answers than this Probe sent between them, or that it
        // counted fewer than the late answers this Probe actually saw.
        let believable = counted <= sent
            && sent > anchor_sent
            && counted > anchor_counted
            && (0..=sent_between).contains(&counted_between)
            && counted_between >= late_between
            && sent_between == self.pending.len() as i64;
        self.believable &= believable;
        // Late-answered Pings are already known to have reached the far
        // Probe; their direction is Unknown, not Reverse. Take them out of
        // the unobserved loss run before comparing the counts.
        let unobserved_between = sent_between - late_between;
        let unobserved_counted = counted_between - late_between;
        let direction_for = |sequence_number: u32| -> LossDirection {
            if !self.believable || self.late.contains(&sequence_number) {
                LossDirection::Unknown
            } else if unobserved_counted == 0 {
                // It counted none of the truly lost: none arrived.
                LossDirection::Forward
            } else if unobserved_counted == unobserved_between {
                // It counted all of them: their answers went missing.
                LossDirection::Reverse
            } else {
                // It counted some of them, and nothing says which.
                LossDirection::Unknown
            }
        };
        let settled: Vec<Settled> = self
            .pending
            .drain(..)
            .map(|sequence_number| Settled {
                sequence_number,
                direction: direction_for(sequence_number),
            })
            .collect();
        self.late.clear();
        for settlement in &settled {
            if settlement.direction != LossDirection::Unknown {
                self.attributed.insert(settlement.sequence_number);
            }
        }
        self.anchor = (sent, counted);
        settled
    }

    /// What this session's answers say about the far Probe's reflected
    /// count. [`ReflectedCount::Absent`] before any answer, [`ReflectedCount::Count`]
    /// while its count is believable, and [`ReflectedCount::Untrusted`] once it
    /// has said something impossible (including after a far-end restart
    /// or a late answer).
    ///
    /// A floor: it counts up to the last answered Ping, so Pings sent
    /// after that one are not in it.
    pub fn reflected(&self) -> ReflectedCount {
        if !self.believable {
            return ReflectedCount::Untrusted;
        }
        match u32::try_from(self.anchor.1 + 1).ok().filter(|n| *n > 0) {
            Some(count) => ReflectedCount::Count(count),
            None => ReflectedCount::Absent,
        }
    }
}

impl Default for Attributor {
    fn default() -> Attributor {
        Attributor::new()
    }
}
