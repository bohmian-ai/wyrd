//! Dictionary-domain grouped aggregation driver for `oracle/fused/`.
//!
//! Peels `vortex.chunked`, `vortex.slice`, and `vortex.shared` wrappers from
//! each [`VortexScanBatch`] while strictly preserving ancestor `StructArray`
//! validity (always conjoining `struct_arr.validity()` onto every prepared tile
//! and fallback span), extracts [`crate::storage::file_cache::RetainedFlatDict`]
//! in O(1), runs Pass-1 prepared code-tile counting ([`front_light`]), and runs
//! Pass-2 live-code countwalk transforms and deferred `MIN`/`MAX`
//! ([`countwalk`]). Non-dict flat-string inputs fall back cleanly to Arrow
//! evaluation while accounting for `full_string_fallback_rows`.

pub(crate) mod countwalk;
pub(crate) mod front_light;

use std::sync::Arc;

use arrow::datatypes::FieldRef;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_plan::metrics::Count;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::chunked::ChunkedArrayExt as _;
use vortex::array::arrays::dict::DictArraySlotsExt as _;
use vortex::array::arrays::slice::SliceArraySlotsExt as _;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::{Chunked, Dict, Slice, StructArray, VarBinView, VarBinViewArray};
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx};
use vortex::arrow::ExecuteArrowExt as _;
use vortex::layout::arrays::shared::{Shared, SharedArrayExt as _};
use vortex::mask::Mask;
use vortex_datafusion::VortexScanBatch;

use self::countwalk::{CompactFingerprintCollector, DictGroupAccumulator, DictValuesSlice};
use self::front_light::{CodeTileScratch, SliceCodeCounter, count_prepared_dict_codes};
use crate::storage::file_cache::extract_retained_flat_dict;

/// Optional REQ-011 work-diagnostic counters allocated ONLY when
/// [`super::work_diagnostics_enabled`] is `true`.
#[derive(Clone)]
pub(crate) struct DictWorkDiagnosticCounts {
    /// Selected rows processed in the dictionary code domain.
    pub(crate) code_domain_rows: Count,
    /// Deferred dictionary-entry materializations (live-code transforms and
    /// deferred `MIN`/`MAX` output emission).
    pub(crate) deferred_materializations: Count,
    /// Selected rows processed via full-string fallback on non-dictionary or
    /// ineligible spans.
    pub(crate) full_string_fallback_rows: Count,
}

/// Currently bound dictionary values array and decoded [`DictValuesSlice`]
/// whose counts are accumulating inside [`RetainedDictState`].
struct BoundDict {
    /// Original unwrapped `dict.values()` handle for `O(1)` `ptr_eq` hits on
    /// consecutive spans sharing the exact same Vortex values array.
    values_ref: VortexArrayRef,
    /// Decoded zero-copy dictionary slice (also pins the underlying `FlatDict`
    /// or `VarBinViewArray` so pointer identity cannot suffer ABA reuse).
    dict_slice: DictValuesSlice,
}

/// Borrowed metadata and cancellation context for [`RetainedDictState::flush`].
pub(crate) struct DictFlushCtx<'a> {
    /// Arrow field metadata for the grouped source string/binary column.
    pub(crate) source_field: &'a FieldRef,
    /// Optional single-column `GROUP BY` transform rewritten to `Column(0)`.
    pub(crate) key_expr: Option<&'a Arc<dyn PhysicalExpr>>,
    /// Optional REQ-011 work-diagnostic counters.
    pub(crate) work_diag: Option<&'a DictWorkDiagnosticCounts>,
    /// Optional cooperative cancellation token polled during Pass-2 flush.
    pub(crate) cancel: Option<&'a CancellationToken>,
}

/// Worker-owned dictionary counting state retained across consecutive spans
/// and morsels sharing the same dictionary identity.
///
/// Accumulates `(cnt: Vec<u32>, touched: Vec<u32>)` inside [`SliceCodeCounter`]
/// and flushes live touched codes into [`DictGroupAccumulator`] ONLY when:
/// - a span arrives with a different dictionary identity,
/// - adding the next span could overflow a `u32` counter slot, or
/// - the worker finishes and calls [`Self::flush`].
///
/// On every flush, only touched slots in `cnt` are cleared (`cnt[c] = 0`); the
/// `cnt` allocation is never shrunk or full-zeroed per span.
#[derive(Default)]
pub(crate) struct RetainedDictState {
    /// Reusable `(cnt, touched)` code frequency table.
    counter: SliceCodeCounter,
    /// Currently bound dictionary, if any.
    bound: Option<BoundDict>,
    /// Diagnostic count of dictionary flushes into [`DictGroupAccumulator`].
    #[cfg(test)]
    flush_count: usize,
}

impl RetainedDictState {
    /// Creates an empty worker-owned [`RetainedDictState`].
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Estimates heap bytes currently allocated by the retained `(cnt, touched)`
    /// buffers plus any bound decoded non-`FlatDict` `VarBinView` dictionary.
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.counter.allocated_bytes().saturating_add(
            self.bound
                .as_ref()
                .map_or(0, |b| b.dict_slice.owned_heap_bytes()),
        )
    }

    /// Returns the number of times live codes were flushed into
    /// [`DictGroupAccumulator`] (for unit tests verifying cross-span retention).
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn flush_count(&self) -> usize {
        self.flush_count
    }

    /// Returns the current capacity of the retained `cnt` buffer (for unit
    /// tests verifying zero per-span reallocation).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn cnt_capacity(&self) -> usize {
        self.counter.cnt_capacity()
    }

    /// Returns the number of times the retained `cnt` buffer was allocated or
    /// grown (for unit tests verifying `dict_counter_allocs == 1` across
    /// consecutive spans sharing a dictionary).
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn counter_allocs(&self) -> usize {
        self.counter.alloc_count()
    }

    /// Flushes any accumulated live codes and `NULL` counts for the currently
    /// bound dictionary into `acc`, clearing ONLY touched slots afterward.
    ///
    /// # Errors
    ///
    /// Propagates any memory-pool reservation error or live-code expression
    /// evaluation error from [`DictGroupAccumulator::consume_live_codes`].
    pub(crate) fn flush(
        &mut self,
        acc: &mut DictGroupAccumulator,
        scratch: &CodeTileScratch,
        ctx: &DictFlushCtx<'_>,
        reservation: &mut crate::oracle::fused::memory::FusedReservation,
    ) -> DataFusionResult<()> {
        if !self.counter.has_pending() {
            return Ok(());
        }
        let Some(bound) = self.bound.as_ref() else {
            self.counter.clear_touched();
            return Ok(());
        };
        let live_len = self.counter.live_code_count();
        let needs_reg_pin = ctx.key_expr.is_none() || acc.has_extremum();
        let reg_growth = if needs_reg_pin {
            acc.registry_growth_bytes(1)
                .saturating_add(bound.dict_slice.owned_heap_bytes())
        } else {
            0
        };
        let growth_headroom = if ctx.key_expr.is_some() {
            // `consume_live_codes_with_reservation` evaluates derived
            // expressions in bounded `<= 256`-code chunks with per-chunk
            // pre-admission; reserve only the `valid_touched` index scratch
            // and any registry pin up front.
            live_len
                .saturating_mul(size_of::<u32>())
                .saturating_add(reg_growth)
        } else {
            // Direct dictionary grouping stores zero-copy `GroupKey::DictStr`
            // handles backed by `DictRegistry` with zero `StringArena` copies.
            acc.worst_case_growth_bytes_for_lengths(live_len, std::iter::empty())
                .saturating_add(reg_growth)
        };
        let external_bytes = scratch
            .reserved_bytes()
            .saturating_add(self.allocated_bytes());
        let target = external_bytes
            .saturating_add(acc.allocated_bytes())
            .saturating_add(growth_headroom);
        reservation.sync(target)?;

        acc.consume_live_codes_with_reservation(
            bound.dict_slice.clone(),
            &self.counter,
            ctx,
            Some((reservation, external_bytes)),
        )?;
        self.counter.clear_touched();
        #[cfg(test)]
        {
            self.flush_count = self.flush_count.saturating_add(1);
        }
        reservation.sync(
            scratch
                .reserved_bytes()
                .saturating_add(acc.allocated_bytes())
                .saturating_add(self.allocated_bytes()),
        )?;
        Ok(())
    }

    /// Flushes any accumulated live codes and `NULL` counts for the currently
    /// bound dictionary directly into `collector` as compact 24-byte
    /// fingerprint-count records without worker-local string interning,
    /// clearing ONLY touched slots afterward.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, memory-pool reservation refusal, or dictionary
    /// bounds errors from
    /// [`CompactFingerprintCollector::consume_live_codes_with_reservation`].
    pub(crate) fn flush_compact(
        &mut self,
        collector: &mut CompactFingerprintCollector,
        scratch: &CodeTileScratch,
        cancel: Option<&CancellationToken>,
        reservation: &mut crate::oracle::fused::memory::FusedReservation,
    ) -> DataFusionResult<()> {
        if !self.counter.has_pending() {
            return Ok(());
        }
        let Some(bound) = self.bound.as_ref() else {
            self.counter.clear_touched();
            return Ok(());
        };
        let reg_growth = collector
            .registry_growth_bytes(1)
            .saturating_add(bound.dict_slice.owned_heap_bytes());
        let external_bytes = scratch
            .reserved_bytes()
            .saturating_add(self.allocated_bytes());
        let target = external_bytes
            .saturating_add(collector.allocated_bytes())
            .saturating_add(reg_growth);
        reservation.sync(target)?;

        collector.consume_live_codes_with_reservation(
            bound.dict_slice.clone(),
            &self.counter,
            cancel,
            Some((reservation, external_bytes)),
        )?;
        self.counter.clear_touched();
        #[cfg(test)]
        {
            self.flush_count = self.flush_count.saturating_add(1);
        }
        reservation.sync(
            scratch
                .reserved_bytes()
                .saturating_add(collector.allocated_bytes())
                .saturating_add(self.allocated_bytes()),
        )?;
        Ok(())
    }

    /// Releases the bound dictionary handle after flushing so pinned dictionary
    /// buffers do not outlive the scan worker.
    pub(crate) fn unbind(&mut self) {
        self.counter.clear_touched();
        self.bound = None;
    }
}

