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

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use datafusion::common::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use futures_util::stream::BoxStream;
use object_store::path::Path as ObjectPath;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult,
};
use tokio::sync::{Barrier, Notify, watch};

/// Longest a test waits for reads to park, and a parked read waits for its
/// release, before failing instead of hanging the test binary.
pub(crate) const PARK_WAIT: Duration = Duration::from_secs(30);

/// Waits for a [`ControlledObjectStore`] park gate's `ready` signal while
/// `task` runs, so a task that fails before its reads park fails the test
/// instead of hanging it.
///
/// # Panics
///
/// Panics if `task` completes first, or if no signal arrives within
/// [`PARK_WAIT`]; it then releases parked reads, aborts `task`, and joins it
/// before panicking.
pub(crate) async fn await_parked<T: fmt::Debug>(
    ready: &Notify,
    task: &mut tokio::task::JoinHandle<T>,
    release: &watch::Sender<bool>,
) {
    tokio::select! {
        () = ready.notified() => {}
        joined = &mut *task => {
            let _ = release.send(true);
            panic!("task finished before its reads parked: {joined:?}");
        }
        () = tokio::time::sleep(PARK_WAIT) => {
            let _ = release.send(true);
            task.abort();
            let joined = (&mut *task).await;
            panic!("reads did not park within {PARK_WAIT:?}: {joined:?}");
        }
    }
}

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
    /// Optional object path bypassed directly to `inner` (used for sequential
    /// Phase A pilot reads before parallel Phase B workers enter the barrier).
    bypass_path: Option<String>,
    /// Optional per-execution worker observer gating barrier/park interception
    /// so pre-worker coordinator reads cannot trip worker overlap barriers.
    worker_observer: Option<ExecutionLifecycleObserver>,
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
            bypass_path: None,
            worker_observer: None,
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

    /// Configures the store to bypass barrier, park gate, and active-worker
    /// tracking for reads matching `path` (e.g. a sequential Phase A pilot
    /// file that must complete before parallel Phase B workers launch).
    #[must_use]
    pub(crate) fn with_bypass_path(mut self, path: impl Into<String>) -> Self {
        self.bypass_path = Some(path.into());
        self
    }

    /// Configures the store to engage its overlap barrier and park gate only
    /// while `observer.live_workers() > 0`, so coordinator pre-worker reads
    /// cannot satisfy or trip worker-level synchronization gates.
    #[must_use]
    pub(crate) fn with_worker_observer(mut self, observer: ExecutionLifecycleObserver) -> Self {
        self.worker_observer = Some(observer);
        self
    }

    /// Returns `true` when `location` should bypass barrier/park/active
    /// gating.
    fn should_bypass(&self, location: &ObjectPath) -> bool {
        self.bypass_path.as_deref() == Some(location.as_ref())
            || self
                .worker_observer
                .as_ref()
                .is_some_and(|obs| obs.live_workers() == 0)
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
    /// out, `fail_on_read_ordinal` triggers on this call, or a parked read is
    /// not released within [`PARK_WAIT`].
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
            tokio::time::timeout(PARK_WAIT, rx.wait_for(|released| *released))
                .await
                .map_err(|_| object_store::Error::Generic {
                    store: "ControlledObjectStore",
                    source: "parked read was never released".into(),
                })?
                .map_err(|e| object_store::Error::Generic {
                    store: "ControlledObjectStore",
                    source: Box::new(e),
                })?;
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
        if self.should_bypass(location) {
            return self.inner.get_opts(location, options).await;
        }
        let _guard = self.enter_read(location).await?;
        self.inner.get_opts(location, options).await
    }

    async fn get_ranges(
        &self,
        location: &ObjectPath,
        ranges: &[Range<u64>],
    ) -> object_store::Result<Vec<Bytes>> {
        if self.should_bypass(location) {
            return self.inner.get_ranges(location, ranges).await;
        }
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
    /// Optional `(consumer name, byte cap)` bounding one consumer's
    /// reservations independently of every other consumer's interleaving.
    consumer_cap: Option<(&'static str, usize)>,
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
            consumer_cap: None,
        }
    }

    /// Refuses `try_grow` for reservations of consumer `name` beyond `cap`
    /// bytes, so that consumer sees the same budget on every run.
    #[must_use]
    pub(crate) const fn with_consumer_cap(mut self, name: &'static str, cap: usize) -> Self {
        self.consumer_cap = Some((name, cap));
        self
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

    /// Refuses growth past the configured per-consumer cap (when set), then
    /// delegates to the inner pool, counting the grow and tracking the peak.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] past the consumer cap
    /// or when the inner pool refuses.
    fn try_grow(&self, reservation: &MemoryReservation, additional: usize) -> DataFusionResult<()> {
        if let Some((name, cap)) = self.consumer_cap
            && reservation.consumer().name() == name
            && reservation.size().saturating_add(additional) > cap
        {
            return Err(DataFusionError::ResourcesExhausted(format!(
                "{name} capped at {cap} bytes"
            )));
        }
        self.inner.try_grow(reservation, additional)?;
        self.grow_calls.fetch_add(1, Ordering::SeqCst);
        self.peak.fetch_max(self.inner.reserved(), Ordering::SeqCst);
        Ok(())
    }

    fn reserved(&self) -> usize {
        self.inner.reserved()
    }

    fn memory_limit(&self) -> datafusion::execution::memory_pool::MemoryLimit {
        self.inner.memory_limit()
    }

    fn register(&self, consumer: &MemoryConsumer) {
        self.inner.register(consumer);
    }

    fn unregister(&self, consumer: &MemoryConsumer) {
        self.inner.unregister(consumer);
    }
}

