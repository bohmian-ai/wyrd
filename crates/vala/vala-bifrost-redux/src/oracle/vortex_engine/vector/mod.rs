//! Unified [`VortexColumn`] vector abstraction and single-boundary
//! common-refinement peeling over [`VortexScanBatch`].
//!
//! Every incoming [`VortexScanBatch`] is peeled **once** at batch ingestion:
//! outer and per-column `vortex.chunked` and `vortex.slice` wrappers are
//! resolved via `(offset, len)` windows without calling `VortexArray::slice()`.
//! `vortex.shared` wrappers on dictionary values are unwrapped so identity
//! keys on the underlying array, and `vortex.ext` temporal extension arrays
//! and scalars (`Date32`, `Date64`, `Timestamp`) are unwrapped to their
//! primitive storage so they flow through native fast paths.

use std::sync::Arc;

use arrow::array::ArrayRef as ArrowArrayRef;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use vortex::array::arrays::chunked::ChunkedArrayExt as _;
use vortex::array::arrays::dict::DictArraySlotsExt as _;
use vortex::array::arrays::extension::ExtensionArrayExt as _;
use vortex::array::arrays::runend::{RunEndArrayExt as _, RunEndArraySlotsExt as _};
use vortex::array::arrays::slice::SliceArraySlotsExt as _;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::{
    Chunked, Constant, Dict, Extension, PrimitiveArray, RunEnd, Slice, StructArray,
};
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx, IntoArray as _};
use vortex::arrow::ExecuteArrowExt as _;
use vortex::dtype::{DType, PType};
use vortex::encodings::fastlanes::{BitPacked, FoR};
use vortex::layout::arrays::shared::{Shared, SharedArrayExt as _};
use vortex::mask::Mask;
use vortex::scalar::Scalar;
use vortex_datafusion::VortexScanBatch;

use super::dict_eval::{ChargedDictResult, CompactedDict, SharedDictEvalRegistry};
use super::german_str::{BorrowedDict, SharedBorrowedDictRegistry, StrArena};
use crate::resources::memory::TrackedReservation;

mod dictionary;
mod packing;
mod read;

pub(crate) use self::dictionary::{CachedStrDict, DecodedEntries, DictValuesCache};
pub(crate) use self::packing::{PackColMode, pack_fixed_col_into_u128};
pub(crate) use self::read::{
    col_is_valid_row, read_arrow_bytes, read_f64_col_row, read_i64_col_row, read_str_col_row,
    read_u64_col_row, resolve_arrow_dict_entry, resolve_f64_segment, resolve_i64_segment,
    resolve_str_segment, resolve_u64_segment, resolve_valid_segment, visit_dict_codes,
    visit_run_ends,
};
use self::read::{find_run_end_index, read_prim_code};

/// Dictionary code buffer for [`VortexColumn::Dict`]: either a lazy
/// FastLanes-encoded Vortex array (`BitPacked`/`FoR`/`Slice`) streamed in
/// 1,024-element L1 stack chunks with zero heap allocation, a native
/// run-end encoded (`RunEnd`) code array scanned run-by-run without dense
/// expansion, or an already canonicalized [`PrimitiveArray`].
#[derive(Clone)]
pub(crate) enum DictCodes {
    /// Raw FastLanes-packed (or sliced) Vortex integer codes array.
    Packed(VortexArrayRef),
    /// Native run-end encoded integer codes (`ends` + `values` decoded once per segment).
    RunEnd {
        /// Strictly increasing run end positions (`u8`/`u16`/`u32`/`u64`).
        ends: PrimitiveArray,
        /// Per-run dictionary code values.
        values: PrimitiveArray,
        /// Logical start offset embedded in the source `RunEndArray`.
        ree_offset: usize,
        /// Original `RunEnd` array handle for zero-copy `to_array_ref` and `same_source`.
        source: VortexArrayRef,
    },
    /// Materialized canonical [`PrimitiveArray`] codes.
    Primitive(PrimitiveArray),
    /// Dictionary codes bound to a query-admitted [`ChargedDictResult`] so
    /// evaluated dictionary values remain charged for the column's lifetime.
    Charged {
        /// Underlying dictionary codes.
        codes: Box<Self>,
        /// Shared charged result handle keeping dictionary values admitted.
        _charged: Arc<ChargedDictResult>,
    },
}

impl DictCodes {
    /// Wraps `self` with a query-admitted [`ChargedDictResult`] handle so the
    /// evaluated dictionary values remain charged until this column is dropped.
    pub(crate) fn with_charged(&self, charged: Arc<ChargedDictResult>) -> Self {
        Self::Charged {
            codes: Box::new(self.as_unwrapped().clone()),
            _charged: charged,
        }
    }

