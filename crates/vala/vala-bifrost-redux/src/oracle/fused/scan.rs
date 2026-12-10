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

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::physical_plan::metrics::Count;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::chunked::ChunkedArrayExt as _;
use vortex::array::arrays::extension::ExtensionArrayExt as _;
use vortex::array::arrays::slice::SliceArraySlotsExt as _;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::{Chunked, Extension, Primitive, Slice, StructArray};
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx};
use vortex::arrow::ExecuteArrowExt as _;
use vortex::dtype::{DType, PType};
use vortex::encodings::fastlanes::{
    BitPacked, BitPackedArrayExt as _, FL_CHUNK_SIZE, FastLanesChunkUnpack, FoR, FoRArrayExt as _,
    FoRArraySlotsExt as _, FoRReferences, PreparedPrimitive, PrimitiveTile, PrimitiveTileScratch,
    RLE, RLEArraySlotsExt as _, TileValidity,
};
use vortex::layout::arrays::shared::{Shared, SharedArrayExt as _};
use vortex::mask::Mask;
use vortex_datafusion::VortexScanBatch;

use super::aggregate::ScalarAggAccumulator;
use super::aggregate::update::{
    SignedTileInt, TILE_MAX_WORDS, UnsignedTileInt, update_count_star, update_from_arrow_array,
    update_tile_signed, update_tile_signed_words, update_tile_unsigned, update_tile_unsigned_words,
};
use super::memory::FusedReservation;
use super::spec::FusedScalarSpec;

/// Minimum governed scratch reservation floor (`4 KiB`) so every active scalar
/// execution retains a nonzero query memory charge even when no integer
/// [`PrimitiveTileScratch`] is needed (e.g., `COUNT(*)` or `Float64` scans).
pub(crate) const MIN_SCRATCH_RESERVATION_BYTES: usize = 4096;

/// Admits any positive growth above `reservation`'s current high-water mark
/// while retaining already-admitted headroom until worker teardown so repeated
/// spans (including spans `>= 1 MiB`) never shrink and reacquire against the
/// global memory pool.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
/// cannot admit the growth delta.
#[inline]
pub(crate) fn reserve_high_water(
    reservation: &mut FusedReservation,
    needed_bytes: usize,
) -> DataFusionResult<()> {
    if needed_bytes > reservation.reserved() {
        reservation.sync_exact(needed_bytes)?;
    }
    Ok(())
}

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
    /// Returns the unfloored heap bytes currently allocated by all lazily
    /// materialized scratch buffers.
    #[must_use]
    fn raw_allocated_bytes(&self) -> usize {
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
        bytes
    }

    /// Returns the total heap bytes currently allocated by all scratch buffers
    /// (floored at [`MIN_SCRATCH_RESERVATION_BYTES`] for reservation tracking).
    #[must_use]
    pub(crate) fn reserved_bytes(&self) -> usize {
        self.raw_allocated_bytes()
            .max(MIN_SCRATCH_RESERVATION_BYTES)
    }

    /// Returns the raw heap address of the `i64` [`PrimitiveTileScratch`] slot
    /// when lazily materialized so tests can verify single-allocation reuse
    /// across multi-tile compressed scans.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn i64_scratch_ptr(&self) -> Option<usize> {
        self.i64
            .as_deref()
            .map(|buf| std::ptr::from_ref(buf) as usize)
    }
}

/// Reserves capacity for a lazily-needed scratch slot of type `T` before
/// allocating it when `is_allocated` is `false`, returning the resulting
/// baseline `scratch + acc` byte charge.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
/// cannot admit the new scratch slot.
fn reserve_lazy_slot<T: FastLanesChunkUnpack>(
    current_raw_bytes: usize,
    is_allocated: bool,
    acc_bytes: usize,
    reservation: &mut FusedReservation,
) -> DataFusionResult<usize> {
    let next_raw = if is_allocated {
        current_raw_bytes
    } else {
        current_raw_bytes.saturating_add(size_of::<PrimitiveTileScratch<T>>())
    };
    let base_bytes = next_raw
        .max(MIN_SCRATCH_RESERVATION_BYTES)
        .saturating_add(acc_bytes);
    if !is_allocated {
        reserve_high_water(reservation, base_bytes)?;
    }
    Ok(base_bytes)
}

/// Peels any outer [`Slice`] wrappers from `array`, returning a reference to
/// the underlying encoded array.
fn peel_slices(mut array: &VortexArrayRef) -> &VortexArrayRef {
    while let Some(sliced) = array.as_opt::<Slice>() {
        array = sliced.child();
    }
    array
}

/// Estimates auxiliary heap bytes materialized when preparing a [`BitPacked`]
/// array (per-block bit-width metadata, transient decoded block offsets and
/// widened `Buffer<u64>` held simultaneously during preparation, plus
/// host-materialized patch indices and values when patches are present).
fn estimate_bitpacked_aux_bytes<T: FastLanesChunkUnpack>(
    bp: &vortex::array::ArrayView<'_, BitPacked>,
) -> usize {
    let num_chunks = bp.len().div_ceil(FL_CHUNK_SIZE);
    let mut bytes = num_chunks
        .saturating_add(1)
        .saturating_mul(2 * size_of::<u64>())
        .saturating_add(num_chunks);
    if let Some(patches) = bp.patches() {
        let idx_width = match patches.indices().dtype() {
            DType::Primitive(ptype, _) => ptype.byte_width(),
            _ => size_of::<u64>(),
        };
        let patch_indices_bytes = patches.indices().len().saturating_mul(idx_width);
        let patch_values_bytes = patches.values().len().saturating_mul(size_of::<T>());
        bytes = bytes
            .saturating_add(patch_indices_bytes)
            .saturating_add(patch_values_bytes);
    }
    bytes
}

/// Estimates the auxiliary heap bytes materialized by
/// [`PreparedPrimitive::try_new`] for the actual selected encoding tree
/// (descriptor struct, validity bitmasks including conjunction peak, per-block
/// bit-width/offset metadata, materialized patch children, blocked FoR
/// references, and RLE run values/offsets/indices) so they are pre-admitted
/// against [`FusedReservation`] before preparation allocates them.
fn prepared_aux_bytes<T: FastLanesChunkUnpack>(
    array: &VortexArrayRef,
    ancestor: &Validity,
) -> usize {
    let len = array.len();
    let mask_bytes = len.div_ceil(8);
    let ancestor_mixed = !matches!(ancestor, Validity::NonNullable | Validity::AllValid);
    let array_nullable = array.dtype().is_nullable();
    let mut bytes = size_of::<PreparedPrimitive<T>>();
    if ancestor_mixed {
        bytes = bytes.saturating_add(mask_bytes);
    }
    if array_nullable {
        bytes = bytes.saturating_add(mask_bytes);
    }
    // Conjoining two mixed validity masks can hold both inputs and the
    // newly allocated conjunction bitmap simultaneously.
    if ancestor_mixed && array_nullable {
        bytes = bytes.saturating_add(mask_bytes);
    }

    let inner = peel_slices(array);
    if let Some(bp) = inner.as_opt::<BitPacked>() {
        bytes = bytes.saturating_add(estimate_bitpacked_aux_bytes::<T>(&bp));
    } else if let Some(for_arr) = inner.as_opt::<FoR>() {
        if let FoRReferences::Blocked(refs_arr) = for_arr.references() {
            bytes = bytes.saturating_add(refs_arr.len().saturating_mul(size_of::<T>()));
        }
        let encoded = peel_slices(for_arr.encoded());
        if let Some(bp) = encoded.as_opt::<BitPacked>() {
            bytes = bytes.saturating_add(estimate_bitpacked_aux_bytes::<T>(&bp));
        }
    } else if let Some(rle) = inner.as_opt::<RLE>() {
        // Run values are materialized to PrimitiveArray<T>.
        let values_bytes = rle.values().len().saturating_mul(size_of::<T>());
        // Offsets are widened to Vec<u64> (plus transient raw offsets).
        let raw_offset_width = match rle.values_idx_offsets().dtype() {
            DType::Primitive(ptype, _) => ptype.byte_width(),
            _ => size_of::<u64>(),
        };
        let offsets_bytes = rle
            .values_idx_offsets()
            .len()
            .saturating_mul(size_of::<u64>().saturating_add(raw_offset_width));

        // Indices remain compressed when eligible host-resident U8/U16 BitPacked
        // without patches or offset; only non-eligible indices materialize to
        // PrimitiveArray.
        let indices_raw = peel_slices(rle.indices());
        let indices_bytes = if let Some(bp) = indices_raw.as_opt::<BitPacked>()
            && bp.offset() == 0
            && bp.patches().is_none()
            && bp.packed().is_on_host()
            && matches!(bp.dtype().as_ptype(), PType::U8 | PType::U16)
        {
            let idx_chunks = bp.len().div_ceil(FL_CHUNK_SIZE);
            idx_chunks
                .saturating_add(1)
                .saturating_mul(2 * size_of::<u64>())
                .saturating_add(idx_chunks)
        } else {
            let idx_width = match indices_raw.dtype() {
                DType::Primitive(ptype, _) => ptype.byte_width(),
                _ => size_of::<u16>(),
            };
            indices_raw.len().saturating_mul(idx_width)
        };
        let indices_validity_bytes = if indices_raw.dtype().is_nullable() {
            indices_raw.len().div_ceil(8)
        } else {
            0
        };
        bytes = bytes
            .saturating_add(values_bytes)
            .saturating_add(offsets_bytes)
            .saturating_add(indices_bytes)
            .saturating_add(indices_validity_bytes);
    }
    bytes
}

