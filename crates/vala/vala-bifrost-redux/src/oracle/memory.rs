//! Shared DataFusion memory-pool reservation, growth-estimation, cancellation,
//! and retained-batch streaming owners for `oracle/`.
//!
//! All fused and Vortex-engine operators reserve scratch, hash-table,
//! accumulator, Top-K, and retained output-batch bytes through
//! [`TrackedReservation`] (also re-exported as `FusedReservation` under
//! `oracle/fused/memory.rs`). Positive memory growth is always admitted
//! immediately against the query's [`MemoryPool`] before allocation/mutation so
//! tight memory limits fail cleanly with [`DataFusionError::ResourcesExhausted`],
//! while shrinking is batched at [`MEMORY_SYNC_GRANULARITY`] to avoid pool lock
//! contention in steady-state hot loops. Dropping any reservation immediately
//! settles all governed bytes back to zero.

use std::collections::VecDeque;
use std::fmt::{self, Debug, Formatter};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use arrow::array::RecordBatch;
use arrow::datatypes::SchemaRef;
use datafusion::error::Result as DataFusionResult;
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
use datafusion::physical_plan::RecordBatchStream;
use futures_util::Stream;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// Sync granularity (`1 MiB`) used for batched shrink updates so hot loops
/// avoid global pool lock contention while positive growth is always admitted
/// immediately.
pub(crate) const MEMORY_SYNC_GRANULARITY: usize = 1024 * 1024;

/// Computes the exact heap byte allocation of DataFusion's
/// `FlatTagTable<u32>::with_capacity(expected_groups)`:
/// `5 * expected_groups.saturating_mul(4).div_ceil(3).max(16).next_power_of_two() + 16`,
/// or `0` when `expected_groups == 0`.
///
/// DataFusion's `FlatTagTable<u32>` sizes its bucket count to
/// `buckets = max(16, ceil(4 * expected_groups / 3)).next_power_of_two()`,
/// allocating `buckets + 16` control bytes (`u8`) and `buckets` slot indices
/// (`u32`), totaling `5 * buckets + 16` bytes.
#[inline]
#[must_use]
pub(crate) const fn estimate_flat_tag_table_bytes(expected_groups: usize) -> usize {
    const GROUP_WIDTH: usize = 16;
    const BYTES_PER_SLOT: usize = size_of::<u8>() + size_of::<u32>();
    if expected_groups == 0 {
        return 0;
    }
    let scaled = expected_groups.saturating_mul(4).div_ceil(3);
    let min_buckets = if scaled < GROUP_WIDTH {
        GROUP_WIDTH
    } else {
        scaled
    };
    let buckets = match min_buckets.checked_next_power_of_two() {
        Some(b) => b,
        None => usize::MAX / BYTES_PER_SLOT,
    };
    buckets
        .saturating_mul(BYTES_PER_SLOT)
        .saturating_add(GROUP_WIDTH)
}

/// Computes the peak additional heap bytes [`FlatTagTable<u32>`] will allocate
/// if one more entry is inserted and triggers its 75% (`cap - cap / 4`)
/// load-factor resize (`allocation_size = cap * 5 + 16`), or `0` if no resize
/// will occur.
///
/// During `FlatTagTable::grow`, the new control+slot allocation (`next_bytes`)
/// is allocated while the old allocation remains live, so callers must admit
/// the full `next_bytes` peak before insertion and reconcile after the old
/// allocation is dropped.
#[inline]
#[must_use]
pub(crate) fn flat_tag_table_next_growth_peak(table: &FlatTagTable<u32>) -> usize {
    const GROUP_WIDTH: usize = 16;
    const BYTES_PER_SLOT: usize = size_of::<u8>() + size_of::<u32>();
    let cur_bytes = table.allocation_size();
    let cap = cur_bytes.saturating_sub(GROUP_WIDTH) / BYTES_PER_SLOT;
    let growth_limit = cap.saturating_sub(cap >> 2);
    if cap == 0 || table.len() >= growth_limit {
        let next_cap = cap.saturating_mul(2).max(GROUP_WIDTH);
        next_cap
            .saturating_mul(BYTES_PER_SLOT)
            .saturating_add(GROUP_WIDTH)
    } else {
        0
    }
}

