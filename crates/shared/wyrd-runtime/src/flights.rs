//! Keyed single-flight loads for process-local metadata caches.
//!
//! A cache that misses a key runs one load for it, and every call that
//! misses the same key meanwhile waits on that load and shares its result.
//! A result is never kept here: the load's entry is removed once it ends, so
//! the owning cache decides what to fill and the next miss after a failure
//! loads again.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex, PoisonError};

/// One keyed in-flight load, whose result every participant shares.
type Load<T> = Arc<tokio::sync::OnceCell<T>>;

/// Keyed in-flight loads: concurrent misses of one key share one load and
/// its result.
///
/// An entry lives only while a call participates in it: it is removed once
/// its load ends, and when its last participant stops waiting first, as a
/// cancelled call does. A cancelled participant with live peers leaves the
/// entry, and the initialization of a cancelled initializer passes to a
/// remaining peer. A result, including a failure, is shared only with the
/// calls already waiting.
pub struct Flights<K, T> {
    /// The in-flight loads by key, held only to join or leave a load, never
    /// across one.
    loads: Mutex<HashMap<K, Load<T>>>,
}

impl<K, T> Default for Flights<K, T> {
    /// No load in flight.
    fn default() -> Self {
        Self {
            loads: Mutex::default(),
        }
    }
}

impl<K, T> std::fmt::Debug for Flights<K, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Flights").finish_non_exhaustive()
    }
}

impl<K: Eq + Hash + Clone, T: Clone> Flights<K, T> {
    /// Runs `load` as `key`'s one load unless one is already in flight, and
    /// returns that load's result.
    ///
    /// `load` runs only for the participant that initializes the key's load;
    /// a participant that joins a load in flight drops its own unpolled.
    /// Dropping the returned future leaves the load to its peers.
    pub async fn share(&self, key: K, load: impl Future<Output = T>) -> T {
        let participant = Participant::join(&self.loads, key);
        let loaded = participant.load().get_or_init(|| load).await.clone();
        participant.finish();
        loaded
    }
}

/// One call's participation in its key's in-flight load.
///
/// Every clone of a [`Load`] except the map's own belongs to a participant
/// and is taken or dropped only under the map's lock, so the participant
/// that drops the last of them sees it and removes the map entry; a
/// cancelled last caller therefore leaves no entry behind.
struct Participant<'a, K: Eq + Hash, T> {
    /// The in-flight loads by key.
    loads: &'a Mutex<HashMap<K, Load<T>>>,
    /// The key whose load this call shares.
    key: K,
    /// This call's share of the load, taken when the participant ends.
    load: Option<Load<T>>,
}

impl<'a, K: Eq + Hash + Clone, T> Participant<'a, K, T> {
    /// Joins `key`'s in-flight load in `loads`, starting a new one when
    /// none is in flight.
    fn join(loads: &'a Mutex<HashMap<K, Load<T>>>, key: K) -> Self {
        let mut map = loads.lock().unwrap_or_else(PoisonError::into_inner);
        let load = Arc::clone(map.entry(key.clone()).or_default());
        Self {
            loads,
            key,
            load: Some(load),
        }
    }

    /// The shared load.
    ///
    /// # Panics
    /// Panics if called after the participant ended, which its owner
    /// cannot do because ending consumes it.
    fn load(&self) -> &Load<T> {
        self.load
            .as_ref()
            .expect("a participant holds its load until it ends")
    }

    /// Ends a participant whose load completed, removing the load's entry
    /// even while peers still hold it, so a later miss starts afresh
    /// rather than sharing an ended result such as a failure.
    fn finish(mut self) {
        self.leave(true);
    }
}

impl<K: Eq + Hash, T> Participant<'_, K, T> {
    /// Releases this participant's share under the map's lock, removing
    /// the key's entry when it is still this load and either `ended` or
    /// no other participant holds it; a replacement load is never removed.
    fn leave(&mut self, ended: bool) {
        let Some(load) = self.load.take() else {
            return;
        };
        let mut map = self.loads.lock().unwrap_or_else(PoisonError::into_inner);
        if map.get(&self.key).is_some_and(|current| {
            Arc::ptr_eq(current, &load) && (ended || Arc::strong_count(&load) == 2)
        }) {
            map.remove(&self.key);
        }
        drop(load);
    }
}

