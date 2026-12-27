//! Bounded single-flight caches shared by the weather and forcing layers.
//!
//! The cache keeps one in-flight build per key, runs the build outside the
//! cache lock, and retains at most a bounded number (and optionally a bounded
//! byte size) of published values strongly. A failed or panicking build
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

/// A published value or the in-flight build that will publish it.
enum CacheEntry<V> {
    InFlight(Arc<InFlight>),
    Ready(Weak<V>),
}

struct CacheState<K, V> {
    entries: HashMap<K, CacheEntry<V>>,
    recent: VecDeque<(K, Arc<V>, usize)>,
    recent_bytes: usize,
    inserts_since_prune: usize,
}

impl<K, V> Default for CacheState<K, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            recent: VecDeque::new(),
            recent_bytes: 0,
            inserts_since_prune: 0,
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

impl<K, V> std::fmt::Debug for BoundedSingleFlightCache<K, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoundedSingleFlightCache")
            .finish_non_exhaustive()
    }
}

/// A bounded single-flight cache: one build per key at a time, with at most
/// `max_entries` and `max_bytes` of published values retained strongly. A
/// build that fails or panics caches nothing and wakes waiters to retry.
pub struct BoundedSingleFlightCache<K, V> {
    state: Mutex<CacheState<K, V>>,
    config: CacheConfig,
    weight: fn(&V) -> usize,
}

impl<K, V> BoundedSingleFlightCache<K, V> {
    /// Create a cache with the given retention policy and byte-weight
    /// function.
    pub fn new(config: CacheConfig, weight: fn(&V) -> usize) -> Self {
        Self {
            state: Mutex::new(CacheState::default()),
            config,
            weight,
        }
    }
}

impl<K, V> BoundedSingleFlightCache<K, V>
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
                Some(CacheEntry::Ready(weak)) => match weak.upgrade() {
                    Some(value) => {
                        let weight = (self.weight)(&value);
                        Self::promote(&mut state, &self.config, key.clone(), &value, weight);
                        return Ok(value);
                    }
                    None => {
                        state.entries.remove(key);
                    }
                },
                Some(CacheEntry::InFlight(in_flight)) => {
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
                .insert(key.clone(), CacheEntry::InFlight(Arc::clone(&in_flight)));
            drop(state);
            return self.lead(key, in_flight, build);
        }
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
                let weight = (self.weight)(&value);
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                state
                    .entries
                    .insert(key.clone(), CacheEntry::Ready(Arc::downgrade(&value)));
                Self::promote(&mut state, &self.config, key.clone(), &value, weight);
                state.inserts_since_prune += 1;
                if state.inserts_since_prune >= self.config.prune_interval {
                    state.inserts_since_prune = 0;
                    state.entries.retain(|_, entry| match entry {
                        CacheEntry::InFlight(_) => true,
                        CacheEntry::Ready(weak) => weak.strong_count() > 0,
                    });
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
                Some(CacheEntry::InFlight(in_flight)) => Arc::clone(in_flight),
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
                Some(CacheEntry::InFlight(in_flight)) => Arc::clone(in_flight),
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
                    .get_or_build(&key, || Ok::<u64, ()>(u64::from(key)))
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
                matches!(state.entries.get(&1), Some(CacheEntry::InFlight(_))),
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
}