/// Estimates a decoded-size upper bound in bytes for `array.execute_arrow(...)`
/// BEFORE decoding allocates Arrow buffers, accounting for decoded fixed-width
/// payloads, validity bitmaps, variable-width views/offsets plus payload, and
/// `ancestor_mask_bytes`.
fn estimate_arrow_fallback_bytes(
    array: &VortexArrayRef,
    span_len: usize,
    ancestor_mask_bytes: usize,
) -> usize {
    let encoded_bytes = usize::try_from(array.nbytes()).unwrap_or(0);
    let decoded_payload = estimate_dtype_decoded_bytes(array.dtype(), span_len, encoded_bytes);
    decoded_payload
        .max(encoded_bytes)
        .saturating_add(ancestor_mask_bytes)
}

/// Recursively estimates decoded Arrow buffer bytes for `dtype` over `span_len`
/// rows (including validity bitmap when nullable).
fn estimate_dtype_decoded_bytes(dtype: &DType, span_len: usize, encoded_bytes: usize) -> usize {
    let validity_bytes = if dtype.is_nullable() {
        span_len.div_ceil(8)
    } else {
        0
    };
    let payload_bytes = match dtype {
        DType::Primitive(ptype, _) => span_len.saturating_mul(ptype.byte_width()),
        DType::Bool(_) => span_len.div_ceil(8),
        DType::Utf8(_) | DType::Binary(_) => {
            // Arrow StringView/BinaryView allocates 16-byte view headers per row
            // plus owned byte buffers; FSST symbol codes can expand up to 8x
            // during canonicalization.
            span_len
                .saturating_mul(16)
                .saturating_add(encoded_bytes.saturating_mul(8))
        }
        DType::Extension(ext) => {
            return estimate_dtype_decoded_bytes(ext.storage_dtype(), span_len, encoded_bytes);
        }
        _ => encoded_bytes.max(span_len.saturating_mul(size_of::<u64>())),
    };
    payload_bytes.saturating_add(validity_bytes)
}

/// Checks `cancel` and returns a cancellation execution error if triggered.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when `cancel` is cancelled.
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

/// Borrowed per-file execution context passed into [`consume_scan_batch`] and
/// through column-span and tile decoding without wide parameter lists.
pub(crate) struct ScalarScanBatchCtx<'a> {
    /// Target scalar aggregate accumulator.
    pub(crate) acc: &'a mut ScalarAggAccumulator,
    /// Reusable per-width tile scratch buffers.
    pub(crate) scratch: &'a mut TypedTileScratch,
    /// Query-owned memory reservation governing scratch, preparation
    /// auxiliary buffers, fallback decode buffers, and accumulator state.
    pub(crate) reservation: &'a mut FusedReservation,
    /// Vortex execution context.
    pub(crate) ctx: &'a mut ExecutionCtx,
    /// Optional attempt cancellation token checked between granules.
    pub(crate) cancel: Option<&'a CancellationToken>,
    /// Optional work-diagnostic counters (present only when opted in).
    pub(crate) work_diag: Option<&'a WorkDiagnosticCounts>,
}

/// Consumes one [`VortexScanBatch`] into `scan_ctx.acc`, using
/// [`PreparedPrimitive`] zero-allocation tiles for eligible integer columns and
/// generic Arrow fallback for unsupported encodings or legacy editions.
///
/// Always conjoins ancestor `StructArray` validity onto every column span,
/// accounts preparation and fallback auxiliary buffers against
/// `scan_ctx.reservation`, and checks `scan_ctx.cancel` between granules.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if memory reservation fails, cancellation
/// fires, Vortex decoding fails, or Arrow fallback conversion fails.
pub(crate) fn consume_scan_batch(
    batch: VortexScanBatch,
    spec: &FusedScalarSpec,
    scan_ctx: &mut ScalarScanBatchCtx<'_>,
) -> DataFusionResult<()> {
    check_cancelled(scan_ctx.cancel)?;
    match batch {
        VortexScanBatch::Arrow(rb) => {
            let len = rb.num_rows();
            if len == 0 {
                return Ok(());
            }
            update_count_star(scan_ctx.acc.states_mut(), &spec.aggs, len);
            for (col_pos, &raw_col_idx) in spec.needed_scan_cols.iter().enumerate() {
                check_cancelled(scan_ctx.cancel)?;
                let agg_indices = &spec.col_to_aggs[col_pos];
                if agg_indices.is_empty() {
                    continue;
                }
                debug_assert!(
                    agg_indices
                        .iter()
                        .all(|&idx| spec.aggs[idx].input_type().is_some()),
                    "column-bound scalar aggregates must declare an input_type"
                );
                let mut live_bytes = scan_ctx
                    .scratch
                    .reserved_bytes()
                    .saturating_add(scan_ctx.acc.allocated_bytes());
                update_from_arrow_array(
                    scan_ctx.acc.states_mut(),
                    agg_indices,
                    rb.column(raw_col_idx),
                    None,
                    scan_ctx.cancel,
                    |extra_bytes| {
                        if extra_bytes > 0 {
                            live_bytes = live_bytes.saturating_add(extra_bytes);
                            reserve_high_water(scan_ctx.reservation, live_bytes)?;
                        }
                        Ok(())
                    },
                )?;
                reserve_high_water(
                    scan_ctx.reservation,
                    scan_ctx
                        .scratch
                        .reserved_bytes()
                        .saturating_add(scan_ctx.acc.allocated_bytes()),
                )?;
                if let Some(diag) = scan_ctx.work_diag {
                    diag.generic_decode_spans.add(1);
                }
            }
            Ok(())
        }
        VortexScanBatch::Vortex(chunk) => {
            if chunk.is_empty() {
                return Ok(());
            }
            if spec.needed_scan_cols.is_empty() {
                update_count_star(scan_ctx.acc.states_mut(), &spec.aggs, chunk.len());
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

                update_count_star(scan_ctx.acc.states_mut(), &spec.aggs, base_len);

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
                        check_cancelled(scan_ctx.cancel)?;
                        let span_ancestor = if local_start == 0 && span_len == base_len {
                            base_ancestor.clone()
                        } else {
                            slice_validity(&base_ancestor, local_start, span_len)?
                        };
                        consume_column_span(
                            col_leaf.clone(),
                            span_off,
                            span_len,
                            span_ancestor,
                            agg_indices,
                            scan_ctx,
                        )?;
                    }
                }
            }
            Ok(())
        }
    }
}