    /// Peels any [`Self::Charged`] wrapper to access the underlying code storage.
    #[inline]
    pub(crate) fn as_unwrapped(&self) -> &Self {
        match self {
            Self::Charged { codes, .. } => codes.as_unwrapped(),
            other => other,
        }
    }
    /// Returns `true` when `arr` (after peeling outer `Slice` wrappers) is a
    /// FastLanes `BitPacked` or `FoR` integer array eligible for zero-allocation
    /// streaming chunk unpack.
    fn is_streamable_packed(arr: &VortexArrayRef) -> bool {
        if !arr.dtype().is_primitive() {
            return false;
        }
        let mut cur = arr;
        while let Some(sliced) = cur.as_opt::<Slice>() {
            cur = sliced.child();
        }
        cur.as_opt::<BitPacked>().is_some() || cur.as_opt::<FoR>().is_some()
    }

    /// Returns `true` when `self` and `other` reference the exact same underlying
    /// dictionary code buffer (used by same-dict co-pre-aggregation).
    pub(crate) fn same_source(&self, other: &Self) -> bool {
        match (self.as_unwrapped(), other.as_unwrapped()) {
            (Self::Packed(a), Self::Packed(b)) => VortexArrayRef::ptr_eq(a, b),
            (Self::RunEnd { source: a, .. }, Self::RunEnd { source: b, .. }) => {
                VortexArrayRef::ptr_eq(a, b)
            }
            (Self::Primitive(a), Self::Primitive(b)) => {
                a.ptype() == b.ptype() && a.len() == b.len() && prim_data_ptr(a) == prim_data_ptr(b)
            }
            _ => false,
        }
    }

    /// Converts these dictionary codes to a [`VortexArrayRef`] (zero-copy).
    pub(crate) fn to_array_ref(&self) -> VortexArrayRef {
        match self.as_unwrapped() {
            Self::Packed(arr) => arr.clone(),
            Self::RunEnd { source, .. } => source.clone(),
            Self::Primitive(prim) => prim.clone().into_array(),
            Self::Charged { .. } => unreachable!("as_unwrapped peels Charged"),
        }
    }

