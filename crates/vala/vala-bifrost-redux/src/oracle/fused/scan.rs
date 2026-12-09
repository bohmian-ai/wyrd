//! Prepared-tile segment scan driver for `oracle/fused/` scalar aggregation.
//!
//! Consumes [`vortex_datafusion::VortexScanBatch`] items produced by
//! [`vortex_datafusion::VortexSource::open_scan_batches`], preserves ancestor
//! `StructArray` validity on every column span (never dropping it via an
//! unmasked shortcut), prepares eligible integer columns once via
//! [`PreparedPrimitive::try_new`], and decodes `<=1,024`-row tiles into
//! caller-owned [`PrimitiveTileScratch`] buffers with zero per-tile heap
//! allocation. Unsupported encodings and legacy editions fall back cleanly to
//! generic Arrow decoding with ancestor validity conjoined.

use arrow::datatypes::DataType;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::physical_plan::metrics::Count;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::chunked::ChunkedArrayExt as _;
use vortex::array::arrays::extension::ExtensionArrayExt as _;
use vortex::array::arrays::slice::SliceArraySlotsExt as _;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::{Chunked, Extension, Slice, StructArray};
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx};
use vortex::arrow::ExecuteArrowExt as _;
use vortex::dtype::{DType, PType};
use vortex::encodings::fastlanes::{
    FL_CHUNK_SIZE, FastLanesChunkUnpack, PreparedPrimitive, PrimitiveTileScratch,
};
use vortex::layout::arrays::shared::{Shared, SharedArrayExt as _};
use vortex_datafusion::VortexScanBatch;

use super::aggregate::ScalarAggAccumulator;
use super::aggregate::update::{
    SignedTileInt, UnsignedTileInt, update_count_star, update_from_arrow_array, update_tile_signed,
    update_tile_unsigned,
};
use super::spec::{FusedScalarSpec, ScalarAggKind};

/// Minimum governed scratch reservation floor (`4 KiB`) so every active scalar
/// execution retains a nonzero query memory charge even when no integer
/// [`PrimitiveTileScratch`] is needed (e.g., `COUNT(*)` or `Float64` scans).
pub(crate) const MIN_SCRATCH_RESERVATION_BYTES: usize = 4096;

/// Optional work-diagnostic counters allocated ONLY when
/// [`super::work_diagnostics_enabled`] is `true`.
#[derive(Clone)]
pub(crate) struct WorkDiagnosticCounts {
    /// Number of `<=1,024`-row tiles decoded via [`PreparedPrimitive::decode_tile`].
    pub(crate) prepared_tiles_consumed: Count,
    /// Number of spans decoded via generic Arrow fallback (unsupported encodings
    /// or legacy editions).
    pub(crate) generic_decode_spans: Count,
}

/// Reusable per-worker L1-resident tile scratch buffers allocated once per
/// execution for the integer widths referenced by [`FusedScalarSpec::aggs`].
///
/// Storing each width in an `Option<Box<PrimitiveTileScratch<T>>>` keeps async
/// state-machine frames small while avoiding any heap allocation during tile
/// decoding.
#[derive(Default)]
pub(crate) struct TypedTileScratch {
    /// Reusable scratch for signed 8-bit integer tiles.
    i8: Option<Box<PrimitiveTileScratch<i8>>>,
    /// Reusable scratch for signed 16-bit integer tiles.
    i16: Option<Box<PrimitiveTileScratch<i16>>>,
    /// Reusable scratch for signed 32-bit integer tiles (and `Date32`).
    i32: Option<Box<PrimitiveTileScratch<i32>>>,
    /// Reusable scratch for signed 64-bit integer tiles (and `Date64` / `Timestamp`).
    i64: Option<Box<PrimitiveTileScratch<i64>>>,
    /// Reusable scratch for unsigned 8-bit integer tiles.
    u8: Option<Box<PrimitiveTileScratch<u8>>>,
    /// Reusable scratch for unsigned 16-bit integer tiles.
    u16: Option<Box<PrimitiveTileScratch<u16>>>,
    /// Reusable scratch for unsigned 32-bit integer tiles.
    u32: Option<Box<PrimitiveTileScratch<u32>>>,
    /// Reusable scratch for unsigned 64-bit integer tiles.
    u64: Option<Box<PrimitiveTileScratch<u64>>>,
}

