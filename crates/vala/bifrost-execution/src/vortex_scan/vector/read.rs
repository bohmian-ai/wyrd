//! Typed row and segment access over [`VortexColumn`] representations.

use arrow::array::{
    Array, DictionaryArray, LargeBinaryArray, LargeStringArray, StringArray, StringViewArray,
};
use arrow::datatypes::{
    ArrowDictionaryKeyType, DataType, Int8Type, Int16Type, Int32Type, Int64Type, UInt8Type,
    UInt16Type, UInt32Type, UInt64Type,
};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use vortex::array::ExecutionCtx;
use vortex::array::arrays::PrimitiveArray;
use vortex::dtype::{DType, PType};
use vortex::encodings::fastlanes::{FL_CHUNK_SIZE, unpack_primitive_chunks};

mod scalar;

pub(super) use self::scalar::{read_arrow_i64, read_prim_f64, read_prim_i64, read_prim_u64};
pub(crate) use self::scalar::{
    read_f64_col_row, read_i64_col_row, read_u64_col_row, resolve_u64_segment,
};

use super::DictCodes;

/// Resolves a dictionary-encoded Arrow array entry at `row` into its borrowed
/// values array and optional values index (`None` when the key at `row` is null).
///
/// Dispatches across all 8 Arrow integer dictionary key types (`Int8`..`Int64`,
/// `UInt8`..`UInt64`) without cloning the underlying values `Arc`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] if `array` does not match its declared
/// dictionary key type, or [`DataFusionError::Execution`] if `array` is not a
/// dictionary array, uses an unsupported key type, or holds a negative key index.
#[inline]
pub(crate) fn resolve_arrow_dict_entry(
    array: &dyn Array,
    row: usize,
) -> DataFusionResult<(&dyn Array, Option<usize>)> {
    fn resolve_typed<K: ArrowDictionaryKeyType>(
        array: &dyn Array,
        row: usize,
    ) -> DataFusionResult<(&dyn Array, Option<usize>)>
    where
        K::Native: TryInto<usize>,
    {
        let dict = array
            .as_any()
            .downcast_ref::<DictionaryArray<K>>()
            .ok_or_else(|| {
                DataFusionError::Internal("dictionary array key-type mismatch".to_owned())
            })?;
        let values = dict.values().as_ref();
        if dict.is_null(row) {
            return Ok((values, None));
        }
        let idx =
            dict.keys().value(row).try_into().map_err(|_| {
                DataFusionError::Execution("negative dictionary key index".to_owned())
            })?;
        Ok((values, Some(idx)))
    }

    let DataType::Dictionary(key_type, _) = array.data_type() else {
        return Err(DataFusionError::Execution(format!(
            "expected dictionary array, got {:?}",
            array.data_type()
        )));
    };
    match key_type.as_ref() {
        DataType::Int8 => resolve_typed::<Int8Type>(array, row),
        DataType::Int16 => resolve_typed::<Int16Type>(array, row),
        DataType::Int32 => resolve_typed::<Int32Type>(array, row),
        DataType::Int64 => resolve_typed::<Int64Type>(array, row),
        DataType::UInt8 => resolve_typed::<UInt8Type>(array, row),
        DataType::UInt16 => resolve_typed::<UInt16Type>(array, row),
        DataType::UInt32 => resolve_typed::<UInt32Type>(array, row),
        DataType::UInt64 => resolve_typed::<UInt64Type>(array, row),
        other => Err(DataFusionError::Execution(format!(
            "unsupported dictionary key type: {other:?}"
        ))),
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
    match codes.as_unwrapped() {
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
        DictCodes::Charged { .. } => unreachable!("as_unwrapped peels Charged"),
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
pub(super) fn read_prim_code(codes: &PrimitiveArray, idx: usize) -> usize {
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

#[cfg(test)]
mod flat_dict_read_tests;
