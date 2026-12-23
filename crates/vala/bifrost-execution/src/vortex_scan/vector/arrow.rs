//! Arrow slice conversion, run-end conversion, and decoded payload-bound
//! helpers for [`VortexColumn`] segments.

use std::sync::Arc;

use arrow::array::{ArrayRef, PrimitiveBuilder};
use arrow::datatypes::{
    ArrowPrimitiveType, DataType, Float32Type, Float64Type, Int8Type, Int16Type, Int32Type,
    Int64Type, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryReservation;
use vortex::array::IntoArray as _;
use vortex::array::arrays::ConstantArray;
use vortex::arrow::ExecuteArrowExt as _;

use super::{DictCodes, VortexColumn, visit_dict_codes, visit_run_ends};
use crate::vortex_scan::dict_eval::{COMPACT_NULL_ID, CompactedDict};

/// Returns `true` for Arrow string or binary data types.
#[inline]
pub(crate) const fn is_str_or_bin_type(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    )
}

/// Remaps a compacted dictionary slice `offset..offset + len` into an Arrow [`ArrayRef`].
///
/// # Errors
///
/// Returns a [`DataFusionError`] if code visitation or Arrow conversion fails.
fn compacted_dict_to_arrow_slice(
    codes: &DictCodes,
    codes_validity: &vortex::mask::Mask,
    comp: &CompactedDict,
    offset: usize,
    len: usize,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<ArrayRef> {
    let remap = comp.remap.as_slice();
    let mut remapped_codes = Vec::with_capacity(len);
    let mut valid_bits = Vec::with_capacity(len);
    let mut any_null = false;
    visit_dict_codes(codes, offset, len, ctx, |r, code| {
        if codes_validity.value(offset + r) {
            let cid = remap[code];
            if cid == COMPACT_NULL_ID {
                remapped_codes.push(0u32);
                valid_bits.push(false);
                any_null = true;
            } else {
                remapped_codes.push(cid);
                valid_bits.push(true);
            }
        } else {
            remapped_codes.push(0u32);
            valid_bits.push(false);
            any_null = true;
        }
    })?;
    let validity = if any_null {
        vortex::array::validity::Validity::from_iter(valid_bits)
    } else {
        vortex::array::validity::Validity::NonNullable
    };
    let codes_arr = vortex::array::arrays::PrimitiveArray::new(
        vortex::buffer::Buffer::from(remapped_codes),
        validity,
    )
    .into_array();
    let dict = vortex::array::arrays::DictArray::try_new(codes_arr, comp.unique_values.clone())
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    dict.into_array()
        .execute_arrow(None, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))
}

/// Builds a `len`-row Arrow primitive array directly from already-decoded
/// `RunEnd` `ends`, `values`, and `values_validity` without calling
/// `RunEndSliceKernel` or `execute_arrow` on the full source.
fn build_arrow_run_end_typed<T: ArrowPrimitiveType>(
    ends: &vortex::array::arrays::PrimitiveArray,
    vals: &[T::Native],
    values_validity: &vortex::mask::Mask,
    offset: usize,
    len: usize,
) -> ArrayRef {
    if values_validity.all_true() {
        let mut out = Vec::with_capacity(len);
        visit_run_ends(ends, offset, len, |run_idx, _row_start, run_len| {
            out.resize(out.len().saturating_add(run_len), vals[run_idx]);
        });
        Arc::new(arrow::array::PrimitiveArray::<T>::from_iter_values(out))
    } else {
        let mut builder = PrimitiveBuilder::<T>::with_capacity(len);
        visit_run_ends(ends, offset, len, |run_idx, _row_start, run_len| {
            if values_validity.value(run_idx) {
                builder.append_value_n(vals[run_idx], run_len);
            } else {
                builder.append_nulls(run_len);
            }
        });
        Arc::new(builder.finish())
    }
}