thread_local! {
    /// Whether the current thread is actively counting heap allocations.
    static THREAD_ALLOC_ACTIVE: Cell<bool> = const { Cell::new(false) };
    /// Heap allocation statistics recorded on the current thread while
    /// [`THREAD_ALLOC_ACTIVE`] is `true`.
    static THREAD_ALLOC_STATS: Cell<AllocStats> = const { Cell::new(AllocStats::ZERO) };
}

/// Whether a [`WorkerAllocScope`] is currently observing worker hot-loop
/// allocations across threads.
static WORKER_SCOPE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Aggregated heap allocations observed across all worker threads currently
/// inside a [`run_in_worker_hot_loop_scope`] call.
static WORKER_SCOPE_ALLOCS: AtomicUsize = AtomicUsize::new(0);

/// Aggregated top-level kernel hot-loop spans entered across all worker
/// threads while [`WORKER_SCOPE_ACTIVE`] is `true`.
static WORKER_SCOPE_SPANS: AtomicUsize = AtomicUsize::new(0);

/// Aggregated top-level non-kernel setup/recycle spans entered via
/// [`run_in_worker_setup_scope`] while [`WORKER_SCOPE_ACTIVE`] is `true`.
static WORKER_SCOPE_SETUP_SPANS: AtomicUsize = AtomicUsize::new(0);

/// Number of one-shot test heap allocations armed for kernel-only injection
/// inside [`run_in_worker_hot_loop_scope`] (negative-control proof that the
/// zero-alloc gate fails whenever any worker allocates inside an instrumented
/// kernel hot loop, and never consumed by non-kernel setup/recycle spans).
static WORKER_SCOPE_INJECT_ALLOCS: AtomicUsize = AtomicUsize::new(0);

/// Number of armed allocations actually injected inside a kernel hot-loop span
/// during the active [`WorkerAllocScope`].
static WORKER_SCOPE_KERNEL_INJECTIONS: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// Nesting depth of active [`run_in_worker_setup_scope`] regions on the
    /// current thread.
    static WORKER_SETUP_DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// Returns `true` when the current thread is inside an active
/// setup region.
#[inline]
fn in_worker_setup_scope() -> bool {
    WORKER_SETUP_DEPTH
        .try_with(|depth| depth.get() > 0)
        .unwrap_or(false)
}

/// Process-wide async mutex serializing [`WorkerAllocScope`] owners so
/// concurrent tests never interleave worker-scope counters.
static WORKER_SCOPE_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Whether a [`ProcessAllocScope`] is currently observing all-thread
/// allocations across spawned tasks.
static PROCESS_SCOPE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Aggregated `alloc` + `alloc_zeroed` calls observed inside [`ProcessAllocScope`].
static PROCESS_SCOPE_ALLOC_CALLS: AtomicUsize = AtomicUsize::new(0);

/// Aggregated `realloc` calls observed inside [`ProcessAllocScope`].
static PROCESS_SCOPE_REALLOC_CALLS: AtomicUsize = AtomicUsize::new(0);

/// Aggregated allocated bytes observed inside [`ProcessAllocScope`].
static PROCESS_SCOPE_ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Aggregated reallocated bytes observed inside [`ProcessAllocScope`].
static PROCESS_SCOPE_REALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Process-wide async mutex serializing [`ProcessAllocScope`] owners.
static PROCESS_SCOPE_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Test-only [`GlobalAlloc`] delegating directly to [`System`] while recording
/// per-thread heap allocation counts inside [`count_thread_allocations`] and
/// worker-scoped hot-loop counts inside [`WorkerAllocScope`].
struct CountingSystemAllocator;

#[global_allocator]
static GLOBAL_ALLOCATOR: CountingSystemAllocator = CountingSystemAllocator;