/// Peels any outer [`Slice`] wrappers from `array`, accumulating the net row
/// offset into `offset` without allocating a new wrapper array.
fn peel_prim_slices(mut array: VortexArrayRef, mut offset: usize) -> (VortexArrayRef, usize) {
    while let Some(sliced) = array.as_opt::<Slice>() {
        offset = offset.saturating_add(sliced.slice_range().start);
        array = sliced.child().clone();
    }
    (array, offset)
}

/// Copies the 64-bit validity words for the `start..end` (`<= 1,024`-row)
/// window of `bits` into `out` and returns the number of words written
/// (`(end - start).div_ceil(64)`).
#[inline]
fn extract_bit_buffer_words(
    bits: &vortex::buffer::BitBuffer,
    start: usize,
    end: usize,
    out: &mut [u64; TILE_MAX_WORDS],
) -> usize {
    let tile_len = end - start;
    debug_assert!(tile_len <= FL_CHUNK_SIZE);
    if tile_len == 0 {
        return 0;
    }
    let sliced = bits.slice(start..end);
    let chunks = sliced.chunks();
    let mut count = 0_usize;
    for word in &chunks {
        out[count] = word;
        count += 1;
    }
    if !tile_len.is_multiple_of(64) {
        out[count] = chunks.remainder_bits();
        count += 1;
    }
    count
}

/// Resolved conjoined validity for a zero-copy borrowed [`Primitive`] span.
enum BorrowedValidity {
    /// Every row in the span is valid.
    AllValid,
    /// Every row in the span is null.
    AllNull,
    /// Mixed validity backed by a materialized [`vortex::buffer::BitBuffer`].
    Bits(vortex::buffer::BitBuffer),
}

