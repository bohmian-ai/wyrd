//! Phase-1 worker partitions read in place by the owner merge: the blocks a
//! worker's `T1` spilled into its `BlockStore` during ingest and the
//! partition chains and live table slots still resident in its `T1` storage.
//! Retention groups a worker's live table slots by partition once, in place,
//! so each partition's live records form one contiguous table range and a
//! complete traversal of every partition reads each live slot exactly once.
//! When the fold is order-sensitive (oldest first) the merge reads each
//! worker's spills before that worker's resident records, worker by worker,
//! so every key folds in ingest order; otherwise it reads all resident
//! records first.
//! Owners consume both directly, so a worker's final table and pool are
//! never drained or copied into the store.

use std::cell::Cell;
use std::ops::{ControlFlow, Range};
use std::sync::Arc;

use datafusion::error::Result as DataFusionResult;
use tokio_util::sync::CancellationToken;

use crate::oracle::engine::RecordDesc;
use crate::oracle::engine::block_store::BlockStore;
use crate::oracle::engine::owner::PartitionInput;
use crate::oracle::engine::t1::{OPENED_OVER, T1, T1State, T1View};
use crate::oracle::engine::topk::{CANCEL_POLL_INTERVAL, CancelFlag, check_cancel};
use crate::resources::memory::{RegionDepot, TrackedReservation};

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

/// A worker's suspended `T1`: its pool chains stay in `storage`, read in
/// place through [`T1View`], and its live table slots are grouped by
/// [`group_live_slots`]: table rows `0..state.len` hold them in ascending
/// partition order, each row's partition label beside it.
struct ResidentT1 {
    /// Resident records per partition (chain records plus grouped live
    /// rows), counted once at retention and charged to `storage`'s
    /// reservation. Declared before `storage` so it is freed before that
    /// charge releases.
    records: Box<[usize]>,
    /// Storage the suspended state describes.
    storage: T1StorageGuard,
    /// Suspended `T1` scalars (`buffered` chain records, `len` live slots);
    /// `opened` is [`OPENED_OVER`] once the slots are grouped.
    state: T1State,
}

impl ResidentT1 {
    /// Rows of the grouped table holding `partition`'s live records, found by
    /// binary search over the sorted partition labels of rows `0..len`.
    fn live_rows(&self, view: &T1View<'_>, partition: u32) -> Range<usize> {
        let label = |row| T1::read_u32(view.side_words, 0, row);
        let lo = first_row(0..self.state.len, |row| label(row) < partition);
        lo..first_row(lo..self.state.len, |row| label(row) <= partition)
    }

    /// Counts each partition's resident records once: its chain records
    /// plus its grouped live rows, polling `cancel` before every chain
    /// block. A storage/geometry mismatch counts every resident record in
    /// each partition, so every partition is still visited and that visit
    /// reports the failure.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::Execution`] once
    /// `cancel` fires.
    fn count_records(
        &self,
        desc: &RecordDesc,
        cancel: &CancellationToken,
    ) -> DataFusionResult<Box<[usize]>> {
        let parts = self.state.geo.parts;
        let Ok(view) = T1View::from_state(&self.storage.buf, desc, &self.state) else {
            let all = usize::try_from(self.state.buffered).unwrap_or(usize::MAX);
            return Ok(vec![all.saturating_add(self.state.len); parts].into_boxed_slice());
        };
        (0..parts)
            .map(|p| {
                let p = u32::try_from(p).unwrap_or(u32::MAX);
                let mut records = self.live_rows(&view, p).len();
                let _ = view.visit_chain(p, &mut || check_cancel(cancel), &mut |block| {
                    records += block.len() / desc.words();
                    Ok(ControlFlow::Continue(()))
                })?;
                Ok(records)
            })
            .collect()
    }
}

