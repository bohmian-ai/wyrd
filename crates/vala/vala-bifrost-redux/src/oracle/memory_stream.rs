//! Retained-batch [`RecordBatchStream`] keeping every yielded batch's
//! [`TrackedReservation`] live until the next poll, EOF, or stream drop.

use std::collections::VecDeque;
use std::fmt::{self, Debug, Formatter};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use arrow::array::RecordBatch;
use arrow::datatypes::SchemaRef;
use datafusion::error::Result as DataFusionResult;
use datafusion::physical_plan::RecordBatchStream;
use futures_util::Stream;

use datafusion::error::DataFusionError;
#[cfg(any(test, feature = "test-support"))]
use datafusion::execution::memory_pool::MemoryLimit;
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
use std::sync::Mutex;
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::MergePhaseGrant;

/// Backing authority for a [`TrackedReservation`]: either a direct DataFusion
/// [`MemoryReservation`] against the query pool or a slice charged against a
/// live phase-owned [`MergePhaseGrant`] without double-charging the pool.
enum ReservationBacking {
    /// Direct DataFusion pool reservation released automatically on drop.
    Pool(MemoryReservation),
    /// Live phase-owned merge grant charged via
    /// [`MergePhaseGrant::try_charge_within_grant`] and released on drop via
    /// [`MergePhaseGrant::release_within_grant`].
    Grant(Arc<MergePhaseGrant>),
}

/// Query-owned DataFusion memory-pool reservation tracking scratch, hash-table,
/// accumulator, and retained output bytes for one Oracle operator execution.
///
/// Positive growth above [`Self::reserved`] is admitted immediately against the
/// backing pool or live [`MergePhaseGrant`]; shrinking reconciles immediately
/// at ownership boundaries. Dropping releases all governed bytes automatically.
pub struct TrackedReservation {
    /// Underlying pool or phase-grant backing released automatically on drop.
    backing: ReservationBacking,
    /// Bytes currently reserved against [`Self::backing`].
    reserved: usize,
}

impl Drop for TrackedReservation {
    fn drop(&mut self) {
        if let ReservationBacking::Grant(grant) = &self.backing
            && self.reserved > 0
        {
            grant.release_within_grant(self.reserved);
            self.reserved = 0;
        }
    }
}