/// Target sink for [`consume_dict_scan_batch_inner`], sharing Pass-1 Vortex
/// wrapper peeling and prepared tile counting across both generic and compact
/// Top-K execution paths.
enum DictBatchTarget<'a> {
    /// Generic worker-local dictionary group accumulator.
    Generic(&'a mut DictGroupAccumulator),
    /// Compact fingerprint-count collector bypassing worker-local string
    /// interning for single-dictionary `COUNT(*)` / `COUNT(col)` Top-K queries.
    Compact(&'a mut CompactFingerprintCollector),
}

impl DictBatchTarget<'_> {
    /// Returns exact live heap bytes owned by the target sink.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::Generic(acc) => acc.allocated_bytes(),
            Self::Compact(collector) => collector.allocated_bytes(),
        }
    }

    /// Returns whether the target tracks `MIN`/`MAX` extremums.
    #[inline]
    fn has_extremum(&self) -> bool {
        match self {
            Self::Generic(acc) => acc.has_extremum(),
            Self::Compact(_) => false,
        }
    }

    /// Estimates worst-case growth for consuming a fallback Arrow column.
    #[inline]
    fn estimate_arrow_growth(&self, col: &arrow::array::ArrayRef) -> usize {
        match self {
            Self::Generic(acc) => acc.estimate_arrow_growth(col),
            Self::Compact(collector) => collector.estimate_arrow_growth(col),
        }
    }

    /// Flushes `dict_state` into this sink.
    fn flush_state(
        &mut self,
        dict_state: &mut RetainedDictState,
        scratch: &CodeTileScratch,
        ctx: &DictFlushCtx<'_>,
        reservation: &mut crate::oracle::fused::memory::FusedReservation,
    ) -> DataFusionResult<()> {
        match self {
            Self::Generic(acc) => dict_state.flush(acc, scratch, ctx, reservation),
            Self::Compact(collector) => {
                dict_state.flush_compact(collector, scratch, ctx.cancel, reservation)
            }
        }
    }

    /// Consumes a fallback Arrow column into this sink.
    fn consume_fallback_arrow(
        &mut self,
        col: &arrow::array::ArrayRef,
        ancestor_mask: Option<&Mask>,
        ctx: &DictFlushCtx<'_>,
        pre_admit: Option<(&mut crate::oracle::fused::memory::FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        match self {
            Self::Generic(acc) => {
                acc.consume_fallback_arrow_with_reservation(col, ancestor_mask, ctx, pre_admit)
            }
            Self::Compact(collector) => collector.consume_fallback_arrow_with_reservation(
                col,
                ancestor_mask,
                ctx,
                pre_admit,
            ),
        }
    }
}

/// Borrowed execution context for [`consume_dict_scan_batch_compact`].
pub(crate) struct CompactDictScanBatchCtx<'a> {
    /// Column index into the raw `DataSourceExec` output schema.
    pub(crate) source_scan_col: usize,
    /// Arrow field metadata for `source_scan_col`.
    pub(crate) source_field: &'a FieldRef,
    /// Target worker-local compact fingerprint-count collector.
    pub(crate) collector: &'a mut CompactFingerprintCollector,
    /// Reusable `<= 1,024`-code tile scratch buffer.
    pub(crate) scratch: &'a mut CodeTileScratch,
    /// Worker-retained `(cnt, touched)` dictionary counter state across spans.
    pub(crate) dict_state: &'a mut RetainedDictState,
    /// Vortex execution context.
    pub(crate) ctx: &'a mut ExecutionCtx,
    /// Optional cancellation token checked across spans and tiles.
    pub(crate) cancel: Option<&'a CancellationToken>,
    /// Optional REQ-011 work-diagnostic counters.
    pub(crate) work_diag: Option<&'a DictWorkDiagnosticCounts>,
    /// Query-owned memory reservation charged BEFORE allocating temporary
    /// countwalk buffers, dictionary entries, or partition growth.
    pub(crate) reservation: &'a mut crate::oracle::fused::memory::FusedReservation,
}

/// Internal borrowed execution context shared by [`consume_dict_scan_batch`]
/// and [`consume_dict_scan_batch_compact`].
struct InnerScanBatchCtx<'a> {
    /// Column index into the raw `DataSourceExec` output schema.
    source_scan_col: usize,
    /// Arrow field metadata for `source_scan_col`.
    source_field: &'a FieldRef,
    /// Optional single-column `GROUP BY` transform rewritten to `Column(0)`.
    key_expr: Option<&'a Arc<dyn PhysicalExpr>>,
    /// Target sink (generic accumulator or compact collector).
    target: DictBatchTarget<'a>,
    /// Reusable `<= 1,024`-code tile scratch buffer.
    scratch: &'a mut CodeTileScratch,
    /// Worker-retained `(cnt, touched)` dictionary counter state across spans.
    dict_state: &'a mut RetainedDictState,
    /// Vortex execution context.
    ctx: &'a mut ExecutionCtx,
    /// Optional cancellation token checked across spans and tiles.
    cancel: Option<&'a CancellationToken>,
    /// Optional REQ-011 work-diagnostic counters.
    work_diag: Option<&'a DictWorkDiagnosticCounts>,
    /// Query-owned memory reservation.
    reservation: &'a mut crate::oracle::fused::memory::FusedReservation,
}

impl InnerScanBatchCtx<'_> {
    /// Syncs the query-owned reservation to the current live scratch,
    /// retained counter, and target sink bytes plus `extra_bytes` of
    /// pre-admitted headroom.
    fn sync_reservation(&mut self, extra_bytes: usize) -> DataFusionResult<()> {
        let target = self
            .scratch
            .reserved_bytes()
            .saturating_add(self.dict_state.allocated_bytes())
            .saturating_add(self.target.allocated_bytes())
            .saturating_add(extra_bytes);
        self.reservation.sync(target)
    }
}

