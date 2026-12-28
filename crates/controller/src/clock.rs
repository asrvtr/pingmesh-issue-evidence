//! Clock correction and withholding gates for absolute one-way delay
//! (ADR-0015, ticket 30).
//!
//! A STAMP Pair's stored Forward histogram reads `d_AB + D` and its
//! Reverse histogram `d_BA - D`, where `D` is the destination Probe's
//! reported clock offset minus the source Probe's for that Window. Both
//! Probes export their offsets to the same Controller, so the Controller
//! corrects the two directions by `D`:
//!
//! - corrected Forward = raw Forward - D
//! - corrected Reverse = raw Reverse + D
//!
//! Their sum is unchanged (the `D` terms cancel), which is the corrected
//! round-trip time. The doubt left in each corrected direction is the
//! combined error of the two clock offsets (`thresholds.clock_error_ms`).
//!
//! The figures are withheld, never guessed at, when:
//!
//! 1. either Probe is Clock-suspect for that Window (its offset is over
//!    `thresholds.clock_suspect_offset_ms` in magnitude) — reason
//!    [`OneWayWithheld::ClockSuspect`];
//! 2. either Probe has no offset reading for that Window (unsynchronised,
//!    or an older Agent) — [`OneWayWithheld::ClockOffsetUnknown`];
//! 3. a raw direction's median sits in the lowest histogram bucket (where a
//!    genuinely negative reading has been clamped to zero, so the true value
//!    cannot be recovered), or a corrected direction is not positive, or the
//!    combined error is more than `thresholds.clock_error_fraction` of the
//!    smaller corrected direction — [`OneWayWithheld::ClockErrorTooLarge`].
//!
//! Gates are checked in that order. Boundaries publish: an offset equal
//! to the threshold is not Clock-suspect, and an error equal to the
//! fraction of the delay is not too large. Neither delay variation nor loss
//! direction passes through these gates (they have no clock term).

use crate::config::Thresholds;
use crate::pair::{OneWayAbsolute, OneWayWithheld};

/// Round a millisecond value to the microsecond, as the Controller's p50
/// does, so the two sums compare cleanly.
fn round_us(ms: f64) -> f64 {
    (ms * 1000.0).round() / 1000.0
}

fn withheld(reason: OneWayWithheld) -> OneWayAbsolute {
    OneWayAbsolute {
        forward_ms: None,
        reverse_ms: None,
        withheld: Some(reason),
    }
}

