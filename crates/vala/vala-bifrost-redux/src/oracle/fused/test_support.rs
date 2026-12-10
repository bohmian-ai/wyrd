//! Shared non-cheatable test harness for `oracle/fused/` parity proofs.
//!
//! Provides reusable primitives so Phase 3, Phase 4, and Phase 5 tests prove
//! real concurrent overlap, in-flight cancellation/error settlement,
//! boundary-OOM pre-admission, and zero-allocation hot-path phases without
//! per-file ad-hoc proxies:
//! - [`ControlledObjectStore`]: wraps any [`ObjectStore`] with a synchronized
//!   [`tokio::sync::Barrier`], RAII active-worker overlap tracking, and
//!   in-flight error injection or read parking while workers hold live
//!   reservations.
//! - [`PeakTrackingPool`]: wraps a [`MemoryPool`] to expose exact peak
//!   reserved bytes and grow/shrink counts for boundary-OOM and zero-alloc
//!   phase-isolation assertions.

use std::fmt;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use datafusion::common::Result as DataFusionResult;
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use futures_util::stream::BoxStream;
use object_store::path::Path as ObjectPath;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult,
};
use tokio::sync::{Barrier, Notify, watch};

/// RAII guard that increments an active-worker counter on entry and decrements
/// it strictly on drop (before any result handoff).
pub(crate) struct ActiveWorkerGuard {
    /// Live concurrent worker counter.
    active: Arc<AtomicUsize>,
}

impl ActiveWorkerGuard {
    /// Enters an active section, updating `peak` atomically and returning an
    /// RAII guard that decrements `active` on drop.
    #[must_use]
    pub(crate) fn enter(active: Arc<AtomicUsize>, peak: &AtomicUsize) -> Self {
        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
        peak.fetch_max(now, Ordering::SeqCst);
        Self { active }
    }
}

impl Drop for ActiveWorkerGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
    }
}

/// [`ObjectStore`] wrapper providing deterministic multi-worker overlap proof
/// via a [`Barrier`] + [`ActiveWorkerGuard`], plus optional in-flight error
/// injection or indefinite read parking for cancellation settlement tests.
pub(crate) struct ControlledObjectStore {
    /// Underlying store serving actual Vortex bytes.
    inner: Arc<dyn ObjectStore>,
    /// Current live concurrent read count.
    active: Arc<AtomicUsize>,
    /// Observed peak concurrent read count.
    peak: Arc<AtomicUsize>,
    /// Optional one-shot barrier requiring `N` concurrent reads to overlap.
    barrier: Option<Arc<Barrier>>,
    /// Exact number of initial reads (`1..=barrier_width`) admitted to
    /// [`Self::barrier`], preventing any later read from entering a second
    /// barrier generation while the leader is still returning.
    barrier_width: usize,
    /// Optional notify signalled once `park_threshold` reads are simultaneously
    /// parked (uses `notify_one()` so the permit is stored even if the waiter
    /// has not yet entered `.notified().await`).
    park_ready: Option<Arc<Notify>>,
    /// Number of simultaneously parked reads required to signal `park_ready`.
    park_threshold: usize,
    /// Optional watch receiver that unparks parked reads cleanly once set to `true`.
    park_release: Option<watch::Receiver<bool>>,
    /// Optional 1-based read ordinal that returns an injected I/O error.
    fail_on_read_ordinal: Option<usize>,
    /// Optional object path whose read returns an injected I/O error.
    fail_on_path: Option<String>,
    /// Total read calls observed.
    read_calls: AtomicUsize,
}

impl fmt::Debug for ControlledObjectStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlledObjectStore")
            .field("active", &self.active.load(Ordering::SeqCst))
            .field("peak", &self.peak.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl fmt::Display for ControlledObjectStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ControlledObjectStore")
    }
}

impl ControlledObjectStore {
    /// Creates a store wrapper that requires `overlap_width` workers to enter
    /// reads concurrently before releasing the one-shot barrier (disabled when
    /// `overlap_width < 2`).
    #[must_use]
    pub(crate) fn with_overlap_barrier(inner: Arc<dyn ObjectStore>, overlap_width: usize) -> Self {
        Self {
            inner,
            active: Arc::new(AtomicUsize::new(0)),
            peak: Arc::new(AtomicUsize::new(0)),
            barrier: (overlap_width >= 2).then(|| Arc::new(Barrier::new(overlap_width))),
            barrier_width: if overlap_width >= 2 { overlap_width } else { 0 },
            park_ready: None,
            park_threshold: 0,
            park_release: None,
            fail_on_read_ordinal: None,
            fail_on_path: None,
            read_calls: AtomicUsize::new(0),
        }
    }

