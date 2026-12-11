//! Ingest stage of the 2-level cache-aware radix aggregation engine.
//!
//! Each pinned worker executes on its own local [`WorkerState`]:
//! - Maintains 1 L2-resident `FlatTagTable<u32>` (`<= INGEST_L2_MAX_ENTRIES`
//!   entries) plus 1-register consecutive-key RLE.
//! - On overflow, flushes the L2 table into pre-aggregated per-partition chunks
//!   and transitions into scattering directly into `NUM_PARTITIONS`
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
use datafusion::execution::memory_pool::MemoryPool;

use super::agg_state::{
    AccSlot, AggKind, ResolvedScatterCol, ResolvedSegment, RowSelection, ScatterSpec,
};
use super::german_str::{
    BorrowedDict, GermanStr, HashedGermanStr, STR_NULL_HASH, StrArena, StrOutputDecoder, StrStore,
    hash_opt_bytes, mix_u128,
};
use super::key_layout::{
    FixedKeySchema, FixedPlusStrSchema, GroupKey, KeyLayout, RowBytesKeySchema, StrKeySchema,
};
use super::memory::TrackedReservation;
use super::unordered_limit::LockedKeys;
use super::vector::{
    DecodedSegment, DictCodes, VortexColumn, WorkerScratch, resolve_str_segment, visit_dict_codes,
};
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
/// before switching to `NUM_PARTITIONS`-way L1/TLB-resident scatter.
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
    /// Reusable partition index buffer (`0..NUM_PARTITIONS`) for column scatter.
    pub(crate) part_indices: Vec<u8>,
    /// Reusable probed L2 group slot indices for agg-outer, row-inner L2 updates.
    pub(crate) l2_slot_indices: Vec<u32>,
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
    /// Reusable `((u128, HashedGermanStr), hash)` key buffer for `FixedPlusStr` segments.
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

/// Narrow `u64` or wide `u128` lazily-allocated worker state for `FixedPlusStr`'s
/// empty-string (`""`) split, encoding width in the enum itself rather than a
/// separate `narrow_empty: bool`.
pub(crate) enum EmptyStrKeyState {
    /// Packed fixed key fits in `<= 64` bits (allocated lazily when `""` is seen).
    U64(Option<Box<WorkerKeyState<u64>>>),
    /// Packed fixed key requires `65..=128` bits (allocated lazily when `""` is seen).
    U128(Option<Box<WorkerKeyState<u128>>>),
}

impl EmptyStrKeyState {
    /// Creates a lazy empty-string side state for `fixed_schema`.
    fn new(fixed_schema: &FixedKeySchema) -> Self {
        if fixed_schema.total_bits <= 64 {
            Self::U64(None)
        } else {
            Self::U128(None)
        }
    }

    /// Flushes the L2 pre-aggregation table if initialized.
    fn flush_l2_to_parts(&mut self, keep_l2_cap: bool) {
        match self {
            Self::U64(Some(s)) => s.flush_l2_to_parts(keep_l2_cap),
            Self::U128(Some(s)) => s.flush_l2_to_parts(keep_l2_cap),
            Self::U64(None) | Self::U128(None) => {}
        }
    }

    /// Estimates heap bytes retained by this empty-string side state.
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::U64(Some(s)) => s.allocated_bytes(),
            Self::U128(Some(s)) => s.allocated_bytes(),
            Self::U64(None) | Self::U128(None) => 0,
        }
    }

    /// Returns transient scatter pre-admission bytes on the empty-string side.
    fn scatter_preadmit_bytes(&self) -> usize {
        match self {
            Self::U64(Some(s)) => s.scatter_preadmit_bytes(),
            Self::U128(Some(s)) => s.scatter_preadmit_bytes(),
            Self::U64(None) | Self::U128(None) => 0,
        }
    }

    /// Shrinks up to `bytes` from scatter pre-admission on the empty-string side.
    fn shrink_scatter_preadmit(&mut self, bytes: usize) -> usize {
        match self {
            Self::U64(Some(s)) => s.shrink_scatter_preadmit(bytes),
            Self::U128(Some(s)) => s.shrink_scatter_preadmit(bytes),
            Self::U64(None) | Self::U128(None) => 0,
        }
    }

    /// Extracts any non-empty scatter pre-admission reservation from the
    /// empty-string side into `out`.
    fn take_scatter_reservations(&mut self, out: &mut Vec<TrackedReservation>) {
        let res = match self {
            Self::U64(Some(s)) => s.take_scatter_reservation(),
            Self::U128(Some(s)) => s.take_scatter_reservation(),
            Self::U64(None) | Self::U128(None) => None,
        };
        if let Some(r) = res {
            out.push(r);
        }
    }

    /// Propagates any deferred scatter OOM error from the empty-string side.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// scatter block pre-admission failed.
    fn take_oom_err(&mut self) -> DataFusionResult<()> {
        match self {
            Self::U64(Some(s)) => s.take_oom_err(),
            Self::U128(Some(s)) => s.take_oom_err(),
            Self::U64(None) | Self::U128(None) => Ok(()),
        }
    }
}

