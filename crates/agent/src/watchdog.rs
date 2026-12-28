//! Fail-closed watchdog. If no Controller has pulled (`export`) for
//! [`FAIL_CLOSED_AFTER`], the Agent stops sending Pings; it keeps answering
//! them. The next `export` lets it resume.
//!
//! `export` runs as its own process, so the time of the last pull lives in
//! the state dir (see [`StateDir::read_last_export`]). The first `run` on a
//! fresh state dir starts the clock, so restarting the Agent never buys an
//! unwatched Probe more time.

use std::io;
use std::time::Duration;

use crate::state::StateDir;

/// How long the Agent keeps pinging without an `export`. Fixed in
/// production; a test build may only shorten it (see [`Watchdog::new`]).
pub const FAIL_CLOSED_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// Records that a Controller pulled at `now` (Unix seconds).
pub fn record_export(dir: &StateDir, now: i64) -> io::Result<()> {
    dir.write_last_export(now)
}

pub struct Watchdog {
    after: Duration,
    last_export: Option<i64>,
    closed: bool,
}

impl Watchdog {
    /// A watchdog that fails closed after `after`, or after
    /// [`FAIL_CLOSED_AFTER`] if that is sooner: nothing can lengthen it.
    pub fn new(after: Duration) -> Watchdog {
        Watchdog {
            after: after.min(FAIL_CLOSED_AFTER),
            last_export: None,
            closed: false,
        }
    }

    /// Whether the Agent must stop sending Pings at `now` (Unix seconds).
    /// Logs every change.
    pub fn check(&mut self, dir: &StateDir, now: i64) -> bool {
        match dir.read_last_export() {
            Ok(Some(t)) => self.last_export = Some(t),
            Ok(None) => {
                // A fresh state dir: the clock starts now.
                match record_export(dir, now) {
                    Ok(()) => self.last_export = Some(now),
                    Err(e) => eprintln!("pingmesh agent: starting the fail-closed clock: {e}"),
                }
            }
            // Keep the last value read; with none, fail closed below.
            Err(e) => eprintln!("pingmesh agent: reading the time of the last export: {e}"),
        }
        let closed = match self.last_export {
            Some(t) => now.saturating_sub(t) >= self.after.as_secs() as i64,
            None => true,
        };
        if closed != self.closed {
            self.closed = closed;
            if closed {
                eprintln!(
                    "pingmesh agent: no export for {} s; failing closed: Pings stop until the next export (still answering)",
                    self.after.as_secs()
                );
            } else {
                eprintln!("pingmesh agent: export seen; sending Pings again");
            }
        }
        closed
    }
}
