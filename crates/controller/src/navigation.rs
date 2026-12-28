//! Matrix navigation: which Window a page shows, past Windows, and the
//! wall-screen auto-refresh.
//!
//! Both Matrix endpoints (`/api/matrix` and the HTML `/`, `/matrix`) take,
//! besides `family` and `protocol`:
//! - `window=<unix seconds>`: the start of the Window to show. It must be
//!   minute-aligned and not later than the current Window.
//! - `at=YYYY-MM-DDTHH:MM[:SS]` (UTC, what an HTML `datetime-local` input
//!   sends): the Window holding that time. Same limits.
//!
//! Anything else is refused with 400. With neither, the page is **live**:
//! it shows the current Window and, in HTML, reloads itself when the next
//! Window becomes current (a no-script `<meta http-equiv="refresh">` on the
//! Matrix and other wall-screen pages; a script-managed refresh on the Pair
//! page so an open enlarged graph can suspend it). A page asked for a given
//! Window is a past view: it stays put, and its Mesh and protocol links keep
//! the Window.
//!
//! A past Window is judged like the current one was: its own Pings, the
//! Baseline of the 7 days before it, and Stale for a source this Controller
//! has no Window from. (Windows filled in later by a gap fill count.)

use std::fmt::Write;

use pingmesh_export::WINDOW_SECS;

use crate::Controller;

/// The Window a request asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Shown {
    pub window_start: i64,
    /// No Window was asked for: the current one, refreshed each Window.
    pub live: bool,
}

/// What the HTML page needs to navigate from the Window it shows.
#[derive(Clone, Debug)]
pub(crate) struct Nav {
    pub shown: Shown,
    /// The current Window: the latest that can be shown.
    pub current: i64,
    /// The oldest archived Window still inside the one-minute retention TTL.
    pub oldest: i64,
    /// Seconds until the next Window becomes current (live pages only).
    pub refresh_secs: Option<i64>,
}

impl Controller {
    /// The Window to show for `window` / `at` from the query (see the
    /// module docs), or why the request is refused.
    pub(crate) fn shown_window(
        &self,
        window: Option<&str>,
        at: Option<&str>,
    ) -> Result<Shown, String> {
        let current = self.current_window();
        let start = match (window, at) {
            (None, None) => {
                return Ok(Shown {
                    window_start: current,
                    live: true,
                });
            }
            (Some(_), Some(_)) => return Err("give either window or at, not both".into()),
            (Some(w), None) => {
                let start: i64 = w
                    .trim()
                    .parse()
                    .map_err(|_| format!("window must be Unix seconds, not {w:?}"))?;
                if start.rem_euclid(WINDOW_SECS) != 0 {
                    return Err(format!(
                        "window {start} is not the start of a Window (a whole minute)"
                    ));
                }
                start
            }
            (None, Some(a)) => {
                let t = parse_utc(a)
                    .ok_or_else(|| format!("at must be a UTC time YYYY-MM-DDTHH:MM, not {a:?}"))?;
                t - t.rem_euclid(WINDOW_SECS)
            }
        };
        if start > current {
            return Err(format!(
                "Window {start} is not complete yet; the latest is {current}"
            ));
        }
        Ok(Shown {
            window_start: start,
            live: false,
        })
    }

    /// Navigation for an HTML page showing `shown`.
    pub(crate) fn nav(&self, shown: Shown) -> Nav {
        let current = self.current_window();
        // The next Window becomes current one Window after this one did.
        let next_shown = current + 2 * WINDOW_SECS + self.arrival_grace_secs();
        Nav {
            shown,
            current,
            oldest: crate::pair_graph::oldest_archived_window(current, self.arrival_grace_secs()),
            refresh_secs: shown
                .live
                .then(|| (next_shown - self.inner.clock.now()).max(1)),
        }
    }
}

/// Days since 1970-01-01 of a civil date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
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

/// Parses `YYYY-MM-DDTHH:MM`, optionally with `:SS` and a trailing `Z`, as
/// UTC. `None` if it is not a real date and time.
pub(crate) fn parse_utc(s: &str) -> Option<i64> {
    let s = s.trim().trim_end_matches('Z');
    let (date, time) = s.split_once(['T', ' '])?;
    let num = |p: &str, len: usize| -> Option<i64> {
        (p.len() == len && p.bytes().all(|b| b.is_ascii_digit()))
            .then(|| p.parse().ok())
            .flatten()
    };
    let mut d = date.split('-');
    let (y, mo, da) = (num(d.next()?, 4)?, num(d.next()?, 2)?, num(d.next()?, 2)?);
    let mut t = time.split(':');
    let (h, mi) = (num(t.next()?, 2)?, num(t.next()?, 2)?);
    let sec = match t.next() {
        Some(p) => num(p, 2)?,
        None => 0,
    };
    if d.next().is_some() || t.next().is_some() {
        return None;
    }
    if !(1..=12).contains(&mo) || h > 23 || mi > 59 || sec > 59 || da < 1 {
        return None;
    }
    let days = days_from_civil(y, mo, da);
    // The day must exist in that month (e.g. no 31 April).
    if civil_from_days(days) != (y, mo, da) {
        return None;
    }
    Some(days * 86_400 + h * 3600 + mi * 60 + sec)
}

/// `YYYY-MM-DDTHH:MM`, UTC: a `datetime-local` input's value.
pub(crate) fn format_input(unix: i64) -> String {
    let (y, m, d) = civil_from_days(unix.div_euclid(86_400));
    let secs = unix.rem_euclid(86_400);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}",
        secs / 3600,
        secs % 3600 / 60
    )
}