    /// Reads one dictionary code at `idx` as `usize` (scalar fallback path).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if executing a 1-element packed slice fails.
    #[inline]
    pub(crate) fn read_at(&self, idx: usize, ctx: &mut ExecutionCtx) -> DataFusionResult<usize> {
        match self.as_unwrapped() {
            Self::Primitive(prim) => Ok(read_prim_code(prim, idx)),
            Self::RunEnd {
                ends,
                values,
                ree_offset,
                ..
            } => {
                let run_idx = find_run_end_index(ends, *ree_offset + idx);
                Ok(read_prim_code(values, run_idx))
            }
            Self::Packed(arr) => {
                let one = arr
                    .slice(idx..idx + 1)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
                    .execute::<PrimitiveArray>(ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                Ok(read_prim_code(&one, 0))
            }
            Self::Charged { .. } => unreachable!("as_unwrapped peels Charged"),
        }
    }
}

/// Returns the raw data pointer address of a [`PrimitiveArray`]'s backing buffer
/// for identity comparison across shared dictionary code arrays.
#[inline]
fn prim_data_ptr(arr: &PrimitiveArray) -> usize {
    match arr.ptype() {
        PType::U8 => arr.as_slice::<u8>().as_ptr() as usize,
        PType::U16 => arr.as_slice::<u16>().as_ptr() as usize,
        PType::U32 => arr.as_slice::<u32>().as_ptr() as usize,
        PType::U64 => arr.as_slice::<u64>().as_ptr() as usize,
        PType::I8 => arr.as_slice::<i8>().as_ptr() as usize,
        PType::I16 => arr.as_slice::<i16>().as_ptr() as usize,
        PType::I32 => arr.as_slice::<i32>().as_ptr() as usize,
        PType::I64 => arr.as_slice::<i64>().as_ptr() as usize,
        _ => 0,
    }
}

/// Unified representation of one non-chunked, non-sliced column segment.
pub(crate) enum VortexColumn {
    /// Canonical Vortex primitive array sliced by `(offset, len)`.
    Primitive {
        /// Backing primitive array.
        array: PrimitiveArray,
        /// Validity mask aligned with `array`.
        validity: Mask,
        /// Start row offset inside `array`.
        offset: usize,
        /// Segment row count.
        len: usize,
    },
    /// Lazy FastLanes-packed integer primitive column (`BitPacked` / `FoR`,
    /// optionally sliced) streamed in 1,024-element L1 stack chunks with zero
    /// heap allocation on key-packing and numeric-segment-resolution hot paths.
    PackedPrimitive {
        /// Underlying FastLanes-encoded primitive Vortex array.
        array: VortexArrayRef,
        /// Validity mask aligned with `array`.
        validity: Mask,
        /// Start row offset inside `array`.
        offset: usize,
        /// Segment row count.
        len: usize,
    },
    /// Native run-end encoded primitive column (`ends` + `values` kept compressed,
    /// bypassing `runend_decode_slice` dense materialization).
    RunEnd {
        /// Strictly increasing run end positions (`u8`/`u16`/`u32`/`u64`).
        ends: PrimitiveArray,
        /// Per-run primitive values.
        values: PrimitiveArray,
        /// Validity mask aligned with `values`.
        values_validity: Mask,
        /// Combined logical start offset (`ree.offset() + slice_offset`).
        offset: usize,
        /// Segment row count.
        len: usize,
        /// Original `RunEnd` array handle (for Arrow fallback when needed).
        source: VortexArrayRef,
        /// Slice offset relative to `source` (excluding `ree.offset()`).
        source_offset: usize,
    },
    /// Native Vortex dictionary array with `vortex.shared` (and temporal
    /// `vortex.ext`) peeled from `values`.
    Dict {
        /// Dictionary codes (either lazy FastLanes-packed or canonical primitive).
        codes: DictCodes,
        /// Validity mask of `codes`.
        codes_validity: Mask,
        /// Unwrapped dictionary values array (primitive or utf8/binary).
        values: VortexArrayRef,
        /// Optional deduplicated representation for low-cardinality GROUP BY
        /// key expressions (`unique_len * 2 <= values.len()`).
        compacted: Option<CompactedDict>,
        /// Start row offset inside `codes`.
        offset: usize,
        /// Segment row count.
        len: usize,
    },
    /// Constant Vortex column repeating one scalar `len` times.
    Constant {
        /// Constant scalar value (temporal extension already unwrapped).
        scalar: Scalar,
        /// Segment row count.
        len: usize,
    },
    /// Direct `OnPair`-encoded string column (with `vortex.shared` peeled) kept
    /// compressed for zero-decompression token hashing and equality.
    OnPair {
        /// Unwrapped `OnPair` array covering at least `offset..offset + len`.
        array: VortexArrayRef,
        /// Start row offset inside `array`.
        offset: usize,
        /// Segment row count.
        len: usize,
    },
    /// Arrow fallback array (from `VortexScanBatch::Arrow` or non-primitive/non-dict Vortex).
    ArrowFallback {
        /// Arrow array covering at least `offset..offset + len`.
        array: ArrowArrayRef,
        /// Start row offset inside `array`.
        offset: usize,
        /// Segment row count.
        len: usize,
    },
}

/// One peeled, common-refinement batch segment whose columns all share the same
/// row count `len` with zero nested `Chunked` or `Slice` wrappers.
pub(crate) struct DecodedSegment {
    /// Row count of this segment.
    pub(crate) len: usize,
    /// Projected columns aligned to the caller's requested column indices.
    pub(crate) columns: Vec<VortexColumn>,
}

/// Borrowed per-worker scratch handles passed to segment and row readers during
/// Phase 1 ingestion.
pub(crate) struct WorkerScratch<'a> {
    /// Worker-local decoded dictionary cache.
    pub(crate) dict_cache: &'a mut DictValuesCache,
    /// Shared zero-copy borrowed dictionary registry.
    pub(crate) shared_dicts: &'a SharedBorrowedDictRegistry,
    /// Optional query-scoped dictionary evaluation registry for reusing
    /// unpacked [`crate::storage::dictionary::onpair::CompressedOnPairDict`]s across workers.
    pub(crate) shared_eval: Option<&'a SharedDictEvalRegistry>,
    /// Worker-local cached snapshot of shared borrowed dictionaries (refreshed
    /// ONLY on `DictValuesCache` miss, never per segment or per row).
    pub(crate) local_dicts: &'a mut Vec<BorrowedDict>,
    /// Worker-local bump arena for non-dict strings `> 12 B`.
    pub(crate) arena: &'a mut StrArena,
    /// Fixed-seed AES-NI byte hasher.
    pub(crate) hasher: &'a LocalByteHasher,
    /// Vortex execution context.
    pub(crate) ctx: &'a mut ExecutionCtx,
}

impl WorkerScratch<'_> {
    /// Resolves `values_arr` directly through [`SharedBorrowedDictRegistry`]
    /// without allocating a per-entry `CachedStrDict::lazy` table or scanning
    /// for empty strings (ideal for single-pass dictionary flushes).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if Vortex decoding or memory reservation fails.
    pub(crate) fn resolve_str_dict_direct(
        &mut self,
        values_arr: &VortexArrayRef,
    ) -> DataFusionResult<(u32, BorrowedDict, Mask)> {
        if self.shared_dicts.allow_compressed()
            && let Some((dict_slot, comp)) = self
                .shared_dicts
                .get_or_try_build_compressed(values_arr, self.ctx)?
        {
            self.dict_cache.mark_saw_compressed();
            if (dict_slot as usize) >= self.local_dicts.len() {
                *self.local_dicts = self.shared_dicts.snapshot();
            }
            let validity = comp.validity().clone();
            return Ok((dict_slot, BorrowedDict::Compressed(comp), validity));
        }
        let (dict_slot, values) = self
            .shared_dicts
            .get_or_decode_varbinview(values_arr, self.ctx)?;
        if (dict_slot as usize) >= self.local_dicts.len() {
            *self.local_dicts = self.shared_dicts.snapshot();
        }
        let validity = values
            .as_ref()
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?
            .execute_mask(values.len(), self.ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        Ok((dict_slot, BorrowedDict::Decoded(values), validity))
    }

    /// Looks up or decodes a string dictionary, refreshing `self.local_dicts`
    /// ONLY when a new dictionary slot is registered.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if decoding or memory reservation fails.
    #[inline]
    pub(crate) fn get_or_decode_str(
        &mut self,
        values_arr: &VortexArrayRef,
    ) -> DataFusionResult<&mut CachedStrDict> {
        let (cached, was_hit) =
            self.dict_cache
                .get_or_decode_str(values_arr, self.shared_dicts, self.ctx)?;
        if !was_hit || (cached.dict_slot as usize) >= self.local_dicts.len() {
            *self.local_dicts = self.shared_dicts.snapshot();
        }
        Ok(cached)
    }

    /// Ensures `values_arr` is decoded in `dict_cache` and `local_dicts` is up
    /// to date, returning disjoint borrows of `(&mut CachedStrDict, &mut ExecutionCtx,
    /// &LocalByteHasher)` so streaming [`visit_dict_codes`] can unpack FastLanes
    /// codes while resolving dictionary strings in one pass.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if decoding or memory reservation fails.
    #[inline]
    pub(crate) fn get_or_decode_str_with_ctx(
        &mut self,
        values_arr: &VortexArrayRef,
    ) -> DataFusionResult<(&mut CachedStrDict, &mut ExecutionCtx, &LocalByteHasher)> {
        let (cached, was_hit) =
            self.dict_cache
                .get_or_decode_str(values_arr, self.shared_dicts, self.ctx)?;
        if !was_hit || (cached.dict_slot as usize) >= self.local_dicts.len() {
            *self.local_dicts = self.shared_dicts.snapshot();
        }
        Ok((cached, self.ctx, self.hasher))
    }
}