/// Computes the additional heap bytes required if `add` elements are pushed
/// into `vec`, independently of any sibling vectors, or `0` if existing
/// capacity suffices.
#[inline]
#[must_use]
pub(crate) fn vec_growth_bytes_for<T>(vec: &Vec<T>, add: usize) -> usize {
    if add == 0 {
        return 0;
    }
    let needed = vec.len().saturating_add(add);
    if needed <= vec.capacity() {
        return 0;
    }
    let min_cap = if size_of::<T>() == 1 {
        8
    } else if size_of::<T>() <= 1_024 {
        4
    } else {
        1
    };
    let next_cap = vec.capacity().saturating_mul(2).max(min_cap).max(needed);
    next_cap
        .saturating_sub(vec.capacity())
        .saturating_mul(size_of::<T>())
}

/// RAII cancellation guard that cancels a child [`CancellationToken`] on drop
/// when a stream or task is aborted early.
///
/// Every operator attaches this guard to its child worker token so dropping an
/// active stream immediately stops in-flight workers without relying on an
/// external parent token.
pub(crate) struct CancelOnDropGuard(pub(crate) CancellationToken);

impl Drop for CancelOnDropGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Aborts every remaining task in `join_set` and drains their handles so all
/// worker-owned [`TrackedReservation`]s drop before returning to the caller.
pub(crate) async fn abort_and_drain_join_set<T: 'static>(join_set: &mut JoinSet<T>) {
    join_set.abort_all();
    while join_set.join_next().await.is_some() {}
}

/// Query-owned DataFusion memory-pool reservation tracking scratch, hash-table,
/// accumulator, and retained output bytes for one Oracle operator execution.
///
/// Positive growth above [`Self::reserved`] is admitted immediately against the
/// pool; shrinking is batched at [`MEMORY_SYNC_GRANULARITY`] unless exact
/// reconciliation is requested via [`Self::sync_exact`]. Dropping releases all
/// governed bytes automatically.
pub(crate) struct TrackedReservation {
    /// Underlying DataFusion pool reservation released automatically on drop.
    reservation: MemoryReservation,
    /// Bytes currently reserved against [`Self::reservation`].
    reserved: usize,
}

impl TrackedReservation {
    /// Registers a new zero-byte reservation named `name` against `pool`.
    #[must_use]
    pub(crate) fn new(name: impl Into<String>, pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            reservation: MemoryConsumer::new(name.into()).register(pool),
            reserved: 0,
        }
    }

    /// Returns the number of bytes currently reserved against the pool.
    #[inline]
    #[must_use]
    pub(crate) const fn reserved(&self) -> usize {
        self.reserved
    }

    /// Alias for [`Self::reserved`] returning the number of bytes currently
    /// reserved against the pool.
    #[inline]
    #[must_use]
    pub(crate) const fn reserved_bytes(&self) -> usize {
        self.reserved
    }

    /// Admits any positive growth above [`Self::reserved`] immediately against
    /// the memory pool, and shrinks when freed bytes reach
    /// [`MEMORY_SYNC_GRANULARITY`].
    ///
    /// Positive growth is never deferred so retained operator state cannot
    /// exceed admitted memory before reconciliation.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the query memory pool cannot admit the growth delta.
    pub(crate) fn sync(&mut self, current_bytes: usize) -> DataFusionResult<()> {
        if current_bytes > self.reserved {
            let delta = current_bytes - self.reserved;
            self.reservation.try_grow(delta)?;
            self.reserved = current_bytes;
        } else if self.reserved - current_bytes >= MEMORY_SYNC_GRANULARITY {
            let delta = self.reserved - current_bytes;
            self.reservation.shrink(delta);
            self.reserved = current_bytes;
        }
        Ok(())
    }

    /// Forces an exact sync to `current_bytes` (used at stage boundaries,
    /// initial scratch reservations, and cleanup).
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the query memory pool cannot admit `current_bytes`.
    pub(crate) fn sync_exact(&mut self, current_bytes: usize) -> DataFusionResult<()> {
        if current_bytes > self.reserved {
            self.reservation.try_grow(current_bytes - self.reserved)?;
            self.reserved = current_bytes;
        } else if current_bytes < self.reserved {
            self.reservation.shrink(self.reserved - current_bytes);
            self.reserved = current_bytes;
        }
        Ok(())
    }

    /// Pre-admits growth so at least `needed_bytes` are reserved without
    /// shrinking existing headroom when `needed_bytes <= self.reserved`.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the query memory pool cannot admit the growth delta.
    pub(crate) fn try_grow_to(&mut self, needed_bytes: usize) -> DataFusionResult<()> {
        if needed_bytes > self.reserved {
            self.reservation.try_grow(needed_bytes - self.reserved)?;
            self.reserved = needed_bytes;
        }
        Ok(())
    }

    /// Shrinks up to `bytes` from this reservation, returning the actual number
    /// of bytes shrunk.
    pub(crate) fn shrink_up_to(&mut self, bytes: usize) -> usize {
        let delta = self.reserved.min(bytes);
        if delta > 0 {
            self.reservation.shrink(delta);
            self.reserved -= delta;
        }
        delta
    }
}

