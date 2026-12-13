//! Ingest stage of the 2-level cache-aware radix aggregation engine.
//!
//! Each pinned worker executes on its own local [`WorkerState`]:
//! - Maintains 1 L2-resident `FlatTagTable<u32>` sized from the admitted byte
//!   budget and physical key/accumulator layout (preserving live + flush
//!   overlap) plus 1-register consecutive-key RLE.
//! - On overflow, flushes the L2 table into pre-aggregated per-partition chunks
//!   and transitions into scattering directly into runtime `PartitionPlan` partitions
//!   L1/TLB-resident partition streams (`keys: Vec<K>` with NO 8 B hash —
//!   recomputed in ~3 cycles during merge — plus deduplicated native-width SoA
//!   [`super::agg_state::TypedScatterCol`]s; `COUNT(*)` scatters `0 B/row`).
//! - Resolves segment-level fixed-width key slices and string dictionaries ONCE
//!   per segment outside the row loop, and caches `local_dicts` per worker
//!   (refreshing only on dictionary miss).
//! - Reconciles DataFusion's `MemoryPool` immediately at ownership boundaries
//!   and transfers every worker's [`TrackedReservation`] into
//!   [`super::partitions::IngestOutput`] so ingest buffers remain accounted until
//!   the merge stage drains and drops them.

mod composite;
mod dense_u32;
mod dictionary;
mod fixed;
mod locked;
pub(crate) mod spill;
mod swwc;
mod worker;

use std::sync::Arc;

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::Result as DataFusionResult;
use datafusion::execution::disk_manager::DiskManager;
use datafusion::execution::memory_pool::{MemoryPool, MemoryReservation};
pub use tokio_util::sync::CancellationToken;

pub use spill::SealedSpillRun;
pub(crate) use spill::SpillPartitionItem;

use super::agg_state::{
    AccSlot, AggKind, ResolvedScatterCol, ResolvedSegment, RowSelection, ScatterSpec,
};
use super::german_str::{
    BorrowedDict, GermanStr, HashedGermanStr, STR_NULL_HASH, StrArena, StrOutputDecoder, StrStore,
    fp128_opt_lo, hash_opt_bytes, mix_u64, mix_u128,
};
use super::key_layout::{
    CompactFixed64StrKey, FixedKeySchema, FixedPlusStrSchema, GroupKey, KeyLayout,
    RowBytesKeySchema, StrKeySchema,
};
use super::memory::{IngestReservationPool, TrackedReservation};
use super::unordered_limit::LockedKeys;
use super::vector::{
    DecodedSegment, DictCodes, VortexColumn, WorkerScratch, resolve_str_segment, visit_dict_codes,
};
use crate::oracle::hash_partition::PartitionPlan;
use crate::oracle::memory::estimate_flat_tag_table_bytes;
use crate::storage::file_cache::extract_retained_flat_dict_any;

pub use self::dense_u32::DenseU32Table;
pub(crate) use self::dense_u32::{DenseU32Mode, update_direct_aggs_slice};
#[cfg(any(test, feature = "test-support"))]
pub use self::dense_u32::{dense_pays, dense_storage_bytes};
pub(crate) use self::dictionary::PendingDictPreAgg;
pub(crate) use self::dictionary::RedecodeCtx;
use self::fixed::{
    DictSlice, FixedPlusStrWord, ingest_fixed_l2_only, ingest_fixed_plus_str_dict_count_only,
    ingest_fixed_plus_str_resolved_count_only, ingest_fixed_plus_str_split,
    ingest_fixed_slice_into_worker, ingest_fixed_u32_segment, ingest_fixed_u64_segment,
    try_pack_u64_keys_direct,
};
pub(crate) use self::locked::LockedAggState;
#[cfg(test)]
pub(crate) use self::swwc::IngestRleSwwcStage;
pub(crate) use self::swwc::IngestSwwcRunStage;
#[cfg(test)]
pub(crate) use self::swwc::IngestSwwcStage;
use self::worker::FixedIntKey;
pub use self::worker::WorkerKeyState;
#[cfg(feature = "test-support")]
pub use self::worker::{ScatterCancellationObservation, observe_scatter_cancellation};

/// Computes the peak byte footprint of an L2 pre-aggregation table holding
/// `entries` distinct keys of width `key_bytes` with `num_aggs` accumulators
/// across `num_partitions` runtime partitions, including both live L2 storage
/// (`FlatTagTable`, geometrically rounded `l2_keys`, `l2_hashes`, and
/// `l2_accs`) and the overlapping L2→scatter flush copy.
#[inline]
#[must_use]
pub fn l2_table_peak_bytes(
    entries: usize,
    key_bytes: usize,
    num_aggs: usize,
    num_partitions: usize,
) -> usize {
    if entries == 0 {
        return 0;
    }
    let vec_cap = entries.checked_next_power_of_two().unwrap_or(usize::MAX);
    let acc_bytes = if num_aggs == 0 {
        0
    } else {
        entries
            .saturating_mul(num_aggs)
            .checked_next_power_of_two()
            .map_or(usize::MAX, |slots| {
                slots.saturating_mul(size_of::<AccSlot>())
            })
    };
    let l2_live = estimate_flat_tag_table_bytes(entries)
        .saturating_add(vec_cap.saturating_mul(key_bytes))
        .saturating_add(vec_cap.saturating_mul(size_of::<u64>()))
        .saturating_add(acc_bytes);
    let flush_overlap = entries
        .saturating_mul(2)
        .saturating_mul(key_bytes.saturating_add(num_aggs.saturating_mul(size_of::<AccSlot>())))
        .saturating_add(
            num_partitions.saturating_mul(4usize.saturating_mul(key_bytes).saturating_add(
                if num_aggs == 0 {
                    0
                } else {
                    4usize.saturating_mul(size_of::<AccSlot>())
                },
            )),
        );
    l2_live.saturating_add(flush_overlap)
}

/// Completed ingest chunks extracted from one worker for handoff to the merge stage.
pub struct FinishedWorkerParts<K: GroupKey> {
    /// Pre-aggregated L2-flushed chunks per runtime radix partition.
    pub flushed: Vec<Vec<super::partitions::FlushedPart<K>>>,
    /// Raw scattered chunks per runtime radix partition.
    pub scattered: Vec<Vec<super::partitions::PartitionScatter<K>>>,
    /// Optional sealed disk-backed spill run streamed partition-by-partition
    /// during merge without reconstructing spilled frames in memory.
    pub spill: Option<Arc<spill::SealedSpillRun<K>>>,
    /// Optional 1-slot `NULL` side accumulator for single-column nullable fixed keys.
    pub null_acc: Option<Vec<AccSlot>>,
}

#[cfg(any(test, feature = "test-support"))]
impl<K: GroupKey> FinishedWorkerParts<K> {
    /// Streams all in-memory and disk-spilled `(key, count)` records for a
    /// single partition `p` using the production 4 KiB [`spill::SealedSpillRun`]
    /// streaming refill path, checking `cancel` at every spilled frame boundary.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, I/O, or spill framing errors.
    pub fn stream_partition_counts(
        &self,
        p: usize,
        aggs: &[AggKind],
        cancel: Option<&tokio_util::sync::CancellationToken>,
        mut on_entry: impl FnMut(K, u64),
    ) -> DataFusionResult<()> {
        let num_aggs = aggs.len();
        if let Some(chunks) = self.flushed.get(p) {
            for chunk in chunks {
                for (i, &k) in chunk.keys.iter().enumerate() {
                    let c = if num_aggs > 0 {
                        chunk.accs[i * num_aggs].lo
                    } else {
                        1
                    };
                    on_entry(k, c);
                }
            }
        }
        if let Some(blocks) = self.scattered.get(p) {
            for block in blocks {
                if block.run_lens.is_empty() {
                    for &k in &block.keys {
                        on_entry(k, 1);
                    }
                } else {
                    for (&k, &rl) in block.keys.iter().zip(&block.run_lens) {
                        on_entry(k, u64::from(rl));
                    }
                }
            }
        }
        if let Some(spill) = self.spill.as_ref() {
            spill.stream_partition(p, aggs, cancel, None, |item| {
                match item {
                    spill::SpillPartitionItem::Flushed(k, accs) => {
                        let c = accs.first().map_or(1, |a| a.lo);
                        on_entry(k, c);
                    }
                    spill::SpillPartitionItem::KeyCount(k, c) => on_entry(k, c),
                    spill::SpillPartitionItem::ScatterBlock(block) => {
                        for &k in &block.keys {
                            on_entry(k, 1);
                        }
                    }
                }
                Ok(true)
            })?;
        }
        Ok(())
    }
}

/// Packs non-empty merge partitions into contiguous `[start, end)` batches
/// fitting within `budget_bytes` using [`crate::oracle::hash_partition::pack_partitions_within_budget`].
pub(crate) fn plan_merge_partition_batches(
    partition_rows: &[u64],
    record_bytes: usize,
    floor_bytes: u64,
    budget_bytes: u64,
) -> Vec<(u32, u32)> {
    let mut batches = Vec::new();
    crate::oracle::hash_partition::pack_partitions_within_budget(
        partition_rows,
        record_bytes,
        floor_bytes,
        budget_bytes,
        &mut batches,
    );
    batches
}