/// Borrowed execution context for [`consume_dict_scan_batch`].
pub(crate) struct DictScanBatchCtx<'a> {
    /// Column index into the raw `DataSourceExec` output schema.
    pub(crate) source_scan_col: usize,
    /// Arrow field metadata for `source_scan_col`.
    pub(crate) source_field: &'a FieldRef,
    /// Optional single-column `GROUP BY` transform rewritten to `Column(0)`.
    pub(crate) key_expr: Option<&'a Arc<dyn PhysicalExpr>>,
    /// Target cross-file dictionary group accumulator.
    pub(crate) acc: &'a mut DictGroupAccumulator,
    /// Reusable `<= 1,024`-code tile scratch buffer.
    pub(crate) scratch: &'a mut CodeTileScratch,
    /// Worker-retained `(cnt, touched)` dictionary counter state across spans.
    pub(crate) dict_state: &'a mut RetainedDictState,
    /// Vortex execution context.
    pub(crate) ctx: &'a mut ExecutionCtx,
    /// Optional cancellation token checked across spans and tiles.
    pub(crate) cancel: Option<&'a CancellationToken>,
    /// Optional REQ-011 work-diagnostic counters.
    pub(crate) work_diag: Option<&'a DictWorkDiagnosticCounts>,
    /// Query-owned memory reservation charged BEFORE allocating temporary
    /// countwalk buffers, dictionary entries, or key-arena growth.
    pub(crate) reservation: &'a mut crate::oracle::fused::memory::FusedReservation,
}

/// Checks `cancel` and returns a cancellation execution error if triggered.
#[inline]
fn check_cancelled(cancel: Option<&CancellationToken>) -> DataFusionResult<()> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    Ok(())
}

/// Unwraps any outer `vortex.shared` wrappers on `array`.
fn unwrap_shared(mut array: VortexArrayRef) -> VortexArrayRef {
    while let Some(shared) = array.as_opt::<Shared>() {
        array = shared.current_array_ref().clone();
    }
    array
}

/// Recursively peels `vortex.shared`, `vortex.slice`, and `vortex.chunked`
/// wrappers over `offset..offset + len` into `(leaf, leaf_offset, span_len, local_start)`.
fn peel_chunked_and_slice(
    arr: &VortexArrayRef,
    offset: usize,
    len: usize,
    local_start: usize,
    out: &mut Vec<(VortexArrayRef, usize, usize, usize)>,
) {
    if len == 0 {
        return;
    }
    if let Some(shared) = arr.as_opt::<Shared>() {
        peel_chunked_and_slice(shared.current_array_ref(), offset, len, local_start, out);
        return;
    }
    if let Some(sliced) = arr.as_opt::<Slice>() {
        let range = sliced.slice_range();
        peel_chunked_and_slice(sliced.child(), range.start + offset, len, local_start, out);
        return;
    }
    if let Some(chunked) = arr.as_opt::<Chunked>() {
        let mut remaining = len;
        let mut skip = offset;
        let mut cur_local = local_start;
        for chunk in chunked.iter_chunks() {
            let clen = chunk.len();
            if skip >= clen {
                skip -= clen;
                continue;
            }
            let take = remaining.min(clen - skip);
            peel_chunked_and_slice(chunk, skip, take, cur_local, out);
            skip = 0;
            remaining -= take;
            cur_local += take;
            if remaining == 0 {
                break;
            }
        }
        return;
    }
    out.push((arr.clone(), offset, len, local_start));
}

/// Slices `validity` to `start..start + len` without allocating for
/// `NonNullable`, `AllValid`, or `AllInvalid`.
fn slice_validity(validity: &Validity, start: usize, len: usize) -> DataFusionResult<Validity> {
    match validity {
        Validity::NonNullable => Ok(Validity::NonNullable),
        Validity::AllValid => Ok(Validity::AllValid),
        Validity::AllInvalid => Ok(Validity::AllInvalid),
        Validity::Array(_) => validity
            .slice(start..start + len)
            .map_err(|e| DataFusionError::External(Box::new(e))),
    }
}