impl TrackedReservation {
    /// Registers a new zero-byte reservation named `name` against `pool`.
    #[must_use]
    pub fn new(name: impl Into<String>, pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            backing: ReservationBacking::Pool(MemoryConsumer::new(name.into()).register(pool)),
            reserved: 0,
        }
    }

    /// Creates a new zero-byte working-set reservation charged against a live
    /// [`MergePhaseGrant`] without double-charging the underlying
    /// [`MemoryPool`].
    ///
    /// Dropping this reservation returns its charged bytes to `grant` so
    /// sibling or subsequent owners in the same merge phase can reuse them.
    #[must_use]
    pub(crate) fn within_grant(grant: Arc<MergePhaseGrant>) -> Self {
        Self {
            backing: ReservationBacking::Grant(grant),
            reserved: 0,
        }
    }

    /// Creates a working-set reservation charged against `grant` when present,
    /// or directly against `pool` under `name` otherwise.
    #[must_use]
    pub(crate) fn for_merge_work(
        name: impl Into<String>,
        pool: &Arc<dyn MemoryPool>,
        grant: Option<&Arc<MergePhaseGrant>>,
    ) -> Self {
        match grant {
            Some(g) => Self::within_grant(Arc::clone(g)),
            None => Self::new(name, pool),
        }
    }

    /// Creates a new zero-byte child reservation backed by the same pool or
    /// merge phase grant as `self`.
    #[must_use]
    pub(crate) fn new_empty(&self) -> Self {
        let backing = match &self.backing {
            ReservationBacking::Pool(res) => ReservationBacking::Pool(res.new_empty()),
            ReservationBacking::Grant(grant) => ReservationBacking::Grant(Arc::clone(grant)),
        };
        Self {
            backing,
            reserved: 0,
        }
    }

    /// Grows [`Self::reserved`] by `additional` bytes against the backing pool
    /// or phase grant.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the backing pool or phase grant cannot admit `additional`.
    pub(crate) fn try_grow(&mut self, additional: usize) -> DataFusionResult<()> {
        if additional == 0 {
            return Ok(());
        }
        let target = self.reserved.checked_add(additional).ok_or_else(|| {
            datafusion::error::DataFusionError::ResourcesExhausted(
                "memory reservation byte count overflowed".to_owned(),
            )
        })?;
        self.sync(target)
    }

    /// Transfers an admitted allocation to a new owner without returning any
    /// credits to the pool or phase grant between owners.
    ///
    /// # Panics
    /// Panics if the allocation exceeds the source reservation.
    pub(crate) fn split(&mut self, bytes: usize) -> Self {
        assert!(
            bytes <= self.reserved,
            "leaf backing must already be admitted"
        );
        let backing = match &self.backing {
            ReservationBacking::Pool(res) => ReservationBacking::Pool(res.split(bytes)),
            ReservationBacking::Grant(grant) => ReservationBacking::Grant(Arc::clone(grant)),
        };
        self.reserved -= bytes;
        Self {
            backing,
            reserved: bytes,
        }
    }

    /// Moves live output from a phase grant to the query pool. The old
    /// backing stays charged through admission, including on refusal.
    ///
    /// # Errors
    /// Returns pool exhaustion without changing the working reservation.
    pub(crate) fn transfer_retained_groups(
        &mut self,
        out_bytes: usize,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<()> {
        if matches!(self.backing, ReservationBacking::Pool(_)) {
            return self.sync_exact(out_bytes);
        }
        let mut retained = Self::new("FusedDistinct::merge_partition_retained", pool);
        retained.sync_exact(out_bytes)?;
        *self = retained;
        Ok(())
    }

    /// Returns the number of bytes currently reserved against the backing pool
    /// or phase grant.
    #[inline]
    #[must_use]
    pub(crate) const fn reserved(&self) -> usize {
        self.reserved
    }

    /// Alias for [`Self::reserved`] returning the number of bytes currently
    /// reserved against the backing pool or phase grant.
    #[inline]
    #[must_use]
    pub(crate) const fn reserved_bytes(&self) -> usize {
        self.reserved
    }

    /// Reconciles [`Self::reserved`] immediately to `current_bytes` against
    /// the backing pool or phase grant.
    ///
    /// Equal targets are zero-work no-ops; positive growth is admitted before
    /// updating [`Self::reserved`]; negative deltas release immediately at the
    /// ownership boundary.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the backing pool or phase grant cannot admit the growth delta.
    pub fn sync(&mut self, current_bytes: usize) -> DataFusionResult<()> {
        #[cfg(test)]
        reservation_counters::note_attempt();
        if current_bytes > self.reserved {
            let delta = current_bytes - self.reserved;
            match &mut self.backing {
                ReservationBacking::Pool(res) => {
                    #[cfg(test)]
                    reservation_counters::note_pool_call();
                    res.try_grow(delta)?;
                }
                ReservationBacking::Grant(grant) => {
                    grant.try_charge_within_grant(delta)?;
                }
            }
            self.reserved = current_bytes;
        } else if current_bytes < self.reserved {
            let delta = self.reserved - current_bytes;
            match &mut self.backing {
                ReservationBacking::Pool(res) => {
                    #[cfg(test)]
                    reservation_counters::note_pool_call();
                    res.shrink(delta);
                }
                ReservationBacking::Grant(grant) => {
                    grant.release_within_grant(delta);
                }
            }
            self.reserved = current_bytes;
        }
        Ok(())
    }

    /// Reconciles [`Self::reserved`] immediately to `current_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the backing pool or phase grant cannot admit `current_bytes`.
    #[inline]
    pub fn sync_exact(&mut self, current_bytes: usize) -> DataFusionResult<()> {
        self.sync(current_bytes)
    }

    /// Pre-admits growth so at least `needed_bytes` are reserved without
    /// shrinking existing headroom when `needed_bytes <= self.reserved`.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the backing pool or phase grant cannot admit the growth delta.
    pub(crate) fn try_grow_to(&mut self, needed_bytes: usize) -> DataFusionResult<()> {
        #[cfg(test)]
        reservation_counters::note_attempt();
        if needed_bytes > self.reserved {
            let delta = needed_bytes - self.reserved;
            match &mut self.backing {
                ReservationBacking::Pool(res) => {
                    #[cfg(test)]
                    reservation_counters::note_pool_call();
                    res.try_grow(delta)?;
                }
                ReservationBacking::Grant(grant) => {
                    grant.try_charge_within_grant(delta)?;
                }
            }
            self.reserved = needed_bytes;
        }
        Ok(())
    }

    /// Admits one Top-K entry while both heap buffers can coexist. The caller
    /// supplies all non-container bytes, including the incoming payload.
    ///
    /// # Errors
    /// Refusal leaves the heap and its retained entries unchanged.
    pub(crate) fn reserve_heap_entry<T: Ord>(
        &mut self,
        heap: &mut std::collections::BinaryHeap<T>,
        payload: usize,
    ) -> DataFusionResult<()> {
        let cap = heap.capacity();
        let live = payload.saturating_add(cap.saturating_mul(size_of::<T>()));
        if heap.len() < cap {
            return self.try_grow_to(live);
        }
        let replacement = cap.saturating_mul(2).max(4).saturating_mul(size_of::<T>());
        self.try_grow_to(live.saturating_add(replacement))?;
        heap.reserve(1);
        self.sync_exact(payload.saturating_add(heap.capacity().saturating_mul(size_of::<T>())))
    }

    /// Admits a block list's replacement while its old backing is live.
    ///
    /// # Errors
    /// Refusal leaves the list untouched.
    pub(crate) fn reserve_list<T>(
        &mut self,
        list: &mut Vec<T>,
        additional: usize,
    ) -> DataFusionResult<()> {
        let growth = vec_growth_bytes_for(list, additional);
        if growth != 0 {
            let old = list.capacity() * size_of::<T>();
            let before = self.reserved;
            self.try_grow_to(before.saturating_add(old).saturating_add(growth))?;
            list.reserve(additional);
            let actual = list.capacity() * size_of::<T>();
            self.sync_exact(before.saturating_add(actual - old))?;
        }
        Ok(())
    }

    /// Wraps an existing [`MemoryReservation`] in a [`TrackedReservation`]
    /// without altering its pool accounting.
    #[inline]
    #[must_use]
    pub(crate) fn from_reservation(reservation: MemoryReservation) -> Self {
        let reserved = reservation.size();
        Self {
            backing: ReservationBacking::Pool(reservation),
            reserved,
        }
    }

    /// Shrinks up to `bytes` from this reservation, returning the actual number
    /// of bytes shrunk.
    pub fn shrink_up_to(&mut self, bytes: usize) -> usize {
        #[cfg(test)]
        reservation_counters::note_attempt();
        let delta = self.reserved.min(bytes);
        if delta > 0 {
            match &mut self.backing {
                ReservationBacking::Pool(res) => {
                    #[cfg(test)]
                    reservation_counters::note_pool_call();
                    res.shrink(delta);
                }
                ReservationBacking::Grant(grant) => {
                    grant.release_within_grant(delta);
                }
            }
            self.reserved -= delta;
        }
        delta
    }
}