impl TypedTileScratch {
    /// Pre-allocates reusable [`PrimitiveTileScratch`] buffers for every
    /// integer input width referenced by `aggs` so tile decoding performs zero
    /// heap allocations.
    #[must_use]
    pub(crate) fn for_aggs(aggs: &[ScalarAggKind]) -> Self {
        let mut scratch = Self::default();
        for kind in aggs {
            if let Some(dt) = kind.input_type() {
                match dt {
                    DataType::Int8 => {
                        scratch.i8.get_or_insert_with(Box::default);
                    }
                    DataType::Int16 => {
                        scratch.i16.get_or_insert_with(Box::default);
                    }
                    DataType::Int32 | DataType::Date32 => {
                        scratch.i32.get_or_insert_with(Box::default);
                    }
                    DataType::Int64 | DataType::Date64 | DataType::Timestamp(_, _) => {
                        scratch.i64.get_or_insert_with(Box::default);
                    }
                    DataType::UInt8 => {
                        scratch.u8.get_or_insert_with(Box::default);
                    }
                    DataType::UInt16 => {
                        scratch.u16.get_or_insert_with(Box::default);
                    }
                    DataType::UInt32 => {
                        scratch.u32.get_or_insert_with(Box::default);
                    }
                    DataType::UInt64 => {
                        scratch.u64.get_or_insert_with(Box::default);
                    }
                    _ => {}
                }
            }
        }
        scratch
    }

    /// Returns the total heap bytes currently allocated by all scratch buffers
    /// (floored at [`MIN_SCRATCH_RESERVATION_BYTES`] for reservation tracking).
    #[must_use]
    pub(crate) fn reserved_bytes(&self) -> usize {
        let mut bytes = 0_usize;
        if self.i8.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<i8>>());
        }
        if self.i16.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<i16>>());
        }
        if self.i32.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<i32>>());
        }
        if self.i64.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<i64>>());
        }
        if self.u8.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<u8>>());
        }
        if self.u16.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<u16>>());
        }
        if self.u32.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<u32>>());
        }
        if self.u64.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<u64>>());
        }
        bytes.max(MIN_SCRATCH_RESERVATION_BYTES)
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

/// Unwraps primitive-backed `vortex.ext` wrappers (e.g., `Date32`, `Date64`,
/// `Timestamp`) to their underlying primitive integer storage array.
fn unwrap_prim_extension(mut array: VortexArrayRef) -> VortexArrayRef {
    while let Some(ext) = array.as_opt::<Extension>() {
        let storage = ext.storage_array().clone();
        if storage.dtype().is_primitive() {
            array = storage;
        } else {
            break;
        }
    }
    array
}

/// Recursively peels `vortex.chunked` and `vortex.slice` wrappers over window
/// `offset..offset + len` into `(leaf_array, leaf_offset, span_len, local_start)`
/// tuples without copying data.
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

/// Slices a [`Validity`] to `start..start + len` without allocating for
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