/// Thread-safe holder for ingest worker [`TrackedReservation`]s that shrinks
/// incrementally as output-partition merging drains and drops ingest chunks.
///
/// If the internal mutex is ever poisoned, release methods conservatively leave
/// charges intact until the pool drops rather than under-accounting.
pub(crate) struct IngestReservationPool {
    /// Per-worker ingest reservations awaiting release.
    reservations: Mutex<Vec<TrackedReservation>>,
}

impl IngestReservationPool {
    /// Creates a new [`IngestReservationPool`] owning all workers' ingest
    /// reservations.
    #[must_use]
    pub(crate) fn new(reservations: Vec<TrackedReservation>) -> Self {
        Self {
            reservations: Mutex::new(reservations),
        }
    }

    /// Releases up to `bytes` from the remaining ingest reservations as the
    /// merge stage stream-frees drained worker chunks.
    pub(crate) fn release(&self, mut bytes: usize) {
        if bytes == 0 {
            return;
        }
        if let Ok(mut guard) = self.reservations.lock() {
            for res in guard.iter_mut() {
                if bytes == 0 {
                    break;
                }
                bytes -= res.shrink_up_to(bytes);
            }
        }
    }

    /// Shrinks excess reserved bytes down to `target_bytes` while keeping at
    /// least `target_bytes` continuously charged with zero release/reacquire gap.
    pub(crate) fn shrink_to(&self, target_bytes: usize) {
        if let Ok(mut guard) = self.reservations.lock() {
            let total: usize = guard.iter().map(TrackedReservation::reserved_bytes).sum();
            let mut excess = total.saturating_sub(target_bytes);
            for res in guard.iter_mut() {
                if excess == 0 {
                    break;
                }
                excess -= res.shrink_up_to(excess);
            }
        }
    }

    /// Appends a live [`TrackedReservation`] into this pool so handoff buffers
    /// remain continuously governed until consumed by merge partitions.
    pub(crate) fn push_reservation(&self, res: TrackedReservation) {
        if res.reserved_bytes() == 0 {
            return;
        }
        if let Ok(mut guard) = self.reservations.lock() {
            guard.push(res);
        }
    }
}

/// Borrowed reservation provenance for radix repartitioning.
///
/// Distinguishes releasing drained ingest chunks against
/// [`IngestReservationPool`] from subtracting local retained bytes from
/// [`Self::base_bytes`] when repartitioning merge-owned sub-buckets.
pub(crate) struct ScatterAccounting<'a> {
    /// Live merge-stage reservation receiving bucket growth/shrink syncs.
    pub(crate) tracked: &'a mut TrackedReservation,
    /// Retained local bytes held outside the destination buckets being built.
    pub(crate) base_bytes: usize,
    /// Optional ingest reservation pool drained as ingest chunks are freed.
    pub(crate) ingest_res: Option<&'a IngestReservationPool>,
}

