//! Dictionary-domain grouped aggregation driver for `oracle/fused/`.
//!
//! Peels `vortex.chunked`, `vortex.slice`, and `vortex.shared` wrappers from
//! each [`VortexScanBatch`] while strictly preserving ancestor `StructArray`
//! validity (always conjoining `struct_arr.validity()` onto every prepared tile
//! and fallback span), extracts [`crate::storage::file_cache::RetainedFlatDict`]
//! in O(1), runs Pass-1 prepared code-tile counting, and runs Pass-2 live-code
//! countwalk transforms and deferred `MIN`/`MAX` ([`countwalk`]). Non-dict
//! flat-string inputs fall back cleanly to Arrow evaluation while accounting for
//! `full_string_fallback_rows`.

pub mod countwalk;

use std::sync::Arc;

use arrow::datatypes::FieldRef;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_plan::metrics::Count;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::{Dict, StructArray, VarBinView, VarBinViewArray};
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx};
use vortex::arrow::ExecuteArrowExt as _;
use vortex::dtype::{DType, PType};
use vortex::encodings::fastlanes::{
    PreparedPrimitive, PrimitiveTile, PrimitiveTileScratch, TileValidity,
};
use vortex::mask::Mask;
use vortex_datafusion::VortexScanBatch;

use self::countwalk::{CodeCountsView, DictGroupAccumulator, DictValuesSlice};
use crate::storage::file_cache::extract_retained_flat_dict;
use crate::vortex_engine::vector::{peel_chunked_and_slice, slice_validity};
use crate::vortex_scan::prepared_lanes::{TILE_ROWS, df_vortex_err};

/// Default non-width floor reported by [`CodeTileScratch::default`] (`4 KiB`).
const CODE_TILE_DEFAULT_FLOOR_BYTES: usize = 4_096;

/// Reusable per-width FastLanes code-tile decode scratch (`<= 1,024` codes/tile)
/// lazily allocating each integer width only on first observed tile of that width.
#[derive(Default)]
pub(crate) struct CodeTileScratch {
    byte_u8: Option<Box<PrimitiveTileScratch<u8>>>,
    half_u16: Option<Box<PrimitiveTileScratch<u16>>>,
    word_u32: Option<Box<PrimitiveTileScratch<u32>>>,
    quad_u64: Option<Box<PrimitiveTileScratch<u64>>>,
}

impl CodeTileScratch {
    /// Creates a tile scratch buffer with pre-allocated `u32` decode storage.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_u32() -> Self {
        Self {
            byte_u8: None,
            half_u16: None,
            word_u32: Some(Box::new(PrimitiveTileScratch::new())),
            quad_u64: None,
        }
    }

    /// Returns currently allocated heap bytes (with a 4 KiB floor when empty).
    #[inline]
    #[must_use]
    pub(crate) fn reserved_bytes(&self) -> usize {
        let live = usize::from(self.byte_u8.is_some()) * size_of::<PrimitiveTileScratch<u8>>()
            + usize::from(self.half_u16.is_some()) * size_of::<PrimitiveTileScratch<u16>>()
            + usize::from(self.word_u32.is_some()) * size_of::<PrimitiveTileScratch<u32>>()
            + usize::from(self.quad_u64.is_some()) * size_of::<PrimitiveTileScratch<u64>>();
        live.max(CODE_TILE_DEFAULT_FLOOR_BYTES)
    }

    /// Returns additional bytes required before decoding a codes array of `dtype`.
    #[inline]
    #[must_use]
    pub(crate) fn missing_width_delta_bytes(&self, dtype: &DType) -> usize {
        self.prospective_reserved_bytes(dtype)
            .saturating_sub(self.reserved_bytes())
    }

    /// Returns total reserved bytes after allocating storage for `dtype`.
    #[inline]
    #[must_use]
    pub(crate) fn prospective_reserved_bytes(&self, dtype: &DType) -> usize {
        let mut live = usize::from(self.byte_u8.is_some()) * size_of::<PrimitiveTileScratch<u8>>()
            + usize::from(self.half_u16.is_some()) * size_of::<PrimitiveTileScratch<u16>>()
            + usize::from(self.word_u32.is_some()) * size_of::<PrimitiveTileScratch<u32>>()
            + usize::from(self.quad_u64.is_some()) * size_of::<PrimitiveTileScratch<u64>>();
        if let DType::Primitive(ptype, _) = dtype {
            match ptype {
                PType::U8 if self.byte_u8.is_none() => {
                    live = live.saturating_add(size_of::<PrimitiveTileScratch<u8>>());
                }
                PType::U16 if self.half_u16.is_none() => {
                    live = live.saturating_add(size_of::<PrimitiveTileScratch<u16>>());
                }
                PType::U32 if self.word_u32.is_none() => {
                    live = live.saturating_add(size_of::<PrimitiveTileScratch<u32>>());
                }
                PType::U64 if self.quad_u64.is_none() => {
                    live = live.saturating_add(size_of::<PrimitiveTileScratch<u64>>());
                }
                _ => {}
            }
        }
        live.max(CODE_TILE_DEFAULT_FLOOR_BYTES)
    }
}

/// Inline capacity for distinct touched dictionary codes before heap spill.
const INLINE_TOUCHED_CAP: usize = 64;

/// Reusable worker-local `(cnt, touched)` code frequency table backing
/// [`RetainedDictState`] across consecutive dictionary spans.
struct DictCodeCounter {
    /// Per-code frequency slots (`0..dict_len`).
    counts: Vec<u32>,
    /// Inline distinct touched code indices (`<= 64` stays zero-heap).
    touched_inline: [u32; INLINE_TOUCHED_CAP],
    /// Count of valid entries stored in `touched_inline`.
    touched_inline_len: usize,
    /// Heap spill buffer once distinct touched codes exceed `64`.
    touched_heap: Vec<u32>,
    /// Accumulated SQL `NULL` row count across tiles.
    null_count: u64,
    /// Total valid + null rows counted since the last clear.
    selected_rows: u64,
    /// Test counter tracking `counts` capacity growths.
    #[cfg(test)]
    allocs: usize,
}

impl Default for DictCodeCounter {
    fn default() -> Self {
        Self {
            counts: Vec::new(),
            touched_inline: [0_u32; INLINE_TOUCHED_CAP],
            touched_inline_len: 0,
            touched_heap: Vec::new(),
            null_count: 0,
            selected_rows: 0,
            #[cfg(test)]
            allocs: 0,
        }
    }
}