/// Solves for the largest distinct-entry capacity `n` whose
/// [`l2_table_peak_bytes`] fits within `budget_bytes` across the exact physical
/// layout (no fixed entry or 8 MiB ceilings).
///
/// Returns `0` when even a single entry exceeds `budget_bytes` so the worker
/// starts directly in scatter mode.
#[must_use]
pub fn l2_max_entries_for_budget(
    key_bytes: usize,
    num_aggs: usize,
    num_partitions: usize,
    budget_bytes: usize,
) -> usize {
    if budget_bytes == 0
        || l2_table_peak_bytes(1, key_bytes, num_aggs, num_partitions) > budget_bytes
    {
        return 0;
    }
    let min_per_entry = key_bytes
        .saturating_mul(3)
        .saturating_add(size_of::<u64>())
        .saturating_add(num_aggs.saturating_mul(size_of::<AccSlot>()))
        .saturating_add(5)
        .max(1);
    let mut hi = (budget_bytes / min_per_entry).max(1);
    while l2_table_peak_bytes(hi, key_bytes, num_aggs, num_partitions) <= budget_bytes {
        let Some(next) = hi.checked_mul(2) else {
            return hi;
        };
        hi = next;
    }
    let mut lo = 1usize;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if l2_table_peak_bytes(mid, key_bytes, num_aggs, num_partitions) <= budget_bytes {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

/// Mutable per-segment work buffers disjoint from `resolved_scatter`, allowing
/// callers to hold a borrowed [`ResolvedSegment`] while updating L2 slot
/// indices and partition indices.
#[derive(Default)]
pub(crate) struct SegmentWorkBufs {
    /// Auxiliary resolved `(GermanStr, hash)` buffer for aggregate columns.
    pub(crate) aux_str_buf: Vec<(GermanStr, u64)>,
    /// Reusable `i64` segment buffer.
    pub(crate) i64_buf: Vec<i64>,
    /// Reusable `u64` segment buffer.
    pub(crate) u64_buf: Vec<u64>,
    /// Reusable `f64` segment buffer.
    pub(crate) f64_buf: Vec<f64>,
    /// Reusable validity flag buffer (`0`/`1`).
    pub(crate) valid_buf: Vec<u8>,
    /// Reusable partition index buffer (`0..256`) for column scatter.
    pub(crate) part_indices: Vec<u8>,
    /// Reusable wide partition index buffer (`0..2,048`) when `num_partitions > 256`.
    pub(crate) part_indices_u16: Vec<u16>,
    /// Reusable per-partition row counts sized once to `num_partitions`.
    pub(crate) part_counts: Vec<usize>,
    /// Reusable per-bank row indices when scattering payload columns across `> 256` partitions.
    pub(crate) bank_rows: Vec<u32>,
    /// Reusable probed L2 group slot indices for agg-outer, row-inner L2 updates.
    pub(crate) l2_slot_indices: Vec<u32>,
    /// Both string lanes reuse the same key and routing buffers. Their credit
    /// follows the buffers even when a different lane grows them next.
    scratch_res: Option<MemoryReservation>,
}

impl SegmentWorkBufs {
    /// Estimates heap bytes currently retained by these work buffers.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        (self.aux_str_buf.capacity() * size_of::<(GermanStr, u64)>())
            .saturating_add(self.i64_buf.capacity() * size_of::<i64>())
            .saturating_add(self.u64_buf.capacity() * size_of::<u64>())
            .saturating_add(self.f64_buf.capacity() * size_of::<f64>())
            .saturating_add(self.valid_buf.capacity())
            .saturating_add(self.part_indices.capacity())
            .saturating_add(self.part_indices_u16.capacity() * size_of::<u16>())
            .saturating_add(self.part_counts.capacity() * size_of::<usize>())
            .saturating_add(self.bank_rows.capacity() * size_of::<u32>())
            .saturating_add(self.l2_slot_indices.capacity() * size_of::<u32>())
    }
}

/// Reusable per-worker segment scratch buffers hoisted across segments to avoid
/// per-segment `Vec` allocations.
#[derive(Default)]
pub(crate) struct SegmentScratchBufs {
    /// Packed `u128` fixed-width keys for the current segment.
    pub(crate) fixed_keys: Vec<u128>,
    /// Unpacked `u32` keys for `FixedU32` dense/hash ingestion.
    pub(crate) u32_keys: Vec<u32>,
    /// Unpacked `u64` keys for `FixedU64` direct ingestion.
    pub(crate) u64_keys: Vec<u64>,
    /// Resolved `(GermanStr, hash)` pairs for the current segment.
    pub(crate) str_keys: Vec<(GermanStr, u64)>,
    /// Reusable `(u64, hash)` key buffer for `FixedPlusStr` empty-string segments.
    pub(crate) u64_khs: Vec<(u64, u64)>,
    /// Reusable `(u128, hash)` key buffer for `FixedPlusStr` empty-string segments.
    pub(crate) u128_khs: Vec<(u128, u64)>,
    /// Reusable `(HashedGermanStr, hash)` key buffer for `GermanStr`/`RowBytes` segments.
    pub(crate) str_khs: Vec<(HashedGermanStr, u64)>,
    /// Reusable `(CompactFixed64StrKey, hash)` key buffer for narrow `FixedPlusStr` segments.
    pub(crate) fixed64_str_khs: Vec<(CompactFixed64StrKey, u64)>,
    /// Reusable `((u128, HashedGermanStr), hash)` key buffer for wide `FixedPlusStr` segments.
    pub(crate) fixed_str_khs: Vec<((u128, HashedGermanStr), u64)>,
    /// Reusable validity buffer for single-column `NULL` side-accumulator key packing.
    pub(crate) key_valid_buf: Vec<u8>,
    /// Reusable selected row indices buffer A (non-null keys or `FixedPlusStr` main rows).
    pub(crate) row_indices_a: Vec<u32>,
    /// Reusable selected row indices buffer B (`NULL` keys or `FixedPlusStr` empty-string rows).
    pub(crate) row_indices_b: Vec<u32>,
    /// Pre-resolved segment scatter columns (initialized once from `ScatterSpec`).
    pub(crate) resolved_scatter: Vec<ResolvedScatterCol>,
    /// Lazily initialized Arrow `RowConverter` for `RowBytes` key layouts.
    pub(crate) row_converter: Option<arrow::row::RowConverter>,
    /// Disjoint mutable work buffers used alongside borrowed [`ResolvedSegment`] views.
    pub(crate) work: SegmentWorkBufs,
    /// Local per-worker count of key hashes actually computed across ingested
    /// segments (accumulated per segment with zero per-row atomic traffic).
    pub(crate) hashes_computed: usize,
    /// Reusable composite string-handle scratch buffers hoisted across segments.
    pub(crate) composite_rows: composite::CompositeRows,
    /// Composite direct-ingest work counters (probes, hashes, arena records).
    pub(crate) composite_stats: composite::CompositeIngestStats,
    /// Reusable front-coded dictionary resolution scratch shared across segments.
    pub(crate) fp_scratch: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
}

impl SegmentScratchBufs {
    /// Excludes capacity already charged while growing key and routing buffers.
    pub(super) fn unreserved_bytes(&self) -> usize {
        self.allocated_bytes()
            - self
                .work
                .scratch_res
                .as_ref()
                .map_or(0, MemoryReservation::size)
    }

    /// Estimates heap bytes currently retained by all reusable scratch vectors.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let scatter_bytes: usize = self
            .resolved_scatter
            .iter()
            .map(ResolvedScatterCol::allocated_bytes)
            .sum();
        (self.fixed_keys.capacity() * size_of::<u128>())
            .saturating_add(self.u32_keys.capacity() * size_of::<u32>())
            .saturating_add(self.u64_keys.capacity() * size_of::<u64>())
            .saturating_add(self.str_keys.capacity() * size_of::<(GermanStr, u64)>())
            .saturating_add(self.u64_khs.capacity() * size_of::<(u64, u64)>())
            .saturating_add(self.u128_khs.capacity() * size_of::<(u128, u64)>())
            .saturating_add(self.str_khs.capacity() * size_of::<(HashedGermanStr, u64)>())
            .saturating_add(
                self.fixed64_str_khs.capacity() * size_of::<(CompactFixed64StrKey, u64)>(),
            )
            .saturating_add(
                self.fixed_str_khs.capacity() * size_of::<((u128, HashedGermanStr), u64)>(),
            )
            .saturating_add(self.key_valid_buf.capacity())
            .saturating_add(self.row_indices_a.capacity() * size_of::<u32>())
            .saturating_add(self.row_indices_b.capacity() * size_of::<u32>())
            .saturating_add(scatter_bytes)
            .saturating_add(self.work.allocated_bytes())
    }

    /// Resolves all scatter columns for `seg` in one segment-level pass and
    /// returns the borrowed [`ResolvedSegment`] view alongside disjoint mutable
    /// [`SegmentWorkBufs`].
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if scatter column
    /// resolution or dictionary decoding fails.
    fn resolve_scatter_view<'a, 'b>(
        &'b mut self,
        seg: &'a DecodedSegment,
        scatter_spec: &'a ScatterSpec,
        aggs: &[AggKind],
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<(ResolvedSegment<'b>, &'b mut SegmentWorkBufs)>
    where
        'a: 'b,
    {
        let l2_cols = scatter_spec.l2_scatter_cols();
        if l2_cols.is_empty() || aggs.is_empty() {
            return Ok((
                ResolvedSegment::empty(&scatter_spec.agg_to_col),
                &mut self.work,
            ));
        }
        if self.resolved_scatter.len() != l2_cols.len() {
            self.resolved_scatter = l2_cols
                .iter()
                .map(|&(_, kind)| ResolvedScatterCol::new(kind))
                .collect();
        }
        for (ci, &(proj_col, _)) in l2_cols.iter().enumerate() {
            self.resolved_scatter[ci].resolve_from_segment(seg, proj_col, scratch)?;
        }
        Ok((
            ResolvedSegment {
                cols: &self.resolved_scatter,
                agg_to_col: &scatter_spec.agg_to_col,
            },
            &mut self.work,
        ))
    }
}

/// Narrow 64-bit (32-byte carried-hash [`CompactFixed64StrKey`] + 8-byte `u64`)
/// or wide 128-bit (48-byte `(u128, HashedGermanStr)` + 16-byte `u128`) worker-local
/// `FixedPlusStr` state pairing `main` and lazy `empty_str` in one enum so
/// lane mismatches are unrepresentable.
pub(crate) enum FixedPlusStrLane {
    /// Compact 64-bit fixed-key lane (`total_bits <= 64`).
    U64 {
        /// Main 32-byte carried-hash [`CompactFixed64StrKey`] state for `NULL` and non-empty strings.
        main: WorkerKeyState<CompactFixed64StrKey>,
        /// Lazily allocated 8-byte `u64` state for non-null `""` strings.
        empty_str: Option<Box<WorkerKeyState<u64>>>,
    },
    /// Wide 128-bit fixed-key lane (`total_bits > 64`).
    U128 {
        /// Main 48-byte `(u128, HashedGermanStr)` state for `NULL` and non-empty strings.
        main: WorkerKeyState<(u128, HashedGermanStr)>,
        /// Lazily allocated 16-byte `u128` state for non-null `""` strings.
        empty_str: Option<Box<WorkerKeyState<u128>>>,
    },
}

impl FixedPlusStrLane {
    /// Creates a narrow `U64` or wide `U128` lane matching `schema` and `partition_plan`.
    ///
    /// # Errors
    /// Propagates refusal of the partition directory or locked aggregate buffers.
    fn new(
        schema: &FixedPlusStrSchema,
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        pool: Option<&Arc<dyn MemoryPool>>,
        depot: Option<Arc<crate::oracle::memory::RegionDepot>>,
        partition_plan: PartitionPlan,
    ) -> DataFusionResult<Self> {
        Ok(if schema.is_narrow_fixed() {
            Self::U64 {
                main: WorkerKeyState::new_with_plan_and_depot(
                    aggs,
                    scatter_spec,
                    pool,
                    depot,
                    partition_plan,
                )?,
                empty_str: None,
            }
        } else {
            Self::U128 {
                main: WorkerKeyState::new_with_plan_and_depot(
                    aggs,
                    scatter_spec,
                    pool,
                    depot,
                    partition_plan,
                )?,
                empty_str: None,
            }
        })
    }

    /// Flushes the L2 pre-aggregation tables for both `main` and `empty_str`.
    fn flush_l2_to_parts(&mut self, keep_l2_cap: bool) {
        match self {
            Self::U64 { main, empty_str } => {
                main.flush_l2_to_parts(keep_l2_cap);
                if let Some(s) = empty_str {
                    s.flush_l2_to_parts(keep_l2_cap);
                }
            }
            Self::U128 { main, empty_str } => {
                main.flush_l2_to_parts(keep_l2_cap);
                if let Some(s) = empty_str {
                    s.flush_l2_to_parts(keep_l2_cap);
                }
            }
        }
    }

    /// Re-decodes any compressed `OnPair` keys in `main` while accounting for
    /// `empty_str` bytes.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if decompression or
    /// memory reservation fails.
    fn redecode_compressed(
        &mut self,
        ctx: &mut RedecodeCtx<'_, '_>,
        tracked: &mut TrackedReservation,
    ) -> DataFusionResult<()> {
        match self {
            Self::U64 { main, empty_str } => {
                let empty_bytes = reconcile_empty_side_bytes(empty_str.as_deref_mut());
                main.redecode_compressed(ctx, tracked, empty_bytes)
            }
            Self::U128 { main, empty_str } => {
                let empty_bytes = reconcile_empty_side_bytes(empty_str.as_deref_mut());
                main.redecode_compressed(ctx, tracked, empty_bytes)
            }
        }
    }

    /// Estimates heap bytes retained by both `main` and `empty_str`.
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::U64 { main, empty_str } => main
                .allocated_bytes()
                .saturating_add(empty_str.as_ref().map_or(0, |s| s.allocated_bytes())),
            Self::U128 { main, empty_str } => main
                .allocated_bytes()
                .saturating_add(empty_str.as_ref().map_or(0, |s| s.allocated_bytes())),
        }
    }

    /// Returns total transient scatter pre-admission bytes held across both sides.
    fn scatter_preadmit_bytes(&self) -> usize {
        match self {
            Self::U64 { main, empty_str } => main
                .scatter_preadmit_bytes()
                .saturating_add(empty_str.as_ref().map_or(0, |s| s.scatter_preadmit_bytes())),
            Self::U128 { main, empty_str } => main
                .scatter_preadmit_bytes()
                .saturating_add(empty_str.as_ref().map_or(0, |s| s.scatter_preadmit_bytes())),
        }
    }

    /// Shrinks up to `bytes` from scatter pre-admission across `main` and `empty_str`.
    fn shrink_scatter_preadmit(&mut self, bytes: usize) -> usize {
        match self {
            Self::U64 { main, empty_str } => {
                let mut released = main.shrink_scatter_preadmit(bytes);
                if released < bytes
                    && let Some(s) = empty_str
                {
                    released = released.saturating_add(s.shrink_scatter_preadmit(bytes - released));
                }
                released
            }
            Self::U128 { main, empty_str } => {
                let mut released = main.shrink_scatter_preadmit(bytes);
                if released < bytes
                    && let Some(s) = empty_str
                {
                    released = released.saturating_add(s.shrink_scatter_preadmit(bytes - released));
                }
                released
            }
        }
    }

    /// Extracts all non-empty scatter pre-admission reservations into `out`.
    ///
    /// # Errors
    /// Returns a pool refusal if the directory cannot grow.
    fn take_scatter_reservations(&mut self, out: &IngestReservationPool) -> DataFusionResult<()> {
        match self {
            Self::U64 { main, empty_str } => {
                if let Some(r) = main.take_scatter_reservation() {
                    out.push_reservation(r)?;
                }
                if let Some(s) = empty_str
                    && let Some(r) = s.take_scatter_reservation()
                {
                    out.push_reservation(r)?;
                }
            }
            Self::U128 { main, empty_str } => {
                if let Some(r) = main.take_scatter_reservation() {
                    out.push_reservation(r)?;
                }
                if let Some(s) = empty_str
                    && let Some(r) = s.take_scatter_reservation()
                {
                    out.push_reservation(r)?;
                }
            }
        }
        Ok(())
    }

    /// Propagates any deferred scatter OOM error from either side.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// scatter block pre-admission failed.
    fn take_oom_err(&mut self) -> DataFusionResult<()> {
        match self {
            Self::U64 { main, empty_str } => {
                main.take_oom_err()?;
                if let Some(s) = empty_str {
                    s.take_oom_err()?;
                }
                Ok(())
            }
            Self::U128 { main, empty_str } => {
                main.take_oom_err()?;
                if let Some(s) = empty_str {
                    s.take_oom_err()?;
                }
                Ok(())
            }
        }
    }
}

