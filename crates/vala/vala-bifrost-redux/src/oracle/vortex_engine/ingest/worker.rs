//! Worker-local L2 pre-aggregation table and runtime-partitioned scatter
//! lifecycle for generic [`GroupKey`] types.

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;

use crate::oracle::hash_partition::PartitionPlan;
use crate::oracle::memory::{flat_tag_table_next_growth_peak, vec_growth_bytes_for};

use super::super::agg_state::{
    AccSlot, AggKind, PreResolvedDictAgg, ResolvedSegment, RowSelection, ScatterSpec,
};
use super::super::german_str::{
    BorrowedDict, HashedGermanStr, StrArena, StrStore, mix_u64, mix_u128, table_hash,
};
use super::super::key_layout::GroupKey;
use super::super::memory::TrackedReservation;
use super::super::partitions::{FlushedPart, PartitionScatter, SWWC_MAX_BUCKETS};
use super::super::vector::WorkerScratch;
use super::composite::{
    CompositeIngestStats, CompositeLayout, CompositeProbe, CompositeRows, FixedIngestPlan,
};
use super::dictionary::RedecodeCtx;
use super::{INGEST_L2_MAX_ENTRIES, SegmentWorkBufs};

/// Fixed-width integer [`GroupKey`] supporting static extraction from packed
/// `u128` words and register-only hashing.
pub(crate) trait FixedIntKey: GroupKey + Eq {
    /// Extracts `Self` from a packed `u128` key word.
    fn from_u128_word(word: u128) -> Self;

    /// Computes the 64-bit hash of `self` without touching string storage.
    fn hash_fixed(self) -> u64;
}

impl FixedIntKey for u32 {
    #[inline]
    fn from_u128_word(word: u128) -> Self {
        Self::try_from(word).expect("FixedU32 key fits in u32")
    }

    #[inline]
    fn hash_fixed(self) -> u64 {
        mix_u64(u64::from(self))
    }
}

impl FixedIntKey for u64 {
    #[inline]
    fn from_u128_word(word: u128) -> Self {
        Self::try_from(word).expect("FixedU64 key fits in u64")
    }

    #[inline]
    fn hash_fixed(self) -> u64 {
        mix_u64(self)
    }
}

impl FixedIntKey for u128 {
    #[inline]
    fn from_u128_word(word: u128) -> Self {
        word
    }

    #[inline]
    fn hash_fixed(self) -> u64 {
        mix_u128(self)
    }
}

/// Burst width for ingest SWWC staging (`<= 64` partitions uses stack staging;
/// `> 64` partitions uses pre-admitted reusable heap staging).
pub(crate) const INGEST_SWWC_BURST: usize = 4;

/// Reusable heap-backed SWWC staging buffers retained by [`WorkerKeyState`]
/// only when `partition_plan.num_partitions() > SWWC_MAX_BUCKETS`, avoiding
/// per-segment heap allocations at high partition fanout (`128..=2,048`).
struct SwwcHeapScratch<K: GroupKey> {
    /// Per-partition staged keys (`num_partitions × INGEST_SWWC_BURST`).
    buf: Vec<[K; INGEST_SWWC_BURST]>,
    /// Per-partition staged RLE run lengths (`num_partitions × INGEST_SWWC_BURST`).
    rle_lens: Vec<[u16; INGEST_SWWC_BURST]>,
    /// Number of staged entries per partition (`0..INGEST_SWWC_BURST`).
    lens: Vec<u8>,
}

impl<K: GroupKey> SwwcHeapScratch<K> {
    /// Computes the exact heap byte footprint for `num_partitions` staging slots.
    #[inline]
    const fn required_bytes(num_partitions: usize, with_rle: bool) -> usize {
        let key_bytes = num_partitions.saturating_mul(size_of::<[K; INGEST_SWWC_BURST]>());
        let rle_bytes = if with_rle {
            num_partitions.saturating_mul(size_of::<[u16; INGEST_SWWC_BURST]>())
        } else {
            0
        };
        key_bytes
            .saturating_add(rle_bytes)
            .saturating_add(num_partitions)
    }

    /// Allocates zero-initialized heap staging buffers for `num_partitions`.
    fn new(num_partitions: usize, with_rle: bool) -> Self {
        Self {
            buf: vec![[K::ZERO; INGEST_SWWC_BURST]; num_partitions],
            rle_lens: if with_rle {
                vec![[0; INGEST_SWWC_BURST]; num_partitions]
            } else {
                Vec::new()
            },
            lens: vec![0; num_partitions],
        }
    }

    /// Returns heap bytes currently retained by these staging vectors.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.buf
            .capacity()
            .saturating_mul(size_of::<[K; INGEST_SWWC_BURST]>())
            .saturating_add(
                self.rle_lens
                    .capacity()
                    .saturating_mul(size_of::<[u16; INGEST_SWWC_BURST]>()),
            )
            .saturating_add(self.lens.capacity())
    }
}