/// Unwraps any outer `vortex.shared` wrappers on `array`.
pub(crate) fn unwrap_shared(mut array: VortexArrayRef) -> VortexArrayRef {
    while let Some(shared) = array.as_opt::<Shared>() {
        array = shared.current_array_ref().clone();
    }
    array
}

/// Unwraps any temporal `vortex.ext` scalar wrapper (e.g., `Date32`, `Date64`,
/// `Timestamp`) to its underlying primitive storage scalar.
fn unwrap_ext_scalar(mut scalar: Scalar) -> Scalar {
    while let Some(ext) = scalar.as_extension_opt() {
        scalar = ext.to_storage_scalar();
    }
    scalar
}

/// Returns `true` when `arr` (after peeling outer `Slice` wrappers) is a
/// FastLanes `BitPacked` or `FoR` integer array eligible for zero-allocation
/// streaming chunk unpack via [`vortex::encodings::fastlanes::unpack_primitive_chunks`].
fn is_streamable_packed_int(arr: &VortexArrayRef) -> bool {
    let DType::Primitive(ptype, _) = arr.dtype() else {
        return false;
    };
    if !matches!(
        ptype,
        PType::I8
            | PType::I16
            | PType::I32
            | PType::I64
            | PType::U8
            | PType::U16
            | PType::U32
            | PType::U64
    ) {
        return false;
    }
    let mut cur = arr;
    while let Some(sliced) = cur.as_opt::<Slice>() {
        cur = sliced.child();
    }
    cur.as_opt::<BitPacked>().is_some() || cur.as_opt::<FoR>().is_some()
}