/// Computes `empty_str` bytes not already covered by `empty_str`'s own scatter
/// pre-admission reservation, shrinking any over-reserved pre-admission first.
fn reconcile_empty_side_bytes<K: GroupKey>(empty_str: Option<&mut WorkerKeyState<K>>) -> usize {
    let Some(s) = empty_str else {
        return 0;
    };
    let empty_alloc = s.allocated_bytes();
    let empty_pre = s.scatter_preadmit_bytes();
    let remaining_pre = if empty_pre > empty_alloc {
        let shrunk = s.shrink_scatter_preadmit(empty_pre - empty_alloc);
        empty_pre.saturating_sub(shrunk)
    } else {
        empty_pre
    };
    empty_alloc.saturating_sub(remaining_pre)
}

/// Worker-local state for `FixedPlusStr`, pairing its schema with the narrow
/// 64-bit or wide 128-bit [`FixedPlusStrLane`].
pub(crate) struct FixedPlusStrWorkerState {
    /// Schema describing fixed columns, string column, and output order.
    schema: FixedPlusStrSchema,
    /// Narrow 64-bit (`CompactFixed64StrKey` + `u64`) or wide 128-bit
    /// (`(u128, HashedGermanStr)` + `u128`) worker state.
    pub(crate) lane: FixedPlusStrLane,
    /// Optional query memory pool passed to lazy `empty_str` constructors.
    pool: Option<Arc<dyn MemoryPool>>,
}

impl FixedPlusStrWorkerState {
    /// Batched `FixedPlusStr` ingestion splitting `""` rows vs non-empty/`NULL`
    /// rows into reusable scratch buffers and driving vectorized
    /// [`WorkerKeyState::ingest_segment_selection`].
    ///
    /// Pre-admits `main_khs` (`fixed64_str_khs` / `fixed_str_khs`) capacity
    /// growth (including reallocation overlap) against the live reservation
    /// before allocating or pushing.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if scratch reservation,
    /// scatter column resolution, or dictionary decoding fails.
    ///
    /// # Panics
    ///
    /// Panics if `seg.len > u32::MAX as usize`, if `bufs.str_keys.len() < seg.len`,
    /// or if the active fixed-key buffer (`bufs.u64_keys` for `U64` or
    /// `bufs.fixed_keys` for `U128`) is shorter than `seg.len`.
    fn ingest_batched(
        &mut self,
        seg: &DecodedSegment,
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        scratch: &mut WorkerScratch<'_>,
        bufs: &mut SegmentScratchBufs,
    ) -> DataFusionResult<()> {
        let mut main_rows = std::mem::take(&mut bufs.row_indices_a);
        let mut empty_rows = std::mem::take(&mut bufs.row_indices_b);
        main_rows.clear();
        empty_rows.clear();

        match &mut self.lane {
            FixedPlusStrLane::U64 { main, empty_str } => {
                let mut main_khs = std::mem::take(&mut bufs.fixed64_str_khs);
                let mut empty_khs = std::mem::take(&mut bufs.u64_khs);
                empty_khs.clear();
                let res = main
                    .try_reserve_scratch_vec(&mut bufs.work.scratch_res, &mut main_khs, seg.len)
                    .and_then(|()| {
                        for r in 0..seg.len {
                            let fixed = bufs.u64_keys[r];
                            let (gs, sh) = bufs.str_keys[r];
                            let r32 = u32::try_from(r).expect("segment row fits in u32");
                            if gs.is_empty_non_null() {
                                empty_khs.push((fixed, fixed.hash_fixed()));
                                empty_rows.push(r32);
                            } else {
                                main_khs.push(fixed.make_main_key_and_hash(gs, sh));
                                main_rows.push(r32);
                            }
                        }
                        ingest_fixed_plus_str_split(
                            main,
                            (empty_str, self.pool.as_ref()),
                            (&main_khs, &main_rows),
                            (&empty_khs, &empty_rows),
                            (seg, aggs, scatter_spec),
                            scratch,
                            bufs,
                        )
                    });
                bufs.u64_khs = empty_khs;
                bufs.fixed64_str_khs = main_khs;
                bufs.row_indices_a = main_rows;
                bufs.row_indices_b = empty_rows;
                res
            }
            FixedPlusStrLane::U128 { main, empty_str } => {
                let mut main_khs = std::mem::take(&mut bufs.fixed_str_khs);
                let mut empty_khs = std::mem::take(&mut bufs.u128_khs);
                empty_khs.clear();
                let res = main
                    .try_reserve_scratch_vec(&mut bufs.work.scratch_res, &mut main_khs, seg.len)
                    .and_then(|()| {
                        for r in 0..seg.len {
                            let fixed = bufs.fixed_keys[r];
                            let (gs, sh) = bufs.str_keys[r];
                            let r32 = u32::try_from(r).expect("segment row fits in u32");
                            if gs.is_empty_non_null() {
                                empty_khs.push((fixed, fixed.hash_fixed()));
                                empty_rows.push(r32);
                            } else {
                                main_khs.push(fixed.make_main_key_and_hash(gs, sh));
                                main_rows.push(r32);
                            }
                        }
                        ingest_fixed_plus_str_split(
                            main,
                            (empty_str, self.pool.as_ref()),
                            (&main_khs, &main_rows),
                            (&empty_khs, &empty_rows),
                            (seg, aggs, scatter_spec),
                            scratch,
                            bufs,
                        )
                    });
                bufs.u128_khs = empty_khs;
                bufs.fixed_str_khs = main_khs;
                bufs.row_indices_a = main_rows;
                bufs.row_indices_b = empty_rows;
                res
            }
        }
    }
}