/// Computes the exact heap byte allocation of DataFusion's
/// `FlatTagTable<u32>::with_capacity(expected_groups)` using checked
/// arithmetic, returning `None` if intermediate scaling, bucket rounding, or
/// total byte calculation overflows `usize`.
///
/// Formula for representable nonzero `expected_groups`:
/// - `scaled = ceil(4 * expected_groups / 3)`
/// - `buckets = next_power_of_two(max(16, scaled))`
/// - `bytes = 5 * buckets + 16`
///
/// Returns `Some(0)` when `expected_groups == 0`.
#[inline]
#[must_use]
pub(crate) const fn try_estimate_flat_tag_table_bytes(expected_groups: usize) -> Option<usize> {
    const GROUP_WIDTH: usize = 16;
    const BYTES_PER_SLOT: usize = size_of::<u8>() + size_of::<u32>();
    if expected_groups == 0 {
        return Some(0);
    }
    let Some(quad) = expected_groups.checked_mul(4) else {
        return None;
    };
    let scaled = quad.div_ceil(3);
    let min_buckets = if scaled < GROUP_WIDTH {
        GROUP_WIDTH
    } else {
        scaled
    };
    let Some(buckets) = min_buckets.checked_next_power_of_two() else {
        return None;
    };
    let Some(slot_bytes) = buckets.checked_mul(BYTES_PER_SLOT) else {
        return None;
    };
    slot_bytes.checked_add(GROUP_WIDTH)
}

/// Computes the exact heap byte allocation of DataFusion's
/// `FlatTagTable<u32>::with_capacity(expected_groups)`:
/// `5 * next_power_of_two(max(16, ceil(4 * expected_groups / 3))) + 16`,
/// or `0` when `expected_groups == 0`.
///
/// Saturates to `usize::MAX` on overflow so memory-pool admission safely
/// refuses unrepresentable sizes.
#[inline]
#[must_use]
pub(crate) const fn estimate_flat_tag_table_bytes(expected_groups: usize) -> usize {
    match try_estimate_flat_tag_table_bytes(expected_groups) {
        Some(bytes) => bytes,
        None => usize::MAX,
    }
}

/// Computes the peak additional heap bytes [`FlatTagTable<u32>`] will allocate
/// if one more entry is inserted and triggers its 75% (`cap - cap / 4`)
/// load-factor resize (`allocation_size = cap * 5 + 16`), or `0` if no resize
/// will occur.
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
                let _ = front.sync(cur - to_release);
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

/// Payload credits may shrink to zero while their slots remain allocated.
#[derive(Default)]
struct IngestDirectory {
    /// Worker, scatter and handoff credits in release order.
    entries: Vec<TrackedReservation>,
    /// An empty pool acquires backing from its first incoming reservation.
    backing: Option<TrackedReservation>,
}

