//! Geometry and axis-tick arithmetic shared by the Pair charts.
//!
//! The small side-panel chart keeps its compact 340 x 120 layout; the
//! enlarged graph is a separate, genuinely wider SVG (its own geometry and
//! tick plan) rather than the small SVG stretched up. Keeping the tick
//! arithmetic here (std only) lets it be unit-tested without HTTP, a
//! database, or a browser.

/// The SVG user-space geometry of one Pair chart.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ChartGeom {
    pub w: f64,
    pub h: f64,
    pub pad_l: f64,
    pub pad_r: f64,
    pub pad_t: f64,
    pub pad_b: f64,
    pub loss_h: f64,
    pub compact: bool,
}

/// The small side-panel chart (unchanged from before issue #50).
pub(crate) const COMPACT: ChartGeom = ChartGeom {
    w: 340.0,
    h: 120.0,
    pad_l: 36.0,
    pad_r: 6.0,
    pad_t: 8.0,
    pad_b: 18.0,
    loss_h: 24.0,
    compact: true,
};

/// The enlarged dialog chart: a wide time series with room for adaptive
/// ticks, a loss lane and a real Stale hatch.
pub(crate) const LARGE: ChartGeom = ChartGeom {
    w: 1100.0,
    h: 495.0,
    pad_l: 104.0,
    pad_r: 18.0,
    pad_t: 40.0,
    // Room for two-line cross-day UTC labels at every phone/desktop scale,
    // after the script sizes text to a stable CSS pixel size.
    pad_b: 105.0,
    // The loss lane is a real data lane: tall enough for a 1% STAMP segment
    // or a 16% loss burst to read clearly without stretching its width.
    loss_h: 78.0,
    compact: false,
};

impl ChartGeom {
    pub(crate) fn plot_w(&self) -> f64 {
        self.w - self.pad_l - self.pad_r
    }

    pub(crate) fn plot_h(&self) -> f64 {
        self.h - self.pad_t - self.pad_b
    }

    pub(crate) fn plot_bottom(&self) -> f64 {
        self.pad_t + self.plot_h()
    }

    pub(crate) fn plot_right(&self) -> f64 {
        self.w - self.pad_r
    }
}

/// "Nice" clock steps in seconds for intermediate UTC X ticks.
const NICE_TIME_STEPS: [i64; 12] = [
    300,   // 5 min
    600,   // 10 min
    900,   // 15 min
    1200,  // 20 min
    1800,  // 30 min
    3600,  // 1 h
    7200,  // 2 h
    10800, // 3 h
    14400, // 4 h
    21600, // 6 h
    28800, // 8 h
    43200, // 12 h
];

/// The smallest nice clock step whose aligned interior plus both endpoints
/// fits in `target_max_ticks`.
pub(crate) fn choose_time_step(span_secs: i64, target_max_ticks: usize) -> i64 {
    let max = target_max_ticks.max(2) as i64;
    NICE_TIME_STEPS
        .iter()
        .copied()
        .find(|s| span_secs / s + 2 <= max)
        .unwrap_or(*NICE_TIME_STEPS.last().expect("non-empty"))
}

fn ceil_to_multiple(t: i64, step: i64) -> i64 {
    let q = t.div_euclid(step);
    if t.rem_euclid(step) == 0 {
        t
    } else {
        (q + 1) * step
    }
}

/// Clock-aligned intermediate UTC ticks in `[from, to_end]`, including both
/// endpoints, deduplicated and sorted, capped to `target_max_ticks` by
/// dropping the interior candidate nearest each endpoint.
pub(crate) fn time_ticks(from: i64, to_end: i64, target_max_ticks: usize) -> Vec<i64> {
    let max = target_max_ticks.max(2);
    if to_end <= from {
        return vec![from];
    }
    let span = to_end - from;
    let step = choose_time_step(span, max);
    let mut ticks = Vec::new();
    let mut t = ceil_to_multiple(from, step);
    while t <= to_end {
        ticks.push(t);
        t += step;
    }
    if !ticks.contains(&from) {
        ticks.push(from);
    }
    if !ticks.contains(&to_end) {
        ticks.push(to_end);
    }
    ticks.sort_unstable();
    ticks.dedup();
    // Never put an interior tick closer than half a step to an endpoint:
    // the endpoint labels are exact history boundaries and would collide
    // with a near-clock tick even on a wide chart.
    let min_gap = (step / 2).max(1);
    ticks.retain(|t| {
        *t == from || *t == to_end || (*t - from) >= min_gap && (to_end - *t) >= min_gap
    });
    while ticks.len() > max {
        // Drop the interior tick closest to either endpoint, alternating if
        // both are equally close; never drop the endpoints themselves.
        let first_in = ticks[1];
        let last_in = ticks[ticks.len() - 2];
        if (first_in - from) <= (to_end - last_in) {
            ticks.remove(1);
        } else {
            ticks.remove(ticks.len() - 2);
        }
    }
    ticks
}