/// Unified ingest worker state across all 7 orthogonal [`KeyLayout`]s and
/// optional [`LockedKeys`] semi-join mode.
///
/// Each variant owns its corresponding key schema (and string workers own
/// [`PendingDictPreAgg`]), making layout/state mismatches unrepresentable.
pub(crate) enum WorkerState {
    /// Global aggregation (0 GROUP BY keys).
    Empty {
        /// Single global accumulator row (`len == aggs.len()`).
        accs: Vec<AccSlot>,
    },
    /// `u32` fixed-width key state with optional direct-indexed dense L2 mode.
    FixedU32 {
        /// Fixed-width key schema.
        schema: FixedKeySchema,
        /// Worker key/accumulator state.
        state: WorkerKeyState<u32>,
        /// Direct-indexed dense array L2 mode for small-range `u32` keys.
        dense: DenseU32Mode,
    },
    /// `u64` fixed-width key state.
    FixedU64 {
        /// Fixed-width key schema.
        schema: FixedKeySchema,
        /// Worker key/accumulator state.
        state: WorkerKeyState<u64>,
    },
    /// `u128` fixed-width key state.
    FixedU128 {
        /// Fixed-width key schema.
        schema: FixedKeySchema,
        /// Worker key/accumulator state.
        state: WorkerKeyState<u128>,
    },
    /// Single [`HashedGermanStr`] key state with owned L1 dict pre-aggregation.
    GermanStr {
        /// String key schema.
        schema: StrKeySchema,
        /// Worker key/accumulator state.
        state: WorkerKeyState<HashedGermanStr>,
        /// Cross-segment L1 dictionary code pre-aggregation state.
        pending_dict: Box<PendingDictPreAgg>,
    },
    /// Arrow `RowConverter` fallback / native composite key state.
    RowBytes {
        /// Multi-column `RowBytes` schema.
        schema: RowBytesKeySchema,
        /// Typed composite key/state layout selected once per execution when
        /// `schema.composite` is active.
        composite_plan: Option<(composite::CompositeLayout, composite::FixedIngestPlan)>,
        /// Worker key/accumulator state.
        state: WorkerKeyState<HashedGermanStr>,
    },
    /// `FixedPlusStr` with lazy empty-varlen (`""`) split structurally distinct from `NULL`.
    FixedPlusStr(FixedPlusStrWorkerState),
    /// Semi-join locked-keys mode (`K` fixed slots indexed `0..K`).
    Locked(LockedAggState),
}

impl WorkerState {
    /// Flushes any pending cross-segment L1 dictionary pre-aggregation into
    /// `self` and retires its scratch buffers when this worker uses
    /// [`Self::GermanStr`].
    ///
    /// Must be called after the worker's final segment (before `dict_cache.clear()`,
    /// `flush_l2()`, and final reservation synchronization) so freed dictionary
    /// scratch is no longer charged against the memory pool during merge.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if dictionary decoding
    /// or reservation fails.
    pub(crate) fn flush_pending_dict_pre_agg(
        &mut self,
        aggs: &[AggKind],
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        if let Self::GermanStr {
            state,
            pending_dict,
            ..
        } = self
        {
            pending_dict.flush_into(state, aggs, scratch)?;
            **pending_dict = PendingDictPreAgg::default();
        }
        Ok(())
    }

    /// Flushes any remaining L2 pre-aggregation tables into partitioned `flushed_parts`
    /// and releases L2 heap buffers and worker-local distinct dedup caches so
    /// `allocated_bytes()` matches the handoff state.
    pub(crate) fn flush_l2(&mut self) {
        match self {
            Self::Empty { .. } | Self::Locked(_) => {}
            Self::FixedU32 { state, dense, .. } => {
                if let DenseU32Mode::Active(tbl) = dense {
                    tbl.flush_into_parts(state);
                    if state.has_oom_err() {
                        return;
                    }
                    *dense = DenseU32Mode::Hash;
                }
                state.flush_l2_to_parts(false);
            }
            Self::FixedU64 { state, .. } => state.flush_l2_to_parts(false),
            Self::FixedU128 { state, .. } => state.flush_l2_to_parts(false),
            Self::GermanStr { state, .. } | Self::RowBytes { state, .. } => {
                state.flush_l2_to_parts(false);
            }
            Self::FixedPlusStr(fps) => {
                fps.lane.flush_l2_to_parts(false);
            }
        }
    }

    /// Re-decodes any compressed `OnPair` [`GermanStr`] keys or distinct values in
    /// this worker's state into `arena` (tagged with `arena_id`) and updates `tracked`.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if `OnPair` decompression
    /// or memory reservation fails.
    pub(crate) fn redecode_compressed(
        &mut self,
        store: &StrStore<'_>,
        decoder: &mut StrOutputDecoder,
        arena: &mut StrArena,
        arena_id: u16,
        hasher: &LocalByteHasher,
        tracked: &mut TrackedReservation,
    ) -> DataFusionResult<()> {
        let mut ctx = RedecodeCtx {
            store,
            decoder,
            arena,
            arena_id,
            hasher,
        };
        match self {
            Self::Empty { .. } => tracked.sync_exact(
                self.allocated_bytes()
                    .saturating_add(ctx.arena.unreserved_bytes()),
            ),
            Self::FixedU32 { state, .. } => state.redecode_compressed(&mut ctx, tracked, 0),
            Self::FixedU64 { state, .. } => state.redecode_compressed(&mut ctx, tracked, 0),
            Self::FixedU128 { state, .. } => state.redecode_compressed(&mut ctx, tracked, 0),
            Self::GermanStr {
                state,
                pending_dict,
                ..
            } => {
                let extra = pending_dict.allocated_bytes();
                state.redecode_compressed(&mut ctx, tracked, extra)
            }
            Self::RowBytes { state, .. } => state.redecode_compressed(&mut ctx, tracked, 0),
            Self::FixedPlusStr(fps) => fps.lane.redecode_compressed(&mut ctx, tracked),
            Self::Locked(_) => Ok(()),
        }
    }

    /// Creates a new worker state matching `layout`, `aggs`, `scatter_spec`, and
    /// optional locked keys and their worker reservation.
    ///
    /// # Panics
    /// Panics if the fixture cannot admit the initial worker state.
    #[cfg(test)]
    pub(crate) fn new(
        layout: &KeyLayout,
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        locked_keys: Option<(Arc<LockedKeys>, &mut TrackedReservation)>,
    ) -> Self {
        Self::new_with_pool(layout, aggs, scatter_spec, locked_keys, None)
    }

    /// Creates a new worker state with an optional [`MemoryPool`] using
    /// [`PartitionPlan::default_plan`].
    ///
    /// # Panics
    /// Panics if the fixture cannot admit the initial worker state.
    #[cfg(test)]
    pub(crate) fn new_with_pool(
        layout: &KeyLayout,
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        locked_keys: Option<(Arc<LockedKeys>, &mut TrackedReservation)>,
        pool: Option<&Arc<dyn MemoryPool>>,
    ) -> Self {
        Self::new_with_plan(
            layout,
            aggs,
            scatter_spec,
            locked_keys,
            pool,
            PartitionPlan::default_plan(),
        )
        .expect("test worker directories fit")
    }

    /// Creates a new worker state with an optional [`MemoryPool`] and explicit
    /// runtime [`PartitionPlan`], automatically constructing a pool-backed
    /// [`crate::oracle::memory::RegionDepot`] when `pool` is `Some`.
    ///
    /// # Errors
    /// Propagates refusal of the partition directory or locked aggregate buffers.
    #[cfg(test)]
    pub(crate) fn new_with_plan(
        layout: &KeyLayout,
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        locked_keys: Option<(Arc<LockedKeys>, &mut TrackedReservation)>,
        pool: Option<&Arc<dyn MemoryPool>>,
        partition_plan: PartitionPlan,
    ) -> DataFusionResult<Self> {
        let (depot, reclaiming) = match pool {
            Some(p) => {
                let (d, r) = crate::oracle::memory::RegionDepot::for_pool(Arc::clone(p));
                (Some(d), Some(r))
            }
            None => (None, None),
        };
        Self::new_with_plan_and_depot(
            layout,
            aggs,
            scatter_spec,
            locked_keys,
            reclaiming.as_ref(),
            depot,
            partition_plan,
        )
    }

    /// Creates a new worker state wired to a query-scoped pool-backed
    /// [`crate::oracle::memory::RegionDepot`] and explicit runtime
    /// [`PartitionPlan`].
    ///
    /// # Errors
    /// Propagates refusal of the partition directory or locked aggregate buffers.
    pub(crate) fn new_with_plan_and_depot(
        layout: &KeyLayout,
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        locked_keys: Option<(Arc<LockedKeys>, &mut TrackedReservation)>,
        pool: Option<&Arc<dyn MemoryPool>>,
        depot: Option<Arc<crate::oracle::memory::RegionDepot>>,
        partition_plan: PartitionPlan,
    ) -> DataFusionResult<Self> {
        if let Some((locked, tracked)) = locked_keys {
            return Ok(Self::Locked(LockedAggState::new(
                locked, layout, aggs, tracked,
            )?));
        }
        Ok(match layout {
            KeyLayout::Empty => Self::Empty {
                accs: aggs.iter().map(AccSlot::init).collect(),
            },
            KeyLayout::FixedU32(schema) => Self::FixedU32 {
                schema: schema.clone(),
                state: WorkerKeyState::new_with_plan_and_depot(
                    aggs,
                    scatter_spec,
                    pool,
                    depot,
                    partition_plan,
                )?,
                dense: DenseU32Mode::Pending,
            },
            KeyLayout::FixedU64(schema) => Self::FixedU64 {
                schema: schema.clone(),
                state: WorkerKeyState::new_with_plan_and_depot(
                    aggs,
                    scatter_spec,
                    pool,
                    depot,
                    partition_plan,
                )?,
            },
            KeyLayout::FixedU128(schema) => Self::FixedU128 {
                schema: schema.clone(),
                state: WorkerKeyState::new_with_plan_and_depot(
                    aggs,
                    scatter_spec,
                    pool,
                    depot,
                    partition_plan,
                )?,
            },
            KeyLayout::GermanStr(schema) => Self::GermanStr {
                schema: schema.clone(),
                state: WorkerKeyState::new_with_plan_and_depot(
                    aggs,
                    scatter_spec,
                    pool,
                    depot,
                    partition_plan,
                )?,
                pending_dict: Box::new(PendingDictPreAgg::default()),
            },
            KeyLayout::RowBytes(schema) => Self::RowBytes {
                composite_plan: schema.composite.as_ref().map(|c| {
                    (
                        composite::CompositeLayout::select(c),
                        composite::FixedIngestPlan::select(aggs),
                    )
                }),
                schema: schema.clone(),
                state: WorkerKeyState::new_with_plan_and_depot(
                    aggs,
                    scatter_spec,
                    pool,
                    depot,
                    partition_plan,
                )?,
            },
            KeyLayout::FixedPlusStr(schema) => Self::FixedPlusStr(FixedPlusStrWorkerState {
                lane: FixedPlusStrLane::new(
                    schema,
                    aggs,
                    scatter_spec,
                    pool,
                    depot,
                    partition_plan,
                )?,
                schema: schema.clone(),
                pool: pool.cloned(),
            }),
        })
    }

