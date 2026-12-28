//! Short-lived caching and single-flight coalescing for the Controller's
//! read models.
//!
//! The UI and its JSON endpoints are read-only aggregations over the same
//! ClickHouse tables and spans. Browsers, wall screens and alert banners
//! re-request the same Matrix, Problems, Pair page, day-range Episodes or
//! coincidence view within seconds, and a burst of identical requests for a
//! cold view should not run the same database reads concurrently.
//!
//! This cache gives every read model:
//!
//! - **Data-epoch freshness**: Matrix, Problems, Pair and Baselines answers
//!   stay cached until the stored data changes: a Window is stored or
//!   re-stored, a Rebuild or fleet change happens, a rollup changes, or the
//!   entry is evicted. Their keys already include Mesh, protocol and Window,
//!   so a new minute is a new key and the cached answer cannot be stale.
//!   Narrowed 24h Episodes keep their day-cache lifetime: valid until a
//!   Window inside its range or a structural change. Coincidence keeps the
//!   short [`TTL_SECS`] window (measured from when a load finishes) because
//!   its answer also depends on the request time (`since = now - span`).
//!   Every write path invalidates before the next request can observe stale
//!   data; see [`ReadCache::invalidate`] and [`ReadCache::invalidate_windows`].
//! - **Immediate, dependency-aware invalidation on data changes**:
//!   [`ReadCache::invalidate`] for structural changes (Rebuild, fleet,
//!   rollup) clears everything; [`ReadCache::invalidate_windows`] for a
//!   stored or re-stored Window clears only the keys whose answer that
//!   Window can change (see [`ReadKey::changed_by_window_from`]). In-flight
//!   loads are treated the same way: an affected load is unregistered so it
//!   cannot store its result, while an unaffected load survives and is
//!   cached. Its existing waiters still receive the answer it produces; a
//!   load whose leader is dropped mid-flight (as the background warmer does
//!   when its own key is doomed) sends its waiters a retry signal and they
//!   join or start a load in the new data.
//! - **Single-flight coalescing**: concurrent requests for the same key wait
//!   on one loader; only the first reads ClickHouse. Failures are passed to
//!   that request's waiters and are never cached, so the next request retries.
//! - **Bounded memory**: at most [`MAX_ENTRIES`] entries and [`MAX_BYTES`] of
//!   estimated value bytes, evicting the least recently used entry. A value
//!   larger than the byte budget is returned to its callers but not stored.
//!
//! No correctness-critical state is cached: cursors, alert progress, rollup
//! progress and mutations never live here. The cache is only for idempotent
//! models that can be recomputed from ClickHouse.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use pingmesh_export::{Family, Protocol};
use serde::Serialize;
use tokio::sync::watch;

use crate::coincidence::Coincidence;
use crate::episodes::Episodes;
use crate::matrix::Matrix;
use crate::pair::PairView;
use crate::problems::Problems;
use crate::query::{CancelReason, QueryBudget, QueryScope, StoreError, StoreErrorKind};
use crate::rebuild::Baselines;

/// How long a time-dependent cached read model (Coincidence) is fresh, in
/// seconds by the Controller's [`crate::Clock`]. Data-only models
/// (Matrix, Problems, Pair, Baselines) use the data epoch instead and
/// narrowed 24h Episodes use the day-cache lifetime (see
/// [`ReadKey::ttl_secs`]).
pub(crate) const TTL_SECS: i64 = 2;

/// The most entries one Controller caches.
pub(crate) const MAX_ENTRIES: usize = 64;

/// The most estimated value bytes one Controller caches. A Matrix for a
/// 33-Metro Mesh is a few hundred KiB of JSON, so this holds a working set
/// of current views without making the cache a second copy of the UI.
pub(crate) const MAX_BYTES: usize = 16 * 1024 * 1024;

/// What the read cache has been doing, for tests and operators.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheStats {
    pub ttl_secs: i64,
    pub max_entries: usize,
    pub max_bytes: usize,
    pub entries: usize,
    pub bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub coalesced: u64,
    pub evictions: u64,
    pub invalidations: u64,
}

/// The keys of every cached read model. Both the endpoint parameters and the
/// data family/protocol/window are in the key, so two spans never share an
/// answer.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ReadKey {
    Matrix {
        family: Family,
        protocol: Protocol,
        window: i64,
    },
    Problems {
        family: Family,
        protocol: Protocol,
        window: i64,
    },
    Pair {
        src: String,
        dst: String,
        family: Family,
        protocol: Protocol,
        window: i64,
        history_windows: i64,
        keep: String,
    },
    Episodes {
        family: Family,
        protocol: Protocol,
        window: i64,
    },
    Coincidence {
        span_secs: i64,
        min_peers: u64,
    },
    /// The Matrix's derived Baselines for one Mesh, protocol and Window. Kept
    /// beside the Matrix because the Pair page reuses the selected protocol's
    /// Baselines (already merged from `windows_hourly` for the whole Mesh)
    /// rather than merging them a second time for two Pairs.
    Baselines {
        family: Family,
        protocol: Protocol,
        window: i64,
    },
}

impl ReadKey {
    fn estimated_bytes(&self) -> usize {
        let strings = match self {
            ReadKey::Pair { src, dst, keep, .. } => src.len() + dst.len() + keep.len(),
            _ => 0,
        };
        64 + strings
    }

    /// A short name for diagnostics (Server-Timing and cache stats).
    fn name(&self) -> &'static str {
        match self {
            ReadKey::Matrix { .. } => "matrix",
            ReadKey::Problems { .. } => "problems",
            ReadKey::Pair { .. } => "pair",
            ReadKey::Episodes { .. } => "episodes",
            ReadKey::Coincidence { .. } => "coincidence",
            ReadKey::Baselines { .. } => "baselines",
        }
    }

    /// How long this key's answer stays fresh, or `None` for a data-epoch
    /// or day-cache lifetime (valid until a Window changes or a structural
    /// change). Matrix, Problems, Pair and Baselines depend only on stored
    /// data, and Episodes only on its day range.
    fn ttl_secs(&self, short_ttl_secs: i64) -> Option<i64> {
        match self {
            ReadKey::Episodes { .. }
            | ReadKey::Matrix { .. }
            | ReadKey::Problems { .. }
            | ReadKey::Pair { .. }
            | ReadKey::Baselines { .. } => None,
            ReadKey::Coincidence { .. } => Some(short_ttl_secs),
        }
    }

    /// Whether a Window stored or re-stored at `from_start` can change this
    /// key's answer.
    ///
    /// Matrix, Problems and Episodes for the Window at `window` read stored
    /// data at or before `window` (including history and the shown Window's
    /// own rows), so only a Window at or before it can change them. Baselines
    /// for `window` merge history strictly before `window`, so a Window at
    /// exactly `window` does not change them. Pair and Coincidence stay
    /// conservative and are cleared by any stored Window in this first
    /// increment.
    fn changed_by_window_from(&self, from_start: i64) -> bool {
        match self {
            ReadKey::Episodes { window, .. }
            | ReadKey::Matrix { window, .. }
            | ReadKey::Problems { window, .. } => from_start <= *window,
            ReadKey::Baselines { window, .. } => from_start < *window,
            ReadKey::Pair { .. } | ReadKey::Coincidence { .. } => true,
        }
    }

    /// Whether a broadcast data change can change this key's answer.
    pub(crate) fn changed_by(&self, change: DataChange) -> bool {
        match change {
            DataChange::Structural => true,
            DataChange::Windows { from_start } => self.changed_by_window_from(from_start),
        }
    }
}

/// One invalidation broadcast to background work such as the day warmer.
/// A warmer cancels an in-flight item only when this key depends on the
/// changed data, not on every collection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DataChange {
    Structural,
    Windows { from_start: i64 },
}

/// A cached read model. Each variant holds an `Arc` so returning a hit is
/// cheap and followers of an in-flight load share one result.
#[derive(Clone)]
pub(crate) enum Cached {
    Matrix(Arc<Matrix>),
    Problems(Arc<Problems>),
    Pair(Arc<PairView>),
    Episodes(Arc<Episodes>),
    Coincidence(Arc<Coincidence>),
    Baselines(Arc<Baselines>),
}

impl Cached {
    fn estimated_bytes(&self) -> usize {
        let bytes = match self {
            Cached::Matrix(m) => json_bytes(m.as_ref()),
            Cached::Problems(p) => json_bytes(p.as_ref()),
            Cached::Pair(p) => json_bytes(p.as_ref()),
            Cached::Episodes(e) => json_bytes(e.as_ref()),
            Cached::Coincidence(c) => json_bytes(c.as_ref()),
            Cached::Baselines(b) => b.estimated_bytes(),
        };
        bytes.saturating_add(128)
    }
}

