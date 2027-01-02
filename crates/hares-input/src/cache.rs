//! Single-flight caches shared by the weather, forcing, and parsed-input
//! layers.
//!
//! The cache keeps one in-flight build per key and runs the build outside the
//! cache lock. A bounded mode retains at most a configured number (and
//! optionally a configured byte size) of published values strongly while
//! leaving weak entries for values callers still hold; a strong mode retains
//! every published value until it is evicted. A failed or panicking build
//! caches nothing and wakes every waiter so a retry can proceed.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};

/// One cache's bounded retention policy.
#[derive(Debug, Clone, Copy)]
pub struct CacheConfig {
    /// Maximum strongly retained entries.
    pub max_entries: usize,
    /// Optional maximum total strongly retained bytes.
    pub max_bytes: Option<usize>,
    /// How many publications are served between sweeps of dead weak entries.
    pub prune_interval: usize,
}

/// Which published values a cache retains strongly.
enum Retention {
    /// Retain every published value until `evict_ready` drops it.
    Strong,
    /// Retain a bounded least-recently-used window strongly and leave weak
    /// entries for values callers still hold.
    Bounded(CacheConfig),
}

/// A published value or the in-flight build that will publish it.
enum Slot<V> {
    InFlight(Arc<InFlight>),
    ReadyStrong(Arc<V>),
    ReadyWeak(Weak<V>),
}

struct CacheState<K, V> {
    entries: HashMap<K, Slot<V>>,
    recent: VecDeque<(K, Arc<V>, usize)>,
    recent_bytes: usize,
    inserts_since_prune: usize,
    next_generation: u64,
    strong_publications: Vec<(u64, Arc<V>)>,
}

impl<K, V> Default for CacheState<K, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            recent: VecDeque::new(),
            recent_bytes: 0,
            inserts_since_prune: 0,
            next_generation: 0,
            strong_publications: Vec::new(),
        }
    }
}

struct InFlight {
    done: Mutex<bool>,
    ready: Condvar,
}

impl InFlight {
    fn new() -> Self {
        Self {
            done: Mutex::new(false),
            ready: Condvar::new(),
        }
    }

    fn wait(&self) {
        let mut done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        while !*done {
            done = self
                .ready
                .wait(done)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn finish(&self) {
        let mut done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        *done = true;
        self.ready.notify_all();
    }
}

impl<K, V> std::fmt::Debug for SingleFlightCache<K, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SingleFlightCache").finish_non_exhaustive()
    }
}

/// A single-flight cache: one build per key at a time. Concurrent callers of
/// the same key wait for the in-flight build and share its value; distinct
/// keys build concurrently because the build runs outside the cache lock.
///
/// Construct with [`Self::new`] for bounded weak/LRU retention; the
/// crate-internal strong-retention mode is used by the parsed-input caches.
/// A build that fails or panics caches nothing and wakes waiters to retry.
pub struct SingleFlightCache<K, V> {
    state: Mutex<CacheState<K, V>>,
    retention: Retention,
    weight: fn(&V) -> usize,
}

/// A bounded single-flight cache: one build per key at a time, with at most
/// `max_entries` and `max_bytes` of published values retained strongly. A
/// build that fails or panics caches nothing and wakes waiters to retry.
pub type BoundedSingleFlightCache<K, V> = SingleFlightCache<K, V>;

impl<K, V> SingleFlightCache<K, V> {
    /// Create a cache with the given bounded retention policy and byte-weight
    /// function.
    pub fn new(config: CacheConfig, weight: fn(&V) -> usize) -> Self {
        Self {
            state: Mutex::new(CacheState::default()),
            retention: Retention::Bounded(config),
            weight,
        }
    }

    /// Create an unbounded cache that retains every published value strongly
    /// until [`Self::evict_ready`] drops it.
    pub(crate) fn strong() -> Self {
        Self {
            state: Mutex::new(CacheState::default()),
            retention: Retention::Strong,
            weight: |_| 0,
        }
    }
}