/// Exact heap allocator-call statistics observed on one thread inside a
/// [`count_thread_allocation_stats`] scope.
///
/// `alloc_calls` covers `alloc` and `alloc_zeroed`; `realloc_calls` covers
/// `realloc`. Byte totals are the requested sizes (`Layout::size` for
/// allocations, the new size for reallocations) and exclude frees.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AllocStats {
    /// Number of `alloc` and `alloc_zeroed` calls.
    pub(crate) alloc_calls: usize,
    /// Number of `realloc` calls.
    pub(crate) realloc_calls: usize,
    /// Total bytes requested by `alloc` and `alloc_zeroed`.
    pub(crate) allocated_bytes: usize,
    /// Total new-size bytes requested by `realloc`.
    pub(crate) reallocated_bytes: usize,
}

impl AllocStats {
    /// All-zero statistics.
    pub(crate) const ZERO: Self = Self {
        alloc_calls: 0,
        realloc_calls: 0,
        allocated_bytes: 0,
        reallocated_bytes: 0,
    };

    /// Returns `alloc_calls + realloc_calls`, the
    /// [`count_thread_allocations`] total.
    #[must_use]
    pub(crate) const fn total_calls(self) -> usize {
        self.alloc_calls.saturating_add(self.realloc_calls)
    }

    /// Returns the component-wise saturating sum of `self` and `other`.
    pub(crate) const fn saturating_add(self, other: Self) -> Self {
        Self {
            alloc_calls: self.alloc_calls.saturating_add(other.alloc_calls),
            realloc_calls: self.realloc_calls.saturating_add(other.realloc_calls),
            allocated_bytes: self.allocated_bytes.saturating_add(other.allocated_bytes),
            reallocated_bytes: self
                .reallocated_bytes
                .saturating_add(other.reallocated_bytes),
        }
    }
}

/// Allocator entry point that produced a recorded event.
#[derive(Clone, Copy)]
enum AllocKind {
    /// `alloc` or `alloc_zeroed` of the given byte size.
    Alloc(usize),
    /// `realloc` to the given new byte size.
    Realloc(usize),
}

/// Records one allocator call into [`THREAD_ALLOC_STATS`] when the current
/// thread is inside an active [`count_thread_allocation_stats`] scope, and
/// increments [`WORKER_SCOPE_ALLOCS`] when the current thread is inside an
/// active [`run_in_worker_hot_loop_scope`] region while a [`WorkerAllocScope`]
/// is active.
#[inline]
fn record_thread_allocation(kind: AllocKind) {
    let _ = THREAD_ALLOC_ACTIVE.try_with(|active| {
        if active.get() {
            let _ = THREAD_ALLOC_STATS.try_with(|stats| {
                let delta = match kind {
                    AllocKind::Alloc(bytes) => AllocStats {
                        alloc_calls: 1,
                        allocated_bytes: bytes,
                        ..AllocStats::ZERO
                    },
                    AllocKind::Realloc(bytes) => AllocStats {
                        realloc_calls: 1,
                        reallocated_bytes: bytes,
                        ..AllocStats::ZERO
                    },
                };
                stats.set(stats.get().saturating_add(delta));
            });
        }
    });
    if (super::worker_span::in_worker_hot_loop() || in_worker_setup_scope())
        && WORKER_SCOPE_ACTIVE.load(Ordering::Relaxed)
    {
        WORKER_SCOPE_ALLOCS.fetch_add(1, Ordering::Relaxed);
    }
    if PROCESS_SCOPE_ACTIVE.load(Ordering::Relaxed) {
        match kind {
            AllocKind::Alloc(bytes) => {
                PROCESS_SCOPE_ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
                PROCESS_SCOPE_ALLOC_BYTES.fetch_add(bytes, Ordering::Relaxed);
            }
            AllocKind::Realloc(bytes) => {
                PROCESS_SCOPE_REALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
                PROCESS_SCOPE_REALLOC_BYTES.fetch_add(bytes, Ordering::Relaxed);
            }
        }
    }
}

// SAFETY: Every allocation method delegates directly to `std::alloc::System`
// preserving all layout and pointer contracts. The thread-local counters use
// `const`-initialized TLS via `try_with`, performing zero heap allocations.
#[expect(
    unsafe_code,
    reason = "GlobalAlloc is an unsafe trait; test-only allocator delegates directly to std::alloc::System"
)]
unsafe impl GlobalAlloc for CountingSystemAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_thread_allocation(AllocKind::Alloc(layout.size()));
        // SAFETY: Caller upholds `GlobalAlloc::alloc` safety invariants.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Caller upholds `GlobalAlloc::dealloc` safety invariants.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_thread_allocation(AllocKind::Alloc(layout.size()));
        // SAFETY: Caller upholds `GlobalAlloc::alloc_zeroed` safety invariants.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_thread_allocation(AllocKind::Realloc(new_size));
        // SAFETY: Caller upholds `GlobalAlloc::realloc` safety invariants.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