impl ScatterAccounting<'_> {
    /// Accounts for `freed` bytes from a drained input chunk by either releasing
    /// from [`Self::ingest_res`] or subtracting from [`Self::base_bytes`].
    #[inline]
    pub(crate) fn release_drained(&mut self, freed: usize) {
        if let Some(ingest) = self.ingest_res {
            ingest.release(freed);
        } else {
            self.base_bytes = self.base_bytes.saturating_sub(freed);
        }
    }

    /// Syncs `self.base_bytes + active_bytes` against [`Self::tracked`].
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    pub(crate) fn sync_with(&mut self, active_bytes: usize) -> DataFusionResult<()> {
        self.tracked
            .sync(self.base_bytes.saturating_add(active_bytes))
    }

    /// Forces an exact sync of `self.base_bytes + active_bytes` against
    /// [`Self::tracked`].
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    pub(crate) fn sync_exact_with(&mut self, active_bytes: usize) -> DataFusionResult<()> {
        self.tracked
            .sync_exact(self.base_bytes.saturating_add(active_bytes))
    }

    /// Pre-admits growth so at least `self.base_bytes + needed_active_bytes`
    /// are reserved against [`Self::tracked`] before mutating scatter buffers.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    pub(crate) fn try_grow_with(&mut self, needed_active_bytes: usize) -> DataFusionResult<()> {
        self.tracked
            .try_grow_to(self.base_bytes.saturating_add(needed_active_bytes))
    }
}

/// Emitted output [`RecordBatch`]es paired with the query-owned
/// [`TrackedReservation`]s keeping their bytes charged while buffered or yielded.
///
/// Each yielded batch's byte charge stays live until the next [`Self::pop_next`]
/// poll (when the previously yielded batch's bytes are released), stream EOF
/// (`None`), or `drop`.
pub(crate) struct RetainedBatches {
    /// Unemitted output batches queued for stream emission.
    batches: VecDeque<RecordBatch>,
    /// Query-owned memory reservations backing [`Self::batches`] and the most
    /// recently yielded batch.
    reservations: VecDeque<TrackedReservation>,
    /// Byte size of the previously yielded batch, released on the next
    /// [`Self::pop_next`] call (or on stream completion / drop).
    pending_release_bytes: usize,
}

impl Debug for RetainedBatches {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let reserved: usize = self
            .reservations
            .iter()
            .map(TrackedReservation::reserved)
            .sum();
        f.debug_struct("RetainedBatches")
            .field("batches", &self.batches.len())
            .field("reserved_bytes", &reserved)
            .field("pending_release_bytes", &self.pending_release_bytes)
            .finish()
    }
}

impl RetainedBatches {
    /// Constructs a single empty [`RecordBatch`] queue with zero reserved bytes.
    #[must_use]
    pub(crate) fn empty(schema: SchemaRef) -> Self {
        let mut batches = VecDeque::with_capacity(1);
        batches.push_back(RecordBatch::new_empty(schema));
        Self {
            batches,
            reservations: VecDeque::new(),
            pending_release_bytes: 0,
        }
    }

    /// Wraps a single pre-admitted [`RecordBatch`] and its
    /// [`TrackedReservation`].
    #[must_use]
    pub(crate) fn single(batch: RecordBatch, reservation: TrackedReservation) -> Self {
        Self::single_optional(batch, Some(reservation))
    }

    /// Wraps a single [`RecordBatch`] and an optional [`TrackedReservation`].
    #[must_use]
    pub(crate) fn single_optional(
        batch: RecordBatch,
        reservation: Option<TrackedReservation>,
    ) -> Self {
        let mut batches = VecDeque::with_capacity(1);
        batches.push_back(batch);
        let mut reservations = VecDeque::with_capacity(1);
        if let Some(res) = reservation
            && res.reserved() > 0
        {
            reservations.push_back(res);
        }
        Self {
            batches,
            reservations,
            pending_release_bytes: 0,
        }
    }