/// Consumes one [`VortexScanBatch`] into `acc`, using [`PreparedPrimitive`]
/// zero-allocation tiles for eligible integer columns and generic Arrow
/// fallback for unsupported encodings or legacy editions.
///
/// Always conjoins ancestor `StructArray` validity onto every column span and
/// checks `cancel` between granules.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if cancellation fires, Vortex decoding fails,
/// or Arrow fallback conversion fails.
pub(crate) fn consume_scan_batch(
    batch: VortexScanBatch,
    spec: &FusedScalarSpec,
    acc: &mut ScalarAggAccumulator,
    scratch: &mut TypedTileScratch,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
    work_diag: Option<&WorkDiagnosticCounts>,
) -> DataFusionResult<()> {
    check_cancelled(cancel)?;
    match batch {
        VortexScanBatch::Arrow(rb) => {
            let len = rb.num_rows();
            if len == 0 {
                return Ok(());
            }
            update_count_star(acc.states_mut(), &spec.aggs, len);
            for (col_pos, &raw_col_idx) in spec.needed_scan_cols.iter().enumerate() {
                check_cancelled(cancel)?;
                let agg_indices = &spec.col_to_aggs[col_pos];
                if agg_indices.is_empty() {
                    continue;
                }
                update_from_arrow_array(
                    acc.states_mut(),
                    agg_indices,
                    rb.column(raw_col_idx),
                    None,
                )?;
                if let Some(diag) = work_diag {
                    diag.generic_decode_spans.add(1);
                }
            }
            Ok(())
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
                check_cancelled(cancel)?;
                let struct_arr = leaf
                    .execute::<StructArray>(ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;

                // Always preserve the ancestor `StructArray` validity so
                // column spans never drop parent struct nulls.
                let struct_validity = struct_arr
                    .as_ref()
                    .validity()
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                let base_ancestor = if base_off == 0 && base_len == struct_arr.len() {
                    struct_validity
                } else {
                    slice_validity(&struct_validity, base_off, base_len)?
                };

                update_count_star(acc.states_mut(), &spec.aggs, base_len);

                for (col_pos, &raw_col_idx) in spec.needed_scan_cols.iter().enumerate() {
                    let agg_indices = &spec.col_to_aggs[col_pos];
                    if agg_indices.is_empty() {
                        continue;
                    }
                    col_spans.clear();
                    peel_chunked_and_slice(
                        struct_arr.unmasked_field(raw_col_idx),
                        base_off,
                        base_len,
                        0,
                        &mut col_spans,
                    );
                    for &(ref col_leaf, span_off, span_len, local_start) in &col_spans {
                        if span_len == 0 {
                            continue;
                        }
                        check_cancelled(cancel)?;
                        let span_ancestor = if local_start == 0 && span_len == base_len {
                            base_ancestor.clone()
                        } else {
                            slice_validity(&base_ancestor, local_start, span_len)?
                        };
                        let mut scan_ctx = ScanContext {
                            acc,
                            scratch,
                            ctx,
                            cancel,
                            work_diag,
                        };
                        consume_column_span(
                            col_leaf.clone(),
                            span_off,
                            span_len,
                            span_ancestor,
                            agg_indices,
                            &mut scan_ctx,
                        )?;
                    }
                }
            }
            Ok(())
        }
    }
}

/// Borrowed per-file execution context passed through column-span and tile
/// decoding without wide parameter lists.
struct ScanContext<'a> {
    /// Target scalar aggregate accumulator.
    acc: &'a mut ScalarAggAccumulator,
    /// Reusable per-width tile scratch buffers.
    scratch: &'a mut TypedTileScratch,
    /// Vortex execution context.
    ctx: &'a mut ExecutionCtx,
    /// Optional attempt cancellation token checked between granules.
    cancel: Option<&'a CancellationToken>,
    /// Optional work-diagnostic counters (present only when opted in).
    work_diag: Option<&'a WorkDiagnosticCounts>,
}