/// Returns the first row of `rows` where `before` turns `false`; `before`
/// must hold for a (possibly empty) prefix of `rows` only.
fn first_row(rows: Range<usize>, before: impl Fn(usize) -> bool) -> usize {
    let (mut lo, mut hi) = (rows.start, rows.end);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if before(mid) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

/// Swaps table rows `a < b` together with their partition labels.
///
/// # Panics
///
/// Panics if `a >= b` or `b` is not below the table capacity.
fn swap_rows(t1: &mut T1<'_>, a: usize, b: usize) {
    let rw = t1.desc.words();
    let (head, tail) = t1.table_words.split_at_mut(b * rw);
    head[a * rw..(a + 1) * rw].swap_with_slice(&mut tail[..rw]);
    let (pa, pb) = (t1.part_of_slot(a), t1.part_of_slot(b));
    t1.set_part_of_slot(a, pb);
    t1.set_part_of_slot(b, pa);
}

/// Moves rows of `rows` satisfying `front` before the rest, returning the
/// first row that does not satisfy it. `cancel` is polled whenever either
/// cursor reaches a multiple of [`CANCEL_POLL_INTERVAL`], so at most that
/// many rows pass between polls.
///
/// # Errors
///
/// Returns [`datafusion::error::DataFusionError::Execution`] once `cancel`
/// fires; the rows are then partially reordered.
fn split_rows(
    t1: &mut T1<'_>,
    rows: Range<usize>,
    cancel: &CancellationToken,
    front: impl Fn(&T1<'_>, usize) -> bool,
) -> DataFusionResult<usize> {
    let poll = |row: usize| {
        if row.is_multiple_of(CANCEL_POLL_INTERVAL) {
            check_cancel(cancel)
        } else {
            Ok(())
        }
    };
    let (mut lo, mut hi) = (rows.start, rows.end);
    loop {
        poll(lo)?;
        while lo < hi && front(t1, lo) {
            lo += 1;
            poll(lo)?;
        }
        while lo < hi && !front(t1, hi - 1) {
            hi -= 1;
            poll(hi)?;
        }
        if lo == hi {
            return Ok(lo);
        }
        swap_rows(t1, lo, hi - 1);
        lo += 1;
        hi -= 1;
    }
}

/// Sorts `rows` by partition label in place, one label bit per level from
/// bit `bit - 1` down (a binary MSD radix sort with no scratch memory),
/// polling `cancel` as [`split_rows`] does.
///
/// # Errors
///
/// Returns [`datafusion::error::DataFusionError::Execution`] once `cancel`
/// fires.
fn sort_rows(
    t1: &mut T1<'_>,
    rows: Range<usize>,
    bit: u8,
    cancel: &CancellationToken,
) -> DataFusionResult<()> {
    if bit == 0 || rows.len() < 2 {
        return Ok(());
    }
    let mask = 1_u32 << (bit - 1);
    let mid = split_rows(t1, rows.clone(), cancel, |t, row| {
        t.part_of_slot(row) & mask == 0
    })?;
    sort_rows(t1, rows.start..mid, bit - 1, cancel)?;
    sort_rows(t1, mid..rows.end, bit - 1, cancel)
}

/// Groups `state`'s live table slots in `buf` by partition, in place and
/// without allocating: live rows (non-zero sentinel and an in-range label,
/// the slots [`T1View::visit_partition`] can reach) move to rows
/// `0..state.len` sorted by label, and `opened` becomes [`OPENED_OVER`] so
/// the opened-slot list is never read again. One `O(cap)` pass plus
/// `pbits` passes over the live rows; the result is no longer a probeable
/// hash table, so the storage must never be resumed for pushes.
///
/// A table with no live slots is left untouched: a `T1` opened in bypass
/// mode never clears its table, so its sentinels may be dirty. A `buf`
/// shorter than `state`'s geometry is left untouched too; every later view
/// over it reports the mismatch. `cancel` is polled throughout
/// ([`split_rows`]).
///
/// # Errors
///
/// Returns [`datafusion::error::DataFusionError::Execution`] once `cancel`
/// fires; `buf` is then partially reordered and must be discarded.
fn group_live_slots(
    buf: &mut [u64],
    desc: &RecordDesc,
    state: T1State,
    cancel: &CancellationToken,
) -> DataFusionResult<T1State> {
    if state.len == 0 {
        return Ok(state);
    }
    let Ok(mut t1) = T1::resume(buf, desc, state) else {
        return Ok(state);
    };
    let (sentinel, rw, geo) = (desc.sentinel(), desc.words(), state.geo);
    let live = split_rows(&mut t1, 0..geo.cap, cancel, |t, row| {
        t.table_words[row * rw + sentinel] != 0 && (t.part_of_slot(row) as usize) < geo.parts
    })?;
    sort_rows(&mut t1, 0..live, geo.pbits, cancel)?;
    let mut grouped = t1.suspend();
    grouped.len = live;
    grouped.opened = OPENED_OVER;
    Ok(grouped)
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
    /// `storage` beside `store`, without copying them, grouping the live
    /// slots by partition in place ([`group_live_slots`]) and counting each
    /// partition's resident records once, so estimates never walk chains.
    /// The count array (at most `2^PARTITION_MAX_BITS` words) is charged to
    /// `storage`'s reservation. A `T1` holding no records releases `storage`
    /// immediately.
    ///
    /// `state` must come from [`crate::oracle::engine::t1::T1::suspend`] over
    /// `storage` with layout `desc` after the worker's last push. `cancel`
    /// is checked on entry and polled while grouping and counting.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::Execution`] once
    /// `cancel` fires and propagates a refused count-array charge; `store`
    /// and `storage` are released either way.
    pub(crate) fn retain(
        store: BlockStore,
        mut storage: T1StorageGuard,
        state: T1State,
        desc: &RecordDesc,
        cancel: &CancellationToken,
    ) -> DataFusionResult<Self> {
        if state.buffered == 0 && state.len == 0 {
            return Ok(Self {
                store,
                resident: None,
            });
        }
        check_cancel(cancel)?;
        storage.res.try_grow(state.geo.parts * size_of::<usize>())?;
        let state = group_live_slots(&mut storage.buf, desc, state, cancel)?;
        let mut resident = ResidentT1 {
            records: Box::default(),
            storage,
            state,
        };
        resident.records = resident.count_records(desc, cancel)?;
        Ok(Self {
            store,
            resident: Some(resident),
        })
    }

    /// Records left resident in the worker's `T1` (`0` when none).
    pub(crate) fn resident_records(&self) -> u64 {
        self.resident.as_ref().map_or(0, |r| {
            r.state.buffered + u64::try_from(r.state.len).unwrap_or(u64::MAX)
        })
    }

    /// Records in `partition` in `O(1)`: the store's exact count plus the
    /// resident count [`Self::retain`] took (every resident record when the
    /// storage mismatched its geometry, so the partition is still visited
    /// and that visit reports the failure). An out-of-range partition
    /// reports only the store's count.
    fn estimated_records(&self, partition: u32) -> usize {
        let resident = self
            .resident
            .as_ref()
            .and_then(|r| r.records.get(partition as usize).copied());
        self.store.estimated_records(partition) + resident.unwrap_or(0)
    }

    /// Visits `partition`'s resident chain blocks, then its grouped live
    /// table rows as one slice, calling `poll` before each, and returns
    /// `Break` once `visitor` stops. A worker with nothing resident
    /// continues immediately.
    ///
    /// # Errors
    ///
    /// Propagates `poll` and `visitor` errors and a storage/geometry
    /// mismatch.
    fn visit_resident(
        &self,
        partition: u32,
        desc: &RecordDesc,
        poll: &mut dyn FnMut() -> DataFusionResult<()>,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<ControlFlow<()>> {
        let Some(r) = &self.resident else {
            return Ok(ControlFlow::Continue(()));
        };
        let view = T1View::from_state(&r.storage.buf, desc, &r.state)?;
        if view.visit_chain(partition, poll, visitor)?.is_break() {
            return Ok(ControlFlow::Break(()));
        }
        let rows = r.live_rows(&view, partition);
        if rows.is_empty() {
            return Ok(ControlFlow::Continue(()));
        }
        poll()?;
        let rw = desc.words();
        visitor(&view.table_words[rows.start * rw..rows.end * rw])
    }
}

/// [`PartitionInput`] over every worker's [`WorkerPartitions`] in worker
/// order, reading resident `T1` chains and grouped live slots in place
/// without copying blocks.
pub(crate) struct EnginePartitionInput<'a> {
    /// Worker outputs in worker order.
    workers: &'a [WorkerPartitions],
    /// Record layout shared by every worker's `T1`.
    desc: &'a RecordDesc,
    /// The merge's shared lock-free flag: checked against the token at every
    /// partition boundary and polled at every worker and block boundary of
    /// a walk. Borrowed, so building inputs never spawns a watcher.
    cancel: &'a CancelFlag,
    /// Whether each worker's spilled blocks (earlier ingest epochs) are read
    /// before its resident records; derived from `desc` by [`Self::new`].
    oldest_first: bool,
}

impl<'a> EnginePartitionInput<'a> {
    /// Reads `workers` under `desc`, polling the merge's shared `cancel`
    /// (created once per merge, never per input). A layout holding a slot that folds oldest first
    /// ([`crate::oracle::engine::SlotKind::folds_oldest_first`]), such as a
    /// floating sum or average, reads in ingest order; every other layout
    /// reads resident records first, then spilled blocks.
    pub(crate) fn new(
        workers: &'a [WorkerPartitions],
        desc: &'a RecordDesc,
        cancel: &'a CancelFlag,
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
    /// order, calling `poll` before each worker, and returns once `visitor`
    /// stops. With `in_ingest_order`, each worker's resident records follow
    /// its own spilled blocks before the next worker starts.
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
        poll: &mut dyn FnMut() -> DataFusionResult<()>,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        for worker in self.workers {
            poll()?;
            worker.store.visit_partition(partition, &mut *visitor)?;
            if stopped.get()
                || (in_ingest_order
                    && worker
                        .visit_resident(partition, self.desc, &mut *poll, &mut *visitor)?
                        .is_break())
            {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Visits every worker's resident `T1` chain blocks and grouped live
    /// slots of `partition` in worker order, returning `Break` once
    /// `visitor` stops.
    ///
    /// # Errors
    ///
    /// Propagates `visitor` errors, storage/geometry mismatches, and
    /// cancellation.
    fn visit_resident(
        &self,
        partition: u32,
        poll: &mut dyn FnMut() -> DataFusionResult<()>,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<ControlFlow<()>> {
        for worker in self.workers {
            if worker
                .visit_resident(partition, self.desc, &mut *poll, &mut *visitor)?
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
            .map(|w| w.estimated_records(partition))
            .sum()
    }

    /// Visits `partition` worker by worker. An order-sensitive layout reads
    /// each worker's spilled store blocks, then its resident `T1` chain
    /// blocks and live slots, so every key folds in ingest order; every
    /// other layout reads all workers' resident records, then all spilled
    /// blocks. The walk stops once `visitor` returns
    /// `ControlFlow::Break(())`. Cancellation is checked against the token
    /// on entry ([`CancelFlag::check_boundary`]), so a cancel is seen even
    /// before the flag's watcher runs, then polled through
    /// [`CancelFlag::check_hot`] before each worker's spilled blocks and
    /// before each resident chain block and live range.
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
        self.cancel.check_boundary()?;
        let stopped = Cell::new(false);
        let mut tracked = |block: &[u64]| {
            let flow = visitor(block)?;
            stopped.set(flow.is_break());
            Ok(flow)
        };
        let mut polls = 0_usize;
        let mut poll = || {
            polls += 1;
            self.cancel.check_hot(polls)
        };
        if self.oldest_first {
            self.visit_spilled(partition, true, &stopped, &mut poll, &mut tracked)
        } else if self
            .visit_resident(partition, &mut poll, &mut tracked)?
            .is_continue()
        {
            self.visit_spilled(partition, false, &stopped, &mut poll, &mut tracked)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
#[path = "resident_tests.rs"]
mod tests;