impl DictCodeCounter {
    /// Returns heap bytes currently backing `counts` and `touched_heap`.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.counts
            .capacity()
            .saturating_add(self.touched_heap.capacity())
            .saturating_mul(size_of::<u32>())
    }

    /// Returns the retained capacity of `counts` for reuse assertions.
    #[cfg(test)]
    #[inline]
    fn cnt_capacity(&self) -> usize {
        self.counts.capacity()
    }

    /// Returns the count of `counts` allocation/reallocation events.
    #[cfg(test)]
    #[inline]
    const fn alloc_count(&self) -> usize {
        self.allocs
    }

    /// Returns total selected rows counted since the last flush.
    #[inline]
    const fn selected_rows(&self) -> u64 {
        self.selected_rows
    }

    /// Returns `true` when any live codes or `NULL` rows await flushing.
    #[inline]
    fn has_pending(&self) -> bool {
        self.live_code_count() > 0 || self.null_count > 0
    }

    /// Returns the number of distinct live codes accumulated so far.
    #[inline]
    fn live_code_count(&self) -> usize {
        if self.touched_heap.is_empty() {
            self.touched_inline_len
        } else {
            self.touched_heap.len()
        }
    }

    /// Returns `true` if adding `span_len` rows could overflow `u32` counters.
    #[inline]
    fn would_overflow_span(&self, span_len: usize) -> bool {
        self.selected_rows.saturating_add(span_len as u64) > u64::from(u32::MAX)
    }

    /// Estimates required `(counts, touched_heap)` heap bytes for `dict_len` codes.
    #[inline]
    fn required_bytes_for_dict(&self, dict_len: usize, span_len: usize) -> usize {
        let cnt_cap = self.counts.capacity().max(dict_len);
        let add_touched = dict_len.min(span_len);
        let touched_cap = if self.touched_heap.capacity() > 0 {
            let max_len = self.touched_heap.len().saturating_add(add_touched);
            if max_len <= self.touched_heap.capacity() {
                self.touched_heap.capacity()
            } else {
                max_len.max(self.touched_heap.capacity().saturating_mul(2))
            }
        } else if self.touched_inline_len.saturating_add(add_touched) > INLINE_TOUCHED_CAP {
            INLINE_TOUCHED_CAP.saturating_mul(2)
        } else {
            0
        };
        cnt_cap
            .saturating_add(touched_cap)
            .saturating_mul(size_of::<u32>())
    }

    /// Resets touched entries and ensures `counts` covers at least `dict_len`
    /// using `reserve_exact`.
    fn prepare_for_dict(&mut self, dict_len: usize) {
        self.clear_touched();
        if self.counts.len() < dict_len {
            let prev_cap = self.counts.capacity();
            let missing = dict_len - self.counts.len();
            self.counts.reserve_exact(missing);
            self.counts.resize(dict_len, 0);
            #[cfg(test)]
            if self.counts.capacity() != prev_cap {
                self.allocs = self.allocs.saturating_add(1);
            }
            let _ = prev_cap;
        }
    }

    /// Zeroes only touched slots in `counts` and resets pending row tallies.
    fn clear_touched(&mut self) {
        if self.touched_heap.is_empty() {
            for &c in &self.touched_inline[..self.touched_inline_len] {
                if let Some(slot) = self.counts.get_mut(c as usize) {
                    *slot = 0;
                }
            }
        } else {
            for &c in &self.touched_heap {
                if let Some(slot) = self.counts.get_mut(c as usize) {
                    *slot = 0;
                }
            }
            self.touched_heap.clear();
        }
        self.touched_inline_len = 0;
        self.null_count = 0;
        self.selected_rows = 0;
    }

    /// Increments `counts[code]`, recording `code` in `touched` on `0 -> 1`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `code` exceeds `counts.len()`.
    #[inline]
    fn bump(&mut self, code: u32) -> DataFusionResult<()> {
        let idx = code as usize;
        let Some(slot) = self.counts.get_mut(idx) else {
            return Err(DataFusionError::Execution(format!(
                "dictionary code {code} exceeds counter len {}",
                self.counts.len()
            )));
        };
        if *slot == 0 {
            if !self.touched_heap.is_empty() {
                if self.touched_heap.len() == self.touched_heap.capacity() {
                    let grow = self.touched_heap.capacity().max(INLINE_TOUCHED_CAP);
                    self.touched_heap.reserve_exact(grow);
                }
                self.touched_heap.push(code);
            } else if self.touched_inline_len < INLINE_TOUCHED_CAP {
                self.touched_inline[self.touched_inline_len] = code;
                self.touched_inline_len += 1;
            } else {
                self.touched_heap.reserve_exact(INLINE_TOUCHED_CAP * 2);
                self.touched_heap.extend_from_slice(&self.touched_inline);
                self.touched_heap.push(code);
            }
        }
        *slot = slot.wrapping_add(1);
        Ok(())
    }

    /// Accumulates one decoded primitive code tile into `counts` / `null_count`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `to_u32` overflows or a code
    /// exceeds the prepared dictionary length.
    fn consume_tile<T>(
        &mut self,
        tile: PrimitiveTile<'_, T>,
        mut to_u32: impl FnMut(T) -> DataFusionResult<u32>,
    ) -> DataFusionResult<()>
    where
        T: Copy,
    {
        self.selected_rows = self.selected_rows.saturating_add(tile.values.len() as u64);
        match tile.validity {
            TileValidity::AllValid => {
                for &v in tile.values {
                    self.bump(to_u32(v)?)?;
                }
            }
            TileValidity::AllNull => {
                self.null_count = self.null_count.saturating_add(tile.values.len() as u64);
            }
            TileValidity::Mask(mask) => {
                for (&v, &valid) in tile.values.iter().zip(mask.iter()) {
                    if valid {
                        self.bump(to_u32(v)?)?;
                    } else {
                        self.null_count = self.null_count.saturating_add(1);
                    }
                }
            }
        }
        Ok(())
    }

    /// Borrows the accumulated counts as a [`CodeCountsView`] for live-code
    /// expression walks.
    #[inline]
    fn as_counts_view(&self) -> CodeCountsView<'_> {
        let dict_len = self.counts.len();
        let touched = if self.touched_heap.is_empty() {
            &self.touched_inline[..self.touched_inline_len]
        } else {
            &self.touched_heap
        };
        let is_dense = dict_len > 0 && touched.len().saturating_mul(3) >= dict_len;
        CodeCountsView {
            counts: &self.counts,
            touched,
            live_code_count: touched.len(),
            null_count: self.null_count,
            is_dense,
        }
    }
}