/// Resolves an unwrapped Vortex dictionary `values` array into a zero-copy
/// [`DictValuesSlice`], returning `Ok(None)` for non-string/binary value types.
///
/// When a compressed string/binary dictionary (`OnPair` / `FSST`) is bound on a
/// [`vortex::session::VortexSession`] carrying a node-wide
/// [`crate::storage::DecodedOnPairCache`], looks up or populates the cached
/// decoded dictionary (preferring a single-owner [`crate::storage::file_cache::FlatDict`]
/// in [`crate::storage::file_cache::ImmutableFileCache`]) so warm queries reuse
/// cached decoded dictionaries without re-decompressing payloads.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is triggered while
/// waiting on a cache leader, or [`DataFusionError::External`] if Vortex fails
/// to decode the dictionary values or materialize their validity mask.
fn resolve_dict_values_slice(
    values: &VortexArrayRef,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<Option<DictValuesSlice>> {
    if let Some(retained) = extract_retained_flat_dict(values) {
        Ok(Some(DictValuesSlice::Flat(retained)))
    } else if let Some(vbv) = values.as_opt::<VarBinView>() {
        let vbv_owned = vbv.into_owned();
        let validity = vbv_owned
            .validity()
            .and_then(|v| v.execute_mask(vbv_owned.len(), ctx))
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        Ok(Some(DictValuesSlice::VarBinView {
            values: vbv_owned,
            validity,
        }))
    } else if matches!(
        values.dtype(),
        vortex::dtype::DType::Utf8(_) | vortex::dtype::DType::Binary(_)
    ) {
        if let Some(onpair_cache) =
            crate::oracle::vortex_scan::session_decoded_onpair_cache(ctx.session())
        {
            let cached =
                onpair_cache.get_or_decode_varbinview_with_context(values, ctx, None, cancel)?;
            if let Some(retained) = cached.retained_flat_dict() {
                return Ok(Some(DictValuesSlice::Flat(retained.clone())));
            }
            let validity = cached.validity_mask(ctx)?;
            return Ok(Some(DictValuesSlice::VarBinView {
                values: cached.array().clone(),
                validity,
            }));
        }
        let vbv_owned = values
            .clone()
            .execute::<VarBinViewArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let validity = vbv_owned
            .validity()
            .and_then(|v| v.execute_mask(vbv_owned.len(), ctx))
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        Ok(Some(DictValuesSlice::VarBinView {
            values: vbv_owned,
            validity,
        }))
    } else {
        Ok(None)
    }
}

/// Consumes one [`VortexScanBatch`] into `scan_ctx.acc`, using dictionary
/// code-domain Pass 1 + Pass 2 countwalk whenever the span carries a
/// [`crate::storage::file_cache::RetainedFlatDict`] with prepared codes, and
/// full-string Arrow fallback otherwise.
///
/// Always conjoins ancestor `StructArray` validity onto every prepared code
/// tile and fallback span, and checks cancellation between spans and tiles.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation, or propagates any
/// Vortex decoding, Arrow conversion, or live-code expression evaluation error.
pub(crate) fn consume_dict_scan_batch(
    batch: VortexScanBatch,
    scan_ctx: &mut DictScanBatchCtx<'_>,
) -> DataFusionResult<()> {
    let mut inner = InnerScanBatchCtx {
        source_scan_col: scan_ctx.source_scan_col,
        source_field: scan_ctx.source_field,
        key_expr: scan_ctx.key_expr,
        target: DictBatchTarget::Generic(scan_ctx.acc),
        scratch: scan_ctx.scratch,
        dict_state: scan_ctx.dict_state,
        ctx: scan_ctx.ctx,
        cancel: scan_ctx.cancel,
        work_diag: scan_ctx.work_diag,
        reservation: scan_ctx.reservation,
    };
    consume_dict_scan_batch_inner(batch, &mut inner)
}

/// Consumes one [`VortexScanBatch`] into `scan_ctx.collector` using the compact
/// fingerprint-count Top-K path, sharing Pass-1 wrapper peeling, ancestor
/// validity preservation, and prepared code-tile counting with
/// [`consume_dict_scan_batch`].
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation,
/// [`DataFusionError::ResourcesExhausted`] on memory-pool refusal, or
/// propagates any Vortex decoding or Arrow conversion error.
pub(crate) fn consume_dict_scan_batch_compact(
    batch: VortexScanBatch,
    scan_ctx: &mut CompactDictScanBatchCtx<'_>,
) -> DataFusionResult<()> {
    let mut inner = InnerScanBatchCtx {
        source_scan_col: scan_ctx.source_scan_col,
        source_field: scan_ctx.source_field,
        key_expr: None,
        target: DictBatchTarget::Compact(scan_ctx.collector),
        scratch: scan_ctx.scratch,
        dict_state: scan_ctx.dict_state,
        ctx: scan_ctx.ctx,
        cancel: scan_ctx.cancel,
        work_diag: scan_ctx.work_diag,
        reservation: scan_ctx.reservation,
    };
    consume_dict_scan_batch_inner(batch, &mut inner)
}

/// Shared implementation for [`consume_dict_scan_batch`] and
/// [`consume_dict_scan_batch_compact`].
fn consume_dict_scan_batch_inner(
    batch: VortexScanBatch,
    scan_ctx: &mut InnerScanBatchCtx<'_>,
) -> DataFusionResult<()> {
    check_cancelled(scan_ctx.cancel)?;
    match batch {
        VortexScanBatch::Arrow(rb) => {
            if rb.num_rows() == 0 {
                return Ok(());
            }
            let col = rb.column(scan_ctx.source_scan_col);
            let col_bytes = col.get_array_memory_size();
            let expr_scratch = if scan_ctx.key_expr.is_some() {
                col_bytes
            } else {
                0
            };
            let ext_scratch = if scan_ctx.target.has_extremum() {
                col_bytes
            } else {
                0
            };
            let fallback_headroom = scan_ctx
                .target
                .estimate_arrow_growth(col)
                .saturating_add(expr_scratch)
                .saturating_add(ext_scratch);
            scan_ctx.sync_reservation(fallback_headroom)?;
            let external_bytes = scan_ctx
                .scratch
                .reserved_bytes()
                .saturating_add(scan_ctx.dict_state.allocated_bytes());
            let flush_ctx = DictFlushCtx {
                source_field: scan_ctx.source_field,
                key_expr: scan_ctx.key_expr,
                work_diag: scan_ctx.work_diag,
                cancel: scan_ctx.cancel,
            };
            let res = scan_ctx.target.consume_fallback_arrow(
                col,
                None,
                &flush_ctx,
                Some((scan_ctx.reservation, external_bytes)),
            );
            scan_ctx.sync_reservation(0)?;
            res
        }
        VortexScanBatch::Vortex(chunk) => {
            if chunk.is_empty() {
                return Ok(());
            }
            let mut outer_spans = Vec::new();
            peel_chunked_and_slice(&chunk, 0, chunk.len(), 0, &mut outer_spans);

            let mut col_spans = Vec::new();
            for (leaf, base_off, base_len, _) in outer_spans {
                if base_len == 0 {
                    continue;
                }
                check_cancelled(scan_ctx.cancel)?;
                let struct_arr = leaf
                    .execute::<StructArray>(scan_ctx.ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;

                // Always preserve ancestor `StructArray` validity so column
                // spans never drop parent struct nulls.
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
                    struct_arr.unmasked_field(scan_ctx.source_scan_col),
                    base_off,
                    base_len,
                    0,
                    &mut col_spans,
                );

                for &(ref col_leaf, span_off, span_len, local_start) in &col_spans {
                    if span_len == 0 {
                        continue;
                    }
                    check_cancelled(scan_ctx.cancel)?;
                    let span_ancestor = if local_start == 0 && span_len == base_len {
                        base_ancestor.clone()
                    } else {
                        slice_validity(&base_ancestor, local_start, span_len)?
                    };
                    let unwrapped_leaf = unwrap_shared(col_leaf.clone());

                    if let Some(dict) = unwrapped_leaf.as_opt::<Dict>() {
                        let values = unwrap_shared(dict.values().clone());
                        let fast_same_dict = scan_ctx
                            .dict_state
                            .bound
                            .as_ref()
                            .is_some_and(|b| VortexArrayRef::ptr_eq(&b.values_ref, &values));

                        let bound_ready = if fast_same_dict {
                            if scan_ctx.dict_state.counter.would_overflow_span(span_len) {
                                scan_ctx.target.flush_state(
                                    scan_ctx.dict_state,
                                    scan_ctx.scratch,
                                    &DictFlushCtx {
                                        source_field: scan_ctx.source_field,
                                        key_expr: scan_ctx.key_expr,
                                        work_diag: scan_ctx.work_diag,
                                        cancel: scan_ctx.cancel,
                                    },
                                    scan_ctx.reservation,
                                )?;
                            }
                            true
                        } else {
                            let dict_slice =
                                resolve_dict_values_slice(&values, scan_ctx.ctx, scan_ctx.cancel)?;
                            if let Some(dict_slice) = dict_slice {
                                let same_identity =
                                    scan_ctx.dict_state.bound.as_ref().is_some_and(|b| {
                                        b.dict_slice.identity_key() == dict_slice.identity_key()
                                    });
                                if same_identity {
                                    if let Some(b) = scan_ctx.dict_state.bound.as_mut() {
                                        b.values_ref = values;
                                    }
                                    if scan_ctx.dict_state.counter.would_overflow_span(span_len) {
                                        scan_ctx.target.flush_state(
                                            scan_ctx.dict_state,
                                            scan_ctx.scratch,
                                            &DictFlushCtx {
                                                source_field: scan_ctx.source_field,
                                                key_expr: scan_ctx.key_expr,
                                                work_diag: scan_ctx.work_diag,
                                                cancel: scan_ctx.cancel,
                                            },
                                            scan_ctx.reservation,
                                        )?;
                                    }
                                } else {
                                    // Flush the previous dictionary's touched codes
                                    // and clear ONLY touched slots before binding
                                    // the new dictionary.
                                    scan_ctx.target.flush_state(
                                        scan_ctx.dict_state,
                                        scan_ctx.scratch,
                                        &DictFlushCtx {
                                            source_field: scan_ctx.source_field,
                                            key_expr: scan_ctx.key_expr,
                                            work_diag: scan_ctx.work_diag,
                                            cancel: scan_ctx.cancel,
                                        },
                                        scan_ctx.reservation,
                                    )?;
                                    let dict_len = dict_slice.len();
                                    let req_counter_bytes = scan_ctx
                                        .dict_state
                                        .counter
                                        .required_bytes_for_dict(dict_len, span_len)
                                        .saturating_add(dict_slice.owned_heap_bytes());
                                    let extra = req_counter_bytes
                                        .saturating_sub(scan_ctx.dict_state.allocated_bytes());
                                    scan_ctx.sync_reservation(extra)?;
                                    scan_ctx.dict_state.counter.prepare_for_dict(dict_len);
                                    scan_ctx.dict_state.bound = Some(BoundDict {
                                        values_ref: values,
                                        dict_slice,
                                    });
                                }
                                true
                            } else {
                                false
                            }
                        };

                        if bound_ready {
                            let (dict_len, bound_owned_bytes) =
                                scan_ctx.dict_state.bound.as_ref().map_or((0, 0), |b| {
                                    (b.dict_slice.len(), b.dict_slice.owned_heap_bytes())
                                });
                            let req_counter_bytes = scan_ctx
                                .dict_state
                                .counter
                                .required_bytes_for_dict(dict_len, span_len)
                                .saturating_add(bound_owned_bytes);
                            let extra = req_counter_bytes
                                .saturating_sub(scan_ctx.dict_state.allocated_bytes());
                            if extra > 0 {
                                scan_ctx.sync_reservation(extra)?;
                            }

                            let codes_raw = unwrap_shared(dict.codes().clone());
                            let codes_span = if span_off == 0 && span_len == codes_raw.len() {
                                codes_raw
                            } else {
                                codes_raw
                                    .slice(span_off..span_off + span_len)
                                    .map_err(|e| DataFusionError::External(Box::new(e)))?
                            };
                            let rows_before = scan_ctx.dict_state.counter.selected_rows();
                            let used_prepared = count_prepared_dict_codes(
                                &codes_span,
                                &span_ancestor,
                                &mut scan_ctx.dict_state.counter,
                                scan_ctx.scratch,
                                scan_ctx.ctx,
                                scan_ctx.cancel,
                            )?;
                            if used_prepared {
                                if let Some(diag) = scan_ctx.work_diag {
                                    let rows = usize::try_from(
                                        scan_ctx
                                            .dict_state
                                            .counter
                                            .selected_rows()
                                            .saturating_sub(rows_before),
                                    )
                                    .unwrap_or(usize::MAX);
                                    diag.code_domain_rows.add(rows);
                                }
                                continue;
                            }
                        }
                    }

                    // Non-dictionary flat-string or unsupported-codes fallback path.
                    tracing::debug!(
                        leaf_encoding = %unwrapped_leaf.encoding_id(),
                        span_len,
                        is_dict = unwrapped_leaf.as_opt::<Dict>().is_some(),
                        "dictionary group span falling back to full-string Arrow decoding"
                    );
                    let span_arr = if span_off == 0 && span_len == unwrapped_leaf.len() {
                        unwrapped_leaf
                    } else {
                        unwrapped_leaf
                            .slice(span_off..span_off + span_len)
                            .map_err(|e| DataFusionError::External(Box::new(e)))?
                    };
                    scan_ctx.sync_reservation(span_len.saturating_mul(128))?;
                    let arrow_arr = span_arr
                        .execute_arrow(Some(scan_ctx.source_field.as_ref()), scan_ctx.ctx)
                        .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    let ancestor_mask: Option<Mask> = match &span_ancestor {
                        Validity::NonNullable | Validity::AllValid => None,
                        Validity::AllInvalid => Some(Mask::new_false(span_len)),
                        Validity::Array(_) => Some(
                            span_ancestor
                                .execute_mask(span_len, scan_ctx.ctx)
                                .map_err(|e| DataFusionError::External(Box::new(e)))?,
                        ),
                    };
                    let arr_bytes = arrow_arr.get_array_memory_size();
                    let expr_scratch = if scan_ctx.key_expr.is_some() {
                        arr_bytes
                    } else {
                        0
                    };
                    let ext_scratch = if scan_ctx.target.has_extremum() {
                        arr_bytes
                    } else {
                        0
                    };
                    let mask_scratch = if ancestor_mask.is_some() {
                        arr_bytes
                    } else {
                        0
                    };
                    let fallback_headroom = arr_bytes
                        .saturating_add(scan_ctx.target.estimate_arrow_growth(&arrow_arr))
                        .saturating_add(expr_scratch)
                        .saturating_add(ext_scratch)
                        .saturating_add(mask_scratch);
                    scan_ctx.sync_reservation(fallback_headroom)?;
                    let external_bytes = scan_ctx
                        .scratch
                        .reserved_bytes()
                        .saturating_add(scan_ctx.dict_state.allocated_bytes())
                        .saturating_add(arr_bytes);
                    let flush_ctx = DictFlushCtx {
                        source_field: scan_ctx.source_field,
                        key_expr: scan_ctx.key_expr,
                        work_diag: scan_ctx.work_diag,
                        cancel: scan_ctx.cancel,
                    };
                    scan_ctx.target.consume_fallback_arrow(
                        &arrow_arr,
                        ancestor_mask.as_ref(),
                        &flush_ctx,
                        Some((scan_ctx.reservation, external_bytes)),
                    )?;
                    drop(arrow_arr);
                    scan_ctx.sync_reservation(0)?;
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use arrow::array::{Array as _, Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::array::{IntoArray as _, VortexSessionExecute as _};
    use vortex::buffer::Buffer;
    use vortex::dtype::FieldNames;
    use vortex_datafusion::VortexScanBatch;

    use super::{DictScanBatchCtx, RetainedDictState, consume_dict_scan_batch};
    use crate::oracle::fused::dictionary::countwalk::{DictGroupAccumulator, DictGroupAggKind};
    use crate::oracle::fused::dictionary::front_light::CodeTileScratch;
    use crate::oracle::fused::memory::FusedReservation;
    use crate::oracle::fused::spec::AggregateOutputMode;

    /// Class C proof: consecutive spans sharing the same dictionary identity
    /// retain `(cnt, touched)` with `dict_counter_allocs == 1` and zero
    /// intermediate flushes, flushing once at worker end and clearing only
    /// touched slots without reallocating when switching to a <= sized dict.
    #[test]
    fn retained_dict_counter_reuses_buffer_across_consecutive_spans_and_clears_only_touched() {
        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();

        // Build a 1,024-entry nullable dictionary where code 2 is SQL NULL.
        let mut dict_entries: Vec<Option<String>> = Vec::with_capacity(1024);
        for i in 0..1024 {
            if i == 2 {
                dict_entries.push(None);
            } else {
                dict_entries.push(Some(format!("https://example.com/path/{i:04}")));
            }
        }
        let shared_values = VarBinViewArray::from_iter_nullable_str(dict_entries).into_array();

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let mut reservation = FusedReservation::new("test-retained-dict", &pool);
        let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
        let mut scratch = CodeTileScratch::new_u32();
        let mut dict_state = RetainedDictState::new();
        let source_field = Arc::new(Field::new("url", DataType::Utf8, true));

        // Feed 5 consecutive spans sharing the EXACT same dictionary values array.
        for span_idx in 0..5_u32 {
            let codes = PrimitiveArray::new(
                Buffer::from(vec![0u32, 1, 2, 1, 3 + span_idx]),
                Validity::NonNullable,
            )
            .into_array();
            let dict_arr = DictArray::try_new(codes, shared_values.clone())
                .expect("dict array")
                .into_array();
            let struct_arr = StructArray::try_new(
                FieldNames::from(["url"]),
                vec![dict_arr],
                5,
                Validity::NonNullable,
            )
            .expect("struct array")
            .into_array();

            let mut scan_ctx = DictScanBatchCtx {
                source_scan_col: 0,
                source_field: &source_field,
                key_expr: None,
                acc: &mut acc,
                scratch: &mut scratch,
                dict_state: &mut dict_state,
                ctx: &mut ctx,
                cancel: None,
                work_diag: None,
                reservation: &mut reservation,
            };
            consume_dict_scan_batch(VortexScanBatch::Vortex(struct_arr), &mut scan_ctx)
                .expect("consume same-dict span");
        }

        assert_eq!(
            dict_state.counter_allocs(),
            1,
            "cnt buffer must be allocated exactly once across consecutive same-dict spans"
        );
        assert_eq!(
            dict_state.flush_count(),
            0,
            "consecutive same-dict spans must not flush until dictionary changes or worker ends"
        );
        let cap_after_first_dict = dict_state.cnt_capacity();

        // Now feed a 6th span with a DIFFERENT, smaller dictionary (512 entries):
        // triggers exactly 1 flush of the first dict, clears ONLY touched slots,
        // and reuses `cnt` with ZERO reallocation!
        let second_values = VarBinViewArray::from_iter_str(
            (0..512).map(|i| format!("https://example.com/path/{i:04}")),
        )
        .into_array();
        let second_codes =
            PrimitiveArray::new(Buffer::from(vec![0u32, 1]), Validity::NonNullable).into_array();
        let second_dict = DictArray::try_new(second_codes, second_values)
            .expect("second dict")
            .into_array();
        let second_struct = StructArray::try_new(
            FieldNames::from(["url"]),
            vec![second_dict],
            2,
            Validity::NonNullable,
        )
        .expect("second struct")
        .into_array();

        {
            let mut scan_ctx = DictScanBatchCtx {
                source_scan_col: 0,
                source_field: &source_field,
                key_expr: None,
                acc: &mut acc,
                scratch: &mut scratch,
                dict_state: &mut dict_state,
                ctx: &mut ctx,
                cancel: None,
                work_diag: None,
                reservation: &mut reservation,
            };
            consume_dict_scan_batch(VortexScanBatch::Vortex(second_struct), &mut scan_ctx)
                .expect("consume second dict span");
        }

        assert_eq!(
            dict_state.flush_count(),
            1,
            "switching dictionaries must flush previous dict exactly once"
        );
        assert_eq!(
            dict_state.counter_allocs(),
            1,
            "switching to a <= sized dictionary must reuse cnt with zero reallocation"
        );
        assert_eq!(dict_state.cnt_capacity(), cap_after_first_dict);

        // Final worker flush.
        dict_state
            .flush(
                &mut acc,
                &scratch,
                &super::DictFlushCtx {
                    source_field: &source_field,
                    key_expr: None,
                    work_diag: None,
                    cancel: None,
                },
                &mut reservation,
            )
            .expect("final flush");
        assert_eq!(dict_state.flush_count(), 2);

        let out_schema = Arc::new(Schema::new(vec![
            Field::new("url", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let batch = acc
            .emit_batch(
                &out_schema,
                &DataType::Utf8,
                AggregateOutputMode::Single,
                None,
                None,
            )
            .expect("emit batch");
        let keys = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("keys");
        let counts = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("counts");

        let mut got: BTreeMap<Option<String>, i64> = BTreeMap::new();
        for r in 0..batch.num_rows() {
            let k = (!keys.is_null(r)).then(|| keys.value(r).to_owned());
            got.insert(k, counts.value(r));
        }
        assert_eq!(
            got.get(&Some("https://example.com/path/0000".to_owned())),
            Some(&6)
        );
        assert_eq!(
            got.get(&Some("https://example.com/path/0001".to_owned())),
            Some(&11)
        );
        assert_eq!(got.get(&None), Some(&5));
        for span_idx in 0..5_u32 {
            let k = format!("https://example.com/path/{:04}", 3 + span_idx);
            assert_eq!(got.get(&Some(k)), Some(&1));
        }
    }

    /// Tight-pool boundary OOM proof for `front_light` counter (`cnt` and
    /// `touched`) growth: verifies `required_bytes_for_dict` pre-admits exact
    /// `cnt` capacity and `touched` doubling capacity, rejects with
    /// `ResourcesExhausted` before resizing/growing, and settles to `0`.
    #[test]
    fn tight_pool_rejects_front_light_counter_growth_and_settles_to_zero() {
        use datafusion::error::DataFusionError;

        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();
        let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
        let scratch_bytes = CodeTileScratch::new_u32().reserved_bytes();

        let make_dict_struct = |vals: vortex::array::ArrayRef, codes: Vec<u32>| {
            let len = codes.len();
            let codes_arr =
                PrimitiveArray::new(Buffer::from(codes), Validity::NonNullable).into_array();
            StructArray::try_new(
                FieldNames::from(["url"]),
                vec![
                    DictArray::try_new(codes_arr, vals)
                        .expect("dict")
                        .into_array(),
                ],
                len,
                Validity::NonNullable,
            )
            .expect("struct")
            .into_array()
        };

        // (a) Isolate non-doubling `cnt` `reserve_exact` resize (`64 -> 100`)
        //     from dictionary header admission.
        let small_vals =
            VarBinViewArray::from_iter_str((0..64).map(|i| format!("k{i:02}"))).into_array();
        let next_vals =
            VarBinViewArray::from_iter_str((0..100).map(|i| format!("m{i:02}"))).into_array();
        let next_owned_bytes = super::resolve_dict_values_slice(&next_vals, &mut ctx, None)
            .expect("resolve next")
            .expect("some dict slice")
            .owned_heap_bytes();

        // Probe exact `acc.allocated_bytes()` after flushing the first 64-entry
        // dictionary so we can pin the exact byte boundary for `cnt` `64 -> 100`.
        let acc_after_flush_bytes = {
            let probe_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
            let mut probe_res = FusedReservation::new("probe", &probe_pool);
            let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
            let mut scratch = CodeTileScratch::new_u32();
            let mut dict_state = RetainedDictState::new();
            let small_struct = make_dict_struct(small_vals.clone(), vec![0, 1, 2, 3]);
            let mut scan_ctx = DictScanBatchCtx {
                source_scan_col: 0,
                source_field: &source_field,
                key_expr: None,
                acc: &mut acc,
                scratch: &mut scratch,
                dict_state: &mut dict_state,
                ctx: &mut ctx,
                cancel: None,
                work_diag: None,
                reservation: &mut probe_res,
            };
            consume_dict_scan_batch(VortexScanBatch::Vortex(small_struct), &mut scan_ctx)
                .expect("probe small");
            dict_state
                .flush(
                    &mut acc,
                    &scratch,
                    &super::DictFlushCtx {
                        source_field: &source_field,
                        key_expr: None,
                        work_diag: None,
                        cancel: None,
                    },
                    &mut probe_res,
                )
                .expect("probe flush");
            acc.allocated_bytes()
        };

        // Exact budget for `scratch + acc + next_owned_bytes + cnt(100) + touched(4)`.
        // Strictly smaller than a doubling `cnt(128)` budget by `28 * 4 = 112` bytes,
        // and strictly larger than `next_owned_bytes + cnt(64) + touched(4)` by
        // `36 * 4 = 144` bytes (so the dictionary header is fully admitted).
        let exact_cnt_100_budget = scratch_bytes
            .saturating_add(acc_after_flush_bytes)
            .saturating_add(next_owned_bytes)
            .saturating_add(100 * size_of::<u32>())
            .saturating_add(4 * size_of::<u32>());
        let doubling_cnt_128_budget = scratch_bytes
            .saturating_add(acc_after_flush_bytes)
            .saturating_add(next_owned_bytes)
            .saturating_add(128 * size_of::<u32>())
            .saturating_add(4 * size_of::<u32>());
        assert!(exact_cnt_100_budget < doubling_cnt_128_budget);

        // (a.1) 1 byte below `exact_cnt_100_budget` must reject specifically at
        //       the `cnt` `64 -> 100` resize without growing `cnt`.
        {
            let pool: Arc<dyn MemoryPool> =
                Arc::new(GreedyMemoryPool::new(exact_cnt_100_budget - 1));
            {
                let mut reservation = FusedReservation::new("test-cnt-exact-oom", &pool);
                let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
                let mut scratch = CodeTileScratch::new_u32();
                let mut dict_state = RetainedDictState::new();

                let small_struct = make_dict_struct(small_vals.clone(), vec![0, 1, 2, 3]);
                let mut scan_ctx = DictScanBatchCtx {
                    source_scan_col: 0,
                    source_field: &source_field,
                    key_expr: None,
                    acc: &mut acc,
                    scratch: &mut scratch,
                    dict_state: &mut dict_state,
                    ctx: &mut ctx,
                    cancel: None,
                    work_diag: None,
                    reservation: &mut reservation,
                };
                consume_dict_scan_batch(VortexScanBatch::Vortex(small_struct), &mut scan_ctx)
                    .expect("small 64-entry dict must fit");
                assert_eq!(dict_state.cnt_capacity(), 64);

                let next_struct = make_dict_struct(next_vals.clone(), vec![0, 1, 2, 3]);
                let mut scan_ctx = DictScanBatchCtx {
                    source_scan_col: 0,
                    source_field: &source_field,
                    key_expr: None,
                    acc: &mut acc,
                    scratch: &mut scratch,
                    dict_state: &mut dict_state,
                    ctx: &mut ctx,
                    cancel: None,
                    work_diag: None,
                    reservation: &mut reservation,
                };
                let err =
                    consume_dict_scan_batch(VortexScanBatch::Vortex(next_struct), &mut scan_ctx)
                        .expect_err("1 byte below exact cnt(100) budget must reject resize");
                assert!(
                    matches!(err, DataFusionError::ResourcesExhausted(_)),
                    "expected ResourcesExhausted, got {err:?}"
                );
                assert_eq!(
                    dict_state.cnt_capacity(),
                    64,
                    "cnt must NOT grow past 64 after pre-admission rejection"
                );
            }
            assert_eq!(
                pool.reserved(),
                0,
                "tight pool must settle to 0 after cnt resize OOM"
            );
        }

        // (a.2) At `exact_cnt_100_budget` (strictly < doubling `cnt(128)`),
        //       `reserve_exact` must succeed with `cnt_capacity() == 100`.
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(exact_cnt_100_budget));
            {
                let mut reservation = FusedReservation::new("test-cnt-exact-fit", &pool);
                let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
                let mut scratch = CodeTileScratch::new_u32();
                let mut dict_state = RetainedDictState::new();

                let small_struct = make_dict_struct(small_vals.clone(), vec![0, 1, 2, 3]);
                let mut scan_ctx = DictScanBatchCtx {
                    source_scan_col: 0,
                    source_field: &source_field,
                    key_expr: None,
                    acc: &mut acc,
                    scratch: &mut scratch,
                    dict_state: &mut dict_state,
                    ctx: &mut ctx,
                    cancel: None,
                    work_diag: None,
                    reservation: &mut reservation,
                };
                consume_dict_scan_batch(VortexScanBatch::Vortex(small_struct), &mut scan_ctx)
                    .expect("small 64-entry dict must fit");

                let next_struct = make_dict_struct(next_vals, vec![0, 1, 2, 3]);
                let mut scan_ctx = DictScanBatchCtx {
                    source_scan_col: 0,
                    source_field: &source_field,
                    key_expr: None,
                    acc: &mut acc,
                    scratch: &mut scratch,
                    dict_state: &mut dict_state,
                    ctx: &mut ctx,
                    cancel: None,
                    work_diag: None,
                    reservation: &mut reservation,
                };
                consume_dict_scan_batch(VortexScanBatch::Vortex(next_struct), &mut scan_ctx)
                    .expect("exact reserve_exact cnt(100) budget must succeed");
                assert_eq!(
                    dict_state.cnt_capacity(),
                    100,
                    "reserve_exact must size cnt to exactly 100 without doubling to 128"
                );
            }
            assert_eq!(pool.reserved(), 0, "pool must settle to 0 on drop");
        }

        // (b) Isolate `touched`-vector doubling capacity crossing (`4 -> 8`
        //     elements = `+16` bytes) on the EXACT SAME bound dictionary
        //     (`fast_same_dict == true`, so 0 dictionary header growth and 0
        //     `cnt` growth).
        let small_owned_bytes = super::resolve_dict_values_slice(&small_vals, &mut ctx, None)
            .expect("resolve small")
            .expect("some small slice")
            .owned_heap_bytes();
        let base_touched_4_budget = scratch_bytes
            .saturating_add(small_owned_bytes)
            .saturating_add(64 * size_of::<u32>())
            .saturating_add(4 * size_of::<u32>());
        let doubling_jump_bytes = 4 * size_of::<u32>(); // 4 -> 8 u32s = 16 bytes

        // (b.1) 1 byte short of the `4 -> 8` doubling jump (`+15` bytes, even
        //       though 1 new `u32` would only be 4 bytes without doubling)
        //       must reject with `ResourcesExhausted` before pushing to `touched`.
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(
                base_touched_4_budget + doubling_jump_bytes - 1,
            ));
            {
                let mut reservation = FusedReservation::new("test-touched-double-oom", &pool);
                let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
                let mut scratch = CodeTileScratch::new_u32();
                let mut dict_state = RetainedDictState::new();

                let span1 = make_dict_struct(small_vals.clone(), vec![0, 1, 2, 3]);
                let mut scan_ctx = DictScanBatchCtx {
                    source_scan_col: 0,
                    source_field: &source_field,
                    key_expr: None,
                    acc: &mut acc,
                    scratch: &mut scratch,
                    dict_state: &mut dict_state,
                    ctx: &mut ctx,
                    cancel: None,
                    work_diag: None,
                    reservation: &mut reservation,
                };
                consume_dict_scan_batch(VortexScanBatch::Vortex(span1), &mut scan_ctx)
                    .expect("span 1 (4 touched codes) must fit");
                let dict_bytes_before = dict_state.allocated_bytes();

                // Reuse the exact same `small_vals` handle and touch 1 new code
                // (`4`), crossing `touched` capacity `4 -> 8`.
                let span2 = make_dict_struct(small_vals.clone(), vec![4]);
                let mut scan_ctx = DictScanBatchCtx {
                    source_scan_col: 0,
                    source_field: &source_field,
                    key_expr: None,
                    acc: &mut acc,
                    scratch: &mut scratch,
                    dict_state: &mut dict_state,
                    ctx: &mut ctx,
                    cancel: None,
                    work_diag: None,
                    reservation: &mut reservation,
                };
                let err = consume_dict_scan_batch(VortexScanBatch::Vortex(span2), &mut scan_ctx)
                    .expect_err("1 byte short of touched 4->8 doubling must be rejected");
                assert!(
                    matches!(err, DataFusionError::ResourcesExhausted(_)),
                    "expected ResourcesExhausted, got {err:?}"
                );
                assert_eq!(
                    dict_state.allocated_bytes(),
                    dict_bytes_before,
                    "touched must NOT have grown after pre-admission rejection"
                );
            }
            assert_eq!(
                pool.reserved(),
                0,
                "tight pool must settle to 0 after touched doubling OOM"
            );
        }

        // (b.2) At exact `base_touched_4_budget + 16`, crossing `4 -> 8` must
        //       succeed and increase `dict_state.allocated_bytes()` by exactly 16.
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(
                base_touched_4_budget + doubling_jump_bytes,
            ));
            {
                let mut reservation = FusedReservation::new("test-touched-double-fit", &pool);
                let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
                let mut scratch = CodeTileScratch::new_u32();
                let mut dict_state = RetainedDictState::new();

                let span1 = make_dict_struct(small_vals.clone(), vec![0, 1, 2, 3]);
                let mut scan_ctx = DictScanBatchCtx {
                    source_scan_col: 0,
                    source_field: &source_field,
                    key_expr: None,
                    acc: &mut acc,
                    scratch: &mut scratch,
                    dict_state: &mut dict_state,
                    ctx: &mut ctx,
                    cancel: None,
                    work_diag: None,
                    reservation: &mut reservation,
                };
                consume_dict_scan_batch(VortexScanBatch::Vortex(span1), &mut scan_ctx)
                    .expect("span 1 must fit");
                let dict_bytes_before = dict_state.allocated_bytes();

                let span2 = make_dict_struct(small_vals, vec![4]);
                let mut scan_ctx = DictScanBatchCtx {
                    source_scan_col: 0,
                    source_field: &source_field,
                    key_expr: None,
                    acc: &mut acc,
                    scratch: &mut scratch,
                    dict_state: &mut dict_state,
                    ctx: &mut ctx,
                    cancel: None,
                    work_diag: None,
                    reservation: &mut reservation,
                };
                consume_dict_scan_batch(VortexScanBatch::Vortex(span2), &mut scan_ctx)
                    .expect("exact touched 4->8 doubling budget must succeed");
                assert_eq!(
                    dict_state.allocated_bytes() - dict_bytes_before,
                    doubling_jump_bytes,
                    "touched must double from 4 to 8 u32s (+16 bytes)"
                );
            }
            assert_eq!(pool.reserved(), 0, "pool must settle to 0 on drop");
        }
    }

    /// Tight-pool boundary OOM proof for expanding derived `concat` expression:
    /// short 2-byte dictionary strings expanded by `concat(url, <2048-byte
    /// constant>)` must pre-admit the post-evaluation `StringArena` slab growth
    /// BEFORE interning, fail with `ResourcesExhausted`, allocate zero arena
    /// bytes, and settle the memory pool to `0`.
    #[test]
    fn tight_pool_rejects_expanding_derived_concat_expr_before_interning() {
        use datafusion::error::DataFusionError;
        use datafusion::logical_expr::ScalarUDF;
        use datafusion::physical_expr::expressions::{Column, Literal};
        use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
        use datafusion::scalar::ScalarValue;

        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();
        let source_field = Arc::new(Field::new("url", DataType::Utf8, true));

        // 16 short 2-byte dictionary entries ("00".."15"): input payload is tiny
        // (~32 bytes), so pre-eval input estimate needs 0 arena slabs (all <= 12 bytes).
        let dict_vals =
            VarBinViewArray::from_iter_str((0..16).map(|i| format!("{i:02}"))).into_array();
        let codes = PrimitiveArray::new(
            Buffer::from((0u32..16).collect::<Vec<_>>()),
            Validity::NonNullable,
        )
        .into_array();
        let dict_arr = DictArray::try_new(codes, dict_vals)
            .expect("dict")
            .into_array();
        let struct_arr = StructArray::try_new(
            FieldNames::from(["url"]),
            vec![dict_arr],
            16,
            Validity::NonNullable,
        )
        .expect("struct")
        .into_array();

        // Derived expression: `concat(col(0), <2048-byte string>)` expands each
        // 2-byte inline input into a 2,050-byte out-of-line string, requiring a
        // 1 MiB StringArena slab when interned.
        let suffix = "x".repeat(2_048);
        let concat_udf: Arc<ScalarUDF> = datafusion::functions::string::concat();
        let concat_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
            "concat",
            concat_udf,
            vec![
                Arc::new(Column::new("url", 0)),
                Arc::new(Literal::new(ScalarValue::Utf8(Some(suffix)))),
            ],
            Arc::new(Field::new("concat_url", DataType::Utf8, true)),
            Arc::new(datafusion::config::ConfigOptions::default()),
        ));

        // Pool admits scratch + counter + input dict + evaluated ~33 KiB batch,
        // but strictly rejects the 1 MiB StringArena slab needed to intern the
        // expanded `concat` outputs.
        let scratch_bytes = CodeTileScratch::new_u32().reserved_bytes();
        let tight_limit = scratch_bytes.saturating_add(256 * 1024);
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
        {
            let mut reservation = FusedReservation::new("test-concat-oom", &pool);
            let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
            let mut scratch = CodeTileScratch::new_u32();
            let mut dict_state = RetainedDictState::new();

            let mut scan_ctx = DictScanBatchCtx {
                source_scan_col: 0,
                source_field: &source_field,
                key_expr: Some(&concat_expr),
                acc: &mut acc,
                scratch: &mut scratch,
                dict_state: &mut dict_state,
                ctx: &mut ctx,
                cancel: None,
                work_diag: None,
                reservation: &mut reservation,
            };
            consume_dict_scan_batch(VortexScanBatch::Vortex(struct_arr), &mut scan_ctx)
                .expect("pass-1 code counting of 16 tiny entries must fit");

            let err = dict_state
                .flush(
                    &mut acc,
                    &scratch,
                    &super::DictFlushCtx {
                        source_field: &source_field,
                        key_expr: Some(&concat_expr),
                        work_diag: None,
                        cancel: None,
                    },
                    &mut reservation,
                )
                .expect_err(
                    "expanding concat output must be rejected before StringArena interning",
                );
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted, got {err:?}"
            );
            assert_eq!(
                acc.keys().arena().allocated_bytes(),
                0,
                "StringArena must allocate 0 bytes when post-eval pre-admission rejects"
            );
        }
        assert_eq!(
            pool.reserved(),
            0,
            "tight pool must settle to 0 after expanding concat OOM"
        );
    }

    /// Verifies that [`DictRegistry::allocated_bytes`] charges decoded
    /// non-`FlatDict` [`VarBinViewArray`] payload bytes when registered and
    /// releases them on [`DictRegistry::clear_retain_capacity`].
    #[test]
    fn dict_registry_charges_decoded_varbinview_payload_bytes() {
        use vortex::mask::Mask;

        use crate::oracle::fused::dictionary::countwalk::{DictRegistry, DictValuesSlice};

        let mut reg = DictRegistry::default();
        assert_eq!(reg.allocated_bytes(), 0);

        let n = 512_usize;
        let payload_len = 128_usize;
        let vals: Vec<Option<String>> = (0..n)
            .map(|i| Some(format!("{i:08}-{}", "z".repeat(payload_len - 9))))
            .collect();
        let slice = DictValuesSlice::VarBinView {
            values: VarBinViewArray::from_iter_nullable_str(vals),
            validity: Mask::new_true(n),
        };
        let expected_owned = slice.owned_heap_bytes();
        assert!(
            expected_owned >= n * payload_len,
            "owned_heap_bytes ({expected_owned}) must cover raw string payload ({})",
            n * payload_len
        );

        let slot = reg.register(slice);
        assert_eq!(slot, 0);
        assert!(
            reg.allocated_bytes() >= expected_owned,
            "DictRegistry::allocated_bytes() ({}) must charge VarBinView payload ({expected_owned})",
            reg.allocated_bytes()
        );
        assert_eq!(reg.varbinview_bytes(), expected_owned);

        reg.clear_retain_capacity();
        assert_eq!(reg.varbinview_bytes(), 0);
        assert!(reg.allocated_bytes() < expected_owned);
    }

    /// Verifies [`resolve_dict_values_slice`] routes compressed (`OnPair`)
    /// string dictionaries carrying storage provenance through the
    /// [`crate::storage::DecodedOnPairCache`] + [`crate::storage::file_cache::ImmutableFileCache`]
    /// attached to `VortexSession`, admitting a single-owner `FlatDict` on miss
    /// and reusing it with zero re-decompression on warm calls.
    #[test]
    fn resolve_dict_values_slice_reuses_decoded_onpair_cache_for_compressed_dicts() {
        use vortex::array::buffer::BufferHandle;
        use vortex::buffer::ByteBuffer;
        use vortex_onpair::{OnPair, OnPairArraySlotsExt as _};

        use crate::oracle::vortex_scan::with_session_decoded_onpair_cache;
        use crate::storage::file_cache::{ImmutableFileCache, ObjectIdentity, path_hash_of};
        use crate::storage::{DecodedOnPairCache, SegmentExternalOwner, SegmentIdentity};

        let file_cache = Arc::new(ImmutableFileCache::new(16 << 20, None));
        let onpair_cache = Arc::new(
            DecodedOnPairCache::new(16 << 20, None)
                .with_immutable_file_cache(Arc::clone(&file_cache)),
        );
        let obj = ObjectIdentity::from_path("warehouse/hits/onpair_dict_test.vortex", None);
        onpair_cache.register_dict_slices(&[((obj, 7), (42, 0))]);

        let mut session = vortex::session::VortexSession::empty();
        vortex_onpair::initialize(&session);
        session = with_session_decoded_onpair_cache(session, Arc::clone(&onpair_cache));
        let mut ctx = session.create_execution_ctx();

        let strings: Vec<String> = (0..128)
            .map(|i| format!("https://cache-hit.example.com/resource/item/{i:04}/payload"))
            .collect();
        let vbv = VarBinViewArray::from_iter_str(strings.iter().map(String::as_str)).into_array();
        let raw_onpair =
            vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), &mut ctx)
                .expect("compress onpair")
                .into_array();
        let view = raw_onpair.as_opt::<OnPair>().expect("onpair array");
        let seg_id = SegmentIdentity {
            tenant_id: wyrd_spec::DataTenantId::new_v7(),
            object: obj,
            segment_id: 7,
        };
        let path_hash = path_hash_of("warehouse/hits/onpair_dict_test.vortex");
        let tag_buf = |bytes: &[u8]| {
            SegmentExternalOwner::tag_buffer(ByteBuffer::copy_from(bytes), seg_id, path_hash)
        };
        let tagged_dict_bytes = BufferHandle::new_host(tag_buf(view.dict_bytes().as_slice()));
        let mut tag_prim = |child: &vortex::array::ArrayRef| -> vortex::array::ArrayRef {
            let prim = child
                .clone()
                .execute::<PrimitiveArray>(&mut ctx)
                .expect("execute primitive child");
            let tagged = tag_buf(prim.buffer_handle().as_host().as_slice());
            PrimitiveArray::from_byte_buffer(tagged, prim.ptype(), Validity::NonNullable)
                .into_array()
        };
        let compressed = OnPair::try_new(
            view.dtype().clone(),
            tagged_dict_bytes,
            tag_prim(view.dict_offsets()),
            tag_prim(view.codes()),
            tag_prim(view.codes_offsets()),
            tag_prim(view.uncompressed_lengths()),
            view.array().validity().expect("validity"),
        )
        .expect("rebuild tagged onpair")
        .into_array();

        // First resolve builds and admits FlatDict into ImmutableFileCache (1 build).
        let first = super::resolve_dict_values_slice(&compressed, &mut ctx, None)
            .expect("first resolve")
            .expect("string dictionary resolves");
        assert!(
            first.entry_hashes().is_some(),
            "ImmutableFileCache-backed OnPair decode must produce cached FlatDict with entry_hashes"
        );
        assert_eq!(file_cache.dict_hot_path_stats().flat_dict_builds, 1);

        // Second resolve on the same compressed values hits ImmutableFileCache
        // with zero additional FlatDict builds and identical slice identity.
        let second = super::resolve_dict_values_slice(&compressed, &mut ctx, None)
            .expect("second resolve")
            .expect("string dictionary resolves on warm hit");
        let hot_stats = file_cache.dict_hot_path_stats();
        assert_eq!(
            hot_stats.flat_dict_builds, 1,
            "warm resolve must reuse cached FlatDict without re-decompressing OnPair"
        );
        assert!(
            hot_stats.flat_dict_hits >= 1,
            "warm resolve must record an ImmutableFileCache FlatDict hit"
        );
        assert_eq!(first.identity_key(), second.identity_key());
        assert_eq!(
            second.get_opt_bytes(7).expect("valid code"),
            Some(strings[7].as_bytes())
        );
    }
}
