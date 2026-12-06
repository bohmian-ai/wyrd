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

use arrow::array::{
    ArrayRef as ArrowArrayRef, BooleanArray, Date32Array, Date64Array, Float32Array, Float64Array,
    Int8Array, Int16Array, Int32Array, Int64Array, LargeBinaryArray, LargeStringArray, StringArray,
    StringViewArray, TimestampMicrosecondArray, TimestampMillisecondArray,
    TimestampNanosecondArray, TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array,
    UInt64Array,
};
use arrow::datatypes::DataType;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use vortex::array::arrays::chunked::ChunkedArrayExt as _;
use vortex::array::arrays::dict::DictArraySlotsExt as _;
use vortex::array::arrays::extension::ExtensionArrayExt as _;
use vortex::array::arrays::runend::{RunEndArrayExt as _, RunEndArraySlotsExt as _};
use vortex::array::arrays::slice::SliceArraySlotsExt as _;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::{
    Chunked, Constant, Dict, Extension, PrimitiveArray, RunEnd, Slice, StructArray, VarBinViewArray,
};
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx, IntoArray as _};
use vortex::arrow::ExecuteArrowExt as _;
use vortex::dtype::{DType, PType};
use vortex::encodings::fastlanes::{BitPacked, FL_CHUNK_SIZE, FoR, unpack_primitive_chunks};
use vortex::layout::arrays::shared::{Shared, SharedArrayExt as _};
use vortex::mask::Mask;
use vortex::scalar::Scalar;
use vortex_datafusion::VortexScanBatch;

use super::german_str::{
    BorrowedDict, CompressedOnPairDict, GermanStr, SharedBorrowedDictRegistry, StrArena,
    hash_opt_bytes, varbinview_allocated_bytes, varbinview_bytes_at,
};

/// Maximum number of decoded dictionaries retained in a worker's MRU cache.
const DICT_CACHE_CAPACITY: usize = 16;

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
}

impl DictCodes {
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
        match (self, other) {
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
        match self {
            Self::Packed(arr) => arr.clone(),
            Self::RunEnd { source, .. } => source.clone(),
            Self::Primitive(prim) => prim.clone().into_array(),
        }
    }