impl<K: Eq + Hash, T> Drop for Participant<'_, K, T> {
    /// Leaves the load as a participant that stopped waiting before it
    /// ended, such as a cancelled call.
    fn drop(&mut self) {
        self.leave(false);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::sync::Notify;

    use super::Flights;

    type Shared = Arc<Flights<u8, Result<u32, &'static str>>>;

    /// How many calls hold `key`'s load in flight.
    fn participants(flights: &Shared, key: u8) -> usize {
        flights
            .loads
            .lock()
            .expect("loads")
            .get(&key)
            .map_or(0, |load| Arc::strong_count(load) - 1)
    }

    /// Spawns a call sharing `key` whose load, if it runs, counts itself and
    /// waits for `release` before returning `result`.
    fn call(
        flights: &Shared,
        loads: &Arc<AtomicUsize>,
        release: &Arc<Notify>,
        result: Result<u32, &'static str>,
    ) -> tokio::task::JoinHandle<Result<u32, &'static str>> {
        let (flights, loads, release) =
            (Arc::clone(flights), Arc::clone(loads), Arc::clone(release));
        tokio::spawn(async move {
            flights
                .share(1, async {
                    loads.fetch_add(1, Ordering::SeqCst);
                    release.notified().await;
                    result
                })
                .await
        })
    }

    /// Waits until `count` calls participate in key 1.
    async fn joined(flights: &Shared, count: usize) {
        while participants(flights, 1) != count {
            tokio::task::yield_now().await;
        }
    }

    /// Concurrent calls of one key run one load and share its result, and
    /// the next call after it ended loads again.
    #[tokio::test]
    async fn concurrent_misses_share_one_load() {
        let (flights, loads, release) =
            (Shared::default(), Arc::default(), Arc::new(Notify::new()));
        let calls: Vec<_> = (0..4)
            .map(|_| call(&flights, &loads, &release, Ok(7)))
            .collect();
        joined(&flights, 4).await;
        release.notify_one();
        for call in calls {
            assert_eq!(call.await.expect("joined"), Ok(7));
        }
        assert_eq!(loads.load(Ordering::SeqCst), 1, "one load for four calls");
        assert_eq!(participants(&flights, 1), 0, "the ended load is removed");
    }

    /// A failure reaches every waiting call and is not kept: the next call
    /// loads again and can succeed.
    #[tokio::test]
    async fn failures_are_shared_then_retried() {
        let (flights, loads, release) =
            (Shared::default(), Arc::default(), Arc::new(Notify::new()));
        let calls: Vec<_> = (0..2)
            .map(|_| call(&flights, &loads, &release, Err("down")))
            .collect();
        joined(&flights, 2).await;
        release.notify_one();
        for call in calls {
            assert_eq!(call.await.expect("joined"), Err("down"));
        }
        let recovered = call(&flights, &loads, &release, Ok(9));
        joined(&flights, 1).await;
        release.notify_one();
        assert_eq!(recovered.await.expect("joined"), Ok(9));
        assert_eq!(loads.load(Ordering::SeqCst), 2, "the failure was not kept");
    }

    /// A cancelled initializer passes the load to a live peer, and the last
    /// cancelled participant leaves no entry behind.
    #[tokio::test]
    async fn cancellation_passes_the_load_or_retires_it() {
        let (flights, loads, release) =
            (Shared::default(), Arc::default(), Arc::new(Notify::new()));
        let leader = call(&flights, &loads, &release, Ok(1));
        joined(&flights, 1).await;
        let peer = call(&flights, &loads, &release, Ok(2));
        joined(&flights, 2).await;
        leader.abort();
        assert!(leader.await.is_err_and(|error| error.is_cancelled()));
        joined(&flights, 1).await;
        while loads.load(Ordering::SeqCst) != 2 {
            tokio::task::yield_now().await;
        }
        release.notify_one();
        assert_eq!(
            peer.await.expect("joined"),
            Ok(2),
            "the peer initialized afresh"
        );

        let alone = call(&flights, &loads, &release, Ok(3));
        joined(&flights, 1).await;
        alone.abort();
        assert!(alone.await.is_err_and(|error| error.is_cancelled()));
        assert!(
            flights.loads.lock().expect("loads").is_empty(),
            "no abandoned entry"
        );
    }
}