    /// Attaches the query [`DiskManager`], cooperative [`CancellationToken`],
    /// and estimated group count to this worker's underlying [`WorkerKeyState`].
    #[must_use]
    pub(crate) fn with_spill_context(
        self,
        disk_manager: Arc<DiskManager>,
        cancel: Option<CancellationToken>,
        estimated_groups: u64,
    ) -> Self {
        fn configure<K: GroupKey>(
            mut st: WorkerKeyState<K>,
            disk_manager: Arc<DiskManager>,
            cancel: Option<CancellationToken>,
            estimated_groups: u64,
        ) -> WorkerKeyState<K> {
            st = st.with_disk_manager(disk_manager);
            if let Some(c) = cancel {
                st = st.with_cancel(c);
            }
            st = st.with_estimated_groups(estimated_groups);
            st
        }
        match self {
            Self::Empty { accs } => Self::Empty { accs },
            Self::Locked(locked) => Self::Locked(locked),
            Self::FixedU32 {
                schema,
                state,
                dense,
            } => Self::FixedU32 {
                schema,
                state: configure(state, disk_manager, cancel, estimated_groups),
                dense,
            },
            Self::FixedU64 { schema, state } => Self::FixedU64 {
                schema,
                state: configure(state, disk_manager, cancel, estimated_groups),
            },
            Self::FixedU128 { schema, state } => Self::FixedU128 {
                schema,
                state: configure(state, disk_manager, cancel, estimated_groups),
            },
            Self::GermanStr {
                schema,
                state,
                pending_dict,
            } => Self::GermanStr {
                schema,
                state: configure(state, disk_manager, cancel, estimated_groups),
                pending_dict,
            },
            Self::RowBytes {
                schema,
                composite_plan,
                state,
            } => Self::RowBytes {
                schema,
                composite_plan,
                state: configure(state, disk_manager, cancel, estimated_groups),
            },
            Self::FixedPlusStr(mut fps) => {
                fps.lane = match fps.lane {
                    FixedPlusStrLane::U64 { main, empty_str } => FixedPlusStrLane::U64 {
                        main: configure(
                            main,
                            Arc::clone(&disk_manager),
                            cancel.clone(),
                            estimated_groups,
                        ),
                        empty_str: empty_str.map(|b| {
                            Box::new(configure(*b, disk_manager, cancel, estimated_groups))
                        }),
                    },
                    FixedPlusStrLane::U128 { main, empty_str } => FixedPlusStrLane::U128 {
                        main: configure(
                            main,
                            Arc::clone(&disk_manager),
                            cancel.clone(),
                            estimated_groups,
                        ),
                        empty_str: empty_str.map(|b| {
                            Box::new(configure(*b, disk_manager, cancel, estimated_groups))
                        }),
                    },
                };
                Self::FixedPlusStr(fps)
            }
        }
    }

    /// Returns total transient scatter pre-admission bytes held across worker states.
    fn scatter_preadmit_bytes(&self) -> usize {
        match self {
            Self::Empty { .. } | Self::Locked(_) => 0,
            Self::FixedU32 { state, dense, .. } => {
                let dense_res = match dense {
                    DenseU32Mode::Active(tbl) => tbl.reserved_bytes(),
                    DenseU32Mode::Pending | DenseU32Mode::Hash => 0,
                };
                state.scatter_preadmit_bytes().saturating_add(dense_res)
            }
            Self::FixedU64 { state, .. } => state.scatter_preadmit_bytes(),
            Self::FixedU128 { state, .. } => state.scatter_preadmit_bytes(),
            Self::GermanStr { state, .. } | Self::RowBytes { state, .. } => {
                state.scatter_preadmit_bytes()
            }
            Self::FixedPlusStr(fps) => fps.lane.scatter_preadmit_bytes(),
        }
    }