/// Consumes one peeled column span using [`PreparedPrimitive`] when supported
/// or generic Arrow fallback otherwise.
fn consume_column_span(
    col_leaf: VortexArrayRef,
    span_off: usize,
    span_len: usize,
    ancestor: Validity,
    agg_indices: &[usize],
    scan_ctx: &mut ScanContext<'_>,
) -> DataFusionResult<()> {
    let unwrapped = unwrap_prim_extension(unwrap_shared(col_leaf));
    let sliced = if span_off == 0 && span_len == unwrapped.len() {
        unwrapped
    } else {
        unwrapped
            .slice(span_off..span_off + span_len)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };

    if let DType::Primitive(ptype, _) = sliced.dtype() {
        let consumed = match ptype {
            PType::I8 => {
                let buf = scan_ctx.scratch.i8.get_or_insert_with(Box::default);
                try_consume_signed::<i8>(
                    &sliced,
                    &ancestor,
                    agg_indices,
                    TileConsumeCtx {
                        acc: scan_ctx.acc,
                        scratch: buf,
                        ctx: scan_ctx.ctx,
                        cancel: scan_ctx.cancel,
                        work_diag: scan_ctx.work_diag,
                    },
                )?
            }
            PType::I16 => {
                let buf = scan_ctx.scratch.i16.get_or_insert_with(Box::default);
                try_consume_signed::<i16>(
                    &sliced,
                    &ancestor,
                    agg_indices,
                    TileConsumeCtx {
                        acc: scan_ctx.acc,
                        scratch: buf,
                        ctx: scan_ctx.ctx,
                        cancel: scan_ctx.cancel,
                        work_diag: scan_ctx.work_diag,
                    },
                )?
            }
            PType::I32 => {
                let buf = scan_ctx.scratch.i32.get_or_insert_with(Box::default);
                try_consume_signed::<i32>(
                    &sliced,
                    &ancestor,
                    agg_indices,
                    TileConsumeCtx {
                        acc: scan_ctx.acc,
                        scratch: buf,
                        ctx: scan_ctx.ctx,
                        cancel: scan_ctx.cancel,
                        work_diag: scan_ctx.work_diag,
                    },
                )?
            }
            PType::I64 => {
                let buf = scan_ctx.scratch.i64.get_or_insert_with(Box::default);
                try_consume_signed::<i64>(
                    &sliced,
                    &ancestor,
                    agg_indices,
                    TileConsumeCtx {
                        acc: scan_ctx.acc,
                        scratch: buf,
                        ctx: scan_ctx.ctx,
                        cancel: scan_ctx.cancel,
                        work_diag: scan_ctx.work_diag,
                    },
                )?
            }
            PType::U8 => {
                let buf = scan_ctx.scratch.u8.get_or_insert_with(Box::default);
                try_consume_unsigned::<u8>(
                    &sliced,
                    &ancestor,
                    agg_indices,
                    TileConsumeCtx {
                        acc: scan_ctx.acc,
                        scratch: buf,
                        ctx: scan_ctx.ctx,
                        cancel: scan_ctx.cancel,
                        work_diag: scan_ctx.work_diag,
                    },
                )?
            }
            PType::U16 => {
                let buf = scan_ctx.scratch.u16.get_or_insert_with(Box::default);
                try_consume_unsigned::<u16>(
                    &sliced,
                    &ancestor,
                    agg_indices,
                    TileConsumeCtx {
                        acc: scan_ctx.acc,
                        scratch: buf,
                        ctx: scan_ctx.ctx,
                        cancel: scan_ctx.cancel,
                        work_diag: scan_ctx.work_diag,
                    },
                )?
            }
            PType::U32 => {
                let buf = scan_ctx.scratch.u32.get_or_insert_with(Box::default);
                try_consume_unsigned::<u32>(
                    &sliced,
                    &ancestor,
                    agg_indices,
                    TileConsumeCtx {
                        acc: scan_ctx.acc,
                        scratch: buf,
                        ctx: scan_ctx.ctx,
                        cancel: scan_ctx.cancel,
                        work_diag: scan_ctx.work_diag,
                    },
                )?
            }
            PType::U64 => {
                let buf = scan_ctx.scratch.u64.get_or_insert_with(Box::default);
                try_consume_unsigned::<u64>(
                    &sliced,
                    &ancestor,
                    agg_indices,
                    TileConsumeCtx {
                        acc: scan_ctx.acc,
                        scratch: buf,
                        ctx: scan_ctx.ctx,
                        cancel: scan_ctx.cancel,
                        work_diag: scan_ctx.work_diag,
                    },
                )?
            }
            _ => false,
        };
        if consumed {
            return Ok(());
        }
    }

    // Generic fallback for unsupported encodings, floats, strings, or legacy
    // editions: decode to Arrow and conjoin ancestor validity.
    let arrow_arr = sliced
        .execute_arrow(None, scan_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let ancestor_mask = match &ancestor {
        Validity::NonNullable | Validity::AllValid => None,
        _ => Some(
            ancestor
                .execute_mask(span_len, scan_ctx.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?,
        ),
    };
    update_from_arrow_array(
        scan_ctx.acc.states_mut(),
        agg_indices,
        &arrow_arr,
        ancestor_mask.as_ref(),
    )?;
    if let Some(diag) = scan_ctx.work_diag {
        diag.generic_decode_spans.add(1);
    }
    Ok(())
}

/// Borrowed execution state for [`try_consume_signed`] and
/// [`try_consume_unsigned`].
struct TileConsumeCtx<'a, T: FastLanesChunkUnpack> {
    /// Target scalar aggregate accumulator.
    acc: &'a mut ScalarAggAccumulator,
    /// Reusable `<=1,024`-value tile scratch buffer.
    scratch: &'a mut PrimitiveTileScratch<T>,
    /// Vortex execution context used once during preparation.
    ctx: &'a mut ExecutionCtx,
    /// Optional attempt cancellation token checked between tiles.
    cancel: Option<&'a CancellationToken>,
    /// Optional work-diagnostic counters.
    work_diag: Option<&'a WorkDiagnosticCounts>,
}

/// Attempts prepared-tile consumption of a signed integer column span,
/// returning `Ok(true)` if consumed via [`PreparedPrimitive`] or `Ok(false)`
/// when the encoding is unsupported and requires generic fallback.
fn try_consume_signed<T: FastLanesChunkUnpack + SignedTileInt>(
    array: &VortexArrayRef,
    ancestor: &Validity,
    agg_indices: &[usize],
    tile_ctx: TileConsumeCtx<'_, T>,
) -> DataFusionResult<bool> {
    let ancestors = std::slice::from_ref(ancestor);
    let Some(prepared) = PreparedPrimitive::<T>::try_new(array.clone(), ancestors, tile_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
    else {
        return Ok(false);
    };
    let len = prepared.len();
    let mut row = 0_usize;
    while row < len {
        check_cancelled(tile_ctx.cancel)?;
        let end = (row + FL_CHUNK_SIZE).min(len);
        let tile = prepared
            .decode_tile(row..end, tile_ctx.scratch)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        update_tile_signed(tile_ctx.acc.states_mut(), agg_indices, tile);
        if let Some(diag) = tile_ctx.work_diag {
            diag.prepared_tiles_consumed.add(1);
        }
        row = end;
    }
    Ok(true)
}

/// Attempts prepared-tile consumption of an unsigned integer column span,
/// returning `Ok(true)` if consumed via [`PreparedPrimitive`] or `Ok(false)`
/// when the encoding is unsupported and requires generic fallback.
fn try_consume_unsigned<T: FastLanesChunkUnpack + UnsignedTileInt>(
    array: &VortexArrayRef,
    ancestor: &Validity,
    agg_indices: &[usize],
    tile_ctx: TileConsumeCtx<'_, T>,
) -> DataFusionResult<bool> {
    let ancestors = std::slice::from_ref(ancestor);
    let Some(prepared) = PreparedPrimitive::<T>::try_new(array.clone(), ancestors, tile_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
    else {
        return Ok(false);
    };
    let len = prepared.len();
    let mut row = 0_usize;
    while row < len {
        check_cancelled(tile_ctx.cancel)?;
        let end = (row + FL_CHUNK_SIZE).min(len);
        let tile = prepared
            .decode_tile(row..end, tile_ctx.scratch)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        update_tile_unsigned(tile_ctx.acc.states_mut(), agg_indices, tile);
        if let Some(diag) = tile_ctx.work_diag {
            diag.prepared_tiles_consumed.add(1);
        }
        row = end;
    }
    Ok(true)
}