    /// Configures the store to park reads until `park_release` transitions to
    /// `true` (or the caller cancels the future), notifying `park_ready` once
    /// `threshold` workers are simultaneously parked inside I/O.
    #[must_use]
    pub(crate) fn with_park_gate(
        mut self,
        threshold: usize,
        park_ready: Arc<Notify>,
        park_release: watch::Receiver<bool>,
    ) -> Self {
        self.park_threshold = threshold;
        self.park_ready = Some(park_ready);
        self.park_release = Some(park_release);
        self
    }

    /// Configures the store to inject an [`object_store::Error::Generic`] on
    /// the 1-based `ordinal`-th read call.
    #[must_use]
    pub(crate) const fn with_fail_on_read(mut self, ordinal: usize) -> Self {
        self.fail_on_read_ordinal = Some(ordinal);
        self
    }

    /// Configures the store to inject an [`object_store::Error::Generic`] when
    /// reading `path`.
    #[must_use]
    pub(crate) fn with_fail_on_path(mut self, path: impl Into<String>) -> Self {
        self.fail_on_path = Some(path.into());
        self
    }

    /// Returns the observed peak simultaneous active-worker read count.
    #[must_use]
    pub(crate) fn peak_active(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }

    /// Returns the current live active-worker read count (must be `0` after
    /// clean drain/teardown).
    #[must_use]
    pub(crate) fn current_active(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }

    /// Runs the overlap barrier, park gate, and optional error injection for
    /// one read call.
    ///
    /// # Errors
    ///
    /// Returns [`object_store::Error::Generic`] if the overlap barrier times
    /// out or if `fail_on_read_ordinal` triggers on this call.
    async fn enter_read(&self, location: &ObjectPath) -> object_store::Result<ActiveWorkerGuard> {
        let guard = ActiveWorkerGuard::enter(Arc::clone(&self.active), &self.peak);
        let ordinal = self.read_calls.fetch_add(1, Ordering::SeqCst) + 1;

        if let Some(ref barrier) = self.barrier
            && ordinal <= self.barrier_width
        {
            let _wait_res = tokio::time::timeout(Duration::from_secs(5), barrier.wait())
                .await
                .map_err(|_| object_store::Error::Generic {
                    store: "ControlledObjectStore",
                    source: "overlap barrier timed out: workers did not execute concurrently"
                        .into(),
                })?;
        }

        if let Some(fail_ord) = self.fail_on_read_ordinal
            && ordinal == fail_ord
        {
            return Err(object_store::Error::Generic {
                store: "ControlledObjectStore",
                source: format!("injected read failure at ordinal {ordinal}").into(),
            });
        }

        if let Some(ref fail_path) = self.fail_on_path
            && location.as_ref() == fail_path
        {
            return Err(object_store::Error::Generic {
                store: "ControlledObjectStore",
                source: format!("injected worker read failure at {fail_path}").into(),
            });
        }

        if let (Some(ready), Some(release)) = (&self.park_ready, &self.park_release) {
            if self.active.load(Ordering::SeqCst) >= self.park_threshold {
                ready.notify_one();
            }
            let mut rx = release.clone();
            let _ = rx.wait_for(|released| *released).await;
        }

        Ok(guard)
    }
}

#[async_trait]
impl ObjectStore for ControlledObjectStore {
    async fn put_opts(
        &self,
        location: &ObjectPath,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &ObjectPath,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &ObjectPath,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        let _guard = self.enter_read(location).await?;
        self.inner.get_opts(location, options).await
    }

