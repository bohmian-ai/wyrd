//! Phase B parallel completion and parallel-escape workers for
//! [`super::FusedUnorderedLimitExec`].

use std::collections::HashMap;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::Ordering as AtomicOrdering;

use arrow::array::RecordBatch;
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryPool, MemoryReservation};
use datafusion::object_store::ObjectStore;
use futures_util::{Stream, StreamExt as _};
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::StructArray;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx, VortexSessionExecute as _};
use vortex::encodings::fastlanes::{
    FL_CHUNK_SIZE, FastLanesChunkUnpack, PreparedPrimitive, PrimitiveTileScratch, TileValidity,
};
use vortex_datafusion::{VortexScanBatch, VortexSource};

use super::execution::{LimitWork, PhaseBWorkerOut};
#[cfg(test)]
use super::{ActiveWorkerGuard, PhaseBStats};
use super::{
    CANCEL_POLL_ROW_MASK, CompositeKeyVal, EscapeWorkerResult, FusedReservation,
    FusedUnorderedLimitSpec, LINEAR_PRIMARY_FILTER_MAX, LazySecondarySpan, LockedGroupMatcher,
    Morsel, MorselScheduler, PHASE_B_CLAIM_MAX_BYTES, PHASE_B_CLAIM_MAX_ROWS, PrimaryFilterInt,
    PrimaryFixedFilter, PrimaryTileScratch, RunningClaim, SharedProbeDictCache,
    SpanProbeDictResolver, UnorderedLimitSubstrateMetrics, VortexBatchStream,
    admit_and_decode_scan_batch, arrow_col_row_eq_key_val, arrow_varlen_byte_len, check_cancelled,
    composite_key_owned_bytes, extract_composite_key_val, file_scanned_bytes,
    hash_map_backing_bytes, peel_chunked_and_slice, peel_scan_batch, prepared_primitive_aux_bytes,
    read_arrow_i64, read_arrow_u64, reserve_count_entry, slice_validity, unwrap_prim_extension,
    unwrap_shared, vortex_col_row_eq_key_val,
};
use crate::fused::top_k_scan::elapsed_ns;
use crate::storage::dictionary::cache::CachedOpenedVortexFile;
use crate::vortex_scan::prepared_lanes::df_vortex_err;

/// Shared immutable state owned by every spawned Phase B parallel worker.
pub(super) struct PhaseBShared {
    /// Stealable morsel scheduler shared across workers.
    pub(super) scheduler: Arc<MorselScheduler>,
    /// Operator specification (`raw_schema`, `group_scan_cols`, etc.).
    pub(super) spec: Arc<FusedUnorderedLimitSpec>,
    /// Vortex source (possibly with pushed-down primary-key filter).
    pub(super) phase_b_source: Arc<VortexSource>,
    /// File scan config paired with `phase_b_source`.
    pub(super) phase_b_config: Arc<FileScanConfig>,
    /// Charge for the pushed-down primary predicate inside `phase_b_source`,
    /// held until the last worker drops this context; `None` without
    /// pushdown.
    pub(super) _pushdown_res: Option<FusedReservation>,
    /// Locked candidate group matcher shared read-only across workers.
    pub(super) matcher: Arc<LockedGroupMatcher>,
    /// Object store backing the selected Vortex files.
    pub(super) object_store: Arc<dyn ObjectStore>,
    /// Shared probe dictionary cache across Phase B workers.
    pub(super) shared_dicts: Arc<SharedProbeDictCache>,
    /// Query memory pool governing worker reservations.
    pub(super) pool: Arc<dyn MemoryPool>,
    /// Substrate diagnostic metric handles.
    pub(super) substrate: UnorderedLimitSubstrateMetrics,
    /// Whether work diagnostics are enabled for this execution.
    pub(super) diag_enabled: bool,
    /// Optional attempt cancellation token.
    pub(super) attempt_cancel: Option<CancellationToken>,
}

/// Shared immutable state owned by every spawned parallel-escape worker.
pub(super) struct EscapeWorkerShared {
    /// Stealable morsel scheduler shared across workers.
    pub(super) scheduler: Arc<MorselScheduler>,
    /// Operator specification (`limit`, `raw_schema`, `group_scan_cols`).
    pub(super) spec: Arc<FusedUnorderedLimitSpec>,
    /// Object store backing the selected Vortex files.
    pub(super) object_store: Arc<dyn ObjectStore>,
    /// Query memory pool governing worker reservations.
    pub(super) pool: Arc<dyn MemoryPool>,
    /// Substrate diagnostic metric handles.
    pub(super) substrate: UnorderedLimitSubstrateMetrics,
    /// Optional attempt cancellation token.
    pub(super) attempt_cancel: Option<CancellationToken>,
    /// Test-only instrumentation counters for overlap verification.
    #[cfg(test)]
    pub(super) stats: Arc<PhaseBStats>,
}

/// Per-worker mutable scan state for Phase B completion.
///
/// Keeping [`PrimaryTileScratch`] outside this struct allows typed tile
/// decoding methods to borrow `&mut self` and `&mut PrimitiveTileScratch<T>`
/// cleanly without aliasing.
struct PhaseBScanState<'a> {
    /// Raw file scan schema for Arrow fallback decoding.
    raw_schema: &'a SchemaRef,
    /// Locked candidate group matcher.
    matcher: &'a LockedGroupMatcher,
    /// Per-worker group counts aligned with `matcher.locked_keys`.
    local_counts: Vec<i64>,
    /// Span-scoped dictionary probe resolver retired after every span.
    resolver: SpanProbeDictResolver,
    /// Vortex execution context owned by this worker (declared before
    /// `_pco_scratch_res` so pooled workspaces drop before releasing pool bytes).
    ctx: ExecutionCtx,
    /// Optional reservation covering the worker-local `PcoScratchPool`.
    _pco_scratch_res: Option<MemoryReservation>,
    /// Governed worker memory reservation.
    worker_res: FusedReservation,
    /// Baseline bytes for `local_counts` plus tile scratch.
    base_bytes: usize,
    /// Optional attempt cancellation token.
    cancel: Option<&'a CancellationToken>,
    /// Execution-local counters and `(fixed_first, general)` batch counts when diagnostics are enabled.
    work: Option<(LimitWork, u64, u64)>,
}

/// Records one primary-key hit for `local_r`, either incrementing the sole
/// candidate's count directly when there are no secondary columns or appending
/// `local_r` to `matched_local_rows` for secondary verification.
#[inline]
fn record_primary_cands(
    cands: &[usize],
    has_secondary: bool,
    local_r: usize,
    local_counts: &mut [i64],
    matched_local_rows: &mut [u16; FL_CHUNK_SIZE],
    matched_len: &mut usize,
) {
    if !has_secondary {
        if let Some(&slot) = cands.first() {
            local_counts[slot] = local_counts[slot].saturating_add(1);
        }
    } else if !cands.is_empty() {
        matched_local_rows[*matched_len] = u16::try_from(local_r).unwrap_or(u16::MAX);
        *matched_len += 1;
    }
}

