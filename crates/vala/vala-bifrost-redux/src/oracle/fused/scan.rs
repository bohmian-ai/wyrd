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
use super::memory::FusedReservation;
use super::spec::{FusedScalarSpec, ScalarAggKind};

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

/// Bitmask of integer widths active in [`TypedTileScratch`], shared by
/// upfront byte estimation, pre-allocation, and live allocation accounting.
#[derive(Clone, Copy, Default)]
struct TileScratchWidths(u8);

impl TileScratchWidths {
    const I8: u8 = 1 << 0;
    const I16: u8 = 1 << 1;
    const I32: u8 = 1 << 2;
    const I64: u8 = 1 << 3;
    const U8: u8 = 1 << 4;
    const U16: u8 = 1 << 5;
    const U32: u8 = 1 << 6;
    const U64: u8 = 1 << 7;

    /// Collects the set of integer widths referenced by `aggs`.
    fn from_aggs(aggs: &[ScalarAggKind]) -> Self {
        let mut bits = 0_u8;
        for kind in aggs {
            if let Some(dt) = kind.input_type() {
                bits |= match dt {
                    DataType::Int8 => Self::I8,
                    DataType::Int16 => Self::I16,
                    DataType::Int32 | DataType::Date32 => Self::I32,
                    DataType::Int64 | DataType::Date64 | DataType::Timestamp(_, _) => Self::I64,
                    DataType::UInt8 => Self::U8,
                    DataType::UInt16 => Self::U16,
                    DataType::UInt32 => Self::U32,
                    DataType::UInt64 => Self::U64,
                    _ => 0,
                };
            }
        }
        Self(bits)
    }

    /// Returns `true` when `bit` is enabled in this width set.
    #[inline]
    fn contains(self, bit: u8) -> bool {
        (self.0 & bit) != 0
    }

    /// Returns the unfloored sum of [`PrimitiveTileScratch`] sizes for all
    /// enabled widths.
    fn raw_bytes(self) -> usize {
        const SLOT_SIZES: [(u8, usize); 8] = [
            (TileScratchWidths::I8, size_of::<PrimitiveTileScratch<i8>>()),
            (
                TileScratchWidths::I16,
                size_of::<PrimitiveTileScratch<i16>>(),
            ),
            (
                TileScratchWidths::I32,
                size_of::<PrimitiveTileScratch<i32>>(),
            ),
            (
                TileScratchWidths::I64,
                size_of::<PrimitiveTileScratch<i64>>(),
            ),
            (TileScratchWidths::U8, size_of::<PrimitiveTileScratch<u8>>()),
            (
                TileScratchWidths::U16,
                size_of::<PrimitiveTileScratch<u16>>(),
            ),
            (
                TileScratchWidths::U32,
                size_of::<PrimitiveTileScratch<u32>>(),
            ),
            (
                TileScratchWidths::U64,
                size_of::<PrimitiveTileScratch<u64>>(),
            ),
        ];
        SLOT_SIZES
            .iter()
            .filter(|(bit, _)| self.contains(*bit))
            .fold(0_usize, |acc, (_, sz)| acc.saturating_add(*sz))
    }
}

impl TypedTileScratch {
    /// Computes the exact heap bytes required by [`Self::for_aggs`] (floored at
    /// [`MIN_SCRATCH_RESERVATION_BYTES`]) without allocating any scratch
    /// buffers, so callers can reserve capacity against [`FusedReservation`]
    /// before allocation.
    #[must_use]
    pub(crate) fn required_bytes_for_aggs(aggs: &[ScalarAggKind]) -> usize {
        TileScratchWidths::from_aggs(aggs)
            .raw_bytes()
            .max(MIN_SCRATCH_RESERVATION_BYTES)
    }

    /// Pre-allocates reusable [`PrimitiveTileScratch`] buffers for every
    /// integer input width referenced by `aggs` so tile decoding performs zero
    /// heap allocations.
    #[must_use]
    pub(crate) fn for_aggs(aggs: &[ScalarAggKind]) -> Self {
        let widths = TileScratchWidths::from_aggs(aggs);
        Self {
            i8: widths.contains(TileScratchWidths::I8).then(Box::default),
            i16: widths.contains(TileScratchWidths::I16).then(Box::default),
            i32: widths.contains(TileScratchWidths::I32).then(Box::default),
            i64: widths.contains(TileScratchWidths::I64).then(Box::default),
            u8: widths.contains(TileScratchWidths::U8).then(Box::default),
            u16: widths.contains(TileScratchWidths::U16).then(Box::default),
            u32: widths.contains(TileScratchWidths::U32).then(Box::default),
            u64: widths.contains(TileScratchWidths::U64).then(Box::default),
        }
    }