/// Unwraps a primitive-backed `vortex.ext` array (e.g., `vortex.date` or
/// `vortex.timestamp`) to its primitive storage array when possible.
pub(crate) fn unwrap_prim_extension(mut array: VortexArrayRef) -> VortexArrayRef {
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

/// Slices a [`Validity`] to `start..start + len` without allocating for
/// `NonNullable`, `AllValid`, or `AllInvalid`.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if Vortex validity slicing fails.
pub(crate) fn slice_validity(
    validity: &Validity,
    start: usize,
    len: usize,
) -> DataFusionResult<Validity> {
    match validity {
        Validity::NonNullable => Ok(Validity::NonNullable),
        Validity::AllValid => Ok(Validity::AllValid),
        Validity::AllInvalid => Ok(Validity::AllInvalid),
        Validity::Array(_) => validity
            .slice(start..start + len)
            .map_err(|e| DataFusionError::External(Box::new(e))),
    }
}

/// Peels a [`VortexScanBatch`] once at ingestion into common-refinement
/// [`DecodedSegment`]s containing only the columns in `needed_cols`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if Vortex array execution or Arrow conversion fails.
pub(crate) fn peel_scan_batch(
    batch: VortexScanBatch,
    needed_cols: &[usize],
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Vec<DecodedSegment>> {
    peel_scan_batch_inner(batch, needed_cols, None, ctx)
}

/// Governed [`peel_scan_batch`]: charges `admit` for the segment metadata
/// once an outer slice's segment boundaries are known, and for each
/// column's decode bound ([`vortex_column_decode_bound`]) before that column
/// is built, so a refusal leaves only the charges of the work already done.
/// Every charge stays held on return; the caller keeps `admit` alive until
/// the returned segments drop.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] when `admit` refuses a
/// charge, and a [`DataFusionError`] if Vortex array execution or Arrow
/// conversion fails.
pub(crate) fn peel_scan_batch_admitted(
    batch: VortexScanBatch,
    needed_cols: &[usize],
    admit: &mut TrackedReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Vec<DecodedSegment>> {
    peel_scan_batch_inner(batch, needed_cols, Some(admit), ctx)
}

/// Upper bound of the bytes [`build_vortex_column`] allocates for any window
/// of `arr`, computed without decoding. Constants and `OnPair` columns stay
/// compressed and streamable packed codes or integers stay packed; every
/// other decode is not windowed, so canonicalized dictionary codes, run-end
/// ends and values, and primitive storage cost their whole array's canonical
/// width plus validity (nothing when already canonical), each validity mask
/// a bitmap of its decoded array, and the Arrow fallback 16-byte views plus
/// validity over the whole array.
pub(crate) fn vortex_column_decode_bound(arr: &VortexArrayRef) -> usize {
    let bitmap = |a: &VortexArrayRef| a.len().div_ceil(8);
    let canonical = |a: &VortexArrayRef| {
        if a.as_opt::<vortex::array::arrays::Primitive>().is_some() {
            return 0;
        }
        let width = match a.dtype() {
            DType::Primitive(ptype, _) => ptype.byte_width(),
            _ => 16,
        };
        a.len().saturating_mul(width).saturating_add(bitmap(a))
    };
    if arr.as_opt::<Constant>().is_some() {
        return 0;
    }
    if let Some(dict) = arr.as_opt::<Dict>() {
        let vals = unwrap_prim_extension(unwrap_shared(dict.values().clone()));
        if vals.dtype().is_primitive() || matches!(vals.dtype(), DType::Utf8(_) | DType::Binary(_))
        {
            let codes = dict.codes();
            let decoded = if DictCodes::is_streamable_packed(codes) {
                0
            } else if let Some(ree) = codes.as_opt::<RunEnd>()
                && ree.values().dtype().is_primitive()
            {
                canonical(ree.ends()).saturating_add(canonical(ree.values()))
            } else {
                canonical(codes)
            };
            return decoded.saturating_add(bitmap(codes));
        }
    }
    let mut unwrapped = unwrap_shared(arr.clone());
    while let Some(sliced) = unwrapped.as_opt::<Slice>() {
        unwrapped = unwrap_shared(sliced.child().clone());
    }
    if unwrapped.as_opt::<vortex_onpair::OnPair>().is_some() {
        return 0;
    }
    let storage = unwrap_prim_extension(unwrapped);
    if let Some(ree) = storage.as_opt::<RunEnd>()
        && ree.values().dtype().is_primitive()
    {
        return canonical(ree.ends())
            .saturating_add(canonical(ree.values()))
            .saturating_add(bitmap(ree.values()));
    }
    if storage.dtype().is_primitive() {
        let decoded = if is_streamable_packed_int(&storage) {
            0
        } else {
            canonical(&storage)
        };
        return decoded.saturating_add(bitmap(&storage));
    }
    arr.len().saturating_mul(16).saturating_add(bitmap(arr))
}

/// Body of [`peel_scan_batch`] and [`peel_scan_batch_admitted`]; charges
/// `admit` when present.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] when `admit` refuses a
/// charge, and a [`DataFusionError`] if Vortex array execution or Arrow
/// conversion fails.
fn peel_scan_batch_inner(
    batch: VortexScanBatch,
    needed_cols: &[usize],
    mut admit: Option<&mut TrackedReservation>,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Vec<DecodedSegment>> {
    let mut charge = |bytes: usize| match admit.as_deref_mut() {
        Some(res) => res.try_grow(bytes),
        None => Ok(()),
    };
    let segment_bytes =
        size_of::<(usize, usize, DecodedSegment)>() + needed_cols.len() * size_of::<VortexColumn>();
    match batch {
        VortexScanBatch::Arrow(rb) => {
            let len = rb.num_rows();
            if len == 0 {
                return Ok(Vec::new());
            }
            charge(segment_bytes)?;
            let columns = needed_cols
                .iter()
                .map(|&col_idx| VortexColumn::ArrowFallback {
                    array: Arc::clone(rb.column(col_idx)),
                    offset: 0,
                    len,
                })
                .collect();
            Ok(vec![DecodedSegment { len, columns }])
        }
        VortexScanBatch::Vortex(chunk) => {
            if chunk.is_empty() {
                return Ok(Vec::new());
            }
            let mut outer_slices = Vec::new();
            peel_chunked_and_slice(&chunk, 0, chunk.len(), 0, &mut outer_slices);

            let mut segments = Vec::with_capacity(outer_slices.len());
            for (leaf, base_off, base_len, _) in outer_slices {
                if base_len == 0 {
                    continue;
                }
                let struct_arr = leaf
                    .execute::<StructArray>(ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;

                if needed_cols.is_empty() {
                    segments.push(DecodedSegment {
                        len: base_len,
                        columns: Vec::new(),
                    });
                    continue;
                }

                let mut col_runs: Vec<Vec<(VortexArrayRef, usize, usize, usize)>> =
                    Vec::with_capacity(needed_cols.len());
                for &col_idx in needed_cols {
                    let mut runs = Vec::new();
                    peel_chunked_and_slice(
                        struct_arr.unmasked_field(col_idx),
                        base_off,
                        base_len,
                        0,
                        &mut runs,
                    );
                    col_runs.push(runs);
                }

                let mut boundaries = Vec::with_capacity(8);
                boundaries.push(0usize);
                boundaries.push(base_len);
                for runs in &col_runs {
                    let mut pos = 0usize;
                    for &(_, _, rlen, _) in runs {
                        pos += rlen;
                        boundaries.push(pos);
                    }
                }
                boundaries.sort_unstable();
                boundaries.dedup();
                charge(boundaries.len().saturating_mul(segment_bytes))?;

                let mut cursors: Vec<(usize, usize)> = vec![(0, 0); needed_cols.len()];
                for win in boundaries.windows(2) {
                    let seg_len = win[1] - win[0];
                    if seg_len == 0 {
                        continue;
                    }
                    let mut seg_cols = Vec::with_capacity(needed_cols.len());
                    for (ci, runs) in col_runs.iter().enumerate() {
                        let (run_idx, run_consumed) = &mut cursors[ci];
                        let (arr_ref, run_off, run_len, _) = &runs[*run_idx];
                        charge(vortex_column_decode_bound(arr_ref))?;
                        let col =
                            build_vortex_column(arr_ref, *run_off + *run_consumed, seg_len, ctx)?;
                        seg_cols.push(col);
                        *run_consumed += seg_len;
                        if *run_consumed == *run_len {
                            *run_idx += 1;
                            *run_consumed = 0;
                        }
                    }
                    segments.push(DecodedSegment {
                        len: seg_len,
                        columns: seg_cols,
                    });
                }
            }
            Ok(segments)
        }
    }
}

/// Recursively peels `vortex.shared`, `vortex.chunked`, and `vortex.slice`
/// wrappers over window `offset..offset + len` into
/// `(leaf_array, leaf_offset, span_len, local_start)` tuples without calling
/// `VortexArray::slice()` or allocating intermediate vectors.
pub(crate) fn peel_chunked_and_slice(
    arr: &VortexArrayRef,
    offset: usize,
    len: usize,
    local_start: usize,
    out: &mut Vec<(VortexArrayRef, usize, usize, usize)>,
) {
    let Ok(()) = visit_chunked_and_slice::<std::convert::Infallible>(
        arr,
        offset,
        len,
        local_start,
        &mut |leaf, offset, len, local_start| {
            out.push((leaf.clone(), offset, len, local_start));
            Ok(())
        },
    );
}

/// Visits, in order and without allocating, each
/// `(leaf_array, leaf_offset, span_len, local_start)` window that
/// [`peel_chunked_and_slice`] collects, stopping at the first error `visit`
/// returns.
///
/// # Errors
///
/// Returns the first error of `visit`.
pub(crate) fn visit_chunked_and_slice<E>(
    arr: &VortexArrayRef,
    offset: usize,
    len: usize,
    local_start: usize,
    visit: &mut impl FnMut(&VortexArrayRef, usize, usize, usize) -> Result<(), E>,
) -> Result<(), E> {
    if len == 0 {
        return Ok(());
    }
    if let Some(shared) = arr.as_opt::<Shared>() {
        return visit_chunked_and_slice(
            shared.current_array_ref(),
            offset,
            len,
            local_start,
            visit,
        );
    }
    if let Some(sliced) = arr.as_opt::<Slice>() {
        let range = sliced.slice_range();
        return visit_chunked_and_slice(
            sliced.child(),
            range.start + offset,
            len,
            local_start,
            visit,
        );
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
            visit_chunked_and_slice(chunk, skip, take, cur_local, visit)?;
            skip = 0;
            remaining -= take;
            cur_local += take;
            if remaining == 0 {
                break;
            }
        }
        return Ok(());
    }
    visit(arr, offset, len, local_start)
}

/// Converts one peeled Vortex leaf array window `(offset, len)` into a [`VortexColumn`].
///
/// # Errors
///
/// Returns a [`DataFusionError`] if validity mask execution, code execution,
/// or Arrow fallback conversion fails.
fn build_vortex_column(
    arr: &VortexArrayRef,
    offset: usize,
    len: usize,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<VortexColumn> {
    if let Some(constant) = arr.as_opt::<Constant>() {
        return Ok(VortexColumn::Constant {
            scalar: unwrap_ext_scalar(constant.scalar().clone()),
            len,
        });
    }
    if let Some(col) = try_build_dict_column(arr, offset, len, ctx)? {
        return Ok(col);
    }
    let mut unwrapped_arr = unwrap_shared(arr.clone());
    let mut unwrapped_off = offset;
    while let Some(sliced) = unwrapped_arr.as_opt::<Slice>() {
        unwrapped_off += sliced.slice_range().start;
        unwrapped_arr = unwrap_shared(sliced.child().clone());
    }
    if unwrapped_arr.as_opt::<vortex_onpair::OnPair>().is_some() {
        return Ok(VortexColumn::OnPair {
            array: unwrapped_arr,
            offset: unwrapped_off,
            len,
        });
    }
    let storage = unwrap_prim_extension(unwrapped_arr);
    if let Some(col) = try_build_run_end_column(&storage, unwrapped_off, len, ctx)? {
        return Ok(col);
    }
    if storage.dtype().is_primitive() {
        return build_primitive_column(storage, unwrapped_off, len, ctx);
    }
    let arrow_arr = arr
        .clone()
        .execute_arrow(None, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    Ok(VortexColumn::ArrowFallback {
        array: arrow_arr,
        offset,
        len,
    })
}

/// Converts a native Vortex `Dict` leaf into [`VortexColumn::Dict`] when its
/// values are primitive or utf8/binary.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if code or validity mask execution fails.
fn try_build_dict_column(
    arr: &VortexArrayRef,
    offset: usize,
    len: usize,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<VortexColumn>> {
    let Some(dict) = arr.as_opt::<Dict>() else {
        return Ok(None);
    };
    let unwrapped_vals = unwrap_prim_extension(unwrap_shared(dict.values().clone()));
    // Only keep native Dict for primitive or utf8/binary values; Dict over
    // Bool/Decimal/Struct falls back cleanly to Arrow.
    if !(unwrapped_vals.dtype().is_primitive()
        || matches!(unwrapped_vals.dtype(), DType::Utf8(_) | DType::Binary(_)))
    {
        return Ok(None);
    }
    let raw_codes = dict.codes();
    let codes_validity = raw_codes
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(raw_codes.len(), ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let codes = if DictCodes::is_streamable_packed(raw_codes) {
        DictCodes::Packed(raw_codes.clone())
    } else if let Some(ree) = raw_codes.as_opt::<RunEnd>()
        && ree.values().dtype().is_primitive()
    {
        let ends = ree
            .ends()
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let values = ree
            .values()
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        DictCodes::RunEnd {
            ends,
            values,
            ree_offset: ree.offset(),
            source: raw_codes.clone(),
        }
    } else {
        let prim = raw_codes
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        DictCodes::Primitive(prim)
    };
    Ok(Some(VortexColumn::Dict {
        codes,
        codes_validity,
        values: unwrapped_vals,
        compacted: None,
        offset,
        len,
    }))
}

/// Converts a primitive-valued Vortex `RunEnd` leaf into [`VortexColumn::RunEnd`].
///
/// # Errors
///
/// Returns a [`DataFusionError`] if ends, values, or validity execution fails.
fn try_build_run_end_column(
    storage: &VortexArrayRef,
    unwrapped_off: usize,
    len: usize,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<VortexColumn>> {
    let Some(ree) = storage.as_opt::<RunEnd>() else {
        return Ok(None);
    };
    if !ree.values().dtype().is_primitive() {
        return Ok(None);
    }
    let ends = ree
        .ends()
        .clone()
        .execute::<PrimitiveArray>(ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let values = ree
        .values()
        .clone()
        .execute::<PrimitiveArray>(ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let values_validity = values
        .as_ref()
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(values.len(), ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    Ok(Some(VortexColumn::RunEnd {
        ends,
        values,
        values_validity,
        offset: ree.offset() + unwrapped_off,
        len,
        source: storage.clone(),
        source_offset: unwrapped_off,
    }))
}

/// Converts a primitive Vortex leaf into either [`VortexColumn::PackedPrimitive`]
/// or [`VortexColumn::Primitive`].
///
/// # Errors
///
/// Returns a [`DataFusionError`] if array or validity mask execution fails.
fn build_primitive_column(
    storage: VortexArrayRef,
    unwrapped_off: usize,
    len: usize,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<VortexColumn> {
    if is_streamable_packed_int(&storage) {
        let validity = storage
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?
            .execute_mask(storage.len(), ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        return Ok(VortexColumn::PackedPrimitive {
            array: storage,
            validity,
            offset: unwrapped_off,
            len,
        });
    }
    let prim = storage
        .execute::<PrimitiveArray>(ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let validity = prim
        .as_ref()
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(prim.len(), ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    Ok(VortexColumn::Primitive {
        array: prim,
        validity,
        offset: unwrapped_off,
        len,
    })
}

#[cfg(test)]
mod tests {
    use vortex::array::arrays::{ChunkedArray, PrimitiveArray, SliceArray};
    use vortex::array::validity::Validity;
    use vortex::array::{IntoArray as _, VortexSessionExecute as _};
    use vortex::layout::arrays::shared::Shared;
    use vortex::session::VortexSession;

    use super::{peel_chunked_and_slice, slice_validity, unwrap_shared};

    /// Two four-row struct chunks of one `i64` column, sliced to rows `2..7`,
    /// peel into one segment per chunk; the admitted peel charges two
    /// segments' metadata per chunk plus each chunk column's validity bound,
    /// holds the charge on return, and a pool one byte short refuses it.
    ///
    /// # Panics
    ///
    /// Panics if fixture construction fails or an assertion does not hold.
    #[test]
    fn admitted_peel_charges_sliced_chunks_and_refuses_short_pool() {
        use std::sync::Arc;

        use datafusion::error::DataFusionError;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use vortex::array::arrays::StructArray;
        use vortex::dtype::FieldNames;
        use vortex_datafusion::VortexScanBatch;

        use super::{DecodedSegment, VortexColumn, peel_scan_batch_admitted};
        use crate::resources::memory::TrackedReservation;

        let chunk = |base: i64| {
            let col = PrimitiveArray::from_iter((base..base + 4).collect::<Vec<_>>()).into_array();
            StructArray::try_new(FieldNames::from(["a"]), vec![col], 4, Validity::NonNullable)
                .expect("struct")
                .into_array()
        };
        let dtype = chunk(0).dtype().clone();
        let chunked = ChunkedArray::try_new(vec![chunk(0), chunk(4)], dtype)
            .expect("chunked")
            .into_array();
        let batch = || VortexScanBatch::Vortex(SliceArray::new(chunked.clone(), 2..7).into_array());
        let segment = size_of::<(usize, usize, DecodedSegment)>() + size_of::<VortexColumn>();
        let charge = 2 * (2 * segment + 1);
        let mut ctx = VortexSession::empty().create_execution_ctx();

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(charge));
        let mut res = TrackedReservation::new("peel", &pool);
        let segs = peel_scan_batch_admitted(batch(), &[0], &mut res, &mut ctx).expect("peel");
        assert_eq!(segs.iter().map(|s| s.len).collect::<Vec<_>>(), [2, 3]);
        assert_eq!(res.reserved(), charge);
        drop((segs, res));
        assert_eq!(pool.reserved(), 0);

        let short: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(charge - 1));
        let mut res = TrackedReservation::new("peel", &short);
        let err = peel_scan_batch_admitted(batch(), &[0], &mut res, &mut ctx);
        assert!(matches!(err, Err(DataFusionError::ResourcesExhausted(_))));
        drop(res);
        assert_eq!(short.reserved(), 0);
    }

    #[test]
    fn unwrap_shared_peels_nested_wrappers() {
        let base = PrimitiveArray::from_iter([10_i32, 20, 30]).into_array();
        let once = Shared::new(base).into_array();
        let twice = Shared::new(once).into_array();

        let unwrapped = unwrap_shared(twice);
        assert!(unwrapped.as_opt::<Shared>().is_none());
        assert_eq!(unwrapped.len(), 3);
    }

    #[test]
    fn peel_chunked_and_slice_preserves_offsets_and_local_starts() {
        let c0 = PrimitiveArray::from_iter([0_i32, 1, 2, 3]).into_array();
        let c1 = Shared::new(PrimitiveArray::from_iter([4_i32, 5, 6]).into_array()).into_array();
        let c2 = PrimitiveArray::from_iter([7_i32, 8, 9, 10]).into_array();
        let chunked = ChunkedArray::try_new(
            vec![c0, c1, c2],
            vortex::dtype::DType::Primitive(
                vortex::dtype::PType::I32,
                vortex::dtype::Nullability::NonNullable,
            ),
        )
        .expect("chunked")
        .into_array();
        let sliced = SliceArray::new(chunked, 2..9).into_array();
        let wrapped = Shared::new(sliced).into_array();

        let mut spans = Vec::new();
        // Window [1..6) of the sliced array corresponds to [3..8) of the chunked array:
        // c0[3..4) (len 1, local 10), c1[0..3) (len 3, local 11), c2[0..1) (len 1, local 14).
        peel_chunked_and_slice(&wrapped, 1, 5, 10, &mut spans);
        assert_eq!(spans.len(), 3);
        assert_eq!((spans[0].1, spans[0].2, spans[0].3), (3, 1, 10));
        assert_eq!((spans[1].1, spans[1].2, spans[1].3), (0, 3, 11));
        assert_eq!((spans[2].1, spans[2].2, spans[2].3), (0, 1, 14));
        assert!(spans[1].0.as_opt::<Shared>().is_none());

        // Zero-length window appends nothing and preserves existing buffer contents.
        peel_chunked_and_slice(&wrapped, 0, 0, 0, &mut spans);
        assert_eq!(spans.len(), 3);
    }

    #[test]
    fn slice_validity_handles_fast_and_bitmap_variants() {
        assert!(matches!(
            slice_validity(&Validity::NonNullable, 1, 2).expect("non-nullable"),
            Validity::NonNullable
        ));
        assert!(matches!(
            slice_validity(&Validity::AllValid, 1, 2).expect("all-valid"),
            Validity::AllValid
        ));
        assert!(matches!(
            slice_validity(&Validity::AllInvalid, 1, 2).expect("all-invalid"),
            Validity::AllInvalid
        ));

        let bitmap = Validity::from_iter([true, false, true, true, false]);
        let sliced = slice_validity(&bitmap, 1, 3).expect("bitmap slice");
        let session = VortexSession::empty();
        let mut ctx = session.create_execution_ctx();
        let mask = sliced.execute_mask(3, &mut ctx).expect("mask");
        assert!(!mask.value(0));
        assert!(mask.value(1));
        assert!(mask.value(2));
    }
}