    /// Wraps multiple pre-admitted [`RecordBatch`]es and their backing
    /// [`TrackedReservation`]s.
    #[must_use]
    pub(crate) fn from_parts(
        batches: Vec<RecordBatch>,
        reservations: Vec<TrackedReservation>,
    ) -> Self {
        Self {
            batches: VecDeque::from(batches),
            reservations: reservations
                .into_iter()
                .filter(|r| r.reserved() > 0)
                .collect(),
            pending_release_bytes: 0,
        }
    }

    /// Returns the total number of rows across all queued batches.
    #[must_use]
    pub(crate) fn total_rows(&self) -> usize {
        self.batches.iter().map(RecordBatch::num_rows).sum()
    }

    /// Releases `to_release` bytes from the front of [`Self::reservations`].
    fn release_bytes(&mut self, mut to_release: usize) {
        while to_release > 0 {
            let Some(front) = self.reservations.front_mut() else {
                break;
            };
            let cur = front.reserved();
            if to_release >= cur {
                to_release -= cur;
                let _ = self.reservations.pop_front();
            } else {
                let _ = front.sync_exact(cur - to_release);
                to_release = 0;
            }
        }
    }

    /// Releases the previously yielded batch's reservation (if any), then pops
    /// the next batch while retaining its reservation until the subsequent poll,
    /// stream completion (`None`), or drop.
    pub(crate) fn pop_next(&mut self) -> Option<RecordBatch> {
        let prev_release = std::mem::take(&mut self.pending_release_bytes);
        if prev_release > 0 {
            self.release_bytes(prev_release);
        }
        let Some(batch) = self.batches.pop_front() else {
            self.reservations.clear();
            return None;
        };
        self.pending_release_bytes = batch.get_array_memory_size();
        Some(batch)
    }

    /// Consumes the retained batches into a plain `Vec<RecordBatch>` for tests,
    /// releasing all backing reservations.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn into_batches(self) -> Vec<RecordBatch> {
        self.batches.into_iter().collect()
    }
}

/// Internal state machine for [`RetainedBatchStream`].
enum RetainedBatchStreamState {
    /// Producer future has not yet completed.
    Pending(Pin<Box<dyn Future<Output = DataFusionResult<RetainedBatches>> + Send>>),
    /// Producer completed; yielding retained batches while keeping each yielded
    /// batch's [`TrackedReservation`] live until the next poll, EOF, or drop.
    Streaming(RetainedBatches),
    /// Terminal state after EOF or error emission.
    Done,
}

/// Shared [`RecordBatchStream`] for Oracle operators that guarantees by
/// construction that every yielded [`RecordBatch`]'s [`TrackedReservation`]
/// stays live across `Some(Ok(batch))` until the next stream poll, EOF (`None`),
/// or `drop(stream)`.
pub(crate) struct RetainedBatchStream {
    /// Output schema reported by [`RecordBatchStream::schema`].
    schema: SchemaRef,
    /// Current stream phase.
    state: RetainedBatchStreamState,
}

impl RetainedBatchStream {
    /// Creates a [`RetainedBatchStream`] driven by an async producer future
    /// yielding [`RetainedBatches`].
    #[must_use]
    pub(crate) fn new<F>(schema: SchemaRef, fut: F) -> Self
    where
        F: Future<Output = DataFusionResult<RetainedBatches>> + Send + 'static,
    {
        Self {
            schema,
            state: RetainedBatchStreamState::Pending(Box::pin(fut)),
        }
    }

    /// Creates a [`RetainedBatchStream`] from an async producer future yielding
    /// a single `(RecordBatch, TrackedReservation)`.
    #[must_use]
    pub(crate) fn from_single<F>(schema: SchemaRef, fut: F) -> Self
    where
        F: Future<Output = DataFusionResult<(RecordBatch, TrackedReservation)>> + Send + 'static,
    {
        Self::new(schema, async move {
            let (batch, reservation) = fut.await?;
            Ok(RetainedBatches::single(batch, reservation))
        })
    }

