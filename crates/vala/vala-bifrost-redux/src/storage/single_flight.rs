//! Cache-independent single-flight completion and cancellation-aware wait gate.
//!
//! Multiple Oracle caches and registries coalesce concurrent misses for the
//! same key onto one leader while followers wait for completion. Key ownership,
//! leader election, and registry cleanup stay local to each caller; this module
//! owns the shared synchronization primitive supporting both synchronous
//! (`Condvar`) and asynchronous (`tokio::sync::Notify`) waiters with
//! cooperative cancellation.

use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Polling interval for synchronous cancellation-aware [`SingleFlightGate::wait`]
/// calls.
///
/// Bounds worst-case cancellation latency on blocking worker threads while
/// still waking immediately when the leader completes.
const SYNC_CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(2);

/// Error returned when a caller's [`CancellationToken`] fires before a
/// [`SingleFlightGate`] settles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SingleFlightCancelled;

/// Lifecycle state of a [`SingleFlightGate`].
enum GateState<T> {
    /// Leader has not settled yet.
    Pending,
    /// Leader settled with `T`.
    Completed(T),
}

/// Cache-independent single-flight completion gate supporting both synchronous
/// (`Condvar`) and asynchronous (`tokio::sync::Notify`) waiters with
/// cooperative cancellation.
///
/// The default type parameter `T = ()` models a pure completion barrier where
/// the leader publishes its result into an external registry before calling
/// [`Self::complete`]. Callers that hand a resolved outcome directly to
/// followers (such as [`crate::storage::ImmutableFileCache`]) instantiate
/// `SingleFlightGate<Option<V>>` and settle via [`Self::resolve`].
///
/// [`Self::wait_async`] enables its [`Notify`] registration **before**
/// inspecting `self.state` so no leader wakeup can be lost between state check
/// and await.
pub(crate) struct SingleFlightGate<T = ()> {
    /// Completion state protected by a mutex for both synchronous `Condvar`
    /// waits and race-free async `Notify` registration.
    state: Mutex<GateState<T>>,
    /// Condition variable woken for synchronous waiters when the gate settles.
    ready_condvar: Condvar,
    /// Async notifier woken for asynchronous waiters when the gate settles.
    ready_notify: Notify,
}

impl<T> Default for SingleFlightGate<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> SingleFlightGate<T> {
    /// Creates a new pending single-flight gate.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(GateState::Pending),
            ready_condvar: Condvar::new(),
            ready_notify: Notify::new(),
        }
    }

    /// Resolves the gate with `value` if it is still pending and wakes all
    /// synchronous and asynchronous waiters.
    ///
    /// Subsequent calls after the first resolution are no-ops, allowing RAII
    /// drop guards to unconditionally settle on scope exit without clobbering
    /// an earlier explicit resolution.
    pub(crate) fn resolve(&self, value: T) {
        let transitioned = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if matches!(*guard, GateState::Pending) {
                *guard = GateState::Completed(value);
                true
            } else {
                false
            }
        };
        if transitioned {
            self.ready_condvar.notify_all();
            self.ready_notify.notify_waiters();
        }
    }

    /// Blocks the current thread until the gate settles or `cancel` fires.
    ///
    /// When `cancel` is `Some`, each condvar wait is bounded by
    /// [`SYNC_CANCEL_POLL_INTERVAL`] so a cancelled query wakes promptly while
    /// still waking immediately on leader completion.
    ///
    /// # Errors
    ///
    /// Returns [`SingleFlightCancelled`] if `cancel` is triggered before the
    /// gate settles.
    pub(crate) fn wait(
        &self,
        cancel: Option<&CancellationToken>,
    ) -> Result<T, SingleFlightCancelled>
    where
        T: Clone,
    {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            match &*guard {
                GateState::Completed(value) => return Ok(value.clone()),
                GateState::Pending => {
                    if let Some(token) = cancel {
                        if token.is_cancelled() {
                            return Err(SingleFlightCancelled);
                        }
                        let (next_guard, _) = self
                            .ready_condvar
                            .wait_timeout(guard, SYNC_CANCEL_POLL_INTERVAL)
                            .unwrap_or_else(PoisonError::into_inner);
                        guard = next_guard;
                    } else {
                        guard = self
                            .ready_condvar
                            .wait(guard)
                            .unwrap_or_else(PoisonError::into_inner);
                    }
                }
            }
        }
    }

    /// Asynchronously awaits gate completion without blocking a worker thread,
    /// returning promptly if `cancel` fires.
    ///
    /// Enables the [`Notify`] registration before inspecting `self.state` so
    /// no leader wakeup can be lost between state check and await.
    ///
    /// # Errors
    ///
    /// Returns [`SingleFlightCancelled`] if `cancel` is triggered before the
    /// gate settles.
    pub(crate) async fn wait_async(
        &self,
        cancel: Option<&CancellationToken>,
    ) -> Result<T, SingleFlightCancelled>
    where
        T: Clone,
    {
        loop {
            let notified = self.ready_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                if let GateState::Completed(value) = &*guard {
                    return Ok(value.clone());
                }
            }
            if let Some(token) = cancel {
                if token.is_cancelled() {
                    return Err(SingleFlightCancelled);
                }
                tokio::select! {
                    biased;
                    () = token.cancelled() => return Err(SingleFlightCancelled),
                    () = notified => {}
                }
            } else {
                notified.await;
            }
        }
    }
}

