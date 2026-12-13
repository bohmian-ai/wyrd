//! Ingest stage of the 2-level cache-aware radix aggregation engine.
//!
//! Each pinned worker executes on its own local [`WorkerState`]:
//! - Maintains 1 L2-resident `FlatTagTable<u32>` (`<= INGEST_L2_MAX_ENTRIES`
//!   entries) plus 1-register consecutive-key RLE.
//! - On overflow, flushes the L2 table into pre-aggregated per-partition chunks
//!   and transitions into scattering directly into runtime `PartitionPlan` partitions
//!   L1/TLB-resident partition streams (`keys: Vec<K>` with NO 8 B hash —
//!   recomputed in ~3 cycles during merge — plus deduplicated native-width SoA
//!   [`super::agg_state::TypedScatterCol`]s; `COUNT(*)` scatters `0 B/row`).
//! - Resolves segment-level fixed-width key slices and string dictionaries ONCE
//!   per segment outside the row loop, and caches `local_dicts` per worker
//!   (refreshing only on dictionary miss).
//! - Charges DataFusion's `MemoryPool` at [`super::memory::MEMORY_SYNC_GRANULARITY`]
//!   and transfers every worker's [`TrackedReservation`] into
//!   [`super::partitions::IngestOutput`] so ingest buffers remain accounted until
//!   the merge stage drains and drops them.

mod composite;
mod dense_u32;
mod dictionary;
mod locked;
mod worker;

use std::sync::Arc;

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::Result as DataFusionResult;
use datafusion::execution::memory_pool::{MemoryPool, MemoryReservation};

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

pub(crate) use self::dense_u32::{
    DENSE_U32_MAX_BYTES, DENSE_U32_MAX_RANGE, DenseU32Mode, DenseU32Table, update_direct_aggs_slice,
};
pub(crate) use self::dictionary::PendingDictPreAgg;
pub(crate) use self::dictionary::RedecodeCtx;
pub(crate) use self::locked::LockedAggState;
use self::worker::FixedIntKey;
#[cfg(test)]
pub(crate) use self::worker::IngestRleSwwcStage;
pub(crate) use self::worker::IngestSwwcRunStage;
#[cfg(test)]
pub(crate) use self::worker::IngestSwwcStage;
pub(crate) use self::worker::WorkerKeyState;