/// Converts a decoded [`VortexColumn::RunEnd`] slice into an Arrow [`ArrayRef`]
/// without executing `source` across unrequested rows.
fn run_end_to_arrow_slice(
    ends: &vortex::array::arrays::PrimitiveArray,
    values: &vortex::array::arrays::PrimitiveArray,
    values_validity: &vortex::mask::Mask,
    span: (usize, usize),
    fallback: (&vortex::array::ArrayRef, usize),
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<ArrayRef> {
    use vortex::dtype::PType;
    let (offset, len) = span;
    let (source, source_offset) = fallback;
    match values.ptype() {
        PType::I8 => Ok(build_arrow_run_end_typed::<Int8Type>(
            ends,
            values.as_slice::<i8>(),
            values_validity,
            offset,
            len,
        )),
        PType::I16 => Ok(build_arrow_run_end_typed::<Int16Type>(
            ends,
            values.as_slice::<i16>(),
            values_validity,
            offset,
            len,
        )),
        PType::I32 => Ok(build_arrow_run_end_typed::<Int32Type>(
            ends,
            values.as_slice::<i32>(),
            values_validity,
            offset,
            len,
        )),
        PType::I64 => Ok(build_arrow_run_end_typed::<Int64Type>(
            ends,
            values.as_slice::<i64>(),
            values_validity,
            offset,
            len,
        )),
        PType::U8 => Ok(build_arrow_run_end_typed::<UInt8Type>(
            ends,
            values.as_slice::<u8>(),
            values_validity,
            offset,
            len,
        )),
        PType::U16 => Ok(build_arrow_run_end_typed::<UInt16Type>(
            ends,
            values.as_slice::<u16>(),
            values_validity,
            offset,
            len,
        )),
        PType::U32 => Ok(build_arrow_run_end_typed::<UInt32Type>(
            ends,
            values.as_slice::<u32>(),
            values_validity,
            offset,
            len,
        )),
        PType::U64 => Ok(build_arrow_run_end_typed::<UInt64Type>(
            ends,
            values.as_slice::<u64>(),
            values_validity,
            offset,
            len,
        )),
        PType::F32 => Ok(build_arrow_run_end_typed::<Float32Type>(
            ends,
            values.as_slice::<f32>(),
            values_validity,
            offset,
            len,
        )),
        PType::F64 => Ok(build_arrow_run_end_typed::<Float64Type>(
            ends,
            values.as_slice::<f64>(),
            values_validity,
            offset,
            len,
        )),
        PType::F16 => {
            let sliced = if source_offset == 0 && len == source.len() {
                source.clone()
            } else {
                source
                    .slice(source_offset..source_offset + len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            sliced
                .execute_arrow(None, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))
        }
    }
}

/// Converts one [`VortexColumn`] segment slice into an Arrow [`ArrayRef`] cast to
/// `target_type` for columns no typed lane reads.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if Arrow conversion or casting fails.
pub(crate) fn vortex_col_to_arrow_slice(
    col: &VortexColumn,
    target_type: &DataType,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<ArrayRef> {
    let raw = vortex_col_to_arrow_raw(col, ctx)?;
    if raw.data_type() == target_type {
        Ok(raw)
    } else {
        arrow::compute::cast(&raw, target_type)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
    }
}

/// Converts one [`VortexColumn`] segment slice into Arrow in the array's
/// preferred Arrow type, without casting. Callers that govern memory admit
/// the decode with [`vortex_col_decode_payload_bound`] first and then charge
/// any cast to their target type separately.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if slicing or Arrow conversion fails.
pub(crate) fn vortex_col_to_arrow_raw(
    col: &VortexColumn,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<ArrayRef> {
    Ok(match col {
        VortexColumn::ArrowFallback { array, offset, len } => array.slice(*offset, *len),
        VortexColumn::OnPair { array, offset, len } => {
            let sliced = if *offset == 0 && *len == array.len() {
                array.clone()
            } else {
                array
                    .slice(*offset..*offset + *len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            sliced
                .execute_arrow(None, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        }
        VortexColumn::Primitive {
            array, offset, len, ..
        } => {
            let full = array.clone().into_array();
            let sliced = if *offset == 0 && *len == full.len() {
                full
            } else {
                full.slice(*offset..*offset + *len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            sliced
                .execute_arrow(None, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        }
        VortexColumn::PackedPrimitive {
            array, offset, len, ..
        } => {
            let sliced = if *offset == 0 && *len == array.len() {
                array.clone()
            } else {
                array
                    .slice(*offset..*offset + *len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            sliced
                .execute_arrow(None, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        }
        VortexColumn::RunEnd {
            ends,
            values,
            values_validity,
            offset,
            len,
            source,
            source_offset,
        } => run_end_to_arrow_slice(
            ends,
            values,
            values_validity,
            (*offset, *len),
            (source, *source_offset),
            ctx,
        )?,
        VortexColumn::Constant { scalar, len } => {
            let c = ConstantArray::new(scalar.clone(), *len).into_array();
            c.execute_arrow(None, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        }
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            compacted,
            offset,
            len,
        } => {
            if let Some(comp) = compacted {
                compacted_dict_to_arrow_slice(codes, codes_validity, comp, *offset, *len, ctx)?
            } else {
                let codes_arr = codes.to_array_ref();
                let sliced_codes = if *offset == 0 && *len == codes_arr.len() {
                    codes_arr
                } else {
                    codes_arr
                        .slice(*offset..*offset + *len)
                        .map_err(|e| DataFusionError::External(Box::new(e)))?
                };
                let dict = vortex::array::arrays::DictArray::try_new(sliced_codes, values.clone())
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                dict.into_array()
                    .execute_arrow(None, ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            }
        }
    })
}

/// Upper bound of the variable-length payload bytes that
/// [`vortex_col_to_arrow_raw`] allocates for `col` beyond one 16-byte view
/// slot plus validity per row, computed before anything is decoded.
///
/// An `OnPair` slice decodes into fresh buffers bounded by
/// [`vortex_array_decode_payload_bound`]. Arrow fallback slices are
/// zero-copy and constants adopt their scalar buffer, so they and every
/// fixed-width primitive decode add no payload. Dictionary columns are
/// rejected: their entries are judged once through the shared dictionary
/// path. Reading an `OnPair` bound charges its staged lengths to
/// `reservation` and leaves them charged, because decoding materializes them
/// again; the caller resizes `reservation` to the decoded footprint after
/// [`vortex_col_to_arrow_raw`] returns.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if `col` is dictionary-encoded, the pool
/// refuses the staged lengths, or the `OnPair` bound cannot be read.
pub(crate) fn vortex_col_decode_payload_bound(
    col: &VortexColumn,
    reservation: &MemoryReservation,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<usize> {
    match col {
        VortexColumn::OnPair { array, offset, len } => {
            vortex_array_decode_payload_bound(array, *offset..*offset + *len, reservation, ctx)?
                .ok_or_else(|| {
                    DataFusionError::Internal("OnPair column without OnPair array".to_owned())
                })
        }
        VortexColumn::Dict { .. } => Err(DataFusionError::Internal(
            "dictionary column has no plain decode bound".to_owned(),
        )),
        _ => Ok(0),
    }
}

/// Decoded string payload of `rows` of a compressed `array`, bounded without
/// decompressing it: exact for `OnPair` plus the decoder's trailing token
/// padding, read from the stored `uncompressed_lengths`, and
/// [`opaque_payload_bound`] otherwise. A dictionary is bounded by its values.
/// Returns `None` when decoding allocates no payload. The `OnPair` lengths may
/// themselves be compressed, so their primitive footprint (values plus
/// validity) is charged to `reservation` before they execute, and what the
/// decoder allocates besides its output is charged after
/// ([`onpair_decode_scratch_bytes`](crate::vortex_scan::onpair_decode_scratch_bytes)).
/// Compressed lengths decode whole physical chunks or pages around
/// even a one-row slice, and their page boundaries are not exposed, so a
/// compressed lengths child is additionally charged its whole canonical
/// footprint; already canonical lengths slice zero-copy, and a slice of all
/// rows decodes exactly once, so neither adds anything.
/// `OnPair` canonicalization materializes those lengths
/// again while building the payload and views, so the charge stays held on
/// return; the caller releases it by resizing `reservation` to the decoded
/// Arrow footprint once decoding finishes.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if the pool refuses the staged lengths,
/// slicing or executing them fails, or a length is negative or overflows.
pub(crate) fn vortex_array_decode_payload_bound(
    array: &vortex::array::ArrayRef,
    rows: std::ops::Range<usize>,
    reservation: &MemoryReservation,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<Option<usize>> {
    use vortex::array::arrays::dict::DictArraySlotsExt as _;
    use vortex::array::dtype::DType;
    use vortex_onpair::{OnPair, OnPairArraySlotsExt as _};
    if let Some(dict) = array.as_opt::<vortex::array::arrays::Dict>() {
        let values = super::unwrap_shared(dict.values().clone());
        return vortex_array_decode_payload_bound(&values, 0..values.len(), reservation, ctx);
    }
    let Some(onpair) = array.as_opt::<OnPair>() else {
        return Ok(Some(opaque_payload_bound(array)).filter(|&bytes| bytes > 0));
    };
    let lengths = onpair.uncompressed_lengths().clone();
    let width = match lengths.dtype() {
        DType::Primitive(pt, _) => pt.byte_width(),
        _ => size_of::<u64>(),
    };
    let canonical = |n: usize| n.saturating_mul(width).saturating_add(n.div_ceil(8));
    let whole = rows.len() == lengths.len();
    let physical = if whole
        || lengths
            .as_opt::<vortex::array::arrays::Primitive>()
            .is_some()
    {
        0
    } else {
        canonical(lengths.len())
    };
    reservation.try_grow(canonical(rows.len()).saturating_add(physical))?;
    let payload = lengths
        .slice(rows)
        .and_then(|l| l.execute::<vortex::array::arrays::PrimitiveArray>(ctx))
        .map_err(|e| DataFusionError::External(Box::new(e)))
        .map(|l| crate::vortex_scan::sum_primitive_lengths(&l.as_view()))?
        .ok_or_else(|| {
            DataFusionError::Execution(
                "string uncompressed lengths are negative or overflow".to_owned(),
            )
        })?;
    reservation.try_grow(crate::vortex_scan::onpair_decode_scratch_bytes(
        onpair, payload,
    ))?;
    Ok(Some(payload.saturating_add(vortex_onpair::MAX_TOKEN_SIZE)))
}

/// Upper bound of the string payload the generic decode of `array` allocates:
/// the offsets of a `VarBin` that stores them compressed, zero for other
/// encodings whose decode shares the stored bytes, and eight times
/// the encoded size for any encoding this engine has no kernel for, the same
/// expansion every other generic decode estimate assumes.
pub(super) fn opaque_payload_bound(array: &vortex::array::ArrayRef) -> usize {
    use vortex::array::arrays::chunked::ChunkedArrayExt as _;
    use vortex::array::arrays::dict::DictArraySlotsExt as _;
    use vortex::array::arrays::slice::SliceArraySlotsExt as _;
    use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
    use vortex::array::arrays::{Chunked, Constant, Dict, Primitive, Slice, VarBin, VarBinView};
    use vortex::array::dtype::DType;
    if !matches!(array.dtype(), DType::Utf8(_) | DType::Binary(_)) {
        return 0;
    }
    let array = super::unwrap_shared(array.clone());
    if let Some(slice) = array.as_opt::<Slice>() {
        return opaque_payload_bound(slice.child());
    }
    if let Some(dict) = array.as_opt::<Dict>() {
        return opaque_payload_bound(dict.values());
    }
    if let Some(chunked) = array.as_opt::<Chunked>() {
        return chunked
            .iter_chunks()
            .map(opaque_payload_bound)
            .fold(0, usize::saturating_add);
    }
    if let Some(strings) = array.as_opt::<VarBin>() {
        let offsets = strings.offsets();
        return match offsets.dtype() {
            DType::Primitive(ptype, _) if !offsets.is::<Primitive>() => {
                offsets.len().saturating_mul(ptype.byte_width())
            }
            _ => 0,
        };
    }
    if array.as_opt::<VarBinView>().is_some() || array.as_opt::<Constant>().is_some() {
        return 0;
    }
    usize::try_from(array.nbytes())
        .unwrap_or(usize::MAX)
        .saturating_mul(8)
}

/// Tests that slicing a Vortex key column to Arrow narrows run-end and
/// dictionary encodings to the requested rows without executing the full
/// column.
#[cfg(test)]
mod slice_tests {
    use arrow::array::{Array as _, Int32Array, StringArray};
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, RunEnd, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::mask::Mask;

    use super::*;

    #[test]
    fn vortex_col_to_arrow_slice_narrows_run_end_and_dict_without_full_exec() {
        let session = crate::vortex_scan::oracle_vortex_session();
        let mut ctx = session.create_execution_ctx();
        let ends = PrimitiveArray::from_iter([3_u64, 7, 10]);
        let vals = PrimitiveArray::from_iter([10_i32, -20, 30]);
        let ree_src = RunEnd::try_new(
            ends.clone().into_array(),
            vals.clone().into_array(),
            &mut ctx,
        )
        .expect("ree")
        .into_array();
        let ree_col = VortexColumn::RunEnd {
            ends,
            values: vals,
            values_validity: Mask::AllTrue(3),
            offset: 2,
            len: 4,
            source: ree_src,
            source_offset: 2,
        };
        let arrow_ree =
            vortex_col_to_arrow_slice(&ree_col, &DataType::Int32, &mut ctx).expect("ree");
        let i32_arr = arrow_ree
            .as_any()
            .downcast_ref::<Int32Array>()
            .expect("i32");
        assert_eq!(i32_arr.values(), &[10, -20, -20, -20]);

        let codes = PrimitiveArray::from_iter([0_u32, 1, 2, 0, 1]).into_array();
        let dict_vals = VarBinViewArray::from_iter_str(["a", "b", "c"]).into_array();
        let _dict_check = DictArray::try_new(codes.clone(), dict_vals.clone()).expect("dict");
        let dict_col = VortexColumn::Dict {
            codes: DictCodes::Packed(codes),
            codes_validity: Mask::AllTrue(5),
            values: dict_vals,
            compacted: None,
            offset: 1,
            len: 3,
        };
        let arrow_dict =
            vortex_col_to_arrow_slice(&dict_col, &DataType::Utf8, &mut ctx).expect("dict arrow");
        let str_arr = arrow_dict
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("utf8");
        let got: Vec<&str> = (0..str_arr.len()).map(|i| str_arr.value(i)).collect();
        assert_eq!(got, vec!["b", "c", "a"]);
        let _ = Validity::NonNullable;
    }

    /// Bitpacks primitive `lengths` so slicing them decodes whole chunks.
    ///
    /// # Panics
    ///
    /// Panics if `lengths` cannot be decoded or bitpacked.
    fn bitpacked(
        lengths: &vortex::array::ArrayRef,
        ctx: &mut vortex::array::ExecutionCtx,
    ) -> vortex::array::ArrayRef {
        use vortex::encodings::fastlanes::bitpack_compress::bitpack_encode;
        let prim = lengths
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .expect("lengths");
        bitpack_encode(&prim, 6, None, ctx)
            .expect("bitpack")
            .into_array()
    }

    /// A two-row slice of `OnPair` strings whose uncompressed lengths
    /// are bitpacked charges the lengths child's whole canonical decode before
    /// executing it: a pool one byte short refuses with nothing reserved, and
    /// an exact pool returns the slice's payload plus token padding.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or a charge, refusal, or bound differs.
    #[test]
    fn decode_payload_bound_charges_compressed_length_pages() {
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryConsumer, MemoryPool};
        use vortex_onpair::{OnPair, OnPairArraySlotsExt as _};

        let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
        let strs: Vec<String> = (0..3000).map(|i| "ab".repeat(i % 20 + 1)).collect();
        let vbv = VarBinViewArray::from_iter_str(strs.iter().map(String::as_str)).into_array();
        let op = vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), &mut ctx)
            .expect("onpair");
        let op = op.as_opt::<OnPair>().expect("onpair view");
        let onpair = OnPair::try_new(
            vbv.dtype().clone(),
            op.dict_bytes_handle().clone(),
            op.dict_offsets().clone(),
            op.codes().clone(),
            op.codes_offsets().clone(),
            bitpacked(op.uncompressed_lengths(), &mut ctx),
            Validity::NonNullable,
        )
        .expect("rebuild onpair");
        let rows = 5..7;
        let payload = strs[rows.clone()].iter().map(String::len).sum::<usize>();
        let array = onpair.into_array();
        let lengths = array
            .as_opt::<OnPair>()
            .expect("onpair")
            .uncompressed_lengths()
            .clone();
        let vortex::dtype::DType::Primitive(ptype, _) = lengths.dtype() else {
            panic!("primitive lengths");
        };
        let width = ptype.byte_width();
        let charge = 2 * width + 1 + 3000 * width + 3000_usize.div_ceil(8);
        let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(charge - 1));
        let res = MemoryConsumer::new("tight").register(&tight);
        let refused = vortex_array_decode_payload_bound(&array, rows.clone(), &res, &mut ctx);
        assert!(matches!(
            refused,
            Err(DataFusionError::ResourcesExhausted(_))
        ));
        assert_eq!(tight.reserved(), 0);
        let exact: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(charge));
        let res = MemoryConsumer::new("exact").register(&exact);
        let bound = vortex_array_decode_payload_bound(&array, rows.clone(), &res, &mut ctx);
        let want = payload + vortex_onpair::MAX_TOKEN_SIZE;
        assert_eq!(bound.expect("bound"), Some(want));
        assert_eq!(exact.reserved(), charge);
    }

    /// Decoding a whole `OnPair` array charges the token table the decoder
    /// expands: a pool that only fits the lengths refuses.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or a charge or refusal differs.
    #[test]
    fn decode_payload_bound_charges_the_token_table() {
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryConsumer, MemoryPool};
        use vortex_onpair::{OnPair, OnPairArraySlotsExt as _};

        let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
        let strs: Vec<String> = (0..3000).map(|i| format!("item-{i}")).collect();
        let plain = VarBinViewArray::from_iter_str(strs.iter().map(String::as_str)).into_array();
        let array =
            vortex_onpair::onpair_compress(&plain, vortex_onpair::Config::default(), &mut ctx)
                .expect("onpair");
        let onpair = array.as_opt::<OnPair>().expect("onpair view");
        let tokens = onpair.dict_offsets().len() - 1;
        assert!(onpair.codes().len() >= tokens);
        let table = tokens * (vortex_onpair::MAX_TOKEN_SIZE + 1);
        let vortex::dtype::DType::Primitive(ptype, _) = onpair.uncompressed_lengths().dtype()
        else {
            panic!("primitive lengths");
        };
        let lengths = 3000 * ptype.byte_width() + 3000_usize.div_ceil(8);
        let mut charge = |bytes: usize| {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(bytes));
            let res = MemoryConsumer::new("table").register(&pool);
            vortex_array_decode_payload_bound(&array, 0..3000, &res, &mut ctx)
                .map(|_| pool.reserved())
        };
        assert!(matches!(
            charge(lengths + table - 1),
            Err(DataFusionError::ResourcesExhausted(_))
        ));
        assert_eq!(charge(lengths + table).expect("fits"), lengths + table);
    }

    /// Strings in an encoding this engine has no kernel for decode exactly
    /// through the generic path, alone or as dictionary values, and every
    /// charge taken first covers the decoded payload.
    ///
    /// # Panics
    ///
    /// Panics if a bound is below the decoded payload, a refusal is not a
    /// resources error, or decoded strings differ.
    #[test]
    fn strings_without_a_kernel_decode_generically_and_charged() {
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryConsumer, MemoryPool};
        use vortex::encodings::fsst::{fsst_compress, fsst_train_compressor};

        let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
        let strs: Vec<String> = (0..3000).map(|i| "abcdefgh".repeat(i % 20 + 1)).collect();
        let payload: usize = strs.iter().map(String::len).sum();
        let plain = VarBinViewArray::from_iter_str(strs.iter().map(String::as_str)).into_array();
        let compressor = fsst_train_compressor(&plain, &mut ctx).expect("train");
        let opaque = fsst_compress(&plain, &compressor, &mut ctx)
            .expect("compress")
            .into_array();
        let codes = PrimitiveArray::from_iter(0..3000_u32).into_array();
        let dict = DictArray::try_new(codes, opaque.clone())
            .expect("dict")
            .into_array();
        assert!(usize::try_from(opaque.nbytes()).expect("bytes") < payload);

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
        let res = MemoryConsumer::new("opaque").register(&pool);
        assert!(super::super::vortex_column_decode_bound(&opaque) >= payload);
        for array in [&opaque, &dict] {
            let bound = vortex_array_decode_payload_bound(array, 0..3000, &res, &mut ctx)
                .expect("bound")
                .expect("the decode allocates");
            assert!(bound >= payload, "{bound} below {payload}");
        }
        assert_eq!(opaque_payload_bound(&plain), 0);

        let batch = vortex::array::arrays::StructArray::from_fields(&[("s", opaque)])
            .expect("struct")
            .into_array();
        let peel = |bytes: usize, ctx: &mut vortex::array::ExecutionCtx| {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(bytes));
            let mut admit = crate::resources::memory::TrackedReservation::new("peel", &pool);
            let batch = vortex_datafusion::VortexScanBatch::Vortex(batch.clone());
            super::super::peel_scan_batch_admitted(batch, &[0], &mut admit, ctx)
        };
        assert!(matches!(
            peel(payload, &mut ctx),
            Err(DataFusionError::ResourcesExhausted(_))
        ));
        let segments = peel(1 << 24, &mut ctx).expect("generic decode");
        let decoded = vortex_col_to_arrow_slice(
            &segments[0].columns[0],
            &arrow::datatypes::DataType::Utf8,
            &mut ctx,
        )
        .expect("arrow");
        let decoded = decoded
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("strings");
        assert!(decoded.iter().flatten().eq(strs.iter().map(String::as_str)));
    }
}
