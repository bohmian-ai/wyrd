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

use self::countwalk::{DictGroupAccumulator, DictValuesSlice};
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

impl DictScanBatchCtx<'_> {
    /// Syncs the query-owned reservation to the current live scratch and
    /// accumulator bytes plus `extra_bytes` of pre-admitted headroom.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
    /// cannot admit the requested byte total.
    fn sync_reservation(&mut self, extra_bytes: usize) -> DataFusionResult<()> {
        let target = self
            .scratch
            .reserved_bytes()
            .saturating_add(self.acc.allocated_bytes())
            .saturating_add(extra_bytes);
        self.reservation.sync_exact(target)
    }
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
    check_cancelled(scan_ctx.cancel)?;
    match batch {
        VortexScanBatch::Arrow(rb) => {
            if rb.num_rows() == 0 {
                return Ok(());
            }
            let col = rb.column(scan_ctx.source_scan_col);
            let fallback_headroom = col
                .get_array_memory_size()
                .saturating_add(rb.num_rows().saturating_mul(64));
            scan_ctx.sync_reservation(fallback_headroom)?;
            let res = scan_ctx.acc.consume_fallback_arrow(
                col,
                None,
                scan_ctx.source_field,
                scan_ctx.key_expr,
                scan_ctx.work_diag,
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
                        let dict_slice = if let Some(retained) = extract_retained_flat_dict(&values)
                        {
                            Some(DictValuesSlice::Flat(retained))
                        } else if let Some(vbv) = values.as_opt::<VarBinView>() {
                            let vbv_owned = vbv.into_owned();
                            let validity = vbv_owned
                                .validity()
                                .and_then(|v| v.execute_mask(vbv_owned.len(), scan_ctx.ctx))
                                .map_err(|e| DataFusionError::External(Box::new(e)))?;
                            Some(DictValuesSlice::VarBinView {
                                values: vbv_owned,
                                validity,
                            })
                        } else if matches!(
                            values.dtype(),
                            vortex::dtype::DType::Utf8(_) | vortex::dtype::DType::Binary(_)
                        ) {
                            let vbv_owned = values
                                .execute::<VarBinViewArray>(scan_ctx.ctx)
                                .map_err(|e| DataFusionError::External(Box::new(e)))?;
                            let validity = vbv_owned
                                .validity()
                                .and_then(|v| v.execute_mask(vbv_owned.len(), scan_ctx.ctx))
                                .map_err(|e| DataFusionError::External(Box::new(e)))?;
                            Some(DictValuesSlice::VarBinView {
                                values: vbv_owned,
                                validity,
                            })
                        } else {
                            None
                        };
                        if let Some(dict_slice) = dict_slice {
                            let codes_raw = unwrap_shared(dict.codes().clone());
                            let codes_span = if span_off == 0 && span_len == codes_raw.len() {
                                codes_raw
                            } else {
                                codes_raw
                                    .slice(span_off..span_off + span_len)
                                    .map_err(|e| DataFusionError::External(Box::new(e)))?
                            };
                            // Pre-admit temporary SliceCodeCounter buffers and
                            // key/arena growth headroom BEFORE allocating them.
                            let counter_bytes = dict_slice
                                .len()
                                .saturating_mul(std::mem::size_of::<u64>())
                                .saturating_add(
                                    dict_slice
                                        .len()
                                        .min(span_len)
                                        .saturating_mul(std::mem::size_of::<u32>()),
                                );
                            let growth_headroom = dict_slice.payload_bytes().saturating_add(
                                dict_slice
                                    .len()
                                    .min(span_len)
                                    .saturating_mul(std::mem::size_of::<u64>().saturating_add(64)),
                            );
                            scan_ctx
                                .sync_reservation(counter_bytes.saturating_add(growth_headroom))?;
                            let mut counter = SliceCodeCounter::new(dict_slice.len(), span_len);
                            let used_prepared = count_prepared_dict_codes(
                                &codes_span,
                                &span_ancestor,
                                &mut counter,
                                scan_ctx.scratch,
                                scan_ctx.ctx,
                                scan_ctx.cancel,
                            )?;
                            if used_prepared {
                                if let Some(diag) = scan_ctx.work_diag {
                                    let rows = usize::try_from(counter.selected_rows())
                                        .unwrap_or(usize::MAX);
                                    diag.code_domain_rows.add(rows);
                                }
                                scan_ctx.acc.consume_live_codes(
                                    dict_slice,
                                    &counter,
                                    scan_ctx.source_field,
                                    scan_ctx.key_expr,
                                    scan_ctx.work_diag,
                                )?;
                            }
                            drop(counter);
                            scan_ctx.sync_reservation(0)?;
                            if used_prepared {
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
                    scan_ctx.sync_reservation(
                        arrow_arr
                            .get_array_memory_size()
                            .saturating_add(span_len.saturating_mul(64)),
                    )?;
                    scan_ctx.acc.consume_fallback_arrow(
                        &arrow_arr,
                        ancestor_mask.as_ref(),
                        scan_ctx.source_field,
                        scan_ctx.key_expr,
                        scan_ctx.work_diag,
                    )?;
                    drop(arrow_arr);
                    scan_ctx.sync_reservation(0)?;
                }
            }
            Ok(())
        }
    }
}