/// RAII guard restoring [`THREAD_ALLOC_ACTIVE`] and [`THREAD_ALLOC_STATS`] on
/// normal exit or unwind from [`count_thread_allocation_stats`].
struct ThreadAllocScopeGuard {
    /// Previously active flag on the current thread.
    prev_active: bool,
    /// Previously accumulated statistics on the current thread.
    prev_stats: AllocStats,
}

impl Drop for ThreadAllocScopeGuard {
    fn drop(&mut self) {
        let observed = THREAD_ALLOC_STATS.with(Cell::get);
        THREAD_ALLOC_ACTIVE.with(|active| active.set(self.prev_active));
        let restored = if self.prev_active {
            self.prev_stats.saturating_add(observed)
        } else {
            self.prev_stats
        };
        THREAD_ALLOC_STATS.with(|stats| stats.set(restored));
    }
}

/// Executes `f` on the current thread and returns `(result, stats)`, where
/// `stats` is the exact set of global allocator calls and requested bytes
/// performed on this thread during `f`.
///
/// Scopes nest: an enclosing scope also observes the inner scope's calls.
pub(crate) fn count_thread_allocation_stats<R>(f: impl FnOnce() -> R) -> (R, AllocStats) {
    let prev_active = THREAD_ALLOC_ACTIVE.with(Cell::get);
    let prev_stats = THREAD_ALLOC_STATS.with(Cell::get);
    THREAD_ALLOC_STATS.with(|stats| stats.set(AllocStats::ZERO));
    THREAD_ALLOC_ACTIVE.with(|active| active.set(true));
    let _guard = ThreadAllocScopeGuard {
        prev_active,
        prev_stats,
    };
    let result = f();
    let stats = THREAD_ALLOC_STATS.with(Cell::get);
    (result, stats)
}

/// Executes `f` on the current thread and returns `(result, alloc_count)`,
/// where `alloc_count` is the exact number of global allocator `alloc`,
/// `alloc_zeroed`, and `realloc` calls performed on this thread during `f`.
pub(crate) fn count_thread_allocations<R>(f: impl FnOnce() -> R) -> (R, usize) {
    let (result, stats) = count_thread_allocation_stats(f);
    (result, stats.total_calls())
}

/// Scoped cross-thread allocator observer aggregating [`AllocStats`] across
/// all threads (including `spawn_blocking` workers) while active.
///
/// Serialized via [`PROCESS_SCOPE_MUTEX`] and disabled automatically on drop.
pub(crate) struct ProcessAllocScope {
    /// Exclusive guard preventing concurrent tests from overlapping scopes.
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

impl ProcessAllocScope {
    /// Acquires exclusive ownership of the cross-thread allocator observer,
    /// resets counters to zero, and activates recording.
    pub(crate) async fn enter() -> Self {
        let lock = PROCESS_SCOPE_MUTEX.lock().await;
        PROCESS_SCOPE_ALLOC_CALLS.store(0, Ordering::SeqCst);
        PROCESS_SCOPE_REALLOC_CALLS.store(0, Ordering::SeqCst);
        PROCESS_SCOPE_ALLOC_BYTES.store(0, Ordering::SeqCst);
        PROCESS_SCOPE_REALLOC_BYTES.store(0, Ordering::SeqCst);
        PROCESS_SCOPE_ACTIVE.store(true, Ordering::SeqCst);
        Self { _lock: lock }
    }

    /// Returns the aggregated [`AllocStats`] observed across all threads since
    /// this scope was entered.
    #[must_use]
    pub(crate) fn snapshot(&self) -> AllocStats {
        AllocStats {
            alloc_calls: PROCESS_SCOPE_ALLOC_CALLS.load(Ordering::SeqCst),
            realloc_calls: PROCESS_SCOPE_REALLOC_CALLS.load(Ordering::SeqCst),
            allocated_bytes: PROCESS_SCOPE_ALLOC_BYTES.load(Ordering::SeqCst),
            reallocated_bytes: PROCESS_SCOPE_REALLOC_BYTES.load(Ordering::SeqCst),
        }
    }
}

impl Drop for ProcessAllocScope {
    fn drop(&mut self) {
        PROCESS_SCOPE_ACTIVE.store(false, Ordering::SeqCst);
    }
}

/// Scoped multi-thread allocation observer aggregating heap allocations
/// performed inside [`run_in_worker_hot_loop_scope`] regions across all
/// spawned worker threads.
///
/// Serialized across tests via [`WORKER_SCOPE_MUTEX`] so parallel test cases
/// cannot interleave counts. Disables observation automatically on drop.
pub(crate) struct WorkerAllocScope {
    /// Exclusive guard preventing concurrent tests from overlapping scopes.
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

impl WorkerAllocScope {
    /// Acquires exclusive ownership of the global worker-scoped hot-loop
    /// allocation observer, resets counters to zero, and activates recording.
    pub(crate) async fn enter() -> Self {
        let lock = WORKER_SCOPE_MUTEX.lock().await;
        WORKER_SCOPE_ALLOCS.store(0, Ordering::SeqCst);
        WORKER_SCOPE_SPANS.store(0, Ordering::SeqCst);
        WORKER_SCOPE_SETUP_SPANS.store(0, Ordering::SeqCst);
        WORKER_SCOPE_INJECT_ALLOCS.store(0, Ordering::SeqCst);
        WORKER_SCOPE_KERNEL_INJECTIONS.store(0, Ordering::SeqCst);
        WORKER_SCOPE_ACTIVE.store(true, Ordering::SeqCst);
        Self { _lock: lock }
    }