fn json_bytes<T: Serialize>(value: &T) -> usize {
    serde_json::to_vec(value).map(|v| v.len()).unwrap_or(1024)
}

struct Entry {
    value: Cached,
    /// `None` means the day-cache lifetime: invalidated by a Window in its
    /// range or a structural change, never by the short TTL.
    expires_at: Option<i64>,
    bytes: usize,
}

#[derive(Clone)]
struct LoadOutcome {
    result: Result<Cached, StoreError>,
    /// The leader's absolute deadline, if it had one (interactive GET
    /// scope). Followers compare their own deadline against this to decide
    /// whether to adopt a typed Timeout or reload under their own budget.
    leader_deadline: Option<Instant>,
}

struct InFlight {
    /// Distinguishes one load of a key from a later load of the same key,
    /// so a doomed old load cannot overwrite or unregister the newer one.
    id: u64,
    tx: watch::Sender<Option<LoadOutcome>>,
}

#[derive(Default)]
struct Inner {
    next_load: u64,
    entries: HashMap<ReadKey, Entry>,
    lru: VecDeque<ReadKey>,
    total_bytes: usize,
    inflight: HashMap<ReadKey, InFlight>,
}

/// The Controller's read-model cache. See the module docs.
pub(crate) struct ReadCache {
    inner: Mutex<Inner>,
    ttl_secs: i64,
    max_entries: usize,
    max_bytes: usize,
    hits: AtomicU64,
    misses: AtomicU64,
    coalesced: AtomicU64,
    evictions: AtomicU64,
    invalidations: AtomicU64,
}

impl Default for ReadCache {
    fn default() -> Self {
        Self::with_limits(TTL_SECS, MAX_ENTRIES, MAX_BYTES)
    }
}