    /// Returns the unfloored heap bytes currently allocated by all scratch
    /// buffers.
    #[must_use]
    fn raw_allocated_bytes(&self) -> usize {
        let mut bits = 0_u8;
        if self.i8.is_some() {
            bits |= TileScratchWidths::I8;
        }
        if self.i16.is_some() {
            bits |= TileScratchWidths::I16;
        }
        if self.i32.is_some() {
            bits |= TileScratchWidths::I32;
        }
        if self.i64.is_some() {
            bits |= TileScratchWidths::I64;
        }
        if self.u8.is_some() {
            bits |= TileScratchWidths::U8;
        }
        if self.u16.is_some() {
            bits |= TileScratchWidths::U16;
        }
        if self.u32.is_some() {
            bits |= TileScratchWidths::U32;
        }
        if self.u64.is_some() {
            bits |= TileScratchWidths::U64;
        }
        TileScratchWidths(bits).raw_bytes()
    }

    /// Returns the total heap bytes currently allocated by all scratch buffers
    /// (floored at [`MIN_SCRATCH_RESERVATION_BYTES`] for reservation tracking).
    #[must_use]
    pub(crate) fn reserved_bytes(&self) -> usize {
        self.raw_allocated_bytes()
            .max(MIN_SCRATCH_RESERVATION_BYTES)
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

/// Estimates the auxiliary heap bytes materialized by
/// [`PreparedPrimitive::try_new`] (descriptor struct, conjoined validity
/// bitmasks, per-chunk block metadata, and any materialized RLE child buffers)
/// so they are reserved against [`FusedReservation`] before preparation and
/// released when dropped.
fn prepared_aux_bytes<T: FastLanesChunkUnpack>(
    array: &VortexArrayRef,
    ancestor: &Validity,
) -> usize {
    let len = array.len();
    let mask_bytes = len.div_ceil(8);
    let mut bytes = size_of::<PreparedPrimitive<T>>();
    if !matches!(ancestor, Validity::NonNullable | Validity::AllValid) {
        bytes = bytes.saturating_add(mask_bytes);
    }
    if array.dtype().is_nullable() {
        bytes = bytes.saturating_add(mask_bytes);
    }
    let num_chunks = len.div_ceil(FL_CHUNK_SIZE);
    let chunk_meta_bytes = num_chunks
        .saturating_add(1)
        .saturating_mul(size_of::<u64>());
    bytes = bytes.saturating_add(chunk_meta_bytes);
    // Compressed RLE inputs materialize decoded values, per-row u16 run indices,
    // and per-chunk u64 offsets inside `PreparedPrimitive::try_new`. Peel any
    // outer Slice wrappers to detect RLE and admit its worst-case child buffers
    // before preparation allocates them.
    let mut inner = array.clone();
    while let Some(sliced) = inner.as_opt::<Slice>() {
        inner = sliced.child().clone();
    }
    if inner
        .as_opt::<vortex::encodings::fastlanes::RLE>()
        .is_some()
    {
        let rle_child_bytes = inner
            .len()
            .saturating_mul(size_of::<T>().saturating_add(size_of::<u16>()))
            .saturating_add(
                inner
                    .len()
                    .div_ceil(FL_CHUNK_SIZE)
                    .saturating_add(1)
                    .saturating_mul(size_of::<u64>()),
            );
        bytes = bytes.saturating_add(rle_child_bytes);
    }
    bytes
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
                let mut live_bytes = scan_ctx
                    .scratch
                    .reserved_bytes()
                    .saturating_add(scan_ctx.acc.allocated_bytes());
                update_from_arrow_array(
                    scan_ctx.acc.states_mut(),
                    agg_indices,
                    rb.column(raw_col_idx),
                    None,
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

/// Consumes one peeled column span using [`PreparedPrimitive`] when supported
/// or generic Arrow fallback otherwise.
fn consume_column_span(
    col_leaf: VortexArrayRef,
    span_off: usize,
    span_len: usize,
    ancestor: Validity,
    agg_indices: &[usize],
    scan_ctx: &mut ScalarScanBatchCtx<'_>,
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
    // editions: reserve estimated decode + ancestor mask buffers before
    // materializing, refine to actual Arrow buffer bytes while live, and
    // release when dropped.
    let base_bytes = scan_ctx
        .scratch
        .reserved_bytes()
        .saturating_add(scan_ctx.acc.allocated_bytes());
    let ancestor_mask_bytes = if matches!(ancestor, Validity::NonNullable | Validity::AllValid) {
        0
    } else {
        span_len.div_ceil(8)
    };
    let est_fallback_bytes = usize::try_from(sliced.nbytes())
        .unwrap_or(0)
        .saturating_add(ancestor_mask_bytes);
    reserve_high_water(
        scan_ctx.reservation,
        base_bytes.saturating_add(est_fallback_bytes),
    )?;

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
    drop(prepared);
    Ok(true)
}