    async fn get_ranges(
        &self,
        location: &ObjectPath,
        ranges: &[Range<u64>],
    ) -> object_store::Result<Vec<Bytes>> {
        let _guard = self.enter_read(location).await?;
        self.inner.get_ranges(location, ranges).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<ObjectPath>>,
    ) -> BoxStream<'static, object_store::Result<ObjectPath>> {
        self.inner.delete_stream(locations)
    }

    fn list(
        &self,
        prefix: Option<&ObjectPath>,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    fn list_with_offset(
        &self,
        prefix: Option<&ObjectPath>,
        offset: &ObjectPath,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list_with_offset(prefix, offset)
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&ObjectPath>,
    ) -> object_store::Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &ObjectPath,
        to: &ObjectPath,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

/// [`MemoryPool`] wrapper tracking peak reserved bytes and total grow/shrink
/// calls for boundary-OOM and zero-allocation phase-isolation proofs.
#[derive(Debug)]
pub(crate) struct PeakTrackingPool {
    /// Underlying enforcing memory pool.
    inner: Arc<dyn MemoryPool>,
    /// Peak reserved bytes observed across the lifetime of this pool.
    peak: AtomicUsize,
    /// Total `grow` / `try_grow` calls that succeeded.
    grow_calls: AtomicUsize,
    /// Total `shrink` calls observed.
    shrink_calls: AtomicUsize,
}

impl PeakTrackingPool {
    /// Wraps `inner` with peak-reservation and grow/shrink tracking.
    #[must_use]
    pub(crate) fn new(inner: Arc<dyn MemoryPool>) -> Self {
        Self {
            inner,
            peak: AtomicUsize::new(0),
            grow_calls: AtomicUsize::new(0),
            shrink_calls: AtomicUsize::new(0),
        }
    }

    /// Returns peak reserved bytes observed so far.
    #[must_use]
    pub(crate) fn peak_reserved(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }

    /// Returns total successful `grow` / `try_grow` calls observed so far.
    #[must_use]
    pub(crate) fn grow_calls(&self) -> usize {
        self.grow_calls.load(Ordering::SeqCst)
    }

    /// Returns total `shrink` calls observed so far.
    #[must_use]
    pub(crate) fn shrink_calls(&self) -> usize {
        self.shrink_calls.load(Ordering::SeqCst)
    }
}

impl fmt::Display for PeakTrackingPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PeakTrackingPool(inner={})", self.inner)
    }
}

impl MemoryPool for PeakTrackingPool {
    fn name(&self) -> &'static str {
        "PeakTrackingPool"
    }
    fn grow(&self, reservation: &MemoryReservation, additional: usize) {
        self.inner.grow(reservation, additional);
        self.grow_calls.fetch_add(1, Ordering::SeqCst);
        self.peak.fetch_max(self.inner.reserved(), Ordering::SeqCst);
    }

    fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
        self.inner.shrink(reservation, shrink);
        self.shrink_calls.fetch_add(1, Ordering::SeqCst);
    }

    fn try_grow(&self, reservation: &MemoryReservation, additional: usize) -> DataFusionResult<()> {
        self.inner.try_grow(reservation, additional)?;
        self.grow_calls.fetch_add(1, Ordering::SeqCst);
        self.peak.fetch_max(self.inner.reserved(), Ordering::SeqCst);
        Ok(())
    }

    fn reserved(&self) -> usize {
        self.inner.reserved()
    }

    fn register(&self, consumer: &MemoryConsumer) {
        self.inner.register(consumer);
    }

    fn unregister(&self, consumer: &MemoryConsumer) {
        self.inner.unregister(consumer);
    }
}

#[cfg(test)]
mod tests {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use object_store::memory::InMemory;

    use super::*;

    /// Verifies [`ControlledObjectStore`] overlap barrier, park gate, error
    /// injection, and [`PeakTrackingPool`] peak/grow/shrink tracking.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_test_support_primitives_enforce_overlap_and_peak_tracking() {
        let mem: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let path = ObjectPath::from("probe.bin");
        mem.put_opts(
            &path,
            PutPayload::from_static(b"hello"),
            PutOptions::default(),
        )
        .await
        .expect("put probe");

        let ready = Arc::new(Notify::new());
        let (release_tx, release_rx) = watch::channel(false);
        let store = Arc::new(
            ControlledObjectStore::with_overlap_barrier(Arc::clone(&mem), 2)
                .with_park_gate(2, Arc::clone(&ready), release_rx)
                .with_fail_on_read(3),
        );

        let s1 = Arc::clone(&store);
        let p1 = path.clone();
        let h1 = tokio::spawn(async move { s1.get_opts(&p1, GetOptions::default()).await });
        let s2 = Arc::clone(&store);
        let p2 = path.clone();
        let h2 = tokio::spawn(async move { s2.get_opts(&p2, GetOptions::default()).await });

        ready.notified().await;
        assert_eq!(store.peak_active(), 2);
        let _ = release_tx.send(true);
        assert!(h1.await.expect("join1").is_ok());
        assert!(h2.await.expect("join2").is_ok());
        assert_eq!(store.current_active(), 0);
        assert!(store.get_opts(&path, GetOptions::default()).await.is_err());

        let inner: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1_024));
        let pool = Arc::new(PeakTrackingPool::new(inner));
        let pool_dyn: Arc<dyn MemoryPool> = pool.clone();
        let res = MemoryConsumer::new("probe").register(&pool_dyn);
        res.try_grow(256).expect("admit 256");
        assert_eq!(pool.peak_reserved(), 256);
        assert_eq!(pool.grow_calls(), 1);
        res.shrink(256);
        assert_eq!(pool.shrink_calls(), 1);
        assert_eq!(pool.reserved(), 0);
    }
}
