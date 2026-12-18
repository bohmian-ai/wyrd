//! Phase-1 worker partitions read in place by the owner merge: the blocks a
//! worker's `T1` spilled into its `BlockStore` during ingest and the
//! partition chains and live table slots still resident in its `T1` storage.
//! When the fold is order-sensitive (oldest first) the merge reads each
//! worker's spills before that worker's resident records, worker by worker,
//! so every key folds in ingest order; otherwise it reads all resident
//! records first.
//! Owners consume both directly, so a worker's final table and pool are
//! never drained or copied into the store.

use std::cell::Cell;
use std::ops::ControlFlow;
use std::sync::Arc;

use datafusion::error::Result as DataFusionResult;
use tokio_util::sync::CancellationToken;

use crate::oracle::engine::RecordDesc;
use crate::oracle::engine::block_store::BlockStore;
use crate::oracle::engine::owner::PartitionInput;
use crate::oracle::engine::t1::{T1State, T1View};
use crate::oracle::engine::topk::check_cancel;
use crate::oracle::memory::{RegionDepot, TrackedReservation};

/// Guarded `T1` backing storage that parks its buffer in the query pool's
/// governed [`RegionDepot`] on drop.
///
/// The buffer is parked first and `res` releases afterwards, so the query
/// charge covers the backing until the depot owns it. A retained worker pool
/// keeps its guard inside [`WorkerPartitions`], so the charge lasts until the
/// last owner merge drops the ingest output.
pub(crate) struct T1StorageGuard {
    /// `T1` metadata, table, carry, and block pool words.
    pub(crate) buf: Vec<u64>,
    /// Governed charge for `buf`, synced to `0` on drop.
    pub(crate) res: TrackedReservation,
    /// Depot receiving `buf` on drop.
    pub(crate) region: Arc<RegionDepot>,
}

impl Drop for T1StorageGuard {
    fn drop(&mut self) {
        if !self.buf.is_empty() {
            self.region
                .put_initialized_u64_vec(std::mem::take(&mut self.buf));
        }
        let _ = self.res.sync_exact(0);
    }
}

/// A worker's suspended `T1`: its pool chains and live table slots stay in
/// `storage`, read in place through [`T1View`].
struct ResidentT1 {
    /// Storage the suspended state describes.
    storage: T1StorageGuard,
    /// Suspended `T1` scalars (`buffered` chain records, `len` live slots).
    state: T1State,
}

/// One worker's complete Phase-1 output: spilled store blocks plus the
/// pool chains and live table slots still resident in its `T1` storage.
///
/// Every record the worker ingested is in exactly one of the two, and its
/// spilled records are older than its resident ones; [`EnginePartitionInput`]
/// orders its reads by the fold's order sensitivity.
pub(crate) struct WorkerPartitions {
    /// Blocks spilled while ingesting.
    store: BlockStore,
    /// Retained `T1`, `None` when nothing stayed resident.
    resident: Option<ResidentT1>,
}

impl WorkerPartitions {
    /// Retains the pool chains and live table slots `state` describes in
    /// `storage` beside `store`, without draining, copying, or allocating.
    /// A `T1` holding no records releases `storage` immediately.
    ///
    /// `state` must come from [`crate::oracle::engine::t1::T1::suspend`] over
    /// `storage` after the worker's last push.
    pub(crate) fn retain(store: BlockStore, storage: T1StorageGuard, state: T1State) -> Self {
        let resident =
            (state.buffered > 0 || state.len > 0).then_some(ResidentT1 { storage, state });
        Self { store, resident }
    }

    /// Records left resident in the worker's `T1` (`0` when none).
    pub(crate) fn resident_records(&self) -> u64 {
        self.resident.as_ref().map_or(0, |r| {
            r.state.buffered + u64::try_from(r.state.len).unwrap_or(u64::MAX)
        })
    }

    /// Estimated records in `partition`: the store's and resident chain's
    /// exact counts plus an even share of the live table slots (rounded up,
    /// so a partition holding records never estimates `0`). Owners recover
    /// from a skewed share by retrying or splitting. A cancelled or
    /// mismatched chain walk estimates every buffered chain record, so the
    /// partition is still visited and that visit reports the failure.
    fn estimated_records(
        &self,
        partition: u32,
        desc: &RecordDesc,
        cancel: &CancellationToken,
    ) -> usize {
        let resident = self.resident.as_ref().map_or(0, |r| {
            let chain = T1View::from_state(&r.storage.buf, desc, &r.state)
                .and_then(|view| view.chain_records(partition, cancel))
                .unwrap_or_else(|_| usize::try_from(r.state.buffered).unwrap_or(usize::MAX));
            let in_range = usize::try_from(partition).is_ok_and(|p| p < r.state.geo.parts);
            chain
                + if in_range {
                    r.state.len.div_ceil(r.state.geo.parts)
                } else {
                    0
                }
        });
        self.store.estimated_records(partition) + resident
    }