    /// Arms `count` one-shot heap allocations to be performed inside the next
    /// `count` kernel-only entries to [`run_in_worker_hot_loop_scope`] across
    /// worker threads (never consumed by [`run_in_worker_setup_scope`]).
    pub(crate) fn arm_injected_worker_allocations(&self, count: usize) {
        WORKER_SCOPE_INJECT_ALLOCS.store(count, Ordering::SeqCst);
    }

    /// Returns total heap allocations (`alloc`, `alloc_zeroed`, `realloc`)
    /// aggregated across all worker threads inside hot-loop and setup scopes
    /// since this scope was entered.
    #[must_use]
    pub(crate) fn observed_allocs(&self) -> usize {
        WORKER_SCOPE_ALLOCS.load(Ordering::SeqCst)
    }

    /// Returns total top-level kernel hot-loop spans entered across all worker
    /// threads since this scope was entered.
    #[must_use]
    pub(crate) fn observed_spans(&self) -> usize {
        WORKER_SCOPE_SPANS.load(Ordering::SeqCst)
    }

    /// Returns total top-level non-kernel setup/recycle spans entered across
    /// all worker threads since this scope was entered.
    #[must_use]
    pub(crate) fn observed_setup_spans(&self) -> usize {
        WORKER_SCOPE_SETUP_SPANS.load(Ordering::SeqCst)
    }