/// A rounded value axis in ms.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ValueAxis {
    pub max_ms: f64,
    pub step_ms: f64,
    pub ticks: Vec<f64>,
}

fn round_to_step(v: f64, step: f64) -> f64 {
    let r = (v / step).round() * step;
    if r.abs() < step * 1e-9 { 0.0 } else { r }
}

/// Number of decimal places needed to print `step` without losing it.
pub(crate) fn tick_decimals(step: f64) -> usize {
    if !step.is_finite() || step <= 0.0 {
        return 0;
    }
    // Enough decimals to print the step's magnitude; the formatter trims
    // trailing zeros, so larger steps still print as integers.
    let exponent = step.log10().floor() as i32;
    ((-exponent).max(0) as usize + 2).min(12)
}

/// A tick value with decimal precision from the step, trailing zeros
/// trimmed, zero as `0` and never `-0`.
pub(crate) fn format_tick(v: f64, step: f64) -> String {
    if v.abs() < step * 1e-9 {
        return "0".to_string();
    }
    let decimals = tick_decimals(step);
    let mut s = format!("{:.*}", decimals, v);
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    if s == "-0" { "0".to_string() } else { s }
}

/// Rounded ticks from 0 to a nice axis maximum covering `data_max`,
/// aiming for `desired_ticks` (clamped to 5..=7 ticks).
pub(crate) fn nice_value_axis(data_max: f64, desired_ticks: usize) -> ValueAxis {
    let desired = desired_ticks.clamp(5, 7);
    if !data_max.is_finite() || data_max <= 0.0 {
        return ValueAxis {
            max_ms: 1.0,
            step_ms: 0.2,
            ticks: vec![0.0, 0.2, 0.4, 0.6, 0.8, 1.0],
        };
    }
    // Clamp denormal/sub-nanometre inputs so the nice rounding stays finite
    // and every printed tick label remains distinct.
    let data_max = data_max.max(1e-9);
    let target_intervals = (desired - 1) as f64;
    let raw = data_max / target_intervals;
    let base = 10f64.powf(raw.log10().floor());
    let mut best: Option<(f64, usize, usize, f64)> = None;
    for mult in [0.5, 1.0, 2.0, 2.5, 3.0, 4.0, 5.0, 10.0] {
        let step = mult * base;
        if step <= 0.0 {
            continue;
        }
        let intervals = (data_max / step - 1e-9).ceil().max(1.0) as usize;
        let ticks = intervals + 1;
        if !(5..=7).contains(&ticks) {
            continue;
        }
        let score = (ticks as i32 - desired as i32).abs() as usize;
        let axis_max = intervals as f64 * step;
        let waste = (axis_max - data_max) / data_max;
        if best.is_none_or(|(_, s, _, w)| {
            waste < w - 1e-12 || ((waste - w).abs() <= 1e-12 && score < s)
        }) {
            best = Some((step, score, intervals, waste));
        }
    }
    let (step, intervals) = match best {
        Some((step, _, intervals, _)) => (step, intervals),
        None => {
            // Pick the nice step whose tick count is closest to desired.
            let mut fallback: Option<(f64, usize, usize, f64)> = None;
            for mult in [0.5, 1.0, 2.0, 2.5, 3.0, 4.0, 5.0, 10.0] {
                let step = mult * base;
                let intervals = (data_max / step - 1e-9).ceil().max(1.0) as usize;
                let ticks = intervals + 1;
                let score = (ticks as i32 - desired as i32).abs() as usize;
                let axis_max = intervals as f64 * step;
                let waste = (axis_max - data_max) / data_max;
                if fallback.is_none_or(|(_, s, _, w)| {
                    waste < w - 1e-12 || ((waste - w).abs() <= 1e-12 && score < s)
                }) {
                    fallback = Some((step, score, intervals, waste));
                }
            }
            let (step, _, intervals, _) = fallback.expect("candidates exist");
            (step, intervals)
        }
    };
    let max_ms = round_to_step(intervals as f64 * step, step);
    let ticks = (0..=intervals)
        .map(|i| round_to_step(i as f64 * step, step))
        .collect();
    ValueAxis {
        max_ms,
        step_ms: step,
        ticks,
    }
}