impl ReadCache {
    pub(crate) fn with_limits(ttl_secs: i64, max_entries: usize, max_bytes: usize) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            ttl_secs,
            max_entries,
            max_bytes,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            coalesced: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            invalidations: AtomicU64::new(0),
        }
    }

    /// Clear everything for a structural data change (Rebuild, fleet or
    /// rollup). An in-flight load from before the change is no longer allowed
    /// to store its result; its existing waiters still receive the answer it
    /// produces.
    pub(crate) fn invalidate(&self) {
        let mut g = self.inner.lock().unwrap();
        g.entries.clear();
        g.lru.clear();
        g.total_bytes = 0;
        g.inflight.clear();
        self.invalidations.fetch_add(1, Ordering::Relaxed);
    }

    /// A Window starting at `from_start` was stored or re-stored. Clear only
    /// the cached entries and in-flight loads whose answer that Window can
    /// change ([`ReadKey::changed_by_window_from`]): an ordinary new Window
    /// newer than a past Window leaves that Window's Matrix, Problems,
    /// Baselines and day answer cached, and lets an in-flight load for them
    /// finish and be stored. Affected in-flight loads are unregistered so
    /// they cannot store; their existing waiters still receive their answer.
    pub(crate) fn invalidate_windows(&self, from_start: i64) {
        let mut g = self.inner.lock().unwrap();
        let drop: Vec<ReadKey> = g
            .entries
            .keys()
            .filter(|key| key.changed_by_window_from(from_start))
            .cloned()
            .collect();
        for key in drop {
            remove_entry(&mut g, &key);
        }
        let doomed: Vec<ReadKey> = g
            .inflight
            .keys()
            .filter(|key| key.changed_by_window_from(from_start))
            .cloned()
            .collect();
        for key in doomed {
            g.inflight.remove(&key);
        }
        self.invalidations.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether `key` currently has a fresh cached value. Used by the
    /// background day warmer to skip a Window it has already computed.
    pub(crate) fn contains(&self, key: &ReadKey, clock: &dyn crate::Clock) -> bool {
        let mut g = self.inner.lock().unwrap();
        let now = clock.now();
        match g.entries.get(key) {
            Some(entry) if entry.expires_at.is_none_or(|exp| now < exp) => true,
            Some(_) => {
                remove_entry(&mut g, key);
                false
            }
            None => false,
        }
    }

    /// Whether a load of `key` is currently in flight. Used by the day
    /// warmer not to start its own load while an interactive request is
    /// already reading that day.
    pub(crate) fn has_inflight(&self, key: &ReadKey) -> bool {
        self.inner.lock().unwrap().inflight.contains_key(key)
    }

    /// Read `key`, running `load` once if no fresh cached value exists and
    /// coalescing concurrent callers behind that one load. `clock` is the
    /// Controller's clock; expiry is measured from load completion so a slow
    /// read is still reusable for the short TTL.
    ///
    /// Follower rule (unified for every origin): a follower carries its own
    /// absolute deadline from the current [`QueryScope`]. `Ok` returns the
    /// shared value; `Overloaded`/`Unavailable`/`Protocol`/`Internal`/
    /// `BadRequest` propagate without retry and are never cached; a typed
    /// `Timeout` is adopted only if the follower's own deadline expired or is
    /// no later than the leader's load deadline, otherwise the follower
    /// reloads through single-flight under its own remaining budget (bounded
    /// by its own deadline, no one-retry cap). `Dropped`/`Cancelled` are
    /// never adopted while the follower's deadline remains: it reloads
    /// single-flight, or returns its own Timeout if expired. A waiter's
    /// timeout never cancels the leader or another waiter.
    pub(crate) async fn get_or_load<F, Fut>(
        &self,
        key: ReadKey,
        clock: &dyn crate::Clock,
        mut load: F,
    ) -> Result<Cached, StoreError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = anyhow::Result<Cached>> + Send,
    {
        enum Role {
            Hit(Cached),
            Follower(watch::Receiver<Option<LoadOutcome>>),
            Leader(watch::Sender<Option<LoadOutcome>>, u64),
        }

        let key_name = key.name();
        let current_scope = QueryScope::current();
        let follower_deadline = current_scope.as_ref().and_then(|s| s.deadline());
        let deadline_exhausted = |deadline: Option<Instant>| -> bool {
            deadline.is_some_and(|d| {
                let budget = QueryBudget::from_deadline(d);
                budget.is_exhausted() || d <= Instant::now()
            })
        };
        'attempt: loop {
            let role = {
                let mut g = self.inner.lock().unwrap();
                let now = clock.now();
                let fresh = match g.entries.get(&key) {
                    Some(entry) if entry.expires_at.is_none_or(|exp| now < exp) => {
                        Some(entry.value.clone())
                    }
                    Some(_) => {
                        remove_entry(&mut g, &key);
                        None
                    }
                    None => None,
                };
                if let Some(value) = fresh {
                    touch(&mut g.lru, &key);
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    Role::Hit(value)
                } else if let Some(load) = g.inflight.get(&key) {
                    self.coalesced.fetch_add(1, Ordering::Relaxed);
                    Role::Follower(load.tx.subscribe())
                } else {
                    if deadline_exhausted(follower_deadline) {
                        return Err(StoreError::timeout());
                    }
                    g.next_load = g.next_load.wrapping_add(1);
                    let id = g.next_load;
                    let (tx, _rx) = watch::channel(None);
                    g.inflight
                        .insert(key.clone(), InFlight { id, tx: tx.clone() });
                    self.misses.fetch_add(1, Ordering::Relaxed);
                    Role::Leader(tx, id)
                }
            };

            match role {
                Role::Hit(value) => {
                    crate::timing::cache_event(key_name, "hit");
                    return Ok(value);
                }
                Role::Follower(mut rx) => {
                    crate::timing::cache_event(key_name, "coalesced");
                    loop {
                        if let Some(outcome) = rx.borrow_and_update().clone() {
                            match outcome.result {
                                Ok(value) => return Ok(value),
                                Err(error) => match error.kind() {
                                    StoreErrorKind::Overloaded
                                    | StoreErrorKind::Unavailable
                                    | StoreErrorKind::Protocol
                                    | StoreErrorKind::Internal
                                    | StoreErrorKind::BadRequest => return Err(error),
                                    StoreErrorKind::Timeout => {
                                        let adopt = match follower_deadline {
                                            Some(f) => {
                                                deadline_exhausted(Some(f))
                                                    || outcome
                                                        .leader_deadline
                                                        .is_none_or(|l| f <= l)
                                            }
                                            None => false,
                                        };
                                        if adopt {
                                            return Err(error);
                                        }
                                        // More budget than the timed-out
                                        // leader: reload under own budget.
                                        continue 'attempt;
                                    }
                                    StoreErrorKind::Cancelled => {
                                        // Adopt a dropped/cancelled leader only
                                        // when our own deadline has expired or
                                        // is no later than the leader's; a
                                        // longer-budget follower reloads
                                        // single-flight under its own budget.
                                        if deadline_exhausted(follower_deadline) {
                                            return Err(StoreError::timeout());
                                        }
                                        let adopt = match follower_deadline {
                                            Some(f) => outcome
                                                .leader_deadline
                                                .is_none_or(|l| f <= l),
                                            None => false,
                                        };
                                        if adopt {
                                            return Err(error);
                                        }
                                        continue 'attempt;
                                    }
                                },
                            }
                        }
                        if let Some(deadline) = follower_deadline {
                            let remaining = deadline.saturating_duration_since(Instant::now());
                            if remaining.is_zero() || deadline_exhausted(Some(deadline)) {
                                return Err(StoreError::timeout());
                            }
                            match tokio::time::timeout(remaining, rx.changed()).await {
                                Ok(Ok(())) => continue,
                                Ok(Err(_)) => continue 'attempt,
                                Err(_) => return Err(StoreError::timeout()),
                            }
                        } else if rx.changed().await.is_err() {
                            // The sender dropped without an outcome; retry
                            // rather than failing the request.
                            continue 'attempt;
                        }
                    }
                }
                Role::Leader(tx, load_id) => {
                    crate::timing::cache_event(key_name, "miss");
                    if deadline_exhausted(follower_deadline) {
                        // Do not start after deadline; unregister cleanly.
                        {
                            let mut g = self.inner.lock().unwrap();
                            LeaderGuard::unregister_if_current(&mut g, &key, load_id);
                        }
                        return Err(StoreError::timeout());
                    }
                    let guard = LeaderGuard {
                        cache: self,
                        key,
                        load_id,
                        clock,
                        tx,
                        deadline: follower_deadline,
                        scope: current_scope.clone(),
                        done: false,
                    };
                    let _load_clock = crate::timing::begin_load();
                    match load().await {
                        Ok(value) => {
                            let returned = value.clone();
                            guard.complete(value);
                            return Ok(returned);
                        }
                        Err(e) => {
                            let error = StoreError::from_anyhow(&e);
                            guard.fail(error.clone());
                            return Err(error);
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn stats(&self) -> CacheStats {
        let g = self.inner.lock().unwrap();
        CacheStats {
            ttl_secs: self.ttl_secs,
            max_entries: self.max_entries,
            max_bytes: self.max_bytes,
            entries: g.entries.len(),
            bytes: g.total_bytes,
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            coalesced: self.coalesced.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            invalidations: self.invalidations.load(Ordering::Relaxed),
        }
    }
}

fn touch(lru: &mut VecDeque<ReadKey>, key: &ReadKey) {
    if let Some(pos) = lru.iter().position(|k| k == key) {
        lru.remove(pos);
    }
    lru.push_back(key.clone());
}

fn remove_entry(g: &mut Inner, key: &ReadKey) {
    if let Some(entry) = g.entries.remove(key) {
        g.total_bytes = g.total_bytes.saturating_sub(entry.bytes);
    }
    if let Some(pos) = g.lru.iter().position(|k| k == key) {
        g.lru.remove(pos);
    }
}

fn prune_expired(g: &mut Inner, now: i64) {
    let expired: Vec<ReadKey> = g
        .entries
        .iter()
        .filter(|(_, entry)| entry.expires_at.is_some_and(|exp| exp <= now))
        .map(|(key, _)| key.clone())
        .collect();
    for key in expired {
        remove_entry(g, &key);
    }
}

struct LeaderGuard<'a> {
    cache: &'a ReadCache,
    key: ReadKey,
    load_id: u64,
    clock: &'a dyn crate::Clock,
    tx: watch::Sender<Option<LoadOutcome>>,
    deadline: Option<Instant>,
    /// The request scope of the leader, if any: a leader dropped because its
    /// request deadline cancelled publishes a typed Timeout to waiters,
    /// whereas a warm/invalidation drop publishes Cancelled.
    scope: Option<QueryScope>,
    done: bool,
}

impl LeaderGuard<'_> {
    /// Remove this load's registration only if it is still the current
    /// load for the key. An invalidation may have unregistered a doomed old
    /// load and a newer load may have registered in its place; the old
    /// guard must not disturb either the newer registration or its entry.
    fn unregister_if_current(g: &mut Inner, key: &ReadKey, load_id: u64) -> bool {
        if g.inflight.get(key).is_some_and(|load| load.id == load_id) {
            g.inflight.remove(key);
            true
        } else {
            false
        }
    }

    fn complete(mut self, value: Cached) {
        self.done = true;
        let cache = self.cache;
        let completed = self.clock.now();
        let bytes = value
            .estimated_bytes()
            .saturating_add(self.key.estimated_bytes());
        {
            let mut g = cache.inner.lock().unwrap();
            if Self::unregister_if_current(&mut g, &self.key, self.load_id)
                && bytes <= cache.max_bytes
            {
                let expires_at = self
                    .key
                    .ttl_secs(cache.ttl_secs)
                    .map(|ttl| completed.saturating_add(ttl));
                remove_entry(&mut g, &self.key);
                g.entries.insert(
                    self.key.clone(),
                    Entry {
                        value: value.clone(),
                        expires_at,
                        bytes,
                    },
                );
                g.lru.push_back(self.key.clone());
                g.total_bytes = g.total_bytes.saturating_add(bytes);
                // Drop everything whose TTL has expired, then evict by entry
                // count and byte budget, least recently used first.
                prune_expired(&mut g, completed);
                while g.entries.len() > cache.max_entries || g.total_bytes > cache.max_bytes {
                    let Some(key) = g.lru.pop_front() else {
                        break;
                    };
                    if g.entries.contains_key(&key) {
                        remove_entry(&mut g, &key);
                        cache.evictions.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        let _ = self.tx.send(Some(LoadOutcome {
            result: Ok(value),
            leader_deadline: self.deadline,
        }));
    }

    fn fail(mut self, error: StoreError) {
        self.done = true;
        {
            let mut g = self.cache.inner.lock().unwrap();
            Self::unregister_if_current(&mut g, &self.key, self.load_id);
        }
        let _ = self.tx.send(Some(LoadOutcome {
            result: Err(error),
            leader_deadline: self.deadline,
        }));
    }
}

impl Drop for LeaderGuard<'_> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        {
            let mut g = self.cache.inner.lock().unwrap();
            Self::unregister_if_current(&mut g, &self.key, self.load_id);
        }
        let error = if self.scope.as_ref().and_then(|s| s.cancel_reason())
            == Some(CancelReason::Deadline)
        {
            StoreError::timeout()
        } else {
            StoreError::cancelled()
        };
        let _ = self.tx.send(Some(LoadOutcome {
            result: Err(error),
            leader_deadline: self.deadline,
        }));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};

    use pingmesh_export::{Family, Protocol};
    use tokio::sync::Notify;

    use super::*;
    use crate::coincidence::{Coincidence, HostBurst};
    use crate::query::QueryOrigin;

    struct TestClock(AtomicI64);

    impl Clone for TestClock {
        fn clone(&self) -> Self {
            Self(AtomicI64::new(self.0.load(Ordering::SeqCst)))
        }
    }

    impl TestClock {
        fn at(secs: i64) -> Self {
            Self(AtomicI64::new(secs))
        }

        fn advance(&self, secs: i64) {
            self.0.fetch_add(secs, Ordering::SeqCst);
        }
    }

    impl crate::Clock for TestClock {
        fn now(&self) -> i64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    fn key(n: u64) -> ReadKey {
        ReadKey::Coincidence {
            span_secs: 3600,
            min_peers: n,
        }
    }

    fn day_key(window: i64) -> ReadKey {
        ReadKey::Episodes {
            family: Family::Ipv4,
            protocol: Protocol::Tcp,
            window,
        }
    }

    fn matrix_key(window: i64) -> ReadKey {
        ReadKey::Matrix {
            family: Family::Ipv4,
            protocol: Protocol::Tcp,
            window,
        }
    }

    fn problems_key(window: i64) -> ReadKey {
        ReadKey::Problems {
            family: Family::Ipv4,
            protocol: Protocol::Tcp,
            window,
        }
    }

    fn baselines_key(window: i64) -> ReadKey {
        ReadKey::Baselines {
            family: Family::Ipv4,
            protocol: Protocol::Tcp,
            window,
        }
    }

    fn pair_key(window: i64) -> ReadKey {
        ReadKey::Pair {
            src: "ams".into(),
            dst: "fra".into(),
            family: Family::Ipv4,
            protocol: Protocol::Tcp,
            window,
            history_windows: 120,
            keep: String::new(),
        }
    }

    fn value(min_peers: u64) -> Cached {
        Cached::Coincidence(Arc::new(Coincidence {
            since: 1_000,
            min_peers,
            ..Default::default()
        }))
    }

    fn min_peers(c: &Cached) -> u64 {
        match c {
            Cached::Coincidence(c) => c.min_peers,
            _ => unreachable!(),
        }
    }

    #[tokio::test]
    async fn entries_are_fresh_until_the_ttl_and_a_full_invalidation_clears_them() {
        let cache = ReadCache::with_limits(2, 8, 1024 * 1024);
        let clock = TestClock::at(100);
        let calls = AtomicUsize::new(0);
        let load = |n: u64| {
            let calls = &calls;
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(value(n))
            }
        };
        assert_eq!(
            min_peers(&cache.get_or_load(key(3), &clock, || load(3)).await.unwrap()),
            3
        );
        clock.advance(1);
        assert_eq!(
            min_peers(&cache.get_or_load(key(3), &clock, || load(3)).await.unwrap()),
            3
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "within the TTL it is a hit"
        );
        assert_eq!(cache.stats().hits, 1);
        assert_eq!(cache.stats().misses, 1);

        // At the TTL boundary the answer is no longer fresh.
        clock.advance(1);
        assert_eq!(
            min_peers(&cache.get_or_load(key(3), &clock, || load(4)).await.unwrap()),
            4
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(cache.stats().misses, 2);

        // A structural invalidation clears entries even before the TTL.
        cache.invalidate();
        assert_eq!(
            min_peers(&cache.get_or_load(key(3), &clock, || load(5)).await.unwrap()),
            5
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(cache.stats().invalidations, 1);
    }

    #[tokio::test]
    async fn a_slow_load_expires_from_completion_not_request_start() {
        let cache = ReadCache::with_limits(2, 8, 1024 * 1024);
        let clock = TestClock::at(100);
        let calls = AtomicUsize::new(0);
        let got = cache
            .get_or_load(key(3), &clock, || async {
                calls.fetch_add(1, Ordering::SeqCst);
                // The read took five seconds, longer than the two-second TTL.
                clock.advance(5);
                Ok(value(3))
            })
            .await
            .unwrap();
        assert_eq!(min_peers(&got), 3);
        // Stored at completion (105), so it is still fresh immediately after
        // the slow read rather than already expired from its start (100).
        let hit = cache
            .get_or_load(key(3), &clock, || async {
                panic!("a completed slow read is still fresh for the TTL")
            })
            .await
            .unwrap();
        assert_eq!(min_peers(&hit), 3);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Two seconds after completion (107) it expires.
        clock.advance(2);
        let fresh = cache
            .get_or_load(key(3), &clock, || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(value(4))
            })
            .await
            .unwrap();
        assert_eq!(min_peers(&fresh), 4);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn concurrent_requests_for_one_key_run_the_loader_once() {
        let cache = Arc::new(ReadCache::with_limits(2, 8, 1024 * 1024));
        let clock = Arc::new(TestClock::at(100));
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let mut tasks = Vec::new();
        for _ in 0..16 {
            let cache = Arc::clone(&cache);
            let clock = Arc::clone(&clock);
            let calls = Arc::clone(&calls);
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            tasks.push(tokio::spawn(async move {
                cache
                    .get_or_load(key(3), clock.as_ref(), || {
                        let calls = Arc::clone(&calls);
                        let started = Arc::clone(&started);
                        let release = Arc::clone(&release);
                        async move {
                            calls.fetch_add(1, Ordering::SeqCst);
                            started.notify_one();
                            release.notified().await;
                            Ok(value(3))
                        }
                    })
                    .await
            }));
        }
        // Wait for the one leader to enter the loader, then let the others
        // queue behind it.
        started.notified().await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        release.notify_waiters();
        let results = futures_util::future::join_all(tasks).await;
        for r in results {
            assert_eq!(min_peers(&r.unwrap().unwrap()), 3);
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "one loader for all waiters"
        );
        let stats = cache.stats();
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.coalesced, 15);
        assert_eq!(stats.entries, 1);
    }

    #[tokio::test]
    async fn a_failed_load_reaches_its_waiters_and_is_not_cached() {
        let cache = ReadCache::with_limits(2, 8, 1024 * 1024);
        let clock = TestClock::at(100);
        let calls = AtomicUsize::new(0);
        let err = match cache
            .get_or_load(key(3), &clock, || async {
                calls.fetch_add(1, Ordering::SeqCst);
                anyhow::bail!("database down")
            })
            .await
        {
            Err(e) => e,
            Ok(_) => panic!("the failed read must return its error"),
        };
        assert_eq!(err.kind(), StoreErrorKind::Internal);
        assert!(!err.to_string().contains("database down"));
        // The next request retries rather than seeing the failure.
        let ok = cache
            .get_or_load(key(3), &clock, || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(value(3))
            })
            .await
            .unwrap();
        assert_eq!(min_peers(&ok), 3);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(cache.stats().entries, 1);
    }

    #[tokio::test]
    async fn an_inflight_load_from_before_an_invalidation_is_not_cached() {
        let cache = Arc::new(ReadCache::with_limits(2, 8, 1024 * 1024));
        let clock = Arc::new(TestClock::at(100));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let task = {
            let cache = Arc::clone(&cache);
            let clock = Arc::clone(&clock);
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            tokio::spawn(async move {
                cache
                    .get_or_load(key(3), clock.as_ref(), || {
                        let started = Arc::clone(&started);
                        let release = Arc::clone(&release);
                        async move {
                            started.notify_one();
                            release.notified().await;
                            Ok(value(3))
                        }
                    })
                    .await
            })
        };
        started.notified().await;
        cache.invalidate();
        release.notify_waiters();
        assert_eq!(min_peers(&task.await.unwrap().unwrap()), 3);
        assert_eq!(cache.stats().entries, 0, "old result was not stored");
        // The next request starts a fresh load.
        let ok = cache
            .get_or_load(key(3), clock.as_ref(), || async { Ok(value(4)) })
            .await
            .unwrap();
        assert_eq!(min_peers(&ok), 4);
    }

    #[tokio::test]
    async fn a_cancelled_warm_load_drops_its_future_and_waiters_retry_once() {
        let cache = Arc::new(ReadCache::with_limits(2, 8, 1024 * 1024));
        let clock = Arc::new(TestClock::at(100));
        let warm_calls = Arc::new(AtomicUsize::new(0));
        let fresh_calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let dropped = Arc::new(AtomicBool::new(false));
        let (epoch_tx, _) = watch::channel(0u64);

        struct DroppedOnDrop(Arc<AtomicBool>);
        impl Drop for DroppedOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        // A background warm load that the epoch watch will cancel mid-flight.
        let warm = {
            let cache = Arc::clone(&cache);
            let clock = Arc::clone(&clock);
            let warm_calls = Arc::clone(&warm_calls);
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            let dropped = Arc::clone(&dropped);
            let mut epoch_rx = epoch_tx.subscribe();
            tokio::spawn(async move {
                let load = cache.get_or_load(key(3), clock.as_ref(), || {
                    let warm_calls = Arc::clone(&warm_calls);
                    let started = Arc::clone(&started);
                    let release = Arc::clone(&release);
                    let dropped = Arc::clone(&dropped);
                    async move {
                        warm_calls.fetch_add(1, Ordering::SeqCst);
                        let _drop_guard = DroppedOnDrop(dropped);
                        started.notify_one();
                        release.notified().await;
                        Ok(value(3))
                    }
                });
                tokio::pin!(load);
                tokio::select! {
                    biased;
                    result = &mut load => Some(result),
                    _ = async {
                        loop {
                            if *epoch_rx.borrow_and_update() != 0 {
                                break;
                            }
                            if epoch_rx.changed().await.is_err() {
                                break;
                            }
                        }
                    } => None,
                }
            })
        };
        started.notified().await;

        // An interactive request arrives before invalidation and coalesces on
        // the warm load.
        let follower = {
            let cache = Arc::clone(&cache);
            let clock = Arc::clone(&clock);
            let fresh_calls = Arc::clone(&fresh_calls);
            tokio::spawn(async move {
                cache
                    .get_or_load(key(3), clock.as_ref(), || {
                        let fresh_calls = Arc::clone(&fresh_calls);
                        async move {
                            fresh_calls.fetch_add(1, Ordering::SeqCst);
                            Ok(value(4))
                        }
                    })
                    .await
            })
        };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if cache.stats().coalesced == 1 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the interactive request did not coalesce on the warm load"
            );
            tokio::task::yield_now().await;
        }

        // The data epoch changes: invalidate the cache and cancel the warm,
        // as the Controller's epoch watch does mid-warm.
        cache.invalidate();
        epoch_tx.send_replace(1);
        let warm_result = tokio::time::timeout(std::time::Duration::from_secs(5), warm)
            .await
            .expect("the warm select wakes on the epoch change")
            .unwrap();
        assert!(warm_result.is_none(), "the warm item was cancelled");
        assert!(
            dropped.load(Ordering::SeqCst),
            "the in-flight warm load future was dropped"
        );

        // The coalesced waiter retried in the new epoch and is cached once.
        let got = tokio::time::timeout(std::time::Duration::from_secs(5), follower)
            .await
            .expect("the coalesced waiter retries")
            .unwrap()
            .unwrap();
        assert_eq!(min_peers(&got), 4);
        assert_eq!(warm_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            fresh_calls.load(Ordering::SeqCst),
            1,
            "the waiter ran one fresh load, with no abandoned duplicate"
        );
        let hit = cache
            .get_or_load(key(3), clock.as_ref(), || async {
                panic!("the retried load is cached in the new epoch")
            })
            .await
            .unwrap();
        assert_eq!(min_peers(&hit), 4);
        let stats = cache.stats();
        assert_eq!(stats.entries, 1);
        assert!(stats.bytes <= stats.max_bytes, "{stats:?}");
    }

    #[tokio::test]
    async fn day_episodes_keep_their_lifetime_and_only_lose_affected_ranges() {
        let cache = ReadCache::with_limits(2, 8, 1024 * 1024);
        let clock = TestClock::at(100);
        let calls = AtomicUsize::new(0);
        let load = |n: u64| {
            let calls = &calls;
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(value(n))
            }
        };
        cache
            .get_or_load(day_key(1000), &clock, || load(1))
            .await
            .unwrap();
        cache
            .get_or_load(day_key(2000), &clock, || load(2))
            .await
            .unwrap();
        cache
            .get_or_load(matrix_key(1000), &clock, || load(3))
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // Well past the short TTL both the day answer and the data-epoch
        // Matrix answer are still cached.
        clock.advance(10);
        let day = cache
            .get_or_load(day_key(1000), &clock, || async {
                panic!("the day cache does not expire on the short TTL")
            })
            .await
            .unwrap();
        assert_eq!(min_peers(&day), 1);
        let matrix = cache
            .get_or_load(matrix_key(1000), &clock, || async {
                panic!("the Matrix lives until the data epoch changes")
            })
            .await
            .unwrap();
        assert_eq!(min_peers(&matrix), 3);

        // A Window at 1500 can change the day ending at 2000 but not the
        // one ending at 1000; the Matrix for 1000 reads only data at or
        // before its own Window, so it survives a newer Window too.
        cache.invalidate_windows(1500);
        assert!(cache.contains(&day_key(1000), &clock));
        let day = cache
            .get_or_load(day_key(1000), &clock, || async {
                panic!("an older day survives a newer Window")
            })
            .await
            .unwrap();
        assert_eq!(min_peers(&day), 1);
        let later = cache
            .get_or_load(day_key(2000), &clock, || async { Ok(value(5)) })
            .await
            .unwrap();
        assert_eq!(min_peers(&later), 5);
        let matrix = cache
            .get_or_load(matrix_key(1000), &clock, || async {
                panic!("Matrix 1000 survives a newer Window at 1500")
            })
            .await
            .unwrap();
        assert_eq!(min_peers(&matrix), 3);

        // A Window at exactly the cached day's last Window changes it and
        // Matrix 1000, but not Baselines 1000 (which read strictly earlier).
        cache
            .get_or_load(baselines_key(1000), &clock, || async { Ok(value(9)) })
            .await
            .unwrap();
        cache.invalidate_windows(1000);
        assert!(!cache.contains(&matrix_key(1000), &clock));
        assert!(cache.contains(&baselines_key(1000), &clock));
        let day = cache
            .get_or_load(day_key(1000), &clock, || async { Ok(value(7)) })
            .await
            .unwrap();
        assert_eq!(min_peers(&day), 7);

        // A Window before 1000 clears Baselines 1000 too.
        cache.invalidate_windows(940);
        assert!(!cache.contains(&baselines_key(1000), &clock));

        // A structural invalidation clears the day entries too.
        cache.invalidate();
        let day = cache
            .get_or_load(day_key(1000), &clock, || async { Ok(value(8)) })
            .await
            .unwrap();
        assert_eq!(min_peers(&day), 8);
        assert_eq!(cache.stats().invalidations, 4);
    }

    #[tokio::test]
    async fn window_invalidation_only_evicts_keys_that_depend_on_the_window() {
        let cache = ReadCache::with_limits(2, 32, 1024 * 1024);
        let clock = TestClock::at(100);
        let mut calls = 0u64;
        for key in [
            matrix_key(2000),
            problems_key(2000),
            day_key(2000),
            baselines_key(2000),
        ] {
            calls += 1;
            let n = calls;
            cache
                .get_or_load(key, &clock, || async move { Ok(value(n)) })
                .await
                .unwrap();
        }
        cache
            .get_or_load(pair_key(2000), &clock, || async { Ok(value(90)) })
            .await
            .unwrap();
        cache
            .get_or_load(key(3), &clock, || async { Ok(value(91)) })
            .await
            .unwrap();

        // W+1=2060 changes none of Matrix, Problems, Episodes or Baselines
        // for W=2000. Pair and Coincidence stay conservative.
        cache.invalidate_windows(2060);
        assert!(cache.contains(&matrix_key(2000), &clock));
        assert!(cache.contains(&problems_key(2000), &clock));
        assert!(cache.contains(&day_key(2000), &clock));
        assert!(cache.contains(&baselines_key(2000), &clock));
        assert!(!cache.contains(&pair_key(2000), &clock));
        assert!(!cache.contains(&key(3), &clock));

        // Exactly W evicts Matrix, Problems and Episodes for W, not
        // Baselines for W (they read data strictly before W).
        cache.invalidate_windows(2000);
        assert!(!cache.contains(&matrix_key(2000), &clock));
        assert!(!cache.contains(&problems_key(2000), &clock));
        assert!(!cache.contains(&day_key(2000), &clock));
        assert!(cache.contains(&baselines_key(2000), &clock));

        // W-1=1940 evicts Baselines for W as well.
        cache.invalidate_windows(1940);
        assert!(!cache.contains(&baselines_key(2000), &clock));

        // Direct boundary checks for every key shape.
        assert!(matrix_key(2000).changed_by_window_from(2000));
        assert!(problems_key(2000).changed_by_window_from(1940));
        assert!(!matrix_key(2000).changed_by_window_from(2060));
        assert!(!day_key(2000).changed_by_window_from(2060));
        assert!(day_key(2000).changed_by_window_from(2000));
        assert!(baselines_key(2000).changed_by_window_from(1940));
        assert!(!baselines_key(2000).changed_by_window_from(2000));
        assert!(!baselines_key(2000).changed_by_window_from(2060));
        assert!(pair_key(2000).changed_by_window_from(2060));
        assert!(key(3).changed_by_window_from(2060));
    }

    #[tokio::test]
    async fn an_unaffected_inflight_load_survives_a_newer_window_and_is_stored() {
        let cache = Arc::new(ReadCache::with_limits(2, 32, 1024 * 1024));
        let clock = Arc::new(TestClock::at(100));
        for key in [
            matrix_key(2000),
            problems_key(2000),
            day_key(2000),
            baselines_key(2000),
        ] {
            let started = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let task = {
                let cache = Arc::clone(&cache);
                let clock = Arc::clone(&clock);
                let started = Arc::clone(&started);
                let release = Arc::clone(&release);
                let key = key.clone();
                tokio::spawn(async move {
                    cache
                        .get_or_load(key, clock.as_ref(), || {
                            let started = Arc::clone(&started);
                            let release = Arc::clone(&release);
                            async move {
                                started.notify_one();
                                release.notified().await;
                                Ok(value(42))
                            }
                        })
                        .await
                })
            };
            started.notified().await;
            // An ordinary new Window W+1=2060 cannot change any of these
            // keys for W=2000: the in-flight load stays registered, finishes
            // and is cached.
            cache.invalidate_windows(2060);
            assert!(cache.has_inflight(&key), "{key:?}");
            release.notify_one();
            let got = task.await.unwrap().unwrap();
            assert_eq!(min_peers(&got), 42);
            assert!(cache.contains(&key, clock.as_ref()), "{key:?} was stored");
            let hit = cache
                .get_or_load(key, clock.as_ref(), || async {
                    panic!("the surviving in-flight load was cached")
                })
                .await
                .unwrap();
            assert_eq!(min_peers(&hit), 42);
        }
    }

    #[tokio::test]
    async fn a_doomed_old_load_cannot_overwrite_or_unregister_a_newer_load() {
        let cache = Arc::new(ReadCache::with_limits(2, 32, 1024 * 1024));
        let clock = Arc::new(TestClock::at(100));
        let key = matrix_key(2000);
        let old_started = Arc::new(Notify::new());
        let old_release = Arc::new(Notify::new());
        let old = {
            let cache = Arc::clone(&cache);
            let clock = Arc::clone(&clock);
            let old_started = Arc::clone(&old_started);
            let old_release = Arc::clone(&old_release);
            let key = key.clone();
            tokio::spawn(async move {
                cache
                    .get_or_load(key, clock.as_ref(), || {
                        let old_started = Arc::clone(&old_started);
                        let old_release = Arc::clone(&old_release);
                        async move {
                            old_started.notify_one();
                            old_release.notified().await;
                            Ok(value(1))
                        }
                    })
                    .await
            })
        };
        old_started.notified().await;

        // A Window at exactly W invalidates Matrix W: the old load is
        // unregistered (doomed) while its existing caller keeps waiting.
        cache.invalidate_windows(2000);
        assert!(!cache.has_inflight(&key));
        assert!(!cache.contains(&key, clock.as_ref()));

        // A new load for the same key starts and registers while the old one
        // is still running.
        let new_started = Arc::new(Notify::new());
        let new_release = Arc::new(Notify::new());
        let new = {
            let cache = Arc::clone(&cache);
            let clock = Arc::clone(&clock);
            let new_started = Arc::clone(&new_started);
            let new_release = Arc::clone(&new_release);
            let key = key.clone();
            tokio::spawn(async move {
                cache
                    .get_or_load(key, clock.as_ref(), || {
                        let new_started = Arc::clone(&new_started);
                        let new_release = Arc::clone(&new_release);
                        async move {
                            new_started.notify_one();
                            new_release.notified().await;
                            Ok(value(2))
                        }
                    })
                    .await
            })
        };
        new_started.notified().await;
        assert!(cache.has_inflight(&key));

        // The doomed old load finishes first: it still answers its own
        // waiter, but must not store or unregister the newer load.
        old_release.notify_one();
        let old_got = old.await.unwrap().unwrap();
        assert_eq!(min_peers(&old_got), 1);
        assert!(
            cache.has_inflight(&key),
            "the old guard must not remove the new in-flight entry"
        );
        assert!(
            !cache.contains(&key, clock.as_ref()),
            "old result not stored"
        );

        // The newer load finishes and is cached as the answer.
        new_release.notify_one();
        let new_got = new.await.unwrap().unwrap();
        assert_eq!(min_peers(&new_got), 2);
        let hit = cache
            .get_or_load(key, clock.as_ref(), || async {
                panic!("the newer load is cached")
            })
            .await
            .unwrap();
        assert_eq!(min_peers(&hit), 2);
    }

    #[tokio::test]
    async fn a_doomed_old_load_is_not_stored_after_an_affecting_window_or_structure() {
        for (label, key, invalidation) in [
            (
                "Window at W",
                matrix_key(2000),
                WindowInvalidation::Window(2000),
            ),
            (
                "Window before W",
                matrix_key(2000),
                WindowInvalidation::Window(1940),
            ),
            (
                "structural",
                matrix_key(2000),
                WindowInvalidation::Structural,
            ),
        ] {
            let cache = Arc::new(ReadCache::with_limits(2, 32, 1024 * 1024));
            let clock = Arc::new(TestClock::at(100));
            let started = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let task = {
                let cache = Arc::clone(&cache);
                let clock = Arc::clone(&clock);
                let started = Arc::clone(&started);
                let release = Arc::clone(&release);
                let key = key.clone();
                tokio::spawn(async move {
                    cache
                        .get_or_load(key, clock.as_ref(), || {
                            let started = Arc::clone(&started);
                            let release = Arc::clone(&release);
                            async move {
                                started.notify_one();
                                release.notified().await;
                                Ok(value(7))
                            }
                        })
                        .await
                })
            };
            started.notified().await;
            match invalidation {
                WindowInvalidation::Window(from) => cache.invalidate_windows(from),
                WindowInvalidation::Structural => cache.invalidate(),
            }
            assert!(!cache.has_inflight(&key), "{label}");
            release.notify_one();
            assert_eq!(min_peers(&task.await.unwrap().unwrap()), 7);
            assert!(
                !cache.contains(&key, clock.as_ref()),
                "{label}: the doomed load must not be stored"
            );
        }
    }

    enum WindowInvalidation {
        Window(i64),
        Structural,
    }

    #[tokio::test]
    async fn memory_is_bounded_by_entry_count_and_bytes_and_lru_evicts() {
        let cache = ReadCache::with_limits(2, 3, 1024 * 1024);
        let clock = TestClock::at(100);
        for i in 1..=5 {
            cache
                .get_or_load(key(i), &clock, || async { Ok(value(i)) })
                .await
                .unwrap();
        }
        let stats = cache.stats();
        assert_eq!(stats.entries, 3);
        assert!(stats.entries <= stats.max_entries);
        assert!(stats.bytes <= stats.max_bytes);
        assert!(stats.evictions >= 2);
        // Key 1 was evicted, so asking again runs the loader.
        let calls = AtomicUsize::new(0);
        let got = cache
            .get_or_load(key(1), &clock, || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(value(1))
            })
            .await
            .unwrap();
        assert_eq!(min_peers(&got), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Key 5 is still among the three most recent entries.
        cache
            .get_or_load(key(5), &clock, || async { panic!("5 is still cached") })
            .await
            .unwrap();

        // Byte budget: oversized values are returned but not stored.
        let tiny = ReadCache::with_limits(2, 64, 300);
        let big = Cached::Coincidence(Arc::new(Coincidence {
            since: 0,
            min_peers: 1,
            host_bursts: vec![HostBurst {
                source: "x".repeat(2048),
                at: 1,
                destinations: 2,
                lost: 2,
                causes: String::new(),
            }],
            protocol_pairs: Vec::new(),
        }));
        let got = tiny
            .get_or_load(key(1), &clock, || async { Ok(big.clone()) })
            .await
            .unwrap();
        assert_eq!(min_peers(&got), 1);
        assert_eq!(tiny.stats().entries, 0, "oversized value is not retained");
        assert!(tiny.stats().bytes <= tiny.stats().max_bytes);
    }

    #[test]
    fn matrix_baseline_keys_and_values_are_distinct() {
        // A small compile-time guard that the family/protocol/window key
        // carries every dimension.
        let a = ReadKey::Matrix {
            family: Family::Ipv4,
            protocol: Protocol::Tcp,
            window: 100,
        };
        let b = ReadKey::Matrix {
            family: Family::Ipv6,
            protocol: Protocol::Tcp,
            window: 100,
        };
        let c = ReadKey::Matrix {
            family: Family::Ipv4,
            protocol: Protocol::Icmp,
            window: 100,
        };
        let d = ReadKey::Matrix {
            family: Family::Ipv4,
            protocol: Protocol::Tcp,
            window: 160,
        };
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
    }

    // ------------------------------------------------------------ issue #69 follower rules

    async fn wait_until<F: FnMut() -> bool>(mut cond: F, within: std::time::Duration, what: &str) {
        let deadline = std::time::Instant::now() + within;
        loop {
            if cond() {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    }

    fn scope_with(deadline: Option<std::time::Instant>, origin: QueryOrigin) -> QueryScope {
        QueryScope::new(
            "req-cache-test".into(),
            origin,
            deadline,
            "/test",
            Vec::new(),
            100,
        )
    }

    #[tokio::test]
    async fn follower_reloads_typed_timeout_under_its_own_longer_deadline() {
        let cache = Arc::new(ReadCache::with_limits(2, 8, 1024 * 1024));
        let clock = Arc::new(TestClock::at(100));
        let calls = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Notify::new());
        let leader_deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        let follower_deadline = std::time::Instant::now() + std::time::Duration::from_millis(2500);
        let leader = {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            let release = Arc::clone(&release);
            let clock = Arc::clone(&clock);
            tokio::spawn(async move {
                scope_with(Some(leader_deadline), QueryOrigin::HttpGet)
                    .enter(async move {
                        cache
                            .get_or_load(key(3), clock.as_ref(), || {
                                let calls = Arc::clone(&calls);
                                let release = Arc::clone(&release);
                                async move {
                                    calls.fetch_add(1, Ordering::SeqCst);
                                    release.notified().await;
                                    Err(anyhow::Error::new(StoreError::timeout()))
                                }
                            })
                            .await
                    })
                    .await
            })
        };
        wait_until(
            || cache.stats().misses >= 1,
            std::time::Duration::from_secs(1),
            "leader started",
        )
        .await;
        let follower = {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            let clock = Arc::clone(&clock);
            tokio::spawn(async move {
                scope_with(Some(follower_deadline), QueryOrigin::HttpGet)
                    .enter(async move {
                        cache
                            .get_or_load(key(3), clock.as_ref(), || {
                                let calls = Arc::clone(&calls);
                                async move {
                                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                                    assert!(n >= 2, "leader ran first");
                                    Ok(value(7))
                                }
                            })
                            .await
                    })
                    .await
            })
        };
        wait_until(
            || cache.stats().coalesced >= 1,
            std::time::Duration::from_secs(1),
            "follower joined leader",
        )
        .await;
        release.notify_one();
        let _ = leader.await.unwrap();
        let got = follower
            .await
            .unwrap()
            .expect("follower reloads and succeeds");
        assert_eq!(min_peers(&got), 7);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "leader + one follower reload"
        );
    }

    #[tokio::test]
    async fn follower_adopts_timeout_when_its_deadline_is_no_later_than_leaders() {
        let cache = Arc::new(ReadCache::with_limits(2, 8, 1024 * 1024));
        let clock = Arc::new(TestClock::at(100));
        let calls = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Notify::new());
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(2500);
        let leader = {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            let release = Arc::clone(&release);
            let clock = Arc::clone(&clock);
            tokio::spawn(async move {
                scope_with(Some(deadline), QueryOrigin::HttpGet)
                    .enter(async move {
                        cache
                            .get_or_load(key(3), clock.as_ref(), || {
                                let calls = Arc::clone(&calls);
                                let release = Arc::clone(&release);
                                async move {
                                    calls.fetch_add(1, Ordering::SeqCst);
                                    release.notified().await;
                                    Err(anyhow::Error::new(StoreError::timeout()))
                                }
                            })
                            .await
                    })
                    .await
            })
        };
        let follower = {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            let clock = Arc::clone(&clock);
            tokio::spawn(async move {
                // Earlier deadline than the leader's: adopt the typed timeout.
                let earlier = std::time::Instant::now() + std::time::Duration::from_millis(2000);
                scope_with(Some(earlier), QueryOrigin::HttpGet)
                    .enter(async move {
                        cache
                            .get_or_load(key(3), clock.as_ref(), || {
                                let calls = Arc::clone(&calls);
                                async move {
                                    calls.fetch_add(1, Ordering::SeqCst);
                                    Ok(value(9))
                                }
                            })
                            .await
                    })
                    .await
            })
        };
        wait_until(
            || cache.stats().coalesced >= 1,
            std::time::Duration::from_secs(1),
            "follower joined",
        )
        .await;
        release.notify_one();
        let _ = leader.await.unwrap();
        let err = match follower.await.unwrap() {
            Err(e) => e,
            Ok(_) => panic!("follower with no later deadline adopts Timeout"),
        };
        assert_eq!(err.kind(), StoreErrorKind::Timeout);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no reload");
    }

    #[tokio::test]
    async fn background_scope_behind_timed_out_interactive_leader_reloads_under_its_own_budget() {
        let cache = Arc::new(ReadCache::with_limits(2, 8, 1024 * 1024));
        let clock = Arc::new(TestClock::at(100));
        let calls = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Notify::new());
        let leader = {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            let release = Arc::clone(&release);
            let clock = Arc::clone(&clock);
            tokio::spawn(async move {
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
                scope_with(Some(deadline), QueryOrigin::HttpGet)
                    .enter(async move {
                        cache
                            .get_or_load(key(3), clock.as_ref(), || {
                                let calls = Arc::clone(&calls);
                                let release = Arc::clone(&release);
                                async move {
                                    calls.fetch_add(1, Ordering::SeqCst);
                                    release.notified().await;
                                    Err(anyhow::Error::new(StoreError::timeout()))
                                }
                            })
                            .await
                    })
                    .await
            })
        };
        wait_until(
            || cache.stats().misses >= 1,
            std::time::Duration::from_secs(1),
            "interactive leader started",
        )
        .await;
        let follower = {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            let clock = Arc::clone(&clock);
            tokio::spawn(async move {
                let scope = QueryScope::background(QueryOrigin::Alert, None);
                scope
                    .enter(async move {
                        cache
                            .get_or_load(key(3), clock.as_ref(), || {
                                let calls = Arc::clone(&calls);
                                async move {
                                    assert!(calls.fetch_add(1, Ordering::SeqCst) >= 1);
                                    Ok(value(11))
                                }
                            })
                            .await
                    })
                    .await
            })
        };
        wait_until(
            || cache.stats().coalesced >= 1,
            std::time::Duration::from_secs(1),
            "background follower joined",
        )
        .await;
        release.notify_one();
        let _ = leader.await.unwrap();
        let got = follower
            .await
            .unwrap()
            .expect("background follower reloads");
        assert_eq!(min_peers(&got), 11);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn overloaded_and_unavailable_propagate_without_retry_and_are_not_cached() {
        for error in [
            StoreError::overloaded(Some(241)),
            StoreError::unavailable(Some(497)),
            StoreError::protocol(),
        ] {
            let cache = Arc::new(ReadCache::with_limits(2, 8, 1024 * 1024));
            let clock = Arc::new(TestClock::at(100));
            let calls = Arc::new(AtomicUsize::new(0));
            let release = Arc::new(Notify::new());
            let kind = error.kind();
            let leader_error = error.clone();
            let leader = {
                let cache = Arc::clone(&cache);
                let calls = Arc::clone(&calls);
                let release = Arc::clone(&release);
                let clock = Arc::clone(&clock);
                tokio::spawn(async move {
                    let deadline =
                        std::time::Instant::now() + std::time::Duration::from_millis(2500);
                    scope_with(Some(deadline), QueryOrigin::HttpGet)
                        .enter(async move {
                            cache
                                .get_or_load(key(3), clock.as_ref(), || {
                                    let calls = Arc::clone(&calls);
                                    let release = Arc::clone(&release);
                                    let error = leader_error.clone();
                                    async move {
                                        calls.fetch_add(1, Ordering::SeqCst);
                                        release.notified().await;
                                        Err(anyhow::Error::new(error))
                                    }
                                })
                                .await
                        })
                        .await
                })
            };
            wait_until(
                || cache.stats().misses >= 1,
                std::time::Duration::from_secs(1),
                "leader started",
            )
            .await;
            let follower = {
                let cache = Arc::clone(&cache);
                let calls = Arc::clone(&calls);
                let clock = Arc::clone(&clock);
                tokio::spawn(async move {
                    let deadline =
                        std::time::Instant::now() + std::time::Duration::from_millis(2500);
                    scope_with(Some(deadline), QueryOrigin::HttpGet)
                        .enter(async move {
                            cache
                                .get_or_load(key(3), clock.as_ref(), || {
                                    let calls = Arc::clone(&calls);
                                    async move {
                                        calls.fetch_add(1, Ordering::SeqCst);
                                        Ok(value(12))
                                    }
                                })
                                .await
                        })
                        .await
                })
            };
            wait_until(
                || cache.stats().coalesced >= 1,
                std::time::Duration::from_secs(1),
                "follower joined",
            )
            .await;
            release.notify_one();
            let _ = leader.await.unwrap();
            let err = match follower.await.unwrap() {
                Err(e) => e,
                Ok(_) => panic!("non-timeout error must propagate"),
            };
            assert_eq!(err.kind(), kind);
            assert_eq!(calls.load(Ordering::SeqCst), 1, "no retry on {:?}", kind);
            assert_eq!(cache.stats().entries, 0, "error not cached");
        }
    }

    #[tokio::test]
    async fn dropped_leaders_are_never_adopted_and_successive_disconnects_still_succeed() {
        let cache = Arc::new(ReadCache::with_limits(2, 8, 1024 * 1024));
        let clock = Arc::new(TestClock::at(100));
        let calls = Arc::new(AtomicUsize::new(0));
        let leader1_deadline =
            std::time::Instant::now() + std::time::Duration::from_millis(1000);
        let leader2_deadline =
            std::time::Instant::now() + std::time::Duration::from_millis(2000);
        let survivor_deadline =
            std::time::Instant::now() + std::time::Duration::from_millis(4000);

        // viewer1 is the first leader; call 1 blocks forever.
        let viewer1 = {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            let clock = clock.clone();
            let clock = Arc::clone(&clock);
            tokio::spawn(async move {
                scope_with(Some(leader1_deadline), QueryOrigin::HttpGet)
                    .enter(async move {
                        cache
                            .get_or_load(key(3), clock.as_ref(), || {
                                let calls = Arc::clone(&calls);
                                async move {
                                    calls.fetch_add(1, Ordering::SeqCst);
                                    futures_util::future::pending::<()>().await;
                                    Ok(value(0))
                                }
                            })
                            .await
                    })
                    .await
            })
        };
        wait_until(
            || cache.stats().misses >= 1,
            std::time::Duration::from_secs(1),
            "leader1 started",
        )
        .await;
        // viewer2 joins as follower and will become leader2 after viewer1's
        // disconnect; call 2 also blocks forever.
        let viewer2 = {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            let clock = clock.clone();
            let clock = Arc::clone(&clock);
            tokio::spawn(async move {
                scope_with(Some(leader2_deadline), QueryOrigin::HttpGet)
                    .enter(async move {
                        cache
                            .get_or_load(key(3), clock.as_ref(), || {
                                let calls = Arc::clone(&calls);
                                async move {
                                    calls.fetch_add(1, Ordering::SeqCst);
                                    futures_util::future::pending::<()>().await;
                                    Ok(value(0))
                                }
                            })
                            .await
                    })
                    .await
            })
        };
        wait_until(
            || cache.stats().coalesced >= 1,
            std::time::Duration::from_secs(1),
            "viewer2 joined leader1",
        )
        .await;
        // Disconnect leader1 -> viewer2 reloads as leader2 (call 2).
        viewer1.abort();
        let _ = viewer1.await;
        wait_until(
            || cache.stats().misses >= 2,
            std::time::Duration::from_secs(1),
            "leader2 started",
        )
        .await;
        // The surviving viewer joins leader2 before it is disconnected.
        let viewer3 = {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            let clock = clock.clone();
            let clock = Arc::clone(&clock);
            tokio::spawn(async move {
                scope_with(Some(survivor_deadline), QueryOrigin::HttpGet)
                    .enter(async move {
                        cache
                            .get_or_load(key(3), clock.as_ref(), || {
                                let calls = Arc::clone(&calls);
                                async move {
                                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                                    if n <= 2 {
                                        futures_util::future::pending::<()>().await;
                                    }
                                    Ok(value(13))
                                }
                            })
                            .await
                    })
                    .await
            })
        };
        wait_until(
            || cache.stats().coalesced >= 2,
            std::time::Duration::from_secs(1),
            "viewer3 joined leader2",
        )
        .await;
        // Disconnect leader2 -> viewer3 reloads as leader3 (call 3) and succeeds.
        viewer2.abort();
        let _ = viewer2.await;
        let got = viewer3
            .await
            .unwrap()
            .expect("surviving follower reloads past two leader disconnects");
        assert_eq!(min_peers(&got), 13);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn waiter_timeout_never_cancels_the_leader_or_another_waiter() {
        let cache = Arc::new(ReadCache::with_limits(2, 8, 1024 * 1024));
        let clock = Arc::new(TestClock::at(100));
        let calls = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Notify::new());
        let leader_deadline = std::time::Instant::now() + std::time::Duration::from_millis(2500);
        let leader = {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            let release = Arc::clone(&release);
            let clock = Arc::clone(&clock);
            tokio::spawn(async move {
                scope_with(Some(leader_deadline), QueryOrigin::HttpGet)
                    .enter(async move {
                        cache
                            .get_or_load(key(3), clock.as_ref(), || {
                                let calls = Arc::clone(&calls);
                                let release = Arc::clone(&release);
                                async move {
                                    calls.fetch_add(1, Ordering::SeqCst);
                                    release.notified().await;
                                    Ok(value(14))
                                }
                            })
                            .await
                    })
                    .await
            })
        };
        let short_follower = {
            let cache = Arc::clone(&cache);
            let clock = clock.clone();
            let clock = Arc::clone(&clock);
            tokio::spawn(async move {
                let d = std::time::Instant::now() + std::time::Duration::from_millis(400);
                scope_with(Some(d), QueryOrigin::HttpGet)
                    .enter(async move {
                        cache
                            .get_or_load(key(3), clock.as_ref(), || async { Ok(value(99)) })
                            .await
                    })
                    .await
            })
        };
        let long_follower = {
            let cache = Arc::clone(&cache);
            let clock = clock.clone();
            let clock = Arc::clone(&clock);
            tokio::spawn(async move {
                scope_with(Some(leader_deadline), QueryOrigin::HttpGet)
                    .enter(async move {
                        cache
                            .get_or_load(key(3), clock.as_ref(), || async { Ok(value(98)) })
                            .await
                    })
                    .await
            })
        };
        wait_until(
            || cache.stats().coalesced >= 2,
            std::time::Duration::from_secs(1),
            "both followers joined",
        )
        .await;
        let short = tokio::time::timeout(std::time::Duration::from_secs(1), short_follower)
            .await
            .unwrap()
            .unwrap();
        let short_err = match short {
            Err(e) => e,
            Ok(_) => panic!("short waiter returns its own Timeout"),
        };
        assert_eq!(short_err.kind(), StoreErrorKind::Timeout);
        assert!(cache.has_inflight(&key(3)), "leader still running");
        release.notify_one();
        let leader_got = leader.await.unwrap().expect("leader succeeds");
        assert_eq!(min_peers(&leader_got), 14);
        let long_got = long_follower.await.unwrap().expect("long waiter succeeds");
        assert_eq!(min_peers(&long_got), 14);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn eight_staggered_viewers_start_at_most_one_replacement_load() {
        let cache = Arc::new(ReadCache::with_limits(2, 8, 1024 * 1024));
        let clock = Arc::new(TestClock::at(100));
        let calls = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Notify::new());
        let release2 = Arc::clone(&release);
        let leader_deadline =
            std::time::Instant::now() + std::time::Duration::from_millis(1000);
        let follower_deadline =
            std::time::Instant::now() + std::time::Duration::from_millis(4000);
        // The first viewer is the leader with a shorter deadline; the seven
        // followers have longer own deadlines and reload after its disconnect.
        let leader = {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            let clock = clock.clone();
            let release = Arc::clone(&release);
            tokio::spawn(async move {
                scope_with(Some(leader_deadline), QueryOrigin::HttpGet)
                    .enter(async move {
                        cache
                            .get_or_load(key(3), clock.as_ref(), || {
                                let calls = Arc::clone(&calls);
                                let release = Arc::clone(&release);
                                async move {
                                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                                    if n == 1 {
                                        futures_util::future::pending::<()>().await;
                                    }
                                    release.notified().await;
                                    Ok(value(15))
                                }
                            })
                            .await
                    })
                    .await
            })
        };
        wait_until(
            || cache.stats().misses >= 1,
            std::time::Duration::from_secs(1),
            "leader started",
        )
        .await;
        let mut tasks = Vec::new();
        for _ in 0..7 {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            let clock = clock.clone();
            let release = Arc::clone(&release);
            let clock = Arc::clone(&clock);
            tasks.push(tokio::spawn(async move {
                scope_with(Some(follower_deadline), QueryOrigin::HttpGet)
                    .enter(async move {
                        cache
                            .get_or_load(key(3), clock.as_ref(), || {
                                let calls = Arc::clone(&calls);
                                let release = Arc::clone(&release);
                                async move {
                                    calls.fetch_add(1, Ordering::SeqCst);
                                    release.notified().await;
                                    Ok(value(15))
                                }
                            })
                            .await
                    })
                    .await
            }));
        }
        // Wait for leader + 7 followers, then disconnect the leader.
        wait_until(
            || cache.stats().coalesced >= 7,
            std::time::Duration::from_secs(1),
            "all seven followers joined",
        )
        .await;
        leader.abort();
        let _ = leader.await;
        // One follower starts the replacement; the rest join it.
        wait_until(
            || cache.stats().misses >= 2,
            std::time::Duration::from_secs(1),
            "replacement leader started",
        )
        .await;
        wait_until(
            || cache.stats().coalesced >= 8,
            std::time::Duration::from_secs(1),
            "other viewers joined the replacement",
        )
        .await;
        release2.notify_one();
        let mut got = 0;
        for task in tasks {
            let r = task.await.unwrap().expect("viewer succeeds");
            assert_eq!(min_peers(&r), 15);
            got += 1;
        }
        assert_eq!(got, 7);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "leader + one replacement load"
        );
    }
}
