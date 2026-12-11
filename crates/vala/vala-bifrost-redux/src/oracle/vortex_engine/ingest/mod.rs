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
use crate::storage::file_cache::extract_retained_flat_dict_any;

pub(crate) use self::dense_u32::{DenseU32Mode, DenseU32Table};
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
    /// Resolved `(GermanStr, hash)` pairs for the current segment.
    pub(crate) str_keys: Vec<(GermanStr, u64)>,
    /// Reusable `(u32, hash)` key buffer for `FixedU32` segments.
    pub(crate) u32_khs: Vec<(u32, u64)>,
    /// Reusable `(u64, hash)` key buffer for `FixedU64` segments.
    pub(crate) u64_khs: Vec<(u64, u64)>,
    /// Reusable `(u128, hash)` key buffer for `FixedU128` segments.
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
            .saturating_add(self.str_keys.capacity() * size_of::<(GermanStr, u64)>())
            .saturating_add(self.u32_khs.capacity() * size_of::<(u32, u64)>())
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
    /// Arrow `RowConverter` fallback key state.
    RowBytes {
        /// Multi-column `RowBytes` schema.
        schema: RowBytesKeySchema,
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
                state: WorkerKeyState::new_with_pool(aggs, scatter_spec, pool),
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
                let mut khs = std::mem::take(&mut bufs.u64_khs);
                let res = ingest_fixed_int_segment(
                    state,
                    schema,
                    &mut khs,
                    (seg, aggs, scatter_spec),
                    scratch,
                    bufs,
                );
                bufs.u64_khs = khs;
                res?;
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
                        bufs.hashes_computed =
                            bufs.hashes_computed.saturating_add(bufs.fixed_keys.len());
                        state.scatter_inline_u128_segment(&bufs.fixed_keys, inline.key_mask);
                    } else {
                        let mut fixed_keys = std::mem::take(&mut bufs.fixed_keys);
                        let mut khs = std::mem::take(&mut bufs.u128_khs);
                        khs.clear();
                        khs.reserve(fixed_keys.len());
                        for &k in &fixed_keys {
                            khs.push((k, k.hash_fixed()));
                        }
                        bufs.hashes_computed = bufs.hashes_computed.saturating_add(khs.len());
                        let start_pos_res: DataFusionResult<usize> = (|| {
                            let (resolved, work) =
                                bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
                            Ok(state.ingest_segment_l2(
                                &khs,
                                RowSelection::Dense,
                                resolved,
                                aggs,
                                scratch,
                                work,
                            ))
                        })();
                        let res = start_pos_res.and_then(|start_pos| {
                            if start_pos < fixed_keys.len() {
                                inline.pack_segment_into_u128(
                                    seg,
                                    scratch.dict_cache,
                                    scratch.ctx,
                                    &mut fixed_keys,
                                )?;
                                state.scatter_inline_u128_segment(
                                    &fixed_keys[start_pos..],
                                    inline.key_mask,
                                );
                            }
                            Ok(())
                        });
                        bufs.fixed_keys = fixed_keys;
                        bufs.u128_khs = khs;
                        res?;
                    }
                } else if state.is_scattered() {
                    let fixed_keys = std::mem::take(&mut bufs.fixed_keys);
                    bufs.hashes_computed = bufs.hashes_computed.saturating_add(fixed_keys.len());
                    let res: DataFusionResult<()> = (|| {
                        let (resolved, work) =
                            bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
                        state.scatter_fixed_segment_fused(&fixed_keys, resolved, scratch, work);
                        Ok(())
                    })();
                    bufs.fixed_keys = fixed_keys;
                    res?;
                } else {
                    let mut khs = std::mem::take(&mut bufs.u128_khs);
                    khs.clear();
                    khs.reserve(bufs.fixed_keys.len());
                    for &k in &bufs.fixed_keys {
                        khs.push((k, k.hash_fixed()));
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
                    bufs.u128_khs = khs;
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
            Self::RowBytes { schema, state } => {
                let mut khs = std::mem::take(&mut bufs.str_khs);
                let encode_res = if let Some(composite) = &schema.composite {
                    let mut fixed_keys = std::mem::take(&mut bufs.fixed_keys);
                    let r = composite::encode_composite_segment(
                        composite,
                        seg,
                        scratch,
                        &mut fixed_keys,
                        &mut khs,
                    );
                    bufs.fixed_keys = fixed_keys;
                    r
                } else {
                    let converter = if let Some(c) = bufs.row_converter.as_ref() {
                        c
                    } else {
                        bufs.row_converter = Some(schema.converter()?);
                        bufs.row_converter.as_ref().expect("just initialized")
                    };
                    let keys = schema.encode_segment(seg, converter, scratch.arena, scratch.ctx)?;
                    khs.clear();
                    khs.reserve(keys.len());
                    let empty_store = StrStore::single(&[], scratch.arena.as_slice());
                    for gs in keys {
                        let h = empty_store.hash_with(gs, scratch.hasher);
                        khs.push((HashedGermanStr::new(gs, h), h));
                    }
                    Ok(())
                };
                let res: DataFusionResult<()> = encode_res.and_then(|()| {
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
                });
                bufs.str_khs = khs;
                res?;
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

/// Ingests one segment for `FixedU32`, using direct-indexed [`DenseU32Table`]
/// L2 mode when keys fit in the bounded dense range and falling back cleanly
/// (once, mid-segment if needed) to [`WorkerKeyState<u32>`] hash/scatter mode.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if key packing, scatter
/// column resolution, or distinct stream ingestion fails.
fn ingest_fixed_u32_segment(
    state: &mut WorkerKeyState<u32>,
    dense: &mut DenseU32Mode,
    schema: &FixedKeySchema,
    plan: (&DecodedSegment, &[AggKind], &ScatterSpec),
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<()> {
    let (seg, aggs, scatter_spec) = plan;
    if matches!(dense, DenseU32Mode::Hash) {
        let mut khs = std::mem::take(&mut bufs.u32_khs);
        let res = ingest_fixed_int_segment(state, schema, &mut khs, plan, scratch, bufs);
        bufs.u32_khs = khs;
        return res;
    }

    let mut u32_keys = std::mem::take(&mut bufs.u32_keys);
    let mut non_null_rows = std::mem::take(&mut bufs.row_indices_a);
    let mut null_rows = std::mem::take(&mut bufs.row_indices_b);
    let mut khs = std::mem::take(&mut bufs.u32_khs);
    u32_keys.clear();
    non_null_rows.clear();
    null_rows.clear();
    khs.clear();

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

        // Handle either full segment (if Pending->Hash) or out-of-range tail in Hash mode.
        if tail_start < u32_keys.len() {
            let tail_keys = &u32_keys[tail_start..];
            khs.clear();
            khs.reserve(tail_keys.len());
            for &k in tail_keys {
                khs.push((k, k.hash_fixed()));
            }
            bufs.hashes_computed = bufs.hashes_computed.saturating_add(khs.len());
            let (resolved, work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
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
            state.ingest_segment_selection(&khs, tail_sel, resolved, aggs, scratch, work);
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
    bufs.u32_khs = khs;
    res
}

/// Shared packing, single-column `NULL` splitting, fused scatter, and dense
/// ingestion flow for `FixedU32` and `FixedU64` workers.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if key packing, scatter
/// column resolution, or distinct stream ingestion fails.
fn ingest_fixed_int_segment<K: FixedIntKey>(
    state: &mut WorkerKeyState<K>,
    schema: &FixedKeySchema,
    khs: &mut Vec<(K, u64)>,
    plan: (&DecodedSegment, &[AggKind], &ScatterSpec),
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<()> {
    let (seg, aggs, scatter_spec) = plan;
    let has_nulls = schema.pack_segment_u128_with_nulls(
        seg,
        scratch.dict_cache,
        scratch.ctx,
        &mut bufs.fixed_keys,
        &mut bufs.key_valid_buf,
    )?;
    khs.clear();
    if has_nulls {
        let mut non_null_rows = std::mem::take(&mut bufs.row_indices_a);
        let mut null_rows = std::mem::take(&mut bufs.row_indices_b);
        non_null_rows.clear();
        null_rows.clear();
        khs.reserve(bufs.fixed_keys.len());
        non_null_rows.reserve(bufs.fixed_keys.len());
        for (r, &w) in bufs.fixed_keys.iter().enumerate() {
            let r32 = u32::try_from(r).expect("segment row fits in u32");
            if bufs.key_valid_buf[r] != 0 {
                let k = K::from_u128_word(w);
                khs.push((k, k.hash_fixed()));
                non_null_rows.push(r32);
            } else {
                null_rows.push(r32);
            }
        }
        bufs.hashes_computed = bufs.hashes_computed.saturating_add(khs.len());
        let res: DataFusionResult<()> = (|| {
            let (resolved, work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
            state.ingest_segment_selection(
                khs,
                RowSelection::Selected(&non_null_rows),
                resolved,
                aggs,
                scratch,
                work,
            );
            state.ingest_null_rows(&null_rows, resolved, aggs, scratch);
            Ok(())
        })();
        bufs.row_indices_a = non_null_rows;
        bufs.row_indices_b = null_rows;
        res
    } else if state.is_scattered() {
        let fixed_keys = std::mem::take(&mut bufs.fixed_keys);
        bufs.hashes_computed = bufs.hashes_computed.saturating_add(fixed_keys.len());
        let res: DataFusionResult<()> = (|| {
            let (resolved, work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
            state.scatter_fixed_segment_fused(&fixed_keys, resolved, scratch, work);
            Ok(())
        })();
        bufs.fixed_keys = fixed_keys;
        res
    } else {
        khs.reserve(bufs.fixed_keys.len());
        for &w in &bufs.fixed_keys {
            let k = K::from_u128_word(w);
            khs.push((k, k.hash_fixed()));
        }
        bufs.hashes_computed = bufs.hashes_computed.saturating_add(khs.len());
        let (resolved, work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
        state.ingest_segment_selection(khs, RowSelection::Dense, resolved, aggs, scratch, work);
        Ok(())
    }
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
/// or nullable), reusing its cached per-code `entry_hashes` without per-row
/// hashing or worker-local lazy hash tables.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if registering the
/// dictionary or unpacking FastLanes codes fails.
fn ingest_fixed_plus_str_flat_dict_count_only<E: FixedIntKey>(
    main: &mut WorkerKeyState<(u128, HashedGermanStr)>,
    es: &mut WorkerKeyState<E>,
    dict: DictSlice<'_>,
    flat_dict: (&crate::storage::file_cache::RetainedFlatDict, &[u64]),
    aggs: &[AggKind],
    scratch: &mut WorkerScratch<'_>,
    fixed_keys: &[u128],
) -> DataFusionResult<()> {
    let (retained, entry_hashes) = flat_dict;
    let (dict_slot, _) = scratch
        .shared_dicts
        .get_or_decode_varbinview(dict.values, scratch.ctx)?;
    if (dict_slot as usize) >= scratch.local_dicts.len() {
        *scratch.local_dicts = scratch.shared_dicts.snapshot();
    }
    let local_dicts: &[BorrowedDict] = scratch.local_dicts.as_slice();
    let arena: &StrArena = scratch.arena;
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
            visit_dict_codes(dict.codes, off, dict.len, scratch.ctx, |r, code| {
                let fixed = fixed_keys[r];
                let c32 = u32::try_from(code).expect("dict code fits in u32");
                match retained.get_bytes(c32) {
                    Some(b"") => push_es(E::from_u128_word(fixed)),
                    Some(bytes) => push_main(
                        fixed,
                        GermanStr::from_dict_entry(bytes, dict_slot, c32),
                        entry_hashes[code],
                    ),
                    None => push_main(fixed, GermanStr::NULL, STR_NULL_HASH),
                }
            })?;
        } else {
            visit_dict_codes(dict.codes, off, dict.len, scratch.ctx, |r, code| {
                let fixed = fixed_keys[r];
                if dict.codes_validity.value(off + r) {
                    let c32 = u32::try_from(code).expect("dict code fits in u32");
                    match retained.get_bytes(c32) {
                        Some(b"") => push_es(E::from_u128_word(fixed)),
                        Some(bytes) => push_main(
                            fixed,
                            GermanStr::from_dict_entry(bytes, dict_slot, c32),
                            entry_hashes[code],
                        ),
                        None => push_main(fixed, GermanStr::NULL, STR_NULL_HASH),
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
    } else if dict.codes_validity.all_true() {
        visit_dict_codes(dict.codes, off, dict.len, scratch.ctx, |r, code| {
            let fixed = fixed_keys[r];
            let c32 = u32::try_from(code).expect("dict code fits in u32");
            match retained.get_bytes(c32) {
                Some(b"") => {
                    let ek = E::from_u128_word(fixed);
                    es.ingest_count_only_row(ek, ek.hash_fixed(), aggs, local_dicts, arena);
                }
                Some(bytes) => {
                    let gs = GermanStr::from_dict_entry(bytes, dict_slot, c32);
                    let sh = entry_hashes[code];
                    let h = mix_u128(fixed) ^ sh.rotate_left(17);
                    main.ingest_count_only_row(
                        (fixed, HashedGermanStr::new(gs, sh)),
                        h,
                        aggs,
                        local_dicts,
                        arena,
                    );
                }
                None => {
                    let h = mix_u128(fixed) ^ STR_NULL_HASH.rotate_left(17);
                    main.ingest_count_only_row(
                        (fixed, HashedGermanStr::new(GermanStr::NULL, STR_NULL_HASH)),
                        h,
                        aggs,
                        local_dicts,
                        arena,
                    );
                }
            }
        })?;
    } else {
        visit_dict_codes(dict.codes, off, dict.len, scratch.ctx, |r, code| {
            let fixed = fixed_keys[r];
            if dict.codes_validity.value(off + r) {
                let c32 = u32::try_from(code).expect("dict code fits in u32");
                match retained.get_bytes(c32) {
                    Some(b"") => {
                        let ek = E::from_u128_word(fixed);
                        es.ingest_count_only_row(ek, ek.hash_fixed(), aggs, local_dicts, arena);
                    }
                    Some(bytes) => {
                        let gs = GermanStr::from_dict_entry(bytes, dict_slot, c32);
                        let sh = entry_hashes[code];
                        let h = mix_u128(fixed) ^ sh.rotate_left(17);
                        main.ingest_count_only_row(
                            (fixed, HashedGermanStr::new(gs, sh)),
                            h,
                            aggs,
                            local_dicts,
                            arena,
                        );
                    }
                    None => {
                        let h = mix_u128(fixed) ^ STR_NULL_HASH.rotate_left(17);
                        main.ingest_count_only_row(
                            (fixed, HashedGermanStr::new(GermanStr::NULL, STR_NULL_HASH)),
                            h,
                            aggs,
                            local_dicts,
                            arena,
                        );
                    }
                }
            } else {
                let h = mix_u128(fixed) ^ STR_NULL_HASH.rotate_left(17);
                main.ingest_count_only_row(
                    (fixed, HashedGermanStr::new(GermanStr::NULL, STR_NULL_HASH)),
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