/// Decodes `codes` via FastLanes [`PreparedPrimitive`] tiles of at most `1,024`
/// rows and accumulates frequencies into `counter`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or invalid code
/// conversion, or propagates Vortex decoding errors.
fn count_prepared_dict_codes(
    codes: &VortexArrayRef,
    ancestor: &Validity,
    counter: &mut DictCodeCounter,
    scratch: &mut CodeTileScratch,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<bool> {
    let ancestors = [ancestor.clone()];
    match codes.dtype() {
        DType::Primitive(PType::U8, _) => {
            let Some(prep) = PreparedPrimitive::<u8>::try_new(codes.clone(), &ancestors, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
            else {
                return Ok(false);
            };
            let buf = scratch
                .byte_u8
                .get_or_insert_with(|| Box::new(PrimitiveTileScratch::new()));
            let len = prep.len();
            let mut off = 0;
            while off < len {
                check_cancelled(cancel)?;
                let end = (off + TILE_ROWS).min(len);
                let tile = prep.decode_tile(off..end, buf).map_err(df_vortex_err)?;
                counter.consume_tile(tile, |v| Ok(u32::from(v)))?;
                off = end;
            }
            Ok(true)
        }
        DType::Primitive(PType::U16, _) => {
            let Some(prep) = PreparedPrimitive::<u16>::try_new(codes.clone(), &ancestors, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
            else {
                return Ok(false);
            };
            let buf = scratch
                .half_u16
                .get_or_insert_with(|| Box::new(PrimitiveTileScratch::new()));
            let len = prep.len();
            let mut off = 0;
            while off < len {
                check_cancelled(cancel)?;
                let end = (off + TILE_ROWS).min(len);
                let tile = prep.decode_tile(off..end, buf).map_err(df_vortex_err)?;
                counter.consume_tile(tile, |v| Ok(u32::from(v)))?;
                off = end;
            }
            Ok(true)
        }
        DType::Primitive(PType::U32, _) => {
            let Some(prep) = PreparedPrimitive::<u32>::try_new(codes.clone(), &ancestors, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
            else {
                return Ok(false);
            };
            let buf = scratch
                .word_u32
                .get_or_insert_with(|| Box::new(PrimitiveTileScratch::new()));
            let len = prep.len();
            let mut off = 0;
            while off < len {
                check_cancelled(cancel)?;
                let end = (off + TILE_ROWS).min(len);
                let tile = prep.decode_tile(off..end, buf).map_err(df_vortex_err)?;
                counter.consume_tile(tile, Ok)?;
                off = end;
            }
            Ok(true)
        }
        DType::Primitive(PType::U64, _) => {
            let Some(prep) = PreparedPrimitive::<u64>::try_new(codes.clone(), &ancestors, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
            else {
                return Ok(false);
            };
            let buf = scratch
                .quad_u64
                .get_or_insert_with(|| Box::new(PrimitiveTileScratch::new()));
            let len = prep.len();
            let mut off = 0;
            while off < len {
                check_cancelled(cancel)?;
                let end = (off + TILE_ROWS).min(len);
                let tile = prep.decode_tile(off..end, buf).map_err(df_vortex_err)?;
                counter.consume_tile(tile, |v| {
                    u32::try_from(v).map_err(|_| {
                        DataFusionError::Execution(format!("u64 dictionary code {v} overflows u32"))
                    })
                })?;
                off = end;
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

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
    /// Whether acquisition was counted by [`crate::storage::dictionary::diagnostics::DictLifecycleScope`].
    #[cfg(any(test, feature = "test-support"))]
    observed: bool,
}

impl BoundDict {
    /// Binds one part's dictionary slice and records part-borrower acquisition
    /// when a dictionary lifecycle scope is active.
    #[inline]
    fn new(values_ref: VortexArrayRef, dict_slice: DictValuesSlice) -> Self {
        #[cfg(any(test, feature = "test-support"))]
        let observed = crate::storage::dictionary::diagnostics::record_part_borrower_acquired();
        Self {
            values_ref,
            dict_slice,
            #[cfg(any(test, feature = "test-support"))]
            observed,
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for BoundDict {
    fn drop(&mut self) {
        if self.observed {
            crate::storage::dictionary::diagnostics::record_part_borrower_released();
        }
    }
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
/// Accumulates `(cnt: Vec<u32>, touched: Vec<u32>)` inside [`DictCodeCounter`]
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
    counter: DictCodeCounter,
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
        reservation: &mut crate::fused::memory::FusedReservation,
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
            &self.counter.as_counts_view(),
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

    /// Releases the bound dictionary handle after flushing so pinned dictionary
    /// buffers do not outlive the scan worker.
    pub(crate) fn unbind(&mut self) {
        self.counter.clear_touched();
        self.bound = None;
    }
}

/// Internal borrowed execution context driving [`consume_dict_scan_batch`].
struct InnerScanBatchCtx<'a> {
    /// Column index into the raw `DataSourceExec` output schema.
    source_scan_col: usize,
    /// Arrow field metadata for `source_scan_col`.
    source_field: &'a FieldRef,
    /// Optional single-column `GROUP BY` transform rewritten to `Column(0)`.
    key_expr: Option<&'a Arc<dyn PhysicalExpr>>,
    /// Target cross-file dictionary group accumulator.
    acc: &'a mut DictGroupAccumulator,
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
    reservation: &'a mut crate::fused::memory::FusedReservation,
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
            .saturating_add(self.acc.allocated_bytes())
            .saturating_add(extra_bytes);
        self.reservation.sync(target)
    }

    /// Flushes `dict_state` into `self.acc` using this context's flush metadata.
    fn flush_dict_state(&mut self) -> DataFusionResult<()> {
        let flush_ctx = DictFlushCtx {
            source_field: self.source_field,
            key_expr: self.key_expr,
            work_diag: self.work_diag,
            cancel: self.cancel,
        };
        self.dict_state
            .flush(self.acc, self.scratch, &flush_ctx, self.reservation)
    }

    /// Returns whether fingerprint-only dictionary decoding is permitted for
    /// this key expression.
    fn allow_fingerprint_only(&self) -> bool {
        self.key_expr.is_some_and(|expr| {
            let input_schema = Arc::new(arrow::datatypes::Schema::new(vec![Arc::clone(
                self.source_field,
            )]));
            matches!(
                crate::vortex_engine::dict_eval::detect_native_kernel(expr, &input_schema,),
                Some(crate::vortex_engine::dict_eval::NativeKernel::PrefixDelimExtract(_))
            )
        })
    }

    /// Consumes a pre-decoded Arrow [`arrow::record_batch::RecordBatch`]
    /// through the fallback sink path with reservation pre-admission.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// refuses fallback headroom, or propagates any sink error.
    fn consume_arrow_batch(
        &mut self,
        rb: &arrow::record_batch::RecordBatch,
    ) -> DataFusionResult<()> {
        if rb.num_rows() == 0 {
            return Ok(());
        }
        let col = rb.column(self.source_scan_col);
        let col_bytes = col.get_array_memory_size();
        let expr_scratch = if self.key_expr.is_some() {
            col_bytes
        } else {
            0
        };
        let ext_scratch = if self.acc.has_extremum() {
            col_bytes
        } else {
            0
        };
        let fallback_headroom = self
            .acc
            .estimate_arrow_growth(col)
            .saturating_add(expr_scratch)
            .saturating_add(ext_scratch);
        self.sync_reservation(fallback_headroom)?;
        let external_bytes = self
            .scratch
            .reserved_bytes()
            .saturating_add(self.dict_state.allocated_bytes());
        let flush_ctx = DictFlushCtx {
            source_field: self.source_field,
            key_expr: self.key_expr,
            work_diag: self.work_diag,
            cancel: self.cancel,
        };
        let res = self.acc.consume_fallback_arrow_with_reservation(
            col,
            None,
            &flush_ctx,
            Some((self.reservation, external_bytes)),
        );
        self.sync_reservation(0)?;
        res
    }

    /// Binds `values` as the active dictionary for a span of length `span_len`,
    /// flushing the prior dictionary state when switching identities or when
    /// the current span would overflow `u32` code counters.
    ///
    /// Returns `Ok(true)` when a dictionary slice is bound and ready for
    /// prepared code-tile counting, or `Ok(false)` when `values` must fall
    /// back to full-string Arrow decoding.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, memory-pool refusal, or dictionary decoding
    /// errors.
    fn bind_dict_for_span(
        &mut self,
        values: VortexArrayRef,
        span_len: usize,
        codes_dtype: &DType,
    ) -> DataFusionResult<bool> {
        let fast_same_dict = self
            .dict_state
            .bound
            .as_ref()
            .is_some_and(|b| VortexArrayRef::ptr_eq(&b.values_ref, &values));
        if fast_same_dict {
            if self.dict_state.counter.would_overflow_span(span_len) {
                self.flush_dict_state()?;
            }
            return Ok(true);
        }

        let allow_fp = self.allow_fingerprint_only();
        let Some(dict_slice) = resolve_dict_values_slice(&values, self.ctx, self.cancel, allow_fp)?
        else {
            tracing::debug!(
                values_encoding = %values.encoding_id(),
                values_dtype = %values.dtype(),
                allow_fp,
                "dictionary values could not be resolved for code-domain counting"
            );
            return Ok(false);
        };

        let same_identity = self
            .dict_state
            .bound
            .as_ref()
            .is_some_and(|b| b.dict_slice.identity_key() == dict_slice.identity_key());
        if same_identity {
            if let Some(b) = self.dict_state.bound.as_mut() {
                b.values_ref = values;
            }
            if self.dict_state.counter.would_overflow_span(span_len) {
                self.flush_dict_state()?;
            }
            return Ok(true);
        }

        // Flush the previous dictionary's touched codes and clear ONLY touched
        // slots before binding the new dictionary.
        self.flush_dict_state()?;
        let dict_len = dict_slice.len();
        let req_counter_bytes = self
            .dict_state
            .counter
            .required_bytes_for_dict(dict_len, span_len)
            .saturating_add(dict_slice.owned_heap_bytes());
        let scratch_delta = self.scratch.missing_width_delta_bytes(codes_dtype);
        let extra = req_counter_bytes
            .saturating_sub(self.dict_state.allocated_bytes())
            .saturating_add(scratch_delta);
        self.sync_reservation(extra)?;
        self.dict_state.counter.prepare_for_dict(dict_len);
        // Release the previous part's dictionary borrower before acquiring the
        // next part's dictionary borrower.
        self.dict_state.bound = None;
        self.dict_state.bound = Some(BoundDict::new(values, dict_slice));
        Ok(true)
    }

    /// Attempts to count one dictionary-encoded Vortex span in the code domain.
    ///
    /// Returns `Ok(true)` if the span was consumed via prepared code-tile
    /// counting, or `Ok(false)` if the caller should fall back to Arrow
    /// decoding.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a front-coded fingerprint
    /// dictionary lacks prepared `u8`/`u16`/`u32` codes, or propagates
    /// cancellation, reservation, or Vortex decoding errors.
    fn try_consume_dict_span(
        &mut self,
        values: VortexArrayRef,
        codes_raw: VortexArrayRef,
        span_off: usize,
        span_len: usize,
        span_ancestor: &Validity,
    ) -> DataFusionResult<bool> {
        let codes_dtype = codes_raw.dtype().clone();
        if !self.bind_dict_for_span(values, span_len, &codes_dtype)? {
            return Ok(false);
        }

        let (dict_len, bound_owned_bytes) = self.dict_state.bound.as_ref().map_or((0, 0), |b| {
            (b.dict_slice.len(), b.dict_slice.owned_heap_bytes())
        });
        let req_counter_bytes = self
            .dict_state
            .counter
            .required_bytes_for_dict(dict_len, span_len)
            .saturating_add(bound_owned_bytes);
        let scratch_delta = self.scratch.missing_width_delta_bytes(&codes_dtype);
        let extra = req_counter_bytes
            .saturating_sub(self.dict_state.allocated_bytes())
            .saturating_add(scratch_delta);
        if extra > 0 {
            self.sync_reservation(extra)?;
        }

        let codes_span = if span_off == 0 && span_len == codes_raw.len() {
            codes_raw
        } else {
            codes_raw
                .slice(span_off..span_off + span_len)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        };
        let rows_before = self.dict_state.counter.selected_rows();
        let mut used_prepared = count_prepared_dict_codes(
            &codes_span,
            span_ancestor,
            &mut self.dict_state.counter,
            self.scratch,
            self.ctx,
            self.cancel,
        )?;
        if !used_prepared
            && !self
                .dict_state
                .bound
                .as_ref()
                .is_some_and(|b| matches!(b.dict_slice, DictValuesSlice::FrontCodedFingerprints(_)))
        {
            used_prepared = self.try_count_materialized_codes(&codes_span, span_ancestor)?;
        }
        if used_prepared {
            if let Some(diag) = self.work_diag {
                let rows = usize::try_from(
                    self.dict_state
                        .counter
                        .selected_rows()
                        .saturating_sub(rows_before),
                )
                .unwrap_or(usize::MAX);
                diag.code_domain_rows.add(rows);
            }
            return Ok(true);
        }
        if self
            .dict_state
            .bound
            .as_ref()
            .is_some_and(|b| matches!(b.dict_slice, DictValuesSlice::FrontCodedFingerprints(_)))
        {
            return Err(DataFusionError::Internal(
                "front-coded fingerprint dictionary requires u8/u16/u32 prepared code counting"
                    .to_owned(),
            ));
        }
        tracing::debug!(
            codes_encoding = %codes_span.encoding_id(),
            codes_dtype = %codes_span.dtype(),
            "dictionary codes remained unprepared for code-domain counting"
        );
        Ok(false)
    }

    /// Materializes unsigned integer `codes_span` into a host-resident
    /// [`vortex::array::arrays::PrimitiveArray`] under `self.reservation` when
    /// the wrapped encoding (for example `Filter` or `Masked` codes) is not
    /// directly prepared, then counts it in the code domain.
    ///
    /// # Errors
    ///
    /// Propagates reservation refusals, cancellation, Vortex execution errors,
    /// or `u64` code overflow errors.
    fn try_count_materialized_codes(
        &mut self,
        codes_span: &VortexArrayRef,
        span_ancestor: &Validity,
    ) -> DataFusionResult<bool> {
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::PrimitiveArray;

        let DType::Primitive(ptype, _) = codes_span.dtype() else {
            return Ok(false);
        };
        if !ptype.is_unsigned_int() {
            return Ok(false);
        }
        let mat_bytes = codes_span
            .len()
            .saturating_mul(ptype.byte_width())
            .saturating_add(codes_span.len().div_ceil(8));
        // Preserve previously admitted counter and tile-scratch headroom while
        // adding the transient materialized-codes allocation on top.
        let prior_reserved = self.reservation.reserved();
        self.reservation
            .sync(prior_reserved.saturating_add(mat_bytes))?;
        let res = (|| {
            let mat = codes_span
                .clone()
                .execute::<PrimitiveArray>(self.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
                .into_array();
            count_prepared_dict_codes(
                &mat,
                span_ancestor,
                &mut self.dict_state.counter,
                self.scratch,
                self.ctx,
                self.cancel,
            )
        })();
        let sync_res = self.sync_reservation(0);
        match (res, sync_res) {
            (Err(err), _) | (_, Err(err)) => Err(err),
            (Ok(used), Ok(())) => Ok(used),
        }
    }

    /// Decodes a non-dictionary or ineligible Vortex column span to Arrow and
    /// feeds it through the fallback sink path while preserving ancestor
    /// validity and reservation accounting.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on reservation refusal,
    /// or propagates Vortex decoding, mask execution, or sink errors.
    fn consume_fallback_vortex_span(
        &mut self,
        unwrapped_leaf: VortexArrayRef,
        span_off: usize,
        span_len: usize,
        span_ancestor: &Validity,
    ) -> DataFusionResult<()> {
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
        self.sync_reservation(span_len.saturating_mul(128))?;
        let arrow_arr = span_arr
            .execute_arrow(Some(self.source_field.as_ref()), self.ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let ancestor_mask: Option<Mask> = match span_ancestor {
            Validity::NonNullable | Validity::AllValid => None,
            Validity::AllInvalid => Some(Mask::new_false(span_len)),
            Validity::Array(_) => Some(
                span_ancestor
                    .execute_mask(span_len, self.ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?,
            ),
        };
        let arr_bytes = arrow_arr.get_array_memory_size();
        let expr_scratch = if self.key_expr.is_some() {
            arr_bytes
        } else {
            0
        };
        let ext_scratch = if self.acc.has_extremum() {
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
            .saturating_add(self.acc.estimate_arrow_growth(&arrow_arr))
            .saturating_add(expr_scratch)
            .saturating_add(ext_scratch)
            .saturating_add(mask_scratch);
        self.sync_reservation(fallback_headroom)?;
        let external_bytes = self
            .scratch
            .reserved_bytes()
            .saturating_add(self.dict_state.allocated_bytes())
            .saturating_add(arr_bytes);
        let flush_ctx = DictFlushCtx {
            source_field: self.source_field,
            key_expr: self.key_expr,
            work_diag: self.work_diag,
            cancel: self.cancel,
        };
        self.acc.consume_fallback_arrow_with_reservation(
            &arrow_arr,
            ancestor_mask.as_ref(),
            &flush_ctx,
            Some((self.reservation, external_bytes)),
        )?;
        drop(arrow_arr);
        self.sync_reservation(0)?;
        Ok(())
    }

    /// Consumes a peeled Vortex chunk by walking outer struct leaves and
    /// source-column spans while preserving ancestor struct validity.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, reservation, Vortex decoding, or sink errors.
    fn consume_vortex_chunk(&mut self, chunk: &VortexArrayRef) -> DataFusionResult<()> {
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
                .execute::<StructArray>(self.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;

            // Always preserve ancestor `StructArray` validity so column spans
            // never drop parent struct nulls.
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
                struct_arr.unmasked_field(self.source_scan_col),
                base_off,
                base_len,
                0,
                &mut col_spans,
            );

            for &(ref col_leaf, span_off, span_len, local_start) in &col_spans {
                if span_len == 0 {
                    continue;
                }
                check_cancelled(self.cancel)?;
                let span_ancestor = if local_start == 0 && span_len == base_len {
                    base_ancestor.clone()
                } else {
                    slice_validity(&base_ancestor, local_start, span_len)?
                };
                self.consume_col_leaf(
                    col_leaf.clone(),
                    span_off..(span_off + span_len),
                    span_ancestor,
                )?;
            }
        }
        Ok(())
    }

    /// Consumes one peeled column leaf span while preserving `Dict` identity
    /// across `Shared`, `Slice`, `Masked`, `Filter`, and `Chunked` wrappers.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, reservation, Vortex decoding, or sink errors.
    fn consume_col_leaf(
        &mut self,
        col_leaf: VortexArrayRef,
        range: std::ops::Range<usize>,
        span_ancestor: Validity,
    ) -> DataFusionResult<()> {
        use crate::fused::grouped_exec::{UnwrappedDictLeaf, unwrap_dict_leaves};
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::DictArray;

        let mut leaves = Vec::new();
        unwrap_dict_leaves(col_leaf, range, vec![span_ancestor], &mut leaves)?;
        for item in leaves {
            check_cancelled(self.cancel)?;
            match item {
                UnwrappedDictLeaf::AllNull(null_rows) => {
                    let external_bytes = self
                        .scratch
                        .reserved_bytes()
                        .saturating_add(self.dict_state.allocated_bytes());
                    self.acc.consume_null_rows(
                        null_rows as u64,
                        self.source_field,
                        self.key_expr,
                        Some((self.reservation, external_bytes)),
                    )?;
                }
                UnwrappedDictLeaf::Dict {
                    values,
                    codes_span,
                    ancestors,
                } => {
                    let len = codes_span.len();
                    let anc = conjoin_ancestors_validity(&ancestors, len, self.ctx)?;
                    if !self.try_consume_dict_span(
                        values.clone(),
                        codes_span.clone(),
                        0,
                        len,
                        &anc,
                    )? {
                        let real_values = crate::vortex_scan::expand_front_coded_values_for_arrow(
                            values, self.ctx,
                        )?;
                        let fallback_arr = DictArray::try_new(codes_span, real_values)
                            .map_err(|e| DataFusionError::External(Box::new(e)))?
                            .into_array();
                        self.consume_fallback_vortex_span(fallback_arr, 0, len, &anc)?;
                    }
                }
                UnwrappedDictLeaf::NonDict { leaf, ancestors } => {
                    let len = leaf.len();
                    let anc = conjoin_ancestors_validity(&ancestors, len, self.ctx)?;
                    self.consume_fallback_vortex_span(leaf, 0, len, &anc)?;
                }
            }
        }
        Ok(())
    }
}

/// Conjoins `ancestors` into one [`Validity`] over `len` rows, avoiding mask
/// allocation for zero or one ancestor layer.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if executing an ancestor validity
/// mask fails.
fn conjoin_ancestors_validity(
    ancestors: &[Validity],
    len: usize,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Validity> {
    match ancestors {
        [] => Ok(Validity::AllValid),
        [single] => Ok(single.clone()),
        many => Ok(
            crate::fused::grouped_exec::conjoin_ancestors_mask(many, len, ctx)?.map_or(
                Validity::AllValid,
                |mask| match mask {
                    Mask::AllTrue(_) => Validity::AllValid,
                    Mask::AllFalse(_) => Validity::AllInvalid,
                    Mask::Values(values) => Validity::from(values.bit_buffer().clone()),
                },
            ),
        ),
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
    pub(crate) reservation: &'a mut crate::fused::memory::FusedReservation,
}

/// Checks `cancel` and returns a cancellation execution error if triggered.
#[inline]
fn check_cancelled(cancel: Option<&CancellationToken>) -> DataFusionResult<()> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    Ok(())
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
pub(super) fn resolve_dict_values_slice(
    values: &VortexArrayRef,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
    allow_fingerprint_only: bool,
) -> DataFusionResult<Option<DictValuesSlice>> {
    if let Some(retained) = extract_retained_flat_dict(values) {
        Ok(Some(DictValuesSlice::Flat(retained)))
    } else if allow_fingerprint_only
        && let Some(fp_entry) =
            crate::vortex_scan::try_resolve_front_coded_fingerprints(values, ctx)?
    {
        Ok(Some(DictValuesSlice::FrontCodedFingerprints(fp_entry)))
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
        if let Some(onpair_cache) = crate::vortex_scan::session_decoded_onpair_cache(ctx.session())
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
        acc: scan_ctx.acc,
        scratch: scan_ctx.scratch,
        dict_state: scan_ctx.dict_state,
        ctx: scan_ctx.ctx,
        cancel: scan_ctx.cancel,
        work_diag: scan_ctx.work_diag,
        reservation: scan_ctx.reservation,
    };
    consume_dict_scan_batch_inner(batch, &mut inner)
}

/// Shared implementation for [`consume_dict_scan_batch`].
fn consume_dict_scan_batch_inner(
    batch: VortexScanBatch,
    scan_ctx: &mut InnerScanBatchCtx<'_>,
) -> DataFusionResult<()> {
    check_cancelled(scan_ctx.cancel)?;
    match batch {
        VortexScanBatch::Arrow(rb) => scan_ctx.consume_arrow_batch(&rb),
        VortexScanBatch::Vortex(chunk) => scan_ctx.consume_vortex_chunk(&chunk),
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

    use super::{CodeTileScratch, DictScanBatchCtx, RetainedDictState, consume_dict_scan_batch};
    use crate::fused::dictionary::countwalk::{DictGroupAccumulator, DictGroupAggKind};
    use crate::fused::memory::FusedReservation;
    use crate::fused::spec::AggregateOutputMode;

    /// Builds a 1-column `StructArray` wrapping a `DictArray` of `codes` over `vals`.
    fn make_url_dict_struct(
        vals: vortex::array::ArrayRef,
        codes: Vec<u32>,
    ) -> vortex::array::ArrayRef {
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
    }

    /// Reusable single-column dictionary scan test harness bundling accumulator,
    /// scratch, retained dict state, and reservation for concise test cases.
    struct DictScanHarness {
        /// Source column Arrow field.
        source_field: Arc<Field>,
        /// Group accumulator under test.
        acc: DictGroupAccumulator,
        /// Reusable tile scratch buffer.
        scratch: CodeTileScratch,
        /// Retained dictionary counter state.
        dict_state: RetainedDictState,
        /// Memory reservation backed by the test pool.
        reservation: FusedReservation,
    }

    impl DictScanHarness {
        /// Creates a new `COUNT(*)` harness bound to `pool` with lazy
        /// [`CodeTileScratch::default`] matching production scan workers.
        fn new_lazy(name: &str, pool: &Arc<dyn MemoryPool>) -> Self {
            Self {
                source_field: Arc::new(Field::new("url", DataType::Utf8, true)),
                acc: DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]),
                scratch: CodeTileScratch::default(),
                dict_state: RetainedDictState::new(),
                reservation: FusedReservation::new(name, pool),
            }
        }

        /// Creates a new `COUNT(*)` harness bound to `pool`.
        fn new(name: &str, pool: &Arc<dyn MemoryPool>) -> Self {
            Self {
                source_field: Arc::new(Field::new("url", DataType::Utf8, true)),
                acc: DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]),
                scratch: CodeTileScratch::new_u32(),
                dict_state: RetainedDictState::new(),
                reservation: FusedReservation::new(name, pool),
            }
        }

        /// Consumes one Vortex struct batch into this harness.
        fn consume_vortex(
            &mut self,
            batch: vortex::array::ArrayRef,
            key_expr: Option<&Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
            ctx: &mut vortex::array::ExecutionCtx,
        ) -> datafusion::error::Result<()> {
            let mut scan_ctx = DictScanBatchCtx {
                source_scan_col: 0,
                source_field: &self.source_field,
                key_expr,
                acc: &mut self.acc,
                scratch: &mut self.scratch,
                dict_state: &mut self.dict_state,
                ctx,
                cancel: None,
                work_diag: None,
                reservation: &mut self.reservation,
            };
            consume_dict_scan_batch(VortexScanBatch::Vortex(batch), &mut scan_ctx)
        }

        /// Flushes `self.dict_state` into `self.acc`.
        fn flush(
            &mut self,
            key_expr: Option<&Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
        ) -> datafusion::error::Result<()> {
            self.dict_state.flush(
                &mut self.acc,
                &self.scratch,
                &super::DictFlushCtx {
                    source_field: &self.source_field,
                    key_expr,
                    work_diag: None,
                    cancel: None,
                },
                &mut self.reservation,
            )
        }
    }

    /// Emits `acc` as `(Option<String> -> i64)` counts for assertions.
    fn collect_utf8_counts(acc: &DictGroupAccumulator) -> BTreeMap<Option<String>, i64> {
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
        got
    }

    /// Class C proof: consecutive spans sharing the same dictionary identity
    /// retain `(cnt, touched)` with `dict_counter_allocs == 1` and zero
    /// intermediate flushes, flushing once at worker end and clearing only
    /// touched slots without reallocating when switching to a <= sized dict.
    #[test]
    fn retained_dict_counter_reuses_buffer_across_consecutive_spans_and_clears_only_touched() {
        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();

        // Build a 1,024-entry nullable dictionary where code 2 is SQL NULL.
        let dict_entries: Vec<Option<String>> = (0..1024)
            .map(|i| (i != 2).then(|| format!("https://example.com/path/{i:04}")))
            .collect();
        let shared_values = VarBinViewArray::from_iter_nullable_str(dict_entries).into_array();

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let mut h = DictScanHarness::new("test-retained-dict", &pool);

        // Feed 5 consecutive spans sharing the EXACT same dictionary values array.
        for span_idx in 0..5_u32 {
            let batch = make_url_dict_struct(shared_values.clone(), vec![0, 1, 2, 1, 3 + span_idx]);
            h.consume_vortex(batch, None, &mut ctx)
                .expect("consume same-dict span");
        }

        assert_eq!(
            h.dict_state.counter_allocs(),
            1,
            "cnt buffer must be allocated exactly once across consecutive same-dict spans"
        );
        assert_eq!(
            h.dict_state.flush_count(),
            0,
            "consecutive same-dict spans must not flush until dictionary changes or worker ends"
        );
        let cap_after_first_dict = h.dict_state.cnt_capacity();

        // Now feed a 6th span with a DIFFERENT, smaller dictionary (512 entries):
        // triggers exactly 1 flush of the first dict, clears ONLY touched slots,
        // and reuses `cnt` with ZERO reallocation!
        let second_values = VarBinViewArray::from_iter_str(
            (0..512).map(|i| format!("https://example.com/path/{i:04}")),
        )
        .into_array();
        let second_struct = make_url_dict_struct(second_values, vec![0, 1]);
        h.consume_vortex(second_struct, None, &mut ctx)
            .expect("consume second dict span");

        assert_eq!(
            h.dict_state.flush_count(),
            1,
            "switching dictionaries must flush previous dict exactly once"
        );
        assert_eq!(
            h.dict_state.counter_allocs(),
            1,
            "switching to a <= sized dictionary must reuse cnt with zero reallocation"
        );
        assert_eq!(h.dict_state.cnt_capacity(), cap_after_first_dict);

        h.flush(None).expect("final flush");
        assert_eq!(h.dict_state.flush_count(), 2);

        let got = collect_utf8_counts(&h.acc);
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

    /// Verifies exact `cnt` non-doubling resize (`64 -> 100`) boundary: 1 byte
    /// short rejects without growing `cnt`, and exact budget succeeds with
    /// `cnt_capacity() == 100`.
    fn assert_cnt_resize_boundary(
        small_vals: &vortex::array::ArrayRef,
        next_vals: &vortex::array::ArrayRef,
        exact_cnt_100_budget: usize,
        ctx: &mut vortex::array::ExecutionCtx,
    ) {
        use datafusion::error::DataFusionError;

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(exact_cnt_100_budget - 1));
        {
            let mut h = DictScanHarness::new("test-cnt-exact-oom", &pool);
            h.consume_vortex(
                make_url_dict_struct(small_vals.clone(), vec![0, 1, 2, 3]),
                None,
                ctx,
            )
            .expect("small 64-entry dict must fit");
            assert_eq!(h.dict_state.cnt_capacity(), 64);

            let err = h
                .consume_vortex(
                    make_url_dict_struct(next_vals.clone(), vec![0, 1, 2, 3]),
                    None,
                    ctx,
                )
                .expect_err("1 byte below exact cnt(100) budget must reject resize");
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted, got {err:?}"
            );
            assert_eq!(
                h.dict_state.cnt_capacity(),
                64,
                "cnt must NOT grow past 64 after pre-admission rejection"
            );
        }
        assert_eq!(
            pool.reserved(),
            0,
            "tight pool must settle to 0 after cnt resize OOM"
        );

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(exact_cnt_100_budget));
        {
            let mut h = DictScanHarness::new("test-cnt-exact-fit", &pool);
            h.consume_vortex(
                make_url_dict_struct(small_vals.clone(), vec![0, 1, 2, 3]),
                None,
                ctx,
            )
            .expect("small 64-entry dict must fit");
            h.consume_vortex(
                make_url_dict_struct(next_vals.clone(), vec![0, 1, 2, 3]),
                None,
                ctx,
            )
            .expect("exact reserve_exact cnt(100) budget must succeed");
            assert_eq!(
                h.dict_state.cnt_capacity(),
                100,
                "reserve_exact must size cnt to exactly 100 without doubling to 128"
            );
        }
        assert_eq!(pool.reserved(), 0, "pool must settle to 0 on drop");
    }

    /// Verifies exact `touched` inline-to-heap spill (`64 inline -> 128 heap`,
    /// `+512` bytes) boundary on the same bound dictionary: 1 byte short rejects
    /// without growing `touched`, and exact budget succeeds with `+512` bytes.
    fn assert_touched_doubling_boundary(
        large_vals: &vortex::array::ArrayRef,
        base_touched_64_budget: usize,
        spill_jump_bytes: usize,
        ctx: &mut vortex::array::ExecutionCtx,
    ) {
        use datafusion::error::DataFusionError;

        let initial_codes: Vec<u32> = (0..64).collect();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(
            base_touched_64_budget + spill_jump_bytes - 1,
        ));
        {
            let mut h = DictScanHarness::new("test-touched-double-oom", &pool);
            h.consume_vortex(
                make_url_dict_struct(large_vals.clone(), initial_codes.clone()),
                None,
                ctx,
            )
            .expect("span 1 (64 inline touched codes) must fit");
            let dict_bytes_before = h.dict_state.allocated_bytes();

            let err = h
                .consume_vortex(
                    make_url_dict_struct(large_vals.clone(), vec![64]),
                    None,
                    ctx,
                )
                .expect_err("1 byte short of touched 64->128 heap spill must be rejected");
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted, got {err:?}"
            );
            assert_eq!(
                h.dict_state.allocated_bytes(),
                dict_bytes_before,
                "touched must NOT have grown after pre-admission rejection"
            );
        }
        assert_eq!(
            pool.reserved(),
            0,
            "tight pool must settle to 0 after touched doubling OOM"
        );

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(
            base_touched_64_budget + spill_jump_bytes,
        ));
        {
            let mut h = DictScanHarness::new("test-touched-double-fit", &pool);
            h.consume_vortex(
                make_url_dict_struct(large_vals.clone(), initial_codes),
                None,
                ctx,
            )
            .expect("span 1 must fit");
            let dict_bytes_before = h.dict_state.allocated_bytes();
            h.consume_vortex(
                make_url_dict_struct(large_vals.clone(), vec![64]),
                None,
                ctx,
            )
            .expect("exact touched 64->128 heap spill budget must succeed");
            assert_eq!(
                h.dict_state.allocated_bytes() - dict_bytes_before,
                spill_jump_bytes,
                "touched must spill from 64 inline to 128 heap u32s (+512 bytes)"
            );
        }
        assert_eq!(pool.reserved(), 0, "pool must settle to 0 on drop");
    }

    /// Tight-pool boundary OOM proof for `front_light` counter (`cnt` and
    /// `touched`) growth: verifies `required_bytes_for_dict` pre-admits exact
    /// `cnt` capacity and `touched` doubling capacity, rejects with
    /// `ResourcesExhausted` before resizing/growing, and settles to `0`.
    #[test]
    fn tight_pool_rejects_front_light_counter_growth_and_settles_to_zero() {
        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();
        let scratch_bytes = CodeTileScratch::new_u32().reserved_bytes();

        let small_vals =
            VarBinViewArray::from_iter_str((0..64).map(|i| format!("k{i:02}"))).into_array();
        let next_vals =
            VarBinViewArray::from_iter_str((0..100).map(|i| format!("m{i:02}"))).into_array();
        let next_owned_bytes = super::resolve_dict_values_slice(&next_vals, &mut ctx, None, false)
            .expect("resolve next")
            .expect("some dict slice")
            .owned_heap_bytes();

        // Probe exact `acc.allocated_bytes()` after flushing the first 64-entry
        // dictionary so we can pin the exact byte boundary for `cnt` `64 -> 100`.
        let acc_after_flush_bytes = {
            let probe_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
            let mut h = DictScanHarness::new("probe", &probe_pool);
            h.consume_vortex(
                make_url_dict_struct(small_vals.clone(), vec![0, 1, 2, 3]),
                None,
                &mut ctx,
            )
            .expect("probe small");
            h.flush(None).expect("probe flush");
            h.acc.allocated_bytes()
        };

        let exact_cnt_100_budget = scratch_bytes
            .saturating_add(acc_after_flush_bytes)
            .saturating_add(next_owned_bytes)
            .saturating_add(100 * size_of::<u32>());
        let doubling_cnt_128_budget = scratch_bytes
            .saturating_add(acc_after_flush_bytes)
            .saturating_add(next_owned_bytes)
            .saturating_add(128 * size_of::<u32>());
        assert!(exact_cnt_100_budget < doubling_cnt_128_budget);
        assert_cnt_resize_boundary(&small_vals, &next_vals, exact_cnt_100_budget, &mut ctx);

        let large_vals =
            VarBinViewArray::from_iter_str((0..512).map(|i| format!("l{i:03}"))).into_array();
        let large_owned_bytes =
            super::resolve_dict_values_slice(&large_vals, &mut ctx, None, false)
                .expect("resolve large")
                .expect("some large slice")
                .owned_heap_bytes();
        let base_touched_64_budget = scratch_bytes
            .saturating_add(large_owned_bytes)
            .saturating_add(512 * size_of::<u32>());
        assert_touched_doubling_boundary(
            &large_vals,
            base_touched_64_budget,
            128 * size_of::<u32>(),
            &mut ctx,
        );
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
        let dict_vals =
            VarBinViewArray::from_iter_str((0..16).map(|i| format!("{i:02}"))).into_array();
        let struct_arr = make_url_dict_struct(dict_vals, (0u32..16).collect());

        let concat_udf: Arc<ScalarUDF> = datafusion::functions::string::concat();
        let concat_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
            "concat",
            concat_udf,
            vec![
                Arc::new(Column::new("url", 0)),
                Arc::new(Literal::new(ScalarValue::Utf8(Some("x".repeat(2_048))))),
            ],
            Arc::new(Field::new("concat_url", DataType::Utf8, true)),
            Arc::new(datafusion::config::ConfigOptions::default()),
        ));

        let tight_limit = CodeTileScratch::new_u32()
            .reserved_bytes()
            .saturating_add(256 * 1024);
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
        {
            let mut h = DictScanHarness::new("test-concat-oom", &pool);
            h.consume_vortex(struct_arr, Some(&concat_expr), &mut ctx)
                .expect("pass-1 code counting of 16 tiny entries must fit");

            let err = h.flush(Some(&concat_expr)).expect_err(
                "expanding concat output must be rejected before StringArena interning",
            );
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted, got {err:?}"
            );
            assert_eq!(
                h.acc.keys().arena().allocated_bytes(),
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

        use crate::fused::dictionary::countwalk::{DictRegistry, DictValuesSlice};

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

        use crate::storage::file_cache::{ImmutableFileCache, ObjectIdentity, path_hash_of};
        use crate::storage::{DecodedOnPairCache, SegmentExternalOwner, SegmentIdentity};
        use crate::vortex_scan::with_session_decoded_onpair_cache;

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
        let first = super::resolve_dict_values_slice(&compressed, &mut ctx, None, false)
            .expect("first resolve")
            .expect("string dictionary resolves");
        assert!(
            first.entry_hashes().is_some(),
            "ImmutableFileCache-backed OnPair decode must produce cached FlatDict with entry_hashes"
        );
        assert_eq!(file_cache.dict_hot_path_stats().flat_dict_builds, 1);

        // Second resolve on the same compressed values hits ImmutableFileCache
        // with zero additional FlatDict builds and identical slice identity.
        let second = super::resolve_dict_values_slice(&compressed, &mut ctx, None, false)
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

    /// Builds a 1-column `StructArray` wrapping a `DictArray` with arbitrary
    /// primitive code width (`u8`, `u16`, or `u32`).
    fn make_url_dict_struct_typed<T: vortex::dtype::NativePType>(
        vals: vortex::array::ArrayRef,
        codes: Vec<T>,
    ) -> vortex::array::ArrayRef {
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
    }

    /// Verifies first-use lazy `u32` scratch preadmission at `first_budget - 1`
    /// (refused before allocation) and `first_budget` (admitted), returning the
    /// additional delta needed for a subsequent `u16` span.
    fn assert_lazy_first_use_preadmission(
        vals: &vortex::array::ArrayRef,
        first_budget: usize,
        ctx: &mut vortex::array::ExecutionCtx,
    ) -> usize {
        use datafusion::error::DataFusionError;
        use vortex::dtype::{DType, Nullability, PType};

        let dt_u32 = DType::Primitive(PType::U32, Nullability::NonNullable);
        let dt_u16 = DType::Primitive(PType::U16, Nullability::NonNullable);

        let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(first_budget - 1));
        {
            let mut h = DictScanHarness::new_lazy("lazy_first_oom", &tight);
            let err = h
                .consume_vortex(
                    make_url_dict_struct_typed(vals.clone(), vec![0_u32, 1, 2, 3]),
                    None,
                    ctx,
                )
                .expect_err("insufficient first-use grant must reject lazy u32 scratch");
            assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
            assert!(
                h.scratch.missing_width_delta_bytes(&dt_u32) > 0,
                "u32 scratch must remain unallocated after refusal"
            );
        }
        assert_eq!(tight.reserved(), 0);

        let exact: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(first_budget));
        let u16_delta = {
            let mut h = DictScanHarness::new_lazy("lazy_first_ok", &exact);
            h.consume_vortex(
                make_url_dict_struct_typed(vals.clone(), vec![0_u32, 1, 2, 3]),
                None,
                ctx,
            )
            .expect("exact first-use grant must succeed");
            assert_eq!(h.scratch.missing_width_delta_bytes(&dt_u32), 0);
            let delta = h.scratch.missing_width_delta_bytes(&dt_u16);
            assert!(delta > 0, "missing u16 width must require positive delta");
            delta
        };
        assert_eq!(exact.reserved(), 0);
        u16_delta
    }

    /// Verifies zero-counter-growth mixed-width (`u32 -> u16 -> u8`) lazy
    /// scratch preadmission rejects at `exact - 1` before allocating the
    /// missing width and succeeds at `exact` with complete settlement.
    fn assert_lazy_mixed_width_preadmission(
        vals: &vortex::array::ArrayRef,
        u16_budget: usize,
        ctx: &mut vortex::array::ExecutionCtx,
    ) {
        use datafusion::error::DataFusionError;
        use vortex::dtype::{DType, Nullability, PType};

        let dt_u16 = DType::Primitive(PType::U16, Nullability::NonNullable);
        let dt_u8 = DType::Primitive(PType::U8, Nullability::NonNullable);

        let tight_u16: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(u16_budget - 1));
        {
            let mut h = DictScanHarness::new_lazy("lazy_u16_oom", &tight_u16);
            h.consume_vortex(
                make_url_dict_struct_typed(vals.clone(), vec![0_u32, 1]),
                None,
                ctx,
            )
            .expect("initial u32 span fits");
            let err = h
                .consume_vortex(make_url_dict_struct_typed(vals.clone(), vec![2_u16, 3]), None, ctx)
                .expect_err("insufficient grant must reject lazy u16 scratch on zero-counter-growth transition");
            assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
            assert!(h.scratch.missing_width_delta_bytes(&dt_u16) > 0);
        }
        assert_eq!(tight_u16.reserved(), 0);

        let u8_delta = {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(u16_budget));
            let mut h = DictScanHarness::new_lazy("lazy_u16_ok", &pool);
            h.consume_vortex(
                make_url_dict_struct_typed(vals.clone(), vec![0_u32, 1]),
                None,
                ctx,
            )
            .expect("u32 span fits");
            h.consume_vortex(
                make_url_dict_struct_typed(vals.clone(), vec![2_u16, 3]),
                None,
                ctx,
            )
            .expect("exact u16 budget succeeds on zero-counter-growth transition");
            assert_eq!(h.scratch.missing_width_delta_bytes(&dt_u16), 0);
            let delta = h.scratch.missing_width_delta_bytes(&dt_u8);
            assert!(delta > 0, "missing u8 width must require positive delta");
            delta
        };

        let u8_budget = u16_budget + u8_delta;
        let tight_u8: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(u8_budget - 1));
        {
            let mut h = DictScanHarness::new_lazy("lazy_u8_oom", &tight_u8);
            h.consume_vortex(
                make_url_dict_struct_typed(vals.clone(), vec![0_u32, 1]),
                None,
                ctx,
            )
            .expect("u32 fits");
            h.consume_vortex(
                make_url_dict_struct_typed(vals.clone(), vec![2_u16, 3]),
                None,
                ctx,
            )
            .expect("u16 fits");
            let err = h
                .consume_vortex(make_url_dict_struct_typed(vals.clone(), vec![4_u8, 5]), None, ctx)
                .expect_err("insufficient grant must reject lazy u8 scratch on zero-counter-growth transition");
            assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
            assert!(h.scratch.missing_width_delta_bytes(&dt_u8) > 0);
        }
        assert_eq!(tight_u8.reserved(), 0);

        let sufficient_all: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(u8_budget));
        {
            let mut h = DictScanHarness::new_lazy("lazy_all_ok", &sufficient_all);
            h.consume_vortex(
                make_url_dict_struct_typed(vals.clone(), vec![0_u32, 1]),
                None,
                ctx,
            )
            .expect("u32 fits");
            h.consume_vortex(
                make_url_dict_struct_typed(vals.clone(), vec![2_u16, 3]),
                None,
                ctx,
            )
            .expect("u16 fits");
            h.consume_vortex(
                make_url_dict_struct_typed(vals.clone(), vec![4_u8, 5]),
                None,
                ctx,
            )
            .expect("u8 fits at exact mixed-width budget");
            assert_eq!(h.scratch.missing_width_delta_bytes(&dt_u8), 0);
            assert_eq!(h.dict_state.counter.selected_rows(), 6);
        }
        assert_eq!(sufficient_all.reserved(), 0);
    }

    /// Verifies lazy [`CodeTileScratch`] pre-admits prospective scratch bytes
    /// for each missing width before allocation — on first use from default
    /// lazy scratch and on zero-counter-growth mixed-width (`u32 -> u16 -> u8`)
    /// transitions — rejecting insufficient grants before allocating and
    /// succeeding under exact sufficient grants with complete settlement.
    #[test]
    fn lazy_code_tile_scratch_preadmits_first_use_and_mixed_widths() {
        use vortex::dtype::{DType, Nullability, PType};

        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();
        let vals = VarBinViewArray::from_iter_str((0..16).map(|i| format!("w{i:02}"))).into_array();
        let owned_bytes = super::resolve_dict_values_slice(&vals, &mut ctx, None, false)
            .expect("resolve vals")
            .expect("dict slice")
            .owned_heap_bytes();
        let counter_bytes = 16 * size_of::<u32>();

        let dt_u32 = DType::Primitive(PType::U32, Nullability::NonNullable);
        let lazy_default = CodeTileScratch::default();
        let u32_prospective = lazy_default.prospective_reserved_bytes(&dt_u32);
        assert!(
            u32_prospective > lazy_default.reserved_bytes(),
            "first u32 use must exceed the 4 KiB default floor"
        );
        let first_budget = u32_prospective + owned_bytes + counter_bytes;
        let u16_delta = assert_lazy_first_use_preadmission(&vals, first_budget, &mut ctx);
        assert_lazy_mixed_width_preadmission(&vals, first_budget + u16_delta, &mut ctx);
    }

    /// Proves that `Filter(Dict(values, codes), mask)` (whose filtered codes
    /// arrive unprepared as a `FilterArray` / `PrimitiveArray`) stays in the
    /// dictionary code domain (`code_domain_rows > 0`,
    /// `full_string_fallback_rows == 0`) with exact group counts including
    /// SQL `NULL`.
    ///
    /// Reverting `unwrap_dict_leaves` or `try_count_materialized_codes` causes
    /// every selected row to fall back to `full_string_fallback_rows`.
    ///
    /// # Panics
    ///
    /// Panics if the synthetic dictionary/filter fixture fails to construct or
    /// if the filtered dictionary falls back out of the code domain.
    #[test]
    fn filtered_dict_with_unprepared_codes_stays_in_code_domain() {
        use datafusion::physical_plan::metrics::Count;
        use vortex::array::arrays::FilterArray;
        use vortex::mask::Mask;

        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
        let mut h = DictScanHarness::new("filtered-dict-regression", &pool);

        let vals = VarBinViewArray::from_iter_str(["A", "a"]).into_array();
        let codes = PrimitiveArray::new(
            Buffer::from(vec![0_u32, 1, 0, 0, 0, 1, 1]),
            Validity::from_iter([true, true, false, true, true, true, true]),
        )
        .into_array();
        let dict = DictArray::try_new(codes, vals).expect("dict").into_array();
        let mask = Mask::from_iter([true, true, true, false, false, false, false]);
        let filtered = FilterArray::try_new(dict, mask)
            .expect("filter dict")
            .into_array();
        let batch = StructArray::try_new(
            FieldNames::from(["url"]),
            vec![filtered],
            3,
            Validity::NonNullable,
        )
        .expect("struct")
        .into_array();

        let diag = super::DictWorkDiagnosticCounts {
            code_domain_rows: Count::new(),
            deferred_materializations: Count::new(),
            full_string_fallback_rows: Count::new(),
        };
        let mut scan_ctx = DictScanBatchCtx {
            source_scan_col: 0,
            source_field: &h.source_field,
            key_expr: None,
            acc: &mut h.acc,
            scratch: &mut h.scratch,
            dict_state: &mut h.dict_state,
            ctx: &mut ctx,
            cancel: None,
            work_diag: Some(&diag),
            reservation: &mut h.reservation,
        };
        consume_dict_scan_batch(VortexScanBatch::Vortex(batch), &mut scan_ctx)
            .expect("consume filtered dict batch");
        h.flush(None).expect("flush dict state");

        assert_eq!(
            diag.code_domain_rows.value(),
            3,
            "filtered dict rows must stay in code domain"
        );
        assert_eq!(
            diag.full_string_fallback_rows.value(),
            0,
            "filtered dict rows must not fall back to full-string decoding"
        );
        let counts = collect_utf8_counts(&h.acc);
        assert_eq!(counts.get(&Some("A".to_owned())), Some(&1));
        assert_eq!(counts.get(&Some("a".to_owned())), Some(&1));
        assert_eq!(counts.get(&None), Some(&1));
    }
}