    /// Creates a [`RetainedBatchStream`] from an async producer future yielding
    /// a single `(RecordBatch, Option<TrackedReservation>)`.
    #[must_use]
    pub(crate) fn from_single_optional<F>(schema: SchemaRef, fut: F) -> Self
    where
        F: Future<Output = DataFusionResult<(RecordBatch, Option<TrackedReservation>)>>
            + Send
            + 'static,
    {
        Self::new(schema, async move {
            let (batch, reservation) = fut.await?;
            Ok(RetainedBatches::single_optional(batch, reservation))
        })
    }

    /// Creates a [`RetainedBatchStream`] that yields one empty [`RecordBatch`]
    /// for `schema` with zero reserved bytes.
    #[must_use]
    pub(crate) fn empty(schema: SchemaRef) -> Self {
        let retained = RetainedBatches::empty(Arc::clone(&schema));
        Self {
            schema,
            state: RetainedBatchStreamState::Streaming(retained),
        }
    }
}

impl Stream for RetainedBatchStream {
    type Item = DataFusionResult<RecordBatch>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            match &mut this.state {
                RetainedBatchStreamState::Pending(fut) => match fut.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(retained)) => {
                        this.state = RetainedBatchStreamState::Streaming(retained);
                    }
                    Poll::Ready(Err(err)) => {
                        this.state = RetainedBatchStreamState::Done;
                        return Poll::Ready(Some(Err(err)));
                    }
                },
                RetainedBatchStreamState::Streaming(retained) => {
                    return if let Some(batch) = retained.pop_next() {
                        Poll::Ready(Some(Ok(batch)))
                    } else {
                        this.state = RetainedBatchStreamState::Done;
                        Poll::Ready(None)
                    };
                }
                RetainedBatchStreamState::Done => return Poll::Ready(None),
            }
        }
    }
}

impl RecordBatchStream for RetainedBatchStream {
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{Int64Array, RecordBatch};
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
    use futures_util::StreamExt as _;

    use super::{
        MEMORY_SYNC_GRANULARITY, RetainedBatchStream, RetainedBatches, TrackedReservation,
        estimate_flat_tag_table_bytes,
    };

    /// Verifies [`estimate_flat_tag_table_bytes`] matches
    /// `FlatTagTable::<u32>::with_capacity(n).allocation_size()` across boundary
    /// capacities including `0`.
    #[test]
    fn estimate_flat_tag_table_bytes_matches_flat_tag_table_exactly() {
        for n in [
            0, 1, 11, 12, 13, 15, 16, 24, 25, 48, 49, 96, 97, 192, 193, 1_000, 16_384, 65_536,
        ] {
            let expected = FlatTagTable::<u32>::with_capacity(n).allocation_size();
            assert_eq!(
                estimate_flat_tag_table_bytes(n),
                expected,
                "estimate_flat_tag_table_bytes({n}) must equal FlatTagTable::with_capacity({n}).allocation_size()"
            );
        }
    }