/// A symmetric axis around zero with 5, 7 or (rarely) 6 ticks, honouring
/// `desired_ticks` while always covering the data and including zero.
pub(crate) fn nice_symmetric_axis(data_max: f64, desired_ticks: usize) -> ValueAxis {
    let desired = desired_ticks.clamp(5, 7);
    let data_max = if data_max.is_finite() && data_max > 0.0 {
        data_max.max(1e-9)
    } else {
        // All zero or no readings: a deterministic +/-1.5 ms reach with
        // half-ms ticks, so nothing divides by zero and labels stay distinct.
        return ValueAxis {
            max_ms: 1.5,
            step_ms: 0.5,
            ticks: vec![-1.5, -1.0, -0.5, 0.0, 0.5, 1.0, 1.5],
        };
    };
    let target_half = ((desired - 1) / 2).max(1) as f64;
    let raw = data_max / target_half;
    let base = 10f64.powf(raw.log10().floor());
    let mut best: Option<(f64, usize, i32, f64)> = None;
    for mult in [0.5, 1.0, 2.0, 2.5, 3.0, 4.0, 5.0, 10.0] {
        let step = mult * base;
        if !step.is_finite() || step <= 0.0 {
            continue;
        }
        let intervals = (data_max / step - 1e-9).ceil().max(1.0) as usize;
        let ticks = 2 * intervals + 1;
        if !(5..=7).contains(&ticks) {
            continue;
        }
        let count_score = (ticks as i32 - desired as i32).abs();
        let axis_max = intervals as f64 * step;
        let waste = (axis_max - data_max) / data_max;
        let better = match best {
            None => true,
            Some((_, _, score, w)) => count_score < score || (count_score == score && waste < w),
        };
        if better {
            best = Some((step, intervals, count_score, waste));
        }
    }
    let (step, intervals) = match best {
        Some((step, intervals, _, _)) => (step, intervals),
        None => {
            // Pathological fallback: keep seven evenly spaced ticks around
            // zero, at least as wide as the data.
            let step = if base.is_finite() && base > 0.0 {
                base * 10.0
            } else {
                data_max / 3.0
            };
            let intervals = (data_max / step - 1e-9).ceil().max(1.0) as usize;
            (step, intervals)
        }
    };
    let max_ms = round_to_step(intervals as f64 * step, step);
    let ticks = (-(intervals as i64)..=intervals as i64)
        .map(|i| round_to_step(i as f64 * step, step))
        .collect();
    ValueAxis {
        max_ms,
        step_ms: step,
        ticks,
    }
}

/// Signed label for a symmetric axis: `+` on the positive side, the true
/// minus sign on the negative side, and plain `0` at zero.
pub(crate) fn format_signed_tick(v: f64, step: f64) -> String {
    if v.abs() < step * 1e-9 {
        return "0".to_string();
    }
    let body = format_tick(v.abs(), step);
    if v > 0.0 {
        format!("+{body}")
    } else {
        format!("\u{2212}{body}")
    }
}

/// Retention kept for one-minute Windows, in days (see `history.rs`).
pub(crate) const ARCHIVE_DAYS: i64 = 90;

/// One-minute Window length, duplicated here so this module stays std-only.
const WINDOW_SECS: i64 = 60;

/// The oldest archived one-minute Window at `current` that is guaranteed to
/// be inside ClickHouse's 90-day one-minute TTL.
///
/// The Clock can be up to `2 * WINDOW_SECS + grace_secs` ahead of the
/// instant that decided `current` (see `Controller::current_window`). Keep a
/// full extra Window of margin so the archived boundary never points at a row
/// whose TTL has already expired, even at the end of that interval.
pub(crate) fn oldest_archived_window(current: i64, grace_secs: i64) -> i64 {
    let retained_secs = ARCHIVE_DAYS * 24 * 60 * 60;
    let safe_age = retained_secs - 2 * WINDOW_SECS - grace_secs.max(0) - WINDOW_SECS;
    let windows = safe_age.max(0) / WINDOW_SECS;
    current - windows * WINDOW_SECS
}