impl SingleFlightGate<()> {
    /// Marks this completion gate finished and wakes all synchronous and
    /// asynchronous waiters.
    pub(crate) fn complete(&self) {
        self.resolve(());
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use tokio_util::sync::CancellationToken;

    use super::{SingleFlightCancelled, SingleFlightGate};

    /// RAII guard verifying that panic/drop always completes a gate.
    struct CompleteOnDrop {
        gate: Arc<SingleFlightGate>,
    }

    impl Drop for CompleteOnDrop {
        fn drop(&mut self) {
            self.gate.complete();
        }
    }

    #[test]
    fn sync_wait_wakes_on_complete_and_resolve_is_idempotent() {
        let gate = Arc::new(SingleFlightGate::<Option<u64>>::new());
        let waiter_gate = Arc::clone(&gate);
        let handle = std::thread::spawn(move || waiter_gate.wait(None));

        std::thread::sleep(Duration::from_millis(5));
        gate.resolve(Some(42));
        // Second resolve must be a no-op and never clobber the first outcome.
        gate.resolve(None);

        assert_eq!(handle.join().expect("waiter thread panicked"), Ok(Some(42)));
        assert_eq!(gate.wait(None), Ok(Some(42)));
    }

    #[test]
    fn sync_wait_returns_cancelled_promptly() {
        let gate = Arc::new(SingleFlightGate::<()>::new());
        let cancel = CancellationToken::new();
        let waiter_gate = Arc::clone(&gate);
        let waiter_cancel = cancel.clone();

        let started = Instant::now();
        let handle = std::thread::spawn(move || waiter_gate.wait(Some(&waiter_cancel)));

        std::thread::sleep(Duration::from_millis(5));
        cancel.cancel();

        assert_eq!(
            handle.join().expect("waiter thread panicked"),
            Err(SingleFlightCancelled)
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "sync wait did not wake promptly on cancellation"
        );
    }

    #[tokio::test]
    async fn async_wait_wakes_on_complete_without_lost_wakeup() {
        let gate = Arc::new(SingleFlightGate::new());
        let waiter_gate = Arc::clone(&gate);
        let waiter = tokio::spawn(async move { waiter_gate.wait_async(None).await });

        tokio::task::yield_now().await;
        gate.complete();

        let result = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("async waiter timed out (lost wakeup)")
            .expect("async waiter task panicked");
        assert_eq!(result, Ok(()));
    }

    #[tokio::test]
    async fn async_wait_returns_cancelled_promptly() {
        let gate = Arc::new(SingleFlightGate::<()>::new());
        let cancel = CancellationToken::new();
        let waiter_gate = Arc::clone(&gate);
        let waiter_cancel = cancel.clone();

        let waiter =
            tokio::spawn(async move { waiter_gate.wait_async(Some(&waiter_cancel)).await });
        tokio::task::yield_now().await;
        cancel.cancel();

        let result = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("async waiter did not wake on cancellation")
            .expect("async waiter task panicked");
        assert_eq!(result, Err(SingleFlightCancelled));
    }

    #[test]
    fn raii_drop_on_panic_completes_gate_and_wakes_waiter() {
        let gate = Arc::new(SingleFlightGate::new());
        let waiter_gate = Arc::clone(&gate);
        let waiter = std::thread::spawn(move || waiter_gate.wait(None));

        let panic_gate = Arc::clone(&gate);
        let panicked = catch_unwind(AssertUnwindSafe(move || {
            let _guard = CompleteOnDrop { gate: panic_gate };
            panic!("simulated leader panic");
        }));
        assert!(panicked.is_err());

        assert_eq!(waiter.join().expect("waiter thread panicked"), Ok(()));
    }
}