    /// Reconciles `tracked` alongside this worker's pre-admitted scatter
    /// reservations so `tracked.reserved() + scatter_preadmit_bytes() == target_bytes`
    /// with zero 2x peak and zero uncharged gap.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// syncing any remaining non-scatter growth exceeds the query memory pool.
    pub(crate) fn reconcile_scatter_preadmit(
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

    /// Shrinks up to `bytes` across this worker's scatter pre-admission
    /// reservations, returning total bytes released.
    fn shrink_scatter_preadmit(&mut self, bytes: usize) -> usize {
        match self {
            Self::Empty { .. } | Self::Locked(_) => 0,
            Self::FixedU32 { state, .. } => state.shrink_scatter_preadmit(bytes),
            Self::FixedU64 { state, .. } => state.shrink_scatter_preadmit(bytes),
            Self::FixedU128 { state, .. } => state.shrink_scatter_preadmit(bytes),
            Self::GermanStr { state, .. } | Self::RowBytes { state, .. } => {
                state.shrink_scatter_preadmit(bytes)
            }
            Self::FixedPlusStr(fps) => fps.lane.shrink_scatter_preadmit(bytes),
        }
    }

    /// Extracts all non-empty scatter pre-admission reservations from this
    /// worker into `out` before [`Self`] is consumed into Phase 2 partitions.
    ///
    /// # Errors
    /// Returns a pool refusal if the directory cannot grow.
    pub(crate) fn take_scatter_reservations(
        &mut self,
        out: &IngestReservationPool,
    ) -> DataFusionResult<()> {
        match self {
            Self::Empty { .. } | Self::Locked(_) => {}
            Self::FixedU32 { state, .. } => {
                if let Some(r) = state.take_scatter_reservation() {
                    out.push_reservation(r)?;
                }
            }
            Self::FixedU64 { state, .. } => {
                if let Some(r) = state.take_scatter_reservation() {
                    out.push_reservation(r)?;
                }
            }
            Self::FixedU128 { state, .. } => {
                if let Some(r) = state.take_scatter_reservation() {
                    out.push_reservation(r)?;
                }
            }
            Self::GermanStr { state, .. } | Self::RowBytes { state, .. } => {
                if let Some(r) = state.take_scatter_reservation() {
                    out.push_reservation(r)?;
                }
            }
            Self::FixedPlusStr(fps) => {
                fps.lane.take_scatter_reservations(out)?;
            }
        }
        Ok(())
    }

    /// Propagates any deferred `ResourcesExhausted` error recorded during
    /// scatter block pre-admission.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// scatter block pre-admission failed.
    pub(super) fn take_oom_err(&mut self) -> DataFusionResult<()> {
        match self {
            Self::Empty { .. } | Self::Locked(_) => Ok(()),
            Self::FixedU32 { state, .. } => state.take_oom_err(),
            Self::FixedU64 { state, .. } => state.take_oom_err(),
            Self::FixedU128 { state, .. } => state.take_oom_err(),
            Self::GermanStr { state, .. } | Self::RowBytes { state, .. } => state.take_oom_err(),
            Self::FixedPlusStr(fps) => fps.lane.take_oom_err(),
        }
    }

    /// Estimates heap bytes retained by this worker state.
    pub(crate) fn allocated_bytes(&self) -> usize {
        match self {
            Self::Empty { accs } => accs.capacity() * size_of::<AccSlot>(),
            Self::FixedU32 { state, dense, .. } => state
                .allocated_bytes()
                .saturating_add(dense.allocated_bytes()),
            Self::FixedU64 { state, .. } => state.allocated_bytes(),
            Self::FixedU128 { state, .. } => state.allocated_bytes(),
            Self::GermanStr {
                state,
                pending_dict,
                ..
            } => state
                .allocated_bytes()
                .saturating_add(pending_dict.allocated_bytes()),
            Self::RowBytes { state, .. } => state.allocated_bytes(),
            Self::FixedPlusStr(fps) => fps.lane.allocated_bytes(),
            Self::Locked(locked) => locked.allocated_bytes(),
        }
    }

    /// Ingests an entire [`DecodedSegment`] into this worker state, resolving
    /// segment-level key views once outside the row loop and propagating any
    /// deferred scatter pre-admission OOM on every exit path.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if decoding, row
    /// conversion, or reservation fails.
    pub(crate) fn ingest_segment(
        &mut self,
        seg: &DecodedSegment,
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        scratch: &mut WorkerScratch<'_>,
        bufs: &mut SegmentScratchBufs,
    ) -> DataFusionResult<()> {
        let res = self.ingest_segment_inner(seg, aggs, scatter_spec, scratch, bufs);
        let oom = self.take_oom_err();
        res?;
        oom
    }

    /// Inner layout-dispatched segment ingestion helper; callers must check
    /// [`Self::take_oom_err`] on return.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if key packing, scatter
    /// column resolution, dictionary decoding, or memory reservation fails.
    fn ingest_segment_inner(
        &mut self,
        seg: &DecodedSegment,
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        scratch: &mut WorkerScratch<'_>,
        bufs: &mut SegmentScratchBufs,
    ) -> DataFusionResult<()> {
        if seg.len == 0 {
            return Ok(());
        }
        match self {
            Self::Empty { accs } => {
                for (ai, kind) in aggs.iter().enumerate() {
                    accs[ai].update_from_segment_batch(kind, seg, scratch, bufs)?;
                }
            }
            Self::FixedU32 {
                schema,
                state,
                dense,
            } => {
                ingest_fixed_u32_segment(
                    state,
                    dense,
                    schema,
                    (seg, aggs, scatter_spec),
                    scratch,
                    bufs,
                )?;
            }
            Self::FixedU64 { schema, state } => {
                ingest_fixed_u64_segment(state, schema, (seg, aggs, scatter_spec), scratch, bufs)?;
            }
            Self::FixedU128 { schema, state } => {
                schema.pack_segment_u128(
                    seg,
                    scratch.dict_cache,
                    scratch.ctx,
                    &mut bufs.fixed_keys,
                )?;
                if let Some(inline) = &scatter_spec.inline_payload {
                    if state.is_scattered() {
                        inline.pack_segment_into_u128(
                            seg,
                            scratch.dict_cache,
                            scratch.ctx,
                            &mut bufs.fixed_keys,
                        )?;
                        let hashes =
                            state.scatter_inline_u128_segment(&bufs.fixed_keys, inline.key_mask);
                        bufs.hashes_computed = bufs.hashes_computed.saturating_add(hashes);
                    } else {
                        let mut fixed_keys = std::mem::take(&mut bufs.fixed_keys);
                        let res = ingest_fixed_l2_only(
                            state,
                            &fixed_keys,
                            RowSelection::Dense,
                            (seg, aggs, scatter_spec),
                            scratch,
                            bufs,
                        )
                        .and_then(|start_pos| {
                            if !state.has_oom_err() && start_pos < fixed_keys.len() {
                                inline.pack_segment_into_u128(
                                    seg,
                                    scratch.dict_cache,
                                    scratch.ctx,
                                    &mut fixed_keys,
                                )?;
                                let hashes = state.scatter_inline_u128_segment(
                                    &fixed_keys[start_pos..],
                                    inline.key_mask,
                                );
                                bufs.hashes_computed = bufs.hashes_computed.saturating_add(hashes);
                            }
                            Ok(())
                        });
                        bufs.fixed_keys = fixed_keys;
                        res?;
                    }
                } else {
                    let fixed_keys = std::mem::take(&mut bufs.fixed_keys);
                    let res = ingest_fixed_slice_into_worker(
                        state,
                        &fixed_keys,
                        RowSelection::Dense,
                        (seg, aggs, scatter_spec),
                        scratch,
                        bufs,
                    );
                    bufs.fixed_keys = fixed_keys;
                    res?;
                }
            }
            Self::GermanStr {
                schema,
                state,
                pending_dict,
            } => {
                if pending_dict.try_ingest_segment(state, schema.proj_col, seg, aggs, scratch)? {
                    return Ok(());
                }
                pending_dict.flush_into(state, aggs, scratch)?;
                resolve_str_segment(
                    &seg.columns[schema.proj_col],
                    seg.len,
                    scratch,
                    &mut bufs.str_keys,
                )?;
                let mut khs = std::mem::take(&mut bufs.str_khs);
                khs.clear();
                khs.reserve(bufs.str_keys.len());
                for &(gs, h) in &bufs.str_keys {
                    khs.push((HashedGermanStr::new(gs, h), h));
                }
                bufs.hashes_computed = bufs.hashes_computed.saturating_add(khs.len());
                let res: DataFusionResult<()> = (|| {
                    let (resolved, work) =
                        bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
                    state.ingest_segment_selection(
                        &khs,
                        RowSelection::Dense,
                        resolved,
                        aggs,
                        scratch,
                        work,
                    );
                    Ok(())
                })();
                bufs.str_khs = khs;
                res?;
            }
            Self::RowBytes {
                schema,
                composite_plan,
                state,
            } => {
                if let (Some(composite), Some((layout, plan))) =
                    (&schema.composite, composite_plan.as_ref())
                {
                    let mut fixed_keys = std::mem::take(&mut bufs.fixed_keys);
                    let mut composite_rows = std::mem::take(&mut bufs.composite_rows);
                    let mut tail_khs = std::mem::take(&mut bufs.str_khs);
                    let res: DataFusionResult<()> = (|| {
                        composite::resolve_composite_rows(
                            composite,
                            seg,
                            scratch,
                            &mut fixed_keys,
                            &mut composite_rows,
                        )?;
                        let mut stats = bufs.composite_stats;
                        let (resolved, work) =
                            bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
                        let before = stats.hashes;
                        state.ingest_composite_segment(
                            &composite_rows,
                            *layout,
                            plan,
                            &fixed_keys,
                            resolved,
                            aggs,
                            scratch.local_dicts.as_slice(),
                            scratch.arena,
                            work,
                            &mut tail_khs,
                            &mut stats,
                        );
                        bufs.composite_stats = stats;
                        bufs.hashes_computed =
                            bufs.hashes_computed.saturating_add(stats.hashes - before);
                        Ok(())
                    })();
                    bufs.fixed_keys = fixed_keys;
                    bufs.composite_rows = composite_rows;
                    bufs.str_khs = tail_khs;
                    res?;
                } else {
                    let mut khs = std::mem::take(&mut bufs.str_khs);
                    let res: DataFusionResult<()> = (|| {
                        let converter = if let Some(c) = bufs.row_converter.as_ref() {
                            c
                        } else {
                            bufs.row_converter = Some(schema.converter()?);
                            bufs.row_converter.as_ref().expect("just initialized")
                        };
                        let keys =
                            schema.encode_segment(seg, converter, scratch.arena, scratch.ctx)?;
                        khs.clear();
                        khs.reserve(keys.len());
                        let empty_store = StrStore::single(&[], scratch.arena.as_slice());
                        for gs in keys {
                            let h = empty_store.hash_resident_with(gs, scratch.hasher);
                            khs.push((HashedGermanStr::new(gs, h), h));
                        }
                        bufs.hashes_computed = bufs.hashes_computed.saturating_add(khs.len());
                        let (resolved, work) =
                            bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
                        state.ingest_segment_selection(
                            &khs,
                            RowSelection::Dense,
                            resolved,
                            aggs,
                            scratch,
                            work,
                        );
                        Ok(())
                    })();
                    bufs.str_khs = khs;
                    res?;
                }
            }
            Self::FixedPlusStr(fps) => {
                match &fps.lane {
                    FixedPlusStrLane::U64 { .. } => {
                        if !try_pack_u64_keys_direct(
                            &fps.schema.fixed_schema,
                            seg,
                            scratch.ctx,
                            &mut bufs.u64_keys,
                        )? {
                            fps.schema.fixed_schema.pack_segment_u128(
                                seg,
                                scratch.dict_cache,
                                scratch.ctx,
                                &mut bufs.fixed_keys,
                            )?;
                            bufs.u64_keys.clear();
                            bufs.u64_keys.reserve(bufs.fixed_keys.len());
                            for &w in &bufs.fixed_keys {
                                bufs.u64_keys.push(u64::from_u128_word(w));
                            }
                        }
                    }
                    FixedPlusStrLane::U128 { .. } => {
                        fps.schema.fixed_schema.pack_segment_u128(
                            seg,
                            scratch.dict_cache,
                            scratch.ctx,
                            &mut bufs.fixed_keys,
                        )?;
                    }
                }
                let count_only = scatter_spec.cols.is_empty();
                // Fast path when string column is a Dict: skip resolving/hashing `""` codes.
                if let VortexColumn::Dict {
                    codes,
                    codes_validity,
                    values,
                    compacted: None,
                    offset,
                    ..
                } = &seg.columns[fps.schema.str_col.proj_col]
                {
                    let off = *offset;
                    if count_only {
                        bufs.hashes_computed = bufs.hashes_computed.saturating_add(seg.len);
                        let dict_slice = DictSlice {
                            codes,
                            codes_validity,
                            values,
                            offset: off,
                            len: seg.len,
                        };
                        match &mut fps.lane {
                            FixedPlusStrLane::U64 { main, empty_str } => {
                                let part_plan = main.partition_plan();
                                let es = WorkerKeyState::empty_lane(
                                    empty_str,
                                    aggs,
                                    scatter_spec,
                                    fps.pool.as_ref(),
                                    part_plan,
                                )?;
                                ingest_fixed_plus_str_dict_count_only(
                                    main,
                                    es,
                                    dict_slice,
                                    aggs,
                                    scratch,
                                    &bufs.u64_keys,
                                )?;
                            }
                            FixedPlusStrLane::U128 { main, empty_str } => {
                                let part_plan = main.partition_plan();
                                let es = WorkerKeyState::empty_lane(
                                    empty_str,
                                    aggs,
                                    scatter_spec,
                                    fps.pool.as_ref(),
                                    part_plan,
                                )?;
                                ingest_fixed_plus_str_dict_count_only(
                                    main,
                                    es,
                                    dict_slice,
                                    aggs,
                                    scratch,
                                    &bufs.fixed_keys,
                                )?;
                            }
                        }
                        return Ok(());
                    }
                    bufs.str_keys.clear();
                    bufs.str_keys.reserve(seg.len);
                    if let Some(fp_entry) =
                        crate::oracle::vortex_scan::try_resolve_front_coded_fingerprints(
                            values,
                            scratch.ctx,
                        )?
                    {
                        let dict_slot = scratch.shared_dicts.register_front_coded_fingerprints(
                            values,
                            Arc::clone(&fp_entry),
                            scratch.ctx.session(),
                        )?;
                        if (dict_slot as usize) >= scratch.local_dicts.len() {
                            *scratch.local_dicts = scratch.shared_dicts.snapshot();
                        }
                        let fps = &fp_entry.table.fingerprints;
                        let dict_all_valid = fp_entry.table.validity.is_none();
                        if codes_validity.all_true() {
                            visit_dict_codes(codes, off, seg.len, scratch.ctx, |_, code| {
                                let c32 = u32::try_from(code).expect("dict code fits in u32");
                                if !dict_all_valid && !fp_entry.table.is_valid(c32) {
                                    bufs.str_keys.push((GermanStr::FP128_NULL, STR_NULL_HASH));
                                } else if fp_entry.is_empty_code(c32) {
                                    bufs.str_keys.push((GermanStr::EMPTY, 0));
                                } else {
                                    let [fp_lo, fp_hi] = fps[code];
                                    bufs.str_keys.push((
                                        GermanStr::from_fp128_dict_entry(dict_slot, c32, fp_hi),
                                        fp_lo,
                                    ));
                                }
                            })?;
                        } else {
                            visit_dict_codes(codes, off, seg.len, scratch.ctx, |r, code| {
                                if codes_validity.value(off + r) {
                                    let c32 = u32::try_from(code).expect("dict code fits in u32");
                                    if !dict_all_valid && !fp_entry.table.is_valid(c32) {
                                        bufs.str_keys.push((GermanStr::FP128_NULL, STR_NULL_HASH));
                                    } else if fp_entry.is_empty_code(c32) {
                                        bufs.str_keys.push((GermanStr::EMPTY, 0));
                                    } else {
                                        let [fp_lo, fp_hi] = fps[code];
                                        bufs.str_keys.push((
                                            GermanStr::from_fp128_dict_entry(dict_slot, c32, fp_hi),
                                            fp_lo,
                                        ));
                                    }
                                } else {
                                    bufs.str_keys.push((GermanStr::FP128_NULL, STR_NULL_HASH));
                                }
                            })?;
                        }
                    } else if let Some(retained) = extract_retained_flat_dict_any(values) {
                        let (dict_slot, decoded) = scratch
                            .shared_dicts
                            .get_or_decode_varbinview(values, scratch.ctx)?;
                        let entry_fps = scratch
                            .shared_dicts
                            .entry_fp128_for_decoded(dict_slot, &decoded)?;
                        if (dict_slot as usize) >= scratch.local_dicts.len() {
                            *scratch.local_dicts = scratch.shared_dicts.snapshot();
                        }
                        if codes_validity.all_true() {
                            visit_dict_codes(codes, off, seg.len, scratch.ctx, |_, code| {
                                let c32 = u32::try_from(code).expect("dict code fits in u32");
                                match retained.get_bytes(c32) {
                                    Some(b"") => bufs.str_keys.push((GermanStr::EMPTY, 0)),
                                    Some(_) => {
                                        let [fp_lo, fp_hi] = entry_fps[code];
                                        bufs.str_keys.push((
                                            GermanStr::from_fp128_dict_entry(dict_slot, c32, fp_hi),
                                            fp_lo,
                                        ));
                                    }
                                    None => {
                                        bufs.str_keys.push((GermanStr::FP128_NULL, STR_NULL_HASH));
                                    }
                                }
                            })?;
                        } else {
                            visit_dict_codes(codes, off, seg.len, scratch.ctx, |r, code| {
                                if codes_validity.value(off + r) {
                                    let c32 = u32::try_from(code).expect("dict code fits in u32");
                                    match retained.get_bytes(c32) {
                                        Some(b"") => bufs.str_keys.push((GermanStr::EMPTY, 0)),
                                        Some(_) => {
                                            let [fp_lo, fp_hi] = entry_fps[code];
                                            bufs.str_keys.push((
                                                GermanStr::from_fp128_dict_entry(
                                                    dict_slot, c32, fp_hi,
                                                ),
                                                fp_lo,
                                            ));
                                        }
                                        None => {
                                            bufs.str_keys
                                                .push((GermanStr::FP128_NULL, STR_NULL_HASH));
                                        }
                                    }
                                } else {
                                    bufs.str_keys.push((GermanStr::FP128_NULL, STR_NULL_HASH));
                                }
                            })?;
                        }
                    } else {
                        let (cached, was_hit) = scratch.dict_cache.get_or_decode_str(
                            values,
                            scratch.shared_dicts,
                            scratch.ctx,
                        )?;
                        if !was_hit || (cached.dict_slot as usize) >= scratch.local_dicts.len() {
                            *scratch.local_dicts = scratch.shared_dicts.snapshot();
                        }
                        if let BorrowedDict::Decoded(ref decoded) = cached.dict {
                            let dict_slot = cached.dict_slot;
                            let entry_fps = scratch
                                .shared_dicts
                                .entry_fp128_for_decoded(dict_slot, decoded)?;
                            let fast_empty = cached.fast_empty_str_code();
                            let dict_validity = &cached.validity;
                            let dict_all_valid = dict_validity.all_true();
                            if codes_validity.all_true() {
                                if let Some(empty_code) = fast_empty {
                                    visit_dict_codes(
                                        codes,
                                        off,
                                        seg.len,
                                        scratch.ctx,
                                        |_, code| {
                                            if code == empty_code {
                                                bufs.str_keys.push((GermanStr::EMPTY, 0));
                                            } else if dict_all_valid || dict_validity.value(code) {
                                                let c32 = u32::try_from(code)
                                                    .expect("dict code fits in u32");
                                                let [fp_lo, fp_hi] = entry_fps[code];
                                                bufs.str_keys.push((
                                                    GermanStr::from_fp128_dict_entry(
                                                        dict_slot, c32, fp_hi,
                                                    ),
                                                    fp_lo,
                                                ));
                                            } else {
                                                bufs.str_keys
                                                    .push((GermanStr::FP128_NULL, STR_NULL_HASH));
                                            }
                                        },
                                    )?;
                                } else {
                                    visit_dict_codes(
                                        codes,
                                        off,
                                        seg.len,
                                        scratch.ctx,
                                        |_, code| {
                                            if cached.is_empty_str_code(code) {
                                                bufs.str_keys.push((GermanStr::EMPTY, 0));
                                            } else if dict_all_valid || dict_validity.value(code) {
                                                let c32 = u32::try_from(code)
                                                    .expect("dict code fits in u32");
                                                let [fp_lo, fp_hi] = entry_fps[code];
                                                bufs.str_keys.push((
                                                    GermanStr::from_fp128_dict_entry(
                                                        dict_slot, c32, fp_hi,
                                                    ),
                                                    fp_lo,
                                                ));
                                            } else {
                                                bufs.str_keys
                                                    .push((GermanStr::FP128_NULL, STR_NULL_HASH));
                                            }
                                        },
                                    )?;
                                }
                            } else {
                                visit_dict_codes(codes, off, seg.len, scratch.ctx, |r, code| {
                                    if codes_validity.value(off + r) {
                                        if cached.is_empty_str_code(code) {
                                            bufs.str_keys.push((GermanStr::EMPTY, 0));
                                        } else if dict_all_valid || dict_validity.value(code) {
                                            let c32 =
                                                u32::try_from(code).expect("dict code fits in u32");
                                            let [fp_lo, fp_hi] = entry_fps[code];
                                            bufs.str_keys.push((
                                                GermanStr::from_fp128_dict_entry(
                                                    dict_slot, c32, fp_hi,
                                                ),
                                                fp_lo,
                                            ));
                                        } else {
                                            bufs.str_keys
                                                .push((GermanStr::FP128_NULL, STR_NULL_HASH));
                                        }
                                    } else {
                                        bufs.str_keys.push((GermanStr::FP128_NULL, STR_NULL_HASH));
                                    }
                                })?;
                            }
                        } else {
                            let hasher = scratch.hasher;
                            let null_hash = hash_opt_bytes(hasher, None);
                            let fast_empty = cached.fast_empty_str_code();
                            if codes_validity.all_true() {
                                if let Some(empty_code) = fast_empty {
                                    visit_dict_codes(
                                        codes,
                                        off,
                                        seg.len,
                                        scratch.ctx,
                                        |_, code| {
                                            if code == empty_code {
                                                bufs.str_keys.push((GermanStr::EMPTY, 0));
                                            } else {
                                                bufs.str_keys.push(cached.resolve(code, hasher));
                                            }
                                        },
                                    )?;
                                } else {
                                    visit_dict_codes(
                                        codes,
                                        off,
                                        seg.len,
                                        scratch.ctx,
                                        |_, code| {
                                            if cached.is_empty_str_code(code) {
                                                bufs.str_keys.push((GermanStr::EMPTY, 0));
                                            } else {
                                                bufs.str_keys.push(cached.resolve(code, hasher));
                                            }
                                        },
                                    )?;
                                }
                            } else {
                                visit_dict_codes(codes, off, seg.len, scratch.ctx, |r, code| {
                                    if codes_validity.value(off + r) {
                                        if cached.is_empty_str_code(code) {
                                            bufs.str_keys.push((GermanStr::EMPTY, 0));
                                        } else {
                                            bufs.str_keys.push(cached.resolve(code, hasher));
                                        }
                                    } else {
                                        bufs.str_keys.push((GermanStr::NULL, null_hash));
                                    }
                                })?;
                            }
                        }
                    }
                    bufs.hashes_computed = bufs.hashes_computed.saturating_add(seg.len);
                    return fps.ingest_batched(seg, aggs, scatter_spec, scratch, bufs);
                }
                resolve_str_segment(
                    &seg.columns[fps.schema.str_col.proj_col],
                    seg.len,
                    scratch,
                    &mut bufs.str_keys,
                )?;
                // Align non-dictionary `FixedPlusStr` hashes with `Fp128`'s `fp_lo`
                // so mixed Dict + non-Dict stripes route identical strings to the
                // exact same partition and merge bucket.
                {
                    let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                    for (gs, sh) in &mut bufs.str_keys {
                        if !gs.is_empty_non_null() {
                            *sh = store.try_with_opt_bytes(
                                *gs,
                                &mut bufs.fp_scratch,
                                fp128_opt_lo,
                            )?;
                        }
                    }
                }
                bufs.hashes_computed = bufs.hashes_computed.saturating_add(seg.len);
                if count_only {
                    match &mut fps.lane {
                        FixedPlusStrLane::U64 { main, empty_str } => {
                            let part_plan = main.partition_plan();
                            let es = WorkerKeyState::empty_lane(
                                empty_str,
                                aggs,
                                scatter_spec,
                                fps.pool.as_ref(),
                                part_plan,
                            )?;
                            ingest_fixed_plus_str_resolved_count_only(
                                main,
                                es,
                                aggs,
                                scratch,
                                &bufs.u64_keys,
                                &bufs.str_keys,
                            );
                        }
                        FixedPlusStrLane::U128 { main, empty_str } => {
                            let part_plan = main.partition_plan();
                            let es = WorkerKeyState::empty_lane(
                                empty_str,
                                aggs,
                                scatter_spec,
                                fps.pool.as_ref(),
                                part_plan,
                            )?;
                            ingest_fixed_plus_str_resolved_count_only(
                                main,
                                es,
                                aggs,
                                scratch,
                                &bufs.fixed_keys,
                                &bufs.str_keys,
                            );
                        }
                    }
                } else {
                    fps.ingest_batched(seg, aggs, scatter_spec, scratch, bufs)?;
                }
            }
            Self::Locked(locked) => {
                bufs.hashes_computed = bufs.hashes_computed.saturating_add(seg.len);
                locked.ingest_segment(seg, aggs, scratch, bufs)?;
            }
        }
        Ok(())
    }
}

/// Returns `(pure_hash_only_col_ids, emptiness_hash_only_col_ids)` for
/// [`super::VortexAggregateExec`] when its string grouping column is proven
/// eligible for `16 B/code` front-coded fingerprint consumption without
/// expanding full `FlatDict` payloads.
///
/// A `FixedPlusStr` string key column qualifies as `pure_hash_only` when no
/// pushed/residual predicate, other projection, computed column, or aggregate
/// reads its string bytes, and as `emptiness_hash_only` when pushed predicates
/// reference it strictly for emptiness or nullability (`= ''`, `<> ''`,
/// `IS [NOT] NULL`).
#[must_use]
pub(crate) fn hash_only_col_ids_for_vortex_agg(
    agg: &super::VortexAggregateExec,
) -> (Vec<u32>, Vec<u32>) {
    use std::any::Any;

    use arrow::datatypes::DataType;
    use datafusion::common::ScalarValue;
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{
        BinaryExpr, Column, IsNotNullExpr, IsNullExpr, Literal, NotExpr,
    };

    /// Returns `true` when `expr` is a non-null empty string or binary literal.
    fn is_empty_str_lit(expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>) -> bool {
        let Some(lit) = (expr.as_ref() as &dyn Any).downcast_ref::<Literal>() else {
            return false;
        };
        matches!(
            lit.value(),
            ScalarValue::Utf8(Some(s))
                | ScalarValue::LargeUtf8(Some(s))
                | ScalarValue::Utf8View(Some(s))
                if s.is_empty()
        ) || matches!(
            lit.value(),
            ScalarValue::Binary(Some(b))
                | ScalarValue::LargeBinary(Some(b))
                | ScalarValue::BinaryView(Some(b))
                if b.is_empty()
        )
    }

    /// Returns `true` when `expr` is a `Column` referencing `target_idx` or
    /// `target_name`.
    fn is_target_col(
        expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
        target_idx: usize,
        target_name: &str,
    ) -> bool {
        (expr.as_ref() as &dyn Any)
            .downcast_ref::<Column>()
            .is_some_and(|c| c.index() == target_idx || c.name() == target_name)
    }

    /// Returns `true` if `expr` or any descendant references `(target_idx, target_name)`.
    fn expr_refs_col(
        expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
        target_idx: usize,
        target_name: &str,
    ) -> bool {
        if is_target_col(expr, target_idx, target_name) {
            return true;
        }
        expr.children()
            .iter()
            .any(|child| expr_refs_col(child, target_idx, target_name))
    }

    /// Returns `true` when every reference to `(target_idx, target_name)` inside
    /// `expr` tests strictly emptiness (`= ''` / `<> ''`) or nullability
    /// (`IS [NOT] NULL`), combined via boolean `AND`/`OR`/`NOT`.
    fn expr_only_emptiness_or_nullability(
        expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
        target_idx: usize,
        target_name: &str,
    ) -> bool {
        if !expr_refs_col(expr, target_idx, target_name) {
            return true;
        }
        if let Some(isn) = (expr.as_ref() as &dyn Any).downcast_ref::<IsNullExpr>() {
            return is_target_col(isn.arg(), target_idx, target_name);
        }
        if let Some(isnn) = (expr.as_ref() as &dyn Any).downcast_ref::<IsNotNullExpr>() {
            return is_target_col(isnn.arg(), target_idx, target_name);
        }
        if let Some(not) = (expr.as_ref() as &dyn Any).downcast_ref::<NotExpr>() {
            return expr_only_emptiness_or_nullability(not.arg(), target_idx, target_name);
        }
        if let Some(bin) = (expr.as_ref() as &dyn Any).downcast_ref::<BinaryExpr>() {
            match bin.op() {
                Operator::And | Operator::Or => {
                    return expr_only_emptiness_or_nullability(bin.left(), target_idx, target_name)
                        && expr_only_emptiness_or_nullability(
                            bin.right(),
                            target_idx,
                            target_name,
                        );
                }
                Operator::Eq | Operator::NotEq => {
                    return (is_target_col(bin.left(), target_idx, target_name)
                        && is_empty_str_lit(bin.right()))
                        || (is_target_col(bin.right(), target_idx, target_name)
                            && is_empty_str_lit(bin.left()));
                }
                _ => return false,
            }
        }
        false
    }

    let spec = &agg.spec;
    let KeyLayout::FixedPlusStr(fps_schema) = &spec.layout else {
        return (Vec::new(), Vec::new());
    };
    if !spec.file_scan_config.table_partition_cols().is_empty() {
        return (Vec::new(), Vec::new());
    }
    let str_proj_col = fps_schema.str_col.proj_col;
    let Some(&scan_col_idx) = spec.needed_scan_cols.get(str_proj_col) else {
        return (Vec::new(), Vec::new());
    };

    // Disqualify if any aggregate or computed column consumes the string key column.
    for agg_kind in &spec.aggs {
        match agg_kind {
            AggKind::CountStar => {}
            AggKind::Count { proj_col, .. }
            | AggKind::Sum { proj_col, .. }
            | AggKind::Avg { proj_col, .. }
            | AggKind::Min { proj_col, .. }
            | AggKind::Max { proj_col, .. }
            | AggKind::MinBytes { proj_col, .. }
            | AggKind::MaxBytes { proj_col, .. } => {
                if *proj_col == str_proj_col {
                    return (Vec::new(), Vec::new());
                }
            }
        }
    }
    for cc in &spec.computed_cols {
        if cc.input_proj_cols.contains(&str_proj_col) {
            return (Vec::new(), Vec::new());
        }
    }

    let file_schema = spec.file_scan_config.file_schema();
    let num_file_cols = file_schema.fields().len();
    let proj = spec.file_scan_config.file_source().projection();
    let table_col_idx = match proj {
        None => scan_col_idx,
        Some(proj_exprs) => {
            let Some(pexpr) = proj_exprs.as_ref().get(scan_col_idx) else {
                return (Vec::new(), Vec::new());
            };
            let Some(col) = (pexpr.expr.as_ref() as &dyn Any).downcast_ref::<Column>() else {
                return (Vec::new(), Vec::new());
            };
            let idx = col.index();
            if idx >= num_file_cols || file_schema.field(idx).name() != col.name() {
                return (Vec::new(), Vec::new());
            }
            idx
        }
    };
    if table_col_idx >= num_file_cols {
        return (Vec::new(), Vec::new());
    }
    let field = file_schema.field(table_col_idx);
    if !matches!(
        field.data_type(),
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    ) || field.data_type() != &fps_schema.str_col.data_type
    {
        return (Vec::new(), Vec::new());
    }

    if let Some(proj_exprs) = proj {
        for (pos, pexpr) in proj_exprs.as_ref().iter().enumerate() {
            if pos == scan_col_idx {
                continue;
            }
            if expr_refs_col(&pexpr.expr, table_col_idx, field.name()) {
                return (Vec::new(), Vec::new());
            }
        }
    }

    let converter = crate::oracle::vortex_scan::oracle_expression_converter();
    let mut needs_emptiness_pred = false;
    for pred in spec
        .vortex_source
        .predicate()
        .into_iter()
        .chain(spec.file_scan_config.file_source().filter().as_ref())
    {
        if !matches!(converter.try_convert(pred, file_schema), Ok(Some(_))) {
            return (Vec::new(), Vec::new());
        }
        if expr_refs_col(pred, table_col_idx, field.name()) {
            if !expr_only_emptiness_or_nullability(pred, table_col_idx, field.name()) {
                return (Vec::new(), Vec::new());
            }
            needs_emptiness_pred = true;
        }
    }

    let col_id = field
        .metadata()
        .get(crate::tables::fields::PARQUET_FIELD_ID)
        .and_then(|raw| raw.parse::<u32>().ok())
        .unwrap_or_else(|| u32::try_from(table_col_idx).unwrap_or(u32::MAX));
    if needs_emptiness_pred {
        (Vec::new(), vec![col_id])
    } else {
        (vec![col_id], Vec::new())
    }
}

/// Flushes L2 count-only entries into each partition's single reusable
/// [`FlushedPart`] when compacted bytes fit within `budget_bytes`, compacting
/// duplicate keys in place before falling back to scatter (`false`).
pub(super) fn try_flush_and_compact_l2_count_only<K: GroupKey>(
    flushed_parts: &mut [Vec<super::partitions::FlushedPart<K>>],
    l2: (&[K], &[u64], &[AccSlot]),
    num_aggs: usize,
    budget_bytes: usize,
    partition_plan: &PartitionPlan,
    depot: Option<&Arc<crate::oracle::memory::RegionDepot>>,
    cmp_ctx: (&StrStore<'_>, &mut super::german_str::StrComparisonScratch),
) -> DataFusionResult<bool> {
    let (l2_keys, l2_hashes, l2_accs) = l2;
    let (store, cmp_scratch) = cmp_ctx;
    let row_bytes = size_of::<K>() + num_aggs * size_of::<AccSlot>();
    let parts = flushed_parts.len().max(1);
    let per_part = (budget_bytes / (parts * row_bytes)).max(8);
    let mut existing: usize = flushed_parts.iter().flatten().map(|fp| fp.keys.len()).sum();
    let part_full = flushed_parts
        .iter()
        .flatten()
        .any(|fp| fp.keys.len() + 16 > fp.keys.capacity());
    if part_full
        || existing
            .saturating_add(l2_keys.len())
            .saturating_mul(row_bytes)
            > budget_bytes
    {
        existing = compact_flushed_parts_count_only(flushed_parts, num_aggs, store, cmp_scratch)?;
        if existing
            .saturating_add(l2_keys.len())
            .saturating_mul(row_bytes)
            > budget_bytes
        {
            return Ok(false);
        }
    }
    for (i, (&k, &h)) in l2_keys.iter().zip(l2_hashes).enumerate() {
        let list = &mut flushed_parts[partition_plan.partition_for_hash(h)];
        if list.is_empty() {
            list.push(super::partitions::FlushedPart::new(
                Vec::with_capacity(per_part),
                Vec::with_capacity(per_part * num_aggs),
                depot.cloned(),
            ));
        }
        list[0].keys.push(k);
        if num_aggs > 0 {
            let base = i * num_aggs;
            list[0]
                .accs
                .extend_from_slice(&l2_accs[base..base + num_aggs]);
        }
    }
    Ok(true)
}

/// Compacts duplicate count-only keys in place across each partition's active
/// [`FlushedPart`] using one reusable open-addressed index table, folding
/// `AccSlot::lo` counts and returning the total unique row count remaining.
///
/// # Errors
///
/// Propagates lazy front-coded dictionary resolution errors.
pub(super) fn compact_flushed_parts_count_only<K: GroupKey>(
    flushed_parts: &mut [Vec<super::partitions::FlushedPart<K>>],
    num_aggs: usize,
    store: &StrStore<'_>,
    cmp_scratch: &mut super::german_str::StrComparisonScratch,
) -> DataFusionResult<usize> {
    use super::german_str::{BYTE_HASHER_SEED, table_hash};
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let max_part = flushed_parts
        .iter()
        .filter_map(|l| l.first())
        .map(|fp| fp.keys.len())
        .max()
        .unwrap_or(0);
    let mut table: FlatTagTable<u32> = FlatTagTable::with_capacity(max_part);
    let mut total_unique = 0usize;
    for list in flushed_parts.iter_mut() {
        let Some(fp) = list.first_mut() else {
            continue;
        };
        let n = fp.keys.len();
        if n <= 1 {
            total_unique = total_unique.saturating_add(n);
            continue;
        }
        table.clear();
        let mut write = 0usize;
        for read in 0..n {
            let k = fp.keys[read];
            let th = table_hash(k.hash_key(store, &hasher));
            if let Some(dst_slot) = super::key_layout::try_find_group_key(
                &table,
                th,
                k,
                &fp.keys[..write],
                None,
                store,
                cmp_scratch,
            )? {
                let dst = dst_slot * num_aggs;
                let src = read * num_aggs;
                for ai in 0..num_aggs {
                    let delta = fp.accs[src + ai].lo;
                    fp.accs[dst + ai].add_count(delta);
                }
            } else {
                let dst_idx = u32::try_from(write).expect("compacted partition fits u32");
                if write != read {
                    fp.keys[write] = k;
                    let dst = write * num_aggs;
                    let src = read * num_aggs;
                    for ai in 0..num_aggs {
                        fp.accs[dst + ai] = fp.accs[src + ai];
                    }
                }
                let keys_for_rehash: &[K] = &fp.keys[..=write];
                let _ = table.get_or_insert_with(
                    th,
                    |_| false,
                    |&slot| table_hash(keys_for_rehash[slot as usize].hash_key(store, &hasher)),
                    || dst_idx,
                );
                write += 1;
            }
        }
        fp.keys.truncate(write);
        fp.accs.truncate(write * num_aggs);
        total_unique = total_unique.saturating_add(write);
    }
    Ok(total_unique)
}

#[cfg(test)]
mod tests;