/// Correct a STAMP Window's raw Forward and Reverse medians (as the source
/// Probe measured them) by the two Probes' reported clock offsets, or say
/// why the absolute figures are withheld.
pub(crate) fn corrected_one_way(
    raw_forward_ms: f64,
    raw_reverse_ms: f64,
    raw_at_lowest_bucket: bool,
    source_offset_ms: Option<f64>,
    destination_offset_ms: Option<f64>,
    thresholds: &Thresholds,
) -> OneWayAbsolute {
    let over =
        |offset: Option<f64>| offset.is_some_and(|o| o.abs() > thresholds.clock_suspect_offset_ms);
    if over(source_offset_ms) || over(destination_offset_ms) {
        return withheld(OneWayWithheld::ClockSuspect);
    }
    let (Some(source), Some(destination)) = (source_offset_ms, destination_offset_ms) else {
        return withheld(OneWayWithheld::ClockOffsetUnknown);
    };
    // D = far clock minus near clock. The raw readings carry +D forward
    // and -D reverse (ADR-0015), so correcting subtracts D forward and
    // adds it reverse.
    let offset_difference = destination - source;
    let forward = round_us(raw_forward_ms - offset_difference);
    let reverse = round_us(raw_reverse_ms + offset_difference);
    let smaller = forward.min(reverse);
    // A raw median in the lowest bucket cannot be distinguished from a
    // negative reading the Agent clamped to zero: correcting that bucket's
    // midpoint by a negative D would publish a fabricated positive figure
    // instead of withholding (see ticket 30 / ADR-0015). Withhold it.
    if raw_at_lowest_bucket
        || forward <= 0.0
        || reverse <= 0.0
        || thresholds.clock_error_ms > thresholds.clock_error_fraction * smaller
    {
        return withheld(OneWayWithheld::ClockErrorTooLarge);
    }
    OneWayAbsolute {
        forward_ms: Some(forward),
        reverse_ms: Some(reverse),
        withheld: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thresholds(offset: f64, error: f64, fraction: f64) -> Thresholds {
        Thresholds {
            clock_suspect_offset_ms: offset,
            clock_error_ms: error,
            clock_error_fraction: fraction,
            ..Thresholds::default()
        }
    }

    #[test]
    fn the_offset_difference_corrects_both_directions_and_leaves_the_sum_alone() {
        // Far clock 3 ms ahead: raw Forward 233 (= 230 + 3), raw Reverse
        // 207 (= 210 - 3). The corrected path is long enough for the
        // default error gate (2 ms is under 10% of 210 ms).
        let t = thresholds(5.0, 2.0, 0.1);
        let a = corrected_one_way(233.0, 207.0, false, Some(-1.0), Some(2.0), &t);
        assert_eq!(a.forward_ms, Some(230.0));
        assert_eq!(a.reverse_ms, Some(210.0));
        assert_eq!(a.withheld, None);
        assert_eq!(a.forward_ms.unwrap() + a.reverse_ms.unwrap(), 440.0);
        // The reverse Pair reads its own Window from the other end: its
        // offsets swap and the raw readings carry -D, so correction runs
        // the other way and still recovers that Pair's own directions.
        let b = corrected_one_way(207.0, 233.0, false, Some(2.0), Some(-1.0), &t);
        assert_eq!((b.forward_ms, b.reverse_ms), (Some(210.0), Some(230.0)));
        assert_eq!(b.withheld, None);
    }

    #[test]
    fn gates_are_ordered_and_inclusive_at_the_boundary() {
        let publish = thresholds(5.0, 2.0, 0.1);
        // Offset exactly at the threshold is not Clock-suspect.
        let at = corrected_one_way(230.0, 230.0, false, Some(5.0), Some(-5.0), &publish);
        assert_eq!(at.withheld, None);
        // A suspect Probe wins over a missing offset on the other end.
        assert_eq!(
            corrected_one_way(230.0, 230.0, false, Some(5.1), None, &publish).withheld,
            Some(OneWayWithheld::ClockSuspect)
        );
        // Missing offset is unknown, not suspect.
        assert_eq!(
            corrected_one_way(230.0, 230.0, false, Some(0.0), None, &publish).withheld,
            Some(OneWayWithheld::ClockOffsetUnknown)
        );
        // Error exactly at the fraction publishes; a hair over withholds.
        let exact = thresholds(5.0, 2.0, 0.1);
        assert_eq!(
            corrected_one_way(20.0, 20.0, false, Some(0.0), Some(0.0), &exact).withheld,
            None
        );
        let over = thresholds(5.0, 2.0, 0.1);
        assert_eq!(
            corrected_one_way(19.99, 19.99, false, Some(0.0), Some(0.0), &over).withheld,
            Some(OneWayWithheld::ClockErrorTooLarge)
        );
        // A non-positive corrected direction is withheld too.
        assert_eq!(
            corrected_one_way(1.0, 230.0, false, Some(0.0), Some(5.0), &publish).withheld,
            Some(OneWayWithheld::ClockErrorTooLarge)
        );
        // A raw median in the lowest bucket may be a negative reading
        // clamped to zero; correcting its midpoint would invent a positive
        // delay (e.g. 0.05 - (-50) = 50.05 ms), so it is withheld even
        // when the error gate would pass.
        let loose_offset = thresholds(30.0, 2.0, 0.1);
        assert_eq!(
            corrected_one_way(0.05, 150.0, true, Some(25.0), Some(-25.0), &loose_offset).withheld,
            Some(OneWayWithheld::ClockErrorTooLarge)
        );
    }

    #[test]
    fn loosening_or_tightening_the_config_publishes_or_withholds_everything() {
        // Loose: error 0 publishes even a 2 ms path; unknown still withholds.
        let loose = thresholds(1e9, 0.0, 0.1);
        assert_eq!(
            corrected_one_way(2.0, 2.0, false, Some(0.0), Some(0.0), &loose).forward_ms,
            Some(2.0)
        );
        // Strict: fraction 0 with positive error withholds even a 230 ms path.
        let strict = thresholds(1e9, 0.001, 0.0);
        assert_eq!(
            corrected_one_way(230.0, 230.0, false, Some(0.0), Some(0.0), &strict).withheld,
            Some(OneWayWithheld::ClockErrorTooLarge)
        );
        // Threshold 0 makes any nonzero offset Clock-suspect.
        let zero = thresholds(0.0, 2.0, 0.1);
        assert_eq!(
            corrected_one_way(230.0, 230.0, false, Some(0.1), Some(0.0), &zero).withheld,
            Some(OneWayWithheld::ClockSuspect)
        );
    }
}
