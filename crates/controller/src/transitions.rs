//! The Transition recorder (Primary only).
//!
//! A Transition is a Pair moving from one state to another between
//! consecutive Windows. After each collection round the Primary judges every
//! Window that has become current since its last round (in order, with the
//! same rules and arrival grace as the Matrix), compares each Pair's state
//! with the Window before, and stores one row per change:
//!
//! ```sql
//! CREATE TABLE transitions (
//!     source         LowCardinality(String),  -- source Probe's Metro
//!     destination    LowCardinality(String),  -- destination Probe's Metro
//!     family         Enum8('ipv4' = 4, 'ipv6' = 6),           -- the Mesh
//!     protocol       Enum8('tcp' = 1, 'icmp' = 2, 'payload' = 3, 'stamp' = 4),
//!     window_start   DateTime('UTC'),         -- the Window it entered new_state in
//!     previous_state Enum8('stale' = 1, 'unreachable' = 2, 'degraded' = 3, 'healthy' = 4),
//!     new_state      Enum8('stale' = 1, 'unreachable' = 2, 'degraded' = 3, 'healthy' = 4),
//!     recorded_at    DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
//! ) ENGINE = ReplacingMergeTree(recorded_at)
//! ORDER BY (family, protocol, source, destination, window_start);
//!
//! CREATE TABLE transition_progress (       -- one live row
//!     last_window_start Nullable(Int64),   -- last Window judged; NULL: none
//!     states            String,            -- JSON: each Pair's state in it
//!     updated_at        DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
//! ) ENGINE = ReplacingMergeTree(updated_at)
//! ORDER BY tuple();
//! ```
//!
//! Rules:
//! - Every Mesh and protocol is judged. Only the four Pair states count:
//!   Healthy, Degraded, Unreachable and Stale. A cell with no data (nothing
//!   measured for that Pair, Mesh and protocol) is not a state, so no
//!   Transition goes into or out of it. A change of Degraded level (yellow
//!   to red) is not a change of state, though it does queue a trace.
//! - Stale is a state, so a Probe this Controller cannot pull gives
//!   Transitions into Stale and back. They describe what this Controller
//!   saw when each Window became current: Windows that arrive later (gap
//!   fill) do not rewrite them. So a Window is compared with the states the
//!   Window before had *when it was judged* (kept in
//!   `transition_progress`), not as it looks after a gap fill: a Pair that
//!   went Stale always gets its Transition out of Stale, and the recorded
//!   Transitions of a Pair always chain (each one's previous state is the
//!   last one's new state).
//! - **No duplicates.** Each Window is judged once: `transition_progress`
//!   holds the last Window judged, so a restarted Primary carries on where
//!   it stopped (catching up at most [`MAX_WINDOWS_PER_ROUND`] per round).
//!   A Controller that starts without the Primary flag forgets its
//!   progress, and a Primary with no progress starts at the current Window,
//!   recording only changes into later Windows. So when the role moves
//!   between Controllers (both restarted), the new Primary records no
//!   Window the old one already did, and never backfills the time the role
//!   was elsewhere. Rows are keyed by Pair, Mesh, protocol and Window, so
//!   even a round retried after a crash shows each Transition once with
//!   `FINAL`.

use std::collections::HashMap;

use pingmesh_export::{Family, Protocol, WINDOW_SECS};
use serde::{Deserialize, Serialize};

use crate::Controller;
use crate::matrix::CellState;
use crate::primary::PrimaryRole;
use crate::store::{Store, protocol_enum};

/// How many Windows one round judges at most, so a Primary that was down
/// for a long time catches up over several rounds.
pub const MAX_WINDOWS_PER_ROUND: i64 = 60;