    /// Returns total armed allocations actually injected inside kernel hot-loop
    /// spans since this scope was entered.
    #[must_use]
    pub(crate) fn observed_kernel_injections(&self) -> usize {
        WORKER_SCOPE_KERNEL_INJECTIONS.load(Ordering::SeqCst)
    }
}

impl Drop for WorkerAllocScope {
    fn drop(&mut self) {
        WORKER_SCOPE_ACTIVE.store(false, Ordering::SeqCst);
        WORKER_SCOPE_INJECT_ALLOCS.store(0, Ordering::SeqCst);
    }
}

/// Returns `true` when a [`WorkerAllocScope`] is currently active.
#[inline]
pub(crate) fn is_worker_alloc_scope_active() -> bool {
    WORKER_SCOPE_ACTIVE.load(Ordering::Acquire)
}

/// Records one top-level kernel span on [`WorkerAllocScope`] and performs any
/// armed negative-control kernel-only allocation injection.
#[inline]
pub(crate) fn record_worker_alloc_scope_span_and_inject() {
    WORKER_SCOPE_SPANS.fetch_add(1, Ordering::AcqRel);
    if WORKER_SCOPE_INJECT_ALLOCS
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
        .is_ok()
    {
        WORKER_SCOPE_KERNEL_INJECTIONS.fetch_add(1, Ordering::AcqRel);
        let injected = std::hint::black_box(Box::new(0xA110_C001_u64));
        std::hint::black_box(*injected);
    }
}

/// Guard restoring [`WORKER_SETUP_DEPTH`] on scope exit or panic.
struct WorkerSetupDepthGuard;

impl Drop for WorkerSetupDepthGuard {
    fn drop(&mut self) {
        let _ = WORKER_SETUP_DEPTH.try_with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// Runs `f` inside a non-kernel setup/recycle allocation-observation region.
pub(crate) fn run_in_worker_setup_scope<R>(f: impl FnOnce() -> R) -> R {
    if !WORKER_SCOPE_ACTIVE.load(Ordering::Acquire) {
        return f();
    }
    let prev_depth = WORKER_SETUP_DEPTH.with(|depth| {
        let prev = depth.get();
        depth.set(prev.saturating_add(1));
        prev
    });
    if prev_depth == 0 {
        WORKER_SCOPE_SETUP_SPANS.fetch_add(1, Ordering::AcqRel);
    }
    let _guard = WorkerSetupDepthGuard;
    f()
}

/// Runs `f` inside a worker hot-loop allocation-observation region.
///
/// Delegates to [`super::worker_span::run_in_worker_hot_loop_scope`] so both
/// [`WorkerAllocScope`] (in unit tests) and [`super::WorkerSpanScope`] (under
/// `test-support`) observe the same worker hot-loop spans.
#[inline]
pub(crate) fn run_in_worker_hot_loop_scope<R>(f: impl FnOnce() -> R) -> R {
    super::worker_span::run_in_worker_hot_loop_scope(f)
}

/// Shared atomic counters for one execution's worker and scheduler-claim
/// lifecycle observer.
#[derive(Debug, Default)]
struct ExecutionLifecycleInner {
    /// Currently live workers entered via [`ExecutionLifecycleObserver::enter_worker`].
    live_workers: AtomicUsize,
    /// Peak simultaneously live workers observed during this execution.
    peak_workers: AtomicUsize,
    /// Total worker entries recorded during this execution.
    total_workers: AtomicUsize,
    /// Currently live scheduler claims entered via [`ExecutionLifecycleObserver::enter_claim`].
    live_claims: AtomicUsize,
    /// Peak simultaneously live scheduler claims observed during this execution.
    peak_claims: AtomicUsize,
    /// Total scheduler claims recorded during this execution.
    total_claims: AtomicUsize,
}

/// RAII guard for one live worker task attached to an
/// [`ExecutionLifecycleObserver`].
#[derive(Debug)]
pub(crate) struct WorkerGuard {
    /// Owning per-execution lifecycle state.
    inner: Arc<ExecutionLifecycleInner>,
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.inner.live_workers.fetch_sub(1, Ordering::SeqCst);
    }
}

/// RAII guard for one live scheduler claim attached to an
/// [`ExecutionLifecycleObserver`].
#[derive(Debug)]
pub(crate) struct ClaimGuard {
    /// Owning per-execution lifecycle state.
    inner: Arc<ExecutionLifecycleInner>,
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        self.inner.live_claims.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Per-execution lifecycle observer tracking live, peak, and total workers and
/// scheduler claims independently of object-store request overlap.
#[derive(Clone, Debug, Default)]
pub(crate) struct ExecutionLifecycleObserver {
    /// Shared per-execution atomic counters.
    inner: Arc<ExecutionLifecycleInner>,
}

impl ExecutionLifecycleObserver {
    /// Creates a fresh zeroed observer for one operator execution.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Records worker task entry and returns an RAII [`WorkerGuard`] that
    /// decrements `live_workers` on normal exit or abort.
    #[must_use]
    pub(crate) fn enter_worker(&self) -> WorkerGuard {
        self.inner.total_workers.fetch_add(1, Ordering::SeqCst);
        let live = self.inner.live_workers.fetch_add(1, Ordering::SeqCst) + 1;
        self.inner.peak_workers.fetch_max(live, Ordering::SeqCst);
        WorkerGuard {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Records acquisition of one scheduler claim and returns an RAII
    /// [`ClaimGuard`] that decrements `live_claims` when the claim finishes or
    /// is dropped.
    #[must_use]
    pub(crate) fn enter_claim(&self) -> ClaimGuard {
        self.inner.total_claims.fetch_add(1, Ordering::SeqCst);
        let live = self.inner.live_claims.fetch_add(1, Ordering::SeqCst) + 1;
        self.inner.peak_claims.fetch_max(live, Ordering::SeqCst);
        ClaimGuard {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Returns the number of currently live workers.
    #[must_use]
    pub(crate) fn live_workers(&self) -> usize {
        self.inner.live_workers.load(Ordering::SeqCst)
    }

    /// Returns the peak number of simultaneously live workers observed.
    #[must_use]
    pub(crate) fn peak_workers(&self) -> usize {
        self.inner.peak_workers.load(Ordering::SeqCst)
    }

    /// Returns the total number of worker entries observed.
    #[must_use]
    pub(crate) fn total_workers(&self) -> usize {
        self.inner.total_workers.load(Ordering::SeqCst)
    }

    /// Returns the number of currently live scheduler claims.
    #[must_use]
    pub(crate) fn live_claims(&self) -> usize {
        self.inner.live_claims.load(Ordering::SeqCst)
    }

    /// Returns the total number of scheduler claims observed.
    #[must_use]
    pub(crate) fn total_claims(&self) -> usize {
        self.inner.total_claims.load(Ordering::SeqCst)
    }
}

/// Active per-execution [`ExecutionLifecycleObserver`] slot bound by
/// [`ExecutionLifecycleScope`].
static ACTIVE_LIFECYCLE_OBSERVER: std::sync::RwLock<Option<ExecutionLifecycleObserver>> =
    std::sync::RwLock::new(None);

/// Process-wide async mutex serializing [`ExecutionLifecycleScope`] owners so
/// concurrent tests never observe another execution's workers or claims.
static LIFECYCLE_SCOPE_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Scoped installer binding a fresh [`ExecutionLifecycleObserver`] to one
/// operator execution and clearing the binding on drop.
pub(crate) struct ExecutionLifecycleScope {
    /// Exclusive lock preventing concurrent scopes from overlapping.
    _lock: tokio::sync::MutexGuard<'static, ()>,
    /// Fresh per-execution observer bound while this scope is alive.
    observer: ExecutionLifecycleObserver,
}

impl ExecutionLifecycleScope {
    /// Acquires exclusive ownership of the test lifecycle hook and installs a
    /// fresh zeroed [`ExecutionLifecycleObserver`].
    pub(crate) async fn enter() -> Self {
        let lock = LIFECYCLE_SCOPE_MUTEX.lock().await;
        let observer = ExecutionLifecycleObserver::new();
        if let Ok(mut slot) = ACTIVE_LIFECYCLE_OBSERVER.write() {
            *slot = Some(observer.clone());
        }
        Self {
            _lock: lock,
            observer,
        }
    }

    /// Returns the per-execution [`ExecutionLifecycleObserver`] installed by
    /// this scope.
    #[must_use]
    pub(crate) const fn observer(&self) -> &ExecutionLifecycleObserver {
        &self.observer
    }
}

impl Drop for ExecutionLifecycleScope {
    fn drop(&mut self) {
        if let Ok(mut slot) = ACTIVE_LIFECYCLE_OBSERVER.write() {
            *slot = None;
        }
    }
}

/// Returns a clone of the currently installed per-execution
/// [`ExecutionLifecycleObserver`], if any.
#[must_use]
pub(crate) fn active_execution_lifecycle_observer() -> Option<ExecutionLifecycleObserver> {
    ACTIVE_LIFECYCLE_OBSERVER
        .read()
        .ok()
        .and_then(|slot| slot.clone())
}

/// Complete records indexed by their key image.
pub(crate) type RecordsByKey = std::collections::BTreeMap<Vec<u64>, Vec<u64>>;

/// Sums the first aggregate slot of `records` per complete key image after
/// folding them through [`T1`](crate::engine::t1::T1), its block store, and one
/// partition owner.
///
/// Returns `(stored, owned)`: what the block store held, and what the owner
/// emitted together with each group's complete record.
///
/// # Panics
///
/// Panics if a fold step fails or the owner emits one key image twice.
pub(crate) fn fold_records_through_t1_and_owner(
    desc: &crate::engine::RecordDesc,
    records: &[Vec<u64>],
    pool: &Arc<dyn MemoryPool>,
) -> (std::collections::BTreeMap<Vec<u64>, u64>, RecordsByKey) {
    use crate::engine::block_store::BlockStore;
    use crate::engine::owner::{PartitionInput as _, fold_one_round_with_recovery};
    use crate::engine::region::{GroupKeyKind, OwnerPlan, ResultForm};
    use crate::engine::t1::{MachineFacts, T1, T1Plan};
    use crate::resources::memory::TrackedReservation;

    let key_words = desc.key_words;
    let count_off = desc.slots[0].offset;
    let mut buf = vec![0_u64; 8_192];
    let t1_plan = T1Plan {
        machine: MachineFacts::reference(),
        pinned_partition_bits: Some(3),
        groups: 64,
        ..T1Plan::default()
    };
    let mut t1 = T1::try_open(&mut buf, desc, t1_plan).expect("open T1");
    assert!(!t1.is_bypass(), "T1 folds before it stores");
    let reservation = TrackedReservation::new("fold_test_blocks", pool);
    let mut store = BlockStore::new(8, desc.words(), reservation).expect("block store");
    for record in records {
        t1.writer(None).push(record, &mut store).expect("push");
    }
    t1.finish(&mut store).expect("finish T1");

    let mut stored = std::collections::BTreeMap::new();
    let mut parts = Vec::new();
    for part in 0..8 {
        store
            .visit_partition(part, &mut |words| {
                parts.push(part);
                for rec in words.chunks_exact(desc.words()) {
                    *stored.entry(rec[..key_words].to_vec()).or_insert(0) += rec[count_off];
                }
                Ok(std::ops::ControlFlow::Continue(()))
            })
            .expect("visit partition");
    }
    let plan = OwnerPlan {
        fold: crate::engine::FoldDesc::ordinary(desc.clone()),
        group_key: GroupKeyKind::UnsignedInt,
        groups: 16,
        rows: None,
        pbits: 3,
        result: ResultForm::Runs,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut owned = std::collections::BTreeMap::new();
    fold_one_round_with_recovery("fold_test", &plan, &store, &parts, pool, &cancel, |out| {
        super::distinct_exec::output::visit_owned_output_records(
            &out,
            ResultForm::Runs,
            desc.words(),
            &cancel,
            |rec| {
                let prior = owned.insert(rec[..key_words].to_vec(), rec.to_vec());
                assert!(prior.is_none(), "one record per key image");
                Ok(())
            },
        )
    })
    .expect("owner fold");
    (stored, owned)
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
        let mut h1 = tokio::spawn(async move { s1.get_opts(&p1, GetOptions::default()).await });
        let s2 = Arc::clone(&store);
        let p2 = path.clone();
        let h2 = tokio::spawn(async move { s2.get_opts(&p2, GetOptions::default()).await });

        await_parked(&ready, &mut h1, &release_tx).await;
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

        let (sum, zero_allocs) = count_thread_allocations(|| (0_u64..32).sum::<u64>());
        assert_eq!(sum, 496);
        assert_eq!(zero_allocs, 0);
        let (vec_len, heap_allocs) = count_thread_allocations(|| {
            let mut v = Vec::with_capacity(64);
            v.push(42_u64);
            v.len()
        });
        assert_eq!(vec_len, 1);
        assert!(
            heap_allocs >= 1,
            "count_thread_allocations must observe real heap allocations"
        );
    }

    /// Non-vacuity self-test for [`WorkerAllocScope`] and
    /// [`run_in_worker_hot_loop_scope`]: spawns real worker threads via both
    /// `std::thread::spawn` and `tokio::task::spawn_blocking`, injects a
    /// `Box::new(42_u64)` allocation (wrapped in [`std::hint::black_box`])
    /// inside the worker hot-loop scope, and proves the aggregated counter is
    /// `>= 1` (so an injected worker-thread allocation cannot produce a false
    /// zero). Also verifies that allocations outside a hot-loop scope on
    /// another thread are ignored.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_alloc_scope_observes_injected_worker_thread_allocations() {
        let scope = WorkerAllocScope::enter().await;

        // Allocations outside `run_in_worker_hot_loop_scope` on a worker
        // thread must NOT be attributed to the hot-loop counter.
        let outside = std::thread::spawn(|| {
            let boxed = std::hint::black_box(Box::new(7_u64));
            *boxed
        })
        .join()
        .expect("join outside thread");
        assert_eq!(outside, 7);
        assert_eq!(scope.observed_spans(), 0);
        assert_eq!(scope.observed_allocs(), 0);

        // 1. std::thread::spawn worker entering hot-loop scope with an injected Box allocation.
        let std_val = std::thread::spawn(|| {
            run_in_worker_hot_loop_scope(|| {
                let boxed = std::hint::black_box(Box::new(42_u64));
                *boxed
            })
        })
        .join()
        .expect("join std worker thread");
        assert_eq!(std_val, 42);
        assert_eq!(
            scope.observed_spans(),
            1,
            "expected std::thread worker to record 1 hot-loop span"
        );
        let allocs_after_std = scope.observed_allocs();
        assert!(
            allocs_after_std >= 1,
            "injected Box::new(42u64) on std::thread worker must be observed (got {allocs_after_std})"
        );

        // 2. tokio::task::spawn_blocking worker entering hot-loop scope with an injected Box allocation.
        let blocking_val = tokio::task::spawn_blocking(|| {
            run_in_worker_hot_loop_scope(|| {
                let boxed = std::hint::black_box(Box::new(99_u64));
                *boxed
            })
        })
        .await
        .expect("join spawn_blocking worker");
        assert_eq!(blocking_val, 99);
        assert_eq!(
            scope.observed_spans(),
            2,
            "expected spawn_blocking worker to record a second hot-loop span"
        );
        assert!(
            scope.observed_allocs() > allocs_after_std,
            "injected Box::new(99u64) on spawn_blocking worker must increment aggregated allocs"
        );

        // 3. Zero-alloc hot-loop work on a worker thread increments spans without incrementing allocs.
        let allocs_before_zero = scope.observed_allocs();
        let sum = tokio::task::spawn_blocking(|| {
            run_in_worker_hot_loop_scope(|| (0_u64..32).sum::<u64>())
        })
        .await
        .expect("join zero-alloc worker");
        assert_eq!(sum, 496);
        assert_eq!(scope.observed_spans(), 3);
        assert_eq!(
            scope.observed_allocs(),
            allocs_before_zero,
            "zero-alloc worker hot-loop work must not increment aggregated allocs"
        );
        drop(scope);

        // 4. Scoped WorkerSpanScope observes cross-thread spans independently without a global allocator.
        let span_scope = super::super::WorkerSpanScope::enter().await;
        assert_eq!(span_scope.observed_spans(), 0);
        let span_sum = tokio::task::spawn_blocking(|| {
            super::super::worker_span::run_in_worker_hot_loop_scope(|| (0_u64..16).sum::<u64>())
        })
        .await
        .expect("join span worker");
        assert_eq!(span_sum, 120);
        assert_eq!(span_scope.observed_spans(), 1);
        span_scope.reset();
        assert_eq!(span_scope.observed_spans(), 0);
    }
}