    /// Verifies [`TrackedReservation::sync`] admits positive deltas strictly
    /// smaller than [`MEMORY_SYNC_GRANULARITY`] (`1 MiB`) immediately against
    /// the pool without deferral, rejects over-limit sub-1-MiB growth with
    /// `ResourcesExhausted`, batches shrinking until `>= 1 MiB`, and reconciles
    /// exactly on [`TrackedReservation::sync_exact`] and drop.
    #[test]
    fn tracked_reservation_admits_sub_1mib_positive_deltas_immediately() {
        let limit = 1024;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
        let mut res = TrackedReservation::new("sub_mib_test", &pool);

        // Initial small allocation (< 1 MiB).
        res.sync(256).expect("admit initial 256 B");
        assert_eq!(res.reserved(), 256);
        assert_eq!(pool.reserved(), 256);

        // Second small positive delta (< 1 MiB) MUST be admitted immediately.
        res.sync(256 + 512).expect("admit +512 B immediately");
        assert_eq!(res.reserved(), 768);
        assert_eq!(pool.reserved(), 768);

        // Sub-1-MiB positive delta exceeding pool limit MUST fail immediately.
        let err = res
            .sync(768 + 512)
            .expect_err("sub-1-MiB growth above limit must fail immediately");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(res.reserved(), 768);
        assert_eq!(pool.reserved(), 768);

        // Small shrink (< 1 MiB) is batched; sync_exact reconciles immediately.
        res.sync(512).expect("small shrink is batched");
        assert_eq!(res.reserved(), 768);
        assert_eq!(pool.reserved(), 768);
        res.sync_exact(512).expect("exact shrink reconciles");
        assert_eq!(res.reserved(), 512);
        assert_eq!(pool.reserved(), 512);

        drop(res);
        assert_eq!(pool.reserved(), 0);

        // Verify batched shrink triggers once freed bytes reach MEMORY_SYNC_GRANULARITY.
        let big_pool: Arc<dyn MemoryPool> =
            Arc::new(GreedyMemoryPool::new(4 * MEMORY_SYNC_GRANULARITY));
        let mut big = TrackedReservation::new("batched_shrink", &big_pool);
        big.sync(2 * MEMORY_SYNC_GRANULARITY).expect("admit 2 MiB");
        assert_eq!(big_pool.reserved(), 2 * MEMORY_SYNC_GRANULARITY);
        big.sync(MEMORY_SYNC_GRANULARITY)
            .expect("shrink by 1 MiB triggers pool release");
        assert_eq!(big.reserved(), MEMORY_SYNC_GRANULARITY);
        assert_eq!(big_pool.reserved(), MEMORY_SYNC_GRANULARITY);
        drop(big);
        assert_eq!(big_pool.reserved(), 0);
    }

    /// Verifies [`RetainedBatchStream`] keeps each yielded batch's
    /// [`TrackedReservation`] live across `Some(Ok(batch))`, releases previous
    /// batch bytes on the next poll, and settles to `0` on EOF or early drop.
    #[tokio::test]
    async fn retained_batch_stream_holds_reservation_until_next_poll_eof_or_drop() {
        let schema = Arc::new(Schema::new(vec![Field::new("x", DataType::Int64, false)]));
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));

        let b1 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![1_i64; 128]))],
        )
        .expect("batch 1");
        let b2 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![2_i64; 256]))],
        )
        .expect("batch 2");
        let sz1 = b1.get_array_memory_size();
        let sz2 = b2.get_array_memory_size();

        let mut r1 = TrackedReservation::new("b1", &pool);
        r1.sync_exact(sz1).expect("reserve b1");
        let mut r2 = TrackedReservation::new("b2", &pool);
        r2.sync_exact(sz2).expect("reserve b2");

        let mut stream = RetainedBatchStream::new(Arc::clone(&schema), async move {
            Ok(RetainedBatches::from_parts(vec![b1, b2], vec![r1, r2]))
        });

        // Poll 1: b1 yielded; both b1 and b2 remain reserved.
        let out1 = stream.next().await.expect("batch 1").expect("batch 1 ok");
        assert_eq!(out1.num_rows(), 128);
        assert_eq!(pool.reserved(), sz1 + sz2);

        // Poll 2: b1 released, b2 yielded and still reserved.
        let out2 = stream.next().await.expect("batch 2").expect("batch 2 ok");
        assert_eq!(out2.num_rows(), 256);
        assert_eq!(pool.reserved(), sz2);

        // Poll 3 (EOF): b2 released, pool settled to 0.
        assert!(stream.next().await.is_none());
        assert_eq!(pool.reserved(), 0);

        // Early drop after single-batch yield immediately settles to 0.
        let b3 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![3_i64; 64]))],
        )
        .expect("batch 3");
        let sz3 = b3.get_array_memory_size();
        let mut r3 = TrackedReservation::new("b3", &pool);
        r3.sync_exact(sz3).expect("reserve b3");

        let mut single_stream =
            RetainedBatchStream::from_single(Arc::clone(&schema), async move { Ok((b3, r3)) });
        let out3 = single_stream
            .next()
            .await
            .expect("batch 3")
            .expect("batch 3 ok");
        assert_eq!(out3.num_rows(), 64);
        assert_eq!(pool.reserved(), sz3);
        drop(single_stream);
        assert_eq!(pool.reserved(), 0);
    }
}