/// Every Mesh and protocol, in the order they are judged.
const MESHES: [(Family, Protocol); 8] = [
    (Family::Ipv4, Protocol::Tcp),
    (Family::Ipv4, Protocol::Icmp),
    (Family::Ipv4, Protocol::Payload),
    (Family::Ipv4, Protocol::Stamp),
    (Family::Ipv6, Protocol::Tcp),
    (Family::Ipv6, Protocol::Icmp),
    (Family::Ipv6, Protocol::Payload),
    (Family::Ipv6, Protocol::Stamp),
];

const SCHEMA: &[&str] = &[
    concat!(
        "CREATE TABLE IF NOT EXISTS transitions (
        source         LowCardinality(String),
        destination    LowCardinality(String),
        family         Enum8('ipv4' = 4, 'ipv6' = 6),
        protocol       ",
        protocol_enum!(),
        ",
        window_start   DateTime('UTC'),
        previous_state Enum8('stale' = 1, 'unreachable' = 2, 'degraded' = 3, 'healthy' = 4),
        new_state      Enum8('stale' = 1, 'unreachable' = 2, 'degraded' = 3, 'healthy' = 4),
        recorded_at    DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
    ) ENGINE = ReplacingMergeTree(recorded_at)
    ORDER BY (family, protocol, source, destination, window_start)"
    ),
    "CREATE TABLE IF NOT EXISTS transition_progress (
        last_window_start Nullable(Int64),
        states            String,
        updated_at        DateTime64(9, 'UTC') DEFAULT now64(9, 'UTC')
    ) ENGINE = ReplacingMergeTree(updated_at)
    ORDER BY tuple()",
];

/// One stored Transition.
#[derive(Serialize, Debug)]
struct TransitionRow<'a> {
    source: &'a str,
    destination: &'a str,
    family: Family,
    protocol: Protocol,
    window_start: i64,
    previous_state: CellState,
    new_state: CellState,
}

/// A Pair in one Mesh and protocol.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PairKey {
    pub family: Family,
    pub protocol: Protocol,
    pub source: String,
    pub destination: String,
}

/// Each Pair's state in one Window. Cells with no data are left out.
type States = HashMap<PairKey, CellState>;

/// Creates the tables. On a Controller that is not the Primary, also
/// forgets the recording progress, so that if it becomes the Primary later
/// it does not backfill the time another Controller held the role.
pub(crate) async fn prepare(store: &Store, primary: bool) -> anyhow::Result<()> {
    for ddl in SCHEMA {
        store.run_ddl(ddl, &[], None, true).await?;
    }
    store.extend_protocol_enum("transitions").await?;
    if !primary {
        set_progress(store, None).await?;
    }
    Ok(())
}

impl Controller {
    /// This Controller's [`PrimaryRole`], if its config makes it the Primary.
    pub fn primary_role(&self) -> Option<PrimaryRole> {
        PrimaryRole::from_config(&self.inner.config)
    }

    /// Judges every Window that became current since the last call and
    /// stores the Transitions between it and the Window before. Returns how
    /// many were stored. Part of every collection round on the Primary.
    pub async fn record_transitions(&self, _role: &PrimaryRole) -> anyhow::Result<usize> {
        let store = &self.inner.store;
        let current = self.current_window();
        let Some((last, mut before)) = progress(store).await? else {
            // Newly Primary: start here, and record changes into later Windows.
            let states = self.states_at(current).await?;
            set_progress(store, Some((current, &states))).await?;
            return Ok(0);
        };
        if last >= current {
            return Ok(0);
        }
        let until = current.min(last + MAX_WINDOWS_PER_ROUND * WINDOW_SECS);
        let mut rows = String::new();
        let mut stored = 0;
        let mut alarming = {
            let known = self.inner.alarming.lock().unwrap();
            known
                .as_ref()
                .filter(|(w, _)| *w == last)
                .map(|(_, pairs)| pairs.clone())
        };
        let mut w = last + WINDOW_SECS;
        while w <= until {
            let (now, alarms) = self.states_and_alarms_at(w).await?;
            alarming = Some(alarms.into_keys().collect());
            for (pair, &new_state) in &now {
                if let Some(&previous_state) = before.get(pair)
                    && previous_state != new_state
                {
                    rows += &serde_json::to_string(&TransitionRow {
                        source: &pair.source,
                        destination: &pair.destination,
                        family: pair.family,
                        protocol: pair.protocol,
                        window_start: w,
                        previous_state,
                        new_state,
                    })?;
                    rows.push('\n');
                    stored += 1;
                }
            }
            before = now;
            w += WINDOW_SECS;
        }
        if !rows.is_empty() {
            store
                .run_write(
                    "INSERT INTO transitions (source, destination, family, protocol, window_start, previous_state, new_state) FORMAT JSONEachRow",
                    &[],
                    Some(rows),
                    true,
                )
                .await?;
        }
        set_progress(store, Some((until, &before))).await?;
        if let Some(pairs) = alarming {
            *self.inner.alarming.lock().unwrap() = Some((until, pairs));
        }
        Ok(stored)
    }