/// Thread-safe holder for ingest worker [`TrackedReservation`]s that shrinks
/// incrementally as output-partition merging drains and drops ingest chunks.
///
/// If the internal mutex is ever poisoned, release methods conservatively leave
/// charges intact until the pool drops rather than under-accounting.
#[derive(Default)]
pub(crate) struct IngestReservationPool {
    /// One lock protects both the directory and its independent charge.
    reservations: Mutex<IngestDirectory>,
}

impl IngestReservationPool {
    /// Admits the worker slots before collecting any worker results.
    ///
    /// # Errors
    /// Returns the pool refusal before allocating the directory.
    pub(crate) fn with_capacity(
        pool: &Arc<dyn MemoryPool>,
        workers: usize,
    ) -> DataFusionResult<Self> {
        let mut backing = TrackedReservation::new("Oracle::ingest reservations", pool);
        backing.try_grow_to(workers.saturating_mul(size_of::<TrackedReservation>()))?;
        Ok(Self {
            reservations: Mutex::new(IngestDirectory {
                entries: Vec::with_capacity(workers),
                backing: Some(backing),
            }),
        })
    }

    /// Fills a pre-admitted worker slot before the pool is shared.
    ///
    /// # Panics
    /// Panics if more workers report than were scheduled.
    pub(crate) fn push_worker(&mut self, worker: TrackedReservation) {
        let entries = &mut self
            .reservations
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries;
        assert!(
            entries.len() < entries.capacity(),
            "each scheduled worker owns one slot"
        );
        entries.push(worker);
    }

    /// Dirty dictionary replay needs one credit per worker, including empty workers.
    pub(crate) fn workers_mut(&mut self) -> &mut [TrackedReservation] {
        &mut self
            .reservations
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
    }

