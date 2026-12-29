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
use std::time::Instant;

/// One keyed in-flight load, whose result every participant shares.
type Load<T> = Arc<InFlight<T>>;

/// What the participants of one load share.
struct InFlight<T> {
    /// When the load's first participant opened it, before any participant
    /// ran it, so its result is never older than this.
    started: Instant,
    /// The load's result, once a participant finished it.
    result: tokio::sync::OnceCell<T>,
}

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
        self.share_since(key, None, load).await
    }

    /// Like [`Self::share`], but never joins a load that began before
    /// `not_before`.
    ///
    /// When the load in flight is older than that, this call opens a new one
    /// without waiting for it. Later callers join the new load, and the older
    /// one still answers the callers already waiting on it.
    pub async fn share_since(
        &self,
        key: K,
        not_before: Option<Instant>,
        load: impl Future<Output = T>,
    ) -> T {
        let participant = Participant::join(&self.loads, key, not_before);
        let loaded = participant.load().result.get_or_init(|| load).await.clone();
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
    /// Joins `key`'s in-flight load in `loads`, replacing it with a new one
    /// when none is in flight or it began before `not_before`.
    fn join(loads: &'a Mutex<HashMap<K, Load<T>>>, key: K, not_before: Option<Instant>) -> Self {
        let mut map = loads.lock().unwrap_or_else(PoisonError::into_inner);
        let joinable = map
            .get(&key)
            .filter(|load| not_before.is_none_or(|bound| load.started >= bound))
            .map(Arc::clone);
        let load = joinable.unwrap_or_else(|| {
            let opened = Arc::new(InFlight {
                started: Instant::now(),
                result: tokio::sync::OnceCell::new(),
            });
            map.insert(key.clone(), Arc::clone(&opened));
            opened
        });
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
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Poll;

    use tokio::sync::Notify;

    use super::Flights;

    type Shared = Arc<Flights<u8, Result<u32, &'static str>>>;

    /// Polls `call` once and reports whether it is still waiting.
    async fn waits(call: &mut (impl Future + Unpin)) -> bool {
        std::future::poll_fn(|cx| Poll::Ready(Pin::new(&mut *call).poll(cx).is_pending())).await
    }

    /// How many calls hold `key`'s load in flight.
    ///
    /// # Panics
    /// Panics only if a thread panicked while holding the loads lock.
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
    ///
    /// # Panics
    /// Panics only if a thread panicked while holding the loads lock.
    async fn joined(flights: &Shared, count: usize) {
        while participants(flights, 1) != count {
            tokio::task::yield_now().await;
        }
    }

    /// Concurrent calls of one key run one load and share its result, and
    /// the next call after it ended loads again.
    ///
    /// # Panics
    /// Panics when the calls run more than one load, get another result, or
    /// leave the ended load behind.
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

    /// A call bounded after the load in flight began opens its own at once,
    /// later calls join that one, and the older load ending neither disturbs
    /// it nor leaves an entry behind.
    ///
    /// # Panics
    /// Panics when a call shares a load older than its bound, misses the
    /// replacement, or leaves an entry behind.
    #[tokio::test]
    async fn a_stricter_bound_replaces_the_older_load() {
        let flights = Flights::<u8, u32>::default();
        let pending = |value, gate: Arc<Notify>| async move {
            gate.notified().await;
            value
        };
        let (old_gate, new_gate) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let mut old = Box::pin(flights.share(1, pending(1, Arc::clone(&old_gate))));
        assert!(waits(&mut old).await);
        std::thread::sleep(std::time::Duration::from_millis(2));

        let bound = Some(std::time::Instant::now());
        let mut strict = Box::pin(flights.share_since(1, bound, pending(2, Arc::clone(&new_gate))));
        assert!(waits(&mut strict).await);
        let mut peer = Box::pin(flights.share_since(1, bound, async { 3 }));
        assert!(
            waits(&mut peer).await,
            "an equally strict call joins the replacement"
        );

        old_gate.notify_one();
        assert_eq!(old.await, 1, "the older load answers its own caller");
        let mut late = Box::pin(flights.share(1, async { 4 }));
        assert!(
            waits(&mut late).await,
            "the older load ending keeps the replacement joinable"
        );
        new_gate.notify_one();
        assert_eq!((strict.await, peer.await, late.await), (2, 2, 2));
        assert!(
            flights.loads.lock().expect("loads").is_empty(),
            "no replaced entry is left"
        );
    }

    /// A failure reaches every waiting call and is not kept: the next call
    /// loads again and can succeed.
    ///
    /// # Panics
    /// Panics when a waiting call misses the failure or a later call gets it.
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
    ///
    /// # Panics
    /// Panics when the live peer is stranded or an abandoned entry is left.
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
