//! Criterion 3: timestamps survive the wire format, including across the NTP era rollover.

use crate::{ClockFormat, PacketUnauthenticated, unix_nanos, wire_timestamp};

/// Unix time of the NTP era 0 to era 1 rollover: 2^32 - 2208988800, 2036-02-07 06:28:16 UTC.
const ROLLOVER: i64 = 2_085_978_496;

fn nanos(secs: i64, subsec: u32) -> i128 {
    i128::from(secs) * 1_000_000_000 + i128::from(subsec)
}

/// NTP carries 2^-32 s, so a round trip is exact to within a nanosecond; PTP is exact.
fn assert_close(format: ClockFormat, got: i128, want: i128) {
    let slack = if format == ClockFormat::NTP { 1 } else { 0 };
    assert!((got - want).abs() <= slack, "{format:?}: {got} != {want}");
}

#[test]
fn a_timestamp_survives_the_wire_in_both_formats() {
    for format in [ClockFormat::NTP, ClockFormat::PTP] {
        for (secs, subsec) in [
            (0, 0),
            (1, 1),
            (1_700_000_000, 123_456_789),
            (1_700_000_000, 999_999_999),
        ] {
            let wire = wire_timestamp(secs, subsec, format);
            let got = unix_nanos(wire, format, secs).expect("a valid timestamp");
            assert_close(format, got, nanos(secs, subsec));
        }
    }
}

#[test]
fn the_ntp_seconds_field_wraps_to_zero_at_the_era_rollover() {
    let before = wire_timestamp(ROLLOVER - 1, 0, ClockFormat::NTP);
    let at = wire_timestamp(ROLLOVER, 0, ClockFormat::NTP);
    assert_eq!(before >> 32, u64::from(u32::MAX));
    assert_eq!(at >> 32, 0);
}

#[test]
fn a_timestamp_either_side_of_the_rollover_decodes_to_the_right_era() {
    for (secs, subsec) in [
        (ROLLOVER - 1, 999_999_999),
        (ROLLOVER, 0),
        (ROLLOVER + 1, 500_000_000),
    ] {
        let wire = wire_timestamp(secs, subsec, ClockFormat::NTP);
        // The receiver's clock may sit on either side of the rollover from the sender's.
        for reference in [ROLLOVER - 60, ROLLOVER, ROLLOVER + 60] {
            let got = unix_nanos(wire, ClockFormat::NTP, reference).unwrap();
            assert_close(ClockFormat::NTP, got, nanos(secs, subsec));
        }
    }
}

#[test]
fn a_round_trip_time_measured_across_the_rollover_is_not_a_68_year_error() {
    // T1 just before the rollover, T4 just after: the difference must be the real 20 ms.
    let t1 = wire_timestamp(ROLLOVER - 1, 990_000_000, ClockFormat::NTP);
    let t4 = wire_timestamp(ROLLOVER, 10_000_000, ClockFormat::NTP);
    let now = ROLLOVER;
    let rtt = unix_nanos(t4, ClockFormat::NTP, now).unwrap()
        - unix_nanos(t1, ClockFormat::NTP, now).unwrap();
    assert!((rtt - 20_000_000).abs() <= 2, "rtt {rtt} ns");
}

#[test]
fn a_timestamp_before_the_ntp_epoch_unfolds_to_its_own_era() {
    // NTP's era -1 and the Unix epoch are both reachable from a 32-bit seconds field.
    let secs = -2_208_988_801;
    let wire = wire_timestamp(secs, 0, ClockFormat::NTP);
    assert_close(
        ClockFormat::NTP,
        unix_nanos(wire, ClockFormat::NTP, secs).unwrap(),
        nanos(secs, 0),
    );
}

#[test]
fn a_ptp_fraction_that_is_not_a_nanosecond_count_is_refused() {
    assert_eq!(unix_nanos(1_000_000_000, ClockFormat::PTP, 0), None);
    assert!(unix_nanos(1_000_000_000, ClockFormat::NTP, 0).is_some());
}

#[test]
fn timestamps_survive_a_packet_round_trip_across_the_rollover() {
    for (secs, subsec) in [(ROLLOVER - 1, 999_999_999), (ROLLOVER, 0)] {
        let wire = wire_timestamp(secs, subsec, ClockFormat::NTP);
        let sent = PacketUnauthenticated {
            sequence_number: 1,
            timestamp: wire,
            error_estimate: 0x8001,
            ssid: 0,
            mbz: [0; 28],
        };
        let back = PacketUnauthenticated::from_bytes(&sent.to_bytes()).unwrap();
        assert_eq!(back, sent);
        let got = unix_nanos(back.timestamp, ClockFormat::NTP, ROLLOVER).unwrap();
        assert_close(ClockFormat::NTP, got, nanos(secs, subsec));
    }
}