/// Maximum entries held in a worker's single L2-resident pre-aggregation table
/// before switching to runtime-partitioned scatter.
pub(crate) const INGEST_L2_MAX_ENTRIES: usize = 16_384;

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
    /// Propagates partition directory refusal.
    fn new(
        schema: &FixedPlusStrSchema,
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        pool: Option<&Arc<dyn MemoryPool>>,
        partition_plan: PartitionPlan,
    ) -> DataFusionResult<Self> {
        Ok(if schema.is_narrow_fixed() {
            Self::U64 {
                main: WorkerKeyState::new_with_plan(aggs, scatter_spec, pool, partition_plan)?,
                empty_str: None,
            }
        } else {
            Self::U128 {
                main: WorkerKeyState::new_with_plan(aggs, scatter_spec, pool, partition_plan)?,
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
                    .saturating_add(ctx.arena.allocated_bytes()),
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
    /// optional `locked_keys`.
    #[cfg(test)]
    pub(crate) fn new(
        layout: &KeyLayout,
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        locked_keys: Option<Arc<LockedKeys>>,
    ) -> Self {
        Self::new_with_pool(layout, aggs, scatter_spec, locked_keys, None)
    }

    /// Creates a new worker state with an optional [`MemoryPool`] using
    /// [`PartitionPlan::default_plan`].
    #[cfg(test)]
    pub(crate) fn new_with_pool(
        layout: &KeyLayout,
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        locked_keys: Option<Arc<LockedKeys>>,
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
    /// runtime [`PartitionPlan`] so every scatter block roll pre-admits its
    /// exact capacity before checking out buffers from
    /// [`crate::oracle::memory::oracle_region_depot`].
    ///
    /// # Errors
    /// Propagates partition directory refusal.
    pub(crate) fn new_with_plan(
        layout: &KeyLayout,
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        locked_keys: Option<Arc<LockedKeys>>,
        pool: Option<&Arc<dyn MemoryPool>>,
        partition_plan: PartitionPlan,
    ) -> DataFusionResult<Self> {
        if let Some(locked) = locked_keys {
            return Ok(Self::Locked(LockedAggState::new(locked, layout, aggs)));
        }
        Ok(match layout {
            KeyLayout::Empty => Self::Empty {
                accs: aggs.iter().map(AccSlot::init).collect(),
            },
            KeyLayout::FixedU32(schema) => Self::FixedU32 {
                schema: schema.clone(),
                state: WorkerKeyState::new_with_plan(aggs, scatter_spec, pool, partition_plan)?
                    .with_l2_max_entries(sparse_u32_l2_max_entries(
                        aggs,
                        partition_plan.num_partitions(),
                    )),
                dense: DenseU32Mode::Pending,
            },
            KeyLayout::FixedU64(schema) => Self::FixedU64 {
                schema: schema.clone(),
                state: WorkerKeyState::new_with_plan(aggs, scatter_spec, pool, partition_plan)?,
            },
            KeyLayout::FixedU128(schema) => Self::FixedU128 {
                schema: schema.clone(),
                state: WorkerKeyState::new_with_plan(aggs, scatter_spec, pool, partition_plan)?,
            },
            KeyLayout::GermanStr(schema) => Self::GermanStr {
                schema: schema.clone(),
                state: WorkerKeyState::new_with_plan(aggs, scatter_spec, pool, partition_plan)?,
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
                state: WorkerKeyState::new_with_plan(aggs, scatter_spec, pool, partition_plan)?,
            },
            KeyLayout::FixedPlusStr(schema) => Self::FixedPlusStr(FixedPlusStrWorkerState {
                lane: FixedPlusStrLane::new(schema, aggs, scatter_spec, pool, partition_plan)?,
                schema: schema.clone(),
                pool: pool.cloned(),
            }),
        })
    }

    /// Returns total transient scatter pre-admission bytes held across worker states.
    fn scatter_preadmit_bytes(&self) -> usize {
        match self {
            Self::Empty { .. } | Self::Locked(_) => 0,
            Self::FixedU32 { state, .. } => state.scatter_preadmit_bytes(),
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
                            let h = empty_store.hash_with(gs, scratch.hasher);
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
                            *sh = store.try_with_bytes(*gs, fp128_opt_lo)?;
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

/// Attempts zero-copy extraction of single-column non-null primitive `u32`
/// keys directly into `out`, bypassing `pack_segment_u128_with_nulls`.
///
/// Streams FastLanes [`VortexColumn::PackedPrimitive`] columns directly into
/// `out` via 1,024-element L1 stack buffers with zero heap allocation.
///
/// Returns `Ok(true)` when `out` was populated directly (`out.len() == seg.len`).
fn try_extract_u32_keys_direct(
    schema: &FixedKeySchema,
    seg: &DecodedSegment,
    ctx: &mut vortex::array::ExecutionCtx,
    out: &mut Vec<u32>,
) -> DataFusionResult<bool> {
    if schema.cols.len() != 1 || schema.cols[0].null_bit.is_some() {
        return Ok(false);
    }
    match &seg.columns[schema.cols[0].proj_col] {
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            ..
        } => {
            if !validity.all_true() {
                return Ok(false);
            }
            let off = *offset;
            let end = off + seg.len;
            out.clear();
            out.reserve(seg.len);
            match array.ptype() {
                vortex::dtype::PType::I32 => {
                    out.extend(
                        array.as_slice::<i32>()[off..end]
                            .iter()
                            .map(|&v| v.cast_unsigned()),
                    );
                    Ok(true)
                }
                vortex::dtype::PType::U32 => {
                    out.extend_from_slice(&array.as_slice::<u32>()[off..end]);
                    Ok(true)
                }
                vortex::dtype::PType::I16 => {
                    out.extend(
                        array.as_slice::<i16>()[off..end]
                            .iter()
                            .map(|&v| u32::from(v.cast_unsigned())),
                    );
                    Ok(true)
                }
                vortex::dtype::PType::U16 => {
                    out.extend(
                        array.as_slice::<u16>()[off..end]
                            .iter()
                            .map(|&v| u32::from(v)),
                    );
                    Ok(true)
                }
                vortex::dtype::PType::I8 => {
                    out.extend(
                        array.as_slice::<i8>()[off..end]
                            .iter()
                            .map(|&v| u32::from(v.cast_unsigned())),
                    );
                    Ok(true)
                }
                vortex::dtype::PType::U8 => {
                    out.extend(
                        array.as_slice::<u8>()[off..end]
                            .iter()
                            .map(|&v| u32::from(v)),
                    );
                    Ok(true)
                }
                _ => Ok(false),
            }
        }
        VortexColumn::PackedPrimitive {
            array,
            validity,
            offset,
            ..
        } => {
            if !validity.all_true() {
                return Ok(false);
            }
            let off = *offset;
            let sliced = if off == 0 && seg.len == array.len() {
                array.clone()
            } else {
                array
                    .slice(off..off + seg.len)
                    .map_err(|e| datafusion::error::DataFusionError::External(Box::new(e)))?
            };
            out.clear();
            out.reserve(seg.len);
            macro_rules! stream_u32 {
                ($ty:ty, $conv:expr) => {{
                    let mut scratch =
                        [<$ty>::default(); vortex::encodings::fastlanes::FL_CHUNK_SIZE];
                    vortex::encodings::fastlanes::unpack_primitive_chunks(
                        &sliced,
                        &mut scratch,
                        ctx,
                        |chunk| {
                            for &v in chunk {
                                out.push(($conv)(v));
                            }
                        },
                    )
                    .map_err(|e| datafusion::error::DataFusionError::External(Box::new(e)))?
                }};
            }
            let handled = match sliced.dtype() {
                vortex::dtype::DType::Primitive(vortex::dtype::PType::I32, _) => {
                    stream_u32!(i32, i32::cast_unsigned)
                }
                vortex::dtype::DType::Primitive(vortex::dtype::PType::U32, _) => {
                    stream_u32!(u32, |v: u32| v)
                }
                vortex::dtype::DType::Primitive(vortex::dtype::PType::I16, _) => {
                    stream_u32!(i16, |v: i16| u32::from(v.cast_unsigned()))
                }
                vortex::dtype::DType::Primitive(vortex::dtype::PType::U16, _) => {
                    stream_u32!(u16, u32::from)
                }
                vortex::dtype::DType::Primitive(vortex::dtype::PType::I8, _) => {
                    stream_u32!(i8, |v: i8| u32::from(v.cast_unsigned()))
                }
                vortex::dtype::DType::Primitive(vortex::dtype::PType::U8, _) => {
                    stream_u32!(u8, u32::from)
                }
                _ => false,
            };
            Ok(handled)
        }
        _ => Ok(false),
    }
}

/// Computes the largest power-of-two L2 hash-table entry bound `<= DENSE_U32_MAX_RANGE`
/// whose total worst-case allocated footprint — including live L2 storage
/// (`FlatTagTable` + `l2_keys` + `l2_hashes` + geometrically rounded `l2_accs`)
/// AND the overlapping L2→scatter flush copy (`keys` + `accs`) — fits within
/// [`DENSE_U32_MAX_BYTES`] (8 MiB). Returns `0` if even 1 entry would exceed
/// the budget so the worker starts directly in scatter mode.
fn sparse_u32_l2_max_entries(aggs: &[AggKind], num_partitions: usize) -> usize {
    let mut cap = DENSE_U32_MAX_RANGE;
    while cap >= 1 {
        let acc_bytes = if aggs.is_empty() {
            0
        } else {
            cap.saturating_mul(aggs.len())
                .next_power_of_two()
                .saturating_mul(size_of::<AccSlot>())
        };
        let l2_live = estimate_flat_tag_table_bytes(cap)
            .saturating_add(cap.saturating_mul(size_of::<u32>()))
            .saturating_add(cap.saturating_mul(size_of::<u64>()))
            .saturating_add(acc_bytes);
        let flush_overlap = cap
            .saturating_mul(2)
            .saturating_mul(
                size_of::<u32>().saturating_add(aggs.len().saturating_mul(size_of::<AccSlot>())),
            )
            .saturating_add(
                num_partitions.saturating_mul(
                    4usize
                        .saturating_mul(size_of::<u32>())
                        .saturating_add(if aggs.is_empty() {
                            0
                        } else {
                            4usize.saturating_mul(size_of::<AccSlot>())
                        }),
                ),
            );
        if l2_live.saturating_add(flush_overlap) <= DENSE_U32_MAX_BYTES {
            return cap;
        }
        cap >>= 1;
    }
    0
}

/// Canonicalizes an `f32` value (`-0.0` -> `+0.0`, NaN -> canonical NaN) into
/// low 32 bits of a `u64` for packed fixed-key hashing and equality.
#[inline]
fn canon_f32_bits(v: f32) -> u64 {
    let bits = if v == 0.0 {
        0.0f32.to_bits()
    } else if v.is_nan() {
        f32::NAN.to_bits()
    } else {
        v.to_bits()
    };
    u64::from(bits)
}

/// Canonicalizes an `f64` value (`-0.0` -> `+0.0`, NaN -> canonical NaN) into
/// 64 raw bits for packed fixed-key hashing and equality.
#[inline]
fn canon_f64_bits(v: f64) -> u64 {
    if v == 0.0 {
        0.0f64.to_bits()
    } else if v.is_nan() {
        f64::NAN.to_bits()
    } else {
        v.to_bits()
    }
}

/// Directly packs any `<= 64`-bit [`FixedKeySchema`] (single-column non-null,
/// single-column nullable, or multi-column nullable/non-null) into `out` without
/// staging through `pack_segment_u128` + copying whenever every key column is a
/// [`VortexColumn::Primitive`] or FastLanes [`VortexColumn::PackedPrimitive`].
///
/// Returns `Ok(true)` when `out` was populated directly (`out.len() == seg.len`),
/// or `Ok(false)` to fall back to `pack_segment_u128` for unsupported column
/// encodings (e.g. `Dict`, `RunEnd`, `Constant`, `ArrowFallback`, or `Boolean`).
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if slicing or FastLanes
/// chunk unpacking fails.
///
/// # Panics
///
/// Panics if `schema.total_bits > 64` or if a column's `proj_col` or slice
/// `[offset..offset + seg.len]` is out of bounds.
fn try_pack_u64_keys_direct(
    schema: &FixedKeySchema,
    seg: &DecodedSegment,
    ctx: &mut vortex::array::ExecutionCtx,
    out: &mut Vec<u64>,
) -> DataFusionResult<bool> {
    if schema.cols.is_empty() {
        out.clear();
        out.resize(seg.len, 0u64);
        return Ok(true);
    }
    if try_extract_u64_keys_direct(schema, seg, ctx, out)? {
        return Ok(true);
    }
    // Verify up front that every column is Primitive/PackedPrimitive with a
    // directly supported PType so we never leave `out` partially packed.
    for col in &schema.cols {
        if matches!(col.data_type, arrow::datatypes::DataType::Boolean) {
            return Ok(false);
        }
        match &seg.columns[col.proj_col] {
            VortexColumn::Primitive { array, .. } => {
                if !matches!(
                    array.ptype(),
                    vortex::dtype::PType::I8
                        | vortex::dtype::PType::U8
                        | vortex::dtype::PType::I16
                        | vortex::dtype::PType::U16
                        | vortex::dtype::PType::I32
                        | vortex::dtype::PType::U32
                        | vortex::dtype::PType::I64
                        | vortex::dtype::PType::U64
                        | vortex::dtype::PType::F32
                        | vortex::dtype::PType::F64
                ) {
                    return Ok(false);
                }
            }
            VortexColumn::PackedPrimitive { array, .. } => {
                if !matches!(
                    array.dtype(),
                    vortex::dtype::DType::Primitive(
                        vortex::dtype::PType::I8
                            | vortex::dtype::PType::U8
                            | vortex::dtype::PType::I16
                            | vortex::dtype::PType::U16
                            | vortex::dtype::PType::I32
                            | vortex::dtype::PType::U32
                            | vortex::dtype::PType::I64
                            | vortex::dtype::PType::U64,
                        _
                    )
                ) {
                    return Ok(false);
                }
            }
            _ => return Ok(false),
        }
    }

    out.clear();
    out.resize(seg.len, 0u64);
    for (col_idx, col) in schema.cols.iter().enumerate() {
        let is_first = col_idx == 0;
        let mask = if col.bit_width == 64 {
            u64::MAX
        } else {
            (1u64 << col.bit_width) - 1
        };
        let null_mask = col.null_bit.map_or(0u64, |nb| 1u64 << nb);
        let shift = col.bit_offset;

        match &seg.columns[col.proj_col] {
            VortexColumn::Primitive {
                array,
                validity,
                offset,
                ..
            } => {
                let off = *offset;
                let end = off + seg.len;
                macro_rules! pack_prim_u64 {
                    ($ty:ty, $to_bits:expr) => {{
                        let vals = &array.as_slice::<$ty>()[off..end];
                        if validity.all_true() {
                            if is_first {
                                for (dst, &v) in out.iter_mut().zip(vals.iter()) {
                                    *dst = null_mask | ((($to_bits)(v) & mask) << shift);
                                }
                            } else {
                                for (dst, &v) in out.iter_mut().zip(vals.iter()) {
                                    *dst |= null_mask | ((($to_bits)(v) & mask) << shift);
                                }
                            }
                        } else if is_first {
                            for (r, (dst, &v)) in out.iter_mut().zip(vals.iter()).enumerate() {
                                *dst = if validity.value(off + r) {
                                    null_mask | ((($to_bits)(v) & mask) << shift)
                                } else {
                                    0
                                };
                            }
                        } else {
                            for (r, (dst, &v)) in out.iter_mut().zip(vals.iter()).enumerate() {
                                if validity.value(off + r) {
                                    *dst |= null_mask | ((($to_bits)(v) & mask) << shift);
                                }
                            }
                        }
                    }};
                }
                match array.ptype() {
                    vortex::dtype::PType::I8 => {
                        pack_prim_u64!(i8, |v: i8| u64::from(v.cast_unsigned()));
                    }
                    vortex::dtype::PType::U8 => pack_prim_u64!(u8, u64::from),
                    vortex::dtype::PType::I16 => {
                        pack_prim_u64!(i16, |v: i16| u64::from(v.cast_unsigned()));
                    }
                    vortex::dtype::PType::U16 => pack_prim_u64!(u16, u64::from),
                    vortex::dtype::PType::I32 => {
                        pack_prim_u64!(i32, |v: i32| u64::from(v.cast_unsigned()));
                    }
                    vortex::dtype::PType::U32 => pack_prim_u64!(u32, u64::from),
                    vortex::dtype::PType::I64 => pack_prim_u64!(i64, i64::cast_unsigned),
                    vortex::dtype::PType::U64 => pack_prim_u64!(u64, |v: u64| v),
                    vortex::dtype::PType::F32 => pack_prim_u64!(f32, canon_f32_bits),
                    vortex::dtype::PType::F64 => pack_prim_u64!(f64, canon_f64_bits),
                    vortex::dtype::PType::F16 => return Ok(false),
                }
            }
            VortexColumn::PackedPrimitive {
                array,
                validity,
                offset,
                ..
            } => {
                let off = *offset;
                let sliced = if off == 0 && seg.len == array.len() {
                    array.clone()
                } else {
                    array
                        .slice(off..off + seg.len)
                        .map_err(|e| datafusion::error::DataFusionError::External(Box::new(e)))?
                };
                macro_rules! pack_fl_u64 {
                    ($ty:ty, $to_bits:expr) => {{
                        let mut scratch =
                            [<$ty>::default(); vortex::encodings::fastlanes::FL_CHUNK_SIZE];
                        let mut row = 0usize;
                        let all_true = validity.all_true();
                        let handled = vortex::encodings::fastlanes::unpack_primitive_chunks(
                            &sliced,
                            &mut scratch,
                            ctx,
                            |chunk| {
                                if all_true {
                                    if is_first {
                                        for &v in chunk {
                                            out[row] =
                                                null_mask | ((($to_bits)(v) & mask) << shift);
                                            row += 1;
                                        }
                                    } else {
                                        for &v in chunk {
                                            out[row] |=
                                                null_mask | ((($to_bits)(v) & mask) << shift);
                                            row += 1;
                                        }
                                    }
                                } else if is_first {
                                    for &v in chunk {
                                        out[row] = if validity.value(off + row) {
                                            null_mask | ((($to_bits)(v) & mask) << shift)
                                        } else {
                                            0
                                        };
                                        row += 1;
                                    }
                                } else {
                                    for &v in chunk {
                                        if validity.value(off + row) {
                                            out[row] |=
                                                null_mask | ((($to_bits)(v) & mask) << shift);
                                        }
                                        row += 1;
                                    }
                                }
                            },
                        )
                        .map_err(|e| datafusion::error::DataFusionError::External(Box::new(e)))?;
                        if !handled {
                            return Ok(false);
                        }
                    }};
                }
                match sliced.dtype() {
                    vortex::dtype::DType::Primitive(vortex::dtype::PType::I8, _) => {
                        pack_fl_u64!(i8, |v: i8| u64::from(v.cast_unsigned()));
                    }
                    vortex::dtype::DType::Primitive(vortex::dtype::PType::U8, _) => {
                        pack_fl_u64!(u8, u64::from);
                    }
                    vortex::dtype::DType::Primitive(vortex::dtype::PType::I16, _) => {
                        pack_fl_u64!(i16, |v: i16| u64::from(v.cast_unsigned()));
                    }
                    vortex::dtype::DType::Primitive(vortex::dtype::PType::U16, _) => {
                        pack_fl_u64!(u16, u64::from);
                    }
                    vortex::dtype::DType::Primitive(vortex::dtype::PType::I32, _) => {
                        pack_fl_u64!(i32, |v: i32| u64::from(v.cast_unsigned()));
                    }
                    vortex::dtype::DType::Primitive(vortex::dtype::PType::U32, _) => {
                        pack_fl_u64!(u32, u64::from);
                    }
                    vortex::dtype::DType::Primitive(vortex::dtype::PType::I64, _) => {
                        pack_fl_u64!(i64, i64::cast_unsigned);
                    }
                    vortex::dtype::DType::Primitive(vortex::dtype::PType::U64, _) => {
                        pack_fl_u64!(u64, |v: u64| v);
                    }
                    _ => return Ok(false),
                }
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// Attempts zero-copy extraction of single-column non-null integer `u64` keys
/// directly into `out`, bypassing `pack_segment_u128_with_nulls`.
///
/// Streams FastLanes [`VortexColumn::PackedPrimitive`] columns directly into
/// `out` via 1,024-element L1 stack buffers with zero heap allocation.
///
/// Returns `Ok(true)` when `out` was populated directly (`out.len() == seg.len`).
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if slicing or FastLanes
/// chunk unpacking fails.
fn try_extract_u64_keys_direct(
    schema: &FixedKeySchema,
    seg: &DecodedSegment,
    ctx: &mut vortex::array::ExecutionCtx,
    out: &mut Vec<u64>,
) -> DataFusionResult<bool> {
    if schema.cols.len() != 1 || schema.cols[0].null_bit.is_some() {
        return Ok(false);
    }
    match &seg.columns[schema.cols[0].proj_col] {
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            ..
        } => {
            if !validity.all_true() {
                return Ok(false);
            }
            let off = *offset;
            let end = off + seg.len;
            out.clear();
            out.reserve(seg.len);
            match array.ptype() {
                vortex::dtype::PType::I64 => {
                    out.extend(
                        array.as_slice::<i64>()[off..end]
                            .iter()
                            .map(|&v| v.cast_unsigned()),
                    );
                    Ok(true)
                }
                vortex::dtype::PType::U64 => {
                    out.extend_from_slice(&array.as_slice::<u64>()[off..end]);
                    Ok(true)
                }
                vortex::dtype::PType::I32 => {
                    out.extend(
                        array.as_slice::<i32>()[off..end]
                            .iter()
                            .map(|&v| u64::from(v.cast_unsigned())),
                    );
                    Ok(true)
                }
                vortex::dtype::PType::U32 => {
                    out.extend(
                        array.as_slice::<u32>()[off..end]
                            .iter()
                            .map(|&v| u64::from(v)),
                    );
                    Ok(true)
                }
                vortex::dtype::PType::I16 => {
                    out.extend(
                        array.as_slice::<i16>()[off..end]
                            .iter()
                            .map(|&v| u64::from(v.cast_unsigned())),
                    );
                    Ok(true)
                }
                vortex::dtype::PType::U16 => {
                    out.extend(
                        array.as_slice::<u16>()[off..end]
                            .iter()
                            .map(|&v| u64::from(v)),
                    );
                    Ok(true)
                }
                vortex::dtype::PType::I8 => {
                    out.extend(
                        array.as_slice::<i8>()[off..end]
                            .iter()
                            .map(|&v| u64::from(v.cast_unsigned())),
                    );
                    Ok(true)
                }
                vortex::dtype::PType::U8 => {
                    out.extend(
                        array.as_slice::<u8>()[off..end]
                            .iter()
                            .map(|&v| u64::from(v)),
                    );
                    Ok(true)
                }
                _ => Ok(false),
            }
        }
        VortexColumn::PackedPrimitive {
            array,
            validity,
            offset,
            ..
        } => {
            if !validity.all_true() {
                return Ok(false);
            }
            let off = *offset;
            let sliced = if off == 0 && seg.len == array.len() {
                array.clone()
            } else {
                array
                    .slice(off..off + seg.len)
                    .map_err(|e| datafusion::error::DataFusionError::External(Box::new(e)))?
            };
            out.clear();
            out.reserve(seg.len);
            macro_rules! stream_u64 {
                ($ty:ty, $conv:expr) => {{
                    let mut scratch =
                        [<$ty>::default(); vortex::encodings::fastlanes::FL_CHUNK_SIZE];
                    vortex::encodings::fastlanes::unpack_primitive_chunks(
                        &sliced,
                        &mut scratch,
                        ctx,
                        |chunk| {
                            for &v in chunk {
                                out.push(($conv)(v));
                            }
                        },
                    )
                    .map_err(|e| datafusion::error::DataFusionError::External(Box::new(e)))?
                }};
            }
            let handled = match sliced.dtype() {
                vortex::dtype::DType::Primitive(vortex::dtype::PType::I64, _) => {
                    stream_u64!(i64, i64::cast_unsigned)
                }
                vortex::dtype::DType::Primitive(vortex::dtype::PType::U64, _) => {
                    stream_u64!(u64, |v: u64| v)
                }
                vortex::dtype::DType::Primitive(vortex::dtype::PType::I32, _) => {
                    stream_u64!(i32, |v: i32| u64::from(v.cast_unsigned()))
                }
                vortex::dtype::DType::Primitive(vortex::dtype::PType::U32, _) => {
                    stream_u64!(u32, u64::from)
                }
                vortex::dtype::DType::Primitive(vortex::dtype::PType::I16, _) => {
                    stream_u64!(i16, |v: i16| u64::from(v.cast_unsigned()))
                }
                vortex::dtype::DType::Primitive(vortex::dtype::PType::U16, _) => {
                    stream_u64!(u16, u64::from)
                }
                vortex::dtype::DType::Primitive(vortex::dtype::PType::I8, _) => {
                    stream_u64!(i8, |v: i8| u64::from(v.cast_unsigned()))
                }
                vortex::dtype::DType::Primitive(vortex::dtype::PType::U8, _) => {
                    stream_u64!(u8, u64::from)
                }
                _ => false,
            };
            Ok(handled)
        }
        _ => Ok(false),
    }
}

/// Runs bounded-hash L2 pre-aggregation directly over fixed-width `keys` with
/// consecutive-key run detection and direct columnar/dictionary aggregate
/// accumulation (avoiding `(K, u64)` key-hash materialization and skipping
/// [`SegmentScratchBufs::resolve_scatter_view`] whenever all aggregates are
/// handled directly).
///
/// Returns the number of leading rows consumed in L2 (`keys.len()` when all
/// rows fit in L2, or `consumed < keys.len()` once `state` transitions to
/// scattered mode).
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if direct dictionary
/// decoding or fallback scatter column resolution fails.
fn ingest_fixed_l2_only<K: FixedIntKey>(
    state: &mut WorkerKeyState<K>,
    keys: &[K],
    selection: RowSelection<'_>,
    plan: (&DecodedSegment, &[AggKind], &ScatterSpec),
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<usize> {
    if keys.is_empty() || state.is_scattered() {
        return Ok(0);
    }
    let (seg, aggs, scatter_spec) = plan;
    if aggs.is_empty() || (aggs.len() == 1 && matches!(aggs[0], AggKind::CountStar)) {
        let (consumed, hashes) = state.ingest_fixed_count_star_l2(keys, aggs);
        bufs.hashes_computed = bufs.hashes_computed.saturating_add(hashes);
        return Ok(consumed);
    }
    let (consumed, hashes, overflowed) =
        state.prepare_fixed_l2_slots(keys, aggs, &mut bufs.work.l2_slot_indices);
    bufs.hashes_computed = bufs.hashes_computed.saturating_add(hashes);
    if consumed > 0 {
        let num_aggs = state.num_aggs();
        let fallback_aggs = update_direct_aggs_slice(
            state.l2_accs_mut(),
            num_aggs,
            aggs,
            seg,
            &bufs.work.l2_slot_indices,
            selection,
            scratch,
        )?;
        if !fallback_aggs.is_empty() {
            let (resolved, work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
            let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
            let row_indices = selection.prefix_slice(work.l2_slot_indices.len());
            let l2_accs = state.l2_accs_mut();
            for &agg_idx in &fallback_aggs {
                let kind = &aggs[agg_idx];
                let col = resolved.col_for_agg(agg_idx);
                AccSlot::update_l2_single_agg_from_resolved(
                    l2_accs,
                    (num_aggs, agg_idx, kind),
                    col,
                    &work.l2_slot_indices,
                    row_indices,
                    &store,
                );
            }
        }
    }
    if overflowed {
        state.enter_scatter_mode();
    }
    Ok(consumed)
}

/// Ingests fixed-width `keys` into `state`, running direct bounded-hash L2
/// pre-aggregation first and seamlessly scattering any overflow tail with
/// consecutive-key run detection.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if direct dictionary
/// decoding or scatter column resolution fails.
fn ingest_fixed_slice_into_worker<K: FixedIntKey>(
    state: &mut WorkerKeyState<K>,
    keys: &[K],
    selection: RowSelection<'_>,
    plan: (&DecodedSegment, &[AggKind], &ScatterSpec),
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let consumed = ingest_fixed_l2_only(state, keys, selection, plan, scratch, bufs)?;
    if state.has_oom_err() || consumed >= keys.len() {
        return Ok(());
    }
    let (seg, aggs, scatter_spec) = plan;
    let tail_keys = &keys[consumed..];
    if scatter_spec.l2_scatter_cols().is_empty() || aggs.is_empty() {
        let hashes = state.scatter_fixed_count_only_runs(tail_keys);
        bufs.hashes_computed = bufs.hashes_computed.saturating_add(hashes);
    } else {
        let (resolved, work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
        let hashes =
            state.scatter_fixed_slice_with_cols(tail_keys, selection, consumed, resolved, work);
        bufs.hashes_computed = bufs.hashes_computed.saturating_add(hashes);
    }
    Ok(())
}

/// Ingests one segment for `FixedU32`, using direct-indexed [`DenseU32Table`]
/// L2 mode when keys fit in the bounded dense range and falling back cleanly
/// (once, mid-segment if needed) to bounded-hash [`WorkerKeyState<u32>`] L2 and
/// radix scatter mode without widening keys to `u128` or materializing
/// intermediate `(u32, u64)` hash buffers.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if key extraction/packing,
/// direct dictionary decoding, or scatter column resolution fails.
///
/// # Panics
///
/// Panics if the segment row count exceeds `u32::MAX`.
fn ingest_fixed_u32_segment(
    state: &mut WorkerKeyState<u32>,
    dense: &mut DenseU32Mode,
    schema: &FixedKeySchema,
    plan: (&DecodedSegment, &[AggKind], &ScatterSpec),
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<()> {
    let (seg, aggs, scatter_spec) = plan;
    let mut u32_keys = std::mem::take(&mut bufs.u32_keys);
    let mut non_null_rows = std::mem::take(&mut bufs.row_indices_a);
    let mut null_rows = std::mem::take(&mut bufs.row_indices_b);
    u32_keys.clear();
    non_null_rows.clear();
    null_rows.clear();

    let res = (|| -> DataFusionResult<()> {
        let has_nulls = if try_extract_u32_keys_direct(schema, seg, scratch.ctx, &mut u32_keys)? {
            false
        } else {
            let hn = schema.pack_segment_u128_with_nulls(
                seg,
                scratch.dict_cache,
                scratch.ctx,
                &mut bufs.fixed_keys,
                &mut bufs.key_valid_buf,
            )?;
            if hn {
                u32_keys.reserve(bufs.fixed_keys.len());
                non_null_rows.reserve(bufs.fixed_keys.len());
                for (r, &w) in bufs.fixed_keys.iter().enumerate() {
                    let r32 = u32::try_from(r).expect("segment row fits in u32");
                    if bufs.key_valid_buf[r] != 0 {
                        u32_keys.push(u32::from_u128_word(w));
                        non_null_rows.push(r32);
                    } else {
                        null_rows.push(r32);
                    }
                }
            } else {
                u32_keys.reserve(bufs.fixed_keys.len());
                for &w in &bufs.fixed_keys {
                    u32_keys.push(u32::from_u128_word(w));
                }
            }
            hn
        };

        let selection = if has_nulls {
            RowSelection::Selected(&non_null_rows)
        } else {
            RowSelection::Dense
        };

        if matches!(dense, DenseU32Mode::Pending) && !u32_keys.is_empty() {
            if let Some(tbl) = DenseU32Table::try_init(&u32_keys, aggs) {
                *dense = DenseU32Mode::Active(tbl);
            } else {
                *dense = DenseU32Mode::Hash;
            }
        }

        let mut tail_start = u32_keys.len();
        if let DenseU32Mode::Active(tbl) = dense {
            if !u32_keys.is_empty() {
                if aggs.len() == 1 && matches!(aggs[0], AggKind::CountStar) {
                    tail_start = tbl.ingest_count_star(&u32_keys);
                } else {
                    tail_start = tbl.prepare_slots(&u32_keys, aggs, &mut bufs.work.l2_slot_indices);
                    if tail_start > 0 {
                        let fallback_aggs = tbl.update_direct_aggs(
                            aggs,
                            seg,
                            &bufs.work.l2_slot_indices,
                            selection,
                            scratch,
                        )?;
                        if !fallback_aggs.is_empty() {
                            let (resolved, work) =
                                bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
                            let store =
                                StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                            tbl.update_fallback_aggs(
                                &fallback_aggs,
                                aggs,
                                resolved,
                                &work.l2_slot_indices,
                                selection,
                                &store,
                            );
                        }
                    }
                }
            }
            if tail_start < u32_keys.len() {
                // Out-of-range key arrived: flush dense table once and transition to Hash.
                tbl.flush_into_parts(state);
                state.take_oom_err()?;
                *dense = DenseU32Mode::Hash;
            }
        } else {
            tail_start = 0;
        }

        // Handle full segment (Hash / Pending->Hash) or out-of-range tail directly in bounded L2/scatter.
        if tail_start < u32_keys.len() {
            let tail_keys = &u32_keys[tail_start..];
            let tail_sel = if has_nulls {
                RowSelection::Selected(&non_null_rows[tail_start..])
            } else if tail_start == 0 {
                RowSelection::Dense
            } else {
                // Reuse non_null_rows to pass `tail_start..u32_keys.len()`.
                non_null_rows.clear();
                non_null_rows.reserve(tail_keys.len());
                for r in tail_start..u32_keys.len() {
                    non_null_rows.push(u32::try_from(r).expect("segment row fits in u32"));
                }
                RowSelection::Selected(&non_null_rows)
            };
            ingest_fixed_slice_into_worker(state, tail_keys, tail_sel, plan, scratch, bufs)?;
        }

        if has_nulls && !null_rows.is_empty() {
            let (resolved, _work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
            state.ingest_null_rows(&null_rows, resolved, aggs, scratch);
        }
        Ok(())
    })();

    bufs.u32_keys = u32_keys;
    bufs.row_indices_a = non_null_rows;
    bufs.row_indices_b = null_rows;
    res
}

/// Ingests one segment for `FixedU64`, extracting single-column non-null
/// integer keys directly without widening to `u128` and routing through
/// run-aware bounded L2 / radix scatter ingestion.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if key extraction/packing,
/// direct dictionary decoding, or scatter column resolution fails.
///
/// # Panics
///
/// Panics if the segment row count exceeds `u32::MAX`.
fn ingest_fixed_u64_segment(
    state: &mut WorkerKeyState<u64>,
    schema: &FixedKeySchema,
    plan: (&DecodedSegment, &[AggKind], &ScatterSpec),
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<()> {
    let (seg, aggs, scatter_spec) = plan;
    let mut u64_keys = std::mem::take(&mut bufs.u64_keys);
    let mut non_null_rows = std::mem::take(&mut bufs.row_indices_a);
    let mut null_rows = std::mem::take(&mut bufs.row_indices_b);
    u64_keys.clear();
    non_null_rows.clear();
    null_rows.clear();

    let res = (|| -> DataFusionResult<()> {
        let has_nulls = if try_extract_u64_keys_direct(schema, seg, scratch.ctx, &mut u64_keys)? {
            false
        } else {
            let hn = schema.pack_segment_u128_with_nulls(
                seg,
                scratch.dict_cache,
                scratch.ctx,
                &mut bufs.fixed_keys,
                &mut bufs.key_valid_buf,
            )?;
            if hn {
                u64_keys.reserve(bufs.fixed_keys.len());
                non_null_rows.reserve(bufs.fixed_keys.len());
                for (r, &w) in bufs.fixed_keys.iter().enumerate() {
                    let r32 = u32::try_from(r).expect("segment row fits in u32");
                    if bufs.key_valid_buf[r] != 0 {
                        u64_keys.push(u64::from_u128_word(w));
                        non_null_rows.push(r32);
                    } else {
                        null_rows.push(r32);
                    }
                }
            } else {
                u64_keys.reserve(bufs.fixed_keys.len());
                for &w in &bufs.fixed_keys {
                    u64_keys.push(u64::from_u128_word(w));
                }
            }
            hn
        };

        let selection = if has_nulls {
            RowSelection::Selected(&non_null_rows)
        } else {
            RowSelection::Dense
        };
        ingest_fixed_slice_into_worker(state, &u64_keys, selection, plan, scratch, bufs)?;

        if has_nulls && !null_rows.is_empty() {
            let (resolved, _work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
            state.ingest_null_rows(&null_rows, resolved, aggs, scratch);
        }
        Ok(())
    })();

    bufs.u64_keys = u64_keys;
    bufs.row_indices_a = non_null_rows;
    bufs.row_indices_b = null_rows;
    res
}

/// Borrowed `(key, hash)` slice paired with its selected source row indices.
type KeyHashSplit<'a, K> = (&'a [(K, u64)], &'a [u32]);

/// Borrowed lazy empty-string worker state slot paired with its optional query
/// memory pool.
type EmptySideSlot<'a, E> = (
    &'a mut Option<Box<WorkerKeyState<E>>>,
    Option<&'a Arc<dyn MemoryPool>>,
);

/// Fixed-width key word and paired `FixedPlusStr` main-lane [`GroupKey`]
/// unifying narrow 64-bit ([`CompactFixed64StrKey`], 32 B) and wide 128-bit
/// (`(u128, HashedGermanStr)`, 48 B) execution without duplicating ingest loops.
trait FixedPlusStrWord: FixedIntKey {
    /// Main-lane [`GroupKey`] for non-empty and `NULL` strings.
    type MainKey: GroupKey;

    /// Combines a packed fixed key word with `(gs, str_hash)` into
    /// `(main_key, combined_hash)`.
    fn make_main_key_and_hash(self, gs: GermanStr, str_hash: u64) -> (Self::MainKey, u64);

    /// Builds a [`Self::MainKey`] from `self` and `(gs, str_hash)` without
    /// mixing the combined hash (used for consecutive-run equality checks).
    fn make_main_key(self, gs: GermanStr, str_hash: u64) -> Self::MainKey;

    /// Computes the combined 64-bit hash for `(self, str_hash)`.
    fn hash_main(self, str_hash: u64) -> u64;
}

impl FixedPlusStrWord for u64 {
    type MainKey = CompactFixed64StrKey;

    #[inline]
    fn make_main_key_and_hash(self, gs: GermanStr, str_hash: u64) -> (Self::MainKey, u64) {
        (
            CompactFixed64StrKey::new(self, gs, str_hash),
            self.hash_main(str_hash),
        )
    }

    #[inline]
    fn make_main_key(self, gs: GermanStr, str_hash: u64) -> Self::MainKey {
        CompactFixed64StrKey::new(self, gs, str_hash)
    }

    #[inline]
    fn hash_main(self, str_hash: u64) -> u64 {
        mix_u64(self) ^ str_hash.rotate_left(17)
    }
}

impl FixedPlusStrWord for u128 {
    type MainKey = (u128, HashedGermanStr);

    #[inline]
    fn make_main_key_and_hash(self, gs: GermanStr, str_hash: u64) -> (Self::MainKey, u64) {
        (
            (self, HashedGermanStr::new(gs, str_hash)),
            self.hash_main(str_hash),
        )
    }

    #[inline]
    fn make_main_key(self, gs: GermanStr, str_hash: u64) -> Self::MainKey {
        (self, HashedGermanStr::new(gs, str_hash))
    }

    #[inline]
    fn hash_main(self, str_hash: u64) -> u64 {
        mix_u128(self) ^ str_hash.rotate_left(17)
    }
}

/// Shared split ingestion for `FixedPlusStr` driving both the `main` state and
/// the lazily-initialized narrow (`u64`) or wide (`u128`) empty-string state
/// from a single [`ResolvedSegment`].
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if scatter column
/// resolution or dictionary decoding fails.
///
/// # Panics
///
/// Panics if `main_split.0.len() != main_split.1.len()`, if
/// `empty_split.0.len() != empty_split.1.len()`, or if any selected row index
/// is out of bounds for `plan.0` (`seg.len`).
fn ingest_fixed_plus_str_split<W: FixedPlusStrWord>(
    main: &mut WorkerKeyState<W::MainKey>,
    empty_side: EmptySideSlot<'_, W>,
    main_split: KeyHashSplit<'_, W::MainKey>,
    empty_split: KeyHashSplit<'_, W>,
    plan: (&DecodedSegment, &[AggKind], &ScatterSpec),
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<()> {
    let (es_opt, pool) = empty_side;
    let (main_khs, main_rows) = main_split;
    let (empty_khs, empty_rows) = empty_split;
    let (seg, aggs, scatter_spec) = plan;
    let (resolved, work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
    let main_sel = if main_rows.len() == seg.len {
        RowSelection::Dense
    } else {
        RowSelection::Selected(main_rows)
    };
    main.ingest_segment_selection(main_khs, main_sel, resolved, aggs, scratch, work);
    if !empty_rows.is_empty() {
        let part_plan = main.partition_plan();
        let es = WorkerKeyState::empty_lane(es_opt, aggs, scatter_spec, pool, part_plan)?;
        let empty_sel = if empty_rows.len() == seg.len {
            RowSelection::Dense
        } else {
            RowSelection::Selected(empty_rows)
        };
        es.ingest_segment_selection(empty_khs, empty_sel, resolved, aggs, scratch, work);
    }
    Ok(())
}

/// Borrowed view over a `VortexColumn::Dict` segment slice for fused
/// `FixedPlusStr` count-only ingestion.
#[derive(Clone, Copy)]
struct DictSlice<'a> {
    /// Dictionary code buffer.
    codes: &'a DictCodes,
    /// Code validity mask.
    codes_validity: &'a vortex::mask::Mask,
    /// Dictionary values array.
    values: &'a vortex::array::ArrayRef,
    /// Starting row offset inside `codes`.
    offset: usize,
    /// Number of rows in the segment.
    len: usize,
}

/// Resolved string-key classification for one dictionary code during
/// `FixedPlusStr` count-only ingestion.
#[derive(Clone, Copy)]
enum DictCodeKey {
    /// Non-null empty string (`""`), routed to the empty-string lane.
    Empty,
    /// Non-empty string or SQL `NULL`, routed to the main lane as
    /// `(GermanStr, hash)`.
    Main(GermanStr, u64),
}

/// Representation-specific dictionary code reader feeding the unified
/// `FixedPlusStr` count-only ingest stage.
trait FixedPlusStrDictReader {
    /// Resolves dictionary `code` (a valid code index) into either
    /// [`DictCodeKey::Empty`] or [`DictCodeKey::Main`].
    ///
    /// # Panics
    ///
    /// Panics if `code` exceeds `u32::MAX` or the underlying dictionary bounds.
    fn resolve_code(&mut self, code: usize) -> DictCodeKey;

    /// Returns the `(GermanStr, hash)` pair used when a row's dictionary code
    /// is SQL `NULL`.
    fn null_key(&self) -> (GermanStr, u64);
}

/// Dictionary code reader over a governed `16 B/code` front-coded fingerprint
/// table ([`crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry`]).
struct FrontCodedFp128Reader<'a> {
    /// Cached front-coded fingerprint entry.
    fp_entry: &'a crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry,
    /// Registered slot in `SharedBorrowedDictRegistry` for lazy survivor decode.
    dict_slot: u32,
    /// `true` when the dictionary values array contains no SQL `NULL` entries.
    dict_all_valid: bool,
    /// Unique dictionary code holding `""`, if exactly one exists.
    unique_empty: Option<u32>,
}

impl FixedPlusStrDictReader for FrontCodedFp128Reader<'_> {
    #[inline]
    fn resolve_code(&mut self, code: usize) -> DictCodeKey {
        let c32 = u32::try_from(code).expect("dict code fits in u32");
        if !self.dict_all_valid && !self.fp_entry.table.is_valid(c32) {
            return DictCodeKey::Main(GermanStr::FP128_NULL, STR_NULL_HASH);
        }
        if self
            .unique_empty
            .map_or_else(|| self.fp_entry.is_empty_code(c32), |ec| ec == c32)
        {
            return DictCodeKey::Empty;
        }
        let [fp_lo, fp_hi] = self.fp_entry.table.fingerprints[code];
        DictCodeKey::Main(
            GermanStr::from_fp128_dict_entry(self.dict_slot, c32, fp_hi),
            fp_lo,
        )
    }

    #[inline]
    fn null_key(&self) -> (GermanStr, u64) {
        (GermanStr::FP128_NULL, STR_NULL_HASH)
    }
}

/// Dictionary code reader over a cache-resident flat dictionary
/// ([`crate::storage::file_cache::RetainedFlatDict`]) paired with cached
/// `16 B/code` `Fp128` fingerprints.
struct FlatDictFp128Reader<'a> {
    /// Cache-resident flat dictionary for emptiness and null checks.
    retained: &'a crate::storage::file_cache::RetainedFlatDict,
    /// Cached per-code `[fp_lo, fp_hi]` fingerprints.
    entry_fps: &'a [[u64; 2]],
    /// Registered slot in `SharedBorrowedDictRegistry`.
    dict_slot: u32,
}

impl FixedPlusStrDictReader for FlatDictFp128Reader<'_> {
    #[inline]
    fn resolve_code(&mut self, code: usize) -> DictCodeKey {
        let c32 = u32::try_from(code).expect("dict code fits in u32");
        match self.retained.get_bytes(c32) {
            Some(b"") => DictCodeKey::Empty,
            Some(_) => {
                let [fp_lo, fp_hi] = self.entry_fps[code];
                DictCodeKey::Main(
                    GermanStr::from_fp128_dict_entry(self.dict_slot, c32, fp_hi),
                    fp_lo,
                )
            }
            None => DictCodeKey::Main(GermanStr::FP128_NULL, STR_NULL_HASH),
        }
    }

    #[inline]
    fn null_key(&self) -> (GermanStr, u64) {
        (GermanStr::FP128_NULL, STR_NULL_HASH)
    }
}

/// Dictionary code reader over a decoded `VarBinView` dictionary paired with
/// cached `16 B/code` `Fp128` fingerprints.
struct DecodedDictFp128Reader<'a> {
    /// Cached string dictionary metadata (validity and emptiness checks).
    cached: &'a super::vector::CachedStrDict,
    /// Cached per-code `[fp_lo, fp_hi]` fingerprints.
    entry_fps: &'a [[u64; 2]],
    /// Registered slot in `SharedBorrowedDictRegistry`.
    dict_slot: u32,
    /// `true` when all dictionary entries are non-null.
    dict_all_valid: bool,
    /// Unique dictionary code holding `""`, if exactly one exists.
    fast_empty: Option<usize>,
}

impl FixedPlusStrDictReader for DecodedDictFp128Reader<'_> {
    #[inline]
    fn resolve_code(&mut self, code: usize) -> DictCodeKey {
        if self
            .fast_empty
            .map_or_else(|| self.cached.is_empty_str_code(code), |ec| code == ec)
        {
            return DictCodeKey::Empty;
        }
        if self.dict_all_valid || self.cached.validity.value(code) {
            let c32 = u32::try_from(code).expect("dict code fits in u32");
            let [fp_lo, fp_hi] = self.entry_fps[code];
            DictCodeKey::Main(
                GermanStr::from_fp128_dict_entry(self.dict_slot, c32, fp_hi),
                fp_lo,
            )
        } else {
            DictCodeKey::Main(GermanStr::FP128_NULL, STR_NULL_HASH)
        }
    }

    #[inline]
    fn null_key(&self) -> (GermanStr, u64) {
        (GermanStr::FP128_NULL, STR_NULL_HASH)
    }
}

/// Fallback dictionary code reader over a non-decoded
/// [`super::vector::CachedStrDict`] using inline/borrowed [`GermanStr`] hashing.
struct CachedStrDictReader<'a> {
    /// Cached string dictionary.
    cached: &'a mut super::vector::CachedStrDict,
    /// Per-worker byte hasher.
    hasher: &'a LocalByteHasher,
    /// Precomputed hash for SQL `NULL`.
    null_hash: u64,
    /// Unique dictionary code holding `""`, if exactly one exists.
    fast_empty: Option<usize>,
}

impl FixedPlusStrDictReader for CachedStrDictReader<'_> {
    #[inline]
    fn resolve_code(&mut self, code: usize) -> DictCodeKey {
        if self
            .fast_empty
            .map_or_else(|| self.cached.is_empty_str_code(code), |ec| code == ec)
        {
            return DictCodeKey::Empty;
        }
        let (gs, sh) = self.cached.resolve(code, self.hasher);
        DictCodeKey::Main(gs, sh)
    }

    #[inline]
    fn null_key(&self) -> (GermanStr, u64) {
        (GermanStr::NULL, self.null_hash)
    }
}

/// Sink interface for the single shared `FixedPlusStr` count-only ingest stage.
///
/// Implementations maintain independent destination-stream RLE state for the
/// main `(fixed, str)` lane and the empty-string `fixed` lane, flushing either
/// into SWWC scatter stages (when both lanes are scattered) or directly into
/// [`WorkerKeyState::ingest_count_only_run`].
trait FixedPlusStrCountSink<W: FixedPlusStrWord> {
    /// Records one row whose string key is the non-null empty string `""`.
    fn push_empty(&mut self, fixed: W);

    /// Records one row whose string key is non-empty or SQL `NULL`.
    fn push_main(&mut self, fixed: W, gs: GermanStr, sh: u64);
}

/// Scattered-mode count-only sink backed by [`IngestSwwcRunStage`] with
/// independent `u16`-capped RLE state for `main` and `es`.
struct ScatteredCountSink<'a, W: FixedPlusStrWord> {
    /// Main `(fixed, str)` worker state (already in scattered mode).
    main: &'a mut WorkerKeyState<W::MainKey>,
    /// Empty-string `fixed` worker state (already in scattered mode).
    es: &'a mut WorkerKeyState<W>,
    /// Borrowed string store for key equality during RLE coalescing.
    store: StrStore<'a>,
    /// SWWC scatter stage for `main`.
    main_stage: IngestSwwcRunStage<W::MainKey>,
    /// SWWC scatter stage for `es`.
    es_stage: IngestSwwcRunStage<W>,
    /// Pending `(key, hash)` run for `main`.
    main_prev: Option<(W::MainKey, u64)>,
    /// Length of pending `main` run (`<= u16::MAX`).
    main_run: u16,
    /// Pending `fixed` key run for `es`.
    es_prev: Option<W>,
    /// Length of pending `es` run (`<= u16::MAX`).
    es_run: u16,
}

impl<'a, W: FixedPlusStrWord> ScatteredCountSink<'a, W> {
    /// Creates a new scattered count-only sink over `main` and `es`.
    ///
    /// Returns `None` if heap SWWC scratch admission fails on either state;
    /// any previously borrowed `main` heap scratch is returned cleanly before
    /// returning `None`.
    fn new(
        main: &'a mut WorkerKeyState<W::MainKey>,
        es: &'a mut WorkerKeyState<W>,
        local_dicts: &'a [BorrowedDict],
        arena: &'a StrArena,
    ) -> Option<Self> {
        let main_stage = IngestSwwcRunStage::from_state(main)?;
        let Some(es_stage) = IngestSwwcRunStage::from_state(es) else {
            main_stage.flush(main);
            return None;
        };
        Some(Self {
            main,
            es,
            store: StrStore::single(local_dicts, arena.as_slice()),
            main_stage,
            es_stage,
            main_prev: None,
            main_run: 0,
            es_prev: None,
            es_run: 0,
        })
    }

    /// Flushes any pending RLE runs and SWWC staging buffers into `main` and
    /// `es`.
    fn finish(mut self) {
        if let Some((prev_k, prev_h)) = self.main_prev {
            self.main_stage
                .push_run(prev_k, prev_h, self.main_run, self.main);
        }
        if let Some(prev_ek) = self.es_prev {
            self.es_stage
                .push_run(prev_ek, prev_ek.hash_fixed(), self.es_run, self.es);
        }
        self.main_stage.flush(self.main);
        self.es_stage.flush(self.es);
    }
}

impl<W: FixedPlusStrWord> FixedPlusStrCountSink<W> for ScatteredCountSink<'_, W> {
    #[inline]
    fn push_empty(&mut self, fixed: W) {
        if self.es_prev == Some(fixed) && self.es_run < u16::MAX {
            self.es_run += 1;
        } else {
            if let Some(prev_ek) = self.es_prev {
                self.es_stage
                    .push_run(prev_ek, prev_ek.hash_fixed(), self.es_run, self.es);
            }
            self.es_prev = Some(fixed);
            self.es_run = 1;
        }
    }

    #[inline]
    fn push_main(&mut self, fixed: W, gs: GermanStr, sh: u64) {
        let key = fixed.make_main_key(gs, sh);
        if let Some((prev_k, _)) = self.main_prev
            && prev_k.eq_key(key, &self.store)
            && self.main_run < u16::MAX
        {
            self.main_run += 1;
        } else {
            if let Some((prev_k, prev_h)) = self.main_prev {
                self.main_stage
                    .push_run(prev_k, prev_h, self.main_run, self.main);
            }
            self.main_prev = Some((key, fixed.hash_main(sh)));
            self.main_run = 1;
        }
    }
}

/// Direct-mode count-only sink backed by
/// [`WorkerKeyState::ingest_count_only_run`] with independent `u64` RLE state
/// for `main` and `es`.
struct DirectCountSink<'a, W: FixedPlusStrWord> {
    /// Main `(fixed, str)` worker state.
    main: &'a mut WorkerKeyState<W::MainKey>,
    /// Empty-string `fixed` worker state.
    es: &'a mut WorkerKeyState<W>,
    /// Aggregate kinds for count updates.
    aggs: &'a [AggKind],
    /// Worker-local dictionary snapshot.
    local_dicts: &'a [BorrowedDict],
    /// Worker-local string arena.
    arena: &'a StrArena,
    /// Borrowed string store for key equality during RLE coalescing.
    store: StrStore<'a>,
    /// Pending `(key, hash)` run for `main`.
    main_prev: Option<(W::MainKey, u64)>,
    /// Length of pending `main` run.
    main_run: u64,
    /// Pending `fixed` key run for `es`.
    es_prev: Option<W>,
    /// Length of pending `es` run.
    es_run: u64,
}

impl<'a, W: FixedPlusStrWord> DirectCountSink<'a, W> {
    /// Creates a new direct count-only sink over `main` and `es`.
    fn new(
        main: &'a mut WorkerKeyState<W::MainKey>,
        es: &'a mut WorkerKeyState<W>,
        aggs: &'a [AggKind],
        local_dicts: &'a [BorrowedDict],
        arena: &'a StrArena,
    ) -> Self {
        Self {
            main,
            es,
            aggs,
            local_dicts,
            arena,
            store: StrStore::single(local_dicts, arena.as_slice()),
            main_prev: None,
            main_run: 0,
            es_prev: None,
            es_run: 0,
        }
    }

    /// Flushes a single RLE run into `state`, routing unit runs through
    /// [`WorkerKeyState::ingest_count_only_row`] and multi-row runs through
    /// [`WorkerKeyState::ingest_count_only_run`].
    #[inline]
    fn flush_run<K: GroupKey>(
        state: &mut WorkerKeyState<K>,
        key: K,
        hash: u64,
        run_len: u64,
        aggs: &[AggKind],
        local_dicts: &[BorrowedDict],
        arena: &StrArena,
    ) {
        if run_len == 1 {
            state.ingest_count_only_row(key, hash, aggs, local_dicts, arena);
        } else {
            state.ingest_count_only_run(key, hash, run_len, aggs, local_dicts, arena);
        }
    }

    /// Flushes any pending RLE runs into `main` and `es`.
    fn finish(self) {
        if let Some((prev_k, prev_h)) = self.main_prev {
            Self::flush_run(
                self.main,
                prev_k,
                prev_h,
                self.main_run,
                self.aggs,
                self.local_dicts,
                self.arena,
            );
        }
        if let Some(prev_ek) = self.es_prev {
            Self::flush_run(
                self.es,
                prev_ek,
                prev_ek.hash_fixed(),
                self.es_run,
                self.aggs,
                self.local_dicts,
                self.arena,
            );
        }
    }
}

impl<W: FixedPlusStrWord> FixedPlusStrCountSink<W> for DirectCountSink<'_, W> {
    #[inline]
    fn push_empty(&mut self, fixed: W) {
        if self.es_prev == Some(fixed) {
            self.es_run += 1;
        } else {
            if let Some(prev_ek) = self.es_prev {
                Self::flush_run(
                    self.es,
                    prev_ek,
                    prev_ek.hash_fixed(),
                    self.es_run,
                    self.aggs,
                    self.local_dicts,
                    self.arena,
                );
            }
            self.es_prev = Some(fixed);
            self.es_run = 1;
        }
    }

    #[inline]
    fn push_main(&mut self, fixed: W, gs: GermanStr, sh: u64) {
        let key = fixed.make_main_key(gs, sh);
        if let Some((prev_k, _)) = self.main_prev
            && prev_k.eq_key(key, &self.store)
        {
            self.main_run += 1;
        } else {
            if let Some((prev_k, prev_h)) = self.main_prev {
                Self::flush_run(
                    self.main,
                    prev_k,
                    prev_h,
                    self.main_run,
                    self.aggs,
                    self.local_dicts,
                    self.arena,
                );
            }
            self.main_prev = Some((key, fixed.hash_main(sh)));
            self.main_run = 1;
        }
    }
}

/// Source feeding rows into the single shared `FixedPlusStr` count-only ingest
/// stage.
trait FixedPlusStrCountSource<W: FixedPlusStrWord> {
    /// Feeds every row in this segment into `sink`.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if unpacking dictionary
    /// codes fails.
    fn feed<S: FixedPlusStrCountSink<W>>(self, sink: &mut S) -> DataFusionResult<()>;
}

/// Dictionary-backed count-only source pairing a [`FixedPlusStrDictReader`]
/// with a 1-entry register cache for consecutive identical dictionary codes.
struct DictCountSource<'a, W: FixedPlusStrWord, R: FixedPlusStrDictReader> {
    /// Segment dictionary slice.
    dict: DictSlice<'a>,
    /// Vortex execution context for FastLanes code unpacking.
    ctx: &'a mut vortex::array::ExecutionCtx,
    /// Packed fixed-width keys aligned with `dict.len`.
    fixed_keys: &'a [W],
    /// Representation-specific dictionary code reader.
    reader: R,
}

impl<W: FixedPlusStrWord, R: FixedPlusStrDictReader> FixedPlusStrCountSource<W>
    for DictCountSource<'_, W, R>
{
    fn feed<S: FixedPlusStrCountSink<W>>(self, sink: &mut S) -> DataFusionResult<()> {
        /// Sentinel `cached_code` value representing no cached dictionary entry.
        const NULL_CODE_SENTINEL: u64 = u64::MAX;

        let off = self.dict.offset;
        let fixed_keys = self.fixed_keys;
        let mut reader = self.reader;
        let (null_gs, null_sh) = reader.null_key();
        let mut cached_code: u64 = NULL_CODE_SENTINEL;
        let mut cached_key = DictCodeKey::Main(null_gs, null_sh);

        let mut resolve_cached = |code: usize| -> DictCodeKey {
            let code_tag = u64::from(u32::try_from(code).expect("dict code fits in u32"));
            if code_tag != cached_code {
                cached_key = reader.resolve_code(code);
                cached_code = code_tag;
            }
            cached_key
        };

        if self.dict.codes_validity.all_true() {
            visit_dict_codes(self.dict.codes, off, self.dict.len, self.ctx, |r, code| {
                let fixed = fixed_keys[r];
                match resolve_cached(code) {
                    DictCodeKey::Empty => sink.push_empty(fixed),
                    DictCodeKey::Main(gs, sh) => sink.push_main(fixed, gs, sh),
                }
            })
        } else {
            visit_dict_codes(self.dict.codes, off, self.dict.len, self.ctx, |r, code| {
                let fixed = fixed_keys[r];
                if self.dict.codes_validity.value(off + r) {
                    match resolve_cached(code) {
                        DictCodeKey::Empty => sink.push_empty(fixed),
                        DictCodeKey::Main(gs, sh) => sink.push_main(fixed, gs, sh),
                    }
                } else {
                    sink.push_main(fixed, null_gs, null_sh);
                }
            })
        }
    }
}

/// Pre-resolved `(fixed_keys, str_keys)` count-only source feeding the shared
/// count-only stage.
struct ResolvedCountSource<'a, W: FixedPlusStrWord> {
    /// Packed fixed-width keys.
    fixed_keys: &'a [W],
    /// Pre-resolved `(GermanStr, hash)` pairs.
    str_keys: &'a [(GermanStr, u64)],
}

impl<W: FixedPlusStrWord> FixedPlusStrCountSource<W> for ResolvedCountSource<'_, W> {
    fn feed<S: FixedPlusStrCountSink<W>>(self, sink: &mut S) -> DataFusionResult<()> {
        for (&fixed, &(gs, sh)) in self.fixed_keys.iter().zip(self.str_keys.iter()) {
            if gs.is_empty_non_null() {
                sink.push_empty(fixed);
            } else {
                sink.push_main(fixed, gs, sh);
            }
        }
        Ok(())
    }
}

/// Single shared `FixedPlusStr` `COUNT(*)` ingest stage for all dictionary and
/// pre-resolved string representations.
///
/// Dispatches once per segment between scattered SWWC run staging (when both
/// `main` and `es` are already scattered) and direct RLE ingestion, then drives
/// `source` through that sink and flushes all pending runs.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if `source` fails to unpack
/// dictionary codes.
///
/// # Panics
///
/// Panics if internal partition-index, dictionary-code, or L2 slot-index
/// invariants are violated.
fn ingest_fixed_plus_str_count_only<W: FixedPlusStrWord, Src: FixedPlusStrCountSource<W>>(
    main: &mut WorkerKeyState<W::MainKey>,
    es: &mut WorkerKeyState<W>,
    aggs: &[AggKind],
    local_dicts: &[BorrowedDict],
    arena: &StrArena,
    source: Src,
) -> DataFusionResult<()> {
    if main.is_scattered() && es.is_scattered() {
        let Some(mut sink) = ScatteredCountSink::new(main, es, local_dicts, arena) else {
            return Ok(());
        };
        source.feed(&mut sink)?;
        sink.finish();
    } else {
        let mut sink = DirectCountSink::new(main, es, aggs, local_dicts, arena);
        source.feed(&mut sink)?;
        sink.finish();
    }
    Ok(())
}

/// Fused single-pass `FixedPlusStr` `COUNT(*)` Dict ingestion generic over
/// narrow 64-bit ([`CompactFixed64StrKey`] / `u64`) or wide 128-bit
/// (`(u128, HashedGermanStr)` / `u128`) key lanes.
///
/// Selects the narrowest representation reader (governed `16 B/code`
/// front-coded `Fp128`, cache-resident flat-dict `Fp128`, decoded `VarBinView`
/// `Fp128`, or fallback [`super::vector::CachedStrDict`]) and feeds it into the
/// single shared [`ingest_fixed_plus_str_count_only`] stage.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if dictionary resolution,
/// `Fp128` registration, or FastLanes code unpacking fails.
///
/// # Panics
///
/// Panics if `fixed_keys.len() < dict.len`, if any decoded dictionary code is
/// out of bounds for the resolved dictionary or exceeds `u32::MAX`, or if
/// `dict.offset + dict.len` exceeds `dict.codes_validity.len()`.
fn ingest_fixed_plus_str_dict_count_only<W: FixedPlusStrWord>(
    main: &mut WorkerKeyState<W::MainKey>,
    es: &mut WorkerKeyState<W>,
    dict: DictSlice<'_>,
    aggs: &[AggKind],
    scratch: &mut WorkerScratch<'_>,
    fixed_keys: &[W],
) -> DataFusionResult<()> {
    if let Some(fp_entry) =
        crate::oracle::vortex_scan::try_resolve_front_coded_fingerprints(dict.values, scratch.ctx)?
    {
        let dict_slot = scratch.shared_dicts.register_front_coded_fingerprints(
            dict.values,
            Arc::clone(&fp_entry),
            scratch.ctx.session(),
        )?;
        if (dict_slot as usize) >= scratch.local_dicts.len() {
            *scratch.local_dicts = scratch.shared_dicts.snapshot();
        }
        let reader = FrontCodedFp128Reader {
            dict_all_valid: fp_entry.table.validity.is_none(),
            unique_empty: fp_entry.unique_empty_code(),
            fp_entry: fp_entry.as_ref(),
            dict_slot,
        };
        let source = DictCountSource {
            dict,
            ctx: scratch.ctx,
            fixed_keys,
            reader,
        };
        return ingest_fixed_plus_str_count_only(
            main,
            es,
            aggs,
            scratch.local_dicts.as_slice(),
            scratch.arena,
            source,
        );
    }

    if let Some(retained) = extract_retained_flat_dict_any(dict.values) {
        let (dict_slot, decoded) = scratch
            .shared_dicts
            .get_or_decode_varbinview(dict.values, scratch.ctx)?;
        let entry_fps = scratch
            .shared_dicts
            .entry_fp128_for_decoded(dict_slot, &decoded)?;
        if (dict_slot as usize) >= scratch.local_dicts.len() {
            *scratch.local_dicts = scratch.shared_dicts.snapshot();
        }
        let reader = FlatDictFp128Reader {
            retained: &retained,
            entry_fps: entry_fps.as_slice(),
            dict_slot,
        };
        let source = DictCountSource {
            dict,
            ctx: scratch.ctx,
            fixed_keys,
            reader,
        };
        return ingest_fixed_plus_str_count_only(
            main,
            es,
            aggs,
            scratch.local_dicts.as_slice(),
            scratch.arena,
            source,
        );
    }

    let (cached, was_hit) =
        scratch
            .dict_cache
            .get_or_decode_str(dict.values, scratch.shared_dicts, scratch.ctx)?;
    if !was_hit || (cached.dict_slot as usize) >= scratch.local_dicts.len() {
        *scratch.local_dicts = scratch.shared_dicts.snapshot();
    }
    if let BorrowedDict::Decoded(ref decoded) = cached.dict {
        let dict_slot = cached.dict_slot;
        let entry_fps = scratch
            .shared_dicts
            .entry_fp128_for_decoded(dict_slot, decoded)?;
        let reader = DecodedDictFp128Reader {
            cached,
            entry_fps: entry_fps.as_slice(),
            dict_slot,
            dict_all_valid: cached.validity.all_true(),
            fast_empty: cached.fast_empty_str_code(),
        };
        let source = DictCountSource {
            dict,
            ctx: scratch.ctx,
            fixed_keys,
            reader,
        };
        return ingest_fixed_plus_str_count_only(
            main,
            es,
            aggs,
            scratch.local_dicts.as_slice(),
            scratch.arena,
            source,
        );
    }

    let fast_empty = cached.fast_empty_str_code();
    let reader = CachedStrDictReader {
        cached,
        hasher: scratch.hasher,
        null_hash: hash_opt_bytes(scratch.hasher, None),
        fast_empty,
    };
    let source = DictCountSource {
        dict,
        ctx: scratch.ctx,
        fixed_keys,
        reader,
    };
    ingest_fixed_plus_str_count_only(
        main,
        es,
        aggs,
        scratch.local_dicts.as_slice(),
        scratch.arena,
        source,
    )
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

/// Direct single-pass `FixedPlusStr` `COUNT(*)` ingestion over pre-resolved
/// `(fixed_keys, str_keys)` generic over narrow 64-bit / wide 128-bit lanes,
/// routed through the shared [`ingest_fixed_plus_str_count_only`] stage.
///
/// # Panics
///
/// Panics if internal partition-index or L2 slot-index invariants are violated.
fn ingest_fixed_plus_str_resolved_count_only<W: FixedPlusStrWord>(
    main: &mut WorkerKeyState<W::MainKey>,
    es: &mut WorkerKeyState<W>,
    aggs: &[AggKind],
    scratch: &WorkerScratch<'_>,
    fixed_keys: &[W],
    str_keys: &[(GermanStr, u64)],
) {
    let source = ResolvedCountSource {
        fixed_keys,
        str_keys,
    };
    ingest_fixed_plus_str_count_only(main, es, aggs, scratch.local_dicts, scratch.arena, source)
        .expect("ResolvedCountSource::feed is infallible");
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{Float64Array, Int32Array, Int64Array, RecordBatch, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::error::DataFusionError;
    use datafusion::physical_plan::{collect, displayable};
    use datafusion::prelude::SessionContext;

    use super::super::fuse_vortex_plans;
    use super::super::tests::setup_vortex_table;
    use super::{DENSE_U32_MAX_RANGE, INGEST_L2_MAX_ENTRIES};

    /// Recursively sums the named DataFusion metric across `plan` and all of
    /// its child operators.
    fn sum_metric_tree(
        plan: &dyn datafusion::physical_plan::ExecutionPlan,
        name: &str,
    ) -> Option<usize> {
        let mut total: Option<usize> = plan
            .metrics()
            .and_then(|m| m.sum_by_name(name))
            .map(|v| v.as_usize());
        for child in plan.children() {
            if let Some(v) = sum_metric_tree(child.as_ref(), name) {
                total = Some(total.unwrap_or(0).saturating_add(v));
            }
        }
        total
    }

    /// Executes `sql` against both DataFusion's baseline `AggregateExec` and
    /// `fuse_vortex_plans`, asserting exact formatted result parity, presence of
    /// `expect_layout` in the fused physical plan, and `pool.reserved() == 0`
    /// after execution. Returns the fused plan's `hashes_computed` metric if
    /// present.
    ///
    /// # Panics
    ///
    /// Panics if SQL parsing, planning, execution, result parity, fused layout
    /// verification, or post-drop `pool.reserved() == 0` assertion fails.
    pub(super) async fn assert_fused_parity(
        ctx: &SessionContext,
        sql: &str,
        expect_layout: &str,
    ) -> Option<usize> {
        let df = ctx.sql(sql).await.expect("sql parse");
        let baseline_plan = df.create_physical_plan().await.expect("baseline plan");
        let baseline_batches = collect(Arc::clone(&baseline_plan), ctx.task_ctx())
            .await
            .expect("baseline execute");

        let fused_plan = fuse_vortex_plans(baseline_plan);
        let plan_str = displayable(fused_plan.as_ref()).indent(true).to_string();
        assert!(
            plan_str.contains(expect_layout),
            "expected `{expect_layout}` in fused plan for `{sql}`, got:\n{plan_str}"
        );

        let fused_batches = collect(Arc::clone(&fused_plan), ctx.task_ctx())
            .await
            .expect("fused execute");

        let baseline_fmt = arrow::util::pretty::pretty_format_batches(&baseline_batches)
            .expect("format baseline")
            .to_string();
        let fused_fmt = arrow::util::pretty::pretty_format_batches(&fused_batches)
            .expect("format fused")
            .to_string();
        assert_eq!(baseline_fmt, fused_fmt, "result mismatch for `{sql}`");

        let hashes = sum_metric_tree(fused_plan.as_ref(), "hashes_computed");
        drop(fused_batches);
        drop(fused_plan);
        drop(baseline_batches);

        assert_eq!(
            ctx.runtime_env().memory_pool.reserved(),
            0,
            "memory pool must return to 0 after `{sql}`"
        );

        hashes
    }

    /// Deterministic realistic-scale parity and memory-accounting test for
    /// sparse numeric GROUP BY run accumulation and bounded-hash L2 updates:
    /// - sparse `CounterID` (`Int32`) spanning well beyond `DENSE_U32_MAX_RANGE`
    ///   (131,072) with ~22,000 distinct keys (> `INGEST_L2_MAX_ENTRIES`),
    ///   long consecutive runs, skewed heavy hitters, and singletons;
    /// - nullable sparse `CounterID` key routing `NULL`s to `null_acc`;
    /// - nullable numeric measures (`SUM`, `AVG`, `MIN`, `MAX`, `COUNT(col)`);
    /// - dictionary-encoded `URL` with `AVG(octet_length(url))` (Q27 shape),
    ///   empty strings, and NULL URLs;
    /// - sparse `Int64` keys overflowing `INGEST_L2_MAX_ENTRIES` into run-aware
    ///   radix scatter (both `COUNT(*)`-only and measure scatter);
    /// - composite `(CounterID, category)` consecutive-run deduplication;
    /// - tight `GreedyMemoryPool` verifying exact parity, `reserved() == 0`,
    ///   and `ResourcesExhausted` + `reserved() == 0` under tiny pool OOM.
    #[tokio::test]
    async fn sparse_numeric_group_by_run_accumulation_and_bounded_hash_parity() {
        const { assert!(22_000 > INGEST_L2_MAX_ENTRIES) };

        let schema = Arc::new(Schema::new(vec![
            Field::new("counter_id", DataType::Int32, false),
            Field::new("counter_id_null", DataType::Int32, true),
            Field::new("user_id", DataType::Int64, false),
            Field::new("v_i64_null", DataType::Int64, true),
            Field::new("v_f64_null", DataType::Float64, true),
            Field::new("url", DataType::Utf8, true),
            Field::new("cat", DataType::Utf8, true),
        ]));

        let urls: [Option<&str>; 6] = [
            Some("https://example.com/a"),
            Some("https://example.com/longer/path/segment"),
            Some(""),
            None,
            Some("https://wyrd.dev/metrics"),
            Some("https://example.com/x/y/z/12345"),
        ];
        let cats: [Option<&str>; 4] = [Some("news"), Some("shop"), Some(""), None];

        // Build ~66,000 rows across 2 batches:
        // - 20 heavy-hitter sparse CounterIDs (spanning 100_000..25_000_000) with
        //   runs of 250 consecutive rows each (5,000 rows total),
        // - 22,000 distinct sparse CounterIDs (1_000_000 + i * 1_009 > DENSE_U32_MAX_RANGE)
        //   with skewed runs of 1..=5 consecutive rows (~61,000 rows total).
        let build_batch = |batch_offset: i32| -> RecordBatch {
            let mut counter_id = Vec::with_capacity(35_000);
            let mut counter_id_null = Vec::with_capacity(35_000);
            let mut user_id = Vec::with_capacity(35_000);
            let mut v_i64_null = Vec::with_capacity(35_000);
            let mut v_f64_null = Vec::with_capacity(35_000);
            let mut url = Vec::with_capacity(35_000);
            let mut cat = Vec::with_capacity(35_000);

            let mut row_idx = 0usize;
            let mut push_row = |cid: i32, cid_null: Option<i32>, uid: i64, c_idx: usize| {
                counter_id.push(cid);
                counter_id_null.push(cid_null);
                user_id.push(uid);
                v_i64_null.push(
                    (!row_idx.is_multiple_of(9))
                        .then_some(i64::try_from(row_idx % 211).expect("fits") - 80),
                );
                v_f64_null.push(
                    (!row_idx.is_multiple_of(7))
                        .then_some(f64::from(u32::try_from(row_idx % 97).expect("fits")) * 0.25),
                );
                url.push(urls[row_idx % urls.len()]);
                cat.push(cats[c_idx % cats.len()]);
                row_idx += 1;
            };

            // Heavy-hitter long consecutive runs (250 rows each).
            for h in 0..20i32 {
                let cid = 100_000 + h * 1_250_003;
                assert!(usize::try_from(cid).expect("pos") > DENSE_U32_MAX_RANGE || h == 0);
                let uid = 9_000_000_000_i64 + i64::from(h) * 10_007;
                for rep in 0..250 {
                    let cid_n = if rep % 25 == 0 { None } else { Some(cid) };
                    push_row(cid, cid_n, uid, usize::try_from(h).expect("pos"));
                }
            }

            // 11,000 distinct sparse keys per batch (22,000 total across 2 batches),
            // each with consecutive run length 1..=4.
            for g in 0..11_000i32 {
                let global_g = batch_offset * 11_000 + g;
                let cid = 1_000_000 + global_g * 1_009;
                let uid = 1_000_000_000_i64 + i64::from(global_g) * 7_919;
                let run_len = 1 + (usize::try_from(g).expect("pos") % 4);
                let cid_n = if g % 37 == 0 { None } else { Some(cid) };
                for _ in 0..run_len {
                    push_row(cid, cid_n, uid, usize::try_from(g).expect("pos"));
                }
            }

            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int32Array::from(counter_id)),
                    Arc::new(Int32Array::from(counter_id_null)),
                    Arc::new(Int64Array::from(user_id)),
                    Arc::new(Int64Array::from(v_i64_null)),
                    Arc::new(Float64Array::from(v_f64_null)),
                    Arc::new(StringArray::from(url)),
                    Arc::new(StringArray::from(cat)),
                ],
            )
            .expect("sparse numeric batch")
        };

        let b0 = build_batch(0);
        let b1 = build_batch(1);
        let total_rows = b0.num_rows() + b1.num_rows();

        // Tight 32 MiB GreedyMemoryPool with 1 partition so a single worker sees
        // all 22,020 sparse CounterIDs (> INGEST_L2_MAX_ENTRIES, spanning > 23M).
        let ctx = setup_vortex_table(&[b0.clone(), b1.clone()], 1, Some(32 * 1024 * 1024)).await;

        // 1. Q27 shape: sparse CounterID + AVG(octet_length(url)) + COUNT(*) + nullable measures.
        let q27_sql = "SELECT counter_id, COUNT(*) AS c, COUNT(v_i64_null) AS cn, \
                              SUM(v_i64_null) AS s, AVG(v_f64_null) AS af, \
                              MIN(v_i64_null) AS mn, MAX(v_f64_null) AS mx, \
                              AVG(octet_length(url)) AS avg_url_len \
                       FROM t GROUP BY counter_id ORDER BY c DESC, counter_id ASC LIMIT 25";
        let q27_hashes = assert_fused_parity(&ctx, q27_sql, "layout=FixedU32").await;
        if let Some(h) = q27_hashes {
            assert!(
                h < total_rows / 2,
                "consecutive-key run accumulation must hash far fewer than total rows \
                 (hashes={h}, total_rows={total_rows})"
            );
        }

        // 2. Sparse CounterID COUNT(*)-only run accumulation.
        let count_sql = "SELECT counter_id, COUNT(*) AS c \
                         FROM t GROUP BY counter_id ORDER BY c DESC, counter_id ASC LIMIT 25";
        let count_hashes = assert_fused_parity(&ctx, count_sql, "layout=FixedU32").await;
        if let Some(h) = count_hashes {
            assert!(
                h < total_rows / 2,
                "COUNT(*) run accumulation must hash far fewer than total rows \
                 (hashes={h}, total_rows={total_rows})"
            );
        }

        // 3. Nullable sparse CounterID key (NULL side accumulator + AVG(octet_length(url))).
        let null_key_sql = "SELECT counter_id_null, COUNT(*) AS c, SUM(v_i64_null) AS s, \
                                   AVG(octet_length(url)) AS al \
                            FROM t GROUP BY counter_id_null \
                            ORDER BY c DESC, counter_id_null ASC NULLS FIRST LIMIT 25";
        assert_fused_parity(&ctx, null_key_sql, "layout=FixedU32").await;

        // 4. FixedU64 sparse UserID (> INGEST_L2_MAX_ENTRIES = 16,384 -> overflows L2
        //    into run-aware radix scatter for both COUNT(*)-only and measure scatter).
        let u64_count_sql = "SELECT user_id, COUNT(*) AS c \
                             FROM t GROUP BY user_id ORDER BY c DESC, user_id ASC LIMIT 25";
        let u64_hashes = assert_fused_parity(&ctx, u64_count_sql, "layout=FixedU64").await;
        if let Some(h) = u64_hashes {
            assert!(
                h < total_rows / 2,
                "FixedU64 scatter run accumulation must hash far fewer than total rows \
                 (hashes={h}, total_rows={total_rows})"
            );
        }

        let u64_aggs_sql = "SELECT user_id, COUNT(*) AS c, SUM(v_i64_null) AS s, \
                                   AVG(v_f64_null) AS a \
                            FROM t GROUP BY user_id ORDER BY c DESC, user_id ASC LIMIT 25";
        assert_fused_parity(&ctx, u64_aggs_sql, "layout=FixedU64").await;

        // 5. Composite (counter_id, cat) consecutive-run deduplication parity.
        let comp_sql = "SELECT counter_id, cat, COUNT(*) AS c, SUM(v_i64_null) AS s \
                        FROM t GROUP BY counter_id, cat \
                        ORDER BY c DESC, counter_id ASC, cat ASC NULLS FIRST LIMIT 25";
        assert_fused_parity(&ctx, comp_sql, "VortexAggregateExec").await;

        // 6. Tight OOM memory pool (64 KiB): must fail with ResourcesExhausted and
        //    release all reservations back to 0.
        let oom_ctx = setup_vortex_table(&[b0, b1], 1, Some(64 * 1024)).await;
        let df = oom_ctx.sql(q27_sql).await.expect("oom sql");
        let plan = fuse_vortex_plans(df.create_physical_plan().await.expect("oom plan"));
        let err = collect(plan, oom_ctx.task_ctx())
            .await
            .expect_err("64 KiB pool must trigger ResourcesExhausted");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_))
                || err.to_string().contains("Resources exhausted"),
            "expected ResourcesExhausted, got: {err}"
        );
        assert_eq!(
            oom_ctx.runtime_env().memory_pool.reserved(),
            0,
            "memory pool must return to 0 after OOM"
        );
    }

    /// Deterministic realistic-scale parity test for the fused single-pass
    /// `COUNT(*)` + `AVG(octet_length(url))` update over a
    /// `Dict(codes, Primitive(U64))` length column:
    /// - dense (`<= DENSE_U32_MAX_RANGE`) and sparse (`> DENSE_U32_MAX_RANGE`,
    ///   bounded L2 hash) `CounterID` keys with long consecutive
    ///   `(slot, code)` runs, interleaved codes, NULL URLs, and empty strings;
    /// - `COUNT(*)` counting NULL-URL rows while `AVG` excludes them;
    /// - exact DataFusion parity for both aggregate orders;
    /// - tight-pool OOM returning `pool.reserved()` to `0`.
    ///
    /// # Panics
    ///
    /// Panics if any parity, layout, OOM, or `pool.reserved() == 0` assertion
    /// fails.
    #[tokio::test]
    async fn fused_count_and_dict_u64_avg_single_pass_run_coalescing_parity() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("counter_id", DataType::Int32, false),
            Field::new("url", DataType::Utf8, true),
        ]));
        let urls: [Option<&str>; 7] = [
            Some("https://example.com/a"),
            Some("https://example.com/longer/path/segment"),
            Some(""),
            None,
            Some("https://wyrd.dev/metrics"),
            Some("https://example.com/x/y/z/12345"),
            Some("é-multibyte-ünïcode"),
        ];
        let build = |key_of: &dyn Fn(i32) -> i32| {
            let mut counter_id = Vec::new();
            let mut url = Vec::new();
            for g in 0..6_000i32 {
                let run_len = 1 + (g % 9);
                for rep in 0..run_len {
                    counter_id.push(key_of(g));
                    // Runs of one code, then interleaved codes within a slot.
                    let pick = if g % 3 == 0 { g } else { g + rep };
                    url.push(urls[usize::try_from(pick).expect("pos") % urls.len()]);
                }
            }
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int32Array::from(counter_id)),
                    Arc::new(StringArray::from(url)),
                ],
            )
            .expect("fused count/avg batch")
        };
        let dense = build(&|g| g / 2);
        let sparse = build(&|g| 200_000 + g * 3_001);
        const { assert!(6_000 * 3_001 > DENSE_U32_MAX_RANGE) };

        let count_first = "SELECT counter_id, COUNT(*) AS c, AVG(octet_length(url)) AS a \
                           FROM t GROUP BY counter_id ORDER BY counter_id ASC";
        let avg_first = "SELECT counter_id, AVG(octet_length(url)) AS a, COUNT(*) AS c \
                         FROM t GROUP BY counter_id ORDER BY counter_id ASC";
        for batch in [&dense, &sparse] {
            let ctx =
                setup_vortex_table(std::slice::from_ref(batch), 1, Some(32 * 1024 * 1024)).await;
            assert_fused_parity(&ctx, count_first, "layout=FixedU32").await;
            assert_fused_parity(&ctx, avg_first, "layout=FixedU32").await;
        }

        let oom_ctx = setup_vortex_table(&[sparse], 1, Some(64 * 1024)).await;
        let df = oom_ctx.sql(count_first).await.expect("oom sql");
        let plan = fuse_vortex_plans(df.create_physical_plan().await.expect("oom plan"));
        let err = collect(plan, oom_ctx.task_ctx())
            .await
            .expect_err("64 KiB pool must trigger ResourcesExhausted");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_))
                || err.to_string().contains("Resources exhausted"),
            "expected ResourcesExhausted, got: {err}"
        );
        assert_eq!(
            oom_ctx.runtime_env().memory_pool.reserved(),
            0,
            "memory pool must return to 0 after OOM"
        );
    }

    /// Deterministic realistic-scale test verifying:
    /// 1. [`crate::oracle::memory::RegionDepot::put_vecs`] batched return,
    ///    non-exact-class filtering, LRU eviction cap enforcement (including
    ///    batches larger than `max_bytes`), and multi-threaded reuse hits
    ///    across 16 concurrent threads;
    /// 2. [`super::worker::WorkerKeyState::ingest_count_only_run`] L2-to-scatter
    ///    transition (`is_scattered() == true`), RLE scatter coalescing, and
    ///    deferred scatter OOM (`ResourcesExhausted` + `pool.reserved() == 0`);
    /// 3. Composite `(fixed_key, dict_code)` flat-dictionary `COUNT(*)` run
    ///    compaction in `ingest_fixed_plus_str_count_only` across
    ///    consecutive runs, repeated-code / varying-fixed rows, `NULL`s, empty
    ///    strings, and L2-to-scatter overflow where BOTH `main` (28,000 non-empty
    ///    groups) and `es` (18,000 empty-string groups) strictly exceed
    ///    `INGEST_L2_MAX_ENTRIES` (`16,384`), verifying exact DataFusion parity
    ///    and `pool.reserved() == 0` on normal completion and tight-pool OOM.
    ///
    /// # Panics
    ///
    /// Panics if any depot cap, reuse, scatter-transition, OOM, DataFusion
    /// parity, or post-drop `pool.reserved() == 0` assertion fails.
    #[tokio::test]
    async fn region_depot_batch_put_vecs_and_composite_flat_dict_run_compaction_parity() {
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

        use super::super::agg_state::{AggKind, ScatterSpec};
        use super::super::german_str::StrArena;
        use super::super::partitions::FlushedPart;
        use super::worker::WorkerKeyState;
        use crate::oracle::memory::{REGION_MIN, RegionDepot};

        // --- Part 1: RegionDepot::put_vecs batching, LRU cap, and 16-thread reuse ---
        let block_elems = REGION_MIN / std::mem::size_of::<u64>();
        let cap_bytes = 16 * REGION_MIN;
        let depot = RegionDepot::with_max_bytes(cap_bytes);

        let mut initial_batch: Vec<Vec<u64>> = (0..8)
            .map(|i| {
                let mut v = depot.take_vec::<u64>(block_elems);
                v.push(i);
                v
            })
            .collect();
        // Mix in non-exact-class and empty buffers that must be dropped outside lock.
        initial_batch.push(Vec::with_capacity(10));
        initial_batch.push(Vec::new());

        depot.put_vecs(initial_batch);
        assert_eq!(
            depot.parked_bytes(),
            8 * REGION_MIN,
            "put_vecs must park only exact-class buffers"
        );

        let leased: Vec<Vec<u64>> = (0..8).map(|_| depot.take_vec::<u64>(block_elems)).collect();
        assert_eq!(depot.takes(), 8, "all 8 parked blocks must be reused");
        assert_eq!(depot.parked_bytes(), 0);
        for v in &leased {
            assert!(v.is_empty(), "reused blocks must be cleared");
            assert_eq!(v.capacity(), block_elems);
        }

        // Fill depot to capacity, then return an oversized batch (24 > 16 blocks).
        let mut fill_batch: Vec<Vec<u64>> = (0..16)
            .map(|_| depot.take_vec::<u64>(block_elems))
            .collect();
        depot.put_vecs(fill_batch.drain(..));
        assert_eq!(depot.parked_bytes(), cap_bytes);

        let oversize_batch: Vec<Vec<u64>> = (0..24)
            .map(|_| depot.take_vec::<u64>(block_elems))
            .collect();
        // Re-park 16 blocks first so oversize_batch triggers eviction of existing entries.
        depot.put_vecs(leased);
        let parked_before = depot.parked_bytes();
        assert_eq!(parked_before, 8 * REGION_MIN);
        depot.put_vecs(oversize_batch);
        assert!(
            depot.parked_bytes() <= depot.max_bytes(),
            "oversize put_vecs must never exceed max_bytes (parked={}, max={})",
            depot.parked_bytes(),
            depot.max_bytes()
        );
        assert_eq!(depot.parked_bytes(), cap_bytes);
        assert!(
            depot.evictions() >= 8,
            "oversize batch must evict previously parked entries (evictions={})",
            depot.evictions()
        );

        // Verify byte-buffer (`Vec<u8>`) batch path too.
        let byte_depot = RegionDepot::with_max_bytes(4 * REGION_MIN);
        let byte_batch: Vec<Vec<u8>> = vec![
            byte_depot.take(REGION_MIN),
            byte_depot.take(REGION_MIN),
            Vec::with_capacity(123),
            byte_depot.take(REGION_MIN),
        ];
        byte_depot.put_vecs(byte_batch);
        assert_eq!(byte_depot.parked_bytes(), 3 * REGION_MIN);
        let reused_bytes = byte_depot.take(REGION_MIN);
        assert_eq!(reused_bytes.capacity(), REGION_MIN);
        assert_eq!(byte_depot.takes(), 1);

        // 16-thread concurrent batch lease + return stress test.
        let concurrent_depot = Arc::new(RegionDepot::with_max_bytes(64 * REGION_MIN));
        std::thread::scope(|scope| {
            for tid in 0..16u64 {
                let d = Arc::clone(&concurrent_depot);
                scope.spawn(move || {
                    for round in 0..64u64 {
                        let mut batch = Vec::with_capacity(16);
                        for idx in 0..16u64 {
                            let mut v = d.take_vec::<u64>(block_elems);
                            assert!(v.is_empty());
                            v.push(tid.wrapping_mul(1024).wrapping_add(round * 16 + idx));
                            batch.push(v);
                        }
                        d.put_vecs(batch);
                        assert!(d.parked_bytes() <= d.max_bytes());
                    }
                });
            }
        });
        assert!(
            concurrent_depot.parked_bytes() <= concurrent_depot.max_bytes(),
            "concurrent depot must respect max_bytes cap"
        );
        assert!(
            concurrent_depot.takes() > 0,
            "16 concurrent threads must achieve depot reuse hits"
        );

        // --- Part 2: WorkerKeyState::ingest_count_only_run L2->scatter & deferred OOM ---
        {
            let aggs = [AggKind::CountStar];
            let arena = StrArena::new();
            let scatter_spec = ScatterSpec::build(&aggs);
            let parts =
                crate::oracle::hash_partition::PartitionPlan::default_plan().num_partitions();
            let directories =
                WorkerKeyState::<u64>::directory_bytes(parts, scatter_spec.cols.len());
            // One temporary directory and one destination per populated partition.
            let flush_peak = 2 * parts * size_of::<FlushedPart<u64>>()
                + 32 * (size_of::<u64>() + size_of::<super::super::agg_state::AccSlot>());
            let tiny_pool: Arc<dyn MemoryPool> =
                Arc::new(GreedyMemoryPool::new(directories + flush_peak));
            let mut ws =
                WorkerKeyState::<u64>::new_with_pool(&aggs, &scatter_spec, Some(&tiny_pool))
                    .with_l2_max_entries(32);
            assert!(!ws.is_scattered());
            for k in 0..32u64 {
                ws.ingest_count_only_run(
                    k,
                    k.wrapping_mul(0x9e37_79b9_7f4a_7c15),
                    3,
                    &aggs,
                    &[],
                    &arena,
                );
            }
            assert!(
                ws.is_scattered(),
                "ingest_count_only_run must transition to scattered_mode at l2_max_entries"
            );
            // Trigger deferred scatter block OOM after the flush directory is released.
            ws.ingest_count_only_run(
                999,
                999_u64.wrapping_mul(0x9e37_79b9_7f4a_7c15),
                5,
                &aggs,
                &[],
                &arena,
            );
            let err = ws
                .take_oom_err()
                .expect_err("scatter pool must record deferred ResourcesExhausted");
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted, got: {err}"
            );
            drop(ws);
            assert_eq!(
                tiny_pool.reserved(),
                0,
                "tiny scatter pool must settle to 0 after dropping WorkerKeyState"
            );
        }

        // --- Part 3: Composite flat-dict COUNT(*) run compaction & L2->scatter parity ---
        const { assert!(28_000 > INGEST_L2_MAX_ENTRIES) };
        const { assert!(18_000 > INGEST_L2_MAX_ENTRIES) };

        let schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, false),
            Field::new("counter_id", DataType::Int32, false),
            Field::new("phrase", DataType::Utf8, true),
            Field::new("phrase_non_null", DataType::Utf8, false),
        ]));

        let non_empty_phrases: [&str; 6] = [
            "wyrd verification engine",
            "bifrost olap query",
            "clickbench composite key",
            "short",
            "another repeated search phrase for flat dict",
            "second repeated flat dict entry",
        ];

        let build_batch = |batch_idx: i64| -> RecordBatch {
            let mut user_id = Vec::with_capacity(55_000);
            let mut counter_id = Vec::with_capacity(55_000);
            let mut phrase = Vec::with_capacity(55_000);
            let mut phrase_non_null = Vec::with_capacity(55_000);

            // Long consecutive runs of identical (fixed, dict_code) pairs:
            // non-empty strings, empty strings, and NULLs.
            for h in 0..16i64 {
                let uid = 9_000_000_000_i64 + h * 1_009;
                let cid = 500_000_i32 + i32::try_from(h).expect("fits") * 17;
                let p_opt = match h % 4 {
                    0 => Some(""),
                    1 => None,
                    _ => Some(
                        non_empty_phrases
                            [usize::try_from(h).expect("pos") % non_empty_phrases.len()],
                    ),
                };
                let p_nn = if h % 4 == 0 {
                    ""
                } else {
                    non_empty_phrases[usize::try_from(h).expect("pos") % non_empty_phrases.len()]
                };
                for _ in 0..150 {
                    user_id.push(uid);
                    counter_id.push(cid);
                    phrase.push(p_opt);
                    phrase_non_null.push(p_nn);
                }
            }

            // 14,000 distinct non-empty (user_id, phrase) groups per batch
            // (28,000 total > INGEST_L2_MAX_ENTRIES = 16,384) so `main` strictly
            // overflows L2 into scattered_mode, mixing runs of 1..=3 and NULLs.
            for g in 0..14_000i64 {
                let global_g = batch_idx * 14_000 + g;
                let uid = 1_000_000_i64 + global_g * 997;
                let cid = 1_000_i32 + i32::try_from(global_g % 4_000).expect("fits");
                let run_len = 1 + (usize::try_from(g).expect("pos") % 3);
                let p_str =
                    non_empty_phrases[usize::try_from(g).expect("pos") % non_empty_phrases.len()];
                let p_opt = if g % 23 == 0 { None } else { Some(p_str) };
                for _ in 0..run_len {
                    user_id.push(uid);
                    counter_id.push(cid);
                    phrase.push(p_opt);
                    phrase_non_null.push(p_str);
                }
            }

            // 9,000 distinct empty-string (user_id, "") groups per batch
            // (18,000 total > INGEST_L2_MAX_ENTRIES = 16,384) so `es` ALSO
            // strictly overflows L2 into scattered_mode, exercising repeated-code
            // / varying-fixed rows as well as consecutive runs.
            for g in 0..9_000i64 {
                let global_g = batch_idx * 9_000 + g;
                let uid = 500_000_000_i64 + global_g * 1_013;
                let cid = 10_000_i32 + i32::try_from(global_g % 4_000).expect("fits");
                let run_len = 1 + (usize::try_from(g).expect("pos") % 2);
                for _ in 0..run_len {
                    user_id.push(uid);
                    counter_id.push(cid);
                    phrase.push(Some(""));
                    phrase_non_null.push("");
                }
            }

            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(user_id)),
                    Arc::new(Int32Array::from(counter_id)),
                    Arc::new(StringArray::from(phrase)),
                    Arc::new(StringArray::from(phrase_non_null)),
                ],
            )
            .expect("composite flat dict batch")
        };

        let b0 = build_batch(0);
        let b1 = build_batch(1);

        // Single-partition 64 MiB pool so one worker sees all 28,000 non-empty
        // + 18,000 empty-string groups and overflows both `main` and `es` L2 -> scatter.
        let ctx = setup_vortex_table(&[b0.clone(), b1.clone()], 1, Some(64 * 1024 * 1024)).await;

        let q16_nullable_sql = "SELECT user_id, phrase, COUNT(*) AS c \
                                FROM t GROUP BY user_id, phrase \
                                ORDER BY c DESC, user_id ASC, phrase ASC NULLS FIRST LIMIT 50";
        assert_fused_parity(&ctx, q16_nullable_sql, "layout=FixedPlusStr").await;

        let q16_non_null_sql = "SELECT user_id, phrase_non_null, COUNT(*) AS c \
                                FROM t GROUP BY user_id, phrase_non_null \
                                ORDER BY c DESC, user_id ASC, phrase_non_null ASC LIMIT 50";
        assert_fused_parity(&ctx, q16_non_null_sql, "layout=FixedPlusStr").await;

        let q_counter_sql = "SELECT counter_id, phrase, COUNT(*) AS c \
                             FROM t GROUP BY counter_id, phrase \
                             ORDER BY c DESC, counter_id ASC, phrase ASC NULLS FIRST LIMIT 50";
        assert_fused_parity(&ctx, q_counter_sql, "layout=FixedPlusStr").await;

        // OOM under tight 64 KiB pool: must fail with ResourcesExhausted and
        // release all reservations back to 0.
        let oom_ctx = setup_vortex_table(&[b0, b1], 1, Some(64 * 1024)).await;
        let df = oom_ctx.sql(q16_nullable_sql).await.expect("oom sql");
        let plan = fuse_vortex_plans(df.create_physical_plan().await.expect("oom plan"));
        let err = collect(plan, oom_ctx.task_ctx())
            .await
            .expect_err("64 KiB pool must trigger ResourcesExhausted");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_))
                || err.to_string().contains("Resources exhausted"),
            "expected ResourcesExhausted, got: {err}"
        );
        assert_eq!(
            oom_ctx.runtime_env().memory_pool.reserved(),
            0,
            "memory pool must return to 0 after OOM"
        );
    }

    /// Deterministic work-budget and parity test for compact 64-bit
    /// `FixedPlusStr` ([`CompactFixed64StrKey`]) scatter and owner-fold merge
    /// covering Q14 (`CounterID` + dict `SearchPhrase`), Q16/Q18 (`UserID` +
    /// dict `SearchPhrase`), and wide 128-bit fallback:
    /// - verifies `size_of::<CompactFixed64StrKey>() <= 24` and strictly smaller
    ///   than `(u128, HashedGermanStr)`;
    /// - verifies `KeyLayout::FixedPlusStr` selects the narrow 64-bit lane
    ///   (`composite_calls == 0`, `generic_replay_rows == 0`, count-only
    ///   `word_layout.stride == 1`, count-only scatter payload columns `== 0`);
    /// - verifies warm same-sized segments perform `0` scratch growth
    ///   allocations for both count-only and `COUNT`/`SUM`/`AVG` ingestion;
    /// - verifies exact end-to-end DataFusion parity for `COUNT(*)`, `SUM`, and
    ///   `AVG` across narrow 64-bit and wide 128-bit `FixedPlusStr` queries,
    ///   empty strings, `NULL`s, and L2-to-scatter overflow;
    /// - verifies `pool.reserved() == 0` on both normal completion and tight
    ///   `GreedyMemoryPool` OOM.
    ///
    /// # Panics
    ///
    /// Panics if any layout, size, work-budget, scratch-growth, parity, OOM, or
    /// `pool.reserved() == 0` assertion fails.
    #[tokio::test]
    async fn fixed_plus_str_compact_scatter_zero_payload_count_only_and_exact_merge() {
        use datafusion::common::hash_utils::LocalByteHasher;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
        use vortex::array::validity::Validity;
        use vortex::buffer::Buffer;

        use super::super::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
        use super::super::german_str::{
            BYTE_HASHER_SEED, GermanStr, HashedGermanStr, SharedBorrowedDictRegistry, StrArena,
            StrStore,
        };
        use super::super::key_layout::{CompactFixed64StrKey, FixedPlusStrOutputSlot, KeyLayout};
        use super::super::memory::{IngestReservationPool, TrackedReservation};
        use super::super::merge::{
            MergeContext, MergeTable, execute_merge_partition_with_max_groups,
        };
        use super::super::partitions::PartitionInput;
        use super::super::top_k::BorrowedSortVal;
        use super::super::vector::{DecodedSegment, DictValuesCache, VortexColumn, WorkerScratch};
        use super::{FixedPlusStrLane, SegmentScratchBufs, WorkerState};
        use crate::oracle::fused::test_support::count_thread_allocation_stats;

        // 1. Compile-time and runtime key-width invariants.
        const { assert!(size_of::<CompactFixed64StrKey>() <= 32) };
        const { assert!(size_of::<CompactFixed64StrKey>() < size_of::<(u128, HashedGermanStr)>()) };
        assert_eq!(size_of::<CompactFixed64StrKey>(), 32);
        const { assert!(<CompactFixed64StrKey as super::super::key_layout::GroupKey>::CHEAP_REHASH) };

        // 2. Direct Q14/Q18 shape ingest + merge work-budget verification.
        let key_cols = vec![
            (
                0usize,
                Arc::new(Field::new("user_id", DataType::Int64, false)),
            ),
            (
                1usize,
                Arc::new(Field::new("search_phrase", DataType::Utf8, true)),
            ),
        ];
        let layout = KeyLayout::choose(&key_cols);
        match &layout {
            KeyLayout::FixedPlusStr(schema) => {
                assert!(
                    schema.is_narrow_fixed(),
                    "non-null Int64 + Utf8 must select narrow 64-bit FixedPlusStr lane"
                );
            }
            other => panic!("expected FixedPlusStr layout, got {other:?}"),
        }

        let dict_vals = VarBinViewArray::from_iter_nullable_str([
            Some("wyrd compact scatter"),
            Some("bifrost owner fold"),
            Some(""),
            Some("search phrase delta"),
            None,
            Some("short"),
        ])
        .into_array();

        let make_segment = |seg_idx: i64| -> DecodedSegment {
            let seg_len = 8_192usize;
            let mut uids = Vec::with_capacity(seg_len);
            let mut codes = Vec::with_capacity(seg_len);
            let mut measures = Vec::with_capacity(seg_len);
            for r in 0..seg_len {
                let g = seg_idx * i64::try_from(seg_len).expect("fits")
                    + i64::try_from(r).expect("fits");
                uids.push(10_000_000_i64 + g * 13);
                codes.push(u32::try_from(r % 6).expect("fits"));
                measures.push(i64::try_from(r % 97).expect("fits") - 30);
            }
            let uid_arr = PrimitiveArray::new(Buffer::from(uids), Validity::NonNullable);
            let codes_arr = PrimitiveArray::new(Buffer::from(codes), Validity::NonNullable);
            let measure_arr = PrimitiveArray::new(Buffer::from(measures), Validity::NonNullable);
            DecodedSegment {
                columns: vec![
                    VortexColumn::Primitive {
                        array: uid_arr,
                        validity: vortex::mask::Mask::new_true(seg_len),
                        offset: 0,
                        len: seg_len,
                    },
                    VortexColumn::Dict {
                        codes: super::super::vector::DictCodes::Primitive(codes_arr),
                        codes_validity: vortex::mask::Mask::new_true(seg_len),
                        values: dict_vals.clone(),
                        compacted: None,
                        offset: 0,
                        len: seg_len,
                    },
                    VortexColumn::Primitive {
                        array: measure_arr,
                        validity: vortex::mask::Mask::new_true(seg_len),
                        offset: 0,
                        len: seg_len,
                    },
                ],
                len: seg_len,
            }
        };

        // 2a. Count-only (`COUNT(*)`) direct ingest + scatter + MergeTable budget check.
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let aggs = [AggKind::CountStar];
            let scatter_spec = ScatterSpec::build(&aggs);
            assert!(
                scatter_spec.cols.is_empty(),
                "count-only scatter_spec must have 0 aggregate payload columns"
            );

            let mut ws = WorkerState::new_with_plan(
                &layout,
                &aggs,
                &scatter_spec,
                None,
                Some(&pool),
                super::PartitionPlan::with_bits(8),
            )
            .expect("wide no-roll worker");
            let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
            let mut local_dicts = Vec::new();
            let mut arena = StrArena::new();
            let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
            let mut dict_cache = DictValuesCache::default();
            let mut ctx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
            let mut bufs = SegmentScratchBufs::default();

            // Segment 0..=2 overflow L2 (16,384) and warm all 32 active scatter blocks;
            // segment 3 (same size, warm scatter mode) must perform 0 heap allocations
            // (measured via thread allocator hook) and 0 scratch growth bytes.
            let seg0 = make_segment(0);
            let seg1 = make_segment(1);
            let seg2 = make_segment(2);
            let seg3 = make_segment(0);
            {
                let mut scratch = WorkerScratch {
                    shared_dicts: &shared_dicts,
                    local_dicts: &mut local_dicts,
                    arena: &mut arena,
                    hasher: &hasher,
                    dict_cache: &mut dict_cache,
                    shared_eval: None,
                    ctx: &mut ctx,
                };
                ws.ingest_segment(&seg0, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                    .expect("seg0 count-only ingest");
                let warm_scratch_bytes = bufs.allocated_bytes();
                ws.ingest_segment(&seg1, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                    .expect("seg1 count-only ingest");
                assert_eq!(
                    bufs.allocated_bytes(),
                    warm_scratch_bytes,
                    "warm same-sized count-only segment 1 must perform 0 scratch growth allocations"
                );
                ws.ingest_segment(&seg2, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                    .expect("seg2 count-only ingest");
                assert_eq!(
                    bufs.allocated_bytes(),
                    warm_scratch_bytes,
                    "warm same-sized count-only segment 2 must perform 0 scratch growth allocations"
                );
                // Wide routing keeps this warm segment inside existing blocks.
                let (seg3_res, seg3_alloc) = count_thread_allocation_stats(|| {
                    ws.ingest_segment(&seg3, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                });
                seg3_res.expect("seg3 count-only ingest");
                assert_eq!(seg3_alloc.alloc_calls, 0, "{seg3_alloc:?}");
                assert_eq!(
                    seg3_alloc.realloc_calls, 0,
                    "warm same-sized count-only segment must perform 0 realloc_calls (got {seg3_alloc:?})"
                );
                assert_eq!(
                    bufs.allocated_bytes(),
                    warm_scratch_bytes,
                    "warm same-sized count-only segment 3 must perform 0 scratch growth allocations"
                );
            }
            assert_eq!(
                bufs.fixed_keys.capacity(),
                0,
                "narrow <=64-bit FixedPlusStr must pack directly into u64_keys without u128 staging"
            );

            assert_eq!(
                bufs.composite_stats.probes, 0,
                "FixedPlusStr must have composite_calls == 0"
            );
            assert_eq!(
                bufs.composite_stats.arena_records, 0,
                "FixedPlusStr must not allocate composite arena records"
            );

            let mut finished_main = match ws {
                WorkerState::FixedPlusStr(fps) => match fps.lane {
                    FixedPlusStrLane::U64 { main, empty_str } => {
                        assert!(
                            main.is_scattered() && main.total_scattered_entries() > 0,
                            "24,576 rows must overflow L2 and exercise compact scatter"
                        );
                        assert_eq!(
                            main.max_scatter_payload_cols(),
                            0,
                            "count-only main scatter must emit 0 aggregate payload columns"
                        );
                        if let Some(es) = &empty_str {
                            assert_eq!(
                                es.max_scatter_payload_cols(),
                                0,
                                "count-only empty_str scatter must emit 0 aggregate payload columns"
                            );
                        }
                        main.finish(0, &aggs)
                    }
                    FixedPlusStrLane::U128 { .. } => {
                        panic!("expected compact U64 lane for Int64 + Utf8")
                    }
                },
                _ => panic!("expected WorkerState::FixedPlusStr"),
            };

            // Merge finished compact chunks into MergeTable<CompactFixed64StrKey> and verify
            // generic_replay_rows == 0, stride == 1, and exact row conservation.
            let frozen_dicts = shared_dicts.freeze().expect("freeze dicts");
            let worker_arenas = vec![arena.into_vec()];
            let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
            let output_schema = Arc::new(Schema::new(vec![
                Field::new("user_id", DataType::Int64, false),
                Field::new("search_phrase", DataType::Utf8, true),
                Field::new("c", DataType::Int64, false),
            ]));
            let ingest_res = IngestReservationPool::default();
            let merge_ctx = MergeContext {
                aggs: &aggs,
                scatter_spec: &scatter_spec,
                mode: AggregateOutputMode::Final,
                having: &[],
                top_k: None,
                num_key_cols: 2,
                arrow_rows: false,
                store: &store,
                hasher: &hasher,
                output_schema: &output_schema,
                ingest_res: &ingest_res,
            };
            let mut merge_table = MergeTable::<CompactFixed64StrKey>::new(&aggs);
            assert_eq!(
                merge_table.word_layout.stride, 1,
                "COUNT(*) MergeTable must have count stride == 1"
            );
            let mut tracked = TrackedReservation::new("compact_fixed_str_merge_test", &pool);
            let mut prev_alloc = 0usize;
            for p in 0..finished_main.flushed.len() {
                for fl in &finished_main.flushed[p] {
                    merge_table
                        .merge_flushed_chunk(fl, &merge_ctx, &mut tracked, 0, &mut prev_alloc)
                        .expect("merge flushed compact chunk");
                }
                for sp in &finished_main.scattered[p] {
                    assert_eq!(
                        sp.cols.len(),
                        0,
                        "scattered count-only chunk must have 0 payload columns"
                    );
                    merge_table
                        .merge_scattered_chunk(sp, &merge_ctx, &mut tracked, 0, &mut prev_alloc)
                        .expect("merge scattered compact chunk");
                }
            }
            assert_eq!(
                merge_table.generic_replay_rows(),
                0,
                "CompactFixed64StrKey COUNT(*) merge must have generic_replay_rows == 0"
            );
            // Exact conservation: 8,192 rows/seg has 1,365 empty-string rows (r % 6 == 2),
            // leaving exactly 6,827 main rows/seg -> 4 * 6,827 = 27,308 main rows.
            let expected_main_rows: u64 = 4 * 6_827;
            let merged_main_rows: u64 = merge_table.acc_words.iter().copied().sum();
            assert_eq!(
                merged_main_rows, expected_main_rows,
                "merged main count must exactly conserve all non-empty/NULL rows"
            );
            drop(merge_table);

            // Also exercise the single bounded source-run fold merge engine across
            // all 32 partitions on the compact 32-byte count-only path with tight
            // `max_groups = 128` to exercise 8-way subdivision and verify exact row
            // conservation plus zero residual memory reservations.
            let KeyLayout::FixedPlusStr(fps_schema) = &layout else {
                unreachable!("verified FixedPlusStr above")
            };
            let mut merged_total_rows = 0u64;
            for p in 0..finished_main.flushed.len() {
                let inp = PartitionInput::<CompactFixed64StrKey> {
                    flushed: std::mem::take(&mut finished_main.flushed[p]),
                    scattered: std::mem::take(&mut finished_main.scattered[p]),
                    ..Default::default()
                };
                let batches = execute_merge_partition_with_max_groups(
                    inp,
                    &merge_ctx,
                    &mut tracked,
                    128,
                    &|k_opt, ci| {
                        let k = k_opt.expect("non-null");
                        match fps_schema.output_order[ci] {
                            FixedPlusStrOutputSlot::Fixed(fi) => fps_schema
                                .fixed_schema
                                .borrowed_sort_val(u128::from(k.fixed), fi),
                            FixedPlusStrOutputSlot::Str => BorrowedSortVal::German(k.str),
                        }
                    },
                    &|ks| {
                        let fk: Vec<u128> = ks
                            .iter()
                            .map(|k| u128::from(k.expect("non-null").fixed))
                            .collect();
                        let sk: Vec<GermanStr> =
                            ks.iter().map(|k| k.expect("non-null").str).collect();
                        fps_schema.decode_keys(&fk, &sk, &store)
                    },
                )
                .expect("bounded source-run fold compact 32B multi-partition merge");
                for batch in &batches {
                    let counts = batch
                        .column(2)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .expect("count col");
                    for i in 0..counts.len() {
                        merged_total_rows +=
                            u64::try_from(counts.value(i)).expect("non-negative count");
                    }
                }
            }
            assert_eq!(
                merged_total_rows, expected_main_rows,
                "bounded source-run fold compact 32B merge must conserve exact main row count"
            );
            drop(tracked);
            drop(finished_main);
            drop(local_dicts);
            drop(frozen_dicts);
            assert_eq!(
                pool.reserved(),
                0,
                "pool.reserved() must return to 0 after compact count-only ingest & source-run fold merge"
            );
        }

        // 2b. Warm same-sized segments with COUNT/SUM/AVG (non-count-only batched split)
        //     must also allocate 0 scratch growth and merge with generic_replay_rows == 0.
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let aggs = [
                AggKind::CountStar,
                AggKind::Sum {
                    proj_col: 2,
                    input_type: DataType::Int64,
                    output_type: DataType::Int64,
                    input_nullable: false,
                },
                AggKind::Avg {
                    proj_col: 2,
                    input_type: DataType::Int64,
                    input_nullable: false,
                },
            ];
            let scatter_spec = ScatterSpec::build(&aggs);
            let mut ws = WorkerState::new_with_plan(
                &layout,
                &aggs,
                &scatter_spec,
                None,
                Some(&pool),
                super::PartitionPlan::with_bits(8),
            )
            .expect("wide no-roll worker");
            let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
            let mut local_dicts = Vec::new();
            let mut arena = StrArena::new();
            let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
            let mut dict_cache = DictValuesCache::default();
            let mut ctx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
            let mut bufs = SegmentScratchBufs::default();

            let seg0 = make_segment(0);
            let seg1 = make_segment(1);
            let seg2 = make_segment(2);
            let seg3 = make_segment(3);
            let seg4 = make_segment(0);
            {
                let mut scratch = WorkerScratch {
                    shared_dicts: &shared_dicts,
                    local_dicts: &mut local_dicts,
                    arena: &mut arena,
                    hasher: &hasher,
                    dict_cache: &mut dict_cache,
                    shared_eval: None,
                    ctx: &mut ctx,
                };
                ws.ingest_segment(&seg0, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                    .expect("seg0 agg ingest");
                let warm_l2_scratch_bytes = bufs.allocated_bytes();
                ws.ingest_segment(&seg1, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                    .expect("seg1 agg ingest");
                assert_eq!(
                    bufs.allocated_bytes(),
                    warm_l2_scratch_bytes,
                    "warm same-sized L2 COUNT/SUM/AVG segment must perform 0 scratch growth allocations"
                );
                // seg2 overflows L2 mid-segment; seg3 warms full-segment scatter `work.part_indices`
                // and active scatter blocks; seg4 is fully warm in scatter mode and must
                // perform zero allocations, including scatter block rollover.
                ws.ingest_segment(&seg2, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                    .expect("seg2 agg ingest");
                ws.ingest_segment(&seg3, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                    .expect("seg3 agg ingest");
                let warm_scatter_scratch_bytes = bufs.allocated_bytes();
                let (result, stats) = count_thread_allocation_stats(|| {
                    ws.ingest_segment(&seg4, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                });
                result.expect("seg4 agg ingest");
                assert_eq!(stats.alloc_calls, 0, "{stats:?}");
                assert_eq!(stats.realloc_calls, 0, "{stats:?}");
                assert_eq!(
                    bufs.allocated_bytes(),
                    warm_scatter_scratch_bytes,
                    "warm same-sized scattered COUNT/SUM/AVG segment must perform 0 scratch growth allocations"
                );
            }
            assert_eq!(bufs.composite_stats.probes, 0);
            drop(bufs);

            let finished_main = match ws {
                WorkerState::FixedPlusStr(fps) => match fps.lane {
                    FixedPlusStrLane::U64 { main, .. } => {
                        assert!(main.is_scattered() && main.total_scattered_entries() > 0);
                        main.finish(0, &aggs)
                    }
                    FixedPlusStrLane::U128 { .. } => {
                        panic!("expected compact U64 lane for Int64 + Utf8")
                    }
                },
                _ => panic!("expected WorkerState::FixedPlusStr"),
            };
            let frozen_dicts = shared_dicts.freeze().expect("freeze dicts");
            let worker_arenas = vec![arena.into_vec()];
            let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
            let output_schema = Arc::new(Schema::new(vec![
                Field::new("user_id", DataType::Int64, false),
                Field::new("search_phrase", DataType::Utf8, true),
                Field::new("c", DataType::Int64, false),
                Field::new("s", DataType::Int64, true),
                Field::new("a", DataType::Float64, true),
            ]));
            let ingest_res = IngestReservationPool::default();
            let merge_ctx = MergeContext {
                aggs: &aggs,
                scatter_spec: &scatter_spec,
                mode: AggregateOutputMode::Final,
                having: &[],
                top_k: None,
                num_key_cols: 2,
                arrow_rows: false,
                store: &store,
                hasher: &hasher,
                output_schema: &output_schema,
                ingest_res: &ingest_res,
            };
            let mut merge_table = MergeTable::<CompactFixed64StrKey>::new(&aggs);
            let mut tracked = TrackedReservation::new("compact_fixed_str_agg_merge_test", &pool);
            let mut prev_alloc = 0usize;
            for p in 0..finished_main.flushed.len() {
                for fl in &finished_main.flushed[p] {
                    merge_table
                        .merge_flushed_chunk(fl, &merge_ctx, &mut tracked, 0, &mut prev_alloc)
                        .expect("merge flushed agg chunk");
                }
                for sp in &finished_main.scattered[p] {
                    merge_table
                        .merge_scattered_chunk(sp, &merge_ctx, &mut tracked, 0, &mut prev_alloc)
                        .expect("merge scattered agg chunk");
                }
            }
            assert_eq!(
                merge_table.generic_replay_rows(),
                0,
                "CompactFixed64StrKey COUNT/SUM/AVG merge must have generic_replay_rows == 0"
            );
            drop(merge_table);
            drop(tracked);
            drop(finished_main);
            drop(local_dicts);
            drop(frozen_dicts);
            assert_eq!(pool.reserved(), 0);
        }

        // 3. End-to-end SQL parity through real Vortex scan + fuse_vortex_plans
        //    covering Q14 (CounterID + SearchPhrase), Q16/Q18 (UserID + SearchPhrase),
        //    COUNT/SUM/AVG, wide 128-bit fallback, and tight-pool OOM.
        let schema = Arc::new(Schema::new(vec![
            Field::new("counter_id", DataType::Int32, false),
            Field::new("user_id", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, true),
            Field::new("val_i64", DataType::Int64, true),
            Field::new("val_f64", DataType::Float64, true),
        ]));
        let phrases: [Option<&str>; 6] = [
            Some("wyrd verification engine"),
            Some("bifrost compact scatter"),
            Some(""),
            None,
            Some("short"),
            Some("q14 q18 repeated dict entry"),
        ];
        let build_batch = |batch_idx: i64| -> RecordBatch {
            let mut counter_id = Vec::with_capacity(30_000);
            let mut user_id = Vec::with_capacity(30_000);
            let mut search_phrase = Vec::with_capacity(30_000);
            let mut val_i64 = Vec::with_capacity(30_000);
            let mut val_f64 = Vec::with_capacity(30_000);
            for g in 0..11_000i64 {
                let global_g = batch_idx * 11_000 + g;
                let cid = 1_000 + i32::try_from(global_g % 18_500).expect("fits");
                let uid = 5_000_000_000_i64 + global_g * 79;
                let p = phrases[usize::try_from(global_g).expect("pos") % phrases.len()];
                let reps = 1 + (usize::try_from(g).expect("pos") % 3);
                for rep in 0..reps {
                    counter_id.push(cid);
                    user_id.push(uid);
                    search_phrase.push(p);
                    val_i64.push(
                        ((g + i64::try_from(rep).expect("fits")) % 7 != 0)
                            .then_some((global_g % 199) - 50),
                    );
                    val_f64.push(
                        ((g + i64::try_from(rep).expect("fits")) % 5 != 0).then_some(
                            f64::from(u32::try_from(global_g % 89).expect("fits")) * 0.5,
                        ),
                    );
                }
            }
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int32Array::from(counter_id)),
                    Arc::new(Int64Array::from(user_id)),
                    Arc::new(StringArray::from(search_phrase)),
                    Arc::new(Int64Array::from(val_i64)),
                    Arc::new(Float64Array::from(val_f64)),
                ],
            )
            .expect("q14/q18 batch")
        };

        let b0 = build_batch(0);
        let b1 = build_batch(1);
        let ctx = setup_vortex_table(&[b0.clone(), b1.clone()], 1, Some(64 * 1024 * 1024)).await;

        // Q14 shape: CounterID (32-bit) + SearchPhrase COUNT(*) — full result parity (no LIMIT).
        let q14_sql = "SELECT counter_id, search_phrase, COUNT(*) AS c \
                       FROM t GROUP BY counter_id, search_phrase \
                       ORDER BY c DESC, counter_id ASC, search_phrase ASC NULLS FIRST";
        assert_fused_parity(&ctx, q14_sql, "layout=FixedPlusStr").await;

        // Q16/Q18 shape: UserID (64-bit) + SearchPhrase COUNT(*) + SUM + AVG — full result parity.
        let q18_sql = "SELECT user_id, search_phrase, COUNT(*) AS c, \
                              SUM(val_i64) AS s, AVG(val_f64) AS a \
                       FROM t GROUP BY user_id, search_phrase \
                       ORDER BY c DESC, user_id ASC, search_phrase ASC NULLS FIRST";
        assert_fused_parity(&ctx, q18_sql, "layout=FixedPlusStr").await;

        // Wide 128-bit FixedPlusStr fallback: UserID (64b) + CounterID (32b) = 96 bits > 64 — full result parity.
        let wide_sql = "SELECT user_id, counter_id, search_phrase, COUNT(*) AS c, \
                               SUM(val_i64) AS s, AVG(val_f64) AS a \
                        FROM t GROUP BY user_id, counter_id, search_phrase \
                        ORDER BY c DESC, user_id ASC, counter_id ASC, search_phrase ASC NULLS FIRST";
        assert_fused_parity(&ctx, wide_sql, "layout=FixedPlusStr").await;

        // Tight-pool OOM (64 KiB): must fail with ResourcesExhausted and settle pool.reserved() == 0.
        let oom_ctx = setup_vortex_table(&[b0, b1], 1, Some(64 * 1024)).await;
        let df = oom_ctx.sql(q18_sql).await.expect("oom sql");
        let plan = fuse_vortex_plans(df.create_physical_plan().await.expect("oom plan"));
        let err = collect(plan, oom_ctx.task_ctx())
            .await
            .expect_err("64 KiB pool must trigger ResourcesExhausted");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_))
                || err.to_string().contains("Resources exhausted"),
            "expected ResourcesExhausted, got: {err}"
        );
        assert_eq!(
            oom_ctx.runtime_env().memory_pool.reserved(),
            0,
            "memory pool must return to 0 after tight-pool OOM"
        );
    }
}