    /// Every Pair's state in the Window at `window_start`, in every Mesh and
    /// protocol, exactly as the Matrix shows it.
    async fn states_at(&self, window_start: i64) -> anyhow::Result<States> {
        Ok(self.states_and_alarms_at(window_start).await?.0)
    }

    /// [`Self::states_at`], and the Pairs that are red or Unreachable in it
    /// (the ones worth a trace) with the percentage of Pings each lost.
    async fn states_and_alarms_at(
        &self,
        window_start: i64,
    ) -> anyhow::Result<(States, HashMap<PairKey, f64>)> {
        let mut states = States::new();
        let mut alarms = HashMap::new();
        for (family, protocol) in MESHES {
            let m = self.matrix_at(family, protocol, window_start).await?;
            for row in m.rows {
                for cell in row.cells {
                    if cell.state != CellState::NoData {
                        let pair = PairKey {
                            family,
                            protocol,
                            source: row.source.clone(),
                            destination: cell.destination,
                        };
                        if cell.state == CellState::Unreachable
                            || (cell.state == CellState::Degraded
                                && cell.level == Some(crate::state::Level::Red))
                        {
                            let lost = cell.sent.saturating_sub(cell.answered);
                            let pct = f64::from(lost) * 100.0 / f64::from(cell.sent.max(1));
                            alarms.insert(pair.clone(), pct);
                        }
                        states.insert(pair, cell.state);
                    }
                }
            }
        }
        Ok((states, alarms))
    }
}

/// The last Window judged and each Pair's state in it, if any.
async fn progress(store: &Store) -> anyhow::Result<Option<(i64, States)>> {
    #[derive(Deserialize)]
    struct Row {
        last_window_start: Option<i64>,
        states: String,
    }
    let rows: Vec<Row> = store
        .select(
            "SELECT last_window_start, states FROM transition_progress FINAL
             SETTINGS output_format_json_quote_64bit_integers = 0",
            &[],
        )
        .await?;
    let Some((last, states)) = rows
        .into_iter()
        .next()
        .and_then(|r| Some((r.last_window_start?, r.states)))
    else {
        return Ok(None);
    };
    let states: Vec<(PairKey, CellState)> = serde_json::from_str(&states)?;
    Ok(Some((last, states.into_iter().collect())))
}

/// Records the last Window judged and each Pair's state in it, or (with
/// `None`) forgets them.
async fn set_progress(store: &Store, judged: Option<(i64, &States)>) -> anyhow::Result<()> {
    let (last, states) = match judged {
        Some((last, states)) => (
            Some(last),
            serde_json::to_string(&states.iter().collect::<Vec<_>>())?,
        ),
        None => (None, "[]".to_string()),
    };
    let body = serde_json::json!({ "last_window_start": last, "states": states }).to_string();
    store
        .run_write(
            "INSERT INTO transition_progress (last_window_start, states) FORMAT JSONEachRow",
            &[],
            Some(body),
            true,
        )
        .await?;
    Ok(())
}