    /// Visits `partition`'s resident chain blocks then live table slots,
    /// returning `Break` once `visitor` stops. A worker with nothing
    /// resident continues immediately.
    ///
    /// # Errors
    ///
    /// Propagates `visitor` errors, a storage/geometry mismatch, or
    /// cancellation observed while walking resident `T1` records.
    fn visit_resident(
        &self,
        partition: u32,
        desc: &RecordDesc,
        cancel: &CancellationToken,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<ControlFlow<()>> {
        let Some(r) = &self.resident else {
            return Ok(ControlFlow::Continue(()));
        };
        let stopped = Cell::new(false);
        let mut tracked = |block: &[u64]| {
            let flow = visitor(block)?;
            stopped.set(flow.is_break());
            Ok(flow)
        };
        T1View::from_state(&r.storage.buf, desc, &r.state)?.visit_partition(
            partition,
            cancel,
            &mut tracked,
        )?;
        Ok(if stopped.get() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        })
    }
}

/// [`PartitionInput`] over every worker's [`WorkerPartitions`] in worker
/// order, reading resident `T1` chains and live slots in place without
/// copying blocks.
pub(crate) struct EnginePartitionInput<'a> {
    /// Worker outputs in worker order.
    workers: &'a [WorkerPartitions],
    /// Record layout shared by every worker's `T1`.
    desc: &'a RecordDesc,
    /// Token polled while walking resident `T1` records.
    pub(crate) cancel: &'a CancellationToken,
    /// Whether each worker's spilled blocks (earlier ingest epochs) are read
    /// before its resident records; derived from `desc` by [`Self::new`].
    oldest_first: bool,
}

impl<'a> EnginePartitionInput<'a> {
    /// Reads `workers` under `desc`, polling `cancel`. A layout holding a
    /// slot that folds oldest first ([`crate::oracle::engine::SlotKind::folds_oldest_first`]),
    /// such as a floating sum or average, reads in ingest order; every other
    /// layout reads resident records first, then spilled blocks.
    pub(crate) fn new(
        workers: &'a [WorkerPartitions],
        desc: &'a RecordDesc,
        cancel: &'a CancellationToken,
    ) -> Self {
        let oldest_first = desc.slots.iter().any(|s| s.kind.folds_oldest_first());
        Self {
            workers,
            desc,
            cancel,
            oldest_first,
        }
    }

    /// Visits every worker's spilled store blocks of `partition` in worker
    /// order, polling cancellation before each worker, and returns once
    /// `visitor` stops. With `in_ingest_order`, each worker's resident
    /// records follow its own spilled blocks before the next worker starts.
    ///
    /// # Errors
    ///
    /// Propagates `visitor` errors, storage/geometry mismatches, and
    /// cancellation.
    fn visit_spilled(
        &self,
        partition: u32,
        in_ingest_order: bool,
        stopped: &Cell<bool>,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        for worker in self.workers {
            check_cancel(self.cancel)?;
            worker.store.visit_partition(partition, &mut *visitor)?;
            if stopped.get()
                || (in_ingest_order
                    && worker
                        .visit_resident(partition, self.desc, self.cancel, &mut *visitor)?
                        .is_break())
            {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Visits every worker's resident `T1` chain blocks and live slots of
    /// `partition` in worker order, returning `Break` once `visitor` stops.
    ///
    /// # Errors
    ///
    /// Propagates `visitor` errors, storage/geometry mismatches, and
    /// cancellation.
    fn visit_resident(
        &self,
        partition: u32,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<ControlFlow<()>> {
        for worker in self.workers {
            if worker
                .visit_resident(partition, self.desc, self.cancel, &mut *visitor)?
                .is_break()
            {
                return Ok(ControlFlow::Break(()));
            }
        }
        Ok(ControlFlow::Continue(()))
    }
}

impl PartitionInput for EnginePartitionInput<'_> {
    fn estimated_records(&self, partition: u32) -> usize {
        self.workers
            .iter()
            .map(|w| w.estimated_records(partition, self.desc, self.cancel))
            .sum()
    }

    /// Visits `partition` worker by worker. An order-sensitive layout reads
    /// each worker's spilled store blocks, then its resident `T1` chain
    /// blocks and live slots, so every key folds in ingest order; every
    /// other layout reads all workers' resident records, then all spilled
    /// blocks. The walk stops once `visitor` returns
    /// `ControlFlow::Break(())`. Cancellation is polled before each worker's
    /// spilled blocks and throughout each resident walk.
    ///
    /// # Errors
    ///
    /// Propagates `visitor` errors, storage/geometry mismatches, and
    /// cancellation.
    fn visit_partition(
        &self,
        partition: u32,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        let stopped = Cell::new(false);
        let mut tracked = |block: &[u64]| {
            let flow = visitor(block)?;
            stopped.set(flow.is_break());
            Ok(flow)
        };
        if self.oldest_first {
            self.visit_spilled(partition, true, &stopped, &mut tracked)
        } else if self.visit_resident(partition, &mut tracked)?.is_continue() {
            self.visit_spilled(partition, false, &stopped, &mut tracked)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
#[path = "resident_tests.rs"]
mod tests;
