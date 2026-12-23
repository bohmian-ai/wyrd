//! Query-owned DataFusion memory-pool reservation helpers for `oracle/fused/`,
//! delegated to the single canonical owner in [`crate::resources::memory`],
//! plus in-flight [`object_store::ObjectStore`] read settlement for aborted
//! Vortex background I/O tasks.

use std::fmt;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::stream::BoxStream;
use object_store::path::Path as ObjectPath;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult,
};
use tokio::sync::Notify;

pub(crate) use crate::resources::memory::{
    CancelOnDropGuard, RetainedBatchStream, RetainedBatches,
    TrackedReservation as FusedReservation, abort_and_drain_join_set,
    estimate_flat_tag_table_bytes,
};

/// Tracks live [`ObjectStore`] read futures spawned on behalf of one operator
/// invocation so error/cancellation teardown awaits detached Vortex I/O unwind
/// before returning to the caller.
pub(crate) struct InFlightReadTracker {
    /// Count of live underlying [`ObjectStore`] read futures.
    in_flight: AtomicUsize,
    /// Signalled whenever [`Self::in_flight`] transitions from `1` to `0`.
    notify: Notify,
}

impl InFlightReadTracker {
    /// Creates an idle read tracker with zero in-flight reads.
    #[must_use]
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            in_flight: AtomicUsize::new(0),
            notify: Notify::new(),
        })
    }

    /// Registers one in-flight read and returns its RAII release guard.
    fn enter(self: &Arc<Self>) -> InFlightReadGuard {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        InFlightReadGuard {
            tracker: Arc::clone(self),
        }
    }

    /// Waits without sleeping or polling until every tracked read future has
    /// completed or finished dropping after cancellation/abort.
    pub(crate) async fn wait_idle(&self) {
        loop {
            if self.in_flight.load(Ordering::SeqCst) == 0 {
                return;
            }
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.in_flight.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }
}

/// Decrements [`InFlightReadTracker::in_flight`] strictly after the inner read
/// future has dropped.
struct InFlightReadGuard {
    tracker: Arc<InFlightReadTracker>,
}

impl Drop for InFlightReadGuard {
    fn drop(&mut self) {
        if self.tracker.in_flight.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.tracker.notify.notify_waiters();
        }
    }
}

/// Transparent [`ObjectStore`] wrapper pairing every read call with an
/// [`InFlightReadTracker`] guard while preserving the inner store's `Display`
/// identity (required by `is_local_filesystem_store`).
pub(crate) struct TrackedReadStore {
    inner: Arc<dyn ObjectStore>,
    tracker: Arc<InFlightReadTracker>,
}

impl TrackedReadStore {
    /// Wraps `inner` and returns both the tracked store and its settlement
    /// tracker.
    #[must_use]
    pub(crate) fn wrap(
        inner: Arc<dyn ObjectStore>,
    ) -> (Arc<dyn ObjectStore>, Arc<InFlightReadTracker>) {
        let tracker = InFlightReadTracker::new();
        let store: Arc<dyn ObjectStore> = Arc::new(Self {
            inner,
            tracker: Arc::clone(&tracker),
        });
        (store, tracker)
    }
}

impl fmt::Debug for TrackedReadStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt(f)
    }
}

impl fmt::Display for TrackedReadStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.inner)
    }
}

#[async_trait]
impl ObjectStore for TrackedReadStore {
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
        // `_guard` is declared before the awaited read future, so Rust drops
        // the inner future (and its underlying guards) strictly before `_guard`
        // signals idle settlement.
        let _guard = self.tracker.enter();
        self.inner.get_opts(location, options).await
    }

    async fn get_ranges(
        &self,
        location: &ObjectPath,
        ranges: &[Range<u64>],
    ) -> object_store::Result<Vec<Bytes>> {
        let _guard = self.tracker.enter();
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