/// Worker-local state for `FixedPlusStr`, pairing its schema with the main
/// `(u128, HashedGermanStr)` state and lazy [`EmptyStrKeyState`].
pub(crate) struct FixedPlusStrWorkerState {
    /// Schema describing fixed columns, string column, and output order.
    schema: FixedPlusStrSchema,
    /// Main `(u128, HashedGermanStr)` state for `NULL` and non-empty strings.
    pub(crate) main: WorkerKeyState<(u128, HashedGermanStr)>,
    /// Lazily allocated pure-fixed state for non-null `""` strings.
    pub(crate) empty_str: EmptyStrKeyState,
    /// Optional query memory pool passed to lazy [`Self::empty_str`] constructors.
    pool: Option<Arc<dyn MemoryPool>>,
}

impl FixedPlusStrWorkerState {
    /// Batched `FixedPlusStr` ingestion splitting `""` rows vs non-empty/`NULL`
    /// rows into reusable scratch buffers and driving vectorized
    /// [`WorkerKeyState::ingest_segment_selection`].
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if scatter column
    /// resolution or dictionary decoding fails.
    fn ingest_batched(
        &mut self,
        seg: &DecodedSegment,
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        scratch: &mut WorkerScratch<'_>,
        bufs: &mut SegmentScratchBufs,
    ) -> DataFusionResult<()> {
        let mut main_khs = std::mem::take(&mut bufs.fixed_str_khs);
        let mut main_rows = std::mem::take(&mut bufs.row_indices_a);
        let mut empty_rows = std::mem::take(&mut bufs.row_indices_b);
        main_khs.clear();
        main_rows.clear();
        empty_rows.clear();

        match &mut self.empty_str {
            EmptyStrKeyState::U64(es_opt) => {
                let mut empty_khs = std::mem::take(&mut bufs.u64_khs);
                empty_khs.clear();
                for r in 0..seg.len {
                    let fixed = bufs.fixed_keys[r];
                    let (gs, sh) = bufs.str_keys[r];
                    let r32 = u32::try_from(r).expect("segment row fits in u32");
                    if gs.is_empty_non_null() {
                        let k = u64::from_u128_word(fixed);
                        empty_khs.push((k, k.hash_fixed()));
                        empty_rows.push(r32);
                    } else {
                        let h = mix_u128(fixed) ^ sh.rotate_left(17);
                        main_khs.push(((fixed, HashedGermanStr::new(gs, sh)), h));
                        main_rows.push(r32);
                    }
                }
                let res = ingest_fixed_plus_str_split(
                    &mut self.main,
                    (es_opt, self.pool.as_ref()),
                    (&main_khs, &main_rows),
                    (&empty_khs, &empty_rows),
                    (seg, aggs, scatter_spec),
                    scratch,
                    bufs,
                );
                bufs.u64_khs = empty_khs;
                bufs.fixed_str_khs = main_khs;
                bufs.row_indices_a = main_rows;
                bufs.row_indices_b = empty_rows;
                res
            }
            EmptyStrKeyState::U128(es_opt) => {
                let mut empty_khs = std::mem::take(&mut bufs.u128_khs);
                empty_khs.clear();
                for r in 0..seg.len {
                    let fixed = bufs.fixed_keys[r];
                    let (gs, sh) = bufs.str_keys[r];
                    let r32 = u32::try_from(r).expect("segment row fits in u32");
                    if gs.is_empty_non_null() {
                        empty_khs.push((fixed, fixed.hash_fixed()));
                        empty_rows.push(r32);
                    } else {
                        let h = mix_u128(fixed) ^ sh.rotate_left(17);
                        main_khs.push(((fixed, HashedGermanStr::new(gs, sh)), h));
                        main_rows.push(r32);
                    }
                }
                let res = ingest_fixed_plus_str_split(
                    &mut self.main,
                    (es_opt, self.pool.as_ref()),
                    (&main_khs, &main_rows),
                    (&empty_khs, &empty_rows),
                    (seg, aggs, scatter_spec),
                    scratch,
                    bufs,
                );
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
                if let DenseU32Mode::Active(tbl) = std::mem::replace(dense, DenseU32Mode::Hash) {
                    tbl.flush_into_parts(state);
                }
                state.flush_l2_to_parts(false);
            }
            Self::FixedU64 { state, .. } => state.flush_l2_to_parts(false),
            Self::FixedU128 { state, .. } => state.flush_l2_to_parts(false),
            Self::GermanStr { state, .. } | Self::RowBytes { state, .. } => {
                state.flush_l2_to_parts(false);
            }
            Self::FixedPlusStr(fps) => {
                fps.main.flush_l2_to_parts(false);
                fps.empty_str.flush_l2_to_parts(false);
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
            Self::FixedPlusStr(fps) => {
                let empty_alloc = fps.empty_str.allocated_bytes();
                let empty_pre = fps.empty_str.scatter_preadmit_bytes();
                let empty_remaining_pre = if empty_pre > empty_alloc {
                    let shrunk = fps
                        .empty_str
                        .shrink_scatter_preadmit(empty_pre - empty_alloc);
                    empty_pre.saturating_sub(shrunk)
                } else {
                    empty_pre
                };
                let empty_bytes = empty_alloc.saturating_sub(empty_remaining_pre);
                fps.main.redecode_compressed(&mut ctx, tracked, empty_bytes)
            }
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

    /// Creates a new worker state with an optional [`MemoryPool`] so every
    /// scatter block roll pre-admits its exact capacity before checking out
    /// buffers from [`crate::oracle::memory::oracle_region_depot`].
    pub(crate) fn new_with_pool(
        layout: &KeyLayout,
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        locked_keys: Option<Arc<LockedKeys>>,
        pool: Option<&Arc<dyn MemoryPool>>,
    ) -> Self {
        if let Some(locked) = locked_keys {
            return Self::Locked(LockedAggState::new(locked, layout, aggs));
        }
        match layout {
            KeyLayout::Empty => Self::Empty {
                accs: aggs.iter().map(AccSlot::init).collect(),
            },
            KeyLayout::FixedU32(schema) => Self::FixedU32 {
                schema: schema.clone(),
                state: WorkerKeyState::new_with_pool(aggs, scatter_spec, pool)
                    .with_l2_max_entries(sparse_u32_l2_max_entries(aggs)),
                dense: DenseU32Mode::Pending,
            },
            KeyLayout::FixedU64(schema) => Self::FixedU64 {
                schema: schema.clone(),
                state: WorkerKeyState::new_with_pool(aggs, scatter_spec, pool),
            },
            KeyLayout::FixedU128(schema) => Self::FixedU128 {
                schema: schema.clone(),
                state: WorkerKeyState::new_with_pool(aggs, scatter_spec, pool),
            },
            KeyLayout::GermanStr(schema) => Self::GermanStr {
                schema: schema.clone(),
                state: WorkerKeyState::new_with_pool(aggs, scatter_spec, pool),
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
                state: WorkerKeyState::new_with_pool(aggs, scatter_spec, pool),
            },
            KeyLayout::FixedPlusStr(schema) => Self::FixedPlusStr(FixedPlusStrWorkerState {
                empty_str: EmptyStrKeyState::new(&schema.fixed_schema),
                schema: schema.clone(),
                main: WorkerKeyState::new_with_pool(aggs, scatter_spec, pool),
                pool: pool.cloned(),
            }),
        }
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
            Self::FixedPlusStr(fps) => fps
                .main
                .scatter_preadmit_bytes()
                .saturating_add(fps.empty_str.scatter_preadmit_bytes()),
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
            Self::FixedPlusStr(fps) => {
                let mut released = fps.main.shrink_scatter_preadmit(bytes);
                if released < bytes {
                    released = released
                        .saturating_add(fps.empty_str.shrink_scatter_preadmit(bytes - released));
                }
                released
            }
        }
    }

    /// Extracts all non-empty scatter pre-admission reservations from this
    /// worker into `out` before [`Self`] is consumed into Phase 2 partitions.
    pub(crate) fn take_scatter_reservations(&mut self, out: &mut Vec<TrackedReservation>) {
        match self {
            Self::Empty { .. } | Self::Locked(_) => {}
            Self::FixedU32 { state, .. } => {
                if let Some(r) = state.take_scatter_reservation() {
                    out.push(r);
                }
            }
            Self::FixedU64 { state, .. } => {
                if let Some(r) = state.take_scatter_reservation() {
                    out.push(r);
                }
            }
            Self::FixedU128 { state, .. } => {
                if let Some(r) = state.take_scatter_reservation() {
                    out.push(r);
                }
            }
            Self::GermanStr { state, .. } | Self::RowBytes { state, .. } => {
                if let Some(r) = state.take_scatter_reservation() {
                    out.push(r);
                }
            }
            Self::FixedPlusStr(fps) => {
                if let Some(r) = fps.main.take_scatter_reservation() {
                    out.push(r);
                }
                fps.empty_str.take_scatter_reservations(out);
            }
        }
    }

    /// Propagates any deferred `ResourcesExhausted` error recorded during
    /// scatter block pre-admission.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// scatter block pre-admission failed.
    fn take_oom_err(&mut self) -> DataFusionResult<()> {
        match self {
            Self::Empty { .. } | Self::Locked(_) => Ok(()),
            Self::FixedU32 { state, .. } => state.take_oom_err(),
            Self::FixedU64 { state, .. } => state.take_oom_err(),
            Self::FixedU128 { state, .. } => state.take_oom_err(),
            Self::GermanStr { state, .. } | Self::RowBytes { state, .. } => state.take_oom_err(),
            Self::FixedPlusStr(fps) => {
                fps.main.take_oom_err()?;
                fps.empty_str.take_oom_err()
            }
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
            Self::FixedPlusStr(fps) => fps
                .main
                .allocated_bytes()
                .saturating_add(fps.empty_str.allocated_bytes()),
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
                fps.schema.fixed_schema.pack_segment_u128(
                    seg,
                    scratch.dict_cache,
                    scratch.ctx,
                    &mut bufs.fixed_keys,
                )?;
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
                        match &mut fps.empty_str {
                            EmptyStrKeyState::U64(es_opt) => {
                                let es = es_opt.get_or_insert_with(|| {
                                    Box::new(WorkerKeyState::new_with_pool(
                                        aggs,
                                        scatter_spec,
                                        fps.pool.as_ref(),
                                    ))
                                });
                                ingest_fixed_plus_str_dict_count_only(
                                    &mut fps.main,
                                    es,
                                    dict_slice,
                                    aggs,
                                    scratch,
                                    &bufs.fixed_keys,
                                )?;
                            }
                            EmptyStrKeyState::U128(es_opt) => {
                                let es = es_opt.get_or_insert_with(|| {
                                    Box::new(WorkerKeyState::new_with_pool(
                                        aggs,
                                        scatter_spec,
                                        fps.pool.as_ref(),
                                    ))
                                });
                                ingest_fixed_plus_str_dict_count_only(
                                    &mut fps.main,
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
                    if let Some(retained) = extract_retained_flat_dict_any(values)
                        && let Some(entry_hashes) = retained.entry_hashes()
                    {
                        let (dict_slot, _) = scratch
                            .shared_dicts
                            .get_or_decode_varbinview(values, scratch.ctx)?;
                        if (dict_slot as usize) >= scratch.local_dicts.len() {
                            *scratch.local_dicts = scratch.shared_dicts.snapshot();
                        }
                        if codes_validity.all_true() {
                            visit_dict_codes(codes, off, seg.len, scratch.ctx, |_, code| {
                                let c32 = u32::try_from(code).expect("dict code fits in u32");
                                match retained.get_bytes(c32) {
                                    Some(b"") => bufs.str_keys.push((GermanStr::EMPTY, 0)),
                                    Some(bytes) => bufs.str_keys.push((
                                        GermanStr::from_dict_entry(bytes, dict_slot, c32),
                                        entry_hashes[code],
                                    )),
                                    None => bufs.str_keys.push((GermanStr::NULL, STR_NULL_HASH)),
                                }
                            })?;
                        } else {
                            visit_dict_codes(codes, off, seg.len, scratch.ctx, |r, code| {
                                if codes_validity.value(off + r) {
                                    let c32 = u32::try_from(code).expect("dict code fits in u32");
                                    match retained.get_bytes(c32) {
                                        Some(b"") => bufs.str_keys.push((GermanStr::EMPTY, 0)),
                                        Some(bytes) => bufs.str_keys.push((
                                            GermanStr::from_dict_entry(bytes, dict_slot, c32),
                                            entry_hashes[code],
                                        )),
                                        None => {
                                            bufs.str_keys.push((GermanStr::NULL, STR_NULL_HASH));
                                        }
                                    }
                                } else {
                                    bufs.str_keys.push((GermanStr::NULL, STR_NULL_HASH));
                                }
                            })?;
                        }
                    } else {
                        let (cached, ctx, hasher) = scratch.get_or_decode_str_with_ctx(values)?;
                        let null_hash = hash_opt_bytes(hasher, None);
                        let fast_empty = cached.fast_empty_str_code();
                        if codes_validity.all_true() {
                            if let Some(empty_code) = fast_empty {
                                visit_dict_codes(codes, off, seg.len, ctx, |_, code| {
                                    if code == empty_code {
                                        bufs.str_keys.push((GermanStr::EMPTY, 0));
                                    } else {
                                        bufs.str_keys.push(cached.resolve(code, hasher));
                                    }
                                })?;
                            } else {
                                visit_dict_codes(codes, off, seg.len, ctx, |_, code| {
                                    if cached.is_empty_str_code(code) {
                                        bufs.str_keys.push((GermanStr::EMPTY, 0));
                                    } else {
                                        bufs.str_keys.push(cached.resolve(code, hasher));
                                    }
                                })?;
                            }
                        } else {
                            visit_dict_codes(codes, off, seg.len, ctx, |r, code| {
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
                    bufs.hashes_computed = bufs.hashes_computed.saturating_add(seg.len);
                    return fps.ingest_batched(seg, aggs, scatter_spec, scratch, bufs);
                }
                resolve_str_segment(
                    &seg.columns[fps.schema.str_col.proj_col],
                    seg.len,
                    scratch,
                    &mut bufs.str_keys,
                )?;
                bufs.hashes_computed = bufs.hashes_computed.saturating_add(seg.len);
                if count_only {
                    match &mut fps.empty_str {
                        EmptyStrKeyState::U64(es_opt) => {
                            let es = es_opt.get_or_insert_with(|| {
                                Box::new(WorkerKeyState::new_with_pool(
                                    aggs,
                                    scatter_spec,
                                    fps.pool.as_ref(),
                                ))
                            });
                            ingest_fixed_plus_str_resolved_count_only(
                                &mut fps.main,
                                es,
                                aggs,
                                scratch,
                                &bufs.fixed_keys,
                                &bufs.str_keys,
                            );
                        }
                        EmptyStrKeyState::U128(es_opt) => {
                            let es = es_opt.get_or_insert_with(|| {
                                Box::new(WorkerKeyState::new_with_pool(
                                    aggs,
                                    scatter_spec,
                                    fps.pool.as_ref(),
                                ))
                            });
                            ingest_fixed_plus_str_resolved_count_only(
                                &mut fps.main,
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
fn sparse_u32_l2_max_entries(aggs: &[AggKind]) -> usize {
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
                super::partitions::NUM_PARTITIONS.saturating_mul(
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
                if let DenseU32Mode::Active(finished_tbl) =
                    std::mem::replace(dense, DenseU32Mode::Hash)
                {
                    finished_tbl.flush_into_parts(state);
                }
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

/// Shared split ingestion for `FixedPlusStr` driving both the `main` state and
/// the lazily-initialized narrow (`u64`) or wide (`u128`) empty-string state
/// from a single [`ResolvedSegment`].
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if scatter column
/// resolution or dictionary decoding fails.
fn ingest_fixed_plus_str_split<E: FixedIntKey>(
    main: &mut WorkerKeyState<(u128, HashedGermanStr)>,
    empty_side: EmptySideSlot<'_, E>,
    main_split: KeyHashSplit<'_, (u128, HashedGermanStr)>,
    empty_split: KeyHashSplit<'_, E>,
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
        let es = es_opt.get_or_insert_with(|| {
            Box::new(WorkerKeyState::new_with_pool(aggs, scatter_spec, pool))
        });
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

/// Fused single-pass `FixedPlusStr` `COUNT(*)` Dict ingestion generic over
/// `EmptyStrKeyState`'s narrow `u64` or wide `u128` key type, hoisting both
/// `scattered_mode` and [`super::vector::CachedStrDict::fast_empty_str_code`]
/// outside [`visit_dict_codes`].
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if dictionary decoding or
/// FastLanes code unpacking fails.
fn ingest_fixed_plus_str_dict_count_only<E: FixedIntKey>(
    main: &mut WorkerKeyState<(u128, HashedGermanStr)>,
    es: &mut WorkerKeyState<E>,
    dict: DictSlice<'_>,
    aggs: &[AggKind],
    scratch: &mut WorkerScratch<'_>,
    fixed_keys: &[u128],
) -> DataFusionResult<()> {
    if let Some(retained) = extract_retained_flat_dict_any(dict.values)
        && let Some(entry_hashes) = retained.entry_hashes()
    {
        return ingest_fixed_plus_str_flat_dict_count_only(
            main,
            es,
            dict,
            (&retained, entry_hashes),
            aggs,
            scratch,
            fixed_keys,
        );
    }
    let (cached, was_hit) =
        scratch
            .dict_cache
            .get_or_decode_str(dict.values, scratch.shared_dicts, scratch.ctx)?;
    if !was_hit || (cached.dict_slot as usize) >= scratch.local_dicts.len() {
        *scratch.local_dicts = scratch.shared_dicts.snapshot();
    }
    let local_dicts: &[BorrowedDict] = scratch.local_dicts.as_slice();
    let arena: &StrArena = scratch.arena;
    let hasher = scratch.hasher;
    let null_hash = hash_opt_bytes(hasher, None);
    let fast_empty = cached.fast_empty_str_code();
    let off = dict.offset;
    if main.is_scattered() && es.is_scattered() {
        let store = StrStore::single(local_dicts, arena.as_slice());
        let mut main_stage = IngestSwwcRunStage::<(u128, HashedGermanStr)>::new();
        let mut es_stage = IngestSwwcRunStage::<E>::new();
        let mut main_prev: Option<((u128, HashedGermanStr), u64)> = None;
        let mut main_run: u16 = 0;
        let mut es_prev: Option<E> = None;
        let mut es_run: u16 = 0;

        let mut push_es = |ek: E| {
            if es_prev == Some(ek) && es_run < u16::MAX {
                es_run += 1;
            } else {
                if let Some(prev_ek) = es_prev {
                    es_stage.push_run(prev_ek, prev_ek.hash_fixed(), es_run, es);
                }
                es_prev = Some(ek);
                es_run = 1;
            }
        };
        let mut push_main = |fixed: u128, gs: GermanStr, sh: u64| {
            let key = (fixed, HashedGermanStr::new(gs, sh));
            if let Some((prev_k, _)) = main_prev
                && prev_k.eq_key(key, &store)
                && main_run < u16::MAX
            {
                main_run += 1;
            } else {
                if let Some((prev_k, prev_h)) = main_prev {
                    main_stage.push_run(prev_k, prev_h, main_run, main);
                }
                let h = mix_u128(fixed) ^ sh.rotate_left(17);
                main_prev = Some((key, h));
                main_run = 1;
            }
        };

        if dict.codes_validity.all_true() {
            if let Some(empty_code) = fast_empty {
                visit_dict_codes(dict.codes, off, dict.len, scratch.ctx, |r, code| {
                    let fixed = fixed_keys[r];
                    if code == empty_code {
                        push_es(E::from_u128_word(fixed));
                    } else {
                        let (gs, sh) = cached.resolve(code, hasher);
                        push_main(fixed, gs, sh);
                    }
                })?;
            } else {
                visit_dict_codes(dict.codes, off, dict.len, scratch.ctx, |r, code| {
                    let fixed = fixed_keys[r];
                    if cached.is_empty_str_code(code) {
                        push_es(E::from_u128_word(fixed));
                    } else {
                        let (gs, sh) = cached.resolve(code, hasher);
                        push_main(fixed, gs, sh);
                    }
                })?;
            }
        } else {
            visit_dict_codes(dict.codes, off, dict.len, scratch.ctx, |r, code| {
                let fixed = fixed_keys[r];
                if dict.codes_validity.value(off + r) {
                    if cached.is_empty_str_code(code) {
                        push_es(E::from_u128_word(fixed));
                    } else {
                        let (gs, sh) = cached.resolve(code, hasher);
                        push_main(fixed, gs, sh);
                    }
                } else {
                    push_main(fixed, GermanStr::NULL, null_hash);
                }
            })?;
        }
        if let Some((prev_k, prev_h)) = main_prev {
            main_stage.push_run(prev_k, prev_h, main_run, main);
        }
        if let Some(prev_ek) = es_prev {
            es_stage.push_run(prev_ek, prev_ek.hash_fixed(), es_run, es);
        }
        main_stage.flush(main);
        es_stage.flush(es);
    } else if dict.codes_validity.all_true() {
        if let Some(empty_code) = fast_empty {
            visit_dict_codes(dict.codes, off, dict.len, scratch.ctx, |r, code| {
                let fixed = fixed_keys[r];
                if code == empty_code {
                    let ek = E::from_u128_word(fixed);
                    es.ingest_count_only_row(ek, ek.hash_fixed(), aggs, local_dicts, arena);
                } else {
                    let (gs, sh) = cached.resolve(code, hasher);
                    let h = mix_u128(fixed) ^ sh.rotate_left(17);
                    main.ingest_count_only_row(
                        (fixed, HashedGermanStr::new(gs, sh)),
                        h,
                        aggs,
                        local_dicts,
                        arena,
                    );
                }
            })?;
        } else {
            visit_dict_codes(dict.codes, off, dict.len, scratch.ctx, |r, code| {
                let fixed = fixed_keys[r];
                if cached.is_empty_str_code(code) {
                    let ek = E::from_u128_word(fixed);
                    es.ingest_count_only_row(ek, ek.hash_fixed(), aggs, local_dicts, arena);
                } else {
                    let (gs, sh) = cached.resolve(code, hasher);
                    let h = mix_u128(fixed) ^ sh.rotate_left(17);
                    main.ingest_count_only_row(
                        (fixed, HashedGermanStr::new(gs, sh)),
                        h,
                        aggs,
                        local_dicts,
                        arena,
                    );
                }
            })?;
        }
    } else {
        visit_dict_codes(dict.codes, off, dict.len, scratch.ctx, |r, code| {
            let fixed = fixed_keys[r];
            if dict.codes_validity.value(off + r) {
                if cached.is_empty_str_code(code) {
                    let ek = E::from_u128_word(fixed);
                    es.ingest_count_only_row(ek, ek.hash_fixed(), aggs, local_dicts, arena);
                } else {
                    let (gs, sh) = cached.resolve(code, hasher);
                    let h = mix_u128(fixed) ^ sh.rotate_left(17);
                    main.ingest_count_only_row(
                        (fixed, HashedGermanStr::new(gs, sh)),
                        h,
                        aggs,
                        local_dicts,
                        arena,
                    );
                }
            } else {
                let h = mix_u128(fixed) ^ null_hash.rotate_left(17);
                main.ingest_count_only_row(
                    (fixed, HashedGermanStr::new(GermanStr::NULL, null_hash)),
                    h,
                    aggs,
                    local_dicts,
                    arena,
                );
            }
        })?;
    }
    Ok(())
}

/// Fused single-pass `FixedPlusStr` `COUNT(*)` ingestion directly over a
/// cache-resident [`crate::storage::file_cache::RetainedFlatDict`] (all-valid
/// or nullable), maintaining independent destination-stream RLE state for `main`
/// (non-empty/NULL strings) and `es` (empty strings) while caching the last
/// resolved dictionary entry + precomputed hash in registers so repeated codes
/// skip dictionary lookup, `GermanStr` construction, and hashing.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if registering the
/// dictionary or unpacking FastLanes codes fails.
///
/// # Panics
///
/// Panics if a decoded dictionary code exceeds `u32::MAX` or `entry_hashes`
/// bounds, or if `fixed_keys.len() < dict.len`.
fn ingest_fixed_plus_str_flat_dict_count_only<E: FixedIntKey>(
    main: &mut WorkerKeyState<(u128, HashedGermanStr)>,
    es: &mut WorkerKeyState<E>,
    dict: DictSlice<'_>,
    flat_dict: (&crate::storage::file_cache::RetainedFlatDict, &[u64]),
    aggs: &[AggKind],
    scratch: &mut WorkerScratch<'_>,
    fixed_keys: &[u128],
) -> DataFusionResult<()> {
    const NULL_CODE_SENTINEL: u64 = u64::MAX;

    let (retained, entry_hashes) = flat_dict;
    let (dict_slot, _) = scratch
        .shared_dicts
        .get_or_decode_varbinview(dict.values, scratch.ctx)?;
    if (dict_slot as usize) >= scratch.local_dicts.len() {
        *scratch.local_dicts = scratch.shared_dicts.snapshot();
    }
    let local_dicts: &[BorrowedDict] = scratch.local_dicts.as_slice();
    let arena: &StrArena = scratch.arena;
    let store = StrStore::single(local_dicts, arena.as_slice());
    let off = dict.offset;

    let mut cached_code: u64 = NULL_CODE_SENTINEL;
    let mut cached_is_empty = false;
    let mut cached_gs = GermanStr::NULL;
    let mut cached_sh = STR_NULL_HASH;

    macro_rules! resolve_dict_code {
        ($code:expr) => {{
            let code_tag = u64::from(u32::try_from($code).expect("dict code fits in u32"));
            if code_tag != cached_code {
                let c32 = u32::try_from(code_tag).expect("dict code fits in u32");
                match retained.get_bytes(c32) {
                    Some(b"") => {
                        cached_is_empty = true;
                    }
                    Some(bytes) => {
                        cached_is_empty = false;
                        cached_gs = GermanStr::from_dict_entry(bytes, dict_slot, c32);
                        cached_sh = entry_hashes[$code];
                    }
                    None => {
                        cached_is_empty = false;
                        cached_gs = GermanStr::NULL;
                        cached_sh = STR_NULL_HASH;
                    }
                }
                cached_code = code_tag;
            }
        }};
    }

    if main.is_scattered() && es.is_scattered() {
        let mut main_stage = IngestSwwcRunStage::<(u128, HashedGermanStr)>::new();
        let mut es_stage = IngestSwwcRunStage::<E>::new();
        let mut main_prev: Option<((u128, HashedGermanStr), u64)> = None;
        let mut main_run: u16 = 0;
        let mut es_prev: Option<E> = None;
        let mut es_run: u16 = 0;

        let mut push_es = |ek: E| {
            if es_prev == Some(ek) && es_run < u16::MAX {
                es_run += 1;
            } else {
                if let Some(prev_ek) = es_prev {
                    es_stage.push_run(prev_ek, prev_ek.hash_fixed(), es_run, es);
                }
                es_prev = Some(ek);
                es_run = 1;
            }
        };
        let mut push_main = |fixed: u128, gs: GermanStr, sh: u64| {
            let key = (fixed, HashedGermanStr::new(gs, sh));
            if let Some((prev_k, _)) = main_prev
                && prev_k.eq_key(key, &store)
                && main_run < u16::MAX
            {
                main_run += 1;
            } else {
                if let Some((prev_k, prev_h)) = main_prev {
                    main_stage.push_run(prev_k, prev_h, main_run, main);
                }
                let h = mix_u128(fixed) ^ sh.rotate_left(17);
                main_prev = Some((key, h));
                main_run = 1;
            }
        };

        if dict.codes_validity.all_true() {
            visit_dict_codes(dict.codes, off, dict.len, scratch.ctx, |r, code| {
                let fixed = fixed_keys[r];
                resolve_dict_code!(code);
                if cached_is_empty {
                    push_es(E::from_u128_word(fixed));
                } else {
                    push_main(fixed, cached_gs, cached_sh);
                }
            })?;
        } else {
            visit_dict_codes(dict.codes, off, dict.len, scratch.ctx, |r, code| {
                let fixed = fixed_keys[r];
                if dict.codes_validity.value(off + r) {
                    resolve_dict_code!(code);
                    if cached_is_empty {
                        push_es(E::from_u128_word(fixed));
                    } else {
                        push_main(fixed, cached_gs, cached_sh);
                    }
                } else {
                    push_main(fixed, GermanStr::NULL, STR_NULL_HASH);
                }
            })?;
        }
        if let Some((prev_k, prev_h)) = main_prev {
            main_stage.push_run(prev_k, prev_h, main_run, main);
        }
        if let Some(prev_ek) = es_prev {
            es_stage.push_run(prev_ek, prev_ek.hash_fixed(), es_run, es);
        }
        main_stage.flush(main);
        es_stage.flush(es);
    } else {
        let mut main_prev: Option<((u128, HashedGermanStr), u64)> = None;
        let mut main_run: u64 = 0;
        let mut es_prev: Option<E> = None;
        let mut es_run: u64 = 0;

        let mut push_es = |ek: E| {
            if es_prev == Some(ek) {
                es_run += 1;
            } else {
                if let Some(prev_ek) = es_prev {
                    es.ingest_count_only_run(
                        prev_ek,
                        prev_ek.hash_fixed(),
                        es_run,
                        aggs,
                        local_dicts,
                        arena,
                    );
                }
                es_prev = Some(ek);
                es_run = 1;
            }
        };
        let mut push_main = |fixed: u128, gs: GermanStr, sh: u64| {
            let key = (fixed, HashedGermanStr::new(gs, sh));
            if let Some((prev_k, _)) = main_prev
                && prev_k.eq_key(key, &store)
            {
                main_run += 1;
            } else {
                if let Some((prev_k, prev_h)) = main_prev {
                    main.ingest_count_only_run(prev_k, prev_h, main_run, aggs, local_dicts, arena);
                }
                let h = mix_u128(fixed) ^ sh.rotate_left(17);
                main_prev = Some((key, h));
                main_run = 1;
            }
        };

        if dict.codes_validity.all_true() {
            visit_dict_codes(dict.codes, off, dict.len, scratch.ctx, |r, code| {
                let fixed = fixed_keys[r];
                resolve_dict_code!(code);
                if cached_is_empty {
                    push_es(E::from_u128_word(fixed));
                } else {
                    push_main(fixed, cached_gs, cached_sh);
                }
            })?;
        } else {
            visit_dict_codes(dict.codes, off, dict.len, scratch.ctx, |r, code| {
                let fixed = fixed_keys[r];
                if dict.codes_validity.value(off + r) {
                    resolve_dict_code!(code);
                    if cached_is_empty {
                        push_es(E::from_u128_word(fixed));
                    } else {
                        push_main(fixed, cached_gs, cached_sh);
                    }
                } else {
                    push_main(fixed, GermanStr::NULL, STR_NULL_HASH);
                }
            })?;
        }
        if let Some((prev_k, prev_h)) = main_prev {
            main.ingest_count_only_run(prev_k, prev_h, main_run, aggs, local_dicts, arena);
        }
        if let Some(prev_ek) = es_prev {
            es.ingest_count_only_run(
                prev_ek,
                prev_ek.hash_fixed(),
                es_run,
                aggs,
                local_dicts,
                arena,
            );
        }
    }
    Ok(())
}

/// Direct single-pass `FixedPlusStr` `COUNT(*)` ingestion over pre-resolved
/// `(fixed_keys, str_keys)` generic over `u64` / `u128` empty-string side state.
fn ingest_fixed_plus_str_resolved_count_only<E: FixedIntKey>(
    main: &mut WorkerKeyState<(u128, HashedGermanStr)>,
    es: &mut WorkerKeyState<E>,
    aggs: &[AggKind],
    scratch: &WorkerScratch<'_>,
    fixed_keys: &[u128],
    str_keys: &[(GermanStr, u64)],
) {
    if main.is_scattered() && es.is_scattered() {
        let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
        let mut main_stage = IngestSwwcRunStage::<(u128, HashedGermanStr)>::new();
        let mut es_stage = IngestSwwcRunStage::<E>::new();
        let mut main_prev: Option<((u128, HashedGermanStr), u64)> = None;
        let mut main_run: u16 = 0;
        let mut es_prev: Option<E> = None;
        let mut es_run: u16 = 0;

        for (&fixed, &(gs, sh)) in fixed_keys.iter().zip(str_keys.iter()) {
            if gs.is_empty_non_null() {
                let ek = E::from_u128_word(fixed);
                if es_prev == Some(ek) && es_run < u16::MAX {
                    es_run += 1;
                } else {
                    if let Some(prev_ek) = es_prev {
                        es_stage.push_run(prev_ek, prev_ek.hash_fixed(), es_run, es);
                    }
                    es_prev = Some(ek);
                    es_run = 1;
                }
            } else {
                let key = (fixed, HashedGermanStr::new(gs, sh));
                if let Some((prev_k, _)) = main_prev
                    && prev_k.eq_key(key, &store)
                    && main_run < u16::MAX
                {
                    main_run += 1;
                } else {
                    if let Some((prev_k, prev_h)) = main_prev {
                        main_stage.push_run(prev_k, prev_h, main_run, main);
                    }
                    let h = mix_u128(fixed) ^ sh.rotate_left(17);
                    main_prev = Some((key, h));
                    main_run = 1;
                }
            }
        }
        if let Some((prev_k, prev_h)) = main_prev {
            main_stage.push_run(prev_k, prev_h, main_run, main);
        }
        if let Some(prev_ek) = es_prev {
            es_stage.push_run(prev_ek, prev_ek.hash_fixed(), es_run, es);
        }
        main_stage.flush(main);
        es_stage.flush(es);
    } else {
        for (&fixed, &(gs, sh)) in fixed_keys.iter().zip(str_keys.iter()) {
            if gs.is_empty_non_null() {
                let ek = E::from_u128_word(fixed);
                es.ingest_count_only_row(
                    ek,
                    ek.hash_fixed(),
                    aggs,
                    scratch.local_dicts,
                    scratch.arena,
                );
            } else {
                let h = mix_u128(fixed) ^ sh.rotate_left(17);
                main.ingest_count_only_row(
                    (fixed, HashedGermanStr::new(gs, sh)),
                    h,
                    aggs,
                    scratch.local_dicts,
                    scratch.arena,
                );
            }
        }
    }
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
    ///    compaction in `ingest_fixed_plus_str_flat_dict_count_only` across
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
            let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024));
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
            // Trigger deferred scatter block OOM against the 1 KiB pool.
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
                .expect_err("1 KiB scatter pool must record deferred ResourcesExhausted");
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
}