    /// Reports retained slots independently of the payload for emission checks.
    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.reservations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .capacity()
    }

    /// Releases up to `bytes` from the remaining ingest reservations as the
    /// merge stage stream-frees drained worker chunks.
    pub(crate) fn release(&self, mut bytes: usize) {
        if bytes == 0 {
            return;
        }
        #[cfg(test)]
        reservation_counters::note_lock_acquire();
        if let Ok(mut guard) = self.reservations.lock() {
            for res in &mut guard.entries {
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
        #[cfg(test)]
        reservation_counters::note_lock_acquire();
        if let Ok(mut guard) = self.reservations.lock() {
            let total: usize = guard
                .entries
                .iter()
                .map(TrackedReservation::reserved_bytes)
                .sum();
            let mut excess = total.saturating_sub(target_bytes);
            for res in &mut guard.entries {
                if excess == 0 {
                    break;
                }
                excess -= res.shrink_up_to(excess);
            }
        }
    }

    /// Appends a live [`TrackedReservation`] into this pool so handoff buffers
    /// remain continuously governed until consumed by merge partitions.
    ///
    /// # Errors
    /// Returns a lock error or a pool refusal before growing the directory.
    pub(crate) fn push_reservation(&self, mut res: TrackedReservation) -> DataFusionResult<()> {
        if res.reserved() == 0 {
            return Ok(());
        }
        #[cfg(test)]
        reservation_counters::note_lock_acquire();
        let mut guard = self
            .reservations
            .lock()
            .map_err(|_| DataFusionError::Execution("ingest reservation lock poisoned".into()))?;
        let IngestDirectory { entries, backing } = &mut *guard;
        backing
            .get_or_insert_with(|| res.split(0))
            .reserve_list(entries, 1)?;
        entries.push(res);
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod reservation_counters {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// Pool-traffic and mutex-acquisition totals observed through
    /// [`TrackedReservation`], [`IngestReservationPool`], and [`RegionDepot`].
    ///
    /// [`TrackedReservation`]: super::TrackedReservation
    /// [`IngestReservationPool`]: super::IngestReservationPool
    /// [`RegionDepot`]: super::RegionDepot
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) struct ReservationCounts {
        /// Calls to any [`TrackedReservation`] growth/shrink entry point,
        /// including attempts that resolve to a no-op without calling the pool.
        pub(crate) reservation_attempts: usize,
        /// Calls that reached the underlying DataFusion `MemoryReservation`
        /// (`try_grow` or `shrink`).
        pub(crate) pool_growth_calls: usize,
        /// Actual `std::sync::Mutex::lock()` acquisitions on
        /// [`IngestReservationPool`] and [`RegionDepot`].
        pub(crate) reservation_lock_acquires: usize,
    }

    thread_local! {
        /// Running totals for the current thread.
        static COUNTS: Cell<ReservationCounts> = const {
            Cell::new(ReservationCounts {
                reservation_attempts: 0,
                pool_growth_calls: 0,
                reservation_lock_acquires: 0,
            })
        };
    }

    /// Whether a [`ReservationScope`] is actively observing cross-thread
    /// reservation traffic.
    static SCOPE_ACTIVE: AtomicBool = AtomicBool::new(false);
    /// Cross-thread reservation attempts accumulated inside [`ReservationScope`].
    static SCOPE_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
    /// Cross-thread pool growth/shrink calls accumulated inside [`ReservationScope`].
    static SCOPE_POOL_CALLS: AtomicUsize = AtomicUsize::new(0);
    /// Cross-thread mutex lock acquisitions accumulated inside [`ReservationScope`].
    static SCOPE_LOCKS: AtomicUsize = AtomicUsize::new(0);
    /// Serializes [`ReservationScope`] owners so concurrent async tests never
    /// interleave cross-thread counts.
    static SCOPE_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Records one [`TrackedReservation`] entry-point call.
    #[inline]
    pub(crate) fn note_attempt() {
        COUNTS.with(|c| {
            let mut v = c.get();
            v.reservation_attempts = v.reservation_attempts.saturating_add(1);
            c.set(v);
        });
        if SCOPE_ACTIVE.load(Ordering::Relaxed) {
            SCOPE_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records one call that reached the underlying DataFusion
    /// `MemoryReservation` (`try_grow` or `shrink`).
    #[inline]
    pub(crate) fn note_pool_call() {
        COUNTS.with(|c| {
            let mut v = c.get();
            v.pool_growth_calls = v.pool_growth_calls.saturating_add(1);
            c.set(v);
        });
        if SCOPE_ACTIVE.load(Ordering::Relaxed) {
            SCOPE_POOL_CALLS.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records one actual `Mutex::lock()` acquisition on
    /// [`IngestReservationPool`] or [`RegionDepot`].
    #[inline]
    pub(crate) fn note_lock_acquire() {
        COUNTS.with(|c| {
            let mut v = c.get();
            v.reservation_lock_acquires = v.reservation_lock_acquires.saturating_add(1);
            c.set(v);
        });
        if SCOPE_ACTIVE.load(Ordering::Relaxed) {
            SCOPE_LOCKS.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Runs `f` and returns `(result, delta)` with the reservation traffic
    /// generated on this thread while `f` ran.
    pub(crate) fn count_reservation_work<R>(f: impl FnOnce() -> R) -> (R, ReservationCounts) {
        let before = COUNTS.with(Cell::get);
        let result = f();
        let after = COUNTS.with(Cell::get);
        (
            result,
            ReservationCounts {
                reservation_attempts: after.reservation_attempts - before.reservation_attempts,
                pool_growth_calls: after.pool_growth_calls - before.pool_growth_calls,
                reservation_lock_acquires: after.reservation_lock_acquires
                    - before.reservation_lock_acquires,
            },
        )
    }

    /// Scoped cross-thread observer aggregating [`TrackedReservation`] traffic
    /// across spawned worker threads.
    ///
    /// Serialized across tests via [`SCOPE_MUTEX`] and automatically disabled
    /// on drop.
    pub(crate) struct ReservationScope {
        /// Exclusive guard preventing concurrent tests from overlapping scopes.
        _lock: tokio::sync::MutexGuard<'static, ()>,
    }

    impl ReservationScope {
        /// Acquires exclusive ownership of the cross-thread observer, resets
        /// counters to zero, and activates recording.
        pub(crate) async fn enter() -> Self {
            let lock = SCOPE_MUTEX.lock().await;
            SCOPE_ATTEMPTS.store(0, Ordering::SeqCst);
            SCOPE_POOL_CALLS.store(0, Ordering::SeqCst);
            SCOPE_LOCKS.store(0, Ordering::SeqCst);
            SCOPE_ACTIVE.store(true, Ordering::SeqCst);
            Self { _lock: lock }
        }

        /// Returns the aggregated reservation counts observed across all
        /// threads since this scope was entered.
        #[must_use]
        pub(crate) fn snapshot(&self) -> ReservationCounts {
            ReservationCounts {
                reservation_attempts: SCOPE_ATTEMPTS.load(Ordering::SeqCst),
                pool_growth_calls: SCOPE_POOL_CALLS.load(Ordering::SeqCst),
                reservation_lock_acquires: SCOPE_LOCKS.load(Ordering::SeqCst),
            }
        }
    }

    impl Drop for ReservationScope {
        fn drop(&mut self) {
            SCOPE_ACTIVE.store(false, Ordering::SeqCst);
        }
    }
}

/// Exact byte-target reclaim step computing the next resident byte ceiling
/// after shedding up to `step` bytes without falling below `floor` (zero
/// deferred-shrink threshold, zero heap allocations).
#[cfg(any(test, feature = "test-support"))]
#[inline]
#[must_use]
pub const fn reclaim_target_bytes(current: usize, floor: usize, step: usize) -> usize {
    let lowered = current.saturating_sub(step);
    if lowered < floor { floor } else { lowered }
}

/// Lock-free, re-armable [`MemoryPool`] whose finite byte ceiling can be
/// updated atomically without reallocating pool or depot structures.
///
/// A ceiling of `0` represents an unbounded (`MemoryLimit::Infinite`) pool;
/// any non-zero ceiling enforces `MemoryLimit::Finite(limit)` via atomic CAS.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Default)]
pub struct GovernedMemoryPool {
    /// Active finite byte ceiling (`0` means unbounded).
    limit: AtomicUsize,
    /// Bytes currently reserved across all active consumers.
    reserved: AtomicUsize,
}

#[cfg(any(test, feature = "test-support"))]
impl GovernedMemoryPool {
    /// Creates a new [`GovernedMemoryPool`] with `limit` (`0` = unbounded).
    #[must_use]
    pub const fn new(limit: usize) -> Self {
        Self {
            limit: AtomicUsize::new(limit),
            reserved: AtomicUsize::new(0),
        }
    }

    /// Updates the pool's active byte ceiling atomically (`0` = unbounded).
    #[inline]
    pub fn set_limit(&self, limit: usize) {
        self.limit.store(limit, AtomicOrdering::Release);
    }

    /// Directly reserves `bytes` against this pool without allocating a
    /// [`MemoryReservation`] registration handle.
    #[inline]
    pub fn try_reserve_raw(&self, bytes: usize) -> bool {
        if bytes == 0 {
            return true;
        }
        let limit = self.limit.load(AtomicOrdering::Acquire);
        if limit == 0 {
            self.reserved.fetch_add(bytes, AtomicOrdering::AcqRel);
            return true;
        }
        let mut cur = self.reserved.load(AtomicOrdering::Acquire);
        loop {
            let Some(next) = cur.checked_add(bytes).filter(|&n| n <= limit) else {
                return false;
            };
            match self.reserved.compare_exchange_weak(
                cur,
                next,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
            ) {
                Ok(_) => return true,
                Err(observed) => cur = observed,
            }
        }
    }

    /// Releases `bytes` previously reserved via [`Self::try_reserve_raw`].
    #[inline]
    pub fn release_raw(&self, bytes: usize) {
        if bytes > 0 {
            self.reserved.fetch_sub(bytes, AtomicOrdering::AcqRel);
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl fmt::Display for GovernedMemoryPool {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "GovernedMemoryPool(limit={}, reserved={})",
            self.limit.load(AtomicOrdering::Relaxed),
            self.reserved.load(AtomicOrdering::Relaxed)
        )
    }
}

#[cfg(any(test, feature = "test-support"))]
impl MemoryPool for GovernedMemoryPool {
    fn name(&self) -> &'static str {
        "GovernedMemoryPool"
    }

    fn grow(&self, _reservation: &MemoryReservation, additional: usize) {
        self.reserved.fetch_add(additional, AtomicOrdering::AcqRel);
    }

    fn shrink(&self, _reservation: &MemoryReservation, shrink: usize) {
        self.reserved.fetch_sub(shrink, AtomicOrdering::AcqRel);
    }

    fn try_grow(
        &self,
        _reservation: &MemoryReservation,
        additional: usize,
    ) -> DataFusionResult<()> {
        if additional == 0 {
            return Ok(());
        }
        let limit = self.limit.load(AtomicOrdering::Acquire);
        if limit == 0 {
            self.reserved.fetch_add(additional, AtomicOrdering::AcqRel);
            return Ok(());
        }
        let mut cur = self.reserved.load(AtomicOrdering::Acquire);
        loop {
            let Some(next) = cur.checked_add(additional).filter(|&n| n <= limit) else {
                return Err(DataFusionError::ResourcesExhausted(String::new()));
            };
            match self.reserved.compare_exchange_weak(
                cur,
                next,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
            ) {
                Ok(_) => return Ok(()),
                Err(observed) => cur = observed,
            }
        }
    }

    fn reserved(&self) -> usize {
        self.reserved.load(AtomicOrdering::Acquire)
    }

    fn memory_limit(&self) -> MemoryLimit {
        match self.limit.load(AtomicOrdering::Acquire) {
            0 => MemoryLimit::Infinite,
            limit => MemoryLimit::Finite(limit),
        }
    }
}

/// Converts an empty `Vec<A>` into `Vec<B>` in safe Rust.
///
/// When `align_of::<A>() == align_of::<B>()` and `size_of::<A>()` is a
/// non-zero multiple of `size_of::<B>()`, Rust's standard library in-place
/// `FromIterator` specialization reuses the exact backing allocation with zero
/// heap allocation.
#[inline]
pub(super) fn reuse_empty_vec_in_place<A, B>(mut src: Vec<A>) -> Vec<B> {
    src.clear();
    src.into_iter()
        .map(|_| unreachable!("cleared Vec yields zero elements"))
        .collect()
}

/// Number of canonical [`ParkedAlignedBuf`] carrier kinds (`U8` through `U128x4`).
pub(super) const ALIGNED_CARRIER_KINDS: usize = 11;

/// Alignment-bucketed empty backing allocation enabling safe-Rust cross-type
/// storage reuse across distinct `TypeId`s that share alignment and compatible
/// element-size multiples.
pub(super) enum ParkedAlignedBuf {
    /// 1-byte aligned storage (`u8`).
    U8(Vec<u8>),
    /// 2-byte aligned storage (`u16`).
    U16(Vec<u16>),
    /// 4-byte aligned storage (`u32`).
    U32(Vec<u32>),
    /// 8-byte aligned storage, 8-byte elements (`u64`, `i64`, `f64`).
    U64(Vec<u64>),
    /// 8-byte aligned storage, 16-byte elements (`AccSlot`, `Int64GroupKey`, `ArenaStr`).
    U64x2(Vec<[u64; 2]>),
    /// 8-byte aligned storage, 24-byte elements (`HashedGermanStr`, `DistinctPair<Int64GroupKey, i64>`).
    U64x3(Vec<[u64; 3]>),
    /// 8-byte aligned storage, 32-byte elements (`CompactFixed64StrKey`).
    U64x4(Vec<[u64; 4]>),
    /// 16-byte aligned storage, 16-byte elements (`u128`, `i128`).
    U128(Vec<u128>),
    /// 16-byte aligned storage, 32-byte elements.
    U128x2(Vec<[u128; 2]>),
    /// 16-byte aligned storage, 48-byte elements (`(u128, HashedGermanStr)`).
    U128x3(Vec<[u128; 3]>),
    /// 16-byte aligned storage, 64-byte elements.
    U128x4(Vec<[u128; 4]>),
}

impl ParkedAlignedBuf {
    /// Returns the carrier kind index (`0..ALIGNED_CARRIER_KINDS`) for this
    /// backing allocation.
    #[inline]
    pub(super) const fn kind_index(&self) -> usize {
        match self {
            Self::U8(_) => 0,
            Self::U16(_) => 1,
            Self::U32(_) => 2,
            Self::U64(_) => 3,
            Self::U64x2(_) => 4,
            Self::U64x3(_) => 5,
            Self::U64x4(_) => 6,
            Self::U128(_) => 7,
            Self::U128x2(_) => 8,
            Self::U128x3(_) => 9,
            Self::U128x4(_) => 10,
        }
    }

    /// Returns the carrier kind indices compatible with `T` in strictly
    /// ascending element-size order (starting with the exact `(align, size)`
    /// carrier), or `None` when `T` uses the fallback typed depot buckets.
    ///
    /// A carrier `C` is compatible with `T` iff `align_of::<C>() == align_of::<T>()`
    /// and `size_of::<C>()` is a non-zero multiple of `size_of::<T>()`, which
    /// guarantees zero-allocation in-place conversion via
    /// [`reuse_empty_vec_in_place`].
    #[inline]
    pub(super) const fn compatible_kinds<T>() -> Option<&'static [usize]> {
        match (align_of::<T>(), size_of::<T>()) {
            (1, 1) => Some(&[0]),
            (2, 2) => Some(&[1]),
            (4, 4) => Some(&[2]),
            (8, 8) => Some(&[3, 4, 5, 6]),
            (8, 16) => Some(&[4, 6]),
            (8, 24) => Some(&[5]),
            (8, 32) => Some(&[6]),
            (16, 16) => Some(&[7, 8, 9, 10]),
            (16, 32) => Some(&[8, 10]),
            (16, 48) => Some(&[9]),
            (16, 64) => Some(&[10]),
            _ => None,
        }
    }

    /// Attempts to erase an empty `Vec<T>` into a canonical alignment-bucketed
    /// [`ParkedAlignedBuf`] without allocating, returning `Err(vec)` when
    /// `(align_of::<T>(), size_of::<T>())` has no canonical carrier.
    pub(super) fn try_from_empty_vec<T>(vec: Vec<T>) -> Result<Self, Vec<T>> {
        match (align_of::<T>(), size_of::<T>()) {
            (1, 1) => Ok(Self::U8(reuse_empty_vec_in_place(vec))),
            (2, 2) => Ok(Self::U16(reuse_empty_vec_in_place(vec))),
            (4, 4) => Ok(Self::U32(reuse_empty_vec_in_place(vec))),
            (8, 8) => Ok(Self::U64(reuse_empty_vec_in_place(vec))),
            (8, 16) => Ok(Self::U64x2(reuse_empty_vec_in_place(vec))),
            (8, 24) => Ok(Self::U64x3(reuse_empty_vec_in_place(vec))),
            (8, 32) => Ok(Self::U64x4(reuse_empty_vec_in_place(vec))),
            (16, 16) => Ok(Self::U128(reuse_empty_vec_in_place(vec))),
            (16, 32) => Ok(Self::U128x2(reuse_empty_vec_in_place(vec))),
            (16, 48) => Ok(Self::U128x3(reuse_empty_vec_in_place(vec))),
            (16, 64) => Ok(Self::U128x4(reuse_empty_vec_in_place(vec))),
            _ => Err(vec),
        }
    }

    /// Returns the exact backing capacity in bytes.
    #[inline]
    pub(super) fn capacity_bytes(&self) -> usize {
        match self {
            Self::U8(v) => v.capacity(),
            Self::U16(v) => v.capacity().saturating_mul(2),
            Self::U32(v) => v.capacity().saturating_mul(4),
            Self::U64(v) => v.capacity().saturating_mul(8),
            Self::U64x2(v) => v.capacity().saturating_mul(16),
            Self::U64x3(v) => v.capacity().saturating_mul(24),
            Self::U64x4(v) => v.capacity().saturating_mul(32),
            Self::U128(v) => v.capacity().saturating_mul(16),
            Self::U128x2(v) => v.capacity().saturating_mul(32),
            Self::U128x3(v) => v.capacity().saturating_mul(48),
            Self::U128x4(v) => v.capacity().saturating_mul(64),
        }
    }

    /// Converts this carrier into an empty `Vec<T>` reusing its backing
    /// allocation in place.
    pub(super) fn into_vec<T>(self) -> Vec<T> {
        match self {
            Self::U8(v) => reuse_empty_vec_in_place(v),
            Self::U16(v) => reuse_empty_vec_in_place(v),
            Self::U32(v) => reuse_empty_vec_in_place(v),
            Self::U64(v) => reuse_empty_vec_in_place(v),
            Self::U64x2(v) => reuse_empty_vec_in_place(v),
            Self::U64x3(v) => reuse_empty_vec_in_place(v),
            Self::U64x4(v) => reuse_empty_vec_in_place(v),
            Self::U128(v) => reuse_empty_vec_in_place(v),
            Self::U128x2(v) => reuse_empty_vec_in_place(v),
            Self::U128x3(v) => reuse_empty_vec_in_place(v),
            Self::U128x4(v) => reuse_empty_vec_in_place(v),
        }
    }
}

/// Type-erased parked `Vec<T>` allocation (`len == 0`) for exotic alignments or
/// element sizes not covered by [`ParkedAlignedBuf`].
pub(super) struct TypedParkedBuf {
    /// Backing capacity in bytes (`vec.capacity() * size_of::<T>()`).
    pub(super) bytes: usize,
    /// Cleared `Vec<T>` boxed as `Any + Send` so it is always dropped or
    /// reclaimed with its exact original allocator layout.
    pub(super) buf: Box<dyn std::any::Any + Send>,
}

/// Evicted parked buffers collected under `RegionDepot::state` so they are
/// dropped after releasing the depot lock without heap-allocating for normal
/// eviction and trim batches (up to 4 buffers inline per buffer kind).
#[derive(Default)]
pub(super) struct EvictedBuffers {
    /// Up to four evicted `Vec<u8>` buffers stored inline.
    inline_bytes: [Option<Vec<u8>>; 4],
    /// Additional evicted `Vec<u8>` byte buffers beyond the inline slots.
    bytes: Vec<Vec<u8>>,
    /// Up to four evicted canonical alignment-bucketed buffers stored inline.
    inline_aligned: [Option<ParkedAlignedBuf>; 4],
    /// Additional evicted canonical alignment-bucketed buffers.
    aligned: Vec<ParkedAlignedBuf>,
    /// Up to four evicted fallback type-erased buffers stored inline.
    inline_typed: [Option<Box<dyn std::any::Any + Send>>; 4],
    /// Additional evicted fallback type-erased buffers.
    typed: Vec<Box<dyn std::any::Any + Send>>,
}

impl EvictedBuffers {
    /// Records an evicted `Vec<u8>` for post-lock drop.
    #[inline]
    pub(super) fn push_bytes(&mut self, buf: Vec<u8>) {
        for slot in &mut self.inline_bytes {
            if slot.is_none() {
                *slot = Some(buf);
                return;
            }
        }
        self.bytes.push(buf);
    }

    /// Records an evicted [`ParkedAlignedBuf`] for post-lock drop.
    #[inline]
    pub(super) fn push_aligned(&mut self, buf: ParkedAlignedBuf) {
        for slot in &mut self.inline_aligned {
            if slot.is_none() {
                *slot = Some(buf);
                return;
            }
        }
        self.aligned.push(buf);
    }

    /// Records an evicted fallback type-erased buffer for post-lock drop.
    #[inline]
    pub(super) fn push_typed(&mut self, buf: Box<dyn std::any::Any + Send>) {
        for slot in &mut self.inline_typed {
            if slot.is_none() {
                *slot = Some(buf);
                return;
            }
        }
        self.typed.push(buf);
    }
}