/// Scans an all-null tile against `filter`, updating `local_counts` or
/// `matched_local_rows` and returning the matched row count.
fn scan_all_null_tile(
    tile_len: usize,
    filter: &PrimaryFixedFilter,
    matcher: &LockedGroupMatcher,
    local_counts: &mut [i64],
    matched_local_rows: &mut [u16; FL_CHUNK_SIZE],
) -> usize {
    if !filter.has_null() {
        #[cfg(test)]
        matcher
            .stats
            .rows_rejected_on_fixed_key
            .fetch_add(tile_len, AtomicOrdering::Relaxed);
        return 0;
    }
    let cands = filter.null_groups();
    if matcher.secondary_positions.is_empty() {
        if let Some(&slot) = cands.first() {
            local_counts[slot] =
                local_counts[slot].saturating_add(i64::try_from(tile_len).unwrap_or(i64::MAX));
        }
        0
    } else if !cands.is_empty() {
        for (idx, dst) in matched_local_rows.iter_mut().take(tile_len).enumerate() {
            *dst = u16::try_from(idx).unwrap_or(u16::MAX);
        }
        tile_len
    } else {
        0
    }
}

/// Locked primary values narrowed once per prepared span to the span's
/// physical tile width `T`, so tile membership is a branchless compare of
/// every row against every key that the compiler vectorizes in `T`'s lanes.
///
/// Values outside `T`'s range are dropped: no row of width `T` can equal them.
/// Only sets of at most [`LINEAR_PRIMARY_FILTER_MAX`] distinct values are
/// narrowed; larger sets keep the filter's hashed lookup.
pub(super) struct LaneKeys<T> {
    /// Narrowed locked values; only `keys[..len]` are live.
    keys: [T; LINEAR_PRIMARY_FILTER_MAX],
    /// Number of live narrowed keys.
    len: usize,
}

impl<T: Copy + Default + PartialEq + TryFrom<i64> + TryFrom<u64>> LaneKeys<T> {
    /// Narrows the distinct non-null locked values of `filter` to `T`, or
    /// returns `None` when the set exceeds [`LINEAR_PRIMARY_FILTER_MAX`].
    pub(super) fn narrow(filter: &PrimaryFixedFilter) -> Option<Self> {
        let lane = Self {
            keys: [T::default(); LINEAR_PRIMARY_FILTER_MAX],
            len: 0,
        };
        match filter {
            PrimaryFixedFilter::Signed { values, .. } => {
                lane.extend(values.len(), values.iter().map(|&v| T::try_from(v).ok()))
            }
            PrimaryFixedFilter::Unsigned { values, .. } => {
                lane.extend(values.len(), values.iter().map(|&v| T::try_from(v).ok()))
            }
        }
    }

    /// Appends every representable value of `narrowed`, which yields exactly
    /// the filter's `count` locked values (`None` for one outside `T`'s
    /// range). A set larger than [`LINEAR_PRIMARY_FILTER_MAX`] returns `None`
    /// before any key is stored, so the live keys always fit the fixed array.
    ///
    /// # Panics
    ///
    /// Panics if `narrowed` yields more representable values than
    /// [`LINEAR_PRIMARY_FILTER_MAX`], i.e. more than its declared `count`.
    fn extend(mut self, count: usize, narrowed: impl Iterator<Item = Option<T>>) -> Option<Self> {
        if count > LINEAR_PRIMARY_FILTER_MAX {
            return None;
        }
        for key in narrowed.flatten() {
            self.keys[self.len] = key;
            self.len += 1;
        }
        Some(self)
    }

    /// Sets `hits[r]` exactly when `values[r]` equals a live key, ignoring
    /// validity; `hits[values.len()..]` is left untouched.
    ///
    /// # Panics
    ///
    /// Panics if `hits` is shorter than `values`; callers pass a full
    /// `FL_CHUNK_SIZE` hit buffer for tiles of at most `FL_CHUNK_SIZE` rows.
    pub(super) fn mark_hits(&self, values: &[T], hits: &mut [bool]) {
        let hits = &mut hits[..values.len()];
        hits.fill(false);
        for &key in &self.keys[..self.len] {
            for (hit, &v) in hits.iter_mut().zip(values) {
                *hit |= v == key;
            }
        }
    }
}