    /// Reads one dictionary code at `idx` as `usize` (scalar fallback path).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if executing a 1-element packed slice fails.
    #[inline]
    pub(crate) fn read_at(&self, idx: usize, ctx: &mut ExecutionCtx) -> DataFusionResult<usize> {
        match self {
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
                .get_or_try_register_compressed(values_arr, || {
                    CompressedOnPairDict::try_new(values_arr, self.ctx)
                })?
        {
            self.dict_cache.mark_saw_compressed();
            if (dict_slot as usize) >= self.local_dicts.len() {
                *self.local_dicts = self.shared_dicts.snapshot();
            }
            let validity = comp.validity().clone();
            return Ok((dict_slot, BorrowedDict::Compressed(comp), validity));
        }
        let (dict_slot, values) = self.shared_dicts.get_or_register_decoded(values_arr, || {
            let decoded = Arc::new(
                values_arr
                    .clone()
                    .execute::<VarBinViewArray>(self.ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?,
            );
            let validity = decoded
                .as_ref()
                .validity()
                .map_err(|e| DataFusionError::External(Box::new(e)))?
                .execute_mask(decoded.len(), self.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let decoded_bytes = varbinview_allocated_bytes(&decoded, &validity);
            Ok((decoded, decoded_bytes))
        })?;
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

/// Unwraps a primitive-backed `vortex.ext` array (e.g., `vortex.date` or
/// `vortex.timestamp`) to its primitive storage array when possible.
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
    match batch {
        VortexScanBatch::Arrow(rb) => {
            let len = rb.num_rows();
            if len == 0 {
                return Ok(Vec::new());
            }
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
            peel_chunked_and_slice(&chunk, 0, chunk.len(), &mut outer_slices);

            let mut segments = Vec::with_capacity(outer_slices.len());
            for (leaf, base_off, base_len) in outer_slices {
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

                let mut col_runs: Vec<Vec<(VortexArrayRef, usize, usize)>> =
                    Vec::with_capacity(needed_cols.len());
                for &col_idx in needed_cols {
                    let mut runs = Vec::new();
                    peel_chunked_and_slice(
                        struct_arr.unmasked_field(col_idx),
                        base_off,
                        base_len,
                        &mut runs,
                    );
                    col_runs.push(runs);
                }

                let mut boundaries = Vec::with_capacity(8);
                boundaries.push(0usize);
                boundaries.push(base_len);
                for runs in &col_runs {
                    let mut pos = 0usize;
                    for &(_, _, rlen) in runs {
                        pos += rlen;
                        boundaries.push(pos);
                    }
                }
                boundaries.sort_unstable();
                boundaries.dedup();

                let mut cursors: Vec<(usize, usize)> = vec![(0, 0); needed_cols.len()];
                for win in boundaries.windows(2) {
                    let seg_len = win[1] - win[0];
                    if seg_len == 0 {
                        continue;
                    }
                    let mut seg_cols = Vec::with_capacity(needed_cols.len());
                    for (ci, runs) in col_runs.iter().enumerate() {
                        let (run_idx, run_consumed) = &mut cursors[ci];
                        let (arr_ref, run_off, run_len) = &runs[*run_idx];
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

/// Recursively peels `vortex.chunked` and `vortex.slice` wrappers over window
/// `[offset..offset + len]` without ever calling `VortexArray::slice()`.
fn peel_chunked_and_slice(
    arr: &VortexArrayRef,
    offset: usize,
    len: usize,
    out: &mut Vec<(VortexArrayRef, usize, usize)>,
) {
    if len == 0 {
        return;
    }
    if let Some(sliced) = arr.as_opt::<Slice>() {
        let range = sliced.slice_range();
        peel_chunked_and_slice(sliced.child(), range.start + offset, len, out);
        return;
    }
    if let Some(chunked) = arr.as_opt::<Chunked>() {
        let mut remaining = len;
        let mut skip = offset;
        for chunk in chunked.iter_chunks() {
            let clen = chunk.len();
            if skip >= clen {
                skip -= clen;
                continue;
            }
            let take = remaining.min(clen - skip);
            peel_chunked_and_slice(chunk, skip, take, out);
            skip = 0;
            remaining -= take;
            if remaining == 0 {
                break;
            }
        }
        return;
    }
    out.push((arr.clone(), offset, len));
}

/// Converts one peeled Vortex leaf array window `(offset, len)` into a [`VortexColumn`].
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
    if let Some(dict) = arr.as_opt::<Dict>() {
        let unwrapped_vals = unwrap_prim_extension(unwrap_shared(dict.values().clone()));
        // Only keep native Dict for primitive or utf8/binary values; Dict over
        // Bool/Decimal/Struct falls back cleanly to Arrow.
        if unwrapped_vals.dtype().is_primitive()
            || matches!(unwrapped_vals.dtype(), DType::Utf8(_) | DType::Binary(_))
        {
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
            return Ok(VortexColumn::Dict {
                codes,
                codes_validity,
                values: unwrapped_vals,
                offset,
                len,
            });
        }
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
    if let Some(ree) = storage.as_opt::<RunEnd>()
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
        let values_validity = values
            .as_ref()
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?
            .execute_mask(values.len(), ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        return Ok(VortexColumn::RunEnd {
            ends,
            values,
            values_validity,
            offset: ree.offset() + unwrapped_off,
            len,
            source: storage,
            source_offset: unwrapped_off,
        });
    }
    if storage.dtype().is_primitive() {
        let prim = storage
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let validity = prim
            .as_ref()
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?
            .execute_mask(prim.len(), ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        return Ok(VortexColumn::Primitive {
            array: prim,
            validity,
            offset: unwrapped_off,
            len,
        });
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

/// Lazily resolved `(GermanStr, hash)` entry for one dictionary value index.
#[derive(Clone, Copy)]
struct ResolvedDictStr {
    gstr: GermanStr,
    hash: u64,
    gstr_resolved: bool,
    hash_resolved: bool,
}

impl Default for ResolvedDictStr {
    fn default() -> Self {
        Self {
            gstr: GermanStr::NULL,
            hash: 0,
            gstr_resolved: false,
            hash_resolved: false,
        }
    }
}

/// Precomputed location of non-null empty string `""` entries in a
/// [`CachedStrDict`], computed once per dictionary on cache miss so hot
/// `FixedPlusStr` loops reduce `is_empty_str_code(code)` to a single register
/// compare (`code == empty_code`).
pub(crate) enum EmptyStrCode {
    /// No entry in this dictionary is `""`.
    None,
    /// Exactly one entry (`code`) is `""` (common case).
    Single(usize),
    /// Multiple entries are `""` (`1` = empty string, `0` = otherwise).
    Multi(Vec<u8>),
}

impl EmptyStrCode {
    /// Scans `0..len` once using `is_empty(idx)` to classify empty-string codes.
    fn scan(len: usize, is_empty: impl Fn(usize) -> bool) -> Self {
        let mut first: Option<usize> = None;
        let mut multi: Option<Vec<u8>> = None;
        for i in 0..len {
            if is_empty(i) {
                if let Some(m) = multi.as_mut() {
                    m[i] = 1;
                } else if let Some(prev) = first {
                    let mut m = vec![0u8; len];
                    m[prev] = 1;
                    m[i] = 1;
                    multi = Some(m);
                } else {
                    first = Some(i);
                }
            }
        }
        if let Some(m) = multi {
            Self::Multi(m)
        } else if let Some(c) = first {
            Self::Single(c)
        } else {
            Self::None
        }
    }

    /// Returns heap bytes owned by this classifier.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::Multi(v) => v.capacity(),
            Self::None | Self::Single(_) => 0,
        }
    }

    /// Returns `true` when `idx` is a non-null empty string `""`.
    #[inline]
    fn contains(&self, idx: usize) -> bool {
        match self {
            Self::None => false,
            Self::Single(c) => idx == *c,
            Self::Multi(v) => v[idx] != 0,
        }
    }

    /// Returns `Some(empty_code)` when `is_empty(code)` reduces to a single
    /// register compare `code == empty_code` (`usize::MAX` when no empty entry
    /// exists), or `None` when multiple entries are `""`.
    #[inline]
    pub(crate) const fn fast_single_code(&self) -> Option<usize> {
        match self {
            Self::None => Some(usize::MAX),
            Self::Single(c) => Some(*c),
            Self::Multi(_) => None,
        }
    }
}

/// Cached string dictionary values (either decoded [`VarBinViewArray`] or
/// compressed [`CompressedOnPairDict`]) and lazy per-code [`GermanStr`]
/// metadata for one unwrapped dictionary values array.
pub(crate) struct CachedStrDict {
    /// Underlying unwrapped dictionary values array (keyed by `ptr_eq`).
    pub(crate) source_values: VortexArrayRef,
    /// Shared borrowed dictionary (decoded `VarBinViewArray` or compressed `OnPair`).
    pub(crate) dict: BorrowedDict,
    /// Validity mask of `dict`.
    pub(crate) validity: Mask,
    /// Slot index inside [`SharedBorrowedDictRegistry`].
    pub(crate) dict_slot: u32,
    /// Precomputed empty-string `""` code classifier.
    empty_str_code: EmptyStrCode,
    /// Lazily populated per-code `(GermanStr, hash)` table.
    lazy: Vec<ResolvedDictStr>,
}

impl CachedStrDict {
    /// Returns heap bytes owned by this worker's lazy resolution table and
    /// empty-string classifier.
    pub(crate) fn worker_allocated_bytes(&self) -> usize {
        self.lazy
            .capacity()
            .saturating_mul(size_of::<ResolvedDictStr>())
            .saturating_add(self.empty_str_code.allocated_bytes())
    }

    /// Resolves dictionary value `idx` lazily to `(GermanStr, hash)`.
    #[inline]
    pub(crate) fn resolve(&mut self, idx: usize, hasher: &LocalByteHasher) -> (GermanStr, u64) {
        let entry = &mut self.lazy[idx];
        if !entry.hash_resolved {
            if self.validity.value(idx) {
                let idx_u32 = u32::try_from(idx).expect("dictionary index fits in u32");
                match &self.dict {
                    BorrowedDict::Decoded(values) => {
                        let bytes = varbinview_bytes_at(values, idx);
                        if !entry.gstr_resolved {
                            entry.gstr = GermanStr::from_dict_entry(bytes, self.dict_slot, idx_u32);
                            entry.gstr_resolved = true;
                        }
                        entry.hash = hash_opt_bytes(hasher, Some(bytes));
                    }
                    BorrowedDict::Compressed(comp) => {
                        let token_bytes = comp.token_bytes_at(idx);
                        if !entry.gstr_resolved {
                            entry.gstr = GermanStr::from_compressed_dict_entry(
                                token_bytes,
                                self.dict_slot,
                                idx_u32,
                            );
                            entry.gstr_resolved = true;
                        }
                        entry.hash = hash_opt_bytes(hasher, Some(token_bytes));
                    }
                }
            } else {
                entry.gstr = GermanStr::NULL;
                entry.hash = hash_opt_bytes(hasher, None);
                entry.gstr_resolved = true;
            }
            entry.hash_resolved = true;
        }
        (entry.gstr, entry.hash)
    }

    /// Returns the number of entries in this dictionary.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.lazy.len()
    }

    /// Returns whether dictionary entry `idx` is non-null.
    #[inline]
    pub(crate) fn is_valid(&self, idx: usize) -> bool {
        self.validity.value(idx)
    }

    /// Returns `true` when dictionary entry `idx` is a non-null empty string `""`.
    #[inline]
    pub(crate) fn is_empty_str_code(&self, idx: usize) -> bool {
        self.empty_str_code.contains(idx)
    }

    /// Returns `Some(empty_code)` when `is_empty_str_code(code)` reduces to a
    /// single register compare `code == empty_code`, or `None` when multiple
    /// entries in this dictionary are `""`.
    #[inline]
    pub(crate) const fn fast_empty_str_code(&self) -> Option<usize> {
        self.empty_str_code.fast_single_code()
    }
}

/// Cached decoded primitive dictionary values for one unwrapped dictionary array.
pub(crate) struct CachedPrimDict {
    /// Underlying unwrapped dictionary values array (keyed by `ptr_eq`).
    pub(crate) source_values: VortexArrayRef,
    /// Decoded primitive values array.
    pub(crate) values: PrimitiveArray,
    /// Validity mask of `values`.
    pub(crate) validity: Mask,
    /// Estimated heap bytes of `values`.
    allocated_bytes: usize,
}

impl CachedPrimDict {
    /// Returns whether dictionary entry `idx` is non-null.
    #[inline]
    pub(crate) fn is_valid(&self, idx: usize) -> bool {
        self.validity.value(idx)
    }

    /// Reads dictionary entry `idx` as `Option<i64>`.
    #[inline]
    pub(crate) fn get_i64(&self, idx: usize) -> Option<i64> {
        self.validity
            .value(idx)
            .then(|| read_prim_i64(&self.values, idx))
            .flatten()
    }

    /// Reads dictionary entry `idx` as `Option<u64>`.
    #[inline]
    pub(crate) fn get_u64(&self, idx: usize) -> Option<u64> {
        self.validity
            .value(idx)
            .then(|| read_prim_u64(&self.values, idx))
            .flatten()
    }

    /// Reads dictionary entry `idx` as `Option<f64>`.
    #[inline]
    pub(crate) fn get_f64(&self, idx: usize) -> Option<f64> {
        self.validity
            .value(idx)
            .then(|| read_prim_f64(&self.values, idx))
            .flatten()
    }
}

/// Moves entry `pos` to the front of `entries` (MRU policy).
#[inline]
fn mru_touch<T>(entries: &mut Vec<T>, pos: usize) {
    if pos != 0 {
        let entry = entries.remove(pos);
        entries.insert(0, entry);
    }
}

/// Per-worker MRU cache of decoded string and primitive dictionaries keyed by
/// unwrapped [`VortexArrayRef::ptr_eq`].
#[derive(Default)]
pub(crate) struct DictValuesCache {
    str_entries: Vec<CachedStrDict>,
    prim_entries: Vec<CachedPrimDict>,
    /// Set to `true` whenever this worker observes at least one
    /// [`BorrowedDict::Compressed`] dictionary during Phase 1.
    saw_compressed: bool,
}

impl DictValuesCache {
    /// Records that this worker observed at least one compressed `OnPair` dictionary.
    #[inline]
    pub(crate) fn mark_saw_compressed(&mut self) {
        self.saw_compressed = true;
    }

    /// Returns `true` if this worker ever observed a compressed `OnPair`
    /// dictionary during Phase 1.
    #[inline]
    pub(crate) fn saw_compressed(&self) -> bool {
        self.saw_compressed
    }

    /// Returns `true` if `values_arr` is already cached in this worker's string
    /// dictionary MRU cache.
    #[inline]
    pub(crate) fn contains_str(&self, values_arr: &VortexArrayRef) -> bool {
        self.str_entries
            .iter()
            .any(|e| VortexArrayRef::ptr_eq(&e.source_values, values_arr))
    }

    /// Returns total worker-local heap bytes retained by this cache.
    pub(crate) fn allocated_bytes(&self) -> usize {
        let str_bytes: usize = self
            .str_entries
            .iter()
            .map(CachedStrDict::worker_allocated_bytes)
            .sum();
        let prim_bytes: usize = self.prim_entries.iter().map(|e| e.allocated_bytes).sum();
        str_bytes.saturating_add(prim_bytes)
    }

    /// Drops all cached dictionary entries.
    pub(crate) fn clear(&mut self) {
        self.str_entries.clear();
        self.prim_entries.clear();
    }

    /// Looks up or decodes a string dictionary (`VarBinViewArray`), registering
    /// it once in `shared_dicts` for zero-copy [`GermanStr`] references.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if Vortex decoding or memory reservation fails.
    pub(crate) fn get_or_decode_str(
        &mut self,
        values_arr: &VortexArrayRef,
        shared_dicts: &SharedBorrowedDictRegistry,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<(&mut CachedStrDict, bool)> {
        if let Some(pos) = self
            .str_entries
            .iter()
            .position(|e| VortexArrayRef::ptr_eq(&e.source_values, values_arr))
        {
            mru_touch(&mut self.str_entries, pos);
            if matches!(self.str_entries[0].dict, BorrowedDict::Compressed(_)) {
                self.saw_compressed = true;
            }
            return Ok((&mut self.str_entries[0], true));
        }

        if shared_dicts.allow_compressed()
            && let Some((dict_slot, comp)) = shared_dicts
                .get_or_try_register_compressed(values_arr, || {
                    CompressedOnPairDict::try_new(values_arr, ctx)
                })?
        {
            self.saw_compressed = true;
            let validity = comp.validity().clone();
            let len = comp.len();
            let empty_str_code = EmptyStrCode::scan(len, |i| comp.is_empty_str(i));
            let entry = CachedStrDict {
                source_values: values_arr.clone(),
                lazy: vec![ResolvedDictStr::default(); len],
                dict: BorrowedDict::Compressed(comp),
                validity,
                dict_slot,
                empty_str_code,
            };
            if self.str_entries.len() >= DICT_CACHE_CAPACITY {
                self.str_entries.pop();
            }
            self.str_entries.insert(0, entry);
            return Ok((&mut self.str_entries[0], false));
        }

        let (dict_slot, values) = shared_dicts.get_or_register_decoded(values_arr, || {
            let decoded = Arc::new(
                values_arr
                    .clone()
                    .execute::<VarBinViewArray>(ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?,
            );
            let validity = decoded
                .as_ref()
                .validity()
                .map_err(|e| DataFusionError::External(Box::new(e)))?
                .execute_mask(decoded.len(), ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let decoded_bytes = varbinview_allocated_bytes(&decoded, &validity);
            Ok((decoded, decoded_bytes))
        })?;
        let validity = values
            .as_ref()
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?
            .execute_mask(values.len(), ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;

        let empty_str_code = EmptyStrCode::scan(values.len(), |i| {
            validity.value(i) && varbinview_bytes_at(&values, i).is_empty()
        });
        let entry = CachedStrDict {
            source_values: values_arr.clone(),
            lazy: vec![ResolvedDictStr::default(); values.len()],
            dict: BorrowedDict::Decoded(values),
            validity,
            dict_slot,
            empty_str_code,
        };
        if self.str_entries.len() >= DICT_CACHE_CAPACITY {
            self.str_entries.pop();
        }
        self.str_entries.insert(0, entry);
        Ok((&mut self.str_entries[0], false))
    }

    /// Looks up or decodes a primitive dictionary (`PrimitiveArray`).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if Vortex primitive decoding fails.
    pub(crate) fn get_or_decode_prim(
        &mut self,
        values_arr: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<&CachedPrimDict> {
        if let Some(pos) = self
            .prim_entries
            .iter()
            .position(|e| VortexArrayRef::ptr_eq(&e.source_values, values_arr))
        {
            mru_touch(&mut self.prim_entries, pos);
            return Ok(&self.prim_entries[0]);
        }

        let values = values_arr
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let validity = values
            .as_ref()
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?
            .execute_mask(values.len(), ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let allocated_bytes = values.len().saturating_mul(values.ptype().byte_width());
        let entry = CachedPrimDict {
            source_values: values_arr.clone(),
            values,
            validity,
            allocated_bytes,
        };
        if self.prim_entries.len() >= DICT_CACHE_CAPACITY {
            self.prim_entries.pop();
        }
        self.prim_entries.insert(0, entry);
        Ok(&self.prim_entries[0])
    }
}

/// Visits dictionary codes `codes[offset..offset + len]` as `(row_idx, code)`.
///
/// For [`DictCodes::Packed`], streams 1,024-element L1-resident stack chunks via
/// FastLanes [`unpack_primitive_chunks`] with zero heap allocation, falling back
/// to canonical [`PrimitiveArray`] execution only for unsupported encodings.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if FastLanes unpacking or fallback execution fails.
#[inline]
pub(crate) fn visit_dict_codes(
    codes: &DictCodes,
    offset: usize,
    len: usize,
    ctx: &mut ExecutionCtx,
    mut f: impl FnMut(usize, usize),
) -> DataFusionResult<()> {
    if len == 0 {
        return Ok(());
    }
    match codes {
        DictCodes::Primitive(prim) => {
            visit_prim_codes(prim, offset, len, f);
            Ok(())
        }
        DictCodes::RunEnd {
            ends,
            values,
            ree_offset,
            ..
        } => {
            visit_run_ends(
                ends,
                *ree_offset + offset,
                len,
                |run_idx, row_start, run_len| {
                    let code = read_prim_code(values, run_idx);
                    for r in row_start..row_start + run_len {
                        f(r, code);
                    }
                },
            );
            Ok(())
        }
        DictCodes::Packed(arr) => {
            let sliced = if offset == 0 && len == arr.len() {
                arr.clone()
            } else {
                arr.slice(offset..offset + len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            let mut row_idx = 0usize;
            let handled = match sliced.dtype() {
                DType::Primitive(PType::U8, _) => {
                    let mut scratch = [0u8; FL_CHUNK_SIZE];
                    unpack_primitive_chunks(&sliced, &mut scratch, ctx, |chunk| {
                        for &c in chunk {
                            f(row_idx, usize::from(c));
                            row_idx += 1;
                        }
                    })
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
                }
                DType::Primitive(PType::U16, _) => {
                    let mut scratch = [0u16; FL_CHUNK_SIZE];
                    unpack_primitive_chunks(&sliced, &mut scratch, ctx, |chunk| {
                        for &c in chunk {
                            f(row_idx, usize::from(c));
                            row_idx += 1;
                        }
                    })
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
                }
                DType::Primitive(PType::U32, _) => {
                    let mut scratch = [0u32; FL_CHUNK_SIZE];
                    unpack_primitive_chunks(&sliced, &mut scratch, ctx, |chunk| {
                        for &c in chunk {
                            f(row_idx, usize::try_from(c).unwrap_or(0));
                            row_idx += 1;
                        }
                    })
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
                }
                DType::Primitive(PType::U64, _) => {
                    let mut scratch = [0u64; FL_CHUNK_SIZE];
                    unpack_primitive_chunks(&sliced, &mut scratch, ctx, |chunk| {
                        for &c in chunk {
                            f(row_idx, usize::try_from(c).unwrap_or(0));
                            row_idx += 1;
                        }
                    })
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
                }
                _ => false,
            };
            if !handled {
                let prim = sliced
                    .execute::<PrimitiveArray>(ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                visit_prim_codes(&prim, 0, len, f);
            }
            Ok(())
        }
    }
}

/// Binary-searches strictly increasing `ends` (`u8`/`u16`/`u32`/`u64`) for the
/// physical run index containing `logical_idx`.
#[inline]
pub(crate) fn find_run_end_index(ends: &PrimitiveArray, logical_idx: usize) -> usize {
    match ends.ptype() {
        PType::U8 => ends
            .as_slice::<u8>()
            .partition_point(|&e| usize::from(e) <= logical_idx),
        PType::U16 => ends
            .as_slice::<u16>()
            .partition_point(|&e| usize::from(e) <= logical_idx),
        PType::U32 => ends
            .as_slice::<u32>()
            .partition_point(|&e| usize::try_from(e).unwrap_or(usize::MAX) <= logical_idx),
        PType::U64 => ends
            .as_slice::<u64>()
            .partition_point(|&e| usize::try_from(e).unwrap_or(usize::MAX) <= logical_idx),
        _ => 0,
    }
}

/// Visits runs overlapping logical window `[offset .. offset + len)` in `ends`,
/// invoking `f(run_idx, row_start, run_len)` for each non-empty run without
/// materializing a dense primitive array.
#[inline]
pub(crate) fn visit_run_ends(
    ends: &PrimitiveArray,
    offset: usize,
    len: usize,
    mut f: impl FnMut(usize, usize, usize),
) {
    if len == 0 || ends.is_empty() {
        return;
    }
    let window_end = offset + len;
    macro_rules! walk {
        ($slice:expr, $to_usize:expr) => {{
            let slice = $slice;
            let mut run_idx = slice.partition_point(|&e| ($to_usize)(e) <= offset);
            let mut pos = offset;
            while pos < window_end && run_idx < slice.len() {
                let run_end = ($to_usize)(slice[run_idx]).min(window_end);
                if run_end > pos {
                    f(run_idx, pos - offset, run_end - pos);
                    pos = run_end;
                }
                run_idx += 1;
            }
        }};
    }
    match ends.ptype() {
        PType::U8 => walk!(ends.as_slice::<u8>(), usize::from),
        PType::U16 => walk!(ends.as_slice::<u16>(), usize::from),
        PType::U32 => walk!(ends.as_slice::<u32>(), |e: u32| usize::try_from(e)
            .unwrap_or(usize::MAX)),
        PType::U64 => walk!(ends.as_slice::<u64>(), |e: u64| usize::try_from(e)
            .unwrap_or(usize::MAX)),
        _ => {}
    }
}

/// Visits canonical [`PrimitiveArray`] dictionary codes `codes[offset..offset + len]`.
#[inline]
fn visit_prim_codes(
    codes: &PrimitiveArray,
    offset: usize,
    len: usize,
    mut f: impl FnMut(usize, usize),
) {
    let end = offset + len;
    match codes.ptype() {
        PType::U8 => {
            for (r, &c) in codes.as_slice::<u8>()[offset..end].iter().enumerate() {
                f(r, usize::from(c));
            }
        }
        PType::U16 => {
            for (r, &c) in codes.as_slice::<u16>()[offset..end].iter().enumerate() {
                f(r, usize::from(c));
            }
        }
        PType::U32 => {
            for (r, &c) in codes.as_slice::<u32>()[offset..end].iter().enumerate() {
                f(r, usize::try_from(c).unwrap_or(0));
            }
        }
        PType::U64 => {
            for (r, &c) in codes.as_slice::<u64>()[offset..end].iter().enumerate() {
                f(r, usize::try_from(c).unwrap_or(0));
            }
        }
        _ => {
            for r in 0..len {
                f(r, read_prim_code(codes, offset + r));
            }
        }
    }
}

/// Reads dictionary code at `idx` from a canonical [`PrimitiveArray`] as `usize`.
#[inline]
fn read_prim_code(codes: &PrimitiveArray, idx: usize) -> usize {
    match codes.ptype() {
        PType::U8 => usize::from(codes.as_slice::<u8>()[idx]),
        PType::U16 => usize::from(codes.as_slice::<u16>()[idx]),
        PType::U32 => usize::try_from(codes.as_slice::<u32>()[idx]).unwrap_or(0),
        PType::U64 => usize::try_from(codes.as_slice::<u64>()[idx]).unwrap_or(0),
        PType::I8 => usize::try_from(codes.as_slice::<i8>()[idx]).unwrap_or(0),
        PType::I16 => usize::try_from(codes.as_slice::<i16>()[idx]).unwrap_or(0),
        PType::I32 => usize::try_from(codes.as_slice::<i32>()[idx]).unwrap_or(0),
        PType::I64 => usize::try_from(codes.as_slice::<i64>()[idx]).unwrap_or(0),
        _ => 0,
    }
}

/// Checks whether row `row` of `col` is non-null without copying strings or
/// converting numeric types (used by `COUNT(col)` on any Arrow/Vortex type).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails.
#[inline]
pub(crate) fn col_is_valid_row(
    col: &VortexColumn,
    row: usize,
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<bool> {
    match col {
        VortexColumn::Primitive {
            validity, offset, ..
        } => Ok(validity.value(*offset + row)),
        VortexColumn::RunEnd {
            ends,
            values_validity,
            offset,
            ..
        } => {
            if values_validity.all_true() {
                Ok(true)
            } else {
                let run_idx = find_run_end_index(ends, *offset + row);
                Ok(values_validity.value(run_idx))
            }
        }
        VortexColumn::Constant { scalar, .. } => Ok(!scalar.is_null()),
        VortexColumn::OnPair { array, offset, .. } => {
            let cached = scratch.get_or_decode_str(array)?;
            Ok(cached.is_valid(*offset + row))
        }
        VortexColumn::ArrowFallback { array, offset, .. } => Ok(!array.is_null(*offset + row)),
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            offset,
            ..
        } => {
            let idx = *offset + row;
            if !codes_validity.value(idx) {
                return Ok(false);
            }
            let code = codes.read_at(idx, scratch.ctx)?;
            if matches!(values.dtype(), DType::Utf8(_) | DType::Binary(_)) {
                let cached = scratch.get_or_decode_str(values)?;
                Ok(cached.is_valid(code))
            } else {
                let cached = scratch.dict_cache.get_or_decode_prim(values, scratch.ctx)?;
                Ok(cached.is_valid(code))
            }
        }
    }
}

/// Resolves row `row` of a string [`VortexColumn`] into `(GermanStr, hash)`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding or reservation fails.
#[inline]
pub(crate) fn read_str_col_row(
    col: &VortexColumn,
    row: usize,
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<(GermanStr, u64)> {
    match col {
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            offset,
            ..
        } => {
            let idx = *offset + row;
            if !codes_validity.value(idx) {
                return Ok((GermanStr::NULL, hash_opt_bytes(scratch.hasher, None)));
            }
            let code = codes.read_at(idx, scratch.ctx)?;
            let hasher = scratch.hasher;
            let cached = scratch.get_or_decode_str(values)?;
            Ok(cached.resolve(code, hasher))
        }
        VortexColumn::OnPair { array, offset, .. } => {
            let hasher = scratch.hasher;
            let cached = scratch.get_or_decode_str(array)?;
            Ok(cached.resolve(*offset + row, hasher))
        }
        VortexColumn::Constant { scalar, .. } => {
            if scalar.is_null() {
                Ok((GermanStr::NULL, hash_opt_bytes(scratch.hasher, None)))
            } else if let Some(s) = scalar.as_utf8_opt().and_then(|u| u.value()) {
                let bytes = s.as_bytes();
                if !bytes.is_empty() {
                    scratch.shared_dicts.mark_non_compressed_seen();
                }
                Ok((
                    GermanStr::from_bytes_in_arena(bytes, scratch.arena),
                    hash_opt_bytes(scratch.hasher, Some(bytes)),
                ))
            } else if let Some(b) = scalar.as_binary_opt().and_then(|b| b.value()) {
                let bytes = b.as_slice();
                if !bytes.is_empty() {
                    scratch.shared_dicts.mark_non_compressed_seen();
                }
                Ok((
                    GermanStr::from_bytes_in_arena(bytes, scratch.arena),
                    hash_opt_bytes(scratch.hasher, Some(bytes)),
                ))
            } else {
                Ok((GermanStr::NULL, hash_opt_bytes(scratch.hasher, None)))
            }
        }
        VortexColumn::ArrowFallback { array, offset, .. } => {
            let opt = read_arrow_bytes(array.as_ref(), *offset + row);
            if opt.is_some_and(|b| !b.is_empty()) {
                scratch.shared_dicts.mark_non_compressed_seen();
            }
            Ok((
                GermanStr::from_opt_bytes_in_arena(opt, scratch.arena),
                hash_opt_bytes(scratch.hasher, opt),
            ))
        }
        VortexColumn::Primitive { .. } | VortexColumn::RunEnd { .. } => {
            Ok((GermanStr::NULL, hash_opt_bytes(scratch.hasher, None)))
        }
    }
}

/// Resolves an entire string [`VortexColumn`] segment into `(GermanStr, hash)`
/// pairs once per segment, hoisting dictionary lookup and `VortexColumn`
/// dispatch outside the row loop.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding or reservation fails.
pub(crate) fn resolve_str_segment(
    col: &VortexColumn,
    len: usize,
    scratch: &mut WorkerScratch<'_>,
    out: &mut Vec<(GermanStr, u64)>,
) -> DataFusionResult<()> {
    out.clear();
    out.reserve(len);
    match col {
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            offset,
            ..
        } => {
            let off = *offset;
            // Sparse post-filter fast path (e.g. Q22/Q21 `WHERE Title LIKE ...`):
            // when the dictionary is not yet cached and we would otherwise
            // decompress all ~24K entries for a tiny filtered slice, `take()`
            // only the unique active codes and copy them into `scratch.arena`.
            let would_full_decompress = !scratch.shared_dicts.allow_compressed()
                || values.as_opt::<vortex_onpair::OnPair>().is_none();
            if len > 0
                && len.saturating_mul(4) < values.len()
                && would_full_decompress
                && !scratch.dict_cache.contains_str(values)
                && !scratch.shared_dicts.contains(values)?
            {
                return resolve_sparse_str_dict_segment(
                    codes,
                    codes_validity,
                    values,
                    off,
                    len,
                    scratch,
                    out,
                );
            }
            let (cached, ctx, hasher) = scratch.get_or_decode_str_with_ctx(values)?;
            let null_h = hash_opt_bytes(hasher, None);
            if codes_validity.all_true() {
                visit_dict_codes(codes, off, len, ctx, |_, code| {
                    out.push(cached.resolve(code, hasher));
                })?;
            } else {
                visit_dict_codes(codes, off, len, ctx, |r, code| {
                    if codes_validity.value(off + r) {
                        out.push(cached.resolve(code, hasher));
                    } else {
                        out.push((GermanStr::NULL, null_h));
                    }
                })?;
            }
        }
        VortexColumn::OnPair { array, offset, .. } => {
            let hasher = scratch.hasher;
            let cached = scratch.get_or_decode_str(array)?;
            let off = *offset;
            for r in 0..len {
                out.push(cached.resolve(off + r, hasher));
            }
        }
        VortexColumn::Constant { .. } => {
            let pair = read_str_col_row(col, 0, scratch)?;
            out.resize(len, pair);
        }
        VortexColumn::ArrowFallback { array, offset, .. } => {
            let arr = array.as_ref();
            let mut saw_non_empty = false;
            for r in 0..len {
                let opt = read_arrow_bytes(arr, *offset + r);
                if opt.is_some_and(|b| !b.is_empty()) {
                    saw_non_empty = true;
                }
                out.push((
                    GermanStr::from_opt_bytes_in_arena(opt, scratch.arena),
                    hash_opt_bytes(scratch.hasher, opt),
                ));
            }
            if saw_non_empty {
                scratch.shared_dicts.mark_non_compressed_seen();
            }
        }
        VortexColumn::Primitive { .. } | VortexColumn::RunEnd { .. } => {
            let null_h = hash_opt_bytes(scratch.hasher, None);
            out.resize(len, (GermanStr::NULL, null_h));
        }
    }
    Ok(())
}

/// Decompresses ONLY the unique active dictionary codes referenced by a sparse
/// filtered `VortexColumn::Dict` segment (`len * 4 < values.len()`) via
/// `values.take(unique_codes)`, copying the few decoded strings into
/// `scratch.arena` instead of decompressing the entire dictionary.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if FastLanes code unpacking, Vortex `take`,
/// or `VarBinViewArray` execution fails.
fn resolve_sparse_str_dict_segment(
    codes: &DictCodes,
    codes_validity: &Mask,
    values: &VortexArrayRef,
    offset: usize,
    len: usize,
    scratch: &mut WorkerScratch<'_>,
    out: &mut Vec<(GermanStr, u64)>,
) -> DataFusionResult<()> {
    let null_h = hash_opt_bytes(scratch.hasher, None);
    let mut row_to_unique: Vec<u32> = Vec::with_capacity(len);
    let mut unique_codes: Vec<u32> = Vec::with_capacity(len.min(256));
    let mut code_to_unique: std::collections::HashMap<u32, u32> =
        std::collections::HashMap::with_capacity(len.min(256));

    if codes_validity.all_true() {
        visit_dict_codes(codes, offset, len, scratch.ctx, |_, code| {
            let c32 = u32::try_from(code).expect("dict code fits in u32");
            let uidx = *code_to_unique.entry(c32).or_insert_with(|| {
                let next = u32::try_from(unique_codes.len()).expect("unique codes fit in u32");
                unique_codes.push(c32);
                next
            });
            row_to_unique.push(uidx);
        })?;
    } else {
        visit_dict_codes(codes, offset, len, scratch.ctx, |r, code| {
            if codes_validity.value(offset + r) {
                let c32 = u32::try_from(code).expect("dict code fits in u32");
                let uidx = *code_to_unique.entry(c32).or_insert_with(|| {
                    let next = u32::try_from(unique_codes.len()).expect("unique codes fit in u32");
                    unique_codes.push(c32);
                    next
                });
                row_to_unique.push(uidx);
            } else {
                row_to_unique.push(u32::MAX);
            }
        })?;
    }

    let temp_res = datafusion::execution::memory_pool::MemoryConsumer::new(
        "VortexAggregateExec::sparse_dict_take",
    )
    .register(scratch.shared_dicts.memory_pool());
    let index_bytes = row_to_unique
        .capacity()
        .saturating_mul(size_of::<u32>())
        .saturating_add(unique_codes.capacity().saturating_mul(size_of::<u32>()))
        .saturating_add(
            code_to_unique
                .capacity()
                .saturating_mul(size_of::<(u32, u32)>()),
        );
    temp_res.try_grow(index_bytes)?;

    if unique_codes.is_empty() {
        out.resize(len, (GermanStr::NULL, null_h));
        return Ok(());
    }

    let indices = PrimitiveArray::new(
        vortex::buffer::Buffer::from(unique_codes),
        vortex::array::validity::Validity::NonNullable,
    )
    .into_array();
    let taken = values
        .take(indices)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute::<VarBinViewArray>(scratch.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let taken_validity = taken
        .as_ref()
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(taken.len(), scratch.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let taken_bytes = varbinview_allocated_bytes(&taken, &taken_validity)
        .saturating_add(taken.len().saturating_mul(size_of::<(GermanStr, u64)>()));
    temp_res.try_grow(taken_bytes)?;

    let mut resolved_unique: Vec<(GermanStr, u64)> = Vec::with_capacity(taken.len());
    let mut saw_non_empty = false;
    for ui in 0..taken.len() {
        if taken_validity.value(ui) {
            let bytes = varbinview_bytes_at(&taken, ui);
            if !bytes.is_empty() {
                saw_non_empty = true;
            }
            resolved_unique.push((
                GermanStr::from_bytes_in_arena(bytes, scratch.arena),
                hash_opt_bytes(scratch.hasher, Some(bytes)),
            ));
        } else {
            resolved_unique.push((GermanStr::NULL, null_h));
        }
    }
    if saw_non_empty {
        scratch.shared_dicts.mark_non_compressed_seen();
    }

    for &uidx in &row_to_unique {
        if uidx == u32::MAX {
            out.push((GermanStr::NULL, null_h));
        } else {
            out.push(resolved_unique[uidx as usize]);
        }
    }
    Ok(())
}

/// Reads row `row` of an integer/temporal [`VortexColumn`] as `Option<i64>`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails.
#[inline]
pub(crate) fn read_i64_col_row(
    col: &VortexColumn,
    row: usize,
    dict_cache: &mut DictValuesCache,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<i64>> {
    match col {
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            ..
        } => {
            let idx = *offset + row;
            Ok(validity
                .value(idx)
                .then(|| read_prim_i64(array, idx))
                .flatten())
        }
        VortexColumn::RunEnd {
            ends,
            values,
            values_validity,
            offset,
            ..
        } => {
            let run_idx = find_run_end_index(ends, *offset + row);
            Ok(values_validity
                .value(run_idx)
                .then(|| read_prim_i64(values, run_idx))
                .flatten())
        }
        VortexColumn::Constant { scalar, .. } => Ok(scalar_as_i64(scalar)),
        VortexColumn::OnPair { .. } => Ok(None),
        VortexColumn::ArrowFallback { array, offset, .. } => {
            Ok(read_arrow_i64(array.as_ref(), *offset + row))
        }
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            offset,
            ..
        } => {
            let idx = *offset + row;
            if !codes_validity.value(idx) {
                return Ok(None);
            }
            let code = codes.read_at(idx, ctx)?;
            Ok(dict_cache.get_or_decode_prim(values, ctx)?.get_i64(code))
        }
    }
}

/// Reads row `row` of an unsigned integer [`VortexColumn`] as `Option<u64>`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails.
#[inline]
pub(crate) fn read_u64_col_row(
    col: &VortexColumn,
    row: usize,
    dict_cache: &mut DictValuesCache,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<u64>> {
    match col {
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            ..
        } => {
            let idx = *offset + row;
            Ok(validity
                .value(idx)
                .then(|| read_prim_u64(array, idx))
                .flatten())
        }
        VortexColumn::RunEnd {
            ends,
            values,
            values_validity,
            offset,
            ..
        } => {
            let run_idx = find_run_end_index(ends, *offset + row);
            Ok(values_validity
                .value(run_idx)
                .then(|| read_prim_u64(values, run_idx))
                .flatten())
        }
        VortexColumn::Constant { scalar, .. } => Ok(scalar_as_u64(scalar)),
        VortexColumn::OnPair { .. } => Ok(None),
        VortexColumn::ArrowFallback { array, offset, .. } => {
            Ok(read_arrow_u64(array.as_ref(), *offset + row))
        }
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            offset,
            ..
        } => {
            let idx = *offset + row;
            if !codes_validity.value(idx) {
                return Ok(None);
            }
            let code = codes.read_at(idx, ctx)?;
            Ok(dict_cache.get_or_decode_prim(values, ctx)?.get_u64(code))
        }
    }
}

/// Reads row `row` of a numeric [`VortexColumn`] as `Option<f64>`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails.
#[inline]
pub(crate) fn read_f64_col_row(
    col: &VortexColumn,
    row: usize,
    dict_cache: &mut DictValuesCache,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<f64>> {
    match col {
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            ..
        } => {
            let idx = *offset + row;
            Ok(validity
                .value(idx)
                .then(|| read_prim_f64(array, idx))
                .flatten())
        }
        VortexColumn::RunEnd {
            ends,
            values,
            values_validity,
            offset,
            ..
        } => {
            let run_idx = find_run_end_index(ends, *offset + row);
            Ok(values_validity
                .value(run_idx)
                .then(|| read_prim_f64(values, run_idx))
                .flatten())
        }
        VortexColumn::Constant { scalar, .. } => Ok(scalar_as_f64(scalar)),
        VortexColumn::OnPair { .. } => Ok(None),
        VortexColumn::ArrowFallback { array, offset, .. } => {
            Ok(read_arrow_f64(array.as_ref(), *offset + row))
        }
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            offset,
            ..
        } => {
            let idx = *offset + row;
            if !codes_validity.value(idx) {
                return Ok(None);
            }
            let code = codes.read_at(idx, ctx)?;
            Ok(dict_cache.get_or_decode_prim(values, ctx)?.get_f64(code))
        }
    }
}

/// Packs one fixed-width key [`VortexColumn`] directly into `out` (`u128` words),
/// hoisting `VortexColumn`, `PType`, `Dict` code `PType`, and nullability checks
/// outside the row loop and avoiding zero-`memset` when `is_first == true`.
///
/// When `out_valid` is `Some(v)`, records per-row validity (`1` = non-null,
/// `0` = null) ONLY if at least one `NULL` is observed, returning `Ok(has_nulls)`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if primitive dictionary decoding fails.
#[expect(
    clippy::too_many_arguments,
    reason = "internal hot-path fixed-key bit-packer avoiding intermediate allocations"
)]
pub(crate) fn pack_fixed_col_into_u128(
    col: &VortexColumn,
    dt: &DataType,
    len: usize,
    mask: u64,
    null_mask: u128,
    shift: u8,
    is_first: bool,
    dict_cache: &mut DictValuesCache,
    ctx: &mut ExecutionCtx,
    out: &mut Vec<u128>,
    mut out_valid: Option<&mut Vec<u8>>,
) -> DataFusionResult<bool> {
    if is_first {
        out.clear();
        out.reserve(len);
    }
    if let Some(v) = out_valid.as_deref_mut() {
        v.clear();
    }
    let mut any_null = false;

    macro_rules! pack_slice {
        ($slice:expr, $validity:expr, $off:expr, $to_bits:expr) => {{
            let vals = &$slice[$off..$off + len];
            if $validity.all_true() {
                if is_first {
                    for &v in vals {
                        let bits: u64 = ($to_bits)(v);
                        out.push(null_mask | (u128::from(bits & mask) << shift));
                    }
                } else {
                    for (word, &v) in out.iter_mut().zip(vals.iter()) {
                        let bits: u64 = ($to_bits)(v);
                        *word |= null_mask | (u128::from(bits & mask) << shift);
                    }
                }
            } else if let Some(valid_out) = out_valid.as_deref_mut() {
                valid_out.reserve(len);
                if is_first {
                    for (r, &v) in vals.iter().enumerate() {
                        if $validity.value($off + r) {
                            let bits: u64 = ($to_bits)(v);
                            out.push(null_mask | (u128::from(bits & mask) << shift));
                            valid_out.push(1);
                        } else {
                            out.push(0);
                            valid_out.push(0);
                            any_null = true;
                        }
                    }
                } else {
                    for (r, &v) in vals.iter().enumerate() {
                        if $validity.value($off + r) {
                            let bits: u64 = ($to_bits)(v);
                            out[r] |= null_mask | (u128::from(bits & mask) << shift);
                            valid_out.push(1);
                        } else {
                            valid_out.push(0);
                            any_null = true;
                        }
                    }
                }
            } else if is_first {
                for (r, &v) in vals.iter().enumerate() {
                    if $validity.value($off + r) {
                        let bits: u64 = ($to_bits)(v);
                        out.push(null_mask | (u128::from(bits & mask) << shift));
                    } else {
                        out.push(0);
                    }
                }
            } else {
                for (r, &v) in vals.iter().enumerate() {
                    if $validity.value($off + r) {
                        let bits: u64 = ($to_bits)(v);
                        out[r] |= null_mask | (u128::from(bits & mask) << shift);
                    }
                }
            }
        }};
    }

    macro_rules! pack_dict_with_vals {
        ($codes:expr, $codes_val:expr, $off:expr, $dict_val:expr, $dvals:expr, $to_bits:expr) => {{
            let both_valid = $codes_val.all_true() && $dict_val.all_true();
            if both_valid {
                if is_first {
                    visit_dict_codes($codes, $off, len, ctx, |_, code| {
                        let bits: u64 = ($to_bits)($dvals[code]);
                        out.push(null_mask | (u128::from(bits & mask) << shift));
                    })?;
                } else {
                    visit_dict_codes($codes, $off, len, ctx, |r, code| {
                        let bits: u64 = ($to_bits)($dvals[code]);
                        out[r] |= null_mask | (u128::from(bits & mask) << shift);
                    })?;
                }
            } else if let Some(valid_out) = out_valid.as_deref_mut() {
                valid_out.reserve(len);
                if is_first {
                    visit_dict_codes($codes, $off, len, ctx, |r, code| {
                        if $codes_val.value($off + r) && $dict_val.value(code) {
                            let bits: u64 = ($to_bits)($dvals[code]);
                            out.push(null_mask | (u128::from(bits & mask) << shift));
                            valid_out.push(1);
                        } else {
                            out.push(0);
                            valid_out.push(0);
                            any_null = true;
                        }
                    })?;
                } else {
                    visit_dict_codes($codes, $off, len, ctx, |r, code| {
                        if $codes_val.value($off + r) && $dict_val.value(code) {
                            let bits: u64 = ($to_bits)($dvals[code]);
                            out[r] |= null_mask | (u128::from(bits & mask) << shift);
                            valid_out.push(1);
                        } else {
                            valid_out.push(0);
                            any_null = true;
                        }
                    })?;
                }
            } else if is_first {
                visit_dict_codes($codes, $off, len, ctx, |r, code| {
                    if $codes_val.value($off + r) && $dict_val.value(code) {
                        let bits: u64 = ($to_bits)($dvals[code]);
                        out.push(null_mask | (u128::from(bits & mask) << shift));
                    } else {
                        out.push(0);
                    }
                })?;
            } else {
                visit_dict_codes($codes, $off, len, ctx, |r, code| {
                    if $codes_val.value($off + r) && $dict_val.value(code) {
                        let bits: u64 = ($to_bits)($dvals[code]);
                        out[r] |= null_mask | (u128::from(bits & mask) << shift);
                    }
                })?;
            }
        }};
    }

    match col {
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            ..
        } => {
            let off = *offset;
            match array.ptype() {
                PType::I8 => {
                    pack_slice!(array.as_slice::<i8>(), validity, off, |v: i8| u64::from(
                        v.cast_unsigned()
                    ));
                }
                PType::I16 => {
                    pack_slice!(array.as_slice::<i16>(), validity, off, |v: i16| u64::from(
                        v.cast_unsigned()
                    ));
                }
                PType::I32 => {
                    pack_slice!(array.as_slice::<i32>(), validity, off, |v: i32| u64::from(
                        v.cast_unsigned()
                    ));
                }
                PType::I64 => {
                    pack_slice!(array.as_slice::<i64>(), validity, off, i64::cast_unsigned);
                }
                PType::U8 => {
                    pack_slice!(array.as_slice::<u8>(), validity, off, u64::from);
                }
                PType::U16 => {
                    pack_slice!(array.as_slice::<u16>(), validity, off, u64::from);
                }
                PType::U32 => {
                    pack_slice!(array.as_slice::<u32>(), validity, off, u64::from);
                }
                PType::U64 => {
                    pack_slice!(array.as_slice::<u64>(), validity, off, |v: u64| v);
                }
                PType::F32 => {
                    pack_slice!(array.as_slice::<f32>(), validity, off, |v: f32| u64::from(
                        canonical_f32_bits(v)
                    ));
                }
                PType::F64 => {
                    pack_slice!(array.as_slice::<f64>(), validity, off, canonical_f64_bits);
                }
                PType::F16 => {
                    if is_first {
                        out.resize(len, 0);
                    }
                }
            }
        }
        VortexColumn::RunEnd {
            ends,
            values,
            values_validity,
            offset,
            ..
        } => {
            let off = *offset;
            let all_valid = values_validity.all_true();
            macro_rules! pack_runend {
                ($vals:expr, $to_bits:expr) => {{
                    let vals = $vals;
                    if let Some(valid_out) = out_valid {
                        valid_out.reserve(len);
                        visit_run_ends(ends, off, len, |run_idx, row_start, run_len| {
                            if all_valid || values_validity.value(run_idx) {
                                let bits: u64 = ($to_bits)(vals[run_idx]);
                                let word = null_mask | (u128::from(bits & mask) << shift);
                                if is_first {
                                    out.resize(out.len() + run_len, word);
                                } else if word != 0 {
                                    for w in &mut out[row_start..row_start + run_len] {
                                        *w |= word;
                                    }
                                }
                                valid_out.resize(valid_out.len() + run_len, 1);
                            } else {
                                if is_first {
                                    out.resize(out.len() + run_len, 0);
                                }
                                valid_out.resize(valid_out.len() + run_len, 0);
                                any_null = true;
                            }
                        });
                    } else {
                        visit_run_ends(ends, off, len, |run_idx, row_start, run_len| {
                            if all_valid || values_validity.value(run_idx) {
                                let bits: u64 = ($to_bits)(vals[run_idx]);
                                let word = null_mask | (u128::from(bits & mask) << shift);
                                if is_first {
                                    out.resize(out.len() + run_len, word);
                                } else if word != 0 {
                                    for w in &mut out[row_start..row_start + run_len] {
                                        *w |= word;
                                    }
                                }
                            } else if is_first {
                                out.resize(out.len() + run_len, 0);
                            }
                        });
                    }
                }};
            }
            match values.ptype() {
                PType::I8 => {
                    pack_runend!(values.as_slice::<i8>(), |v: i8| u64::from(
                        v.cast_unsigned()
                    ));
                }
                PType::I16 => {
                    pack_runend!(values.as_slice::<i16>(), |v: i16| u64::from(
                        v.cast_unsigned()
                    ));
                }
                PType::I32 => {
                    pack_runend!(values.as_slice::<i32>(), |v: i32| u64::from(
                        v.cast_unsigned()
                    ));
                }
                PType::I64 => {
                    pack_runend!(values.as_slice::<i64>(), i64::cast_unsigned);
                }
                PType::U8 => {
                    pack_runend!(values.as_slice::<u8>(), u64::from);
                }
                PType::U16 => {
                    pack_runend!(values.as_slice::<u16>(), u64::from);
                }
                PType::U32 => {
                    pack_runend!(values.as_slice::<u32>(), u64::from);
                }
                PType::U64 => {
                    pack_runend!(values.as_slice::<u64>(), |v: u64| v);
                }
                PType::F32 => {
                    pack_runend!(values.as_slice::<f32>(), |v: f32| u64::from(
                        canonical_f32_bits(v)
                    ));
                }
                PType::F64 => {
                    pack_runend!(values.as_slice::<f64>(), canonical_f64_bits);
                }
                PType::F16 => {
                    if is_first {
                        out.resize(len, 0);
                    }
                }
            }
        }
        VortexColumn::Constant { scalar, .. } => {
            let opt_bits = scalar_as_fixed_bits(scalar, dt);
            let word =
                opt_bits.map_or(0u128, |bits| null_mask | (u128::from(bits & mask) << shift));
            if is_first {
                out.resize(len, word);
            } else if word != 0 {
                for w in out.iter_mut() {
                    *w |= word;
                }
            }
            if opt_bits.is_none() && len > 0 {
                if let Some(valid_out) = out_valid {
                    valid_out.resize(len, 0);
                }
                any_null = true;
            }
        }
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            offset,
            ..
        } => {
            let off = *offset;
            let cached = dict_cache.get_or_decode_prim(values, ctx)?;
            match cached.values.ptype() {
                PType::I8 => {
                    let dvals = cached.values.as_slice::<i8>();
                    pack_dict_with_vals!(
                        codes,
                        codes_validity,
                        off,
                        cached.validity,
                        dvals,
                        |v: i8| u64::from(v.cast_unsigned())
                    );
                }
                PType::I16 => {
                    let dvals = cached.values.as_slice::<i16>();
                    pack_dict_with_vals!(
                        codes,
                        codes_validity,
                        off,
                        cached.validity,
                        dvals,
                        |v: i16| u64::from(v.cast_unsigned())
                    );
                }
                PType::I32 => {
                    let dvals = cached.values.as_slice::<i32>();
                    pack_dict_with_vals!(
                        codes,
                        codes_validity,
                        off,
                        cached.validity,
                        dvals,
                        |v: i32| u64::from(v.cast_unsigned())
                    );
                }
                PType::I64 => {
                    let dvals = cached.values.as_slice::<i64>();
                    pack_dict_with_vals!(
                        codes,
                        codes_validity,
                        off,
                        cached.validity,
                        dvals,
                        i64::cast_unsigned
                    );
                }
                PType::U8 => {
                    let dvals = cached.values.as_slice::<u8>();
                    pack_dict_with_vals!(
                        codes,
                        codes_validity,
                        off,
                        cached.validity,
                        dvals,
                        u64::from
                    );
                }
                PType::U16 => {
                    let dvals = cached.values.as_slice::<u16>();
                    pack_dict_with_vals!(
                        codes,
                        codes_validity,
                        off,
                        cached.validity,
                        dvals,
                        u64::from
                    );
                }
                PType::U32 => {
                    let dvals = cached.values.as_slice::<u32>();
                    pack_dict_with_vals!(
                        codes,
                        codes_validity,
                        off,
                        cached.validity,
                        dvals,
                        u64::from
                    );
                }
                PType::U64 => {
                    let dvals = cached.values.as_slice::<u64>();
                    pack_dict_with_vals!(
                        codes,
                        codes_validity,
                        off,
                        cached.validity,
                        dvals,
                        |v: u64| v
                    );
                }
                PType::F32 => {
                    let dvals = cached.values.as_slice::<f32>();
                    pack_dict_with_vals!(
                        codes,
                        codes_validity,
                        off,
                        cached.validity,
                        dvals,
                        |v: f32| u64::from(canonical_f32_bits(v))
                    );
                }
                PType::F64 => {
                    let dvals = cached.values.as_slice::<f64>();
                    pack_dict_with_vals!(
                        codes,
                        codes_validity,
                        off,
                        cached.validity,
                        dvals,
                        canonical_f64_bits
                    );
                }
                PType::F16 => {
                    if is_first {
                        out.resize(len, 0);
                    }
                }
            }
        }
        VortexColumn::OnPair { .. } => {
            if is_first {
                out.resize(len, 0);
            }
            if len > 0 {
                if let Some(valid_out) = out_valid {
                    valid_out.resize(len, 0);
                }
                any_null = true;
            }
        }
        VortexColumn::ArrowFallback { array, offset, .. } => {
            let arr = array.as_ref();
            let off = *offset;
            if let Some(valid_out) = out_valid {
                valid_out.reserve(len);
                if is_first {
                    for r in 0..len {
                        if let Some(bits) = read_arrow_fixed_bits(arr, off + r, dt) {
                            out.push(null_mask | (u128::from(bits & mask) << shift));
                            valid_out.push(1);
                        } else {
                            out.push(0);
                            valid_out.push(0);
                            any_null = true;
                        }
                    }
                } else {
                    for (r, word) in out.iter_mut().enumerate().take(len) {
                        if let Some(bits) = read_arrow_fixed_bits(arr, off + r, dt) {
                            *word |= null_mask | (u128::from(bits & mask) << shift);
                            valid_out.push(1);
                        } else {
                            valid_out.push(0);
                            any_null = true;
                        }
                    }
                }
            } else if is_first {
                for r in 0..len {
                    let word = read_arrow_fixed_bits(arr, off + r, dt)
                        .map_or(0u128, |bits| null_mask | (u128::from(bits & mask) << shift));
                    out.push(word);
                }
            } else {
                for (r, word) in out.iter_mut().enumerate().take(len) {
                    if let Some(bits) = read_arrow_fixed_bits(arr, off + r, dt) {
                        *word |= null_mask | (u128::from(bits & mask) << shift);
                    }
                }
            }
        }
    }
    Ok(any_null)
}

/// Canonicalizes `f32` bits for SQL grouping equality (`-0.0 -> +0.0`, all `NaN` identical).
#[inline]
pub(crate) fn canonical_f32_bits(v: f32) -> u32 {
    if v.is_nan() {
        f32::NAN.to_bits()
    } else if v == 0.0 {
        0.0f32.to_bits()
    } else {
        v.to_bits()
    }
}

/// Canonicalizes `f64` bits for SQL grouping equality (`-0.0 -> +0.0`, all `NaN` identical).
#[inline]
pub(crate) fn canonical_f64_bits(v: f64) -> u64 {
    if v.is_nan() {
        f64::NAN.to_bits()
    } else if v == 0.0 {
        0.0f64.to_bits()
    } else {
        v.to_bits()
    }
}

/// Downcasts an Arrow array to `$ty` and applies `$f` to `arr.value($idx)`.
macro_rules! downcast_prim {
    ($array:expr, $idx:expr, $ty:ty, $f:expr) => {
        $array
            .as_any()
            .downcast_ref::<$ty>()
            .map(|a| ($f)(a.value($idx)))
    };
}

/// Resolves an entire numeric [`VortexColumn`] segment into `out_vals` (`i64`)
/// and `out_valid` (`u8` `0`/`1`, populated only when `has_nulls == true`),
/// hoisting `VortexColumn` dispatch and `DictValuesCache::get_or_decode_prim`
/// outside the row loop.
///
/// Returns `Ok(has_nulls)`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails.
pub(crate) fn resolve_i64_segment(
    col: &VortexColumn,
    len: usize,
    dict_cache: &mut DictValuesCache,
    ctx: &mut ExecutionCtx,
    out_vals: &mut Vec<i64>,
    out_valid: &mut Vec<u8>,
) -> DataFusionResult<bool> {
    out_vals.clear();
    out_valid.clear();
    out_vals.reserve(len);
    match col {
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            ..
        } => {
            let off = *offset;
            macro_rules! resolve_prim_i64 {
                ($slice:expr, $conv:expr) => {{
                    let vals = &$slice[off..off + len];
                    if validity.all_true() {
                        for &v in vals {
                            out_vals.push(($conv)(v));
                        }
                        Ok(false)
                    } else {
                        out_valid.reserve(len);
                        let mut any_null = false;
                        for (r, &v) in vals.iter().enumerate() {
                            if validity.value(off + r) {
                                out_vals.push(($conv)(v));
                                out_valid.push(1);
                            } else {
                                out_vals.push(0);
                                out_valid.push(0);
                                any_null = true;
                            }
                        }
                        Ok(any_null)
                    }
                }};
            }
            match array.ptype() {
                PType::I8 => resolve_prim_i64!(array.as_slice::<i8>(), i64::from),
                PType::I16 => resolve_prim_i64!(array.as_slice::<i16>(), i64::from),
                PType::I32 => resolve_prim_i64!(array.as_slice::<i32>(), i64::from),
                PType::I64 => resolve_prim_i64!(array.as_slice::<i64>(), |v: i64| v),
                PType::U8 => resolve_prim_i64!(array.as_slice::<u8>(), i64::from),
                PType::U16 => resolve_prim_i64!(array.as_slice::<u16>(), i64::from),
                PType::U32 => resolve_prim_i64!(array.as_slice::<u32>(), i64::from),
                PType::U64 => resolve_prim_i64!(array.as_slice::<u64>(), u64::cast_signed),
                _ => {
                    out_vals.resize(len, 0);
                    if validity.all_true() {
                        Ok(false)
                    } else {
                        out_valid.reserve(len);
                        let mut any_null = false;
                        for r in 0..len {
                            let valid = validity.value(off + r);
                            out_valid.push(u8::from(valid));
                            any_null |= !valid;
                        }
                        Ok(any_null)
                    }
                }
            }
        }
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            offset,
            ..
        } => {
            let off = *offset;
            let cached = dict_cache.get_or_decode_prim(values, ctx)?;
            macro_rules! resolve_dict_i64 {
                ($dvals:expr, $conv:expr) => {{
                    if codes_validity.all_true() && cached.validity.all_true() {
                        visit_dict_codes(codes, off, len, ctx, |_, code| {
                            out_vals.push(($conv)($dvals[code]));
                        })?;
                        Ok(false)
                    } else {
                        out_valid.reserve(len);
                        let mut any_null = false;
                        visit_dict_codes(codes, off, len, ctx, |r, code| {
                            if codes_validity.value(off + r) && cached.validity.value(code) {
                                out_vals.push(($conv)($dvals[code]));
                                out_valid.push(1);
                            } else {
                                out_vals.push(0);
                                out_valid.push(0);
                                any_null = true;
                            }
                        })?;
                        Ok(any_null)
                    }
                }};
            }
            match cached.values.ptype() {
                PType::I8 => resolve_dict_i64!(cached.values.as_slice::<i8>(), i64::from),
                PType::I16 => resolve_dict_i64!(cached.values.as_slice::<i16>(), i64::from),
                PType::I32 => resolve_dict_i64!(cached.values.as_slice::<i32>(), i64::from),
                PType::I64 => resolve_dict_i64!(cached.values.as_slice::<i64>(), |v: i64| v),
                PType::U8 => resolve_dict_i64!(cached.values.as_slice::<u8>(), i64::from),
                PType::U16 => resolve_dict_i64!(cached.values.as_slice::<u16>(), i64::from),
                PType::U32 => resolve_dict_i64!(cached.values.as_slice::<u32>(), i64::from),
                PType::U64 => resolve_dict_i64!(cached.values.as_slice::<u64>(), u64::cast_signed),
                _ => {
                    out_vals.resize(len, 0);
                    out_valid.resize(len, 0);
                    Ok(len > 0)
                }
            }
        }
        VortexColumn::RunEnd {
            ends,
            values,
            values_validity,
            offset,
            ..
        } => {
            let off = *offset;
            let all_valid = values_validity.all_true();
            macro_rules! resolve_ree_i64 {
                ($slice:expr, $conv:expr) => {{
                    let vals = $slice;
                    if all_valid {
                        visit_run_ends(ends, off, len, |run_idx, _, run_len| {
                            out_vals.resize(out_vals.len() + run_len, ($conv)(vals[run_idx]));
                        });
                        Ok(false)
                    } else {
                        out_valid.reserve(len);
                        let mut any_null = false;
                        visit_run_ends(ends, off, len, |run_idx, _, run_len| {
                            if values_validity.value(run_idx) {
                                out_vals.resize(out_vals.len() + run_len, ($conv)(vals[run_idx]));
                                out_valid.resize(out_valid.len() + run_len, 1);
                            } else {
                                out_vals.resize(out_vals.len() + run_len, 0);
                                out_valid.resize(out_valid.len() + run_len, 0);
                                any_null = true;
                            }
                        });
                        Ok(any_null)
                    }
                }};
            }
            match values.ptype() {
                PType::I8 => resolve_ree_i64!(values.as_slice::<i8>(), i64::from),
                PType::I16 => resolve_ree_i64!(values.as_slice::<i16>(), i64::from),
                PType::I32 => resolve_ree_i64!(values.as_slice::<i32>(), i64::from),
                PType::I64 => resolve_ree_i64!(values.as_slice::<i64>(), |v: i64| v),
                PType::U8 => resolve_ree_i64!(values.as_slice::<u8>(), i64::from),
                PType::U16 => resolve_ree_i64!(values.as_slice::<u16>(), i64::from),
                PType::U32 => resolve_ree_i64!(values.as_slice::<u32>(), i64::from),
                PType::U64 => resolve_ree_i64!(values.as_slice::<u64>(), u64::cast_signed),
                _ => {
                    out_vals.resize(len, 0);
                    out_valid.resize(len, 0);
                    Ok(len > 0)
                }
            }
        }
        VortexColumn::Constant { scalar, .. } => {
            if let Some(v) = scalar_as_i64(scalar) {
                out_vals.resize(len, v);
                Ok(false)
            } else {
                out_vals.resize(len, 0);
                out_valid.resize(len, 0);
                Ok(len > 0)
            }
        }
        VortexColumn::OnPair { .. } => {
            out_vals.resize(len, 0);
            out_valid.resize(len, 0);
            Ok(len > 0)
        }
        VortexColumn::ArrowFallback { array, offset, .. } => {
            let off = *offset;
            if array.null_count() == 0 {
                for r in 0..len {
                    out_vals.push(read_arrow_i64(array.as_ref(), off + r).unwrap_or(0));
                }
                Ok(false)
            } else {
                out_valid.reserve(len);
                let mut any_null = false;
                for r in 0..len {
                    if let Some(v) = read_arrow_i64(array.as_ref(), off + r) {
                        out_vals.push(v);
                        out_valid.push(1);
                    } else {
                        out_vals.push(0);
                        out_valid.push(0);
                        any_null = true;
                    }
                }
                Ok(any_null)
            }
        }
    }
}

/// Resolves an entire unsigned numeric [`VortexColumn`] segment into `out_vals` (`u64`)
/// and `out_valid` (`u8` `0`/`1`, populated only when `has_nulls == true`), hoisting
/// `VortexColumn` dispatch and `DictValuesCache::get_or_decode_prim` outside the row loop.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails.
pub(crate) fn resolve_u64_segment(
    col: &VortexColumn,
    len: usize,
    dict_cache: &mut DictValuesCache,
    ctx: &mut ExecutionCtx,
    out_vals: &mut Vec<u64>,
    out_valid: &mut Vec<u8>,
) -> DataFusionResult<bool> {
    out_vals.clear();
    out_valid.clear();
    out_vals.reserve(len);
    match col {
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            ..
        } => {
            let off = *offset;
            if validity.all_true() {
                for r in 0..len {
                    out_vals.push(read_prim_u64(array, off + r).unwrap_or(0));
                }
                Ok(false)
            } else {
                out_valid.reserve(len);
                let mut any_null = false;
                for r in 0..len {
                    if validity.value(off + r) {
                        out_vals.push(read_prim_u64(array, off + r).unwrap_or(0));
                        out_valid.push(1);
                    } else {
                        out_vals.push(0);
                        out_valid.push(0);
                        any_null = true;
                    }
                }
                Ok(any_null)
            }
        }
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            offset,
            ..
        } => {
            let off = *offset;
            let cached = dict_cache.get_or_decode_prim(values, ctx)?;
            if codes_validity.all_true() && cached.validity.all_true() {
                visit_dict_codes(codes, off, len, ctx, |_, code| {
                    out_vals.push(read_prim_u64(&cached.values, code).unwrap_or(0));
                })?;
                Ok(false)
            } else {
                out_valid.reserve(len);
                let mut any_null = false;
                visit_dict_codes(codes, off, len, ctx, |r, code| {
                    if codes_validity.value(off + r)
                        && let Some(v) = cached.get_u64(code)
                    {
                        out_vals.push(v);
                        out_valid.push(1);
                    } else {
                        out_vals.push(0);
                        out_valid.push(0);
                        any_null = true;
                    }
                })?;
                Ok(any_null)
            }
        }
        VortexColumn::RunEnd {
            ends,
            values,
            values_validity,
            offset,
            ..
        } => {
            let off = *offset;
            if values_validity.all_true() {
                visit_run_ends(ends, off, len, |run_idx, _, run_len| {
                    let v = read_prim_u64(values, run_idx).unwrap_or(0);
                    out_vals.resize(out_vals.len() + run_len, v);
                });
                Ok(false)
            } else {
                out_valid.reserve(len);
                let mut any_null = false;
                visit_run_ends(ends, off, len, |run_idx, _, run_len| {
                    if values_validity.value(run_idx) {
                        let v = read_prim_u64(values, run_idx).unwrap_or(0);
                        out_vals.resize(out_vals.len() + run_len, v);
                        out_valid.resize(out_valid.len() + run_len, 1);
                    } else {
                        out_vals.resize(out_vals.len() + run_len, 0);
                        out_valid.resize(out_valid.len() + run_len, 0);
                        any_null = true;
                    }
                });
                Ok(any_null)
            }
        }
        VortexColumn::Constant { scalar, .. } => {
            if let Some(v) = scalar_as_u64(scalar) {
                out_vals.resize(len, v);
                Ok(false)
            } else {
                out_vals.resize(len, 0);
                out_valid.resize(len, 0);
                Ok(len > 0)
            }
        }
        VortexColumn::OnPair { .. } => {
            out_vals.resize(len, 0);
            out_valid.resize(len, 0);
            Ok(len > 0)
        }
        VortexColumn::ArrowFallback { array, offset, .. } => {
            let off = *offset;
            if array.null_count() == 0 {
                for r in 0..len {
                    out_vals.push(read_arrow_u64(array.as_ref(), off + r).unwrap_or(0));
                }
                Ok(false)
            } else {
                out_valid.reserve(len);
                let mut any_null = false;
                for r in 0..len {
                    if let Some(v) = read_arrow_u64(array.as_ref(), off + r) {
                        out_vals.push(v);
                        out_valid.push(1);
                    } else {
                        out_vals.push(0);
                        out_valid.push(0);
                        any_null = true;
                    }
                }
                Ok(any_null)
            }
        }
    }
}

/// Resolves an entire floating-point [`VortexColumn`] segment into `out_vals` (`f64`)
/// and `out_valid` (`u8` `0`/`1`, populated only when `has_nulls == true`), hoisting
/// `VortexColumn` dispatch and `DictValuesCache::get_or_decode_prim` outside the row loop.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails.
pub(crate) fn resolve_f64_segment(
    col: &VortexColumn,
    len: usize,
    dict_cache: &mut DictValuesCache,
    ctx: &mut ExecutionCtx,
    out_vals: &mut Vec<f64>,
    out_valid: &mut Vec<u8>,
) -> DataFusionResult<bool> {
    out_vals.clear();
    out_valid.clear();
    out_vals.reserve(len);
    match col {
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            ..
        } => {
            let off = *offset;
            if validity.all_true() {
                for r in 0..len {
                    out_vals.push(read_prim_f64(array, off + r).unwrap_or(0.0));
                }
                Ok(false)
            } else {
                out_valid.reserve(len);
                let mut any_null = false;
                for r in 0..len {
                    if validity.value(off + r) {
                        out_vals.push(read_prim_f64(array, off + r).unwrap_or(0.0));
                        out_valid.push(1);
                    } else {
                        out_vals.push(0.0);
                        out_valid.push(0);
                        any_null = true;
                    }
                }
                Ok(any_null)
            }
        }
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            offset,
            ..
        } => {
            let off = *offset;
            let cached = dict_cache.get_or_decode_prim(values, ctx)?;
            if codes_validity.all_true() && cached.validity.all_true() {
                visit_dict_codes(codes, off, len, ctx, |_, code| {
                    out_vals.push(read_prim_f64(&cached.values, code).unwrap_or(0.0));
                })?;
                Ok(false)
            } else {
                out_valid.reserve(len);
                let mut any_null = false;
                visit_dict_codes(codes, off, len, ctx, |r, code| {
                    if codes_validity.value(off + r)
                        && let Some(v) = cached.get_f64(code)
                    {
                        out_vals.push(v);
                        out_valid.push(1);
                    } else {
                        out_vals.push(0.0);
                        out_valid.push(0);
                        any_null = true;
                    }
                })?;
                Ok(any_null)
            }
        }
        VortexColumn::RunEnd {
            ends,
            values,
            values_validity,
            offset,
            ..
        } => {
            let off = *offset;
            if values_validity.all_true() {
                visit_run_ends(ends, off, len, |run_idx, _, run_len| {
                    let v = read_prim_f64(values, run_idx).unwrap_or(0.0);
                    out_vals.resize(out_vals.len() + run_len, v);
                });
                Ok(false)
            } else {
                out_valid.reserve(len);
                let mut any_null = false;
                visit_run_ends(ends, off, len, |run_idx, _, run_len| {
                    if values_validity.value(run_idx) {
                        let v = read_prim_f64(values, run_idx).unwrap_or(0.0);
                        out_vals.resize(out_vals.len() + run_len, v);
                        out_valid.resize(out_valid.len() + run_len, 1);
                    } else {
                        out_vals.resize(out_vals.len() + run_len, 0.0);
                        out_valid.resize(out_valid.len() + run_len, 0);
                        any_null = true;
                    }
                });
                Ok(any_null)
            }
        }
        VortexColumn::Constant { scalar, .. } => {
            if let Some(v) = scalar_as_f64(scalar) {
                out_vals.resize(len, v);
                Ok(false)
            } else {
                out_vals.resize(len, 0.0);
                out_valid.resize(len, 0);
                Ok(len > 0)
            }
        }
        VortexColumn::OnPair { .. } => {
            out_vals.resize(len, 0.0);
            out_valid.resize(len, 0);
            Ok(len > 0)
        }
        VortexColumn::ArrowFallback { array, offset, .. } => {
            let off = *offset;
            if array.null_count() == 0 {
                for r in 0..len {
                    out_vals.push(read_arrow_f64(array.as_ref(), off + r).unwrap_or(0.0));
                }
                Ok(false)
            } else {
                out_valid.reserve(len);
                let mut any_null = false;
                for r in 0..len {
                    if let Some(v) = read_arrow_f64(array.as_ref(), off + r) {
                        out_vals.push(v);
                        out_valid.push(1);
                    } else {
                        out_vals.push(0.0);
                        out_valid.push(0);
                        any_null = true;
                    }
                }
                Ok(any_null)
            }
        }
    }
}

/// Resolves validity flags (`0` = null, `1` = valid) for an entire [`VortexColumn`]
/// segment, hoisting dictionary lookup outside the row loop.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails.
pub(crate) fn resolve_valid_segment(
    col: &VortexColumn,
    len: usize,
    scratch: &mut WorkerScratch<'_>,
    out_valid: &mut Vec<u8>,
) -> DataFusionResult<()> {
    out_valid.clear();
    out_valid.reserve(len);
    match col {
        VortexColumn::Primitive {
            validity, offset, ..
        } => {
            let off = *offset;
            if validity.all_true() {
                out_valid.resize(len, 1);
            } else {
                for r in 0..len {
                    out_valid.push(u8::from(validity.value(off + r)));
                }
            }
        }
        VortexColumn::RunEnd {
            ends,
            values_validity,
            offset,
            ..
        } => {
            if values_validity.all_true() {
                out_valid.resize(len, 1);
            } else {
                visit_run_ends(ends, *offset, len, |run_idx, _, run_len| {
                    let b = u8::from(values_validity.value(run_idx));
                    out_valid.resize(out_valid.len() + run_len, b);
                });
            }
        }
        VortexColumn::Constant { scalar, .. } => {
            out_valid.resize(len, u8::from(!scalar.is_null()));
        }
        VortexColumn::OnPair { array, offset, .. } => {
            let cached = scratch.get_or_decode_str(array)?;
            let off = *offset;
            if cached.validity.all_true() {
                out_valid.resize(len, 1);
            } else {
                for r in 0..len {
                    out_valid.push(u8::from(cached.is_valid(off + r)));
                }
            }
        }
        VortexColumn::ArrowFallback { array, offset, .. } => {
            let off = *offset;
            if array.null_count() == 0 {
                out_valid.resize(len, 1);
            } else {
                for r in 0..len {
                    out_valid.push(u8::from(!array.is_null(off + r)));
                }
            }
        }
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            offset,
            ..
        } => {
            let off = *offset;
            if matches!(values.dtype(), DType::Utf8(_) | DType::Binary(_)) {
                let (cached, ctx, _) = scratch.get_or_decode_str_with_ctx(values)?;
                if codes_validity.all_true() && cached.validity.all_true() {
                    out_valid.resize(len, 1);
                } else {
                    visit_dict_codes(codes, off, len, ctx, |r, code| {
                        let ok = codes_validity.value(off + r) && cached.is_valid(code);
                        out_valid.push(u8::from(ok));
                    })?;
                }
            } else {
                let cached = scratch.dict_cache.get_or_decode_prim(values, scratch.ctx)?;
                if codes_validity.all_true() && cached.validity.all_true() {
                    out_valid.resize(len, 1);
                } else {
                    visit_dict_codes(codes, off, len, scratch.ctx, |r, code| {
                        let ok = codes_validity.value(off + r) && cached.is_valid(code);
                        out_valid.push(u8::from(ok));
                    })?;
                }
            }
        }
    }
    Ok(())
}

/// Reads element `idx` of a Vortex [`PrimitiveArray`] as signed `Option<i64>`.
#[inline]
fn read_prim_i64(array: &PrimitiveArray, idx: usize) -> Option<i64> {
    match array.ptype() {
        PType::I8 => Some(i64::from(array.as_slice::<i8>()[idx])),
        PType::I16 => Some(i64::from(array.as_slice::<i16>()[idx])),
        PType::I32 => Some(i64::from(array.as_slice::<i32>()[idx])),
        PType::I64 => Some(array.as_slice::<i64>()[idx]),
        PType::U8 => Some(i64::from(array.as_slice::<u8>()[idx])),
        PType::U16 => Some(i64::from(array.as_slice::<u16>()[idx])),
        PType::U32 => Some(i64::from(array.as_slice::<u32>()[idx])),
        PType::U64 => Some(array.as_slice::<u64>()[idx].cast_signed()),
        _ => None,
    }
}

/// Reads element `idx` of a Vortex [`PrimitiveArray`] as unsigned `Option<u64>`.
#[inline]
fn read_prim_u64(array: &PrimitiveArray, idx: usize) -> Option<u64> {
    match array.ptype() {
        PType::U8 => Some(u64::from(array.as_slice::<u8>()[idx])),
        PType::U16 => Some(u64::from(array.as_slice::<u16>()[idx])),
        PType::U32 => Some(u64::from(array.as_slice::<u32>()[idx])),
        PType::U64 => Some(array.as_slice::<u64>()[idx]),
        _ => read_prim_i64(array, idx).map(i64::cast_unsigned),
    }
}

/// Reads element `idx` of a Vortex [`PrimitiveArray`] as `Option<f64>`.
#[inline]
fn read_prim_f64(array: &PrimitiveArray, idx: usize) -> Option<f64> {
    match array.ptype() {
        PType::I8 => Some(f64::from(array.as_slice::<i8>()[idx])),
        PType::I16 => Some(f64::from(array.as_slice::<i16>()[idx])),
        PType::I32 => Some(f64::from(array.as_slice::<i32>()[idx])),
        PType::I64 => Some(array.as_slice::<i64>()[idx] as f64),
        PType::U8 => Some(f64::from(array.as_slice::<u8>()[idx])),
        PType::U16 => Some(f64::from(array.as_slice::<u16>()[idx])),
        PType::U32 => Some(f64::from(array.as_slice::<u32>()[idx])),
        PType::U64 => Some(array.as_slice::<u64>()[idx] as f64),
        PType::F32 => Some(f64::from(array.as_slice::<f32>()[idx])),
        PType::F64 => Some(array.as_slice::<f64>()[idx]),
        PType::F16 => None,
    }
}

/// Extracts a signed `i64` from a Vortex [`Scalar`] (unwrapping extension scalars).
#[inline]
fn scalar_as_i64(scalar: &Scalar) -> Option<i64> {
    if scalar.is_null() {
        return None;
    }
    scalar.as_primitive_opt()?.as_::<i64>()
}

/// Extracts an unsigned `u64` from a Vortex [`Scalar`] (unwrapping extension scalars).
#[inline]
fn scalar_as_u64(scalar: &Scalar) -> Option<u64> {
    if scalar.is_null() {
        return None;
    }
    scalar.as_primitive_opt()?.as_::<u64>()
}

/// Extracts an `f64` from a Vortex [`Scalar`] (unwrapping extension scalars).
#[inline]
fn scalar_as_f64(scalar: &Scalar) -> Option<f64> {
    if scalar.is_null() {
        return None;
    }
    let p = scalar.as_primitive_opt()?;
    p.as_::<f64>()
        .or_else(|| p.as_::<u64>().map(|v| v as f64))
        .or_else(|| p.as_::<i64>().map(|v| v as f64))
}

/// Extracts raw fixed-width key bits from a Vortex [`Scalar`] (unwrapping extension scalars).
#[inline]
fn scalar_as_fixed_bits(scalar: &Scalar, dt: &DataType) -> Option<u64> {
    if scalar.is_null() {
        return None;
    }
    if matches!(dt, DataType::Boolean) {
        return scalar.as_bool_opt()?.value().map(u64::from);
    }
    let p = scalar.as_primitive_opt()?;
    match dt {
        DataType::Int8 => p.as_::<i8>().map(|v| u64::from(v.cast_unsigned())),
        DataType::Int16 => p.as_::<i16>().map(|v| u64::from(v.cast_unsigned())),
        DataType::Int32 | DataType::Date32 => p.as_::<i32>().map(|v| u64::from(v.cast_unsigned())),
        DataType::Int64 | DataType::Date64 | DataType::Timestamp(_, _) => {
            p.as_::<i64>().map(i64::cast_unsigned)
        }
        DataType::UInt8 => p.as_::<u8>().map(u64::from),
        DataType::UInt16 => p.as_::<u16>().map(u64::from),
        DataType::UInt32 => p.as_::<u32>().map(u64::from),
        DataType::UInt64 => p.as_::<u64>(),
        DataType::Float32 => p.as_::<f32>().map(|v| u64::from(canonical_f32_bits(v))),
        DataType::Float64 => p.as_::<f64>().map(canonical_f64_bits),
        _ => None,
    }
}

/// Reads element `idx` of an Arrow [`Array`] as signed `Option<i64>`.
#[inline]
fn read_arrow_i64(array: &dyn arrow::array::Array, idx: usize) -> Option<i64> {
    if array.is_null(idx) {
        return None;
    }
    match array.data_type() {
        DataType::Int8 => downcast_prim!(array, idx, Int8Array, i64::from),
        DataType::Int16 => downcast_prim!(array, idx, Int16Array, i64::from),
        DataType::Int32 => downcast_prim!(array, idx, Int32Array, i64::from),
        DataType::Int64 => downcast_prim!(array, idx, Int64Array, |v| v),
        DataType::UInt8 => downcast_prim!(array, idx, UInt8Array, i64::from),
        DataType::UInt16 => downcast_prim!(array, idx, UInt16Array, i64::from),
        DataType::UInt32 => downcast_prim!(array, idx, UInt32Array, i64::from),
        DataType::UInt64 => downcast_prim!(array, idx, UInt64Array, u64::cast_signed),
        DataType::Date32 => downcast_prim!(array, idx, Date32Array, i64::from),
        DataType::Date64 => downcast_prim!(array, idx, Date64Array, |v| v),
        DataType::Timestamp(arrow::datatypes::TimeUnit::Second, _) => {
            downcast_prim!(array, idx, TimestampSecondArray, |v| v)
        }
        DataType::Timestamp(arrow::datatypes::TimeUnit::Millisecond, _) => {
            downcast_prim!(array, idx, TimestampMillisecondArray, |v| v)
        }
        DataType::Timestamp(arrow::datatypes::TimeUnit::Microsecond, _) => {
            downcast_prim!(array, idx, TimestampMicrosecondArray, |v| v)
        }
        DataType::Timestamp(arrow::datatypes::TimeUnit::Nanosecond, _) => {
            downcast_prim!(array, idx, TimestampNanosecondArray, |v| v)
        }
        _ => None,
    }
}

/// Reads element `idx` of an Arrow [`Array`] as unsigned `Option<u64>`.
#[inline]
fn read_arrow_u64(array: &dyn arrow::array::Array, idx: usize) -> Option<u64> {
    if array.is_null(idx) {
        return None;
    }
    match array.data_type() {
        DataType::UInt8 => downcast_prim!(array, idx, UInt8Array, u64::from),
        DataType::UInt16 => downcast_prim!(array, idx, UInt16Array, u64::from),
        DataType::UInt32 => downcast_prim!(array, idx, UInt32Array, u64::from),
        DataType::UInt64 => downcast_prim!(array, idx, UInt64Array, |v| v),
        _ => read_arrow_i64(array, idx).map(i64::cast_unsigned),
    }
}

/// Reads element `idx` of an Arrow [`Array`] as `Option<f64>`.
#[inline]
fn read_arrow_f64(array: &dyn arrow::array::Array, idx: usize) -> Option<f64> {
    if array.is_null(idx) {
        return None;
    }
    match array.data_type() {
        DataType::Float32 => downcast_prim!(array, idx, Float32Array, f64::from),
        DataType::Float64 => downcast_prim!(array, idx, Float64Array, |v| v),
        DataType::UInt64 => downcast_prim!(array, idx, UInt64Array, |v| v as f64),
        _ => read_arrow_i64(array, idx).map(|v| v as f64),
    }
}

/// Reads raw fixed-width key bits from element `idx` of an Arrow [`Array`].
#[inline]
fn read_arrow_fixed_bits(
    array: &dyn arrow::array::Array,
    idx: usize,
    dt: &DataType,
) -> Option<u64> {
    if array.is_null(idx) {
        return None;
    }
    match dt {
        DataType::Boolean => downcast_prim!(array, idx, BooleanArray, u64::from),
        DataType::Int8 => {
            downcast_prim!(array, idx, Int8Array, |v: i8| u64::from(v.cast_unsigned()))
        }
        DataType::Int16 => {
            downcast_prim!(array, idx, Int16Array, |v: i16| u64::from(
                v.cast_unsigned()
            ))
        }
        DataType::Int32 => {
            downcast_prim!(array, idx, Int32Array, |v: i32| u64::from(
                v.cast_unsigned()
            ))
        }
        DataType::Int64 => downcast_prim!(array, idx, Int64Array, i64::cast_unsigned),
        DataType::UInt8 => downcast_prim!(array, idx, UInt8Array, u64::from),
        DataType::UInt16 => downcast_prim!(array, idx, UInt16Array, u64::from),
        DataType::UInt32 => downcast_prim!(array, idx, UInt32Array, u64::from),
        DataType::UInt64 => downcast_prim!(array, idx, UInt64Array, |v| v),
        DataType::Date32 => {
            downcast_prim!(array, idx, Date32Array, |v: i32| u64::from(
                v.cast_unsigned()
            ))
        }
        DataType::Date64 => downcast_prim!(array, idx, Date64Array, i64::cast_unsigned),
        DataType::Float32 => {
            downcast_prim!(array, idx, Float32Array, |v| u64::from(canonical_f32_bits(
                v
            )))
        }
        DataType::Float64 => downcast_prim!(array, idx, Float64Array, canonical_f64_bits),
        DataType::Timestamp(_, _) => read_arrow_i64(array, idx).map(i64::cast_unsigned),
        _ => None,
    }
}

/// Reads an optional byte slice from an Arrow string or binary array at `idx`.
#[inline]
pub(crate) fn read_arrow_bytes(array: &dyn arrow::array::Array, idx: usize) -> Option<&[u8]> {
    if array.is_null(idx) {
        return None;
    }
    if let Some(a) = array.as_any().downcast_ref::<StringViewArray>() {
        Some(a.value(idx).as_bytes())
    } else if let Some(a) = array.as_any().downcast_ref::<StringArray>() {
        Some(a.value(idx).as_bytes())
    } else if let Some(a) = array.as_any().downcast_ref::<LargeStringArray>() {
        Some(a.value(idx).as_bytes())
    } else if let Some(a) = array.as_any().downcast_ref::<arrow::array::BinaryArray>() {
        Some(a.value(idx))
    } else if let Some(a) = array.as_any().downcast_ref::<LargeBinaryArray>() {
        Some(a.value(idx))
    } else if let Some(a) = array
        .as_any()
        .downcast_ref::<arrow::array::BinaryViewArray>()
    {
        Some(a.value(idx))
    } else {
        None
    }
}