/// Storage backing for [`IngestSwwcStage`]: stack-allocated for `<= 64`
/// partitions, heap-backed for `> 64` partitions (up to `2,048`).
enum SwwcKeyStorage<K: GroupKey> {
    /// Stack-resident staging (`<= SWWC_MAX_BUCKETS` partitions).
    Stack {
        /// Per-partition staged keys.
        buf: [[K; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
        /// Staged entry counts per partition.
        lens: [u8; SWWC_MAX_BUCKETS],
    },
    /// Heap-resident staging (`> SWWC_MAX_BUCKETS` partitions).
    Heap(SwwcHeapScratch<K>),
}

/// Software write-combining (SWWC) staging buffer for non-RLE key scatter
/// (such as inline-payload `u128` scatter), flushing `INGEST_SWWC_BURST`-key
/// bursts into [`WorkerKeyState`].
pub(crate) struct IngestSwwcStage<K: GroupKey> {
    /// Runtime partition plan governing routing mask and partition count.
    plan: PartitionPlan,
    /// Stack (`<= 64`) or heap (`> 64`) staging storage.
    storage: SwwcKeyStorage<K>,
}

impl<K: GroupKey> IngestSwwcStage<K> {
    /// Creates an empty [`IngestSwwcStage`] sized for `plan`.
    #[inline]
    pub(crate) fn new(plan: PartitionPlan) -> Self {
        let storage = if plan.num_partitions() <= SWWC_MAX_BUCKETS {
            SwwcKeyStorage::Stack {
                buf: [[K::ZERO; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
                lens: [0; SWWC_MAX_BUCKETS],
            }
        } else {
            SwwcKeyStorage::Heap(SwwcHeapScratch::new(plan.num_partitions(), false))
        };
        Self { plan, storage }
    }

    /// Creates an [`IngestSwwcStage`] reusing `state`'s pre-admitted heap
    /// staging when `plan.num_partitions() > SWWC_MAX_BUCKETS`.
    ///
    /// Returns `None` if heap scratch admission fails (the refusal is recorded
    /// in `state.oom_err` before any heap allocation occurs).
    #[inline]
    fn from_state(state: &mut WorkerKeyState<K>) -> Option<Self> {
        let plan = state.partition_plan;
        if plan.num_partitions() <= SWWC_MAX_BUCKETS {
            Some(Self::new(plan))
        } else {
            let scratch = state.take_or_alloc_swwc_heap(false)?;
            Some(Self {
                plan,
                storage: SwwcKeyStorage::Heap(scratch),
            })
        }
    }

    /// Stages one key routed by `hash` into its partition slot, flushing a
    /// full [`INGEST_SWWC_BURST`]-key burst to `state` when the slot fills.
    #[inline]
    pub(crate) fn push(&mut self, key: K, hash: u64, state: &mut WorkerKeyState<K>) {
        let p = self.plan.partition_for_hash(hash);
        let (buf_slot, len_slot) = match &mut self.storage {
            SwwcKeyStorage::Stack { buf, lens } => (&mut buf[p], &mut lens[p]),
            SwwcKeyStorage::Heap(h) => (&mut h.buf[p], &mut h.lens[p]),
        };
        let cur = usize::from(*len_slot);
        buf_slot[cur] = key;
        if cur + 1 == INGEST_SWWC_BURST {
            state.push_scatter_keys_burst(p, buf_slot);
            *len_slot = 0;
        } else {
            *len_slot = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }

    /// Flushes all partial-burst remainders into `state`, returning any heap
    /// staging buffer back to `state` for zero-allocation reuse.
    #[inline]
    pub(crate) fn flush(self, state: &mut WorkerKeyState<K>) {
        let num_parts = self.plan.num_partitions();
        match self.storage {
            SwwcKeyStorage::Stack { buf, lens } => {
                for (p, &cnt) in lens.iter().enumerate().take(num_parts) {
                    let n = usize::from(cnt);
                    if n > 0 {
                        state.push_scatter_keys_burst(p, &buf[p][..n]);
                    }
                }
            }
            SwwcKeyStorage::Heap(mut h) => {
                for (p, cnt) in h.lens.iter_mut().enumerate().take(num_parts) {
                    let n = usize::from(*cnt);
                    if n > 0 {
                        state.push_scatter_keys_burst(p, &h.buf[p][..n]);
                        *cnt = 0;
                    }
                }
                state.return_swwc_heap(h);
            }
        }
    }
}

/// SWWC staging buffer for pre-collapsed `(key, run_len)` RLE runs, flushing
/// [`INGEST_SWWC_BURST`]-entry bursts directly into
/// [`WorkerKeyState::push_scatter_rle_burst`] with zero per-bucket equality
/// checks.
///
/// Uses stack-resident staging when `plan.num_partitions() <= SWWC_MAX_BUCKETS`
/// and pre-admitted reusable heap staging when `num_partitions > SWWC_MAX_BUCKETS`.
pub(crate) struct IngestSwwcRunStage<K: GroupKey> {
    /// Runtime partition plan governing routing mask and partition count.
    plan: PartitionPlan,
    /// Stack-resident staged keys (`<= SWWC_MAX_BUCKETS` partitions).
    stack_buf: [[K; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
    /// Stack-resident staged RLE run lengths (`<= SWWC_MAX_BUCKETS` partitions).
    stack_rle: [[u16; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
    /// Stack-resident staged entry counts (`<= SWWC_MAX_BUCKETS` partitions).
    stack_lens: [u8; SWWC_MAX_BUCKETS],
    /// Heap-resident staging used only when `num_partitions > SWWC_MAX_BUCKETS`.
    heap: Option<SwwcHeapScratch<K>>,
}

impl<K: GroupKey> IngestSwwcRunStage<K> {
    /// Creates an empty [`IngestSwwcRunStage`] sized for `plan`.
    #[cfg(test)]
    #[inline]
    pub(crate) fn new(plan: PartitionPlan) -> Self {
        let heap = (plan.num_partitions() > SWWC_MAX_BUCKETS)
            .then(|| SwwcHeapScratch::new(plan.num_partitions(), true));
        Self {
            plan,
            stack_buf: [[K::ZERO; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
            stack_rle: [[0; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
            stack_lens: [0; SWWC_MAX_BUCKETS],
            heap,
        }
    }

    /// Creates an [`IngestSwwcRunStage`] reusing `state`'s pre-admitted heap
    /// staging when `plan.num_partitions() > SWWC_MAX_BUCKETS`.
    ///
    /// Returns `None` if heap scratch admission fails (the refusal is recorded
    /// in `state.oom_err` before any heap allocation occurs).
    #[inline]
    pub(crate) fn from_state(state: &mut WorkerKeyState<K>) -> Option<Self> {
        let plan = state.partition_plan;
        let heap = if plan.num_partitions() > SWWC_MAX_BUCKETS {
            Some(state.take_or_alloc_swwc_heap(true)?)
        } else {
            None
        };
        Some(Self {
            plan,
            stack_buf: [[K::ZERO; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
            stack_rle: [[0; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
            stack_lens: [0; SWWC_MAX_BUCKETS],
            heap,
        })
    }

    /// Stages one pre-collapsed `(key, run_len)` run routed by `hash`, flushing
    /// a full [`INGEST_SWWC_BURST`]-entry burst to `state` when the slot fills.
    #[inline]
    pub(crate) fn push_run(
        &mut self,
        key: K,
        hash: u64,
        run_len: u16,
        state: &mut WorkerKeyState<K>,
    ) {
        let p = self.plan.partition_for_hash(hash);
        let (buf_slot, rle_slot, len_slot) = match &mut self.heap {
            Some(h) => (&mut h.buf[p], &mut h.rle_lens[p], &mut h.lens[p]),
            None => (
                &mut self.stack_buf[p],
                &mut self.stack_rle[p],
                &mut self.stack_lens[p],
            ),
        };
        let cur = usize::from(*len_slot);
        buf_slot[cur] = key;
        rle_slot[cur] = run_len;
        if cur + 1 == INGEST_SWWC_BURST {
            state.push_scatter_rle_burst(p, buf_slot, rle_slot);
            *len_slot = 0;
        } else {
            *len_slot = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }

    /// Flushes all partial-burst remainders into `state`, returning any heap
    /// staging buffer back to `state` for zero-allocation reuse.
    #[inline]
    pub(crate) fn flush(self, state: &mut WorkerKeyState<K>) {
        let num_parts = self.plan.num_partitions();
        match self.heap {
            Some(mut h) => {
                for (p, cnt) in h.lens.iter_mut().enumerate().take(num_parts) {
                    let n = usize::from(*cnt);
                    if n > 0 {
                        state.push_scatter_rle_burst(p, &h.buf[p][..n], &h.rle_lens[p][..n]);
                        *cnt = 0;
                    }
                }
                state.return_swwc_heap(h);
            }
            None => {
                for (p, &cnt) in self.stack_lens.iter().enumerate().take(num_parts) {
                    let n = usize::from(cnt);
                    if n > 0 {
                        state.push_scatter_rle_burst(
                            p,
                            &self.stack_buf[p][..n],
                            &self.stack_rle[p][..n],
                        );
                    }
                }
            }
        }
    }
}

/// SWWC staging buffer with L1 consecutive-key RLE collapsing for count-only
/// (`cols.is_empty()`) ingest scatter.
///
/// Uses stack-resident staging when `plan.num_partitions() <= SWWC_MAX_BUCKETS`
/// and pre-admitted reusable heap staging when `num_partitions > SWWC_MAX_BUCKETS`.
pub(crate) struct IngestRleSwwcStage<K: GroupKey> {
    /// Runtime partition plan governing routing mask and partition count.
    plan: PartitionPlan,
    /// Stack-resident staged keys (`<= SWWC_MAX_BUCKETS` partitions).
    stack_buf: [[K; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
    /// Stack-resident staged RLE run lengths (`<= SWWC_MAX_BUCKETS` partitions).
    stack_rle: [[u16; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
    /// Stack-resident staged entry counts (`<= SWWC_MAX_BUCKETS` partitions).
    stack_lens: [u8; SWWC_MAX_BUCKETS],
    /// Heap-resident staging used only when `num_partitions > SWWC_MAX_BUCKETS`.
    heap: Option<SwwcHeapScratch<K>>,
}

impl<K: GroupKey> IngestRleSwwcStage<K> {
    /// Creates an empty [`IngestRleSwwcStage`] sized for `plan`.
    #[cfg(test)]
    #[inline]
    pub(crate) fn new(plan: PartitionPlan) -> Self {
        let heap = (plan.num_partitions() > SWWC_MAX_BUCKETS)
            .then(|| SwwcHeapScratch::new(plan.num_partitions(), true));
        Self {
            plan,
            stack_buf: [[K::ZERO; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
            stack_rle: [[0; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
            stack_lens: [0; SWWC_MAX_BUCKETS],
            heap,
        }
    }

    /// Creates an [`IngestRleSwwcStage`] reusing `state`'s pre-admitted heap
    /// staging when `plan.num_partitions() > SWWC_MAX_BUCKETS`.
    ///
    /// Returns `None` if heap scratch admission fails (the refusal is recorded
    /// in `state.oom_err` before any heap allocation occurs).
    #[inline]
    fn from_state(state: &mut WorkerKeyState<K>) -> Option<Self> {
        let plan = state.partition_plan;
        let heap = if plan.num_partitions() > SWWC_MAX_BUCKETS {
            Some(state.take_or_alloc_swwc_heap(true)?)
        } else {
            None
        };
        Some(Self {
            plan,
            stack_buf: [[K::ZERO; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
            stack_rle: [[0; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
            stack_lens: [0; SWWC_MAX_BUCKETS],
            heap,
        })
    }

    /// Stages one count-only row routed by `hash`, collapsing consecutive
    /// identical keys in L1 and flushing [`INGEST_SWWC_BURST`]-entry bursts
    /// into `state`.
    #[inline]
    pub(crate) fn push(
        &mut self,
        key: K,
        hash: u64,
        store: &StrStore<'_>,
        state: &mut WorkerKeyState<K>,
    ) {
        let p = self.plan.partition_for_hash(hash);
        let (buf_slot, rle_slot, len_slot) = match &mut self.heap {
            Some(h) => (&mut h.buf[p], &mut h.rle_lens[p], &mut h.lens[p]),
            None => (
                &mut self.stack_buf[p],
                &mut self.stack_rle[p],
                &mut self.stack_lens[p],
            ),
        };
        let cur = usize::from(*len_slot);
        if cur > 0 && buf_slot[cur - 1].eq_key(key, store) && rle_slot[cur - 1] < u16::MAX {
            rle_slot[cur - 1] += 1;
            return;
        }
        buf_slot[cur] = key;
        rle_slot[cur] = 1;
        if cur + 1 == INGEST_SWWC_BURST {
            state.push_scatter_rle_burst(p, buf_slot, rle_slot);
            *len_slot = 0;
        } else {
            *len_slot = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }

    /// Flushes all partial-burst remainders into `state`, returning any heap
    /// staging buffer back to `state` for zero-allocation reuse.
    #[inline]
    pub(crate) fn flush(self, state: &mut WorkerKeyState<K>) {
        let num_parts = self.plan.num_partitions();
        match self.heap {
            Some(mut h) => {
                for (p, cnt) in h.lens.iter_mut().enumerate().take(num_parts) {
                    let n = usize::from(*cnt);
                    if n > 0 {
                        state.push_scatter_rle_burst(p, &h.buf[p][..n], &h.rle_lens[p][..n]);
                        *cnt = 0;
                    }
                }
                state.return_swwc_heap(h);
            }
            None => {
                for (p, &cnt) in self.stack_lens.iter().enumerate().take(num_parts) {
                    let n = usize::from(cnt);
                    if n > 0 {
                        state.push_scatter_rle_burst(
                            p,
                            &self.stack_buf[p][..n],
                            &self.stack_rle[p][..n],
                        );
                    }
                }
            }
        }
    }
}

/// Reuses one destination index across source blocks, draining only touched slots.
pub(super) struct RedecodeStage<T> {
    /// At most one output block per destination for the current source.
    slots: Vec<Option<T>>,
    /// Occupied indices in first-visit order.
    touched: Vec<usize>,
}

impl<T> RedecodeStage<T> {
    /// Includes the original run lengths that keep appended blocks out of the scan.
    fn directory_bytes(parts: usize) -> usize {
        parts * (size_of::<Option<T>>() + 2 * size_of::<usize>())
    }

    /// Allocates the index once for this reconciliation.
    fn new(parts: usize) -> Self {
        #[cfg(test)]
        ACCOUNTING_VISITS.update(|n| n + parts);
        Self {
            slots: (0..parts).map(|_| None).collect(),
            touched: Vec::with_capacity(parts),
        }
    }

    /// Reports whether the next row needs a fresh payload directory.
    pub(super) fn is_vacant(&self, part: usize) -> bool {
        self.slots[part].is_none()
    }

    /// Creates a block only on its first incoming row.
    pub(super) fn destination(&mut self, part: usize, create: impl FnOnce() -> T) -> &mut T {
        self.slots[part].get_or_insert_with(|| {
            self.touched.push(part);
            create()
        })
    }

    /// Transfers each populated block and resets its slot.
    ///
    /// # Panics
    /// A touched index must still own its block.
    pub(super) fn drain(&mut self) -> impl Iterator<Item = (usize, T)> {
        self.touched
            .drain(..)
            .map(|p| (p, self.slots[p].take().expect("touched destination")))
    }
}

/// Completed ingest chunks extracted from one worker for handoff to the merge stage.
pub(crate) struct FinishedWorkerParts<K: GroupKey> {
    /// Pre-aggregated L2-flushed chunks per runtime radix partition.
    pub(crate) flushed: Vec<Vec<FlushedPart<K>>>,
    /// Raw scattered chunks per runtime radix partition.
    pub(crate) scattered: Vec<Vec<PartitionScatter<K>>>,
    /// Optional 1-slot `NULL` side accumulator for single-column nullable fixed keys.
    pub(crate) null_acc: Option<Vec<AccSlot>>,
}

/// Worker-local ingest state for a generic [`GroupKey`] `K`.
///
/// Begins in L2 pre-aggregation mode (`<= INGEST_L2_MAX_ENTRIES` distinct keys)
/// with a 1-register consecutive-key RLE cache. On overflow, transitions once
/// through [`Self::enter_scatter_mode`] into runtime-partitioned chunked
/// scatter streams sized by [`PartitionPlan`].
pub(crate) struct WorkerKeyState<K: GroupKey> {
    /// Open-addressed L2 pre-aggregation table mapping `table_hash(h)` to slot index.
    l2_table: FlatTagTable<u32>,
    /// Distinct keys stored in the L2 pre-aggregation table.
    l2_keys: Vec<K>,
    /// Precomputed 64-bit hashes aligned with [`Self::l2_keys`].
    l2_hashes: Vec<u64>,
    /// Flat row-major L2 accumulator slots (`l2_keys.len() * num_aggs`).
    l2_accs: Vec<AccSlot>,
    /// 1-register consecutive-key RLE cache `(last_key, last_l2_slot)`.
    rle_last: Option<(K, usize)>,
    /// `true` once the L2 table overflowed and this worker switched to scatter mode.
    scattered_mode: bool,
    /// Runtime hash-partitioning plan governing partition fanout and block sizing.
    partition_plan: PartitionPlan,
    /// Logical plain and RLE block limits, independent of pooled buffer rounding.
    block_records: [usize; 2],
    /// Pre-aggregated chunks flushed from L2 per radix partition.
    flushed_parts: Vec<Vec<FlushedPart<K>>>,
    /// Completed byte-sized scatter blocks per radix partition.
    completed_scatter_parts: Vec<Vec<PartitionScatter<K>>>,
    /// Active scatter block per radix partition.
    scatter_parts: Vec<PartitionScatter<K>>,
    /// Lazily allocated reusable heap SWWC staging when `num_partitions > 64`.
    swwc_heap: Option<SwwcHeapScratch<K>>,
    /// Dedicated 1-slot `NULL` side accumulator for single-column nullable fixed keys.
    null_acc: Option<Vec<AccSlot>>,
    /// Number of aggregate expressions per group (`aggs.len()`).
    num_aggs: usize,
    /// Maximum distinct entries retained in the worker-local L2 hash table
    /// before flushing and transitioning to radix scatter mode.
    l2_max_entries: usize,
    /// Optional per-worker pre-admission reservation charged BEFORE checking
    /// out new scatter blocks from [`crate::oracle::memory::oracle_region_depot`]
    /// and released once the batch-level [`TrackedReservation`] reconciles.
    scatter_res: Option<MemoryReservation>,
    /// Deferred `ResourcesExhausted` error recorded when [`Self::roll_scatter_block`]
    /// fails pre-admission inside an infallible inner row loop.
    oom_err: Option<DataFusionError>,
}

impl<K: GroupKey> WorkerKeyState<K> {
    /// Creates a new [`WorkerKeyState`] for `aggs` and `scatter_spec` using
    /// [`PartitionPlan::default_plan`].
    #[cfg(test)]
    pub(crate) fn new(aggs: &[AggKind], scatter_spec: &ScatterSpec) -> Self {
        Self::new_with_plan(aggs, scatter_spec, None, PartitionPlan::default_plan())
            .expect("test worker directories fit")
    }

    /// Creates a new [`WorkerKeyState`] for `aggs` and `scatter_spec` with an
    /// optional [`MemoryPool`] using [`PartitionPlan::default_plan`].
    #[cfg(test)]
    pub(crate) fn new_with_pool(
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        pool: Option<&std::sync::Arc<dyn MemoryPool>>,
    ) -> Self {
        Self::new_with_plan(aggs, scatter_spec, pool, PartitionPlan::default_plan())
            .expect("test worker directories fit")
    }

    /// Creates a new [`WorkerKeyState`] for `aggs`, `scatter_spec`, optional
    /// `pool`, and explicit runtime `partition_plan`.
    ///
    /// # Errors
    /// Returns a pool refusal before allocating the partition directories.
    pub(crate) fn new_with_plan(
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        pool: Option<&std::sync::Arc<dyn MemoryPool>>,
        partition_plan: PartitionPlan,
    ) -> DataFusionResult<Self> {
        let mut scatter_res =
            pool.map(|p| MemoryConsumer::new("VortexAggregateExec[scatter_preadmit]").register(p));
        let num_parts = partition_plan.num_partitions();
        if let Some(res) = &mut scatter_res {
            res.try_grow(Self::directory_bytes(num_parts, scatter_spec.cols.len()))?;
        }
        let scatter_parts: Vec<_> = (0..num_parts)
            .map(|_| PartitionScatter::<K>::new(scatter_spec))
            .collect();
        let block_records = [false, true].map(|rle| {
            partition_plan.block_records(PartitionScatter::row_width_bytes(&scatter_parts[0], rle))
        });
        Ok(Self {
            l2_table: FlatTagTable::new(),
            l2_keys: Vec::new(),
            l2_hashes: Vec::new(),
            l2_accs: Vec::new(),
            rle_last: None,
            scattered_mode: false,
            partition_plan,
            flushed_parts: (0..num_parts).map(|_| Vec::new()).collect(),
            completed_scatter_parts: (0..num_parts).map(|_| Vec::new()).collect(),
            block_records,
            scatter_parts,
            swwc_heap: None,
            null_acc: None,
            num_aggs: aggs.len(),
            l2_max_entries: INGEST_L2_MAX_ENTRIES,
            scatter_res,
            oom_err: None,
        })
    }

    /// Includes the active column descriptors owned by each directory entry.
    pub(super) fn directory_bytes(parts: usize, columns: usize) -> usize {
        parts
            * (size_of::<Vec<FlushedPart<K>>>()
                + size_of::<Vec<PartitionScatter<K>>>()
                + size_of::<PartitionScatter<K>>()
                + columns * size_of::<super::super::agg_state::TypedScatterCol>())
    }

    /// Creates the optional empty-string lane only after successful admission.
    ///
    /// # Errors
    /// Propagates refusal without publishing a partially allocated lane.
    pub(super) fn empty_lane<'a>(
        lane: &'a mut Option<Box<Self>>,
        aggs: &[AggKind],
        spec: &ScatterSpec,
        pool: Option<&std::sync::Arc<dyn MemoryPool>>,
        plan: PartitionPlan,
    ) -> DataFusionResult<&'a mut Self> {
        Ok(match lane {
            Some(state) => state,
            None => lane.insert(Box::new(Self::new_with_plan(aggs, spec, pool, plan)?)),
        })
    }

    /// Returns the runtime [`PartitionPlan`] governing this worker's partitions.
    #[inline]
    #[must_use]
    pub(crate) const fn partition_plan(&self) -> PartitionPlan {
        self.partition_plan
    }

    /// Borrows or lazily allocates reusable heap SWWC staging for high-fanout
    /// plans (`num_partitions > SWWC_MAX_BUCKETS`), pre-admitting its capacity
    /// against [`Self::scatter_res`] when present.
    ///
    /// On admission refusal, restores any previously valid [`Self::swwc_heap`],
    /// records the error in [`Self::oom_err`], and returns `None` without
    /// resizing or allocating heap buffers.
    fn take_or_alloc_swwc_heap(&mut self, with_rle: bool) -> Option<SwwcHeapScratch<K>> {
        let num_parts = self.partition_plan.num_partitions();
        if let Some(mut scratch) = self.swwc_heap.take() {
            if with_rle && scratch.rle_lens.len() < num_parts {
                let extra = num_parts.saturating_mul(size_of::<[u16; INGEST_SWWC_BURST]>());
                if let Some(res) = self.scatter_res.as_mut()
                    && let Err(err) = res.try_grow(extra)
                {
                    self.oom_err = Some(err);
                    self.swwc_heap = Some(scratch);
                    return None;
                }
                scratch.rle_lens.resize(num_parts, [0; INGEST_SWWC_BURST]);
            }
            return Some(scratch);
        }
        let need = SwwcHeapScratch::<K>::required_bytes(num_parts, with_rle);
        if let Some(res) = self.scatter_res.as_mut()
            && let Err(err) = res.try_grow(need)
        {
            self.oom_err = Some(err);
            return None;
        }
        Some(SwwcHeapScratch::new(num_parts, with_rle))
    }

    /// Returns a reusable heap SWWC staging buffer to this worker state.
    #[inline]
    fn return_swwc_heap(&mut self, scratch: SwwcHeapScratch<K>) {
        self.swwc_heap = Some(scratch);
    }

    /// Overrides the worker-local L2 hash table entry bound, allowing sparse
    /// fixed-width numeric keys to stay in direct bounded-hash L2 mode within
    /// the per-worker dense memory budget before transitioning to radix
    /// scatter. When `max_entries == 0`, transitions immediately to scatter
    /// mode so even a single oversized group is never forced into L2.
    #[inline]
    #[must_use]
    pub(crate) fn with_l2_max_entries(mut self, max_entries: usize) -> Self {
        self.l2_max_entries = max_entries;
        if max_entries == 0 {
            self.scattered_mode = true;
        }
        self
    }

    /// Returns `true` if a deferred `ResourcesExhausted` error has been
    /// recorded during L2 or scatter memory pre-admission.
    #[inline]
    #[must_use]
    pub(crate) fn has_oom_err(&self) -> bool {
        self.oom_err.is_some()
    }

    /// Returns a mutable slice over the worker's flat row-major L2 accumulator
    /// slots (`l2_keys.len() * num_aggs`).
    #[inline]
    pub(crate) fn l2_accs_mut(&mut self) -> &mut [AccSlot] {
        &mut self.l2_accs
    }

    /// Returns the number of aggregate expressions per group (`aggs.len()`).
    #[inline]
    #[must_use]
    pub(crate) fn num_aggs(&self) -> usize {
        self.num_aggs
    }

    /// Returns the number of scatter pre-admission bytes currently held in
    /// [`Self::scatter_res`].
    #[inline]
    #[must_use]
    pub(crate) fn scatter_preadmit_bytes(&self) -> usize {
        self.scatter_res.as_ref().map_or(0, MemoryReservation::size)
    }

    /// Shrinks up to `bytes` from [`Self::scatter_res`], returning the actual
    /// number of bytes released.
    #[inline]
    pub(crate) fn shrink_scatter_preadmit(&mut self, bytes: usize) -> usize {
        let Some(res) = &mut self.scatter_res else {
            return 0;
        };
        let to_shrink = bytes.min(res.size());
        if to_shrink > 0 {
            res.shrink(to_shrink);
        }
        to_shrink
    }

    /// Retires staging and splits block and list storage from the outer directories when the worker holds
    /// non-zero bytes so [`super::super::memory::IngestReservationPool`] retains
    /// ownership through Phase 2 merge with zero transfer peak or gap.
    #[inline]
    pub(crate) fn take_scatter_reservation(&mut self) -> Option<TrackedReservation> {
        let res = self.scatter_res.as_ref()?;
        if let Some(scratch) = self.swwc_heap.take() {
            let bytes = scratch.allocated_bytes();
            drop(scratch);
            res.shrink(bytes);
        }
        let columns = self.scatter_parts[0].cols.len();
        let mut directories = Self::directory_bytes(self.scatter_parts.len(), columns);
        if columns != 0 {
            // A populated block takes its column descriptors into merge.
            for block in &self.scatter_parts {
                if !block.keys.is_empty() {
                    directories -= size_of_val(block.cols.as_slice());
                }
            }
        }
        let payload = res.size().saturating_sub(directories);
        (payload > 0).then(|| TrackedReservation::from_reservation(res.split(payload)))
    }

    /// Keeps the remaining directory charge live while assembly consumes
    /// the worker's outer vectors after the payload has been transferred.
    pub(in crate::oracle::vortex_engine) fn take_directory_reservation(
        &mut self,
    ) -> Option<MemoryReservation> {
        self.scatter_res.take()
    }

    /// Charges replacement capacity to the shared segment scratch before
    /// allocation. The old buffer stays covered until reallocation completes.
    ///
    /// # Errors
    ///
    /// Leaves the vector unchanged if the query pool refuses growth.
    #[inline]
    pub(super) fn try_reserve_scratch_vec<T>(
        &self,
        scratch: &mut Option<MemoryReservation>,
        vec: &mut Vec<T>,
        needed: usize,
    ) -> DataFusionResult<()> {
        if vec.capacity() >= needed {
            vec.clear();
            return Ok(());
        }
        let cur_bytes = vec.capacity().saturating_mul(size_of::<T>());
        let target_cap = needed.max(vec.capacity().saturating_mul(2));
        let new_bytes = target_cap.saturating_mul(size_of::<T>());
        if let Some(res) = &self.scatter_res {
            scratch
                .get_or_insert_with(|| res.new_empty())
                .try_grow(new_bytes)?;
        }
        vec.clear();
        vec.reserve_exact(target_cap);
        if let Some(res) = scratch
            && cur_bytes > 0
        {
            res.shrink(cur_bytes);
        }
        Ok(())
    }

    /// Takes and propagates any deferred `ResourcesExhausted` error recorded
    /// during L2 flush or scatter block admission.
    ///
    /// # Errors
    ///
    /// Returns the recorded [`DataFusionError::ResourcesExhausted`] if a
    /// flush directory or scatter block failed memory pre-admission.
    #[inline]
    pub(crate) fn take_oom_err(&mut self) -> DataFusionResult<()> {
        if let Some(err) = self.oom_err.take() {
            return Err(err);
        }
        Ok(())
    }

    /// Returns `true` when this worker has transitioned out of L2 pre-aggregation
    /// into partitioned scatter mode.
    #[inline]
    pub(crate) fn is_scattered(&self) -> bool {
        self.scattered_mode
    }

    /// Returns the maximum number of aggregate payload columns across all
    /// active and completed scatter blocks (always `0` for count-only scatter).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn max_scatter_payload_cols(&self) -> usize {
        self.scatter_parts
            .iter()
            .chain(self.completed_scatter_parts.iter().flatten())
            .map(|sp| sp.cols.len())
            .max()
            .unwrap_or(0)
    }

    /// Returns total scattered key entries across all active and completed
    /// scatter blocks.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn total_scattered_entries(&self) -> usize {
        self.scatter_parts
            .iter()
            .chain(self.completed_scatter_parts.iter().flatten())
            .map(|sp| sp.keys.len())
            .sum()
    }

    /// Counts routes before allocating either the temporary directory or its
    /// destinations. Existing lists stay charged until their replacements land.
    pub(super) fn flush_directory(
        &mut self,
        hashes: impl Iterator<Item = u64>,
    ) -> Option<(Option<MemoryReservation>, Vec<FlushedPart<K>>)> {
        if self.oom_err.is_some() {
            return None;
        }
        let parts = self.partition_plan.num_partitions();
        let mut counts = [0usize; 1 << crate::oracle::hash_partition::PARTITION_MAX_BITS];
        let counts = &mut counts[..parts];
        for hash in hashes {
            counts[self.partition_plan.partition_for_hash(hash)] += 1;
        }
        let directory = parts * size_of::<FlushedPart<K>>();
        let row_bytes = size_of::<K>() + self.num_aggs * size_of::<AccSlot>();
        let mut peak = directory;
        for (&count, list) in counts.iter().zip(&self.flushed_parts) {
            peak = peak.saturating_add(count.saturating_mul(row_bytes));
            if count != 0 && list.len() == list.capacity() {
                peak = peak.saturating_add(
                    list.len().saturating_mul(2).max(1) * size_of::<FlushedPart<K>>(),
                );
            }
        }
        let charge = if let Some(res) = &self.scatter_res {
            if let Err(err) = res.try_grow(peak) {
                self.oom_err = Some(err);
                return None;
            }
            Some(res.split(directory))
        } else {
            None
        };
        let mut by_part = Vec::with_capacity(parts);
        for (&count, list) in counts.iter().zip(&mut self.flushed_parts) {
            if count != 0 && list.len() == list.capacity() {
                let old = list.capacity() * size_of::<FlushedPart<K>>();
                list.reserve_exact(list.len().max(1));
                if let Some(res) = &self.scatter_res {
                    res.shrink(old);
                }
            }
            by_part.push(FlushedPart {
                keys: Vec::with_capacity(count),
                accs: Vec::with_capacity(count * self.num_aggs),
            });
        }
        Some((charge, by_part))
    }

    /// Appends pre-partitioned [`FlushedPart`] chunks (e.g. flushed from a
    /// `DenseU32Table`) into this worker's `flushed_parts`.
    pub(crate) fn push_flushed_parts(&mut self, by_part: Vec<FlushedPart<K>>) {
        for (p, chunk) in by_part.into_iter().enumerate() {
            if !chunk.keys.is_empty() {
                self.flushed_parts[p].push(chunk);
            }
        }
    }

    /// Flushes the L2 table into per-partition [`FlushedPart`] chunks and
    /// transitions this worker into partitioned scatter mode.
    ///
    /// This is the single authoritative L2→scatter transition point, guaranteeing
    /// L2 entries are always flushed and L2 buffers released before scatter begins.
    #[inline]
    pub(crate) fn enter_scatter_mode(&mut self) {
        self.flush_l2_to_parts(false);
        self.scattered_mode = !self.has_oom_err();
    }

    /// Scatters one count-only row (`scattered_mode == true`, `cols.is_empty()`)
    /// directly into the runtime-partitioned RLE scatter buffers, rolling blocks
    /// at the logical record limit even if the depot returned a larger buffer.
    #[inline]
    pub(crate) fn scatter_count_only_row(&mut self, key: K, hash: u64, store: &StrStore<'_>) {
        let p = self.partition_plan.partition_for_hash(hash);
        let part = &mut self.scatter_parts[p];
        if let Some(&last_k) = part.keys.last()
            && !part.run_lens.is_empty()
            && last_k.eq_key(key, store)
        {
            let last_rl = part.run_lens.last_mut().expect("non-empty run_lens");
            if *last_rl < u16::MAX {
                *last_rl += 1;
                return;
            }
        }
        if (part.keys.len() == self.block_records[1].min(part.keys.capacity())
            || (!part.keys.is_empty() && part.run_lens.is_empty()))
            && !self.roll_scatter_block(p, 1, true)
        {
            return;
        }
        let part = &mut self.scatter_parts[p];
        part.keys.push(key);
        part.run_lens.push(1);
    }

    /// Appends a non-RLE burst of `keys` to partition `p`, rolling the active
    /// scatter block if needed (or if the active block holds RLE `run_lens`)
    /// without allocating `run_lens`.
    #[inline]
    pub(crate) fn push_scatter_keys_burst(&mut self, p: usize, keys: &[K]) {
        self.push_scatter_burst(p, keys, None);
    }

    /// Appends an RLE burst of `(keys, run_lens)` to partition `p`, rolling
    /// the active scatter block if needed (or if the active block is non-RLE).
    #[inline]
    pub(crate) fn push_scatter_rle_burst(&mut self, p: usize, keys: &[K], run_lens: &[u16]) {
        self.push_scatter_burst(p, keys, Some(run_lens));
    }

    /// Fills the current block before rolling, keeping runs aligned with their keys
    /// even when a burst straddles a logical block boundary.
    #[inline]
    fn push_scatter_burst(&mut self, p: usize, keys: &[K], runs: Option<&[u16]>) {
        let records = self.block_records[usize::from(runs.is_some())];
        let mut start = 0;
        while start < keys.len() {
            if !self.roll_scatter_block(p, 1, runs.is_some()) {
                return;
            }
            let part = &mut self.scatter_parts[p];
            let end = keys.len().min(start + (records - part.keys.len()));
            part.keys.extend_from_slice(&keys[start..end]);
            if let Some(lengths) = runs {
                part.run_lens.extend_from_slice(&lengths[start..end]);
            }
            start = end;
        }
    }

    /// Ingests one count-only row (`scatter_spec.cols.is_empty()`, no `COUNT(DISTINCT)`)
    /// into L2 or the runtime `PartitionPlan` RLE scatter buffers.
    #[inline]
    pub(crate) fn ingest_count_only_row(
        &mut self,
        key: K,
        hash: u64,
        aggs: &[AggKind],
        local_dicts: &[BorrowedDict],
        arena: &StrArena,
    ) {
        if !self.scattered_mode {
            let Some(slot_idx) = self.l2_get_or_insert(key, hash, aggs, local_dicts, arena) else {
                return;
            };
            if self.num_aggs > 0 {
                let base = slot_idx * self.num_aggs;
                for ai in 0..self.num_aggs {
                    self.l2_accs[base + ai].add_count(1);
                }
            }
            if self.l2_keys.len() >= self.l2_max_entries {
                self.enter_scatter_mode();
            }
            return;
        }
        let store = StrStore::single(local_dicts, arena.as_slice());
        self.scatter_count_only_row(key, hash, &store);
    }

    /// Ingests a compacted run of `run_len` identical count-only rows
    /// (`scatter_spec.cols.is_empty()`, no `COUNT(DISTINCT)`) into L2 or the
    /// runtime `PartitionPlan` RLE scatter buffers.
    ///
    /// In L2 mode this performs a single probe/insert and adds `run_len` to
    /// each count slot (transitioning to scatter mode via
    /// [`Self::enter_scatter_mode`] if `l2_max_entries` is reached). In scatter
    /// mode it coalesces into the partition's active RLE tail entry when
    /// possible and otherwise emits `u16::MAX`-bounded RLE entries while
    /// preserving [`Self::scatter_res`] pre-admission accounting.
    ///
    /// # Panics
    ///
    /// Panics only if an internal partition-index, `u16` clamping, or
    /// non-empty `run_lens` invariant is violated (unreachable for valid
    /// [`WorkerKeyState`] instances).
    #[inline]
    pub(crate) fn ingest_count_only_run(
        &mut self,
        key: K,
        hash: u64,
        mut run_len: u64,
        aggs: &[AggKind],
        local_dicts: &[BorrowedDict],
        arena: &StrArena,
    ) {
        if run_len == 0 {
            return;
        }
        if !self.scattered_mode {
            let Some(slot_idx) = self.l2_get_or_insert(key, hash, aggs, local_dicts, arena) else {
                return;
            };
            if self.num_aggs > 0 {
                let base = slot_idx * self.num_aggs;
                for ai in 0..self.num_aggs {
                    self.l2_accs[base + ai].add_count(run_len);
                }
            }
            if self.l2_keys.len() >= self.l2_max_entries {
                self.enter_scatter_mode();
            }
            return;
        }
        let store = StrStore::single(local_dicts, arena.as_slice());
        let p = self.partition_plan.partition_for_hash(hash);
        if let Some(&last_k) = self.scatter_parts[p].keys.last()
            && !self.scatter_parts[p].run_lens.is_empty()
            && last_k.eq_key(key, &store)
        {
            let last_rl = self.scatter_parts[p]
                .run_lens
                .last_mut()
                .expect("non-empty run_lens");
            let room = u64::from(u16::MAX - *last_rl);
            let absorb = run_len.min(room);
            if absorb > 0 {
                *last_rl += u16::try_from(absorb).expect("clamped to u16");
                run_len -= absorb;
            }
        }
        while run_len > 0 {
            let chunk = u16::try_from(run_len.min(u64::from(u16::MAX))).expect("clamped to u16");
            let part = &self.scatter_parts[p];
            if (part.keys.len() == self.block_records[1].min(part.keys.capacity())
                || (!part.keys.is_empty() && part.run_lens.is_empty()))
                && !self.roll_scatter_block(p, 1, true)
            {
                return;
            }
            let part = &mut self.scatter_parts[p];
            part.keys.push(key);
            part.run_lens.push(chunk);
            run_len -= u64::from(chunk);
        }
    }

    /// Admits validity with the block before publishing keys. A nullable segment
    /// funds the entire logical block so later appends cannot grow its bitmap.
    fn roll_payload_block(&mut self, p: usize, rows: usize, resolved: ResolvedSegment<'_>) -> bool {
        use super::super::agg_state::validity_bytes;
        use arrow::{array::NullBufferBuilder, buffer::MutableBuffer};
        let cap = self.block_records[0];
        let block = &mut self.scatter_parts[p];
        let fresh = block.keys.len() + rows > cap.min(block.keys.capacity());
        let bytes = validity_bytes(cap);
        let needed = block
            .cols
            .iter_mut()
            .zip(resolved.cols)
            .filter_map(|(col, input)| {
                if input.needs_validity() && (fresh || col.validity_mut()?.is_none()) {
                    Some(bytes)
                } else {
                    None
                }
            })
            .sum::<usize>();
        if needed == 0 {
            return self.roll_scatter_block(p, rows, false);
        }
        if let Some(res) = &self.scatter_res
            && let Err(err) = res.try_grow(needed)
        {
            self.oom_err = Some(err);
            return false;
        }
        if !self.roll_scatter_block(p, rows, false) {
            if let Some(res) = &self.scatter_res {
                res.shrink(needed);
            }
            return false;
        }
        let block = &mut self.scatter_parts[p];
        let mut actual = 0;
        for (col, input) in block.cols.iter_mut().zip(resolved.cols) {
            if input.needs_validity()
                && let Some(slot @ None) = col.validity_mut()
            {
                let mut bitmap = NullBufferBuilder::new_from_buffer(MutableBuffer::new(bytes), 0);
                bitmap.append_n_non_nulls(block.keys.len());
                actual += bitmap.allocated_size();
                *slot = Some(bitmap);
            }
        }
        if actual < needed
            && let Some(res) = &self.scatter_res
        {
            res.shrink(needed - actual);
        }
        true
    }

    /// Ensures partition `p`'s active scatter block has room for at least `needed`
    /// additional rows without reallocating and matches `with_rle` mode, archiving
    /// the previous block into `completed_scatter_parts[p]` when full or switching
    /// between RLE and non-RLE scatter.
    ///
    /// Pre-admits the new block's exact byte capacity against [`Self::scatter_res`]
    /// (when configured) before checking out buffers from
    /// [`crate::oracle::memory::oracle_region_depot`]. Returns `false` if memory
    /// admission fails, recording the error in [`Self::oom_err`].
    #[inline]
    fn roll_scatter_block(&mut self, p: usize, needed: usize, with_rle: bool) -> bool {
        if self.oom_err.is_some() {
            return false;
        }
        let cur = &mut self.scatter_parts[p];
        let mode_mismatch = !cur.keys.is_empty() && (cur.run_lens.is_empty() == with_rle);
        let cap = self.block_records[usize::from(with_rle)];
        if mode_mismatch || cur.keys.len().saturating_add(needed) > cap.min(cur.keys.capacity()) {
            let list = &mut self.completed_scatter_parts[p];
            let additional = 1 + usize::from(!cur.keys.is_empty());
            let growth = vec_growth_bytes_for(list, additional);
            let overlap = if growth > 0 {
                list.capacity() * size_of::<PartitionScatter<K>>()
            } else {
                0
            };
            if let Some(res) = self.scatter_res.as_mut() {
                let descriptors = if cur.keys.is_empty() {
                    0
                } else {
                    size_of_val(cur.cols.as_slice())
                };
                let need = PartitionScatter::<K>::estimate_capacity_bytes(cur, cap, with_rle);
                if let Err(err) = res.try_grow(need + descriptors + growth + overlap) {
                    self.oom_err = Some(err);
                    return false;
                }
            }
            list.reserve(additional);
            if overlap > 0
                && let Some(res) = self.scatter_res.as_mut()
            {
                res.shrink(overlap);
            }
            if cur.keys.is_empty() {
                cur.allocate_buffers(cap, with_rle);
            } else {
                let fresh = PartitionScatter::with_capacity_like(cur, cap, with_rle);
                list.push(std::mem::replace(cur, fresh));
            }
        }
        true
    }

    /// Estimates heap bytes currently held by this worker state.
    pub(crate) fn allocated_bytes(&self) -> usize {
        #[cfg(test)]
        ACCOUNTING_VISITS.update(|n| n + self.scatter_parts.len());
        let l2 = self.l2_table.allocation_size()
            + self.l2_keys.capacity() * size_of::<K>()
            + self.l2_hashes.capacity() * size_of::<u64>()
            + self.l2_accs.capacity() * size_of::<AccSlot>();
        let flushed: usize = self
            .flushed_parts
            .iter()
            .map(|v| {
                v.capacity() * size_of::<FlushedPart<K>>()
                    + v.iter().map(FlushedPart::allocated_bytes).sum::<usize>()
            })
            .sum();
        let completed_scatter: usize = self
            .completed_scatter_parts
            .iter()
            .map(|v| {
                v.capacity() * size_of::<PartitionScatter<K>>()
                    + v.iter()
                        .map(|block| block.allocated_bytes() + size_of_val(block.cols.as_slice()))
                        .sum::<usize>()
            })
            .sum();
        let active_scatter: usize = self
            .scatter_parts
            .iter()
            .map(PartitionScatter::allocated_bytes)
            .sum();
        let swwc_heap_bytes = self
            .swwc_heap
            .as_ref()
            .map_or(0, SwwcHeapScratch::allocated_bytes);
        let null_side: usize = self
            .null_acc
            .as_ref()
            .map_or(0, |v| v.capacity() * size_of::<AccSlot>());
        l2.saturating_add(Self::directory_bytes(
            self.scatter_parts.capacity(),
            self.scatter_parts[0].cols.len(),
        ))
        .saturating_add(flushed)
        .saturating_add(completed_scatter)
        .saturating_add(active_scatter)
        .saturating_add(swwc_heap_bytes)
        .saturating_add(null_side)
    }

    /// Runs Phase 1 L2 pre-aggregation over `keys_and_hashes`, returning the
    /// first row index `start_pos` that must be scattered (or
    /// `keys_and_hashes.len()` when all rows were consumed in L2).
    pub(crate) fn ingest_segment_l2(
        &mut self,
        keys_and_hashes: &[(K, u64)],
        selection: RowSelection<'_>,
        resolved: ResolvedSegment<'_>,
        aggs: &[AggKind],
        scratch: &WorkerScratch<'_>,
        work: &mut SegmentWorkBufs,
    ) -> usize {
        if keys_and_hashes.is_empty() {
            return 0;
        }
        let mut start_pos = 0usize;
        if !self.scattered_mode {
            if self.num_aggs > 1 {
                work.l2_slot_indices.clear();
                work.l2_slot_indices.reserve(keys_and_hashes.len());
                let mut overflowed = false;
                for (pos, &(key, hash)) in keys_and_hashes.iter().enumerate() {
                    let Some(slot_idx) =
                        self.l2_get_or_insert(key, hash, aggs, scratch.local_dicts, scratch.arena)
                    else {
                        return keys_and_hashes.len();
                    };
                    work.l2_slot_indices
                        .push(u32::try_from(slot_idx).expect("L2 slot fits in u32"));
                    start_pos = pos + 1;
                    if self.l2_keys.len() >= self.l2_max_entries {
                        overflowed = true;
                        break;
                    }
                }
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                AccSlot::update_l2_from_resolved(
                    &mut self.l2_accs,
                    aggs,
                    resolved,
                    &work.l2_slot_indices,
                    selection.prefix_slice(start_pos),
                    &store,
                );
                if overflowed {
                    self.enter_scatter_mode();
                }
            } else {
                for (pos, &(key, hash)) in keys_and_hashes.iter().enumerate() {
                    let Some(slot_idx) =
                        self.l2_get_or_insert(key, hash, aggs, scratch.local_dicts, scratch.arena)
                    else {
                        return keys_and_hashes.len();
                    };
                    if self.num_aggs > 0 {
                        let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                        let col = resolved.col_for_agg(0);
                        self.l2_accs[slot_idx].update_from_resolved(
                            &aggs[0],
                            col,
                            selection.row_at(pos),
                            &store,
                        );
                    }
                    start_pos = pos + 1;
                    if self.l2_keys.len() >= self.l2_max_entries {
                        self.enter_scatter_mode();
                        break;
                    }
                }
            }
            if !self.scattered_mode || start_pos >= keys_and_hashes.len() {
                return keys_and_hashes.len();
            }
        }
        start_pos
    }

    /// Unified segment ingestion core parameterized by [`RowSelection`] (dense
    /// `0..len` or filtered `&[u32]`), receiving an already-borrowed
    /// [`ResolvedSegment`] view.
    ///
    /// Preserves specialized contiguous vs selected scatter column operations
    /// and uses stack-resident [`IngestRleSwwcStage`] for count-only RLE scatter.
    pub(crate) fn ingest_segment_selection(
        &mut self,
        keys_and_hashes: &[(K, u64)],
        selection: RowSelection<'_>,
        resolved: ResolvedSegment<'_>,
        aggs: &[AggKind],
        scratch: &WorkerScratch<'_>,
        work: &mut SegmentWorkBufs,
    ) {
        let start_pos =
            self.ingest_segment_l2(keys_and_hashes, selection, resolved, aggs, scratch, work);
        if start_pos >= keys_and_hashes.len() {
            return;
        }

        self.scatter_tail(
            &keys_and_hashes[start_pos..],
            start_pos,
            selection,
            resolved,
            (scratch.local_dicts, scratch.arena),
            work,
        );
    }

    /// Admits every routing buffer before a block can publish keys or payloads.
    fn prepare_scatter_routes(&mut self, work: &mut SegmentWorkBufs, rows: usize) -> bool {
        if self.has_oom_err() {
            return false;
        }
        let parts = self.partition_plan.num_partitions();
        let result = (|| -> DataFusionResult<()> {
            self.try_reserve_scratch_vec(&mut work.scratch_res, &mut work.part_counts, parts)?;
            self.try_reserve_scratch_vec(&mut work.scratch_res, &mut work.part_indices, rows)?;
            if parts > 256 {
                self.try_reserve_scratch_vec(
                    &mut work.scratch_res,
                    &mut work.part_indices_u16,
                    rows,
                )?;
                self.try_reserve_scratch_vec(&mut work.scratch_res, &mut work.bank_rows, rows)?;
            }
            Ok(())
        })();
        if let Err(err) = result {
            self.oom_err = Some(err);
            return false;
        }
        work.part_counts.resize(parts, 0);
        true
    }

    /// Scatters rows `start_pos..` (rows not consumed by L2) into the radix
    /// partition buffers: stack-staged count-only RLE or hoisted SoA column scatter.
    ///
    /// `tail_khs` holds the keys of exactly the unconsumed rows `start_pos..`.
    pub(crate) fn scatter_tail(
        &mut self,
        tail_khs: &[(K, u64)],
        start_pos: usize,
        selection: RowSelection<'_>,
        resolved: ResolvedSegment<'_>,
        (dicts, arena): (&[BorrowedDict], &StrArena),
        work: &mut SegmentWorkBufs,
    ) {
        if resolved.cols.is_empty() {
            let store = StrStore::single(dicts, arena.as_slice());
            let Some(mut stage) = IngestRleSwwcStage::<K>::from_state(self) else {
                return;
            };
            for &(key, hash) in tail_khs {
                stage.push(key, hash, &store, self);
            }
            stage.flush(self);
        } else {
            let records = self.block_records[0];
            for (idx, tail_khs) in tail_khs.chunks(records).enumerate() {
                let start_pos = start_pos + idx * records;
                let num_parts = self.partition_plan.num_partitions();
                if !self.prepare_scatter_routes(work, tail_khs.len()) {
                    return;
                }
                if num_parts <= 256 {
                    for &(_, hash) in tail_khs {
                        let p = self.partition_plan.partition_for_hash(hash);
                        work.part_indices
                            .push(u8::try_from(p).expect("partition index fits in u8"));
                        work.part_counts[p] += 1;
                    }
                    for (p, &cnt) in work.part_counts.iter().enumerate() {
                        if cnt > 0 && !self.roll_payload_block(p, cnt, resolved) {
                            return;
                        }
                    }
                    for (&(key, _), &p) in tail_khs.iter().zip(work.part_indices.iter()) {
                        self.scatter_parts[usize::from(p)].keys.push(key);
                    }
                    match selection {
                        RowSelection::Dense => {
                            resolved.scatter_contiguous(
                                start_pos,
                                &work.part_indices,
                                &mut self.scatter_parts,
                            );
                        }
                        RowSelection::Selected(row_indices) => {
                            resolved.scatter_selected(
                                &row_indices[start_pos..start_pos + tail_khs.len()],
                                &work.part_indices,
                                &mut self.scatter_parts,
                            );
                        }
                    }
                } else {
                    for &(_, hash) in tail_khs {
                        let p = self.partition_plan.partition_for_hash(hash);
                        work.part_indices_u16
                            .push(u16::try_from(p).expect("partition index fits in u16"));
                        work.part_counts[p] += 1;
                    }
                    for (p, &cnt) in work.part_counts.iter().enumerate() {
                        if cnt > 0 && !self.roll_payload_block(p, cnt, resolved) {
                            return;
                        }
                    }
                    for (&(key, _), &p) in tail_khs.iter().zip(work.part_indices_u16.iter()) {
                        self.scatter_parts[usize::from(p)].keys.push(key);
                    }
                    self.scatter_cols_wide_banks(start_pos, selection, resolved, work);
                }
            }
        }
    }

    /// Scatters resolved payload columns across `256`-partition banks when
    /// `num_partitions > 256` (`512..=2,048`), reusing pre-allocated
    /// [`SegmentWorkBufs`] vectors with zero per-row heap allocation.
    fn scatter_cols_wide_banks(
        &mut self,
        start_pos: usize,
        selection: RowSelection<'_>,
        resolved: ResolvedSegment<'_>,
        work: &mut SegmentWorkBufs,
    ) {
        let num_parts = self.partition_plan.num_partitions();
        let num_banks = num_parts.div_ceil(256);
        for bank in 0..num_banks {
            let bank_start = bank * 256;
            let bank_end = (bank_start + 256).min(num_parts);
            let bank_has_rows = work.part_counts[bank_start..bank_end]
                .iter()
                .any(|&c| c > 0);
            if !bank_has_rows {
                continue;
            }
            work.bank_rows.clear();
            work.part_indices.clear();
            let bank_u16 = u16::try_from(bank).expect("bank index fits in u16");
            for (pos, &p16) in work.part_indices_u16.iter().enumerate() {
                if (p16 >> 8) == bank_u16 {
                    let row = match selection {
                        RowSelection::Dense => {
                            u32::try_from(start_pos + pos).expect("segment row fits in u32")
                        }
                        RowSelection::Selected(row_indices) => row_indices[start_pos + pos],
                    };
                    work.bank_rows.push(row);
                    work.part_indices.push((p16 & 0xFF) as u8);
                }
            }
            resolved.scatter_selected(
                &work.bank_rows,
                &work.part_indices,
                &mut self.scatter_parts[bank_start..bank_end],
            );
        }
    }

    /// Accumulates `NULL`-key rows for single-column nullable fixed keys into the
    /// dedicated 1-slot `null_acc` using the borrowed [`ResolvedSegment`] view.
    pub(crate) fn ingest_null_rows(
        &mut self,
        null_rows: &[u32],
        resolved: ResolvedSegment<'_>,
        aggs: &[AggKind],
        scratch: &WorkerScratch<'_>,
    ) {
        if null_rows.is_empty() {
            return;
        }
        if self.null_acc.is_none() {
            self.null_acc = Some(aggs.iter().map(AccSlot::init).collect());
        }
        let accs = self.null_acc.as_mut().expect("null_acc initialized");
        let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
        for &r in null_rows {
            let r = r as usize;
            for (ai, kind) in aggs.iter().enumerate() {
                let col = resolved.col_for_agg(ai);
                accs[ai].update_from_resolved(kind, col, r, &store);
            }
        }
    }

    /// Ingests one pre-aggregated dictionary code run `(key, hash)` with
    /// `(active_idx, count)` into the worker's L2 table (reusing L2 allocations
    /// on flush), updating every aggregate slot from `pre_resolved` with zero
    /// per-code dictionary lookups.
    pub(crate) fn ingest_pre_resolved_dict_run(
        &mut self,
        key_hash: (K, u64),
        run: (Option<usize>, u64),
        aggs: &[AggKind],
        pre_resolved: &[PreResolvedDictAgg],
        dicts: &[BorrowedDict],
        arena: &StrArena,
    ) {
        let (key, hash) = key_hash;
        let (active_idx, count) = run;
        if count == 0 {
            return;
        }
        let Some(slot_idx) = self.l2_get_or_insert(key, hash, aggs, dicts, arena) else {
            return;
        };
        if self.num_aggs > 0 {
            let base = slot_idx * self.num_aggs;
            if let Some(aidx) = active_idx {
                let store = StrStore::single(dicts, arena.as_slice());
                for (ai, pre) in pre_resolved.iter().enumerate() {
                    self.l2_accs[base + ai].update_from_pre_resolved_dict(pre, aidx, count, &store);
                }
            } else {
                // Null dictionary code: only CountStar increments; all other aggs ignore NULL.
                for (ai, kind) in aggs.iter().enumerate() {
                    if matches!(kind, AggKind::CountStar) {
                        self.l2_accs[base + ai].add_count(count);
                    }
                }
            }
        }
        if self.l2_keys.len() >= self.l2_max_entries {
            self.flush_l2_to_parts(true);
        }
    }

    /// Merges one pre-folded compacted group `(key, hash, folded)` into the
    /// worker's L2 table (flushing L2 if full), avoiding redundant hashing and
    /// L2 probes across raw dictionary codes that share the same evaluated key.
    pub(crate) fn ingest_pre_folded_accs(
        &mut self,
        key: K,
        hash: u64,
        folded: &[AccSlot],
        aggs: &[AggKind],
        dicts: &[BorrowedDict],
        arena: &StrArena,
    ) {
        let Some(slot_idx) = self.l2_get_or_insert(key, hash, aggs, dicts, arena) else {
            return;
        };
        if self.num_aggs > 0 {
            let base = slot_idx * self.num_aggs;
            let store = StrStore::single(dicts, arena.as_slice());
            for (ai, kind) in aggs.iter().enumerate() {
                self.l2_accs[base + ai].merge(kind, folded[ai], &store);
            }
        }
        if self.l2_keys.len() >= self.l2_max_entries {
            self.flush_l2_to_parts(true);
        }
    }

    /// Ingests a pre-aggregated run `(key, hash, count)` for count-star / empty
    /// aggregates (used by L1 single-column dictionary code pre-aggregation).
    #[inline]
    pub(crate) fn ingest_count_run(
        &mut self,
        key: K,
        hash: u64,
        mut count: u64,
        aggs: &[AggKind],
        dicts: &[BorrowedDict],
        arena: &StrArena,
    ) {
        if count == 0 {
            return;
        }
        if !self.scattered_mode {
            let Some(slot_idx) = self.l2_get_or_insert(key, hash, aggs, dicts, arena) else {
                return;
            };
            if self.num_aggs > 0 {
                let base = slot_idx * self.num_aggs;
                for ai in 0..self.num_aggs {
                    self.l2_accs[base + ai].add_count(count);
                }
            }
            if self.l2_keys.len() >= self.l2_max_entries {
                self.enter_scatter_mode();
            }
            return;
        }
        let p = self.partition_plan.partition_for_hash(hash);
        while count > 0 {
            let chunk = u16::try_from(count.min(u64::from(u16::MAX))).expect("clamped to u16");
            if self.scatter_parts[p].keys.len()
                == self.block_records[1].min(self.scatter_parts[p].keys.capacity())
                && !self.roll_scatter_block(p, 1, true)
            {
                return;
            }
            let part = &mut self.scatter_parts[p];
            part.keys.push(key);
            part.run_lens.push(chunk);
            count -= u64::from(chunk);
        }
    }

    /// Probes or inserts `(key, hash)` in the worker's L2 pre-aggregation table,
    /// using the RLE cache first. A pending refusal prevents even cached updates.
    #[inline]
    fn l2_get_or_insert(
        &mut self,
        key: K,
        hash: u64,
        aggs: &[AggKind],
        dicts: &[BorrowedDict],
        arena: &StrArena,
    ) -> Option<usize> {
        if self.oom_err.is_some() {
            return None;
        }
        let store = StrStore::single(dicts, arena.as_slice());
        if let Some((last_k, last_slot)) = self.rle_last
            && last_k.eq_key(key, &store)
        {
            return Some(last_slot);
        }
        let th = table_hash(hash);
        let next_idx = u32::try_from(self.l2_keys.len()).expect("L2 keys fit in u32");
        let keys_ref: &[K] = &self.l2_keys;
        let hashes_ref: &[u64] = &self.l2_hashes;
        let (&mut idx, inserted) = self.l2_table.get_or_insert_with(
            th,
            |&slot| {
                let s = slot as usize;
                hashes_ref[s] == hash && keys_ref[s].eq_key(key, &store)
            },
            |&slot| table_hash(hashes_ref[slot as usize]),
            || next_idx,
        );
        if inserted {
            self.l2_keys.push(key);
            self.l2_hashes.push(hash);
            if self.num_aggs > 0
                && self.l2_accs.len().saturating_add(self.num_aggs) > self.l2_accs.capacity()
            {
                // Reserve once before pushing all aggregates so `Vec::reserve`
                // matches `vec_growth_bytes_for(&self.l2_accs, self.num_aggs)`
                // without per-push power-of-two overshoot.
                self.l2_accs.reserve(self.num_aggs);
            }
            for kind in aggs {
                self.l2_accs.push(AccSlot::init(kind));
            }
        }
        let slot = idx as usize;
        self.rle_last = Some((key, slot));
        Some(slot)
    }

    /// Flushes the worker's L2 table into per-partition [`FlushedPart`] chunks.
    ///
    /// When `keep_alloc` is `true`, retains the L2 table and vector capacities
    /// via `.clear()` so repeated L2 flushes avoid reallocation churn.
    pub(crate) fn flush_l2_to_parts(&mut self, keep_alloc: bool) {
        if self.l2_keys.is_empty() {
            return;
        }
        let hashes = std::mem::take(&mut self.l2_hashes);
        let directory = self.flush_directory(hashes.iter().copied());
        self.l2_hashes = hashes;
        let Some((_charge, mut by_part)) = directory else {
            return;
        };
        for (i, (&k, &h)) in self.l2_keys.iter().zip(&self.l2_hashes).enumerate() {
            let p = self.partition_plan.partition_for_hash(h);
            by_part[p].keys.push(k);
            if self.num_aggs > 0 {
                let base = i * self.num_aggs;
                by_part[p]
                    .accs
                    .extend_from_slice(&self.l2_accs[base..base + self.num_aggs]);
            }
        }
        self.push_flushed_parts(by_part);
        if keep_alloc {
            self.l2_table.clear();
            self.l2_keys.clear();
            self.l2_hashes.clear();
            self.l2_accs.clear();
        } else {
            self.l2_table = FlatTagTable::new();
            self.l2_keys = Vec::new();
            self.l2_hashes = Vec::new();
            self.l2_accs = Vec::new();
        }
        self.rle_last = None;
    }

    /// Decodes any compressed `OnPair` [`super::super::german_str::GermanStr`]
    /// keys or distinct values inside this worker's already-flushed state into
    /// `ctx.arena` (tagged with `ctx.arena_id`) and re-routes moved rows to
    /// their true UTF-8 radix partition `0..plan.num_partitions`, adding
    /// `extra_base_bytes` to every reservation sync.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if `OnPair` decompression
    /// or memory reservation fails.
    pub(crate) fn redecode_compressed(
        &mut self,
        ctx: &mut RedecodeCtx<'_, '_>,
        tracked: &mut TrackedReservation,
        extra_base_bytes: usize,
    ) -> DataFusionResult<()> {
        let num_aggs = self.num_aggs;
        let plan = self.partition_plan;
        let num_parts = plan.num_partitions();
        let mut retained = self.allocated_bytes().saturating_add(extra_base_bytes);
        let stage_bytes = RedecodeStage::<FlushedPart<K>>::directory_bytes(num_parts);
        self.sync_redecode_bytes(
            tracked,
            retained + ctx.arena.allocated_bytes() + stage_bytes,
            false,
        )?;
        let mut stage = RedecodeStage::new(num_parts);
        // Append directly to final lists. Only the original prefix needs decoding.
        let original: Vec<_> = self.flushed_parts.iter().map(Vec::len).collect();
        for (p, count) in original.into_iter().enumerate() {
            for i in 0..count {
                let chunk = &mut self.flushed_parts[p][i];
                let before = chunk.allocated_bytes();
                let mut any_moved = false;
                let mut kept_keys = Vec::new();
                let mut kept_accs = Vec::new();
                for i in 0..chunk.keys.len() {
                    let k = chunk.keys[i];
                    let (new_k, new_h, changed) = k.redecode_compressed(
                        ctx.store,
                        ctx.decoder,
                        ctx.arena,
                        ctx.arena_id,
                        ctx.hasher,
                    )?;
                    let dst_p = if changed {
                        plan.partition_for_hash(new_h)
                    } else {
                        p
                    };
                    if dst_p != p {
                        if !any_moved {
                            tracked.reserve_list(&mut kept_keys, chunk.keys.len())?;
                            tracked.reserve_list(&mut kept_accs, chunk.accs.len())?;
                            kept_keys.extend_from_slice(&chunk.keys[..i]);
                            if num_aggs > 0 {
                                kept_accs.extend_from_slice(&chunk.accs[..i * num_aggs]);
                            }
                            any_moved = true;
                        }
                        let dest = stage.destination(dst_p, || FlushedPart {
                            keys: Vec::new(),
                            accs: Vec::new(),
                        });
                        tracked.reserve_list(&mut dest.keys, 1)?;
                        tracked.reserve_list(&mut dest.accs, num_aggs)?;
                        dest.keys.push(new_k);
                        if num_aggs > 0 {
                            let base = i * num_aggs;
                            dest.accs
                                .extend_from_slice(&chunk.accs[base..base + num_aggs]);
                        }
                    } else if any_moved {
                        kept_keys.push(new_k);
                        if num_aggs > 0 {
                            let base = i * num_aggs;
                            kept_accs.extend_from_slice(&chunk.accs[base..base + num_aggs]);
                        }
                    } else if changed {
                        chunk.keys[i] = new_k;
                    }
                }
                if any_moved {
                    chunk.keys = kept_keys;
                    chunk.accs = kept_accs;
                    retained = retained - before + chunk.allocated_bytes();
                    for (dst_p, fp) in stage.drain() {
                        retained += fp.allocated_bytes();
                        let dst = &mut self.flushed_parts[dst_p];
                        retained += vec_growth_bytes_for(dst, 1);
                        tracked.reserve_list(dst, 1)?;
                        dst.push(fp);
                    }
                }
                self.sync_redecode_bytes(
                    tracked,
                    retained + ctx.arena.allocated_bytes() + stage_bytes,
                    false,
                )?;
            }
        }
        drop(stage);
        let stage_bytes = RedecodeStage::<PartitionScatter<K>>::directory_bytes(num_parts);
        self.sync_redecode_bytes(
            tracked,
            retained + ctx.arena.allocated_bytes() + stage_bytes,
            false,
        )?;
        let mut stage = RedecodeStage::new(num_parts);
        let original: Vec<_> = self.completed_scatter_parts.iter().map(Vec::len).collect();
        for (p, completed) in original.into_iter().enumerate() {
            for index in 0..=completed {
                let block = if index == completed {
                    &mut self.scatter_parts[p]
                } else {
                    &mut self.completed_scatter_parts[p][index]
                };
                if block.keys.is_empty() {
                    continue;
                }
                let before = block.allocated_bytes();
                ctx.redecode_scatter_block(p, plan, block, &mut stage, tracked)?;
                retained = retained - before + block.allocated_bytes();
                for (dst, moved) in stage.drain() {
                    retained += moved.allocated_bytes() + size_of_val(moved.cols.as_slice());
                    let list = &mut self.completed_scatter_parts[dst];
                    let additional = 1 + usize::from(!self.scatter_parts[dst].keys.is_empty());
                    retained += vec_growth_bytes_for(list, additional);
                    tracked.reserve_list(list, additional)?;
                    list.push(moved);
                }
                self.sync_redecode_bytes(
                    tracked,
                    retained + ctx.arena.allocated_bytes() + stage_bytes,
                    false,
                )?;
            }
        }
        drop(stage);
        self.sync_redecode_bytes(tracked, retained + ctx.arena.allocated_bytes(), true)
    }

    /// Reconciles `tracked` alongside [`Self::scatter_res`] during
    /// mixed-dictionary redecoding so `tracked.reserved() + scatter_res.size() == target_bytes`
    /// with zero double-charging.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if syncing `tracked`
    /// exceeds the query memory pool.
    fn sync_redecode_bytes(
        &mut self,
        tracked: &mut TrackedReservation,
        target_bytes: usize,
        exact: bool,
    ) -> DataFusionResult<()> {
        let pre = self.scatter_preadmit_bytes();
        let remaining_pre = if pre > target_bytes {
            let shrunk = self.shrink_scatter_preadmit(pre - target_bytes);
            pre.saturating_sub(shrunk)
        } else {
            pre
        };
        let tracked_target = target_bytes.saturating_sub(remaining_pre);
        if exact {
            tracked.sync_exact(tracked_target)
        } else {
            tracked.sync(tracked_target)
        }
    }

    /// Flushes any remaining L2 entries, tags all arena-backed
    /// [`super::super::german_str::GermanStr`]s with `worker_idx`, and returns
    /// the runtime-planned partition chunks for merge handoff.
    pub(crate) fn finish(mut self, worker_idx: u16, aggs: &[AggKind]) -> FinishedWorkerParts<K> {
        self.flush_l2_to_parts(false);
        for part_chunks in &mut self.flushed_parts {
            for chunk in part_chunks.iter_mut() {
                for k in &mut chunk.keys {
                    *k = k.tag_arena_id(worker_idx);
                }
                if self.num_aggs > 0 {
                    for g in 0..chunk.keys.len() {
                        let base = g * self.num_aggs;
                        for (ai, kind) in aggs.iter().enumerate() {
                            chunk.accs[base + ai].tag_arena_id(kind, worker_idx);
                        }
                    }
                }
            }
        }
        for (p, mut active) in self.scatter_parts.into_iter().enumerate() {
            for sp in &mut self.completed_scatter_parts[p] {
                sp.tag_arena_id(worker_idx);
            }
            if !active.keys.is_empty() {
                active.tag_arena_id(worker_idx);
                self.completed_scatter_parts[p].push(active);
            }
        }
        if let Some(accs) = self.null_acc.as_mut() {
            for (ai, kind) in aggs.iter().enumerate() {
                accs[ai].tag_arena_id(kind, worker_idx);
            }
        }
        FinishedWorkerParts {
            flushed: self.flushed_parts,
            scattered: self.completed_scatter_parts,
            null_acc: self.null_acc,
        }
    }
}

impl<K: FixedIntKey> WorkerKeyState<K> {
    /// Estimates peak additional heap bytes required if inserting one new L2
    /// group triggers `FlatTagTable::grow` (replacement peak while the old
    /// table stays live) or independent vector growth in `l2_keys`,
    /// `l2_hashes`, or `l2_accs`.
    #[inline]
    fn next_l2_insert_peak_growth_bytes(&self) -> (usize, usize) {
        let table_peak = flat_tag_table_next_growth_peak(&self.l2_table);
        let vec_growth = vec_growth_bytes_for(&self.l2_keys, 1)
            .saturating_add(vec_growth_bytes_for(&self.l2_hashes, 1))
            .saturating_add(vec_growth_bytes_for(&self.l2_accs, self.num_aggs));
        (table_peak, vec_growth)
    }

    /// Probes or inserts fixed-width integer `key` into the worker's bounded L2
    /// open-addressed hash table, returning `Some((slot_idx, did_hash))` or
    /// `None` if L2 capacity pre-admission fails (recording `ResourcesExhausted`
    /// in [`Self::oom_err`]).
    ///
    /// Consecutive identical keys hit [`Self::rle_last`] in registers with zero
    /// hashing and zero hash-table probing. At capacity boundaries, probes
    /// existing entries first so duplicate keys never trigger false OOM, and
    /// pre-admits any `FlatTagTable` or vector growth into [`Self::scatter_res`]
    /// before allocating.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct L2 keys exceeds `u32::MAX`.
    #[inline]
    fn l2_get_or_insert_fixed(&mut self, key: K, aggs: &[AggKind]) -> Option<(usize, bool)> {
        if self.oom_err.is_some() {
            return None;
        }
        if let Some((last_k, last_slot)) = self.rle_last
            && last_k == key
        {
            return Some((last_slot, false));
        }
        let hash = key.hash_fixed();
        let th = table_hash(hash);
        let mut table_peak = 0usize;
        let mut old_table_bytes = 0usize;
        if self.scatter_res.is_some() {
            let (tp, vec_growth) = self.next_l2_insert_peak_growth_bytes();
            table_peak = tp;
            let total_peak = tp.saturating_add(vec_growth);
            if total_peak > 0 {
                let keys_ref: &[K] = &self.l2_keys;
                let hashes_ref: &[u64] = &self.l2_hashes;
                if let Some(&existing) = self.l2_table.find(th, |&slot| {
                    let s = slot as usize;
                    hashes_ref[s] == hash && keys_ref[s] == key
                }) {
                    let slot = existing as usize;
                    self.rle_last = Some((key, slot));
                    return Some((slot, true));
                }
                old_table_bytes = self.l2_table.allocation_size();
                if let Some(res) = self.scatter_res.as_mut()
                    && let Err(err) = res.try_grow(total_peak)
                {
                    self.oom_err = Some(err);
                    return None;
                }
            }
        }
        let next_idx = u32::try_from(self.l2_keys.len()).expect("L2 keys fit in u32");
        let keys_ref: &[K] = &self.l2_keys;
        let hashes_ref: &[u64] = &self.l2_hashes;
        let (&mut idx, inserted) = self.l2_table.get_or_insert_with(
            th,
            |&slot| {
                let s = slot as usize;
                hashes_ref[s] == hash && keys_ref[s] == key
            },
            |&slot| table_hash(hashes_ref[slot as usize]),
            || next_idx,
        );
        if inserted {
            if table_peak > 0
                && old_table_bytes > 0
                && let Some(res) = self.scatter_res.as_mut()
            {
                let release = old_table_bytes.min(res.size());
                if release > 0 {
                    res.shrink(release);
                }
            }
            self.l2_keys.push(key);
            self.l2_hashes.push(hash);
            if self.num_aggs > 0
                && self.l2_accs.len().saturating_add(self.num_aggs) > self.l2_accs.capacity()
            {
                // Reserve once before pushing all aggregates so `Vec::reserve`
                // matches `vec_growth_bytes_for(&self.l2_accs, self.num_aggs)`
                // without per-push power-of-two overshoot.
                self.l2_accs.reserve(self.num_aggs);
            }
            for kind in aggs {
                self.l2_accs.push(AccSlot::init(kind));
            }
        }
        let slot = idx as usize;
        self.rle_last = Some((key, slot));
        Some((slot, true))
    }

    /// Single-pass run-accumulating L2 ingestion for `COUNT(*)`-only (or
    /// aggregate-free) fixed-width integer plans.
    ///
    /// Collapses consecutive identical keys in registers, hashes and probes the
    /// bounded L2 table once per run, and transitions via
    /// [`Self::enter_scatter_mode`] if distinct keys reach `l2_max_entries`.
    /// Stops early if L2 pre-admission records a deferred OOM error.
    /// Returns `(consumed_rows, hashes_computed)`.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct L2 keys exceeds `u32::MAX`.
    pub(crate) fn ingest_fixed_count_star_l2(
        &mut self,
        keys: &[K],
        aggs: &[AggKind],
    ) -> (usize, usize) {
        let mut pos = 0usize;
        let mut hashes = 0usize;
        while pos < keys.len() {
            let k = keys[pos];
            let start = pos;
            pos += 1;
            while pos < keys.len() && keys[pos] == k {
                pos += 1;
            }
            let Some((slot_idx, did_hash)) = self.l2_get_or_insert_fixed(k, aggs) else {
                return (start, hashes);
            };
            hashes += usize::from(did_hash);
            if self.num_aggs > 0 {
                self.l2_accs[slot_idx].lo =
                    self.l2_accs[slot_idx].lo.wrapping_add((pos - start) as u64);
            }
            if self.l2_keys.len() >= self.l2_max_entries {
                self.enter_scatter_mode();
                return (pos, hashes);
            }
        }
        (keys.len(), hashes)
    }

    /// Maps leading fixed-width `keys` into L2 slot indices in `slot_indices`
    /// without materializing an intermediate `(K, u64)` vector, bypassing
    /// hashing and probing for consecutive identical keys.
    ///
    /// Returns `(consumed_rows, hashes_computed, overflowed)`. When
    /// `overflowed` is `true`, the caller must finish updating L2 accumulators
    /// for `0..consumed_rows` and then call [`Self::enter_scatter_mode`] before
    /// scattering `&keys[consumed_rows..]`. Stops early with `overflowed = false`
    /// if L2 pre-admission records a deferred OOM error.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct L2 keys exceeds `u32::MAX`.
    pub(crate) fn prepare_fixed_l2_slots(
        &mut self,
        keys: &[K],
        aggs: &[AggKind],
        slot_indices: &mut Vec<u32>,
    ) -> (usize, usize, bool) {
        slot_indices.clear();
        slot_indices.reserve(keys.len());
        let mut hashes = 0usize;
        let mut pos = 0usize;
        while pos < keys.len() {
            let k = keys[pos];
            let Some((slot_idx, did_hash)) = self.l2_get_or_insert_fixed(k, aggs) else {
                return (pos, hashes, false);
            };
            hashes += usize::from(did_hash);
            let slot_u32 = u32::try_from(slot_idx).expect("L2 slot fits in u32");
            slot_indices.push(slot_u32);
            pos += 1;
            while pos < keys.len() && keys[pos] == k {
                slot_indices.push(slot_u32);
                pos += 1;
            }
            if self.l2_keys.len() >= self.l2_max_entries {
                return (pos, hashes, true);
            }
        }
        (keys.len(), hashes, false)
    }

    /// Scattered-mode count-only (`cols.is_empty()`) ingestion over fixed-width
    /// `keys`: collapses consecutive identical keys into `(key, run_len)` runs
    /// in registers, hashes once per run, and flushes via
    /// [`IngestSwwcRunStage`].
    ///
    /// Returns the number of key hashes actually computed.
    ///
    /// # Panics
    ///
    /// Panics if a clamped run-length chunk exceeds `u16::MAX` (unreachable).
    pub(crate) fn scatter_fixed_count_only_runs(&mut self, keys: &[K]) -> usize {
        if keys.is_empty() {
            return 0;
        }
        let Some(mut stage) = IngestSwwcRunStage::<K>::from_state(self) else {
            return 0;
        };
        let mut hashes = 0usize;
        let mut pos = 0usize;
        while pos < keys.len() {
            let k = keys[pos];
            let start = pos;
            pos += 1;
            while pos < keys.len() && keys[pos] == k {
                pos += 1;
            }
            let h = k.hash_fixed();
            hashes += 1;
            let mut remaining = pos - start;
            while remaining > 0 {
                let chunk = remaining.min(usize::from(u16::MAX));
                let chunk_u16 = u16::try_from(chunk).expect("clamped to u16::MAX");
                stage.push_run(k, h, chunk_u16, self);
                remaining -= chunk;
            }
        }
        stage.flush(self);
        hashes
    }

    /// Scattered-mode ingestion with aggregate columns over fixed-width `keys`,
    /// reusing the partition index across consecutive identical keys to avoid
    /// redundant hashing.
    ///
    /// Returns the number of key hashes actually computed.
    ///
    /// # Panics
    ///
    /// Panics if `selection` indices starting at `start_offset` are out of
    /// bounds for `resolved`.
    pub(crate) fn scatter_fixed_slice_with_cols(
        &mut self,
        keys: &[K],
        selection: RowSelection<'_>,
        start_offset: usize,
        resolved: ResolvedSegment<'_>,
        work: &mut SegmentWorkBufs,
    ) -> usize {
        if keys.is_empty() {
            return 0;
        }
        let num_parts = self.partition_plan.num_partitions();
        let mut hashes = 0usize;
        let mut prev_narrow = None;
        let mut prev_wide = None;
        let records = self.block_records[0];
        for (idx, keys) in keys.chunks(records).enumerate() {
            let start_offset = start_offset + idx * records;
            if !self.prepare_scatter_routes(work, keys.len()) {
                return hashes;
            }

            if num_parts <= 256 {
                let prev = &mut prev_narrow;
                for &key in keys {
                    let p = if let Some((prev_k, prev_p)) = *prev
                        && prev_k == key
                    {
                        prev_p
                    } else {
                        let h = key.hash_fixed();
                        hashes += 1;
                        let p = u8::try_from(self.partition_plan.partition_for_hash(h))
                            .expect("partition index fits in u8");
                        *prev = Some((key, p));
                        p
                    };
                    work.part_indices.push(p);
                    work.part_counts[usize::from(p)] += 1;
                }
                for (p, &cnt) in work.part_counts.iter().enumerate() {
                    if cnt > 0 && !self.roll_payload_block(p, cnt, resolved) {
                        return hashes;
                    }
                }
                for (&key, &p) in keys.iter().zip(work.part_indices.iter()) {
                    self.scatter_parts[usize::from(p)].keys.push(key);
                }
                match selection {
                    RowSelection::Dense => {
                        resolved.scatter_contiguous(
                            start_offset,
                            &work.part_indices,
                            &mut self.scatter_parts,
                        );
                    }
                    RowSelection::Selected(row_indices) => {
                        resolved.scatter_selected(
                            &row_indices[start_offset..start_offset + keys.len()],
                            &work.part_indices,
                            &mut self.scatter_parts,
                        );
                    }
                }
            } else {
                let prev = &mut prev_wide;
                for &key in keys {
                    let p = if let Some((prev_k, prev_p)) = *prev
                        && prev_k == key
                    {
                        prev_p
                    } else {
                        let h = key.hash_fixed();
                        hashes += 1;
                        let p = u16::try_from(self.partition_plan.partition_for_hash(h))
                            .expect("partition index fits in u16");
                        *prev = Some((key, p));
                        p
                    };
                    work.part_indices_u16.push(p);
                    work.part_counts[usize::from(p)] += 1;
                }
                for (p, &cnt) in work.part_counts.iter().enumerate() {
                    if cnt > 0 && !self.roll_payload_block(p, cnt, resolved) {
                        return hashes;
                    }
                }
                for (&key, &p) in keys.iter().zip(work.part_indices_u16.iter()) {
                    self.scatter_parts[usize::from(p)].keys.push(key);
                }
                self.scatter_cols_wide_banks(start_offset, selection, resolved, work);
            }
        }
        hashes
    }
}

impl WorkerKeyState<u128> {
    /// Single-pass SWWC scatter for `FixedU128` with inline-packed aggregate
    /// payload in the high bits: hashes `w & key_mask` to choose the radix
    /// partition (reusing the hash across consecutive identical key bits) and
    /// flushes 64 B (4 × `u128`) cache-line bursts into
    /// `scatter_parts[p].keys` with zero `part_indices` or `run_lens`.
    ///
    /// Returns the number of key hashes actually computed.
    pub(crate) fn scatter_inline_u128_segment(
        &mut self,
        packed_keys: &[u128],
        key_mask: u128,
    ) -> usize {
        let Some(mut stage) = IngestSwwcStage::<u128>::from_state(self) else {
            return 0;
        };
        let mut hashes = 0usize;
        let mut prev: Option<(u128, u64)> = None;
        for &w in packed_keys {
            let key_bits = w & key_mask;
            let h = if let Some((prev_bits, prev_h)) = prev
                && prev_bits == key_bits
            {
                prev_h
            } else {
                let h = mix_u128(key_bits);
                hashes += 1;
                prev = Some((key_bits, h));
                h
            };
            stage.push(w, h, self);
        }
        stage.flush(self);
        hashes
    }
}

impl WorkerKeyState<HashedGermanStr> {
    /// Ingests one dense composite segment directly from resolved fixed words
    /// and dictionary handles.
    ///
    /// Each row is probed once against the L2 table by `(hash, exact
    /// cross-dictionary equality)`; adjacent identical rows reuse the previous
    /// hash and slot. An owned arena record is allocated only when a probe
    /// misses and inserts a new group. Supported aggregate states (`Empty`,
    /// `CountStar`, `FixedOps`) are updated directly inside the single-probe
    /// loop without staging slot indices; unsupported layouts (`MinBytes` /
    /// `MaxBytes`) retain the exact columnar fallback. When the L2 table
    /// overflows (high-cardinality input), the remaining rows bypass L2 into the
    /// radix scatter buffers carrying their hashes.
    ///
    /// `tail_khs` is reusable scratch for the scattered tail keys.
    #[allow(
        clippy::too_many_arguments,
        reason = "composite ingest threads the resolved rows, layout, ingest plan, key words, aggregate view, scratch, and counters of one segment"
    )]
    pub(crate) fn ingest_composite_segment(
        &mut self,
        rows: &CompositeRows,
        layout: CompositeLayout,
        plan: &FixedIngestPlan,
        fixed_keys: &[u128],
        resolved: ResolvedSegment<'_>,
        aggs: &[AggKind],
        dicts: &[BorrowedDict],
        arena: &mut StrArena,
        work: &mut SegmentWorkBufs,
        tail_khs: &mut Vec<(HashedGermanStr, u64)>,
        stats: &mut CompositeIngestStats,
    ) {
        let n = rows.len();
        stats.rows = stats.rows.saturating_add(n);
        if n == 0 {
            return;
        }
        let mut start_pos = 0usize;
        if !self.scattered_mode {
            let mut overflowed = false;
            let mut prev_slot = 0usize;
            match plan {
                FixedIngestPlan::Empty => {
                    for r in 0..n {
                        if !rows.same_as_prev(fixed_keys, r) {
                            let probe = rows.probe_at(fixed_keys, r);
                            stats.hashes = stats.hashes.saturating_add(1);
                            stats.probes = stats.probes.saturating_add(1);
                            prev_slot = self.l2_probe_composite(
                                rows, layout, probe, r, aggs, dicts, arena, stats,
                            );
                        }
                        let _ = prev_slot;
                        start_pos = r + 1;
                        if self.l2_keys.len() >= self.l2_max_entries {
                            overflowed = true;
                            break;
                        }
                    }
                }
                FixedIngestPlan::CountStar => {
                    for r in 0..n {
                        let slot = if rows.same_as_prev(fixed_keys, r) {
                            prev_slot
                        } else {
                            let probe = rows.probe_at(fixed_keys, r);
                            stats.hashes = stats.hashes.saturating_add(1);
                            stats.probes = stats.probes.saturating_add(1);
                            let slot = self.l2_probe_composite(
                                rows, layout, probe, r, aggs, dicts, arena, stats,
                            );
                            prev_slot = slot;
                            slot
                        };
                        self.l2_accs[slot].lo = self.l2_accs[slot].lo.wrapping_add(1);
                        start_pos = r + 1;
                        if self.l2_keys.len() >= self.l2_max_entries {
                            overflowed = true;
                            break;
                        }
                    }
                }
                FixedIngestPlan::FixedOps(ops) => {
                    let num_aggs = self.num_aggs;
                    for r in 0..n {
                        let slot = if rows.same_as_prev(fixed_keys, r) {
                            prev_slot
                        } else {
                            let probe = rows.probe_at(fixed_keys, r);
                            stats.hashes = stats.hashes.saturating_add(1);
                            stats.probes = stats.probes.saturating_add(1);
                            let slot = self.l2_probe_composite(
                                rows, layout, probe, r, aggs, dicts, arena, stats,
                            );
                            prev_slot = slot;
                            slot
                        };
                        let base = slot * num_aggs;
                        let group_accs = &mut self.l2_accs[base..base + num_aggs];
                        for &op in ops {
                            op.update_row(group_accs, resolved, r);
                        }
                        start_pos = r + 1;
                        if self.l2_keys.len() >= self.l2_max_entries {
                            overflowed = true;
                            break;
                        }
                    }
                }
                FixedIngestPlan::Generic => {
                    work.l2_slot_indices.clear();
                    work.l2_slot_indices.reserve(n);
                    for r in 0..n {
                        let slot = if rows.same_as_prev(fixed_keys, r) {
                            prev_slot
                        } else {
                            let probe = rows.probe_at(fixed_keys, r);
                            stats.hashes = stats.hashes.saturating_add(1);
                            stats.probes = stats.probes.saturating_add(1);
                            let slot = self.l2_probe_composite(
                                rows, layout, probe, r, aggs, dicts, arena, stats,
                            );
                            prev_slot = slot;
                            slot
                        };
                        work.l2_slot_indices
                            .push(u32::try_from(slot).expect("L2 slot fits in u32"));
                        start_pos = r + 1;
                        if self.l2_keys.len() >= self.l2_max_entries {
                            overflowed = true;
                            break;
                        }
                    }
                    let store = StrStore::single(dicts, arena.as_slice());
                    AccSlot::update_l2_from_resolved(
                        &mut self.l2_accs,
                        aggs,
                        resolved,
                        &work.l2_slot_indices,
                        RowSelection::Dense.prefix_slice(start_pos),
                        &store,
                    );
                }
            }
            if overflowed {
                self.enter_scatter_mode();
            }
            if start_pos >= n {
                return;
            }
        }
        rows.materialize_tail(layout, fixed_keys, start_pos, arena, stats, tail_khs);
        self.scatter_tail(
            tail_khs,
            start_pos,
            RowSelection::Dense,
            resolved,
            (dicts, arena),
            work,
        );
    }

    /// Probes the L2 table for composite row `r` and returns its slot, building
    /// the owned arena record only when the probe misses.
    #[inline]
    #[allow(
        clippy::too_many_arguments,
        reason = "one probe threads rows, layout, identity, row index, aggregates, scratch, and counters"
    )]
    fn l2_probe_composite(
        &mut self,
        rows: &CompositeRows,
        layout: CompositeLayout,
        probe: CompositeProbe,
        r: usize,
        aggs: &[AggKind],
        dicts: &[BorrowedDict],
        arena: &mut StrArena,
        stats: &mut CompositeIngestStats,
    ) -> usize {
        let hash = probe.hash();
        let th = table_hash(hash);
        let next_idx = u32::try_from(self.l2_keys.len()).expect("L2 keys fit in u32");
        let (idx, inserted) = {
            let store = StrStore::single(dicts, arena.as_slice());
            let keys_ref: &[HashedGermanStr] = &self.l2_keys;
            let hashes_ref: &[u64] = &self.l2_hashes;
            let (&mut idx, inserted) = self.l2_table.get_or_insert_with(
                th,
                |&slot| {
                    let s = slot as usize;
                    hashes_ref[s] == hash
                        && rows.eq_stored(layout, probe, r, keys_ref[s].str, &store)
                },
                |&slot| table_hash(hashes_ref[slot as usize]),
                || next_idx,
            );
            (idx, inserted)
        };
        if inserted {
            let key = rows.materialize(layout, probe, r, arena);
            stats.arena_records = stats.arena_records.saturating_add(1);
            self.l2_keys.push(key);
            self.l2_hashes.push(hash);
            if self.num_aggs > 0
                && self.l2_accs.len().saturating_add(self.num_aggs) > self.l2_accs.capacity()
            {
                self.l2_accs.reserve(self.num_aggs);
            }
            for kind in aggs {
                self.l2_accs.push(AccSlot::init(kind));
            }
        }
        idx as usize
    }
}

#[cfg(test)]
impl<K: GroupKey> WorkerKeyState<K> {
    /// Returns the L2-resident distinct keys and their flat row-major accumulators.
    pub(crate) fn l2_keys_and_accs(&self) -> (&[K], &[AccSlot]) {
        (&self.l2_keys, &self.l2_accs)
    }

    /// Returns the total rows retained in raw scatter buffers and flushed parts
    /// are not counted; only raw (unaggregated) scattered keys are returned.
    pub(crate) fn scattered_key_count(&self) -> usize {
        let done: usize = self
            .completed_scatter_parts
            .iter()
            .flat_map(|v| v.iter())
            .map(|p| p.keys.len())
            .sum();
        done + self
            .scatter_parts
            .iter()
            .map(|p| p.keys.len())
            .sum::<usize>()
    }
}

/// Pooled capacity rounding and oversized bursts must not enlarge logical blocks.
#[test]
fn successive_worker_scatter_blocks_preserve_aligned_payload() {
    let plan = PartitionPlan::default_plan();
    let mut worker =
        WorkerKeyState::<u64>::new_with_plan(&[], &ScatterSpec::build(&[]), None, plan)
            .expect("unpooled");
    let records = 32_704 / size_of::<u64>();
    worker.push_scatter_keys_burst(0, &vec![1; records]);
    assert!(worker.completed_scatter_parts[0].is_empty());
    let before = worker.allocated_bytes();
    worker.push_scatter_keys_burst(0, &[2]);
    assert_eq!(worker.completed_scatter_parts[0].len(), 1);
    assert!(worker.allocated_bytes() > before);
    worker.push_scatter_keys_burst(0, &vec![1; 4 * records]);
    let runs = worker.block_records[1];
    worker.push_scatter_rle_burst(1, &[2], &[3]);
    worker.push_scatter_rle_burst(1, &vec![4; runs], &vec![5; runs]);
    let parts = worker.finish(0, &[]);
    let blocks = &parts.scattered[1];
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].keys.len(), runs);
    assert_eq!(blocks[0].run_lens.len(), runs);
    assert_eq!(blocks[0].run_lens[0], 3);
    assert_eq!(blocks[1].keys, [4]);
    assert_eq!(blocks[1].run_lens, [5]);
    let lengths: Vec<_> = parts.scattered[0]
        .iter()
        .map(|block| block.keys.len())
        .collect();
    assert_eq!(lengths, [records, records, records, records, records, 1]);
}

/// The maximum fanout is charged before the first row, even for count only.
#[test]
fn wide_directories_are_admitted_before_allocation() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    let plan = PartitionPlan::with_bits(11);
    let bytes = 2048 * (2 * size_of::<Vec<u8>>() + size_of::<PartitionScatter<u64>>());
    for limit in [bytes - 1, bytes] {
        let pool: std::sync::Arc<dyn MemoryPool> =
            std::sync::Arc::new(GreedyMemoryPool::new(limit));
        let state =
            WorkerKeyState::<u64>::new_with_plan(&[], &ScatterSpec::build(&[]), Some(&pool), plan);
        if limit < bytes {
            assert!(matches!(state, Err(DataFusionError::ResourcesExhausted(_))));
        } else {
            let worker = state.expect("exact fit");
            assert_eq!(pool.reserved(), bytes);
            assert_eq!(worker.allocated_bytes(), bytes);
        }
        assert_eq!(pool.reserved(), 0);
    }
}

#[cfg(test)]
thread_local! {
    /// Directory entries initialized for staging or revisited by full worker accounting.
    static ACCOUNTING_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A mixed dictionary rebuild may scan directories only a constant number of times.
#[tokio::test]
async fn mixed_dictionary_accounting_is_linear_at_maximum_fanout() {
    let plan = PartitionPlan::with_bits(11);
    ACCOUNTING_VISITS.set(0);
    super::super::tests::mixed_dictionary_counts(plan);
    assert!((1..=4 * plan.num_partitions()).contains(&ACCOUNTING_VISITS.get()));
}

/// Assembly keeps live blocks and destination lists while retiring staging and worker lists.
#[test]
fn populated_wide_worker_releases_temporary_backing_before_merge() {
    use super::super::{
        assemble_ingest_partitions,
        ingest::WorkerState,
        key_layout::{FixedKeySchema, KeyLayout},
        memory::IngestReservationPool,
        merge::MergeAdmission,
        partitions::IngestPartitions,
    };
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;
    let plan = PartitionPlan::with_bits(11);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let aggs = [AggKind::CountStar];
    {
        let mut state = WorkerKeyState::<u64>::new_with_plan(
            &aggs,
            &ScatterSpec::build(&aggs),
            Some(&pool),
            plan,
        )
        .expect("worker");
        state.ingest_fixed_count_star_l2(&[9, 9, 10], &aggs);
        state.enter_scatter_mode();
        state.scatter_fixed_count_only_runs(&[1, 1, 2, 2]);
        assert!(state.swwc_heap.is_some());
        let runs = state.block_records[1];
        state.push_scatter_rle_burst(0, &vec![3; runs], &vec![2; runs]);
        state.push_scatter_rle_burst(0, &[4], &[2]);
        let schema =
            FixedKeySchema::try_new(&[(0, arrow::datatypes::DataType::Int64, false)], 64, false)
                .expect("schema");
        let mut worker = WorkerState::FixedU64 {
            schema: schema.clone(),
            state,
        };
        let mut tracked = TrackedReservation::new("worker", &pool);
        worker
            .reconcile_scatter_preadmit(&mut tracked, worker.allocated_bytes(), true)
            .expect("final worker accounting");
        let mut ingest = IngestReservationPool::with_capacity(&pool, 3).expect("directory");
        ingest.push_worker(tracked);
        worker.take_scatter_reservations(&ingest).expect("transfer");
        let mut data = assemble_ingest_partitions(
            vec![worker],
            &KeyLayout::FixedU64(schema),
            &aggs,
            &StrStore::new(&[], &[]),
            plan.num_partitions(),
            &pool,
            &ingest,
        )
        .expect("assembly");
        let IngestPartitions::FixedU64 { parts, .. } = &mut data else {
            panic!("fixed lane")
        };
        let mut live =
            size_of_val(parts.as_ref()) + ingest.capacity() * size_of::<TrackedReservation>();
        assert!(
            parts[0]
                .get_mut()
                .expect("exclusive")
                .as_ref()
                .expect("input")
                .scattered
                .len()
                >= 2
        );
        for slot in parts.iter_mut() {
            let input = slot.get_mut().expect("exclusive").as_ref().expect("input");
            live += input.flushed.capacity() * size_of::<FlushedPart<u64>>();
            live += input
                .flushed
                .iter()
                .map(FlushedPart::allocated_bytes)
                .sum::<usize>();
            live += input.scattered.capacity() * size_of::<PartitionScatter<u64>>();
            for block in &input.scattered {
                live += block.allocated_bytes() + size_of_val(block.cols.as_slice());
            }
        }
        assert_eq!(pool.reserved(), live);
        let admission = MergeAdmission::acquire(&mut data, &aggs, None, &pool, 1).expect("merge");
        assert!(pool.reserved() > live);
        drop(admission);
        assert_eq!(pool.reserved(), live);
    }
    assert_eq!(pool.reserved(), 0);
}

/// Finalized empty directories must not become merge payload.
#[test]
fn consumed_directories_release_their_reservation_at_handoff() {
    let pool: std::sync::Arc<dyn MemoryPool> = std::sync::Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(1 << 20),
    );
    let aggs = [AggKind::CountStar];
    let mut state = WorkerKeyState::<u64>::new_with_plan(
        &aggs,
        &ScatterSpec::build(&aggs),
        Some(&pool),
        PartitionPlan::with_bits(11),
    )
    .expect("directories");
    let transferred = state.take_scatter_reservation();
    assert!(pool.reserved() > 0);
    drop(state.finish(0, &aggs));
    assert_eq!(pool.reserved(), 0);
    drop(transferred);
}

/// Both flush representations require the entire temporary directory before publishing keys.
#[test]
fn wide_flush_directories_refuse_and_settle() {
    use super::dense_u32::DenseU32Table;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;
    let plan = PartitionPlan::with_bits(11);
    let aggs = [AggKind::CountStar];
    let spec = ScatterSpec::build(&aggs);
    let base = WorkerKeyState::<u32>::directory_bytes(2048, spec.cols.len());
    let flush = 2048 * size_of::<FlushedPart<u32>>();
    for dense in [false, true] {
        let destination = size_of::<u32>() + size_of::<AccSlot>() + size_of::<FlushedPart<u32>>();
        for available in [
            flush - 1,
            flush,
            flush + destination - 1,
            flush + destination,
        ] {
            let fits = available == flush + destination;
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(base + available));
            let mut worker =
                WorkerKeyState::new_with_plan(&aggs, &spec, Some(&pool), plan).expect("worker");
            if dense {
                let mut table = DenseU32Table::try_init(&[42], &aggs).expect("dense");
                table.ingest_count_star(&[42]);
                table.flush_into_parts(&mut worker);
                if !fits {
                    let mut retry =
                        WorkerKeyState::new_with_plan(&aggs, &spec, None, plan).expect("retry");
                    table.flush_into_parts(&mut retry);
                    let part = &retry.flushed_parts[plan.partition_for_hash(42u32.hash_fixed())][0];
                    assert_eq!(part.keys, [42]);
                    assert_eq!(part.accs[0].lo, 1);
                }
            } else {
                worker = worker.with_l2_max_entries(1);
                let arena = StrArena::new();
                let folded = [AccSlot::init(&aggs[0])];
                worker.ingest_pre_resolved_dict_run(
                    (42u32, 42u32.hash_fixed()),
                    (None, 1),
                    &aggs,
                    &[],
                    &[],
                    &arena,
                );
                assert_eq!(worker.l2_keys.is_empty(), fits);
                if !fits {
                    assert!(worker.has_oom_err());
                    let backing = worker.allocated_bytes();
                    for key in 43u32..64 {
                        worker.ingest_pre_resolved_dict_run(
                            (key, key.hash_fixed()),
                            (None, 1),
                            &aggs,
                            &[],
                            &[],
                            &arena,
                        );
                        worker.ingest_pre_folded_accs(
                            key,
                            key.hash_fixed(),
                            &folded,
                            &aggs,
                            &[],
                            &arena,
                        );
                    }
                    assert_eq!(worker.l2_keys, [42]);
                    assert_eq!(worker.l2_hashes, [42u32.hash_fixed()]);
                    assert_eq!(worker.l2_accs.len(), 1);
                    assert_eq!(worker.allocated_bytes(), backing);
                }
            }
            if fits {
                worker.take_oom_err().expect("flush fits");
            } else {
                assert!(matches!(
                    worker.take_oom_err(),
                    Err(DataFusionError::ResourcesExhausted(_))
                ));
            }
            assert_eq!(
                worker.flushed_parts.iter().flatten().count(),
                usize::from(fits)
            );
            assert_eq!(pool.reserved(), base + usize::from(fits) * destination);
            drop(worker);
            assert_eq!(pool.reserved(), 0);
        }
    }
}

/// Builds a compressed key and its decoded destination for replay tests.
///
/// # Panics
/// Panics if the fixture cannot be compressed or registered.
#[cfg(test)]
fn compressed_replay_key(
    plan: PartitionPlan,
    hasher: &datafusion::common::hash_utils::LocalByteHasher,
) -> (
    std::sync::Arc<super::super::german_str::SharedBorrowedDicts>,
    HashedGermanStr,
    usize,
) {
    use super::super::german_str::{
        CompressedOnPairDict, GermanStr, SharedBorrowedDictRegistry, hash_opt_bytes,
    };
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;
    use vortex::array::{IntoArray as _, VortexSessionExecute as _, arrays::VarBinViewArray};
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut execution = session.create_execution_ctx();
    let source_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 24));
    let registry = SharedBorrowedDictRegistry::new(&source_pool, true);
    let texts: Vec<_> = (0..256)
        .map(|i| format!("https://example.org/page/{i:06}/detail"))
        .collect();
    let strings = VarBinViewArray::from_iter_str(texts.iter().map(String::as_str)).into_array();
    let compressed =
        vortex_onpair::onpair_compress(&strings, vortex_onpair::Config::default(), &mut execution)
            .expect("compress");
    let (slot, dict) = registry
        .get_or_try_register_compressed(&compressed, || {
            CompressedOnPairDict::try_new(&compressed, &mut execution).map(|v| v.map(Arc::new))
        })
        .expect("register")
        .expect("dictionary");
    let frozen = registry.freeze().expect("freeze");
    let token = dict.token_bytes_at(0);
    let key = HashedGermanStr::new(
        GermanStr::from_compressed_dict_entry(token, slot, 0),
        hash_opt_bytes(hasher, Some(token)),
    );
    let dst = plan.partition_for_hash(hash_opt_bytes(hasher, Some(texts[0].as_bytes())));
    (frozen, key, dst)
}

/// Repartitioning a compressed key must fund the moved null before publishing it.
#[tokio::test]
async fn redecode_refuses_unfunded_validity() {
    use super::super::agg_state::{ScatterColKind, TypedScatterCol};
    use super::super::german_str::{BYTE_HASHER_SEED, StrOutputDecoder};
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let plan = PartitionPlan::with_bits(11);
    let (frozen, key, dst) = compressed_replay_key(plan, &hasher);
    let store = StrStore::new(frozen.as_slice(), &[]);
    let mut col = TypedScatterCol::new(ScatterColKind::I64);
    let TypedScatterCol::I64(values) = &mut col else {
        unreachable!()
    };
    values.push_opt(None);
    let mut source = PartitionScatter {
        keys: vec![key],
        run_lens: vec![],
        cols: vec![col],
    };
    let fixed = 2
        * (4 * size_of::<HashedGermanStr>() + size_of::<TypedScatterCol>() + 4 * size_of::<i64>());
    for extra in [63, 64] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(fixed + extra));
        let mut tracked = TrackedReservation::new("redecode", &pool);
        let mut stage = RedecodeStage::new(plan.num_partitions());
        let result = RedecodeCtx {
            store: &store,
            decoder: &mut StrOutputDecoder::new(),
            arena: &mut StrArena::new(),
            arena_id: 0,
            hasher: &hasher,
        }
        .redecode_scatter_block(dst ^ 1, plan, &mut source, &mut stage, &mut tracked);
        if extra == 63 {
            assert!(matches!(
                result,
                Err(DataFusionError::ResourcesExhausted(_))
            ));
            let moved = stage.slots[dst].as_ref().expect("destination");
            assert_eq!(moved.cols[0].allocated_bytes(), 4 * size_of::<i64>());
            assert_eq!(tracked.reserved(), fixed);
            assert_eq!(source.keys.len(), 1);
            assert!(source.keys[0].str.is_compressed_ref());
            assert!(!source.cols[0].is_valid(0));
        } else {
            result.expect("validity fits");
            assert_eq!(source.allocated_bytes(), 0);
            assert_eq!(source.cols.len(), 1);
            let (route, block) = stage.drain().next().expect("moved row");
            assert_eq!(route, dst);
            assert!(!block.cols[0].is_valid(0));
            assert_eq!(block.cols[0].allocated_bytes(), 4 * size_of::<i64>() + 64);
            assert_eq!(tracked.reserved(), fixed + 64);
        }
        drop((stage, tracked));
        assert_eq!(pool.reserved(), 0);
    }
}

/// A fully moved active run leaves only the destination, arena and directories.
#[tokio::test]
async fn compressed_active_run_settles_before_merge() {
    use super::super::german_str::{BYTE_HASHER_SEED, StrOutputDecoder};
    use super::super::{
        assemble_ingest_partitions,
        ingest::WorkerState,
        key_layout::{KeyLayout, StrKeySchema},
        memory::IngestReservationPool,
        merge::MergeAdmission,
        partitions::IngestPartitions,
    };
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let plan = PartitionPlan::with_bits(11);
    let (frozen, key, dst) = compressed_replay_key(plan, &hasher);
    let store = StrStore::new(frozen.as_slice(), &[]);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    {
        let layout = KeyLayout::GermanStr(StrKeySchema {
            proj_col: 0,
            data_type: arrow::datatypes::DataType::Utf8,
            nullable: false,
        });
        let aggs = [AggKind::CountStar];
        let mut worker = WorkerState::new_with_plan(
            &layout,
            &aggs,
            &ScatterSpec::build(&aggs),
            None,
            Some(&pool),
            plan,
        )
        .expect("string worker");
        let WorkerState::GermanStr { state, .. } = &mut worker else {
            unreachable!()
        };
        let src = plan.partition_for_hash(key.hash);
        assert_ne!(src, dst);
        state.enter_scatter_mode();
        state.push_scatter_rle_burst(src, &[key], &[7]);
        let mut tracked = TrackedReservation::new("replay", &pool);
        let mut arena = StrArena::new();
        worker
            .redecode_compressed(
                &store,
                &mut StrOutputDecoder::new(),
                &mut arena,
                0,
                &hasher,
                &mut tracked,
            )
            .expect("move run");
        let mut ingest = IngestReservationPool::with_capacity(&pool, 3).expect("directory");
        ingest.push_worker(tracked);
        worker.take_scatter_reservations(&ingest).expect("transfer");
        let mut data = assemble_ingest_partitions(
            vec![worker],
            &layout,
            &aggs,
            &store,
            plan.num_partitions(),
            &pool,
            &ingest,
        )
        .expect("assembly");
        let IngestPartitions::GermanStr { parts, .. } = &mut data else {
            unreachable!()
        };
        let mut live = arena.allocated_bytes()
            + size_of_val(parts.as_ref())
            + ingest.capacity() * size_of::<TrackedReservation>();
        for (route, slot) in parts.iter_mut().enumerate() {
            let input = slot.get_mut().expect("exclusive").as_ref().expect("input");
            assert!(input.flushed.is_empty());
            assert_eq!(input.scattered.len(), usize::from(route == dst));
            live += input.flushed.capacity() * size_of::<FlushedPart<HashedGermanStr>>()
                + input.scattered.capacity() * size_of::<PartitionScatter<HashedGermanStr>>();
            for block in &input.scattered {
                assert_eq!(block.run_lens, [7]);
                live += block.allocated_bytes() + size_of_val(block.cols.as_slice());
            }
        }
        assert_eq!(pool.reserved(), live);
        let admission = MergeAdmission::acquire(&mut data, &aggs, None, &pool, 1).expect("merge");
        assert!(pool.reserved() > live);
        drop(admission);
        assert_eq!(pool.reserved(), live);
    }
    assert_eq!(pool.reserved(), 0);
}

/// Growing Arrow validity at row 513 needs the old and new buffers together.
#[test]
fn redecode_bitmap_growth_requires_overlap() {
    use super::super::agg_state::{ScatterColKind, TypedScatterCol};
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;
    let mut source = TypedScatterCol::new(ScatterColKind::I64);
    let TypedScatterCol::I64(values) = &mut source else {
        unreachable!()
    };
    values.push_opt(None);
    values.push_opt(Some(42));
    let payload = 513 * size_of::<i64>();
    for available in [128, 192] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(payload + available));
        let mut tracked = TrackedReservation::new("bitmap growth", &pool);
        let mut dest = source.new_empty_like();
        dest.reserve_redecode(513, &mut tracked)
            .expect("values fit");
        for row in 0..512 {
            dest.push_row_from(&source, usize::from(row != 0), &mut tracked)
                .expect("initial bitmap");
        }
        assert_eq!(tracked.reserved(), payload + 64);
        let result = dest.push_row_from(&source, 1, &mut tracked);
        if available == 128 {
            assert!(matches!(
                result,
                Err(DataFusionError::ResourcesExhausted(_))
            ));
            assert_eq!(dest.allocated_bytes(), payload + 64);
        } else {
            result.expect("replacement fits");
            assert_eq!(dest.allocated_bytes(), payload + 128);
            assert!(dest.is_valid(512));
        }
        assert_eq!(tracked.reserved(), dest.allocated_bytes());
        assert!(!dest.is_valid(0));
        assert!(dest.is_valid(511));
        drop((dest, tracked));
        assert_eq!(pool.reserved(), 0);
    }
}

/// A fresh wide block reuses its directory descriptors and admits the first null.
#[test]
fn wide_first_payload_admits_validity_before_scatter() {
    use super::super::agg_state::ResolvedScatterCol;
    use arrow::datatypes::DataType;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;
    let plan = PartitionPlan::with_bits(11);
    let aggs = [AggKind::Sum {
        proj_col: 0,
        input_type: DataType::Int64,
        output_type: DataType::Int64,
        input_nullable: true,
    }];
    let spec = ScatterSpec::build(&aggs);
    let base = WorkerKeyState::<u64>::directory_bytes(2048, 1);
    let routes = 2048 * size_of::<usize>() + size_of::<u8>() + size_of::<u16>() + size_of::<u32>();
    let block = 2 * (size_of::<u64>() + size_of::<i64>()) + 4 * size_of::<PartitionScatter<u64>>();
    for (nullable, available) in [
        (false, block - 1),
        (true, block + 63),
        (false, block),
        (true, block + 64),
    ] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(base + routes + available));
        let mut worker = WorkerKeyState::<u64>::new_with_plan(&aggs, &spec, Some(&pool), plan)
            .expect("directories");
        worker.block_records[0] = 2;
        let mut work = SegmentWorkBufs::default();
        let cols = [ResolvedScatterCol::I64 {
            vals: vec![42],
            valid: vec![u8::from(!nullable)],
            has_nulls: nullable,
        }];
        let p = plan.partition_for_hash(1u64.hash_fixed());
        let original = worker.scatter_parts[p].cols.as_ptr();
        worker.scatter_fixed_slice_with_cols(
            &[1],
            RowSelection::Dense,
            0,
            ResolvedSegment {
                cols: &cols,
                agg_to_col: &spec.agg_to_col,
            },
            &mut work,
        );
        let result = worker.take_oom_err();
        let part = &worker.scatter_parts[p];
        if available < block + 64 * usize::from(nullable) {
            assert!(matches!(
                result,
                Err(DataFusionError::ResourcesExhausted(_))
            ));
            assert_eq!(part.allocated_bytes(), 0);
            assert_eq!(worker.completed_scatter_parts[p].capacity(), 0);
            assert_eq!(pool.reserved(), base + routes);
        } else {
            result.expect("exact fit");
            assert_eq!(part.keys, [1]);
            assert_eq!(part.cols[0].is_valid(0), !nullable);
            assert_eq!(
                pool.reserved(),
                worker.allocated_bytes() + work.allocated_bytes()
            );
        }
        assert_eq!(part.cols.as_ptr(), original);
        assert_eq!(cols[0].is_valid(0), !nullable);
        drop((worker, work));
        assert_eq!(pool.reserved(), 0);
    }
}

/// Wide bank selection must admit replacement storage while old routes remain live.
#[test]
fn wide_scatter_scratch_refuses_before_bank_replacement() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;
    let plan = PartitionPlan::with_bits(11);
    let spec = ScatterSpec::build(&[]);
    let base = WorkerKeyState::<u32>::directory_bytes(2048, 0);
    let limit = base + 2048 * size_of::<usize>() + 16 * 7;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
    let mut worker =
        WorkerKeyState::<u32>::new_with_plan(&[], &spec, Some(&pool), plan).expect("worker");
    let mut work = SegmentWorkBufs::default();
    assert!(worker.prepare_scatter_routes(&mut work, 8));
    assert!(!worker.prepare_scatter_routes(&mut work, 16));
    assert_eq!(work.bank_rows.capacity(), 8);
    assert_eq!(pool.reserved(), base + work.allocated_bytes());
    assert!(matches!(
        worker.take_oom_err(),
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    drop(work);
    drop(worker);
    assert_eq!(pool.reserved(), 0);
}

/// Empty strings route SUM payloads through a separate lane whose scratch
/// must retire before its blocks and the two slot directories enter merge.
#[test]
fn wide_empty_string_scatter_transfers_only_live_backing() {
    use super::super::{
        assemble_ingest_partitions,
        german_str::{BYTE_HASHER_SEED, GermanStr, SharedBorrowedDictRegistry},
        ingest::{FixedPlusStrLane, SegmentScratchBufs, WorkerState},
        key_layout::KeyLayout,
        memory::IngestReservationPool,
        merge::MergeAdmission,
        partitions::{FixedPlusStrPartitions, IngestPartitions},
        vector::{DecodedSegment, DictValuesCache, VortexColumn},
    };
    use arrow::datatypes::{DataType, Field};
    use datafusion::{
        common::hash_utils::LocalByteHasher, execution::memory_pool::GreedyMemoryPool,
    };
    use std::sync::Arc;
    use vortex::{
        array::{arrays::PrimitiveArray, validity::Validity},
        buffer::Buffer,
    };

    let plan = PartitionPlan::with_bits(11);
    let limit = 16 << 20;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
    let layout = KeyLayout::choose(&[
        (0, Arc::new(Field::new("id", DataType::Int64, false))),
        (1, Arc::new(Field::new("key", DataType::Utf8, false))),
    ]);
    let aggs = [AggKind::Sum {
        proj_col: 0,
        input_type: DataType::Int64,
        output_type: DataType::Int64,
        input_nullable: false,
    }];
    let spec = ScatterSpec::build(&aggs);
    let mut worker =
        WorkerState::new_with_plan(&layout, &aggs, &spec, None, Some(&pool), plan).expect("worker");
    let mut tracked = TrackedReservation::new("worker", &pool);
    {
        let WorkerState::FixedPlusStr(fps) = &mut worker else {
            panic!("composite worker")
        };
        let FixedPlusStrLane::U64 { empty_str, .. } = &mut fps.lane else {
            panic!("narrow lane")
        };
        WorkerKeyState::empty_lane(empty_str, &aggs, &spec, Some(&pool), plan)
            .expect("empty lane")
            .enter_scatter_mode();
        let mut bufs = SegmentScratchBufs {
            u64_keys: vec![1, 2, 3],
            str_keys: vec![(GermanStr::from_inline(b""), 0); 3],
            ..Default::default()
        };
        let seg = DecodedSegment {
            columns: vec![VortexColumn::Primitive {
                array: PrimitiveArray::new(Buffer::from(vec![1_i64, 2, 3]), Validity::NonNullable),
                validity: vortex::mask::Mask::new_true(3),
                offset: 0,
                len: 3,
            }],
            len: 3,
        };
        let mut scratch = WorkerScratch {
            shared_dicts: &SharedBorrowedDictRegistry::new(&pool, false),
            local_dicts: &mut Vec::new(),
            arena: &mut StrArena::new(),
            hasher: &LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            dict_cache: &mut DictValuesCache::default(),
            shared_eval: None,
            ctx: &mut vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty()),
        };
        fps.ingest_batched(&seg, &aggs, &spec, &mut scratch, &mut bufs)
            .expect("payload scatter");
        worker.take_oom_err().expect("scatter admitted");
        let retained = worker.allocated_bytes();
        worker
            .reconcile_scatter_preadmit(&mut tracked, retained + bufs.unreserved_bytes(), false)
            .expect("segment accounting");
        assert_eq!(pool.reserved(), retained + bufs.allocated_bytes());
    }
    {
        worker
            .reconcile_scatter_preadmit(&mut tracked, worker.allocated_bytes(), true)
            .expect("final worker accounting");
        let mut ingest = IngestReservationPool::with_capacity(&pool, 4).expect("directory");
        ingest.push_worker(tracked);
        worker.take_scatter_reservations(&ingest).expect("transfer");
        let mut data = assemble_ingest_partitions(
            vec![worker],
            &layout,
            &aggs,
            &StrStore::new(&[], &[]),
            plan.num_partitions(),
            &pool,
            &ingest,
        )
        .expect("assembly");
        let IngestPartitions::FixedPlusStr {
            lanes: FixedPlusStrPartitions::U64 { main, empty_str },
            ..
        } = &mut data
        else {
            panic!("narrow partitions")
        };
        let mut live = size_of_val(main.as_ref())
            + size_of_val(empty_str.as_ref())
            + ingest.capacity() * size_of::<TrackedReservation>();
        let mut rows = 0;
        for slot in empty_str.iter_mut() {
            let input = slot.get_mut().expect("exclusive").as_ref().expect("input");
            live += input.scattered.capacity() * size_of::<PartitionScatter<u64>>();
            for block in &input.scattered {
                rows += block.keys.len();
                live += block.allocated_bytes() + size_of_val(block.cols.as_slice());
            }
        }
        assert_eq!(rows, 3);
        assert_eq!(pool.reserved(), live);
        // Leave exactly 1 KiB so the grant takes half the remaining headroom.
        let peer = MemoryConsumer::new("peer").register(&pool);
        peer.try_grow(limit - live - 1024).expect("peer allocation");
        let admission = MergeAdmission::acquire(&mut data, &aggs, None, &pool, 1).expect("merge");
        assert_eq!(pool.reserved(), limit - 512);
        drop((admission, peer));
        assert_eq!(pool.reserved(), live);
    }
    assert_eq!(pool.reserved(), 0);
}
