//! Query-owned DataFusion memory-pool reservation helpers for `oracle/fused/`.
//!
//! Every reusable tile scratch buffer, auxiliary preparation allocation, and
//! accumulator state owned by a fused execution reserves its memory through
//! [`FusedReservation`] against the query's `MemoryPool`. Dropping the
//! execution stream or task immediately drops the underlying
//! [`MemoryReservation`], settling all governed bytes back to zero.

use std::collections::VecDeque;
use std::fmt::{self, Debug, Formatter};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use arrow::array::RecordBatch;
use arrow::datatypes::SchemaRef;
use datafusion::error::Result as DataFusionResult;
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use datafusion::physical_plan::RecordBatchStream;
use futures_util::Stream;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// Sync granularity (`1 MiB`) used for steady-state growth/shrink updates so
/// hot loops avoid global pool lock contention while still catching tight OOM
/// limits on first allocation.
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

/// RAII cancellation guard that cancels a child [`CancellationToken`] on drop
/// when a fused stream or task is aborted early.
///
/// Every fused operator attaches this guard to its child worker token so
/// dropping an active stream immediately stops in-flight workers without
/// relying on an external parent token.
pub(crate) struct CancelOnDropGuard(pub(crate) CancellationToken);

impl Drop for CancelOnDropGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Aborts every remaining task in `join_set` and drains their handles so all
/// worker-owned [`FusedReservation`]s drop before returning to the caller.
pub(crate) async fn abort_and_drain_join_set<T: 'static>(join_set: &mut JoinSet<T>) {
    join_set.abort_all();
    while join_set.join_next().await.is_some() {}
}

/// Query-owned memory reservation tracking scratch and accumulator bytes for
/// one fused operator execution.
pub(crate) struct FusedReservation {
    /// Underlying DataFusion pool reservation released automatically on drop.
    reservation: MemoryReservation,
    /// Bytes currently reserved against [`Self::reservation`].
    reserved: usize,
}

impl FusedReservation {
    /// Registers a new zero-byte reservation named `name` against `pool`.
    #[must_use]
    pub(crate) fn new(name: impl Into<String>, pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            reservation: MemoryConsumer::new(name.into()).register(pool),
            reserved: 0,
        }
    }

    /// Reserves an exact initial byte budget (such as reusable tile scratch)
    /// before scanning starts so tight OOM limits fail immediately and in-flight
    /// reads retain governed memory charges.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the query memory pool cannot admit `bytes`.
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

    /// Returns the number of bytes currently reserved against the pool.
    #[inline]
    #[must_use]
    pub(crate) const fn reserved(&self) -> usize {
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
}

/// Emitted output [`RecordBatch`]es paired with the query-owned
/// [`FusedReservation`]s keeping their bytes charged while buffered or yielded.
///
/// Each yielded batch's byte charge stays live until the next [`Self::pop_next`]
/// poll (when the previously yielded batch's bytes are released), stream EOF
/// (`None`), or `drop`.
pub(crate) struct RetainedBatches {
    /// Unemitted output batches queued for stream emission.
    batches: VecDeque<RecordBatch>,
    /// Query-owned memory reservations backing [`Self::batches`] and the most
    /// recently yielded batch.
    reservations: VecDeque<FusedReservation>,
    /// Byte size of the previously yielded batch, released on the next
    /// [`Self::pop_next`] call (or on stream completion / drop).
    pending_release_bytes: usize,
}

impl Debug for RetainedBatches {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let reserved: usize = self
            .reservations
            .iter()
            .map(FusedReservation::reserved)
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

    /// Wraps a single pre-admitted [`RecordBatch`] and its [`FusedReservation`].
    #[must_use]
    pub(crate) fn single(batch: RecordBatch, reservation: FusedReservation) -> Self {
        Self::single_optional(batch, Some(reservation))
    }

    /// Wraps a single [`RecordBatch`] and an optional [`FusedReservation`].
    #[must_use]
    pub(crate) fn single_optional(
        batch: RecordBatch,
        reservation: Option<FusedReservation>,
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
    /// [`FusedReservation`]s.
    #[must_use]
    pub(crate) fn from_parts(
        batches: Vec<RecordBatch>,
        reservations: Vec<FusedReservation>,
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
    /// batch's [`FusedReservation`] live until the next poll, EOF, or drop.
    Streaming(RetainedBatches),
    /// Terminal state after EOF or error emission.
    Done,
}

/// Shared [`RecordBatchStream`] for fused operators that guarantees by
/// construction that every yielded [`RecordBatch`]'s [`FusedReservation`] stays
/// live across `Some(Ok(batch))` until the next stream poll, EOF (`None`), or
/// `drop(stream)`.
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
    /// a single `(RecordBatch, FusedReservation)`.
    #[must_use]
    pub(crate) fn from_single<F>(schema: SchemaRef, fut: F) -> Self
    where
        F: Future<Output = DataFusionResult<(RecordBatch, FusedReservation)>> + Send + 'static,
    {
        Self::new(schema, async move {
            let (batch, reservation) = fut.await?;
            Ok(RetainedBatches::single(batch, reservation))
        })
    }

    /// Creates a [`RetainedBatchStream`] from an async producer future yielding
    /// a single `(RecordBatch, Option<FusedReservation>)`.
    #[must_use]
    pub(crate) fn from_single_optional<F>(schema: SchemaRef, fut: F) -> Self
    where
        F: Future<Output = DataFusionResult<(RecordBatch, Option<FusedReservation>)>>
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
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
    use futures_util::StreamExt as _;

    use super::{
        FusedReservation, RetainedBatchStream, RetainedBatches, estimate_flat_tag_table_bytes,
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

    /// Verifies [`RetainedBatchStream`] keeps each yielded batch's
    /// [`FusedReservation`] live across `Some(Ok(batch))`, releases previous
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

        let mut r1 = FusedReservation::new("b1", &pool);
        r1.sync_exact(sz1).expect("reserve b1");
        let mut r2 = FusedReservation::new("b2", &pool);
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
        let mut r3 = FusedReservation::new("b3", &pool);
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