/// The query string suffix that keeps a past Window (`&window=N`), or
/// nothing on a live page.
pub(crate) fn keep_window(nav: Option<&Nav>) -> String {
    match nav {
        Some(n) if !n.shown.live => format!("&window={}", n.shown.window_start),
        _ => String::new(),
    }
}

/// The Window navigation bar: live or past, steps to earlier and later
/// Windows, back to the latest, and a form to go to any UTC time.
/// The links stay on the page (`/?family=..&protocol=..`), or on the Pair
/// page with its side panel open when `pair` is the selected (source,
/// destination). A non-empty `history_range` is retained in links and the
/// form's hidden inputs. `esc` escapes attribute values.
pub(crate) fn render(
    out: &mut String,
    nav: &Nav,
    family: &str,
    protocol: &str,
    pair: Option<(&str, &str)>,
    history_range: &str,
    esc: impl Fn(&str) -> String,
) {
    let mut query = Vec::new();
    if let Some((src, dst)) = pair {
        query.push(("src", src));
        query.push(("dst", dst));
    }
    query.push(("family", family));
    query.push(("protocol", protocol));
    if !history_range.is_empty() {
        query.push(("range", history_range));
    }
    render_at(
        out,
        nav,
        if pair.is_some() { "/pair" } else { "/" },
        &query,
        esc,
    );
}

/// [`render`] for the page at `path`, whose query (without the Window) is
/// `query` (raw values: they are encoded in links and escaped in the
/// form): the links and the form keep every pair in it.
pub(crate) fn render_at(
    out: &mut String,
    nav: &Nav,
    path: &str,
    query: &[(&str, &str)],
    esc: impl Fn(&str) -> String,
) {
    let base = format!(
        "{path}?{}",
        query
            .iter()
            .map(|(k, v)| format!("{k}={}", crate::pair::url_part(v)))
            .collect::<Vec<_>>()
            .join("&")
    );
    let w = nav.shown.window_start;
    out.push_str(r#"<nav class="when" aria-label="Window">"#);
    if nav.shown.live && nav.refresh_secs.is_some() {
        out.push_str(
            r#"<span class="mode live"><span class="ico" aria-hidden="true">&#x25cf;</span>Live: refreshes each Window</span>"#,
        );
    } else if nav.shown.live {
        // A view of the current Window that does not reload itself (the
        // day range): do not promise a refresh it will not do.
        out.push_str(
            r#"<span class="mode past"><span class="ico" aria-hidden="true">&#x23f8;</span>Latest Window</span>"#,
        );
    } else {
        out.push_str(
            r#"<span class="mode past"><span class="ico" aria-hidden="true">&#x23f8;</span>Past Window</span>"#,
        );
    }
    let oldest = nav.oldest;
    let mut step = |label: &str, to: i64| {
        if to <= nav.current && to >= oldest {
            let _ = write!(
                out,
                r#"<a class="step" href="{}">{label}</a>"#,
                esc(&format!("{base}&window={to}"))
            );
        }
    };
    step("&#x2212;1 h", w - 3600);
    step("&#x2190; Earlier", w - WINDOW_SECS);
    step("Later &#x2192;", w + WINDOW_SECS);
    step("+1 h", w + 3600);
    if !nav.shown.live {
        let _ = write!(
            out,
            r#"<a class="step latest" href="{}">Latest (live)</a>"#,
            esc(&base)
        );
    }
    let _ = write!(out, r#"<form method="get" action="{}">"#, esc(path));
    for (k, v) in query {
        let _ = write!(
            out,
            r#"<input type="hidden" name="{}" value="{}">"#,
            esc(k),
            esc(v)
        );
    }
    let _ = write!(
        out,
        r#"<label>Go to (UTC) <input type="datetime-local" name="at" value="{}" max="{}"></label><button type="submit">Show</button></form></nav>"#,
        format_input(w),
        format_input(nav.current),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_navigation_stops_at_the_archived_retention_floor() {
        let current: i64 = 1_700_000_040 - 1_700_000_040i64.rem_euclid(60);
        let oldest = crate::pair_graph::oldest_archived_window(current, 30);
        let nav = Nav {
            shown: Shown {
                window_start: oldest,
                live: false,
            },
            current,
            oldest,
            refresh_secs: None,
        };
        let mut out = String::new();
        render_at(
            &mut out,
            &nav,
            "/pair",
            &[("src", "ams"), ("dst", "fra")],
            |s| s.to_string(),
        );
        assert!(!out.contains("Earlier"), "{out}");
        assert!(!out.contains("&#x2212;1 h"), "{out}");
        assert!(out.contains("Latest (live)"), "{out}");
        assert!(
            out.contains(&format!("window={}", oldest + WINDOW_SECS)),
            "{out}"
        );
    }

    #[test]
    fn utc_times_round_trip_and_bad_dates_are_refused() {
        // 2026-12-19 10:05 UTC (date -u -d 2026-12-19T10:05:00Z +%s).
        assert_eq!(parse_utc("2026-12-19T10:05"), Some(1_797_674_700));
        assert_eq!(parse_utc("2026-12-19T10:05:07Z"), Some(1_797_674_707));
        assert_eq!(format_input(1_797_674_700), "2026-12-19T10:05");
        // 2024-02-29 exists, 2026-02-29 and 2026-04-31 do not.
        assert_eq!(parse_utc("2024-02-29T00:00"), Some(1_709_164_800));
        for bad in [
            "2026-02-29T00:00",
            "2026-04-31T00:00",
            "2026-13-01T00:00",
            "2026-12-19T24:00",
            "2026-12-19",
            "yesterday",
            "2026-1-19T10:05",
        ] {
            assert_eq!(parse_utc(bad), None, "{bad}");
        }
    }
}