/// (year, month, day) of a day count since 1970-01-01.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn date_parts(unix: i64) -> (i64, i64, i64, i64, i64) {
    let days = unix.div_euclid(86_400);
    let (y, mo, d) = civil_from_days(days);
    let secs = unix.rem_euclid(86_400);
    (y, mo, d, secs / 3600, secs % 3600 / 60)
}

/// The visible UTC label for an enlarged X tick. The span's dates are
/// included whenever it crosses a UTC day, and the year too when it
/// crosses a year boundary.
pub(crate) fn time_tick_label(at: i64, from: i64, to_end: i64) -> String {
    let (y, m, d, h, mi) = date_parts(at);
    let (fy, fm, fd, _, _) = date_parts(from);
    let (ty, tm, td, _, _) = date_parts(to_end);
    let same_day = (y, m, d) == (fy, fm, fd) && (y, m, d) == (ty, tm, td);
    if same_day {
        format!("{h:02}:{mi:02} UTC")
    } else if y == fy && y == ty {
        format!("{m:02}-{d:02} {h:02}:{mi:02} UTC")
    } else {
        format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02} UTC")
    }
}

/// Full UTC timestamp `YYYY-MM-DD HH:MM UTC`, for aria labels and tooltips.
pub(crate) fn format_utc_minute(unix: i64) -> String {
    let (y, m, d, h, mi) = date_parts(unix);
    format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02} UTC")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_and_twenty_four_hour_spans_have_useful_clock_aligned_ticks() {
        // Aligned 2h range (from a 15-minute boundary): 15-minute ticks.
        let from: i64 = 1_700_000_100;
        let aligned = from - from.rem_euclid(900);
        let ticks = time_ticks(aligned, aligned + 7200, 10);
        assert!((6..=10).contains(&ticks.len()), "{}", ticks.len());
        assert_eq!(ticks.first(), Some(&aligned));
        assert_eq!(ticks.last(), Some(&(aligned + 7200)));
        assert!(ticks.windows(2).all(|w| w[1] - w[0] == 900));
        assert_eq!(ticks.len(), 9);

        // Aligned 24h range: 3-hour ticks.
        let aligned_day = from - from.rem_euclid(10_800);
        let ticks = time_ticks(aligned_day, aligned_day + 86_400, 10);
        assert!((6..=10).contains(&ticks.len()), "{}", ticks.len());
        assert!(ticks.windows(2).all(|w| w[1] - w[0] == 10_800));

        // Unaligned 2h crossing a clock boundary: endpoints plus aligned
        // interior ticks, never more than 10 and always sorted + unique.
        let start: i64 = 1_700_000_037;
        let start = start - start.rem_euclid(60);
        for span in [7200, 86_400] {
            let ticks = time_ticks(start, start + span, 10);
            assert!((6..=10).contains(&ticks.len()), "span {span}: {ticks:?}");
            assert_eq!(ticks.first(), Some(&start));
            assert_eq!(ticks.last(), Some(&(start + span)));
            assert!(ticks.windows(2).all(|w| w[0] < w[1]));
            assert!(ticks.iter().all(|t| (start..=start + span).contains(t)));
        }
    }

    #[test]
    fn cross_day_and_cross_year_labels_carry_dates() {
        // 2024-12-31 23:00 UTC -> 2025-01-01 00:00 UTC.
        let from = 1_735_686_000; // 2024-12-31 23:00 UTC
        let to_end = from + 3600;
        assert_eq!(
            format_utc_minute(from),
            "2024-12-31 23:00 UTC",
            "fixture sanity"
        );
        assert_eq!(time_tick_label(from, from, to_end), "2024-12-31 23:00 UTC");
        assert_eq!(
            time_tick_label(to_end, from, to_end),
            "2025-01-01 00:00 UTC"
        );
        // Same year, cross day: MM-DD HH:MM UTC.
        let cross = 1_736_895_600; // 2025-01-14 23:00 UTC
        assert_eq!(
            time_tick_label(cross, cross, cross + 7200),
            "01-14 23:00 UTC"
        );
        assert_eq!(
            time_tick_label(cross + 7200, cross, cross + 7200),
            "01-15 01:00 UTC"
        );
        // Same day 2h keeps HH:MM only.
        let from = 1_736_910_000; // 2025-01-15 03:00 UTC
        let ticks = time_ticks(from, from + 7200, 10);
        for t in ticks {
            let l = time_tick_label(t, from, from + 7200);
            assert!(l.ends_with(" UTC") && !l.contains('-'), "{l}");
        }
    }

    #[test]
    fn value_axis_has_five_to_seven_distinct_rounded_ticks() {
        for (data, label) in [
            (0.0, "empty"),
            (0.7, "sub-ms"),
            (1.1, "one ms"),
            (22.0, "20 ms plus headroom"),
            (33.0, "30 ms"),
            (110.0, "100 ms"),
            (1234.5, "large"),
        ] {
            let axis = nice_value_axis(data, 6);
            assert!((5..=7).contains(&axis.ticks.len()), "{label}: {axis:?}");
            assert_eq!(axis.ticks.first(), Some(&0.0));
            assert!(*axis.ticks.last().unwrap() >= data, "{label}: {axis:?}");
            let labels: Vec<String> = axis
                .ticks
                .iter()
                .map(|t| format_tick(*t, axis.step_ms))
                .collect();
            let mut unique = labels.clone();
            unique.sort();
            unique.dedup();
            assert_eq!(
                unique.len(),
                labels.len(),
                "{label}: duplicate labels {labels:?}"
            );
            assert!(
                labels.iter().all(|l| l != "-0" && l != "-0.0"),
                "{label}: {labels:?}"
            );
            assert_eq!(labels[0], "0");
        }
        // A high-RTT band (~175 ms peak, with the chart's headroom) picks a
        // fine step instead of wasting the whole axis at 200.
        for data in [173.0, 178.5] {
            let axis = nice_value_axis(data, 6);
            assert!((5..=7).contains(&axis.ticks.len()), "{data}: {axis:?}");
            assert!(
                axis.max_ms <= 180.0,
                "{data} ms axis should not jump to 200: {axis:?}"
            );
            assert!(axis.max_ms >= data, "{data}: {axis:?}");
        }
        // Sub-ms chart must not round every label to 0.
        let axis = nice_value_axis(0.7, 6);
        let labels: Vec<String> = axis
            .ticks
            .iter()
            .map(|t| format_tick(*t, axis.step_ms))
            .collect();
        assert!(labels.iter().any(|l| l != "0"), "{labels:?}");
    }

    #[test]
    fn symmetric_axis_is_signed_distinct_and_honest_about_zero() {
        for data in [0.0, 0.12, 0.4, 1.1, 12.0, 130.0] {
            let axis = nice_symmetric_axis(data * 1.1, 6);
            assert!((5..=7).contains(&axis.ticks.len()), "{data}: {axis:?}");
            assert!(axis.max_ms >= data * 1.1 - 1e-9, "{data}: {axis:?}");
            let labels: Vec<String> = axis
                .ticks
                .iter()
                .map(|t| format_signed_tick(*t, axis.step_ms))
                .collect();
            let mut unique = labels.clone();
            unique.sort();
            unique.dedup();
            assert_eq!(unique.len(), labels.len(), "{data}: {labels:?}");
            assert!(labels.contains(&"0".to_string()), "{labels:?}");
            assert!(labels.iter().any(|l| l.starts_with('+')), "{labels:?}");
            assert!(
                labels.iter().any(|l| l.starts_with('\u{2212}')),
                "{labels:?}"
            );
            assert!(
                !labels.iter().any(|l| l.starts_with("-") || l == "+0"),
                "{labels:?}"
            );
        }
    }

    #[test]
    fn archive_floor_is_inside_the_ninety_day_ttl_with_grace() {
        let current: i64 = 1_700_000_040; // minute aligned
        let current = current - current.rem_euclid(60);
        for grace in [0, 30, 120, 600] {
            let oldest = oldest_archived_window(current, grace);
            assert_eq!((current - oldest) % 60, 0);
            assert!(oldest < current);
            // The Clock can be at the late end of current_window's interval.
            let late_now = current + 2 * WINDOW_SECS + grace;
            assert!(
                oldest + ARCHIVE_DAYS * 24 * 60 * 60 > late_now,
                "grace {grace}: oldest {oldest} expires before late now {late_now}"
            );
        }
        // The common default grace (30 s) keeps four minutes of margin.
        assert_eq!(
            (current - oldest_archived_window(current, 30)) / 60,
            90 * 24 * 60 - 4
        );
    }

    #[test]
    fn tiny_axes_and_requested_symmetric_density_stay_distinct() {
        for data in [1e-3_f64, 1e-6, 1e-9, 1e-12, 1e-15, f64::MIN_POSITIVE] {
            let axis = nice_value_axis(data, 6);
            let labels: Vec<String> = axis
                .ticks
                .iter()
                .map(|t| format_tick(*t, axis.step_ms))
                .collect();
            let mut unique = labels.clone();
            unique.sort();
            unique.dedup();
            assert_eq!(unique.len(), labels.len(), "{data}: {labels:?}");
            let sym = nice_symmetric_axis(data, 6);
            let sym_labels: Vec<String> = sym
                .ticks
                .iter()
                .map(|t| format_signed_tick(*t, sym.step_ms))
                .collect();
            let mut unique = sym_labels.clone();
            unique.sort();
            unique.dedup();
            assert_eq!(unique.len(), sym_labels.len(), "{data}: {sym_labels:?}");
        }
        // `desired_ticks` changes the chosen symmetric step/density.
        let five = nice_symmetric_axis(2.4, 5);
        let seven = nice_symmetric_axis(2.4, 7);
        assert_ne!(
            (five.step_ms, five.ticks.len()),
            (seven.step_ms, seven.ticks.len()),
            "desired_ticks must matter: {five:?} vs {seven:?}"
        );
        // No aligned interior tick sits too close to either unaligned endpoint.
        let start = 1_700_000_037 - 1_700_000_037i64.rem_euclid(60);
        assert_eq!(start.rem_euclid(60), 0);
        let start = start + 20; // unaligned :20
        let ticks = time_ticks(start, start + 7200, 10);
        let gap = 900 / 2;
        assert!(
            ticks.iter().all(|t| {
                *t == start
                    || *t == start + 7200
                    || ((*t - start) >= gap && (start + 7200 - *t) >= gap)
            }),
            "{ticks:?}"
        );
    }

    #[test]
    fn unaligned_ranges_keep_ticks_clear_of_both_endpoints() {
        let mut starts = Vec::new();
        let aligned: i64 = 1_700_000_040 - 1_700_000_040i64.rem_euclid(60);
        for add in 0..60 {
            starts.push(aligned + add);
        }
        // Also cross every clock-step boundary by picking starts one second
        // either side of a 15-minute mark.
        starts.extend([aligned + 899, aligned + 901, aligned + 3599, aligned + 3601]);
        for span in [7200_i64, 86_400] {
            for target in [8usize, 10] {
                let step = choose_time_step(span, target);
                let min_gap = (step / 2).max(1);
                for start in &starts {
                    let start = *start;
                    let end = start + span;
                    let ticks = time_ticks(start, end, target);
                    assert!(
                        (6..=target).contains(&ticks.len()),
                        "span {span} target {target} start {start}: {ticks:?}"
                    );
                    assert_eq!(ticks.first(), Some(&start));
                    assert_eq!(ticks.last(), Some(&end));
                    assert!(ticks.windows(2).all(|w| w[0] < w[1]));
                    assert!(ticks.iter().all(|t| (start..=end).contains(t)));
                    for t in &ticks[1..ticks.len() - 1] {
                        assert!(
                            t - start >= min_gap && end - t >= min_gap,
                            "span {span} target {target} start {start}: tick {t} too near an endpoint in {ticks:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn formatting_handles_zero_and_fractional_steps() {
        assert_eq!(format_tick(0.0, 0.2), "0");
        assert_eq!(format_tick(-0.0, 0.2), "0");
        assert_eq!(format_tick(0.2, 0.2), "0.2");
        assert_eq!(format_tick(2.5, 2.5), "2.5");
        assert_eq!(format_tick(5.0, 2.5), "5");
        assert_eq!(format_tick(0.25, 0.25), "0.25");
        assert_eq!(format_signed_tick(0.0, 0.5), "0");
        assert_eq!(format_signed_tick(-0.5, 0.5), "\u{2212}0.5");
        assert_eq!(format_signed_tick(0.5, 0.5), "+0.5");
    }
}