impl<K, V> SingleFlightCache<K, V>
where
    K: Eq + Hash + Clone,
{
    /// Returns the value for `key`, running `build` once while concurrent
    /// callers of the same key wait. A failed or panicking build removes the
    /// slot and wakes the waiters; it retains nothing.
    pub fn get_or_build<E>(
        &self,
        key: &K,
        build: impl FnOnce() -> Result<V, E>,
    ) -> Result<Arc<V>, E> {
        loop {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            match state.entries.get(key) {
                Some(Slot::ReadyStrong(value)) => return Ok(Arc::clone(value)),
                Some(Slot::ReadyWeak(weak)) => match weak.upgrade() {
                    Some(value) => {
                        if let Retention::Bounded(config) = &self.retention {
                            let weight = (self.weight)(&value);
                            Self::promote(&mut state, config, key.clone(), &value, weight);
                        }
                        return Ok(value);
                    }
                    None => {
                        state.entries.remove(key);
                    }
                },
                Some(Slot::InFlight(in_flight)) => {
                    let in_flight = Arc::clone(in_flight);
                    drop(state);
                    in_flight.wait();
                    continue;
                }
                None => {}
            }
            let in_flight = Arc::new(InFlight::new());
            state
                .entries
                .insert(key.clone(), Slot::InFlight(Arc::clone(&in_flight)));
            drop(state);
            return self.lead(key, in_flight, build);
        }
    }

    fn container_bytes(state: &CacheState<K, V>) -> usize {
        let entry_slot = std::mem::size_of::<K>()
            .saturating_add(std::mem::size_of::<Slot<V>>())
            .saturating_add(std::mem::size_of::<usize>());
        let recent_slot = std::mem::size_of::<K>()
            .saturating_add(std::mem::size_of::<Arc<V>>())
            .saturating_add(std::mem::size_of::<usize>());
        let publication_slot = std::mem::size_of::<(u64, Arc<V>)>();
        state
            .entries
            .capacity()
            .saturating_mul(entry_slot)
            .saturating_add(state.recent.capacity().saturating_mul(recent_slot))
            .saturating_add(
                state
                    .strong_publications
                    .capacity()
                    .saturating_mul(publication_slot),
            )
    }

    /// A conservative estimate of the bytes this cache retains: the
    /// strongly-retained values measured by `estimate`, plus the map and
    /// recency-queue allocations. The cache's own retention weight remains
    /// independent, so reporting does not change admission or eviction.
    /// Arithmetic saturates at `usize::MAX`.
    #[must_use]
    pub(crate) fn retained_bytes(&self, estimate: impl Fn(&V) -> usize) -> usize {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let values = match &self.retention {
            Retention::Strong => state
                .entries
                .values()
                .fold(0_usize, |bytes, slot| match slot {
                    Slot::ReadyStrong(value) => bytes.saturating_add(estimate(value)),
                    Slot::InFlight(_) | Slot::ReadyWeak(_) => bytes,
                }),
            Retention::Bounded(_) => state.recent.iter().fold(0_usize, |bytes, (_, value, _)| {
                bytes.saturating_add(estimate(value))
            }),
        };
        values.saturating_add(Self::container_bytes(&state))
    }

    /// The values published since the last call, in publication order, plus
    /// the generation cursor advanced past them. Strong caches retain every
    /// publication until eviction, so a cursor visits each retained handle
    /// once in time proportional to the delta.
    pub(crate) fn retained_values_since(&self, cursor: &mut u64) -> Vec<Arc<V>> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let values = match &self.retention {
            Retention::Strong => {
                let start = state
                    .strong_publications
                    .partition_point(|(generation, _)| *generation < *cursor);
                state.strong_publications[start..]
                    .iter()
                    .map(|(_, value)| Arc::clone(value))
                    .collect()
            }
            Retention::Bounded(_) => state
                .recent
                .iter()
                .map(|(_, value, _)| Arc::clone(value))
                .collect(),
        };
        *cursor = state.next_generation;
        values
    }

    /// The map and recency-queue allocations without the retained values.
    pub(crate) fn retained_container_bytes(&self) -> usize {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        Self::container_bytes(&state)
    }

    /// The strongly retained values, cloned so callers can account for or
    /// inspect them after releasing the cache lock.
    pub(crate) fn retained_values(&self) -> Vec<Arc<V>> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match &self.retention {
            Retention::Strong => state
                .entries
                .values()
                .filter_map(|slot| match slot {
                    Slot::ReadyStrong(value) => Some(Arc::clone(value)),
                    Slot::InFlight(_) | Slot::ReadyWeak(_) => None,
                })
                .collect(),
            Retention::Bounded(_) => state
                .recent
                .iter()
                .map(|(_, value, _)| Arc::clone(value))
                .collect(),
        }
    }

    /// Drops every ready value while keeping in-flight slots intact so
    /// concurrent callers arriving before publication still join the
    /// in-flight build.
    pub(crate) fn evict_ready(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .entries
            .retain(|_, slot| matches!(slot, Slot::InFlight(_)));
        state.recent.clear();
        state.recent_bytes = 0;
        state.inserts_since_prune = 0;
        state.strong_publications.clear();
    }

    fn lead<E>(
        &self,
        key: &K,
        in_flight: Arc<InFlight>,
        build: impl FnOnce() -> Result<V, E>,
    ) -> Result<Arc<V>, E> {
        let outcome = panic::catch_unwind(AssertUnwindSafe(build));
        match outcome {
            Ok(Ok(value)) => {
                let value = Arc::new(value);
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                match &self.retention {
                    Retention::Strong => {
                        let generation = state.next_generation;
                        state.next_generation = generation.wrapping_add(1);
                        state
                            .entries
                            .insert(key.clone(), Slot::ReadyStrong(Arc::clone(&value)));
                        state
                            .strong_publications
                            .push((generation, Arc::clone(&value)));
                    }
                    Retention::Bounded(config) => {
                        let weight = (self.weight)(&value);
                        state
                            .entries
                            .insert(key.clone(), Slot::ReadyWeak(Arc::downgrade(&value)));
                        Self::promote(&mut state, config, key.clone(), &value, weight);
                        state.inserts_since_prune += 1;
                        if state.inserts_since_prune >= config.prune_interval {
                            state.inserts_since_prune = 0;
                            state.entries.retain(|_, slot| match slot {
                                Slot::InFlight(_) => true,
                                Slot::ReadyStrong(_) => true,
                                Slot::ReadyWeak(weak) => weak.strong_count() > 0,
                            });
                        }
                    }
                }
                drop(state);
                in_flight.finish();
                Ok(value)
            }
            Ok(Err(err)) => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                state.entries.remove(key);
                drop(state);
                in_flight.finish();
                Err(err)
            }
            Err(payload) => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                state.entries.remove(key);
                drop(state);
                in_flight.finish();
                panic::resume_unwind(payload);
            }
        }
    }

    fn promote(
        state: &mut CacheState<K, V>,
        config: &CacheConfig,
        key: K,
        value: &Arc<V>,
        weight: usize,
    ) {
        if let Some(pos) = state
            .recent
            .iter()
            .position(|(existing, _, _)| existing == &key)
            && let Some((_, _, removed)) = state.recent.remove(pos)
        {
            state.recent_bytes = state.recent_bytes.saturating_sub(removed);
        }
        let over_budget = config.max_bytes.is_some_and(|max| weight > max);
        if !over_budget {
            state.recent_bytes = state.recent_bytes.saturating_add(weight);
            state.recent.push_back((key, Arc::clone(value), weight));
        }
        while state.recent.len() > config.max_entries {
            if let Some((_, _, removed)) = state.recent.pop_front() {
                state.recent_bytes = state.recent_bytes.saturating_sub(removed);
            }
        }
        if let Some(max_bytes) = config.max_bytes {
            while state.recent_bytes > max_bytes {
                if let Some((_, _, removed)) = state.recent.pop_front() {
                    state.recent_bytes = state.recent_bytes.saturating_sub(removed);
                } else {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    fn cache(
        max_entries: usize,
        max_bytes: Option<usize>,
        weight: fn(&u64) -> usize,
    ) -> Arc<BoundedSingleFlightCache<u32, u64>> {
        Arc::new(BoundedSingleFlightCache::new(
            CacheConfig {
                max_entries,
                max_bytes,
                prune_interval: 64,
            },
            weight,
        ))
    }

    #[test]
    fn concurrent_same_key_builds_once_and_shares_the_value() {
        let cache = cache(4, None, |_| 0);
        let builds = AtomicUsize::new(0);
        let barrier = Barrier::new(8);
        let values: Vec<Arc<u64>> = thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        cache
                            .get_or_build(&7, || {
                                builds.fetch_add(1, Ordering::SeqCst);
                                Ok::<u64, ()>(99)
                            })
                            .expect("the value builds")
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("join"))
                .collect()
        });
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        for value in &values[1..] {
            assert!(Arc::ptr_eq(&values[0], value));
        }
    }

    #[test]
    fn failed_build_wakes_waiters_and_caches_nothing() {
        let cache = cache(4, None, |_| 0);
        let attempts = Arc::new(AtomicUsize::new(0));
        let (in_build_tx, in_build_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (follower_tx, follower_rx) = mpsc::channel();

        let leader_cache = Arc::clone(&cache);
        let leader_attempts = Arc::clone(&attempts);
        let leader = thread::spawn(move || {
            leader_cache.get_or_build(&1, || {
                leader_attempts.fetch_add(1, Ordering::SeqCst);
                in_build_tx.send(()).expect("announce");
                release_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("release");
                Err::<u64, &'static str>("injected failure")
            })
        });
        in_build_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("leader in build");
        let in_flight = {
            let state = cache.state.lock().unwrap_or_else(PoisonError::into_inner);
            match state.entries.get(&1) {
                Some(Slot::InFlight(in_flight)) => Arc::clone(in_flight),
                _ => panic!("the leader's build is in flight"),
            }
        };
        let owners_before = Arc::strong_count(&in_flight);

        let follower_cache = Arc::clone(&cache);
        let follower_attempts = Arc::clone(&attempts);
        let follower = thread::spawn(move || {
            let result = follower_cache.get_or_build(&1, || {
                follower_attempts.fetch_add(1, Ordering::SeqCst);
                Ok::<u64, &'static str>(7)
            });
            follower_tx.send(result).expect("report");
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let follower_joined = loop {
            if Arc::strong_count(&in_flight) > owners_before {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            thread::yield_now();
        };
        release_tx.send(()).expect("release leader");
        assert!(follower_joined, "the follower joins the in-flight slot");
        assert!(leader.join().expect("leader joins").is_err());
        let value = follower_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("follower wakes")
            .expect("the retry succeeds");
        follower.join().expect("follower joins");
        assert_eq!(*value, 7);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn panicking_build_wakes_waiters_and_caches_nothing() {
        let cache = cache(4, None, |_| 0);
        let attempts = Arc::new(AtomicUsize::new(0));
        let (in_build_tx, in_build_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (follower_tx, follower_rx) = mpsc::channel();

        let leader_cache = Arc::clone(&cache);
        let leader_attempts = Arc::clone(&attempts);
        let leader = thread::spawn(move || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = leader_cache.get_or_build(&1, || {
                    leader_attempts.fetch_add(1, Ordering::SeqCst);
                    in_build_tx.send(()).expect("announce");
                    release_rx
                        .recv_timeout(Duration::from_secs(5))
                        .expect("release");
                    panic!("injected build panic");
                    #[allow(unreachable_code)]
                    Ok::<u64, ()>(0)
                });
            }))
        });
        in_build_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("leader in build");
        let in_flight = {
            let state = cache.state.lock().unwrap_or_else(PoisonError::into_inner);
            match state.entries.get(&1) {
                Some(Slot::InFlight(in_flight)) => Arc::clone(in_flight),
                _ => panic!("the leader's build is in flight"),
            }
        };
        let owners_before = Arc::strong_count(&in_flight);

        let follower_cache = Arc::clone(&cache);
        let follower_attempts = Arc::clone(&attempts);
        let follower = thread::spawn(move || {
            let result = follower_cache.get_or_build(&1, || {
                follower_attempts.fetch_add(1, Ordering::SeqCst);
                Ok::<u64, ()>(11)
            });
            follower_tx.send(result).expect("report");
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let follower_joined = loop {
            if Arc::strong_count(&in_flight) > owners_before {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            thread::yield_now();
        };
        release_tx.send(()).expect("release leader");
        assert!(follower_joined, "the follower joins the in-flight slot");
        assert!(leader.join().expect("leader joins").is_err());
        let value = follower_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("follower wakes")
            .expect("the retry succeeds");
        follower.join().expect("follower joins");
        assert_eq!(*value, 11);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn capacity_evicts_the_least_recently_used_entry() {
        let cache = cache(2, None, |_| 0);
        let builds = AtomicUsize::new(0);
        let build = |key: u32| {
            cache.get_or_build(&key, || {
                builds.fetch_add(1, Ordering::SeqCst);
                Ok::<u64, ()>(u64::from(key))
            })
        };
        let one = build(1).expect("one");
        drop(build(2).expect("two"));
        drop(build(1).expect("one promoted"));
        drop(one);
        drop(build(3).expect("three evicts two"));
        assert_eq!(builds.load(Ordering::SeqCst), 3);
        drop(build(1).expect("one retained"));
        assert_eq!(builds.load(Ordering::SeqCst), 3);
        drop(build(2).expect("two rebuilt"));
        assert_eq!(builds.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn byte_budget_bounds_strong_retention() {
        let cache = cache(4, Some(100), |value| *value as usize);
        let builds = AtomicUsize::new(0);
        let build = |key: u32, weight: u64| {
            cache.get_or_build(&key, || {
                builds.fetch_add(1, Ordering::SeqCst);
                Ok::<u64, ()>(weight)
            })
        };
        drop(build(1, 60).expect("fits"));
        drop(build(2, 60).expect("combined exceeds budget"));
        drop(build(1, 60).expect("older evicted by budget"));
        assert_eq!(builds.load(Ordering::SeqCst), 3);
        drop(build(3, 150).expect("single over budget"));
        drop(build(3, 150).expect("over-budget value not retained"));
        assert_eq!(builds.load(Ordering::SeqCst), 5);
    }
    #[test]
    fn prune_reclaims_dead_entries_and_keeps_live_and_in_flight() {
        let cache = Arc::new(BoundedSingleFlightCache::new(
            CacheConfig {
                max_entries: 2,
                max_bytes: None,
                prune_interval: 4,
            },
            |_| 0,
        ));
        let held = cache
            .get_or_build(&0, || Ok::<u64, ()>(1))
            .expect("the held value");

        let (in_build_tx, in_build_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let in_flight_cache = Arc::clone(&cache);
        let in_flight_thread = thread::spawn(move || {
            in_flight_cache.get_or_build(&1, || {
                in_build_tx.send(()).expect("announce the in-flight build");
                release_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("release the in-flight build");
                Ok::<u64, ()>(2)
            })
        });
        in_build_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the in-flight entry is installed");

        // Two transient publications bring the publication count to 3; the
        // fourth triggers the prune sweep.
        for key in [2u64, 3] {
            drop(
                cache
                    .get_or_build(&key, || Ok::<u64, ()>(key))
                    .expect("a transient value"),
            );
        }
        drop(
            cache
                .get_or_build(&4, || Ok::<u64, ()>(4))
                .expect("the prune-triggering value"),
        );

        {
            let state = cache.state.lock().unwrap_or_else(PoisonError::into_inner);
            assert_eq!(
                state.entries.len(),
                4,
                "prune reclaims dead weak entries and retains recent + held + in-flight"
            );
            assert!(
                matches!(state.entries.get(&1), Some(Slot::InFlight(_))),
                "prune must never remove an in-flight slot"
            );
            assert!(
                state.entries.contains_key(&0),
                "the externally held value remains live after prune"
            );
            assert!(
                !state.entries.contains_key(&2),
                "the dead transient entry is reclaimed"
            );
        }

        let again = cache
            .get_or_build(&0, || Ok::<u64, ()>(9))
            .expect("the held value survives the prune");
        assert!(Arc::ptr_eq(&held, &again));

        release_tx.send(()).expect("release the in-flight build");
        assert!(
            in_flight_thread
                .join()
                .expect("the in-flight thread joins")
                .is_ok(),
            "the in-flight build finishes cleanly"
        );
    }

    #[test]
    fn distinct_keys_build_concurrently() {
        let cache: Arc<SingleFlightCache<u32, u32>> = Arc::new(SingleFlightCache::strong());
        let (started_tx, started_rx) = mpsc::channel::<u32>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));

        let handles: Vec<_> = [1u32, 2]
            .into_iter()
            .map(|key| {
                let cache = Arc::clone(&cache);
                let started_tx = started_tx.clone();
                let release_rx = Arc::clone(&release_rx);
                thread::spawn(move || {
                    cache
                        .get_or_build(&key, || {
                            started_tx.send(key).expect("announce the build");
                            let release = release_rx.lock().expect("release lock");
                            release
                                .recv_timeout(Duration::from_secs(5))
                                .expect("both distinct keys build at once");
                            Ok::<u32, ()>(key)
                        })
                        .expect("the build succeeds")
                })
            })
            .collect();

        let first = started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the first build starts");
        let second = started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the second build starts while the first is in flight");
        assert_ne!(first, second, "two distinct keys build");
        release_tx.send(()).expect("release");
        release_tx.send(()).expect("release");
        for handle in handles {
            handle.join().expect("join");
        }
    }

    #[test]
    fn strong_cache_shares_values_until_evict_ready() {
        let cache: SingleFlightCache<u32, u32> = SingleFlightCache::strong();
        let builds = AtomicUsize::new(0);
        let first = cache
            .get_or_build(&1, || {
                builds.fetch_add(1, Ordering::SeqCst);
                Ok::<u32, ()>(1)
            })
            .expect("the first build");
        let second = cache
            .get_or_build(&1, || {
                builds.fetch_add(1, Ordering::SeqCst);
                Ok::<u32, ()>(2)
            })
            .expect("the cached value");
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(builds.load(Ordering::SeqCst), 1);

        cache.evict_ready();
        let rebuilt = cache
            .get_or_build(&1, || {
                builds.fetch_add(1, Ordering::SeqCst);
                Ok::<u32, ()>(3)
            })
            .expect("the rebuilt value");
        assert_eq!(*rebuilt, 3);
        assert_eq!(builds.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn evict_ready_keeps_an_in_flight_build() {
        let cache: Arc<SingleFlightCache<u32, u32>> = Arc::new(SingleFlightCache::strong());
        let reads = Arc::new(AtomicUsize::new(0));
        let (in_build_tx, in_build_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (duplicate_tx, duplicate_rx) = mpsc::channel::<()>();
        let leader_cache = Arc::clone(&cache);
        let leader_reads = Arc::clone(&reads);
        let leader = thread::spawn(move || {
            leader_cache
                .get_or_build(&1, || {
                    leader_reads.fetch_add(1, Ordering::SeqCst);
                    in_build_tx.send(()).expect("announce the build");
                    release_rx
                        .recv_timeout(Duration::from_secs(5))
                        .expect("the follower joins the in-flight build");
                    Ok::<u32, ()>(7)
                })
                .expect("the leader's build")
        });

        in_build_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the leader is in its build");
        let in_flight = {
            let state = cache.state.lock().unwrap_or_else(PoisonError::into_inner);
            match state.entries.get(&1) {
                Some(Slot::InFlight(in_flight)) => Arc::clone(in_flight),
                _ => panic!("the leader's build is in flight"),
            }
        };
        cache.evict_ready();
        let owners_before_follower = Arc::strong_count(&in_flight);

        let follower_cache = Arc::clone(&cache);
        let follower_reads = Arc::clone(&reads);
        let follower = thread::spawn(move || {
            follower_cache
                .get_or_build(&1, || {
                    follower_reads.fetch_add(1, Ordering::SeqCst);
                    duplicate_tx.send(()).expect("announce a duplicate build");
                    Ok::<u32, ()>(8)
                })
                .expect("the follower's build")
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let follower_joined = loop {
            if Arc::strong_count(&in_flight) > owners_before_follower {
                break true;
            }
            if duplicate_rx.try_recv().is_ok() || Instant::now() >= deadline {
                break false;
            }
            thread::yield_now();
        };
        release_tx.send(()).expect("release the leader");
        let leader_value = leader.join().expect("the leader joins");
        let follower_value = follower.join().expect("the follower joins");

        assert!(
            follower_joined,
            "the follower joins the build retained across eviction"
        );
        assert!(Arc::ptr_eq(&leader_value, &follower_value));
        assert_eq!(*leader_value, 7);
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn retained_bytes_counts_strong_entries_and_bounded_recent_entries() {
        let strong: SingleFlightCache<u32, u64> = SingleFlightCache::strong();
        let first = strong
            .get_or_build(&1, || Ok::<u64, ()>(10))
            .expect("first");
        let second = strong
            .get_or_build(&2, || Ok::<u64, ()>(20))
            .expect("second");
        let estimate = |value: &u64| *value as usize;
        let outstanding = estimate(&first) + estimate(&second);
        let bytes = strong.retained_bytes(estimate);
        assert!(
            bytes >= outstanding,
            "strong entries must be included: bytes={bytes}, outstanding={outstanding}"
        );
        drop(first);
        drop(second);
        let bounded = cache(2, None, |value| *value as usize);
        let value = bounded
            .get_or_build(&3, || Ok::<u64, ()>(30))
            .expect("bounded value");
        let bytes = bounded.retained_bytes(|value| *value as usize);
        assert!(
            bytes >= estimate(&value),
            "bounded recent entries remain included: bytes={bytes}"
        );
    }

    #[test]
    fn retained_values_since_visits_each_publication_once() {
        let cache: SingleFlightCache<u32, u32> = SingleFlightCache::strong();
        let mut cursor = 0;
        assert!(cache.retained_values_since(&mut cursor).is_empty());
        let first = cache.get_or_build(&1, || Ok::<u32, ()>(11)).expect("first");
        let second = cache
            .get_or_build(&2, || Ok::<u32, ()>(22))
            .expect("second");
        let delta = cache.retained_values_since(&mut cursor);
        assert_eq!(delta.len(), 2);
        assert!(delta.iter().any(|value| Arc::ptr_eq(value, &first)));
        assert!(delta.iter().any(|value| Arc::ptr_eq(value, &second)));
        assert!(cache.retained_values_since(&mut cursor).is_empty());
        let third = cache.get_or_build(&3, || Ok::<u32, ()>(33)).expect("third");
        let delta = cache.retained_values_since(&mut cursor);
        assert_eq!(delta.len(), 1);
        assert!(Arc::ptr_eq(&delta[0], &third));
        drop((first, second, third));
        cache.evict_ready();
        let rebuilt = cache
            .get_or_build(&1, || Ok::<u32, ()>(44))
            .expect("rebuilt");
        let delta = cache.retained_values_since(&mut cursor);
        assert_eq!(delta.len(), 1);
        assert!(Arc::ptr_eq(&delta[0], &rebuilt));
        assert!(cache.retained_values_since(&mut cursor).is_empty());
    }
}