/// Resolves the conjoined validity of a host-resident [`Primitive`] slice
/// (`off..off + span_len`) and `ancestor`, pre-admitting any required validity
/// bitmap bytes against `scan_ctx.reservation` before execution.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if validity bitmap admission
/// fails, or [`DataFusionError::External`] if Vortex validity execution fails.
fn resolve_borrowed_validity(
    prim_array: &VortexArrayRef,
    off: usize,
    span_len: usize,
    ancestor: &Validity,
    scan_ctx: &mut ScalarScanBatchCtx<'_>,
) -> DataFusionResult<BorrowedValidity> {
    if matches!(ancestor, Validity::AllInvalid) {
        return Ok(BorrowedValidity::AllNull);
    }
    let prim_validity = prim_array
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    if matches!(prim_validity, Validity::AllInvalid) {
        return Ok(BorrowedValidity::AllNull);
    }

    let ancestor_mixed = !matches!(ancestor, Validity::NonNullable | Validity::AllValid);
    let prim_mixed = !matches!(prim_validity, Validity::NonNullable | Validity::AllValid);
    if !ancestor_mixed && !prim_mixed {
        return Ok(BorrowedValidity::AllValid);
    }

    let mask_bytes = span_len.div_ceil(8);
    let mut validity_bytes = 0_usize;
    if ancestor_mixed {
        validity_bytes = validity_bytes.saturating_add(mask_bytes);
    }
    if prim_mixed {
        validity_bytes = validity_bytes.saturating_add(mask_bytes);
    }
    if ancestor_mixed && prim_mixed {
        validity_bytes = validity_bytes.saturating_add(mask_bytes);
    }
    let base_bytes = scan_ctx
        .scratch
        .reserved_bytes()
        .saturating_add(scan_ctx.acc.allocated_bytes());
    reserve_high_water(
        scan_ctx.reservation,
        base_bytes.saturating_add(validity_bytes),
    )?;

    let prim_sliced = if prim_mixed && (off != 0 || span_len != prim_array.len()) {
        slice_validity(&prim_validity, off, span_len)?
    } else {
        prim_validity
    };
    let mask = match (prim_mixed, ancestor_mixed) {
        (true, true) => {
            let pm = prim_sliced
                .execute_mask(span_len, scan_ctx.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let am = ancestor
                .execute_mask(span_len, scan_ctx.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            pm & &am
        }
        (true, false) => prim_sliced
            .execute_mask(span_len, scan_ctx.ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?,
        (false, true) => ancestor
            .execute_mask(span_len, scan_ctx.ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?,
        (false, false) => unreachable!("checked above"),
    };

    Ok(match mask {
        Mask::AllTrue(_) => BorrowedValidity::AllValid,
        Mask::AllFalse(_) => BorrowedValidity::AllNull,
        Mask::Values(vals) => {
            let true_count = vals.true_count();
            if true_count == span_len {
                BorrowedValidity::AllValid
            } else if true_count == 0 {
                BorrowedValidity::AllNull
            } else {
                BorrowedValidity::Bits(vals.bit_buffer().clone())
            }
        }
    })
}

/// Borrowed uncompressed host-resident [`Primitive`] slice descriptor passed
/// into [`consume_borrowed_primitive`].
struct BorrowedPrimitiveSpan<'a> {
    /// Underlying Vortex array handle for validity resolution.
    array: &'a VortexArrayRef,
    /// Downcast [`Primitive`] view providing zero-copy native slice access.
    prim: &'a vortex::array::ArrayView<'a, Primitive>,
    /// Starting element offset inside `prim`.
    off: usize,
    /// Number of logical rows in this span.
    len: usize,
    /// Ancestor validity to conjoin with `array`'s own validity.
    ancestor: &'a Validity,
}

/// Consumes an uncompressed host-resident [`Primitive`] span directly from its
/// borrowed native slice without copying into [`PrimitiveTileScratch`], routing
/// all-valid tiles to `on_all_valid` and mixed-validity 64-bit word tiles to
/// `on_words`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if validity pre-admission
/// fails, [`DataFusionError::Execution`] on cancellation, or
/// [`DataFusionError::External`] if validity execution fails.
fn consume_borrowed_primitive<T: FastLanesChunkUnpack>(
    span: &BorrowedPrimitiveSpan<'_>,
    agg_indices: &[usize],
    scan_ctx: &mut ScalarScanBatchCtx<'_>,
    mut on_all_valid: impl FnMut(&mut [super::aggregate::ScalarAggState], &[usize], &[T]),
    mut on_words: impl FnMut(&mut [super::aggregate::ScalarAggState], &[usize], &[T], &[u64]),
) -> DataFusionResult<()> {
    let validity =
        resolve_borrowed_validity(span.array, span.off, span.len, span.ancestor, scan_ctx)?;
    let values = &span.prim.as_slice::<T>()[span.off..span.off + span.len];
    match validity {
        BorrowedValidity::AllNull => {
            if let Some(diag) = scan_ctx.work_diag {
                diag.prepared_tiles_consumed
                    .add(span.len.div_ceil(FL_CHUNK_SIZE));
            }
        }
        BorrowedValidity::AllValid => {
            let mut run_tile_loop = || -> DataFusionResult<()> {
                let mut row = 0_usize;
                while row < span.len {
                    check_cancelled(scan_ctx.cancel)?;
                    let end = (row + FL_CHUNK_SIZE).min(span.len);
                    on_all_valid(scan_ctx.acc.states_mut(), agg_indices, &values[row..end]);
                    if let Some(diag) = scan_ctx.work_diag {
                        diag.prepared_tiles_consumed.add(1);
                    }
                    row = end;
                }
                Ok(())
            };
            #[cfg(test)]
            tile_alloc_observer::run_tile_loop(&mut run_tile_loop)?;
            #[cfg(not(test))]
            run_tile_loop()?;
        }
        BorrowedValidity::Bits(bits) => {
            let mut run_tile_loop = || -> DataFusionResult<()> {
                let mut words = [0_u64; TILE_MAX_WORDS];
                let mut row = 0_usize;
                while row < span.len {
                    check_cancelled(scan_ctx.cancel)?;
                    let end = (row + FL_CHUNK_SIZE).min(span.len);
                    let word_count = extract_bit_buffer_words(&bits, row, end, &mut words);
                    on_words(
                        scan_ctx.acc.states_mut(),
                        agg_indices,
                        &values[row..end],
                        &words[..word_count],
                    );
                    if let Some(diag) = scan_ctx.work_diag {
                        diag.prepared_tiles_consumed.add(1);
                    }
                    row = end;
                }
                Ok(())
            };
            #[cfg(test)]
            tile_alloc_observer::run_tile_loop(&mut run_tile_loop)?;
            #[cfg(not(test))]
            run_tile_loop()?;
        }
    }
    Ok(())
}

/// Consumes an uncompressed host-resident signed [`Primitive`] span directly
/// from its borrowed native slice without copying into [`PrimitiveTileScratch`].
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if validity pre-admission
/// fails, [`DataFusionError::Execution`] on cancellation, or
/// [`DataFusionError::External`] if validity execution fails.
fn consume_borrowed_primitive_signed<T: FastLanesChunkUnpack + SignedTileInt>(
    span: &BorrowedPrimitiveSpan<'_>,
    agg_indices: &[usize],
    scan_ctx: &mut ScalarScanBatchCtx<'_>,
) -> DataFusionResult<()> {
    consume_borrowed_primitive::<T>(
        span,
        agg_indices,
        scan_ctx,
        |states, idxs, vals| {
            update_tile_signed(
                states,
                idxs,
                PrimitiveTile {
                    values: vals,
                    validity: TileValidity::AllValid,
                },
            );
        },
        update_tile_signed_words,
    )
}

/// Consumes an uncompressed host-resident unsigned [`Primitive`] span directly
/// from its borrowed native slice without copying into [`PrimitiveTileScratch`].
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if validity pre-admission
/// fails, [`DataFusionError::Execution`] on cancellation, or
/// [`DataFusionError::External`] if validity execution fails.
fn consume_borrowed_primitive_unsigned<T: FastLanesChunkUnpack + UnsignedTileInt>(
    span: &BorrowedPrimitiveSpan<'_>,
    agg_indices: &[usize],
    scan_ctx: &mut ScalarScanBatchCtx<'_>,
) -> DataFusionResult<()> {
    consume_borrowed_primitive::<T>(
        span,
        agg_indices,
        scan_ctx,
        |states, idxs, vals| {
            update_tile_unsigned(
                states,
                idxs,
                PrimitiveTile {
                    values: vals,
                    validity: TileValidity::AllValid,
                },
            );
        },
        update_tile_unsigned_words,
    )
}

/// Consumes one peeled column span using a zero-copy borrowed slice for
/// eligible host-resident uncompressed [`Primitive`] arrays,
/// [`PreparedPrimitive`] for compressed integer encodings, or generic Arrow
/// fallback otherwise.
fn consume_column_span(
    col_leaf: VortexArrayRef,
    span_off: usize,
    span_len: usize,
    ancestor: Validity,
    agg_indices: &[usize],
    scan_ctx: &mut ScalarScanBatchCtx<'_>,
) -> DataFusionResult<()> {
    let unwrapped = unwrap_prim_extension(unwrap_shared(col_leaf));
    let (peeled, net_off) = peel_prim_slices(unwrapped, span_off);

    // Zero-copy borrowed native-slice fast path for contiguous host-resident
    // uncompressed integer `Primitive` arrays: bypasses `PrimitiveTileScratch`
    // allocation and per-tile scratch buffer copies.
    if let Some(prim) = peeled.as_opt::<Primitive>()
        && prim.buffer_handle().is_on_host()
    {
        let span = BorrowedPrimitiveSpan {
            array: &peeled,
            prim: &prim,
            off: net_off,
            len: span_len,
            ancestor: &ancestor,
        };
        match prim.ptype() {
            PType::I8 => {
                return consume_borrowed_primitive_signed::<i8>(&span, agg_indices, scan_ctx);
            }
            PType::I16 => {
                return consume_borrowed_primitive_signed::<i16>(&span, agg_indices, scan_ctx);
            }
            PType::I32 => {
                return consume_borrowed_primitive_signed::<i32>(&span, agg_indices, scan_ctx);
            }
            PType::I64 => {
                return consume_borrowed_primitive_signed::<i64>(&span, agg_indices, scan_ctx);
            }
            PType::U8 => {
                return consume_borrowed_primitive_unsigned::<u8>(&span, agg_indices, scan_ctx);
            }
            PType::U16 => {
                return consume_borrowed_primitive_unsigned::<u16>(&span, agg_indices, scan_ctx);
            }
            PType::U32 => {
                return consume_borrowed_primitive_unsigned::<u32>(&span, agg_indices, scan_ctx);
            }
            PType::U64 => {
                return consume_borrowed_primitive_unsigned::<u64>(&span, agg_indices, scan_ctx);
            }
            _ => {}
        }
    }

    let sliced = if net_off == 0 && span_len == peeled.len() {
        peeled
    } else {
        peeled
            .slice(net_off..net_off + span_len)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };

    if let DType::Primitive(ptype, _) = sliced.dtype() {
        let raw_scratch = scan_ctx.scratch.raw_allocated_bytes();
        let acc_bytes = scan_ctx.acc.allocated_bytes();
        let consumed = match ptype {
            PType::I8 => {
                let base_bytes = reserve_lazy_slot::<i8>(
                    raw_scratch,
                    scan_ctx.scratch.i8.is_some(),
                    acc_bytes,
                    scan_ctx.reservation,
                )?;
                let buf = scan_ctx.scratch.i8.get_or_insert_with(Box::default);
                try_consume_signed::<i8>(
                    &sliced,
                    &ancestor,
                    agg_indices,
                    TileConsumeCtx {
                        acc: scan_ctx.acc,
                        scratch: buf,
                        reservation: scan_ctx.reservation,
                        base_bytes,
                        ctx: scan_ctx.ctx,
                        cancel: scan_ctx.cancel,
                        work_diag: scan_ctx.work_diag,
                    },
                )?
            }
            PType::I16 => {
                let base_bytes = reserve_lazy_slot::<i16>(
                    raw_scratch,
                    scan_ctx.scratch.i16.is_some(),
                    acc_bytes,
                    scan_ctx.reservation,
                )?;
                let buf = scan_ctx.scratch.i16.get_or_insert_with(Box::default);
                try_consume_signed::<i16>(
                    &sliced,
                    &ancestor,
                    agg_indices,
                    TileConsumeCtx {
                        acc: scan_ctx.acc,
                        scratch: buf,
                        reservation: scan_ctx.reservation,
                        base_bytes,
                        ctx: scan_ctx.ctx,
                        cancel: scan_ctx.cancel,
                        work_diag: scan_ctx.work_diag,
                    },
                )?
            }
            PType::I32 => {
                let base_bytes = reserve_lazy_slot::<i32>(
                    raw_scratch,
                    scan_ctx.scratch.i32.is_some(),
                    acc_bytes,
                    scan_ctx.reservation,
                )?;
                let buf = scan_ctx.scratch.i32.get_or_insert_with(Box::default);
                try_consume_signed::<i32>(
                    &sliced,
                    &ancestor,
                    agg_indices,
                    TileConsumeCtx {
                        acc: scan_ctx.acc,
                        scratch: buf,
                        reservation: scan_ctx.reservation,
                        base_bytes,
                        ctx: scan_ctx.ctx,
                        cancel: scan_ctx.cancel,
                        work_diag: scan_ctx.work_diag,
                    },
                )?
            }
            PType::I64 => {
                let base_bytes = reserve_lazy_slot::<i64>(
                    raw_scratch,
                    scan_ctx.scratch.i64.is_some(),
                    acc_bytes,
                    scan_ctx.reservation,
                )?;
                let buf = scan_ctx.scratch.i64.get_or_insert_with(Box::default);
                try_consume_signed::<i64>(
                    &sliced,
                    &ancestor,
                    agg_indices,
                    TileConsumeCtx {
                        acc: scan_ctx.acc,
                        scratch: buf,
                        reservation: scan_ctx.reservation,
                        base_bytes,
                        ctx: scan_ctx.ctx,
                        cancel: scan_ctx.cancel,
                        work_diag: scan_ctx.work_diag,
                    },
                )?
            }
            PType::U8 => {
                let base_bytes = reserve_lazy_slot::<u8>(
                    raw_scratch,
                    scan_ctx.scratch.u8.is_some(),
                    acc_bytes,
                    scan_ctx.reservation,
                )?;
                let buf = scan_ctx.scratch.u8.get_or_insert_with(Box::default);
                try_consume_unsigned::<u8>(
                    &sliced,
                    &ancestor,
                    agg_indices,
                    TileConsumeCtx {
                        acc: scan_ctx.acc,
                        scratch: buf,
                        reservation: scan_ctx.reservation,
                        base_bytes,
                        ctx: scan_ctx.ctx,
                        cancel: scan_ctx.cancel,
                        work_diag: scan_ctx.work_diag,
                    },
                )?
            }
            PType::U16 => {
                let base_bytes = reserve_lazy_slot::<u16>(
                    raw_scratch,
                    scan_ctx.scratch.u16.is_some(),
                    acc_bytes,
                    scan_ctx.reservation,
                )?;
                let buf = scan_ctx.scratch.u16.get_or_insert_with(Box::default);
                try_consume_unsigned::<u16>(
                    &sliced,
                    &ancestor,
                    agg_indices,
                    TileConsumeCtx {
                        acc: scan_ctx.acc,
                        scratch: buf,
                        reservation: scan_ctx.reservation,
                        base_bytes,
                        ctx: scan_ctx.ctx,
                        cancel: scan_ctx.cancel,
                        work_diag: scan_ctx.work_diag,
                    },
                )?
            }
            PType::U32 => {
                let base_bytes = reserve_lazy_slot::<u32>(
                    raw_scratch,
                    scan_ctx.scratch.u32.is_some(),
                    acc_bytes,
                    scan_ctx.reservation,
                )?;
                let buf = scan_ctx.scratch.u32.get_or_insert_with(Box::default);
                try_consume_unsigned::<u32>(
                    &sliced,
                    &ancestor,
                    agg_indices,
                    TileConsumeCtx {
                        acc: scan_ctx.acc,
                        scratch: buf,
                        reservation: scan_ctx.reservation,
                        base_bytes,
                        ctx: scan_ctx.ctx,
                        cancel: scan_ctx.cancel,
                        work_diag: scan_ctx.work_diag,
                    },
                )?
            }
            PType::U64 => {
                let base_bytes = reserve_lazy_slot::<u64>(
                    raw_scratch,
                    scan_ctx.scratch.u64.is_some(),
                    acc_bytes,
                    scan_ctx.reservation,
                )?;
                let buf = scan_ctx.scratch.u64.get_or_insert_with(Box::default);
                try_consume_unsigned::<u64>(
                    &sliced,
                    &ancestor,
                    agg_indices,
                    TileConsumeCtx {
                        acc: scan_ctx.acc,
                        scratch: buf,
                        reservation: scan_ctx.reservation,
                        base_bytes,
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
    // editions: pre-admit a decoded-size bound BEFORE `execute_arrow` allocates
    // buffers, refine to actual Arrow memory while live, and release on drop.
    check_cancelled(scan_ctx.cancel)?;
    let base_bytes = scan_ctx
        .scratch
        .reserved_bytes()
        .saturating_add(scan_ctx.acc.allocated_bytes());
    let ancestor_mask_bytes = if matches!(ancestor, Validity::NonNullable | Validity::AllValid) {
        0
    } else {
        span_len.div_ceil(8)
    };
    let est_fallback_bytes = estimate_arrow_fallback_bytes(&sliced, span_len, ancestor_mask_bytes);
    reserve_high_water(
        scan_ctx.reservation,
        base_bytes.saturating_add(est_fallback_bytes),
    )?;

    #[cfg(test)]
    SCALAR_EXECUTE_ARROW_ENTRIES.with(|c| c.set(c.get().saturating_add(1)));

    let arrow_arr = sliced
        .execute_arrow(None, scan_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    check_cancelled(scan_ctx.cancel)?;
    let ancestor_mask = match &ancestor {
        Validity::NonNullable | Validity::AllValid => None,
        _ => Some(
            ancestor
                .execute_mask(span_len, scan_ctx.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?,
        ),
    };
    let actual_fallback_bytes = arrow_arr
        .get_array_memory_size()
        .saturating_add(ancestor_mask_bytes);
    let mut live_bytes = base_bytes.saturating_add(actual_fallback_bytes);
    reserve_high_water(scan_ctx.reservation, live_bytes)?;

    update_from_arrow_array(
        scan_ctx.acc.states_mut(),
        agg_indices,
        &arrow_arr,
        ancestor_mask.as_ref(),
        scan_ctx.cancel,
        |extra_bytes| {
            if extra_bytes > 0 {
                live_bytes = live_bytes.saturating_add(extra_bytes);
                reserve_high_water(scan_ctx.reservation, live_bytes)?;
            }
            Ok(())
        },
    )?;
    drop(arrow_arr);
    drop(ancestor_mask);
    reserve_high_water(
        scan_ctx.reservation,
        scan_ctx
            .scratch
            .reserved_bytes()
            .saturating_add(scan_ctx.acc.allocated_bytes()),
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
    /// Query-owned memory reservation tracking temporary preparation buffers.
    reservation: &'a mut FusedReservation,
    /// Baseline scratch + accumulator bytes held outside preparation.
    base_bytes: usize,
    /// Vortex execution context used once during preparation.
    ctx: &'a mut ExecutionCtx,
    /// Optional attempt cancellation token checked between tiles.
    cancel: Option<&'a CancellationToken>,
    /// Optional work-diagnostic counters.
    work_diag: Option<&'a WorkDiagnosticCounts>,
}

#[cfg(test)]
mod tile_alloc_observer {
    use std::cell::Cell;

    thread_local! {
        /// Whether tile-loop allocation observation is active on this thread.
        static OBSERVING: Cell<bool> = const { Cell::new(false) };
        /// Number of prepared-tile loops observed on this thread.
        static OBSERVED_SPANS: Cell<usize> = const { Cell::new(0) };
        /// Total heap allocations recorded inside observed tile loops.
        static OBSERVED_ALLOCS: Cell<usize> = const { Cell::new(0) };
    }

    /// RAII guard restoring observation state on exit or unwind.
    struct ObserveGuard {
        observing: bool,
        spans: usize,
        allocs: usize,
    }

    impl Drop for ObserveGuard {
        fn drop(&mut self) {
            OBSERVING.with(|v| v.set(self.observing));
            OBSERVED_SPANS.with(|v| v.set(self.spans));
            OBSERVED_ALLOCS.with(|v| v.set(self.allocs));
        }
    }

    /// Runs `f` inside a thread-local allocator observation scope for
    /// prepared-tile consumption loops, returning `(result, observed_spans,
    /// tile_loop_allocs)`.
    pub(crate) fn observe<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
        let observing = OBSERVING.with(Cell::get);
        let spans = OBSERVED_SPANS.with(Cell::get);
        let allocs = OBSERVED_ALLOCS.with(Cell::get);
        OBSERVING.with(|v| v.set(true));
        OBSERVED_SPANS.with(|v| v.set(0));
        OBSERVED_ALLOCS.with(|v| v.set(0));
        let _guard = ObserveGuard {
            observing,
            spans,
            allocs,
        };
        let res = f();
        let spans = OBSERVED_SPANS.with(Cell::get);
        let allocs = OBSERVED_ALLOCS.with(Cell::get);
        (res, spans, allocs)
    }

    /// Executes `tile_loop`, routing heap allocations into both the
    /// worker-scoped [`super::super::test_support::WorkerAllocScope`] (when
    /// active across spawned worker threads) and the thread-local
    /// [`observe`] observer (when active on the current thread).
    pub(crate) fn run_tile_loop<R>(tile_loop: impl FnOnce() -> R) -> R {
        super::super::test_support::run_in_worker_hot_loop_scope(|| {
            if OBSERVING.with(Cell::get) {
                let (res, allocs) = super::super::test_support::count_thread_allocations(tile_loop);
                OBSERVED_SPANS.with(|v| v.set(v.get().saturating_add(1)));
                OBSERVED_ALLOCS.with(|v| v.set(v.get().saturating_add(allocs)));
                res
            } else {
                tile_loop()
            }
        })
    }
}

#[cfg(test)]
pub(crate) use tile_alloc_observer::observe as observe_tile_loop_allocations;

#[cfg(test)]
thread_local! {
    /// Test-only thread-local counter incremented immediately before
    /// [`PreparedPrimitive::try_new`] is entered in [`try_consume_signed`] or
    /// [`try_consume_unsigned`], after pre-admission memory reservation succeeds.
    static SCALAR_PREPARED_ENTRIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };

    /// Test-only thread-local counter incremented immediately before
    /// `execute_arrow` is entered in [`consume_column_span`]'s generic Arrow
    /// fallback path, after pre-admission memory reservation succeeds.
    static SCALAR_EXECUTE_ARROW_ENTRIES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Resets the test-only [`SCALAR_PREPARED_ENTRIES`] counter on the current
/// thread to zero.
#[cfg(test)]
pub(crate) fn reset_scalar_prepared_entries() {
    SCALAR_PREPARED_ENTRIES.with(|c| c.set(0));
}

/// Returns the current value of the test-only [`SCALAR_PREPARED_ENTRIES`]
/// counter on the current thread.
#[cfg(test)]
pub(crate) fn scalar_prepared_entries() -> usize {
    SCALAR_PREPARED_ENTRIES.with(std::cell::Cell::get)
}

/// Resets the test-only [`SCALAR_EXECUTE_ARROW_ENTRIES`] counter on the current
/// thread to zero.
#[cfg(test)]
pub(crate) fn reset_scalar_execute_arrow_entries() {
    SCALAR_EXECUTE_ARROW_ENTRIES.with(|c| c.set(0));
}

/// Returns the current value of the test-only [`SCALAR_EXECUTE_ARROW_ENTRIES`]
/// counter on the current thread.
#[cfg(test)]
pub(crate) fn scalar_execute_arrow_entries() -> usize {
    SCALAR_EXECUTE_ARROW_ENTRIES.with(std::cell::Cell::get)
}

/// Attempts prepared-tile consumption of a signed integer column span,
/// returning `Ok(true)` if consumed via [`PreparedPrimitive`] or `Ok(false)`
/// when the encoding is unsupported and requires generic fallback.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if preparation auxiliary
/// buffers exceed the memory pool, [`DataFusionError::Execution`] on
/// cancellation, or [`DataFusionError::External`] if Vortex preparation or
/// tile decoding fails.
fn try_consume_signed<T: FastLanesChunkUnpack + SignedTileInt>(
    array: &VortexArrayRef,
    ancestor: &Validity,
    agg_indices: &[usize],
    tile_ctx: TileConsumeCtx<'_, T>,
) -> DataFusionResult<bool> {
    let aux_bytes = prepared_aux_bytes::<T>(array, ancestor);
    reserve_high_water(
        tile_ctx.reservation,
        tile_ctx.base_bytes.saturating_add(aux_bytes),
    )?;

    #[cfg(test)]
    SCALAR_PREPARED_ENTRIES.with(|c| c.set(c.get().saturating_add(1)));

    let ancestors = std::slice::from_ref(ancestor);
    let Some(prepared) = PreparedPrimitive::<T>::try_new(array.clone(), ancestors, tile_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
    else {
        return Ok(false);
    };
    let len = prepared.len();
    let mut run_tile_loop = || -> DataFusionResult<()> {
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
        Ok(())
    };
    #[cfg(test)]
    tile_alloc_observer::run_tile_loop(&mut run_tile_loop)?;
    #[cfg(not(test))]
    run_tile_loop()?;
    drop(prepared);
    Ok(true)
}

/// Attempts prepared-tile consumption of an unsigned integer column span,
/// returning `Ok(true)` if consumed via [`PreparedPrimitive`] or `Ok(false)`
/// when the encoding is unsupported and requires generic fallback.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if preparation auxiliary
/// buffers exceed the memory pool, [`DataFusionError::Execution`] on
/// cancellation, or [`DataFusionError::External`] if Vortex preparation or
/// tile decoding fails.
fn try_consume_unsigned<T: FastLanesChunkUnpack + UnsignedTileInt>(
    array: &VortexArrayRef,
    ancestor: &Validity,
    agg_indices: &[usize],
    tile_ctx: TileConsumeCtx<'_, T>,
) -> DataFusionResult<bool> {
    let aux_bytes = prepared_aux_bytes::<T>(array, ancestor);
    reserve_high_water(
        tile_ctx.reservation,
        tile_ctx.base_bytes.saturating_add(aux_bytes),
    )?;

    #[cfg(test)]
    SCALAR_PREPARED_ENTRIES.with(|c| c.set(c.get().saturating_add(1)));

    let ancestors = std::slice::from_ref(ancestor);
    let Some(prepared) = PreparedPrimitive::<T>::try_new(array.clone(), ancestors, tile_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
    else {
        return Ok(false);
    };
    let len = prepared.len();
    let mut run_tile_loop = || -> DataFusionResult<()> {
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
        Ok(())
    };
    #[cfg(test)]
    tile_alloc_observer::run_tile_loop(&mut run_tile_loop)?;
    #[cfg(not(test))]
    run_tile_loop()?;
    drop(prepared);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use vortex::array::arrays::{ConstantArray, PrimitiveArray};
    use vortex::array::{IntoArray as _, VortexSessionExecute as _};
    use vortex::scalar::Scalar;

    use super::*;
    use crate::oracle::vortex_scan::oracle_vortex_session;

    /// Verifies that `estimate_arrow_fallback_bytes` and [`consume_column_span`]
    /// pre-admit the decoded Arrow buffer bound (e.g. `N * 8` for `Float64`)
    /// BEFORE `execute_arrow`, even when the encoded Vortex input is a tiny
    /// `ConstantArray`, refusing tight pools with zero `execute_arrow` entries
    /// while succeeding with `> 0` entries on an ample pool.
    ///
    /// # Panics
    ///
    /// Panics if the pre-admission estimate is smaller than the decoded
    /// fixed-width buffer size, if an under-budgeted pool enters
    /// `execute_arrow` or fails to return `ResourcesExhausted`, or if an ample
    /// pool fails to execute the fallback path.
    #[test]
    fn arrow_fallback_estimate_pre_admits_decoded_bound_for_constant_float() {
        use std::sync::Arc;

        use arrow::datatypes::DataType;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

        use crate::oracle::fused::aggregate::ScalarAggState;
        use crate::oracle::fused::spec::ScalarAggKind;
        use crate::oracle::fused::test_support::PeakTrackingPool;

        let len = 100_000_usize;
        let const_arr = ConstantArray::new(Scalar::from(42.5_f64), len).into_array();
        assert!(
            const_arr.nbytes() < 128,
            "constant array encoded size should be tiny"
        );
        let est = estimate_arrow_fallback_bytes(&const_arr, len, 0);
        assert!(
            est >= len * size_of::<f64>(),
            "expected decoded Float64 bound >= {} B, got {} B",
            len * size_of::<f64>(),
            est
        );

        let vx_session = oracle_vortex_session();
        let mut ctx = vx_session.create_execution_ctx();
        let aggs = vec![
            ScalarAggKind::Count {
                col_idx: 0,
                input_type: DataType::Float64,
            },
            ScalarAggKind::Sum {
                col_idx: 0,
                input_type: DataType::Float64,
                output_type: DataType::Float64,
                input_nullable: false,
            },
        ];

        // Tight pool (64 KiB): far above encoded size (< 128 B) and scratch floor
        // (4 KiB), but below decoded Float64 bound (800 KiB). Must refuse BEFORE
        // entering `execute_arrow`.
        let tight_inner: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024));
        let tight_pool = Arc::new(PeakTrackingPool::new(tight_inner));
        let tight_dyn: Arc<dyn MemoryPool> = tight_pool.clone();
        let mut tight_res = FusedReservation::new("arrow-fallback-oom", &tight_dyn);
        let mut tight_acc = ScalarAggAccumulator::new(&aggs);
        let mut tight_scratch = TypedTileScratch::default();
        let mut tight_ctx = ScalarScanBatchCtx {
            acc: &mut tight_acc,
            scratch: &mut tight_scratch,
            reservation: &mut tight_res,
            ctx: &mut ctx,
            cancel: None,
            work_diag: None,
        };
        reset_scalar_execute_arrow_entries();
        let err = consume_column_span(
            const_arr.clone(),
            0,
            len,
            Validity::NonNullable,
            &[0, 1],
            &mut tight_ctx,
        )
        .expect_err(
            "64 KiB pool must refuse 800 KiB decoded Float64 fallback before execute_arrow",
        );
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
        assert_eq!(
            scalar_execute_arrow_entries(),
            0,
            "tight pool must refuse before entering execute_arrow"
        );
        drop(tight_res);
        assert_eq!(tight_pool.reserved(), 0);

        // Sufficient pool control (4 MiB): must enter `execute_arrow` and produce
        // exact COUNT and SUM results.
        let ample_inner: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
        let ample_pool = Arc::new(PeakTrackingPool::new(ample_inner));
        let ample_dyn: Arc<dyn MemoryPool> = ample_pool.clone();
        let mut ample_res = FusedReservation::new("arrow-fallback-ok", &ample_dyn);
        let mut ample_acc = ScalarAggAccumulator::new(&aggs);
        let mut ample_scratch = TypedTileScratch::default();
        let diag = WorkDiagnosticCounts {
            prepared_tiles_consumed: Count::new(),
            generic_decode_spans: Count::new(),
        };
        let mut ample_ctx = ScalarScanBatchCtx {
            acc: &mut ample_acc,
            scratch: &mut ample_scratch,
            reservation: &mut ample_res,
            ctx: &mut ctx,
            cancel: None,
            work_diag: Some(&diag),
        };
        reset_scalar_execute_arrow_entries();
        consume_column_span(
            const_arr,
            0,
            len,
            Validity::NonNullable,
            &[0, 1],
            &mut ample_ctx,
        )
        .expect("ample pool control must succeed on ConstantArray Float64 fallback");
        assert!(
            scalar_execute_arrow_entries() > 0,
            "ample pool control must enter execute_arrow"
        );
        assert_eq!(diag.generic_decode_spans.value(), 1);
        assert!(matches!(
            ample_acc.states()[0],
            ScalarAggState::Count(100_000)
        ));
        assert!(matches!(
            ample_acc.states()[1],
            ScalarAggState::SumF64 { sum, has_value: true }
                if (sum - 42.5_f64 * 100_000.0_f64).abs() <= 1e-6
        ));
        drop(ample_res);
        assert_eq!(ample_pool.reserved(), 0);
    }

    /// Verifies that `prepared_aux_bytes` does NOT over-reserve `N * (sizeof(T) + 2)`
    /// for compressed RLE inputs with few runs and compressed `BitPacked`
    /// indices.
    ///
    /// # Panics
    ///
    /// Panics if RLE preparation estimation exceeds a small fraction of the
    /// uncompressed `N * (sizeof(i64) + 2)` bound.
    #[test]
    fn rle_preparation_estimate_does_not_over_reserve_full_decoded_indices() {
        let len = 65_536_usize;
        let values: Vec<i64> = (0..len)
            .map(|i| i64::try_from(i / 1024).expect("run index fits i64"))
            .collect();
        let prim = PrimitiveArray::from_iter(values);
        let vx_session = oracle_vortex_session();
        let mut ctx = vx_session.create_execution_ctx();
        let rle = RLE::encode(prim.as_view(), &mut ctx)
            .expect("rle encode")
            .into_array();
        let est = prepared_aux_bytes::<i64>(&rle, &Validity::NonNullable);
        let naive_over_reserve = len * (size_of::<i64>() + size_of::<u16>());
        assert!(
            est < naive_over_reserve / 4,
            "RLE estimate {est} B should be far below naive {naive_over_reserve} B"
        );
    }

    /// Proves that host-resident uncompressed [`PrimitiveArray`] inputs take
    /// the zero-copy borrowed native-slice path without allocating
    /// [`PrimitiveTileScratch`] buffers, preserve exact `COUNT`/`SUM`/`AVG`/
    /// `MIN`/`MAX` across multi-tile all-valid and sliced mixed-validity
    /// (array nulls conjoined with ancestor struct nulls) spans, emit
    /// `prepared_tiles_consumed > 0` with `generic_decode_spans == 0`, and
    /// enforce pre-admission memory refusal on tight pools.
    ///
    /// # Panics
    ///
    /// Panics if scratch buffers are allocated, aggregate values mismatch, or
    /// memory pre-admission fails to reject an under-budgeted pool.
    #[test]
    fn zero_copy_borrowed_primitive_skips_scratch_and_preserves_mixed_validity_and_slices() {
        use std::sync::Arc;

        use arrow::datatypes::DataType;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use vortex::array::arrays::BoolArray;

        use crate::oracle::fused::aggregate::ScalarAggState;
        use crate::oracle::fused::spec::ScalarAggKind;
        use crate::oracle::fused::test_support::PeakTrackingPool;

        let vx_session = oracle_vortex_session();
        let mut ctx = vx_session.create_execution_ctx();
        let aggs = vec![
            ScalarAggKind::Count {
                col_idx: 0,
                input_type: DataType::Int64,
            },
            ScalarAggKind::Sum {
                col_idx: 0,
                input_type: DataType::Int64,
                output_type: DataType::Int64,
                input_nullable: true,
            },
            ScalarAggKind::Avg {
                col_idx: 0,
                input_type: DataType::Int64,
                input_nullable: true,
            },
            ScalarAggKind::Min {
                col_idx: 0,
                data_type: DataType::Int64,
                input_nullable: true,
            },
            ScalarAggKind::Max {
                col_idx: 0,
                data_type: DataType::Int64,
                input_nullable: true,
            },
        ];

        // 1. AllValid multi-tile span (2,500 rows -> 3 tiles): zero scratch allocation,
        //    zero additional MemoryPool growth beyond initial baseline.
        let inner_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
        let pool = Arc::new(PeakTrackingPool::new(inner_pool));
        let pool_dyn: Arc<dyn MemoryPool> = pool.clone();
        let mut reservation = FusedReservation::new("borrowed-prim-all-valid", &pool_dyn);
        let mut acc = ScalarAggAccumulator::new(&aggs);
        let mut scratch = TypedTileScratch::default();
        reservation
            .sync_exact(scratch.reserved_bytes() + acc.allocated_bytes())
            .expect("baseline reserve");
        let grows_before = pool.grow_calls();

        let all_valid_vals: Vec<i64> = (0..2_500_i64).map(|i| i * 3 - 500).collect();
        let prim_all = PrimitiveArray::from_iter(all_valid_vals.iter().copied()).into_array();
        let diag = WorkDiagnosticCounts {
            prepared_tiles_consumed: Count::new(),
            generic_decode_spans: Count::new(),
        };
        let mut scan_ctx = ScalarScanBatchCtx {
            acc: &mut acc,
            scratch: &mut scratch,
            reservation: &mut reservation,
            ctx: &mut ctx,
            cancel: None,
            work_diag: Some(&diag),
        };
        consume_column_span(
            prim_all,
            0,
            all_valid_vals.len(),
            Validity::NonNullable,
            &[0, 1, 2, 3, 4],
            &mut scan_ctx,
        )
        .expect("borrowed all-valid primitive");

        assert_eq!(
            scratch.raw_allocated_bytes(),
            0,
            "zero-copy primitive path must not allocate PrimitiveTileScratch"
        );
        assert_eq!(
            pool.grow_calls(),
            grows_before,
            "AllValid borrowed primitive must trigger zero extra pool growth"
        );
        assert_eq!(diag.prepared_tiles_consumed.value(), 3);
        assert_eq!(diag.generic_decode_spans.value(), 0);
        let expected_sum: i64 = all_valid_vals.iter().sum();
        assert!(matches!(acc.states()[0], ScalarAggState::Count(2_500)));
        assert!(matches!(
            acc.states()[1],
            ScalarAggState::SumI64 { sum, has_value: true } if sum == expected_sum
        ));
        assert!(matches!(
            acc.states()[3],
            ScalarAggState::MinI64 {
                value: -500,
                has_value: true
            }
        ));
        assert!(matches!(
            acc.states()[4],
            ScalarAggState::MaxI64 { value, has_value: true } if value == 2_499 * 3 - 500
        ));

        // 2. Sliced mixed-validity span (array nulls + ancestor struct nulls, span_off = 13,
        //    span_len = 1,100) still skips PrimitiveTileScratch allocation and preserves exact
        //    conjoined validity via 64-bit word popcount/CTZ kernels.
        let total = 1_200_usize;
        let span_off = 13_usize;
        let span_len = 1_100_usize;
        let raw_vals: Vec<Option<i64>> = (0..total)
            .map(|i| (!i.is_multiple_of(5)).then_some(i64::try_from(i).expect("idx") * 11 - 4_000))
            .collect();
        let prim_nullable = PrimitiveArray::from_option_iter(raw_vals.iter().copied()).into_array();
        let anc_bools: Vec<bool> = (0..span_len).map(|i| !i.is_multiple_of(7)).collect();
        let ancestor =
            Validity::Array(BoolArray::from_iter(anc_bools.iter().copied()).into_array());

        let mut mix_acc = ScalarAggAccumulator::new(&aggs);
        let mut mix_scratch = TypedTileScratch::default();
        let mix_diag = WorkDiagnosticCounts {
            prepared_tiles_consumed: Count::new(),
            generic_decode_spans: Count::new(),
        };
        let mut mix_ctx = ScalarScanBatchCtx {
            acc: &mut mix_acc,
            scratch: &mut mix_scratch,
            reservation: &mut reservation,
            ctx: &mut ctx,
            cancel: None,
            work_diag: Some(&mix_diag),
        };
        consume_column_span(
            prim_nullable,
            span_off,
            span_len,
            ancestor,
            &[0, 1, 2, 3, 4],
            &mut mix_ctx,
        )
        .expect("borrowed sliced mixed-validity primitive");

        assert_eq!(
            mix_scratch.raw_allocated_bytes(),
            0,
            "mixed-validity borrowed primitive must not allocate PrimitiveTileScratch"
        );
        assert_eq!(mix_diag.prepared_tiles_consumed.value(), 2);
        assert_eq!(mix_diag.generic_decode_spans.value(), 0);

        let mut exp_cnt = 0_i64;
        let mut exp_sum = 0_i64;
        let mut exp_min = i64::MAX;
        let mut exp_max = i64::MIN;
        for (local_i, &anc_ok) in anc_bools.iter().enumerate() {
            if anc_ok && let Some(v) = raw_vals[span_off + local_i] {
                exp_cnt += 1;
                exp_sum += v;
                exp_min = exp_min.min(v);
                exp_max = exp_max.max(v);
            }
        }
        assert!(matches!(mix_acc.states()[0], ScalarAggState::Count(c) if c == exp_cnt));
        assert!(matches!(
            mix_acc.states()[1],
            ScalarAggState::SumI64 { sum, has_value: true } if sum == exp_sum
        ));
        assert!(matches!(
            mix_acc.states()[2],
            ScalarAggState::Avg { sum, count } if count == u64::try_from(exp_cnt).expect("non-neg") && (sum - (exp_sum as f64)).abs() <= 1e-6
        ));
        assert!(matches!(
            mix_acc.states()[3],
            ScalarAggState::MinI64 { value, has_value: true } if value == exp_min
        ));
        assert!(matches!(
            mix_acc.states()[4],
            ScalarAggState::MaxI64 { value, has_value: true } if value == exp_max
        ));

        drop(reservation);
        assert_eq!(pool.reserved(), 0);

        // 3. Tight pool pre-admission refusal on mixed-validity borrowed primitive.
        let big_len = 262_144_usize; // 32 KiB per validity bitmap
        let big_prim = PrimitiveArray::from_option_iter(
            (0..big_len).map(|i| (!i.is_multiple_of(3)).then_some(1_i64)),
        )
        .into_array();
        let tight_inner: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024));
        let tight_pool = Arc::new(PeakTrackingPool::new(tight_inner));
        let tight_dyn: Arc<dyn MemoryPool> = tight_pool.clone();
        let mut tight_res = FusedReservation::new("borrowed-prim-oom", &tight_dyn);
        let mut tight_acc = ScalarAggAccumulator::new(&aggs);
        let mut tight_scratch = TypedTileScratch::default();
        let mut tight_ctx = ScalarScanBatchCtx {
            acc: &mut tight_acc,
            scratch: &mut tight_scratch,
            reservation: &mut tight_res,
            ctx: &mut ctx,
            cancel: None,
            work_diag: None,
        };
        let err = consume_column_span(
            big_prim,
            0,
            big_len,
            Validity::NonNullable,
            &[0, 1],
            &mut tight_ctx,
        )
        .expect_err("tight 8 KiB pool must refuse 32 KiB borrowed validity bitmap");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
        drop(tight_res);
        assert_eq!(tight_pool.reserved(), 0);
    }
}