/// Scans one decoded primitive tile against `filter`, updating `local_counts`
/// directly when there are no secondary columns or recording matching local
/// row indices into `matched_local_rows` otherwise.
///
/// Membership uses the branchless `lane` compare when the locked set was
/// narrowed, else the filter's hashed lookup; both are exact.
///
/// `values` is one decoded tile of at most `FL_CHUNK_SIZE` rows, a
/// [`TileValidity::Mask`] covers at least `values.len()` rows, `local_counts`
/// holds one slot per locked group, and the returned count of indices
/// written to `matched_local_rows` never exceeds `values.len()`.
///
/// # Panics
///
/// Panics if `values` is longer than `FL_CHUNK_SIZE`, a validity mask is
/// shorter than `values`, or a filter group indexes past `local_counts`.
fn scan_primary_tile_matches<T>(
    (values, validity): (&[T], TileValidity<'_>),
    (filter, lane): (&PrimaryFixedFilter, Option<&LaneKeys<T>>),
    matcher: &LockedGroupMatcher,
    local_counts: &mut [i64],
    matched_local_rows: &mut [u16; FL_CHUNK_SIZE],
) -> usize
where
    T: FastLanesChunkUnpack + PrimaryFilterInt + Default + PartialEq + TryFrom<i64> + TryFrom<u64>,
{
    let has_null = filter.has_null();
    let has_secondary = !matcher.secondary_positions.is_empty();
    let mut matched_len = 0_usize;
    if matches!(validity, TileValidity::AllNull) {
        return scan_all_null_tile(
            values.len(),
            filter,
            matcher,
            local_counts,
            matched_local_rows,
        );
    }
    let mut hits = [false; FL_CHUNK_SIZE];
    match lane {
        Some(lane) => lane.mark_hits(values, &mut hits),
        None => {
            for (hit, &v) in hits.iter_mut().zip(values) {
                *hit = v.matches_filter(filter);
            }
        }
    }
    let mask = match validity {
        TileValidity::Mask(mask) => Some(mask),
        _ => None,
    };
    if !hits[..values.len()].contains(&true) && (mask.is_none() || !has_null) {
        #[cfg(test)]
        matcher
            .stats
            .rows_rejected_on_fixed_key
            .fetch_add(values.len(), AtomicOrdering::Relaxed);
        return 0;
    }
    #[cfg(test)]
    let mut rejected = 0usize;
    for (local_r, (&raw_v, &hit)) in values.iter().zip(&hits).enumerate() {
        let is_valid = mask.is_none_or(|m| m[local_r]);
        let cands = if is_valid && hit {
            raw_v.filter_groups(filter)
        } else if !is_valid && has_null {
            filter.null_groups()
        } else {
            #[cfg(test)]
            {
                rejected += 1;
            }
            continue;
        };
        record_primary_cands(
            cands,
            has_secondary,
            local_r,
            local_counts,
            matched_local_rows,
            &mut matched_len,
        );
    }
    #[cfg(test)]
    matcher
        .stats
        .rows_rejected_on_fixed_key
        .fetch_add(rejected, AtomicOrdering::Relaxed);
    matched_len
}

impl PhaseBScanState<'_> {
    /// Attempts to consume one primary fixed-width integer column span via
    /// [`PreparedPrimitive`] tiles, rejecting non-matching rows in L1 before
    /// touching any secondary string/binary column.
    ///
    /// Returns `Ok(true)` if the span was consumed via prepared tiles, or
    /// `Ok(false)` if the encoding is unsupported and requires fallback.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, Vortex decoding failure,
    /// or memory-pool exhaustion.
    fn try_consume_primary_tile<T>(
        &mut self,
        (array, ancestor, local_start): (&VortexArrayRef, &Validity, usize),
        filter: &PrimaryFixedFilter,
        lazy_sec: &mut LazySecondarySpan<'_>,
        tile_scratch: &mut PrimitiveTileScratch<T>,
    ) -> DataFusionResult<bool>
    where
        T: FastLanesChunkUnpack
            + PrimaryFilterInt
            + Default
            + PartialEq
            + TryFrom<i64>
            + TryFrom<u64>,
    {
        let aux_bytes = prepared_primitive_aux_bytes::<T>(array, ancestor);
        self.worker_res
            .sync(self.base_bytes.saturating_add(aux_bytes))?;
        let ancestors = std::slice::from_ref(ancestor);
        let Some(prepared) =
            PreparedPrimitive::<T>::try_new(array.clone(), ancestors, &mut self.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        else {
            self.worker_res.sync(self.base_bytes)?;
            return Ok(false);
        };

        let len = prepared.len();
        let lane = LaneKeys::<T>::narrow(filter);
        let mut row = 0_usize;
        let mut matched_local_rows = [0_u16; FL_CHUNK_SIZE];
        while row < len {
            check_cancelled(self.cancel)?;
            let end = (row + FL_CHUNK_SIZE).min(len);
            let run_tile = || -> DataFusionResult<usize> {
                let tile = prepared
                    .decode_tile(row..end, tile_scratch)
                    .map_err(df_vortex_err)?;
                #[cfg(test)]
                self.matcher
                    .stats
                    .prepared_tiles
                    .fetch_add(1, AtomicOrdering::Relaxed);
                Ok(scan_primary_tile_matches(
                    (tile.values, tile.validity),
                    (filter, lane.as_ref()),
                    self.matcher,
                    &mut self.local_counts,
                    &mut matched_local_rows,
                ))
            };
            #[cfg(any(test, feature = "test-support"))]
            let matched_len = super::super::worker_span::run_in_worker_hot_loop_scope(run_tile)?;
            #[cfg(not(any(test, feature = "test-support")))]
            let matched_len = {
                let mut run_tile = run_tile;
                run_tile()?
            };

            if matched_len > 0 {
                let tile = prepared
                    .decode_tile(row..end, tile_scratch)
                    .map_err(df_vortex_err)?;
                for &local_r_u16 in &matched_local_rows[..matched_len] {
                    let local_r = usize::from(local_r_u16);
                    let is_valid = match tile.validity {
                        TileValidity::AllNull => false,
                        TileValidity::AllValid => true,
                        TileValidity::Mask(mask) => mask[local_r],
                    };
                    let cands = if is_valid {
                        tile.values[local_r].filter_groups(filter)
                    } else {
                        filter.null_groups()
                    };
                    lazy_sec.verify_and_count(
                        local_start + row + local_r,
                        cands,
                        self.matcher,
                        &mut self.local_counts,
                        &mut self.resolver,
                        &mut self.ctx,
                    )?;
                }
            }
            row = end;
        }
        drop(prepared);
        self.worker_res.sync(self.base_bytes)?;
        Ok(true)
    }

    /// Dispatches a sliced, unwrapped primary column span to the typed
    /// [`Self::try_consume_primary_tile`] specialization matching `tile_scratch`.
    ///
    /// # Errors
    ///
    /// Propagates prepared-tile decoding, cancellation, and reservation errors.
    fn dispatch_primary_tile(
        &mut self,
        span: (&VortexArrayRef, &Validity, usize),
        filter: &PrimaryFixedFilter,
        lazy_sec: &mut LazySecondarySpan<'_>,
        tile_scratch: &mut PrimaryTileScratch,
    ) -> DataFusionResult<bool> {
        match tile_scratch {
            PrimaryTileScratch::I8(ts) => {
                self.try_consume_primary_tile::<i8>(span, filter, lazy_sec, ts)
            }
            PrimaryTileScratch::I16(ts) => {
                self.try_consume_primary_tile::<i16>(span, filter, lazy_sec, ts)
            }
            PrimaryTileScratch::I32(ts) => {
                self.try_consume_primary_tile::<i32>(span, filter, lazy_sec, ts)
            }
            PrimaryTileScratch::I64(ts) => {
                self.try_consume_primary_tile::<i64>(span, filter, lazy_sec, ts)
            }
            PrimaryTileScratch::U8(ts) => {
                self.try_consume_primary_tile::<u8>(span, filter, lazy_sec, ts)
            }
            PrimaryTileScratch::U16(ts) => {
                self.try_consume_primary_tile::<u16>(span, filter, lazy_sec, ts)
            }
            PrimaryTileScratch::U32(ts) => {
                self.try_consume_primary_tile::<u32>(span, filter, lazy_sec, ts)
            }
            PrimaryTileScratch::U64(ts) => {
                self.try_consume_primary_tile::<u64>(span, filter, lazy_sec, ts)
            }
            PrimaryTileScratch::None => Ok(false),
        }
    }

    /// Consumes a Vortex chunk in Phase B using fixed-key-first prepared tiles
    /// with per-sub-span Arrow fallback, retiring span-scoped dictionaries
    /// after every outer span.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, Vortex decoding, reservation, and fallback
    /// Arrow execution errors.
    fn consume_vortex_fixed_first(
        &mut self,
        chunk: &VortexArrayRef,
        filter: &PrimaryFixedFilter,
        tile_scratch: &mut PrimaryTileScratch,
    ) -> DataFusionResult<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        let mut outer_spans = Vec::new();
        peel_chunked_and_slice(chunk, 0, chunk.len(), 0, &mut outer_spans);
        let mut col_spans = Vec::new();

        for (leaf, base_off, base_len, _) in outer_spans {
            if base_len == 0 {
                continue;
            }
            check_cancelled(self.cancel)?;
            let struct_arr = leaf
                .clone()
                .execute::<StructArray>(&mut self.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let struct_validity = struct_arr
                .as_ref()
                .validity()
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let base_ancestor = if base_off == 0 && base_len == struct_arr.len() {
                struct_validity
            } else {
                slice_validity(&struct_validity, base_off, base_len)?
            };

            col_spans.clear();
            peel_chunked_and_slice(
                struct_arr.unmasked_field(filter.scan_col()),
                base_off,
                base_len,
                0,
                &mut col_spans,
            );

            let mut lazy_sec =
                LazySecondarySpan::new(&leaf, (base_off, base_len), self.worker_res.new_empty());
            let span_res = self.consume_outer_span_col_spans(
                (&leaf, base_off, base_len, &base_ancestor),
                &col_spans,
                filter,
                &mut lazy_sec,
                tile_scratch,
            );
            self.resolver.retire_span();
            span_res?;
        }
        Ok(())
    }

    /// Consumes all peeled primary column sub-spans within one outer struct
    /// span, falling back to Arrow decoding for any single sub-span declined
    /// by prepared-tile execution.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, slicing, decoding, and reservation errors.
    fn consume_outer_span_col_spans(
        &mut self,
        (leaf, base_off, base_len, base_ancestor): (&VortexArrayRef, usize, usize, &Validity),
        col_spans: &[(VortexArrayRef, usize, usize, usize)],
        filter: &PrimaryFixedFilter,
        lazy_sec: &mut LazySecondarySpan<'_>,
        tile_scratch: &mut PrimaryTileScratch,
    ) -> DataFusionResult<()> {
        for &(ref col_leaf, span_off, span_len, local_start) in col_spans {
            if span_len == 0 {
                continue;
            }
            check_cancelled(self.cancel)?;
            let span_ancestor = if local_start == 0 && span_len == base_len {
                base_ancestor.clone()
            } else {
                slice_validity(base_ancestor, local_start, span_len)?
            };
            let sliced_col = if span_off == 0 && span_len == col_leaf.len() {
                col_leaf.clone()
            } else {
                col_leaf
                    .slice(span_off..span_off + span_len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            let unwrapped = unwrap_prim_extension(unwrap_shared(sliced_col));
            let c0 = self.work.as_ref().map(|_| std::time::Instant::now());
            let consumed = self.dispatch_primary_tile(
                (&unwrapped, &span_ancestor, local_start),
                filter,
                lazy_sec,
                tile_scratch,
            )?;
            if let (Some(t), Some((w, _, _))) = (c0, self.work.as_mut()) {
                w.consume_ns = w.consume_ns.saturating_add(elapsed_ns(t));
            }
            if !consumed {
                let sub_leaf = if base_off + local_start == 0 && span_len == leaf.len() {
                    leaf.clone()
                } else {
                    leaf.slice(base_off + local_start..base_off + local_start + span_len)
                        .map_err(|e| DataFusionError::External(Box::new(e)))?
                };
                let d0 = self.work.as_ref().map(|_| std::time::Instant::now());
                let decoded = admit_and_decode_scan_batch(
                    VortexScanBatch::Vortex(sub_leaf),
                    self.raw_schema,
                    &mut self.ctx,
                    &mut self.worker_res,
                    self.base_bytes,
                )?;
                if let (Some(t), Some((w, _, _))) = (d0, self.work.as_mut()) {
                    w.decode_ns = w.decode_ns.saturating_add(elapsed_ns(t));
                }
                if let Some((rb, _batch_bytes)) = decoded {
                    let c1 = self.work.as_ref().map(|_| std::time::Instant::now());
                    consume_arrow_batch_fixed_first(
                        &rb,
                        filter,
                        self.matcher,
                        &mut self.local_counts,
                        self.cancel,
                    )?;
                    if let (Some(t), Some((w, _, _))) = (c1, self.work.as_mut()) {
                        w.consume_ns = w.consume_ns.saturating_add(elapsed_ns(t));
                    }
                    drop(rb);
                    self.worker_res.sync_exact(self.base_bytes)?;
                }
            }
        }
        Ok(())
    }

    /// Consumes a scan batch when no fixed-width primary filter exists,
    /// probing every group column directly from peeled Vortex segments.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, segment peeling, and column comparison errors.
    fn consume_batch_general(&mut self, scan_batch: VortexScanBatch) -> DataFusionResult<()> {
        let needed_cols: Vec<usize> = self
            .matcher
            .group_scan_cols
            .iter()
            .map(|&(scan_col, _)| scan_col)
            .collect();
        let d0 = self.work.as_ref().map(|_| std::time::Instant::now());
        let segs = peel_scan_batch(scan_batch, &needed_cols, &mut self.ctx)?;
        if let (Some(t), Some((w, _, _))) = (d0, self.work.as_mut()) {
            w.decode_ns = w.decode_ns.saturating_add(elapsed_ns(t));
        }
        let c0 = self.work.as_ref().map(|_| std::time::Instant::now());
        for seg in &segs {
            let seg_res: DataFusionResult<()> = (|| {
                for row in 0..seg.len {
                    if (row & CANCEL_POLL_ROW_MASK) == 0 {
                        check_cancelled(self.cancel)?;
                    }
                    'group: for (slot, key) in self.matcher.locked_keys.iter().enumerate() {
                        for (pos, (_, dt)) in self.matcher.group_scan_cols.iter().enumerate() {
                            if !vortex_col_row_eq_key_val(
                                &seg.columns[pos],
                                dt,
                                row,
                                &key[pos],
                                &mut self.resolver,
                                &mut self.ctx,
                            )? {
                                continue 'group;
                            }
                        }
                        self.local_counts[slot] = self.local_counts[slot].saturating_add(1);
                        break;
                    }
                }
                Ok(())
            })();
            self.resolver.retire_span();
            seg_res?;
        }
        if let (Some(t), Some((w, _, _))) = (c0, self.work.as_mut()) {
            w.consume_ns = w.consume_ns.saturating_add(elapsed_ns(t));
        }
        Ok(())
    }

    /// Processes one `VortexScanBatch` in Phase B using fixed-key-first
    /// prepared tiles when available, or borrowed zero-allocation probing on
    /// fallback.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, Vortex decoding,
    /// memory-pool exhaustion, or Arrow fallback failure.
    fn consume_batch(
        &mut self,
        batch: VortexScanBatch,
        tile_scratch: &mut PrimaryTileScratch,
    ) -> DataFusionResult<()> {
        check_cancelled(self.cancel)?;
        let has_work = self.work.is_some();
        let (rows, is_fixed) = match (&self.matcher.primary_fixed, batch) {
            (Some(filter), VortexScanBatch::Vortex(chunk)) => {
                let n = if has_work { chunk.len() } else { 0 };
                self.consume_vortex_fixed_first(&chunk, filter, tile_scratch)?;
                (n, true)
            }
            (Some(filter), VortexScanBatch::Arrow(rb)) => {
                let n = if has_work { rb.num_rows() } else { 0 };
                let batch_bytes = rb.get_array_memory_size();
                self.worker_res
                    .sync_exact(self.base_bytes.saturating_add(batch_bytes))?;
                let c0 = self.work.as_ref().map(|_| std::time::Instant::now());
                consume_arrow_batch_fixed_first(
                    &rb,
                    filter,
                    self.matcher,
                    &mut self.local_counts,
                    self.cancel,
                )?;
                if let (Some(t), Some((w, _, _))) = (c0, self.work.as_mut()) {
                    w.consume_ns = w.consume_ns.saturating_add(elapsed_ns(t));
                }
                drop(rb);
                self.worker_res.sync_exact(self.base_bytes)?;
                (n, true)
            }
            (None, scan_batch) => {
                let n = if has_work {
                    match &scan_batch {
                        VortexScanBatch::Vortex(a) => a.len(),
                        VortexScanBatch::Arrow(rb) => rb.num_rows(),
                    }
                } else {
                    0
                };
                self.consume_batch_general(scan_batch)?;
                (n, false)
            }
        };
        if let Some((w, fixed, general)) = self.work.as_mut() {
            w.decoded_rows = w
                .decoded_rows
                .saturating_add(u64::try_from(rows).unwrap_or(u64::MAX));
            if is_fixed {
                *fixed = fixed.saturating_add(1);
            } else {
                *general = general.saturating_add(1);
            }
        }
        Ok(())
    }

    /// Drains every batch from `stream` into `self.local_counts` while
    /// honoring cancellation and tracking worker scratch against
    /// `self.worker_res`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, scan/decode failure, or
    /// memory-pool exhaustion.
    async fn drain_stream<S>(
        &mut self,
        stream: &mut S,
        tile_scratch: &mut PrimaryTileScratch,
    ) -> DataFusionResult<usize>
    where
        S: Stream<Item = DataFusionResult<VortexScanBatch>> + Unpin,
    {
        let mut segments_scanned = 0usize;
        loop {
            let next_item = next_stream_item_cancellable(stream, self.cancel).await?;
            let Some(item) = next_item else {
                break;
            };
            let batch = item?;
            segments_scanned = segments_scanned.saturating_add(1);
            #[cfg(test)]
            let _active_guard = ActiveWorkerGuard::enter(&self.matcher.stats).await;
            #[cfg(test)]
            self.matcher.stats.phase_b_rows_received.fetch_add(
                match &batch {
                    VortexScanBatch::Vortex(arr) => arr.len(),
                    VortexScanBatch::Arrow(rb) => rb.num_rows(),
                },
                AtomicOrdering::Relaxed,
            );
            self.consume_batch(batch, tile_scratch)?;
            self.worker_res.sync(self.base_bytes)?;
        }
        Ok(segments_scanned)
    }
}

/// Polls the next item from `stream`, racing biased against `cancel` when
/// present.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` fires before the stream
/// yields.
pub(super) async fn next_stream_item_cancellable<S>(
    stream: &mut S,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<Option<DataFusionResult<VortexScanBatch>>>
where
    S: Stream<Item = DataFusionResult<VortexScanBatch>> + Unpin,
{
    match cancel {
        Some(token) => tokio::select! {
            biased;
            () = token.cancelled() => {
                Err(DataFusionError::Execution("query cancelled".to_owned()))
            }
            item = stream.next() => Ok(item),
        },
        None => Ok(stream.next().await),
    }
}

/// Consumes an Arrow [`RecordBatch`] in Phase B using fixed-key-first
/// rejection before borrowing secondary columns.
///
/// # Errors
///
/// Returns [`DataFusionError`] if cancellation triggers or column decoding /
/// comparison fails.
fn consume_arrow_batch_fixed_first(
    rb: &RecordBatch,
    filter: &PrimaryFixedFilter,
    matcher: &LockedGroupMatcher,
    local_counts: &mut [i64],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let prim_col = rb.column(filter.scan_col()).as_ref();
    let has_null = filter.has_null();
    let single_col = matcher.secondary_positions.is_empty();

    let mut run_rows = || -> DataFusionResult<()> {
        #[cfg(test)]
        let mut passed = 0_usize;
        for row in 0..rb.num_rows() {
            if (row & CANCEL_POLL_ROW_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            let cands: &[usize] = if prim_col.is_null(row) {
                if !has_null {
                    continue;
                }
                filter.null_groups()
            } else {
                match filter {
                    PrimaryFixedFilter::Signed { dt, .. } => {
                        let v = read_arrow_i64(prim_col, dt, row)?;
                        if !filter.contains_i64(v) {
                            continue;
                        }
                        filter.groups_for_i64(v)
                    }
                    PrimaryFixedFilter::Unsigned { dt, .. } => {
                        let v = read_arrow_u64(prim_col, dt, row)?;
                        if !filter.contains_u64(v) {
                            continue;
                        }
                        filter.groups_for_u64(v)
                    }
                }
            };
            if cands.is_empty() {
                continue;
            }
            #[cfg(test)]
            {
                passed += 1;
            }
            if single_col {
                let slot = cands[0];
                local_counts[slot] = local_counts[slot].saturating_add(1);
                continue;
            }
            #[cfg(test)]
            matcher
                .stats
                .secondary_probes
                .fetch_add(1, AtomicOrdering::Relaxed);
            'cand: for &g in cands {
                let key = &matcher.locked_keys[g];
                for &pos in &matcher.secondary_positions {
                    let (scan_col, ref dt) = matcher.group_scan_cols[pos];
                    if !arrow_col_row_eq_key_val(rb.column(scan_col).as_ref(), dt, row, &key[pos])?
                    {
                        continue 'cand;
                    }
                }
                local_counts[g] = local_counts[g].saturating_add(1);
                break;
            }
        }
        #[cfg(test)]
        matcher
            .stats
            .rows_rejected_on_fixed_key
            .fetch_add(rb.num_rows() - passed, AtomicOrdering::Relaxed);
        Ok(())
    };
    #[cfg(any(test, feature = "test-support"))]
    if rb.num_rows() > 0 {
        return super::super::worker_span::run_in_worker_hot_loop_scope(run_rows);
    }
    run_rows()
}

/// Opens the range `file` of file group `group_idx` through `range_opener`
/// with biased cancellation, releasing any retained file handle immediately
/// if `cancel` fires.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or scan-opening failure.
pub(super) async fn open_morsel_range_cancellable(
    range_opener: &mut crate::vortex_scan::LiveScanRangeOpener,
    source: &VortexSource,
    store: &Arc<dyn ObjectStore>,
    config: &FileScanConfig,
    (group_idx, file): (usize, &PartitionedFile),
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<(crate::vortex_scan::LiveScanBatchStream, bool)> {
    let result = match cancel {
        Some(token) => tokio::select! {
            biased;
            () = token.cancelled() => {
                Err(DataFusionError::Execution("query cancelled".to_owned()))
            }
            res = range_opener.open_range(source, store, config, group_idx, file.clone()) => res,
        },
        None => {
            range_opener
                .open_range(source, store, config, group_idx, file.clone())
                .await
        }
    };
    if result.is_err() {
        range_opener.release();
    }
    result
}

/// Returns the next bounded contiguous Phase B morsel for `worker_idx`,
/// advancing `claim` by up to [`PHASE_B_CLAIM_MAX_ROWS`] rows or
/// [`PHASE_B_CLAIM_MAX_BYTES`] bytes and replacing it through
/// [`MorselScheduler::claim_for_worker`] once it drains.
///
/// Spans never cross a scheduler segment, so non-contiguous access ranges
/// stay separate, and the unstarted suffix of `claim` stays stealable.
pub(super) fn next_phase_b_morsel(
    scheduler: &Arc<MorselScheduler>,
    worker_idx: usize,
    claim: &mut Option<RunningClaim>,
) -> Option<Morsel> {
    loop {
        if let Some(active) = claim.as_ref()
            && let Some(morsel) =
                active.next_bounded_morsel(PHASE_B_CLAIM_MAX_ROWS, PHASE_B_CLAIM_MAX_BYTES)
        {
            return Some(morsel);
        }
        drop(claim.take());
        *claim = MorselScheduler::claim_for_worker(scheduler, worker_idx);
        claim.as_ref()?;
    }
}

/// Resolves `file`'s resident opened entry and the file-local position of
/// `filter`'s primary column without object-store IO: `None` while the file is
/// unresolved, and `Some((_, None))` on an immutable field-ID mismatch.
fn primary_column(
    shared: &PhaseBShared,
    filter: &PrimaryFixedFilter,
    file: &PartitionedFile,
) -> Option<(Arc<CachedOpenedVortexFile>, Option<usize>)> {
    let cached = crate::vortex_scan::lookup_cached_opened_vortex_file(
        shared.phase_b_source.vortex_session(),
        &shared.object_store,
        file,
    )?;
    let table_field = shared.spec.raw_schema.fields().get(filter.scan_col())?;
    let col = match file_column_name(table_field, cached.storage_schema()) {
        Some(name) => Some(
            cached
                .file()
                .footer()
                .dtype()
                .as_struct_fields_opt()?
                .find(name)?,
        ),
        None => None,
    };
    Some((cached, col))
}

/// Evaluates file-level exclusion from resident file facts (`None` retries
/// later; `Some(false)` retains permanently on immutable field-ID mismatch).
fn decide_file_exclusion(
    shared: &PhaseBShared,
    filter: &PrimaryFixedFilter,
    file: &PartitionedFile,
) -> Option<bool> {
    let (cached, col) = primary_column(shared, filter, file)?;
    let Some(col) = col else {
        return Some(false);
    };
    let index = cached.prepared_index()?.value();
    Some(filter.excludes_stats(&index.columns.get(col)?.file_stats, index.row_count))
}

/// Returns `true` when file or granule statistics prove `morsel` cannot
/// contain a locked primary key. Range verdicts are never cached in the census.
///
/// Granule statistics are acquired for the primary column alone, and only for
/// a row range its file facts did not already exclude.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if cancellation fires while
/// acquiring or walking granules.
async fn should_skip_morsel(shared: &PhaseBShared, morsel: &Morsel) -> DataFusionResult<bool> {
    let file = &morsel.file;
    if shared
        .matcher
        .excludes_file(file.object_meta.location.as_ref(), |filter| {
            decide_file_exclusion(shared, filter, file)
        })
    {
        return Ok(true);
    }
    let Some(filter) = shared.matcher.primary_fixed.as_ref() else {
        return Ok(false);
    };
    let Some(rows) = file
        .extensions
        .get::<vortex_datafusion::VortexAccessPlan>()
        .and_then(vortex_datafusion::VortexAccessPlan::row_range)
    else {
        return Ok(false);
    };
    let Some((cached, Some(col))) = primary_column(shared, filter, file) else {
        return Ok(false);
    };
    let Some(index) = cached.prepared_index().map(|entry| entry.value()) else {
        return Ok(false);
    };
    crate::vortex_scan::acquire_column_granules(
        shared.phase_b_source.vortex_session(),
        &shared.object_store,
        file,
        (index, col),
        shared.attempt_cancel.as_ref(),
    )
    .await?;
    index.columns.get(col).map_or(Ok(false), |stats| {
        filter.excludes_range(
            &stats.granules,
            rows,
            index.row_count,
            shared.attempt_cancel.as_ref(),
        )
    })
}

/// Resolves the file-local column name that stores `table_field` in a file
/// sealed with `storage_schema`, so footer statistics are read for the same
/// column the table field identifies.
///
/// When `table_field` carries Iceberg `PARQUET:field_id`, only the storage
/// field with that exact id matches: a renamed column still resolves to its
/// original name, and a reused name bound to a different id never does.
/// Without a field id the table name is used directly. Returns `None` when
/// identity cannot be established, and the caller must retain the file.
pub(super) fn file_column_name<'a>(
    table_field: &'a Field,
    storage_schema: &'a Schema,
) -> Option<&'a str> {
    use crate::tables::fields::PARQUET_FIELD_ID;
    let Some(id) = table_field.metadata().get(PARQUET_FIELD_ID) else {
        return Some(table_field.name());
    };
    storage_schema
        .fields()
        .iter()
        .find(|field| field.metadata().get(PARQUET_FIELD_ID) == Some(id))
        .map(|field| field.name().as_str())
}

/// Runs one Phase B parallel worker draining its seeded `initial_stream`
/// followed by bounded contiguous spans of `initial_claim` and later claims
/// from `shared.scheduler`.
///
/// Skips every span of a file the matcher's exclusion census proves holds no
/// locked group, without opening it. Pre-admits counter and tile-scratch
/// backing against [`FusedReservation`] BEFORE allocating.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, scan/decode error, or memory
/// pool exhaustion.
pub(super) async fn run_phase_b_worker(
    worker_idx: usize,
    mut initial_stream: Option<VortexBatchStream>,
    mut claim: Option<RunningClaim>,
    shared: Arc<PhaseBShared>,
) -> PhaseBWorkerOut {
    #[cfg(test)]
    let _worker_guard = shared.scheduler.enter_worker();
    let mut worker_res = FusedReservation::new("FusedUnorderedLimitExec[worker]", &shared.pool);
    let base_bytes = shared
        .matcher
        .num_groups()
        .saturating_mul(size_of::<i64>())
        .saturating_add(PrimaryTileScratch::required_bytes_for_filter(
            shared.matcher.primary_fixed.as_ref(),
        ));
    worker_res.sync(base_bytes)?;
    let local_counts = vec![0_i64; shared.matcher.num_groups()];
    let mut tile_scratch = PrimaryTileScratch::for_filter(shared.matcher.primary_fixed.as_ref());

    let vx_session = shared.phase_b_source.vortex_session().clone();
    let (pco_scratch_res, worker_session) =
        crate::vortex_scan::worker_session::create_worker_execution_session(
            &vx_session,
            &shared.pool,
            &format!("FusedUnorderedLimitExec[pco:{worker_idx}]"),
        );
    let ctx = worker_session.create_execution_ctx();
    drop(worker_session);
    let resolver = SpanProbeDictResolver::new(
        Arc::clone(&shared.shared_dicts),
        &shared.pool,
        "FusedUnorderedLimitExec[prim_dict_probe]",
    );
    let mut state = PhaseBScanState {
        raw_schema: &shared.spec.raw_schema,
        matcher: &shared.matcher,
        local_counts,
        resolver,
        ctx,
        _pco_scratch_res: pco_scratch_res,
        worker_res,
        base_bytes,
        cancel: shared.attempt_cancel.as_ref(),
        work: shared.diag_enabled.then(|| (LimitWork::default(), 0, 0)),
    };

    let mut range_opener = crate::vortex_scan::LiveScanRangeOpener::new();
    let (mut w_files_opened, mut w_scans_built, mut w_segments_scanned, mut w_bytes_read) =
        (0_usize, 0_usize, 0_usize, 0_usize);
    if let Some(mut stream) = initial_stream.take() {
        w_segments_scanned = w_segments_scanned
            .saturating_add(state.drain_stream(&mut stream, &mut tile_scratch).await?);
    }

    while let Some(morsel) = next_phase_b_morsel(&shared.scheduler, worker_idx, &mut claim) {
        check_cancelled(shared.attempt_cancel.as_ref())?;
        let morsel_units = morsel.units;
        if should_skip_morsel(&shared, &morsel).await? {
            shared
                .scheduler
                .record_skipped_for_worker(worker_idx, morsel_units);
            continue;
        }
        w_scans_built = w_scans_built.saturating_add(1);
        w_bytes_read = w_bytes_read.saturating_add(file_scanned_bytes(&morsel.file));
        let o0 = state.work.as_ref().map(|_| std::time::Instant::now());
        let (mut batch_stream, rebound) = open_morsel_range_cancellable(
            &mut range_opener,
            &shared.phase_b_source,
            &shared.object_store,
            shared.phase_b_config.as_ref(),
            (morsel.group_idx, &morsel.file),
            shared.attempt_cancel.as_ref(),
        )
        .await?;
        if let (Some(t), Some((w, _, _))) = (o0, state.work.as_mut()) {
            w.scans = w.scans.saturating_add(1);
            w.open_ns = w.open_ns.saturating_add(elapsed_ns(t));
        }
        if !rebound {
            w_files_opened = w_files_opened.saturating_add(1);
        }
        let segs = state
            .drain_stream(&mut batch_stream, &mut tile_scratch)
            .await?;
        if segs == 0 {
            if let Some((w, _, _)) = state.work.as_mut() {
                w.empty_scans = w.empty_scans.saturating_add(1);
            }
            shared
                .scheduler
                .record_skipped_for_worker(worker_idx, morsel_units);
        }
        w_segments_scanned = w_segments_scanned.saturating_add(segs);
    }
    range_opener.release();

    shared.substrate.files_opened.add(w_files_opened);
    shared.substrate.scans_built.add(w_scans_built);
    shared.substrate.segments_scanned.add(w_segments_scanned);
    shared.substrate.bytes_read.add(w_bytes_read);

    state.resolver.retire_span();
    Ok((state.local_counts, state.worker_res, state.work))
}

/// Consumes one decoded Arrow [`RecordBatch`] into a parallel-escape worker's
/// local group-count map while keeping `batch_bytes` continuously charged
/// against `worker_res` for the lifetime of `rb`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, column extraction error, or
/// memory-pool exhaustion.
fn consume_escape_batch(
    rb: &RecordBatch,
    batch_bytes: usize,
    group_scan_cols: &[(usize, DataType)],
    local_map: &mut HashMap<Vec<CompositeKeyVal>, i64>,
    map_key_heap_bytes: &mut usize,
    worker_res: &mut FusedReservation,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let row_fixed_key_bytes = group_scan_cols
        .len()
        .saturating_mul(size_of::<CompositeKeyVal>());
    for row in 0..rb.num_rows() {
        if (row & CANCEL_POLL_ROW_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        let row_varlen_bytes: usize = group_scan_cols
            .iter()
            .map(|&(scan_col, _)| arrow_varlen_byte_len(rb.column(scan_col).as_ref(), row))
            .sum();
        let live_map_bytes =
            hash_map_backing_bytes::<Vec<CompositeKeyVal>, i64>(local_map.capacity())
                .saturating_add(*map_key_heap_bytes);
        worker_res.sync(
            live_map_bytes
                .saturating_add(batch_bytes)
                .saturating_add(row_fixed_key_bytes)
                .saturating_add(row_varlen_bytes),
        )?;
        let mut key = Vec::with_capacity(group_scan_cols.len());
        for &(scan_col, _) in group_scan_cols {
            key.push(extract_composite_key_val(
                rb.column(scan_col).as_ref(),
                row,
            )?);
        }
        if let Some(cnt) = local_map.get_mut(&key) {
            *cnt = cnt.saturating_add(1);
        } else {
            let extra = composite_key_owned_bytes(&key, key.capacity());
            let next_key_bytes = map_key_heap_bytes.saturating_add(extra);
            reserve_count_entry(
                local_map,
                worker_res,
                live_map_bytes
                    .saturating_add(batch_bytes)
                    .saturating_add(extra),
            )?;
            *map_key_heap_bytes = next_key_bytes;
            local_map.insert(key, 1);
        }
    }
    Ok(())
}

/// Per-worker mutable state for parallel-escape grouping.
struct EscapeWorkerState<'a> {
    /// Operator specification.
    spec: &'a FusedUnorderedLimitSpec,
    /// Optional attempt cancellation token.
    cancel: Option<&'a CancellationToken>,
    /// Test-only worker overlap stats.
    #[cfg(test)]
    stats: &'a Arc<PhaseBStats>,
    /// Worker-local group count map.
    local_map: HashMap<Vec<CompositeKeyVal>, i64>,
    /// Owned key heap bytes across `local_map`.
    map_key_heap_bytes: usize,
    /// Governed worker memory reservation.
    worker_res: FusedReservation,
    /// Vortex execution context owned by this worker (declared before
    /// `_pco_scratch_res` so pooled workspaces drop before releasing pool bytes).
    ctx: ExecutionCtx,
    /// Optional reservation covering the worker-local `PcoScratchPool`.
    _pco_scratch_res: Option<MemoryReservation>,
}

impl EscapeWorkerState<'_> {
    /// Decodes and folds one scan batch into `self.local_map` under
    /// `self.worker_res`.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, decoding, and memory-pool exhaustion errors.
    fn process_batch(&mut self, scan_batch: VortexScanBatch) -> DataFusionResult<()> {
        let live_map_bytes =
            hash_map_backing_bytes::<Vec<CompositeKeyVal>, i64>(self.local_map.capacity())
                .saturating_add(self.map_key_heap_bytes);
        if let Some((rb, batch_bytes)) = admit_and_decode_scan_batch(
            scan_batch,
            &self.spec.raw_schema,
            &mut self.ctx,
            &mut self.worker_res,
            live_map_bytes,
        )? {
            consume_escape_batch(
                &rb,
                batch_bytes,
                &self.spec.group_scan_cols,
                &mut self.local_map,
                &mut self.map_key_heap_bytes,
                &mut self.worker_res,
                self.cancel,
            )?;
            drop(rb);
            let retained =
                hash_map_backing_bytes::<Vec<CompositeKeyVal>, i64>(self.local_map.capacity())
                    .saturating_add(self.map_key_heap_bytes);
            self.worker_res.sync(retained)?;
        }
        Ok(())
    }

    /// Drains all batches from `stream` into `self.local_map`, returning the
    /// number of scanned segments.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, scan/decode, and reservation errors.
    async fn drain_stream<S>(&mut self, stream: &mut S) -> DataFusionResult<usize>
    where
        S: Stream<Item = DataFusionResult<VortexScanBatch>> + Unpin,
    {
        let mut scanned = 0usize;
        loop {
            let next_item = next_stream_item_cancellable(stream, self.cancel).await?;
            let Some(item) = next_item else {
                break;
            };
            let scan_batch = item?;
            scanned = scanned.saturating_add(1);
            #[cfg(test)]
            let _active_guard = ActiveWorkerGuard::enter(self.stats).await;
            self.process_batch(scan_batch)?;
        }
        Ok(scanned)
    }
}

/// Runs one parallel-escape grouping worker when Phase A stops discovering
/// new keys before locking `K` distinct groups.
///
/// Drains its seeded `initial_stream` / `initial_morsel` plus stealable morsels
/// from `shared.scheduler` in parallel, counting every row exactly once into
/// its local group map under [`FusedReservation`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, scan/decode failure, or memory
/// pool exhaustion.
pub(super) async fn run_parallel_escape_worker(
    worker_idx: usize,
    mut initial_stream: Option<VortexBatchStream>,
    mut initial_morsel: Option<Morsel>,
    shared: Arc<EscapeWorkerShared>,
) -> EscapeWorkerResult {
    #[cfg(test)]
    let _worker_guard = shared.scheduler.enter_worker();
    let mut worker_res =
        FusedReservation::new("FusedUnorderedLimitExec[escape_worker]", &shared.pool);
    let init_cap = shared.spec.limit.min(256);
    worker_res.sync_exact(hash_map_backing_bytes::<Vec<CompositeKeyVal>, i64>(
        init_cap,
    ))?;
    let vx_session = shared.spec.vortex_source.vortex_session().clone();
    let (pco_scratch_res, worker_session) =
        crate::vortex_scan::worker_session::create_worker_execution_session(
            &vx_session,
            &shared.pool,
            &format!("FusedUnorderedLimitExec[escape_pco:{worker_idx}]"),
        );
    let ctx = worker_session.create_execution_ctx();
    drop(worker_session);
    let mut state = EscapeWorkerState {
        spec: &shared.spec,
        cancel: shared.attempt_cancel.as_ref(),
        #[cfg(test)]
        stats: &shared.stats,
        local_map: HashMap::with_capacity(init_cap),
        map_key_heap_bytes: 0,
        worker_res,
        ctx,
        _pco_scratch_res: pco_scratch_res,
    };
    let mut range_opener = crate::vortex_scan::LiveScanRangeOpener::new();
    let (mut w_files_opened, mut w_scans_built, mut w_segments_scanned, mut w_bytes_read) =
        (0_usize, 0_usize, 0_usize, 0_usize);

    if let Some(mut stream) = initial_stream.take() {
        let segs = state.drain_stream(&mut stream).await?;
        w_segments_scanned = w_segments_scanned.saturating_add(segs);
    }

    while let Some(morsel) = initial_morsel
        .take()
        .or_else(|| shared.scheduler.next_for_worker(worker_idx))
    {
        check_cancelled(shared.attempt_cancel.as_ref())?;
        let morsel_units = morsel.units;
        w_scans_built = w_scans_built.saturating_add(1);
        w_bytes_read = w_bytes_read.saturating_add(file_scanned_bytes(&morsel.file));
        let (mut batch_stream, rebound) = open_morsel_range_cancellable(
            &mut range_opener,
            &shared.spec.vortex_source,
            &shared.object_store,
            &shared.spec.file_scan_config,
            (morsel.group_idx, &morsel.file),
            shared.attempt_cancel.as_ref(),
        )
        .await?;
        if !rebound {
            w_files_opened = w_files_opened.saturating_add(1);
        }
        let morsel_batches = state.drain_stream(&mut batch_stream).await?;
        w_segments_scanned = w_segments_scanned.saturating_add(morsel_batches);
        if morsel_batches == 0 {
            shared
                .scheduler
                .record_skipped_for_worker(worker_idx, morsel_units);
        }
    }
    range_opener.release();

    shared.substrate.files_opened.add(w_files_opened);
    shared.substrate.scans_built.add(w_scans_built);
    shared.substrate.segments_scanned.add(w_segments_scanned);
    shared.substrate.bytes_read.add(w_bytes_read);

    let retained = hash_map_backing_bytes::<Vec<CompositeKeyVal>, i64>(state.local_map.capacity())
        .saturating_add(state.map_key_heap_bytes);
    state.worker_res.sync_exact(retained)?;
    Ok((state.local_map, state.map_key_heap_bytes, state.worker_res))
}
