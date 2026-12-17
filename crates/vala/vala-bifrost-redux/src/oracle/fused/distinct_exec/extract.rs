//! Tile-level column value extraction into engine key, distinct-argument, and
//! rider words without probe-time dictionary string decoding.

use std::collections::HashMap;
use std::ops::Range;

use arrow::array::{
    Array, ArrayRef, BinaryArray, BinaryViewArray, BooleanArray, Date32Array, Date64Array,
    Decimal128Array, DictionaryArray, Float32Array, Float64Array, Int8Array, Int16Array,
    Int32Array, Int64Array, LargeBinaryArray, LargeStringArray, StringArray, StringViewArray,
    TimestampMicrosecondArray, TimestampMillisecondArray, TimestampNanosecondArray,
    TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
};
use arrow::buffer::NullBuffer;
use arrow::datatypes::{
    DataType, Int8Type, Int16Type, Int32Type, Int64Type, TimeUnit, UInt8Type, UInt16Type,
    UInt32Type, UInt64Type,
};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use vortex::encodings::fastlanes::TileValidity;

use crate::oracle::engine::distinct::SingleArgPairLayout;
use crate::oracle::engine::key::{CodeRepresentative, FingerprintKeys};
use crate::oracle::engine::{MINCODE_NONE, RecordDesc, SlotKind, float4_pl, float8_pl};
use crate::oracle::fused::memory::FusedReservation;
use crate::oracle::fused::merge::RiderKind;
use crate::oracle::vortex_scan::prepared_lanes::dict::{
    PreparedDictCodeTile, PreparedDictLane, PreparedFingerprintTile,
};
use crate::oracle::vortex_scan::prepared_lanes::{PreparedPrimitiveTile, tile_row_valid};

use super::plan::{DistinctEngineLayout, GroupColRep, RiderPlan, WorkerTextRegistry};
use super::spec::DistinctValKind;

/// Decoded 1,024-row view over one column inside the current tile.
pub(super) enum TileColView<'a> {
    /// Prepared primitive tile.
    Primitive(PreparedPrimitiveTile<'a>),
    /// Prepared dictionary code tile paired with its lane binding (zero text decode).
    DictCodes {
        tile: PreparedDictCodeTile<'a>,
        lane: &'a PreparedDictLane,
        part_id: u32,
    },
    /// Prepared dictionary 128-bit fingerprint tile (zero text decode).
    DictFingerprints { tile: PreparedFingerprintTile<'a> },
    /// Fallback Arrow array slice for unsupported encodings or non-dict strings.
    Arrow {
        arr: &'a dyn Array,
        offset: usize,
        ancestor_valid: &'a [bool],
    },
}

/// Extracts signed `i64` from a prepared primitive tile at `row`, or `None` if SQL NULL.
pub(crate) fn prim_tile_i64(tile: &PreparedPrimitiveTile<'_>, row: usize) -> Option<i64> {
    match tile {
        PreparedPrimitiveTile::I8(t) => {
            tile_row_valid(t.validity, row).then(|| i64::from(t.values[row]))
        }
        PreparedPrimitiveTile::I16(t) => {
            tile_row_valid(t.validity, row).then(|| i64::from(t.values[row]))
        }
        PreparedPrimitiveTile::I32(t) => {
            tile_row_valid(t.validity, row).then(|| i64::from(t.values[row]))
        }
        PreparedPrimitiveTile::I64(t) => tile_row_valid(t.validity, row).then(|| t.values[row]),
        PreparedPrimitiveTile::U8(t) => {
            tile_row_valid(t.validity, row).then(|| i64::from(t.values[row]))
        }
        PreparedPrimitiveTile::U16(t) => {
            tile_row_valid(t.validity, row).then(|| i64::from(t.values[row]))
        }
        PreparedPrimitiveTile::U32(t) => {
            tile_row_valid(t.validity, row).then(|| i64::from(t.values[row]))
        }
        PreparedPrimitiveTile::U64(t) => tile_row_valid(t.validity, row)
            .then(|| i64::try_from(t.values[row]).ok())
            .flatten(),
    }
}

/// Extracts unsigned `u64` from a prepared primitive tile at `row`, or `None` if SQL NULL.
pub(crate) fn prim_tile_u64(tile: &PreparedPrimitiveTile<'_>, row: usize) -> Option<u64> {
    match tile {
        PreparedPrimitiveTile::U8(t) => {
            tile_row_valid(t.validity, row).then(|| u64::from(t.values[row]))
        }
        PreparedPrimitiveTile::U16(t) => {
            tile_row_valid(t.validity, row).then(|| u64::from(t.values[row]))
        }
        PreparedPrimitiveTile::U32(t) => {
            tile_row_valid(t.validity, row).then(|| u64::from(t.values[row]))
        }
        PreparedPrimitiveTile::U64(t) => tile_row_valid(t.validity, row).then(|| t.values[row]),
        PreparedPrimitiveTile::I8(t) => {
            tile_row_valid(t.validity, row).then(|| i64::from(t.values[row]).cast_unsigned())
        }
        PreparedPrimitiveTile::I16(t) => {
            tile_row_valid(t.validity, row).then(|| i64::from(t.values[row]).cast_unsigned())
        }
        PreparedPrimitiveTile::I32(t) => {
            tile_row_valid(t.validity, row).then(|| i64::from(t.values[row]).cast_unsigned())
        }
        PreparedPrimitiveTile::I64(t) => {
            tile_row_valid(t.validity, row).then(|| t.values[row].cast_unsigned())
        }
    }
}

/// Reads signed `i64` from an Arrow array at `idx`, or `None` if SQL NULL.
fn arrow_i64(arr: &dyn Array, idx: usize) -> DataFusionResult<Option<i64>> {
    if arr.is_null(idx) {
        return Ok(None);
    }
    let val = match arr.data_type() {
        DataType::Int8 => i64::from(
            arr.as_any()
                .downcast_ref::<Int8Array>()
                .expect("i8")
                .value(idx),
        ),
        DataType::Int16 => i64::from(
            arr.as_any()
                .downcast_ref::<Int16Array>()
                .expect("i16")
                .value(idx),
        ),
        DataType::Int32 => i64::from(
            arr.as_any()
                .downcast_ref::<Int32Array>()
                .expect("i32")
                .value(idx),
        ),
        DataType::Int64 => arr
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64")
            .value(idx),
        DataType::UInt8 => i64::from(
            arr.as_any()
                .downcast_ref::<UInt8Array>()
                .expect("u8")
                .value(idx),
        ),
        DataType::UInt16 => i64::from(
            arr.as_any()
                .downcast_ref::<UInt16Array>()
                .expect("u16")
                .value(idx),
        ),
        DataType::UInt32 => i64::from(
            arr.as_any()
                .downcast_ref::<UInt32Array>()
                .expect("u32")
                .value(idx),
        ),
        DataType::Date32 => i64::from(
            arr.as_any()
                .downcast_ref::<Date32Array>()
                .expect("date32")
                .value(idx),
        ),
        DataType::Date64 => arr
            .as_any()
            .downcast_ref::<Date64Array>()
            .expect("date64")
            .value(idx),
        DataType::Timestamp(TimeUnit::Second, _) => arr
            .as_any()
            .downcast_ref::<TimestampSecondArray>()
            .expect("ts_s")
            .value(idx),
        DataType::Timestamp(TimeUnit::Millisecond, _) => arr
            .as_any()
            .downcast_ref::<TimestampMillisecondArray>()
            .expect("ts_ms")
            .value(idx),
        DataType::Timestamp(TimeUnit::Microsecond, _) => arr
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .expect("ts_us")
            .value(idx),
        DataType::Timestamp(TimeUnit::Nanosecond, _) => arr
            .as_any()
            .downcast_ref::<TimestampNanosecondArray>()
            .expect("ts_ns")
            .value(idx),
        DataType::Dictionary(k, _) => return dict_arrow_i64(arr, k.as_ref(), idx),
        other => {
            return Err(DataFusionError::Plan(format!(
                "expected signed integer array, got {other:?}"
            )));
        }
    };
    Ok(Some(val))
}

/// Extracts `(values_array, entry_index)` from any signed/unsigned Arrow
/// dictionary array at row `idx`.
fn dict_values_and_idx<'a>(
    arr: &'a dyn Array,
    key_dt: &DataType,
    idx: usize,
) -> DataFusionResult<(&'a ArrayRef, usize)> {
    let (values, key_idx) = match key_dt {
        DataType::Int8 => {
            let d = arr
                .as_any()
                .downcast_ref::<DictionaryArray<Int8Type>>()
                .expect("d");
            (d.values(), usize::try_from(d.keys().value(idx)).ok())
        }
        DataType::Int16 => {
            let d = arr
                .as_any()
                .downcast_ref::<DictionaryArray<Int16Type>>()
                .expect("d");
            (d.values(), usize::try_from(d.keys().value(idx)).ok())
        }
        DataType::Int32 => {
            let d = arr
                .as_any()
                .downcast_ref::<DictionaryArray<Int32Type>>()
                .expect("d");
            (d.values(), usize::try_from(d.keys().value(idx)).ok())
        }
        DataType::Int64 => {
            let d = arr
                .as_any()
                .downcast_ref::<DictionaryArray<Int64Type>>()
                .expect("d");
            (d.values(), usize::try_from(d.keys().value(idx)).ok())
        }
        DataType::UInt8 => {
            let d = arr
                .as_any()
                .downcast_ref::<DictionaryArray<UInt8Type>>()
                .expect("d");
            (d.values(), Some(usize::from(d.keys().value(idx))))
        }
        DataType::UInt16 => {
            let d = arr
                .as_any()
                .downcast_ref::<DictionaryArray<UInt16Type>>()
                .expect("d");
            (d.values(), Some(usize::from(d.keys().value(idx))))
        }
        DataType::UInt32 => {
            let d = arr
                .as_any()
                .downcast_ref::<DictionaryArray<UInt32Type>>()
                .expect("d");
            (d.values(), Some(d.keys().value(idx) as usize))
        }
        DataType::UInt64 => {
            let d = arr
                .as_any()
                .downcast_ref::<DictionaryArray<UInt64Type>>()
                .expect("d");
            (d.values(), usize::try_from(d.keys().value(idx)).ok())
        }
        _ => {
            return Err(DataFusionError::Execution(
                "unsupported dict key".to_owned(),
            ));
        }
    };
    let v_idx = key_idx.ok_or_else(|| DataFusionError::Execution("invalid dict key".to_owned()))?;
    Ok((values, v_idx))
}

/// Unwraps dictionary-encoded signed integer Arrow scalars.
fn dict_arrow_i64(arr: &dyn Array, key_dt: &DataType, idx: usize) -> DataFusionResult<Option<i64>> {
    let (values, v_idx) = dict_values_and_idx(arr, key_dt, idx)?;
    arrow_i64(values.as_ref(), v_idx)
}

/// Reads unsigned `u64` from an Arrow array at `idx`, or `None` if SQL NULL.
fn arrow_u64(arr: &dyn Array, idx: usize) -> DataFusionResult<Option<u64>> {
    if arr.is_null(idx) {
        return Ok(None);
    }
    let val = match arr.data_type() {
        DataType::UInt8 => u64::from(
            arr.as_any()
                .downcast_ref::<UInt8Array>()
                .expect("u8")
                .value(idx),
        ),
        DataType::UInt16 => u64::from(
            arr.as_any()
                .downcast_ref::<UInt16Array>()
                .expect("u16")
                .value(idx),
        ),
        DataType::UInt32 => u64::from(
            arr.as_any()
                .downcast_ref::<UInt32Array>()
                .expect("u32")
                .value(idx),
        ),
        DataType::UInt64 => arr
            .as_any()
            .downcast_ref::<UInt64Array>()
            .expect("u64")
            .value(idx),
        DataType::Dictionary(k, _) => return dict_arrow_u64(arr, k.as_ref(), idx),
        other => {
            return Err(DataFusionError::Plan(format!(
                "expected unsigned integer array, got {other:?}"
            )));
        }
    };
    Ok(Some(val))
}

/// Unwraps dictionary-encoded unsigned integer Arrow scalars.
fn dict_arrow_u64(arr: &dyn Array, key_dt: &DataType, idx: usize) -> DataFusionResult<Option<u64>> {
    let (values, v_idx) = dict_values_and_idx(arr, key_dt, idx)?;
    arrow_u64(values.as_ref(), v_idx)
}

/// Reads canonical `f64` bits from an Arrow numeric array at `idx` (`-0.0` normalized to `+0.0`).
fn arrow_f64(arr: &dyn Array, idx: usize) -> DataFusionResult<Option<f64>> {
    if arr.is_null(idx) {
        return Ok(None);
    }
    let val = match arr.data_type() {
        DataType::Float32 => f64::from(
            arr.as_any()
                .downcast_ref::<Float32Array>()
                .expect("f32")
                .value(idx),
        ),
        DataType::Float64 => arr
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("f64")
            .value(idx),
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::UInt8
        | DataType::UInt16
        | DataType::UInt32 => {
            return Ok(arrow_i64(arr, idx)?.map(|v| v as f64));
        }
        DataType::UInt64 => return Ok(arrow_u64(arr, idx)?.map(|v| v as f64)),
        other => {
            return Err(DataFusionError::Plan(format!(
                "expected numeric float array, got {other:?}"
            )));
        }
    };
    Ok(Some(if val == 0.0 { 0.0 } else { val }))
}

/// Borrows `&[u8]` at `idx` from any Arrow string/binary/dictionary array.
fn arrow_bytes_at(arr: &dyn Array, idx: usize) -> DataFusionResult<Option<&[u8]>> {
    if arr.is_null(idx) {
        return Ok(None);
    }
    match arr.data_type() {
        DataType::Utf8 => Ok(Some(
            arr.as_any()
                .downcast_ref::<StringArray>()
                .expect("utf8")
                .value(idx)
                .as_bytes(),
        )),
        DataType::LargeUtf8 => Ok(Some(
            arr.as_any()
                .downcast_ref::<LargeStringArray>()
                .expect("lutf8")
                .value(idx)
                .as_bytes(),
        )),
        DataType::Utf8View => Ok(Some(
            arr.as_any()
                .downcast_ref::<StringViewArray>()
                .expect("utf8v")
                .value(idx)
                .as_bytes(),
        )),
        DataType::Binary => Ok(Some(
            arr.as_any()
                .downcast_ref::<BinaryArray>()
                .expect("bin")
                .value(idx),
        )),
        DataType::LargeBinary => Ok(Some(
            arr.as_any()
                .downcast_ref::<LargeBinaryArray>()
                .expect("lbin")
                .value(idx),
        )),
        DataType::BinaryView => Ok(Some(
            arr.as_any()
                .downcast_ref::<BinaryViewArray>()
                .expect("binv")
                .value(idx),
        )),
        DataType::Dictionary(k, _) => {
            let (values, v_idx) = dict_values_and_idx(arr, k.as_ref(), idx)?;
            arrow_bytes_at(values.as_ref(), v_idx)
        }
        other => Err(DataFusionError::Plan(format!(
            "expected string/binary array, got {other:?}"
        ))),
    }
}

/// Shared mutable row extraction context passed to group/arg extractors.
pub(super) struct ExtractCtx<'a> {
    pub(super) fp_keys: FingerprintKeys,
    pub(super) record_partial_rep: bool,
    pub(super) text_reg: &'a mut WorkerTextRegistry,
    pub(super) text_res: &'a mut FusedReservation,
    pub(super) partial_arg_reps: &'a mut HashMap<[u64; 2], u64>,
    pub(super) scratch_group: &'a mut [u64],
    pub(super) scratch_rider_words: &'a mut [u64],
    pub(super) scratch_valid_words: &'a mut [u64],
    pub(super) riders: &'a [RiderPlan],
    pub(super) fallback_rows: &'a mut usize,
    #[cfg(any(test, feature = "test-support"))]
    pub(super) forced_composite_hash: Option<u64>,
    #[cfg(any(test, feature = "test-support"))]
    pub(super) forced_composite_hash_hits: &'a mut usize,
}

/// Solves `fp[0]` for a `Bytes` group key so that the complete routing hash
/// `KeyHash::of(&[prefix..., fp[0], fp[1]])` collides on `target_hash` while
/// keeping `fp[1]` distinct across distinct keys.
#[cfg(any(test, feature = "test-support"))]
fn solve_route_collision_fp0(
    prefix: &[u64],
    fp1: u64,
    total_words: usize,
    target_hash: u64,
) -> u64 {
    const PHI64: u64 = 0x9e37_79b9_7f4a_7c15;
    const PHI64_INV: u64 = {
        let mut x = PHI64;
        let mut i = 0;
        while i < 6 {
            x = x.wrapping_mul(2_u64.wrapping_sub(PHI64.wrapping_mul(x)));
            i += 1;
        }
        x
    };
    let unshift_29 = |y: u64| {
        let x = y ^ (y >> 29);
        x ^ (x >> 58)
    };
    let mut h_prefix = PHI64 ^ (total_words as u64);
    for &w in prefix {
        h_prefix = (h_prefix ^ w).wrapping_mul(PHI64);
        h_prefix ^= h_prefix >> 29;
    }
    let h2_pre = unshift_29(target_hash.wrapping_mul(PHI64_INV));
    let h1 = h2_pre.wrapping_mul(PHI64_INV) ^ fp1;
    let h1_pre = unshift_29(h1);
    h1_pre.wrapping_mul(PHI64_INV) ^ h_prefix
}

/// Rewrites the `Bytes` fingerprint word `group[key_word]` so that a group
/// image ending in this key routes to `forced` while `group[key_word + 1]`
/// keeps distinct keys unequal, forcing routing (not identity) collisions.
#[cfg(any(test, feature = "test-support"))]
fn force_route_collision(group: &mut [u64], key_word: usize, forced: u64) {
    let fp1 = group[key_word + 1];
    group[key_word] = solve_route_collision_fp0(&group[..key_word], fp1, group.len(), forced);
    debug_assert!(
        key_word + 2 != group.len()
            || crate::oracle::engine::key::KeyHash::of(group).bits() == forced
    );
}

/// Extracts a `Bytes` group key into `ctx`, returning `true` if SQL `NULL`.
fn extract_bytes_group_value(
    key_word: usize,
    rep_rider_idx: usize,
    view: &TileColView<'_>,
    row: usize,
    ctx: &mut ExtractCtx<'_>,
) -> DataFusionResult<bool> {
    let rep_word_off =
        ctx.riders.iter().map(|r| r.word_len).sum::<usize>() + (rep_rider_idx - ctx.riders.len());
    match view {
        TileColView::DictCodes {
            tile,
            lane,
            part_id,
        } => {
            if !tile_row_valid(tile.validity, row) {
                ctx.scratch_rider_words[rep_word_off] = MINCODE_NONE;
                return Ok(true);
            }
            let code = tile.codes[row];
            let fp = lane.binding().fingerprint(code).ok_or_else(|| {
                DataFusionError::Execution(format!("dict code {code} missing fingerprint"))
            })?;
            ctx.scratch_group[key_word] = fp[0];
            ctx.scratch_group[key_word + 1] = fp[1];
            #[cfg(any(test, feature = "test-support"))]
            if let Some(forced) = ctx.forced_composite_hash {
                force_route_collision(ctx.scratch_group, key_word, forced);
                *ctx.forced_composite_hash_hits += 1;
            }
            ctx.scratch_rider_words[rep_word_off] = CodeRepresentative::new(*part_id, code).word();
            ctx.scratch_valid_words[rep_rider_idx / 64] |= 1_u64 << (rep_rider_idx % 64);
            Ok(false)
        }
        TileColView::Arrow {
            arr,
            offset,
            ancestor_valid,
        } => {
            let idx = offset + row;
            if !ancestor_valid[row] {
                ctx.scratch_rider_words[rep_word_off] = MINCODE_NONE;
                return Ok(true);
            }
            let Some(bytes) = arrow_bytes_at(*arr, idx)? else {
                ctx.scratch_rider_words[rep_word_off] = MINCODE_NONE;
                return Ok(true);
            };
            *ctx.fallback_rows += 1;
            let fp = ctx.fp_keys.fingerprint(bytes);
            let rep_word = ctx.text_reg.intern_raw_bytes(bytes)?;
            ctx.text_res.sync_exact(ctx.text_reg.heap_bytes())?;
            ctx.scratch_group[key_word] = fp[0];
            ctx.scratch_group[key_word + 1] = fp[1];
            ctx.scratch_rider_words[rep_word_off] = rep_word;
            ctx.scratch_valid_words[rep_rider_idx / 64] |= 1_u64 << (rep_rider_idx % 64);
            Ok(false)
        }
        _ => Err(DataFusionError::Internal(
            "unexpected lane for Bytes group".to_owned(),
        )),
    }
}

/// Extracts one group column value into `ctx.scratch_group` and (for `Bytes`)
/// writes its `CodeRepresentative` word into `ctx.scratch_rider_words`.
///
/// Returns `true` when the group key value is SQL `NULL`.
/// Extracts one signed 64-bit group column value at `row` into `ctx.scratch_group`.
fn extract_signed_i64_group(
    key_word: usize,
    view: &TileColView<'_>,
    row: usize,
    ctx: &mut ExtractCtx<'_>,
) -> DataFusionResult<bool> {
    let val = match view {
        TileColView::Primitive(t) => prim_tile_i64(t, row),
        TileColView::Arrow {
            arr,
            offset,
            ancestor_valid,
        } => {
            if ancestor_valid[row] {
                arrow_i64(*arr, offset + row)?
            } else {
                None
            }
        }
        _ => {
            return Err(DataFusionError::Internal(
                "unexpected lane for SignedI64 group".to_owned(),
            ));
        }
    };
    match val {
        Some(v) => {
            ctx.scratch_group[key_word] = v.cast_unsigned();
            Ok(false)
        }
        None => Ok(true),
    }
}

/// Extracts one unsigned 64-bit group column value at `row` into `ctx.scratch_group`.
fn extract_unsigned_u64_group(
    key_word: usize,
    view: &TileColView<'_>,
    row: usize,
    ctx: &mut ExtractCtx<'_>,
) -> DataFusionResult<bool> {
    let val = match view {
        TileColView::Primitive(t) => prim_tile_u64(t, row),
        TileColView::Arrow {
            arr,
            offset,
            ancestor_valid,
        } => {
            if ancestor_valid[row] {
                arrow_u64(*arr, offset + row)?
            } else {
                None
            }
        }
        _ => {
            return Err(DataFusionError::Internal(
                "unexpected lane for UnsignedU64 group".to_owned(),
            ));
        }
    };
    match val {
        Some(v) => {
            ctx.scratch_group[key_word] = v;
            Ok(false)
        }
        None => Ok(true),
    }
}

/// Extracts one group column value at `row` into `ctx.scratch_group`,
/// returning `true` when null.
///
/// # Errors
///
/// Returns [`DataFusionError`] if lane decoding or text interning fails.
pub(super) fn extract_group_value(
    rep: GroupColRep,
    view: &TileColView<'_>,
    row: usize,
    ctx: &mut ExtractCtx<'_>,
) -> DataFusionResult<bool> {
    match rep {
        GroupColRep::SignedI64 { key_word, .. } => {
            extract_signed_i64_group(key_word, view, row, ctx)
        }
        GroupColRep::UnsignedU64 { key_word, .. } => {
            extract_unsigned_u64_group(key_word, view, row, ctx)
        }
        GroupColRep::Boolean { key_word, .. } => {
            let TileColView::Arrow {
                arr,
                offset,
                ancestor_valid,
            } = view
            else {
                return Err(DataFusionError::Internal(
                    "expected Arrow lane for Boolean group".to_owned(),
                ));
            };
            let idx = offset + row;
            if !ancestor_valid[row] || arr.is_null(idx) {
                return Ok(true);
            }
            let b = arr
                .as_any()
                .downcast_ref::<BooleanArray>()
                .expect("bool")
                .value(idx);
            ctx.scratch_group[key_word] = u64::from(b);
            Ok(false)
        }
        GroupColRep::Float64 { key_word, .. } => {
            let TileColView::Arrow {
                arr,
                offset,
                ancestor_valid,
            } = view
            else {
                return Err(DataFusionError::Internal(
                    "expected Arrow lane for Float64 group".to_owned(),
                ));
            };
            let idx = offset + row;
            if !ancestor_valid[row] {
                return Ok(true);
            }
            match arrow_f64(*arr, idx)? {
                Some(v) => {
                    ctx.scratch_group[key_word] = v.to_bits();
                    Ok(false)
                }
                None => Ok(true),
            }
        }
        GroupColRep::Decimal128 { key_word, .. } => {
            let TileColView::Arrow {
                arr,
                offset,
                ancestor_valid,
            } = view
            else {
                return Err(DataFusionError::Internal(
                    "expected Arrow lane for Decimal128 group".to_owned(),
                ));
            };
            let idx = offset + row;
            if !ancestor_valid[row] || arr.is_null(idx) {
                return Ok(true);
            }
            let v = arr
                .as_any()
                .downcast_ref::<Decimal128Array>()
                .expect("dec128")
                .value(idx)
                .cast_unsigned();
            let lo_mask = u128::from(u64::MAX);
            ctx.scratch_group[key_word] = u64::try_from(v & lo_mask).unwrap_or(0);
            ctx.scratch_group[key_word + 1] = u64::try_from((v >> 64) & lo_mask).unwrap_or(0);
            Ok(false)
        }
        GroupColRep::Bytes {
            key_word,
            rep_rider_idx,
            ..
        } => extract_bytes_group_value(key_word, rep_rider_idx, view, row, ctx),
    }
}

/// Extracts numeric `Sum`/`Min`/`Max` rider values into `dst`.
fn extract_numeric_rider_value(
    output_type: &DataType,
    view: &TileColView<'_>,
    row: usize,
    dst: &mut [u64],
) -> DataFusionResult<bool> {
    match output_type {
        DataType::Float32 | DataType::Float64 => {
            let TileColView::Arrow {
                arr,
                offset,
                ancestor_valid,
            } = view
            else {
                return Err(DataFusionError::Internal(
                    "expected Arrow lane for float rider".to_owned(),
                ));
            };
            if !ancestor_valid[row] {
                return Ok(false);
            }
            let Some(v) = arrow_f64(*arr, offset + row)? else {
                return Ok(false);
            };
            dst[0] = v.to_bits();
            Ok(true)
        }
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
            let v = match view {
                TileColView::Primitive(t) => prim_tile_u64(t, row),
                TileColView::Arrow {
                    arr,
                    offset,
                    ancestor_valid,
                } => {
                    if ancestor_valid[row] {
                        arrow_u64(*arr, offset + row)?
                    } else {
                        None
                    }
                }
                _ => {
                    return Err(DataFusionError::Internal(
                        "unexpected lane for unsigned rider".to_owned(),
                    ));
                }
            };
            match v {
                Some(u) => {
                    dst[0] = u;
                    Ok(true)
                }
                None => Ok(false),
            }
        }
        _ => {
            let v = match view {
                TileColView::Primitive(t) => prim_tile_i64(t, row),
                TileColView::Arrow {
                    arr,
                    offset,
                    ancestor_valid,
                } => {
                    if ancestor_valid[row] {
                        arrow_i64(*arr, offset + row)?
                    } else {
                        None
                    }
                }
                _ => {
                    return Err(DataFusionError::Internal(
                        "unexpected lane for signed rider".to_owned(),
                    ));
                }
            };
            match v {
                Some(s) => {
                    dst[0] = s.cast_unsigned();
                    Ok(true)
                }
                None => Ok(false),
            }
        }
    }
}

/// Extracts one ordinary rider value into `dst`, returning `true` if valid/non-null.
pub(super) fn extract_rider_value(
    kind: &RiderKind,
    view: &TileColView<'_>,
    row: usize,
    dst: &mut [u64],
) -> DataFusionResult<bool> {
    match kind {
        RiderKind::CountStar => {
            dst[0] = 1;
            Ok(true)
        }
        RiderKind::Count { .. } => {
            let valid = match view {
                TileColView::Primitive(t) => prim_tile_u64(t, row).is_some(),
                TileColView::DictCodes { tile, .. } => tile_row_valid(tile.validity, row),
                TileColView::DictFingerprints { tile } => tile_row_valid(tile.validity, row),
                TileColView::Arrow {
                    arr,
                    offset,
                    ancestor_valid,
                } => ancestor_valid[row] && !arr.is_null(offset + row),
            };
            if valid {
                dst[0] = 1;
            }
            Ok(valid)
        }
        RiderKind::Sum { output_type, .. }
        | RiderKind::Min {
            data_type: output_type,
        }
        | RiderKind::Max {
            data_type: output_type,
        } => extract_numeric_rider_value(output_type, view, row, dst),
        RiderKind::Avg { .. } => {
            let v = match view {
                TileColView::Primitive(t) => prim_tile_i64(t, row).map(|x| x as f64),
                TileColView::Arrow {
                    arr,
                    offset,
                    ancestor_valid,
                } => {
                    if ancestor_valid[row] {
                        arrow_f64(*arr, offset + row)?
                    } else {
                        None
                    }
                }
                _ => {
                    return Err(DataFusionError::Internal(
                        "unexpected lane for Avg rider".to_owned(),
                    ));
                }
            };
            if let Some(f) = v {
                dst[0] = f.to_bits();
                dst[1] = 1;
                Ok(true)
            } else {
                Ok(false)
            }
        }
    }
}

/// Extracts one `Bytes` distinct argument value into `dst`.
fn extract_bytes_distinct_arg(
    view: &TileColView<'_>,
    row: usize,
    ctx: &mut ExtractCtx<'_>,
    dst: &mut [u64; 2],
) -> DataFusionResult<(usize, bool)> {
    match view {
        TileColView::DictFingerprints { tile } => {
            if !tile_row_valid(tile.validity, row) {
                return Ok((2, true));
            }
            *dst = tile.fingerprints[row];
            Ok((2, false))
        }
        TileColView::DictCodes {
            tile,
            lane,
            part_id,
        } => {
            if !tile_row_valid(tile.validity, row) {
                return Ok((2, true));
            }
            let code = tile.codes[row];
            let fp = lane.binding().fingerprint(code).ok_or_else(|| {
                DataFusionError::Execution(format!("distinct dict code {code} missing fingerprint"))
            })?;
            *dst = fp;
            if ctx.record_partial_rep {
                ctx.partial_arg_reps
                    .entry(fp)
                    .or_insert_with(|| CodeRepresentative::new(*part_id, code).word());
            }
            Ok((2, false))
        }
        TileColView::Arrow {
            arr,
            offset,
            ancestor_valid,
        } => {
            let idx = offset + row;
            if !ancestor_valid[row] {
                return Ok((2, true));
            }
            let Some(bytes) = arrow_bytes_at(*arr, idx)? else {
                return Ok((2, true));
            };
            *ctx.fallback_rows += 1;
            let fp = ctx.fp_keys.fingerprint(bytes);
            *dst = fp;
            if ctx.record_partial_rep && !ctx.partial_arg_reps.contains_key(&fp) {
                let rep_word = ctx.text_reg.intern_raw_bytes(bytes)?;
                ctx.text_res.sync_exact(ctx.text_reg.heap_bytes())?;
                ctx.partial_arg_reps.insert(fp, rep_word);
            }
            Ok((2, false))
        }
        TileColView::Primitive(_) => Err(DataFusionError::Internal(
            "unexpected primitive lane for Bytes distinct arg".to_owned(),
        )),
    }
}

/// Extracts one distinct argument value into `dst` returning `(word_count, is_null)`.
pub(super) fn extract_distinct_arg(
    val_kind: DistinctValKind,
    view: &TileColView<'_>,
    row: usize,
    ctx: &mut ExtractCtx<'_>,
    dst: &mut [u64; 2],
) -> DataFusionResult<(usize, bool)> {
    *dst = [0, 0];
    match val_kind {
        DistinctValKind::I32 | DistinctValKind::I64 => {
            let val = match view {
                TileColView::Primitive(t) => prim_tile_i64(t, row),
                TileColView::Arrow {
                    arr,
                    offset,
                    ancestor_valid,
                } => {
                    if ancestor_valid[row] {
                        arrow_i64(*arr, offset + row)?
                    } else {
                        None
                    }
                }
                _ => {
                    return Err(DataFusionError::Internal(
                        "unexpected lane for signed distinct arg".to_owned(),
                    ));
                }
            };
            match val {
                Some(v) => {
                    dst[0] = v.cast_unsigned();
                    Ok((1, false))
                }
                None => Ok((1, true)),
            }
        }
        DistinctValKind::U64 => {
            let val = match view {
                TileColView::Primitive(t) => prim_tile_u64(t, row),
                TileColView::Arrow {
                    arr,
                    offset,
                    ancestor_valid,
                } => {
                    if ancestor_valid[row] {
                        arrow_u64(*arr, offset + row)?
                    } else {
                        None
                    }
                }
                _ => {
                    return Err(DataFusionError::Internal(
                        "unexpected lane for u64 distinct arg".to_owned(),
                    ));
                }
            };
            match val {
                Some(v) => {
                    dst[0] = v;
                    Ok((1, false))
                }
                None => Ok((1, true)),
            }
        }
        DistinctValKind::Bytes => extract_bytes_distinct_arg(view, row, ctx, dst),
    }
}

/// Typed numeric slice pre-resolved once per tile to eliminate per-row Arrow
/// downcasting and `DataType` matching.
#[derive(Clone, Copy)]
pub(super) enum ResolvedNumSlice<'a> {
    I8(&'a [i8]),
    I16(&'a [i16]),
    I32(&'a [i32]),
    I64(&'a [i64]),
    U8(&'a [u8]),
    U16(&'a [u16]),
    U32(&'a [u32]),
    PrimU64(&'a [u64]),
    ArrowU64(&'a [u64]),
    F32(&'a [f32]),
    F64(&'a [f64]),
}

/// Tile-level validity representation with `AllValid` / `AllNull` fast paths.
#[derive(Clone, Copy)]
pub(super) enum ResolvedValidity<'a> {
    AllValid,
    AllNull,
    BoolMask(&'a [bool]),
    Arrow {
        nulls: Option<&'a NullBuffer>,
        offset: usize,
        ancestor_valid: Option<&'a [bool]>,
    },
}

impl ResolvedValidity<'_> {
    /// Returns `true` if `row` inside the current tile is SQL non-null.
    #[inline]
    pub(super) fn is_valid(self, row: usize) -> bool {
        match self {
            Self::AllValid => true,
            Self::AllNull => false,
            Self::BoolMask(mask) => mask[row],
            Self::Arrow {
                nulls,
                offset,
                ancestor_valid,
            } => {
                if let Some(anc) = ancestor_valid
                    && !anc[row]
                {
                    return false;
                }
                nulls.is_none_or(|n| n.is_valid(offset + row))
            }
        }
    }

    /// Converts a prepared lane [`TileValidity`] into [`ResolvedValidity`].
    #[inline]
    fn from_tile(validity: TileValidity<'_>) -> ResolvedValidity<'_> {
        match validity {
            TileValidity::AllValid => ResolvedValidity::AllValid,
            TileValidity::AllNull => ResolvedValidity::AllNull,
            TileValidity::Mask(mask) => ResolvedValidity::BoolMask(mask),
        }
    }
}

/// Per-column view pre-resolved once at the start of a tile.
pub(super) enum ResolvedTileCol<'a> {
    Numeric {
        values: ResolvedNumSlice<'a>,
        validity: ResolvedValidity<'a>,
    },
    DictCodes {
        view: &'a TileColView<'a>,
        codes: &'a [u32],
        validity: ResolvedValidity<'a>,
        lane: &'a PreparedDictLane,
        part_id: u32,
    },
    DictFingerprints {
        view: &'a TileColView<'a>,
        fingerprints: &'a [[u64; 2]],
        validity: ResolvedValidity<'a>,
    },
    Fallback(&'a TileColView<'a>),
}

/// Resolves a primitive Vortex tile into `(ResolvedNumSlice, TileValidity)`.
fn resolve_primitive_slice<'a>(
    tile: &PreparedPrimitiveTile<'a>,
) -> (ResolvedNumSlice<'a>, TileValidity<'a>) {
    match tile {
        PreparedPrimitiveTile::I8(t) => (ResolvedNumSlice::I8(t.values), t.validity),
        PreparedPrimitiveTile::I16(t) => (ResolvedNumSlice::I16(t.values), t.validity),
        PreparedPrimitiveTile::I32(t) => (ResolvedNumSlice::I32(t.values), t.validity),
        PreparedPrimitiveTile::I64(t) => (ResolvedNumSlice::I64(t.values), t.validity),
        PreparedPrimitiveTile::U8(t) => (ResolvedNumSlice::U8(t.values), t.validity),
        PreparedPrimitiveTile::U16(t) => (ResolvedNumSlice::U16(t.values), t.validity),
        PreparedPrimitiveTile::U32(t) => (ResolvedNumSlice::U32(t.values), t.validity),
        PreparedPrimitiveTile::U64(t) => (ResolvedNumSlice::PrimU64(t.values), t.validity),
    }
}

/// Resolves a numeric Arrow array slice for `offset..offset + tile_len` once per tile.
fn resolve_arrow_num_slice(
    arr: &dyn Array,
    offset: usize,
    tile_len: usize,
) -> Option<ResolvedNumSlice<'_>> {
    let end = offset + tile_len;
    match arr.data_type() {
        DataType::Int8 => Some(ResolvedNumSlice::I8(
            &arr.as_any().downcast_ref::<Int8Array>()?.values()[offset..end],
        )),
        DataType::Int16 => Some(ResolvedNumSlice::I16(
            &arr.as_any().downcast_ref::<Int16Array>()?.values()[offset..end],
        )),
        DataType::Int32 => Some(ResolvedNumSlice::I32(
            &arr.as_any().downcast_ref::<Int32Array>()?.values()[offset..end],
        )),
        DataType::Int64 => Some(ResolvedNumSlice::I64(
            &arr.as_any().downcast_ref::<Int64Array>()?.values()[offset..end],
        )),
        DataType::UInt8 => Some(ResolvedNumSlice::U8(
            &arr.as_any().downcast_ref::<UInt8Array>()?.values()[offset..end],
        )),
        DataType::UInt16 => Some(ResolvedNumSlice::U16(
            &arr.as_any().downcast_ref::<UInt16Array>()?.values()[offset..end],
        )),
        DataType::UInt32 => Some(ResolvedNumSlice::U32(
            &arr.as_any().downcast_ref::<UInt32Array>()?.values()[offset..end],
        )),
        DataType::UInt64 => Some(ResolvedNumSlice::ArrowU64(
            &arr.as_any().downcast_ref::<UInt64Array>()?.values()[offset..end],
        )),
        DataType::Float32 => Some(ResolvedNumSlice::F32(
            &arr.as_any().downcast_ref::<Float32Array>()?.values()[offset..end],
        )),
        DataType::Float64 => Some(ResolvedNumSlice::F64(
            &arr.as_any().downcast_ref::<Float64Array>()?.values()[offset..end],
        )),
        DataType::Date32 => Some(ResolvedNumSlice::I32(
            &arr.as_any().downcast_ref::<Date32Array>()?.values()[offset..end],
        )),
        DataType::Date64 => Some(ResolvedNumSlice::I64(
            &arr.as_any().downcast_ref::<Date64Array>()?.values()[offset..end],
        )),
        DataType::Timestamp(TimeUnit::Second, _) => Some(ResolvedNumSlice::I64(
            &arr.as_any()
                .downcast_ref::<TimestampSecondArray>()?
                .values()[offset..end],
        )),
        DataType::Timestamp(TimeUnit::Millisecond, _) => Some(ResolvedNumSlice::I64(
            &arr.as_any()
                .downcast_ref::<TimestampMillisecondArray>()?
                .values()[offset..end],
        )),
        DataType::Timestamp(TimeUnit::Microsecond, _) => Some(ResolvedNumSlice::I64(
            &arr.as_any()
                .downcast_ref::<TimestampMicrosecondArray>()?
                .values()[offset..end],
        )),
        DataType::Timestamp(TimeUnit::Nanosecond, _) => Some(ResolvedNumSlice::I64(
            &arr.as_any()
                .downcast_ref::<TimestampNanosecondArray>()?
                .values()[offset..end],
        )),
        _ => None,
    }
}

impl<'a> ResolvedTileCol<'a> {
    /// Resolves `view` for a `tile_len`-row tile once before the inner row loop.
    pub(super) fn resolve(view: &'a TileColView<'a>, tile_len: usize) -> Self {
        match view {
            TileColView::Primitive(tile) => {
                let (values, val) = resolve_primitive_slice(tile);
                Self::Numeric {
                    values,
                    validity: ResolvedValidity::from_tile(val),
                }
            }
            TileColView::DictCodes {
                tile,
                lane,
                part_id,
            } => Self::DictCodes {
                view,
                codes: tile.codes,
                validity: ResolvedValidity::from_tile(tile.validity),
                lane,
                part_id: *part_id,
            },
            TileColView::DictFingerprints { tile } => Self::DictFingerprints {
                view,
                fingerprints: tile.fingerprints,
                validity: ResolvedValidity::from_tile(tile.validity),
            },
            TileColView::Arrow {
                arr,
                offset,
                ancestor_valid,
            } => {
                if let Some(values) = resolve_arrow_num_slice(*arr, *offset, tile_len) {
                    let nulls = arr.nulls().filter(|n| n.null_count() > 0);
                    let anc_slice = &ancestor_valid[..tile_len];
                    let anc_opt = (!anc_slice.iter().all(|&b| b)).then_some(anc_slice);
                    let validity = if nulls.is_none() && anc_opt.is_none() {
                        ResolvedValidity::AllValid
                    } else if nulls.is_some_and(|n| n.null_count() == arr.len()) {
                        ResolvedValidity::AllNull
                    } else {
                        ResolvedValidity::Arrow {
                            nulls,
                            offset: *offset,
                            ancestor_valid: anc_opt,
                        }
                    };
                    Self::Numeric { values, validity }
                } else {
                    Self::Fallback(view)
                }
            }
        }
    }
}

/// Reads signed `i64` at `row` from a resolved numeric slice + validity.
#[inline]
fn read_num_i64(
    values: ResolvedNumSlice<'_>,
    validity: ResolvedValidity<'_>,
    row: usize,
) -> DataFusionResult<Option<i64>> {
    if !validity.is_valid(row) {
        return Ok(None);
    }
    match values {
        ResolvedNumSlice::I8(s) => Ok(Some(i64::from(s[row]))),
        ResolvedNumSlice::I16(s) => Ok(Some(i64::from(s[row]))),
        ResolvedNumSlice::I32(s) => Ok(Some(i64::from(s[row]))),
        ResolvedNumSlice::I64(s) => Ok(Some(s[row])),
        ResolvedNumSlice::U8(s) => Ok(Some(i64::from(s[row]))),
        ResolvedNumSlice::U16(s) => Ok(Some(i64::from(s[row]))),
        ResolvedNumSlice::U32(s) => Ok(Some(i64::from(s[row]))),
        ResolvedNumSlice::PrimU64(s) => Ok(i64::try_from(s[row]).ok()),
        ResolvedNumSlice::ArrowU64(_) => Err(DataFusionError::Plan(
            "expected signed integer array, got UInt64".to_owned(),
        )),
        ResolvedNumSlice::F32(_) | ResolvedNumSlice::F64(_) => Err(DataFusionError::Plan(
            "expected integer array, got float".to_owned(),
        )),
    }
}

/// Reads unsigned `u64` at `row` from a resolved numeric slice + validity.
#[inline]
fn read_num_u64(
    values: ResolvedNumSlice<'_>,
    validity: ResolvedValidity<'_>,
    row: usize,
) -> DataFusionResult<Option<u64>> {
    if !validity.is_valid(row) {
        return Ok(None);
    }
    match values {
        ResolvedNumSlice::U8(s) => Ok(Some(u64::from(s[row]))),
        ResolvedNumSlice::U16(s) => Ok(Some(u64::from(s[row]))),
        ResolvedNumSlice::U32(s) => Ok(Some(u64::from(s[row]))),
        ResolvedNumSlice::PrimU64(s) | ResolvedNumSlice::ArrowU64(s) => Ok(Some(s[row])),
        ResolvedNumSlice::I8(s) => Ok(Some(i64::from(s[row]).cast_unsigned())),
        ResolvedNumSlice::I16(s) => Ok(Some(i64::from(s[row]).cast_unsigned())),
        ResolvedNumSlice::I32(s) => Ok(Some(i64::from(s[row]).cast_unsigned())),
        ResolvedNumSlice::I64(s) => Ok(Some(s[row].cast_unsigned())),
        ResolvedNumSlice::F32(_) | ResolvedNumSlice::F64(_) => Err(DataFusionError::Plan(
            "expected integer array, got float".to_owned(),
        )),
    }
}

/// Reads `f64` at `row` from a resolved numeric slice + validity.
#[inline]
fn read_num_f64(
    values: ResolvedNumSlice<'_>,
    validity: ResolvedValidity<'_>,
    row: usize,
) -> Option<f64> {
    if !validity.is_valid(row) {
        return None;
    }
    let val = match values {
        ResolvedNumSlice::F32(s) => f64::from(s[row]),
        ResolvedNumSlice::F64(s) => s[row],
        ResolvedNumSlice::I8(s) => f64::from(s[row]),
        ResolvedNumSlice::I16(s) => f64::from(s[row]),
        ResolvedNumSlice::I32(s) => f64::from(s[row]),
        ResolvedNumSlice::U8(s) => f64::from(s[row]),
        ResolvedNumSlice::U16(s) => f64::from(s[row]),
        ResolvedNumSlice::U32(s) => f64::from(s[row]),
        ResolvedNumSlice::I64(s) => s[row] as f64,
        ResolvedNumSlice::PrimU64(s) | ResolvedNumSlice::ArrowU64(s) => s[row] as f64,
    };
    Some(if val == 0.0 { 0.0 } else { val })
}

/// Extracts a group key value at `row` from a tile-resolved column, zeroing
/// only the target slot words on SQL `NULL`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on lane/type mismatch or OOM during string interning.
pub(super) fn extract_resolved_group_value(
    rep: GroupColRep,
    col: &ResolvedTileCol<'_>,
    row: usize,
    ctx: &mut ExtractCtx<'_>,
) -> DataFusionResult<bool> {
    match (rep, col) {
        (
            GroupColRep::SignedI64 { key_word, .. },
            ResolvedTileCol::Numeric { values, validity },
        ) => {
            if let Some(v) = read_num_i64(*values, *validity, row)? {
                ctx.scratch_group[key_word] = v.cast_unsigned();
                Ok(false)
            } else {
                ctx.scratch_group[key_word] = 0;
                Ok(true)
            }
        }
        (
            GroupColRep::UnsignedU64 { key_word, .. },
            ResolvedTileCol::Numeric { values, validity },
        ) => {
            if let Some(v) = read_num_u64(*values, *validity, row)? {
                ctx.scratch_group[key_word] = v;
                Ok(false)
            } else {
                ctx.scratch_group[key_word] = 0;
                Ok(true)
            }
        }
        (GroupColRep::Float64 { key_word, .. }, ResolvedTileCol::Numeric { values, validity }) => {
            if let Some(v) = read_num_f64(*values, *validity, row) {
                ctx.scratch_group[key_word] = v.to_bits();
                Ok(false)
            } else {
                ctx.scratch_group[key_word] = 0;
                Ok(true)
            }
        }
        (
            _,
            ResolvedTileCol::Fallback(view)
            | ResolvedTileCol::DictCodes { view, .. }
            | ResolvedTileCol::DictFingerprints { view, .. },
        ) => {
            let word_len = match rep {
                GroupColRep::Decimal128 { .. } | GroupColRep::Bytes { .. } => 2,
                _ => 1,
            };
            let kw = match rep {
                GroupColRep::SignedI64 { key_word, .. }
                | GroupColRep::UnsignedU64 { key_word, .. }
                | GroupColRep::Boolean { key_word, .. }
                | GroupColRep::Float64 { key_word, .. }
                | GroupColRep::Decimal128 { key_word, .. }
                | GroupColRep::Bytes { key_word, .. } => key_word,
            };
            let is_null = extract_group_value(rep, view, row, ctx)?;
            if is_null {
                ctx.scratch_group[kw..kw + word_len].fill(0);
            }
            Ok(is_null)
        }
        _ => Err(DataFusionError::Internal(
            "mismatched resolved tile column for group key".to_owned(),
        )),
    }
}

/// Extracts an ordinary rider value at `row` from a tile-resolved column,
/// zeroing `dst` on SQL `NULL`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on lane/type mismatch.
pub(super) fn extract_resolved_rider_value(
    kind: &RiderKind,
    col: &ResolvedTileCol<'_>,
    row: usize,
    dst: &mut [u64],
) -> DataFusionResult<bool> {
    match (kind, col) {
        (RiderKind::CountStar, _) => {
            dst[0] = 1;
            Ok(true)
        }
        (
            RiderKind::Count { .. },
            ResolvedTileCol::Numeric { validity, .. }
            | ResolvedTileCol::DictCodes { validity, .. }
            | ResolvedTileCol::DictFingerprints { validity, .. },
        ) => {
            if validity.is_valid(row) {
                dst[0] = 1;
                Ok(true)
            } else {
                dst[0] = 0;
                Ok(false)
            }
        }
        (
            RiderKind::Sum { output_type, .. }
            | RiderKind::Min {
                data_type: output_type,
            }
            | RiderKind::Max {
                data_type: output_type,
            },
            ResolvedTileCol::Numeric { values, validity },
        ) => {
            let ok = match output_type {
                DataType::Float32 | DataType::Float64 => {
                    if let Some(v) = read_num_f64(*values, *validity, row) {
                        dst[0] = v.to_bits();
                        true
                    } else {
                        false
                    }
                }
                DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                    if let Some(v) = read_num_u64(*values, *validity, row)? {
                        dst[0] = v;
                        true
                    } else {
                        false
                    }
                }
                _ => {
                    if let Some(v) = read_num_i64(*values, *validity, row)? {
                        dst[0] = v.cast_unsigned();
                        true
                    } else {
                        false
                    }
                }
            };
            if !ok {
                dst[0] = 0;
            }
            Ok(ok)
        }
        (RiderKind::Avg { .. }, ResolvedTileCol::Numeric { values, validity }) => {
            let val = match values {
                ResolvedNumSlice::F32(_)
                | ResolvedNumSlice::F64(_)
                | ResolvedNumSlice::ArrowU64(_) => read_num_f64(*values, *validity, row),
                _ => read_num_i64(*values, *validity, row)?.map(|x| x as f64),
            };
            if let Some(v) = val {
                dst[0] = v.to_bits();
                dst[1] = 1;
                Ok(true)
            } else {
                dst[0] = 0;
                dst[1] = 0;
                Ok(false)
            }
        }
        (_, ResolvedTileCol::Fallback(view)) => {
            let valid = extract_rider_value(kind, view, row, dst)?;
            if !valid {
                dst.fill(0);
            }
            Ok(valid)
        }
        _ => Err(DataFusionError::Internal(
            "mismatched resolved tile column for rider".to_owned(),
        )),
    }
}

/// Extracts a distinct argument at `row` from a tile-resolved column.
///
/// # Errors
///
/// Returns [`DataFusionError`] on lane/type mismatch or OOM during string interning.
pub(super) fn extract_resolved_distinct_arg(
    val_kind: DistinctValKind,
    col: &ResolvedTileCol<'_>,
    row: usize,
    ctx: &mut ExtractCtx<'_>,
    dst: &mut [u64; 2],
) -> DataFusionResult<(usize, bool)> {
    match (val_kind, col) {
        (
            DistinctValKind::I32 | DistinctValKind::I64,
            ResolvedTileCol::Numeric { values, validity },
        ) => {
            if let Some(v) = read_num_i64(*values, *validity, row)? {
                dst[0] = v.cast_unsigned();
                Ok((1, false))
            } else {
                dst[0] = 0;
                Ok((1, true))
            }
        }
        (DistinctValKind::U64, ResolvedTileCol::Numeric { values, validity }) => {
            if let Some(v) = read_num_u64(*values, *validity, row)? {
                dst[0] = v;
                Ok((1, false))
            } else {
                dst[0] = 0;
                Ok((1, true))
            }
        }
        (
            DistinctValKind::Bytes,
            ResolvedTileCol::DictFingerprints {
                fingerprints,
                validity,
                ..
            },
        ) => {
            if !validity.is_valid(row) {
                return Ok((2, true));
            }
            *dst = fingerprints[row];
            Ok((2, false))
        }
        (
            DistinctValKind::Bytes,
            ResolvedTileCol::DictCodes {
                codes,
                validity,
                lane,
                part_id,
                ..
            },
        ) => {
            if !validity.is_valid(row) {
                return Ok((2, true));
            }
            let code = codes[row];
            let fp = lane.binding().fingerprint(code).ok_or_else(|| {
                DataFusionError::Execution(format!("distinct dict code {code} missing fingerprint"))
            })?;
            *dst = fp;
            if ctx.record_partial_rep {
                ctx.partial_arg_reps
                    .entry(fp)
                    .or_insert_with(|| CodeRepresentative::new(*part_id, code).word());
            }
            Ok((2, false))
        }
        (_, ResolvedTileCol::Fallback(view)) => extract_distinct_arg(val_kind, view, row, ctx, dst),
        _ => Err(DataFusionError::Internal(
            "mismatched resolved tile column for distinct arg".to_owned(),
        )),
    }
}

/// Narrows `f64` to `f32` preserving signed infinity and NaN without lossy casts.
#[inline]
fn f64_to_f32_checked(v: f64) -> f32 {
    use num_traits::ToPrimitive as _;
    v.to_f32().unwrap_or(if v.is_sign_negative() {
        f32::NEG_INFINITY
    } else {
        f32::INFINITY
    })
}

/// Folds one pre-extracted `src` rider word slice into `dst` in place.
#[inline]
fn fold_rider_words_in_place(
    slot_kind: SlotKind,
    dst: &mut [u64],
    src: &[u64],
    d_valid: bool,
) -> DataFusionResult<()> {
    match slot_kind {
        SlotKind::Count | SlotKind::SumI64 => {
            let cur = if d_valid {
                i64::from_ne_bytes(dst[0].to_ne_bytes())
            } else {
                0
            };
            let inc = i64::from_ne_bytes(src[0].to_ne_bytes());
            dst[0] = u64::from_ne_bytes(cur.wrapping_add(inc).to_ne_bytes());
        }
        SlotKind::SumU64 => {
            let cur = if d_valid { dst[0] } else { 0 };
            dst[0] = cur.wrapping_add(src[0]);
        }
        SlotKind::SumF64 => {
            let sv = f64::from_bits(src[0]);
            let v = if d_valid {
                float8_pl(f64::from_bits(dst[0]), sv)?
            } else {
                sv
            };
            dst[0] = v.to_bits();
        }
        SlotKind::SumF32 => {
            let sv = f64_to_f32_checked(f64::from_bits(src[0]));
            let sum = if d_valid {
                float4_pl(f64_to_f32_checked(f64::from_bits(dst[0])), sv)?
            } else {
                sv
            };
            dst[0] = f64::from(sum).to_bits();
        }
        SlotKind::AvgF64 => {
            let sv = f64::from_bits(src[0]);
            dst[0] = if d_valid {
                (f64::from_bits(dst[0]) + sv).to_bits()
            } else {
                sv.to_bits()
            };
            dst[1] = dst[1].wrapping_add(src[1]);
        }
        SlotKind::MinI64 => {
            if !d_valid
                || i64::from_ne_bytes(src[0].to_ne_bytes())
                    < i64::from_ne_bytes(dst[0].to_ne_bytes())
            {
                dst[0] = src[0];
            }
        }
        SlotKind::MaxI64 => {
            if !d_valid
                || i64::from_ne_bytes(src[0].to_ne_bytes())
                    > i64::from_ne_bytes(dst[0].to_ne_bytes())
            {
                dst[0] = src[0];
            }
        }
        SlotKind::MinU64 | SlotKind::MinCode => {
            if !d_valid || src[0] < dst[0] {
                dst[0] = src[0];
            }
        }
        SlotKind::MaxU64 | SlotKind::MaxCode => {
            if !d_valid || src[0] > dst[0] {
                dst[0] = src[0];
            }
        }
        SlotKind::MinF64 => {
            if !d_valid
                || f64::from_bits(src[0])
                    .total_cmp(&f64::from_bits(dst[0]))
                    .is_lt()
            {
                dst[0] = src[0];
            }
        }
        SlotKind::MaxF64 => {
            if !d_valid
                || f64::from_bits(src[0])
                    .total_cmp(&f64::from_bits(dst[0]))
                    .is_gt()
            {
                dst[0] = src[0];
            }
        }
        #[cfg(test)]
        SlotKind::SumI128 | SlotKind::BitAnd => {
            return Err(DataFusionError::Plan(format!(
                "unsupported distinct rider slot kind {slot_kind:?}"
            )));
        }
    }
    Ok(())
}

/// Folds a numeric `SUM` rider directly into `dst[0]` in place.
#[inline]
fn fold_num_sum_in_place(
    slot_kind: SlotKind,
    values: ResolvedNumSlice<'_>,
    validity: ResolvedValidity<'_>,
    row: usize,
    dst: &mut [u64],
    d_valid: bool,
) -> DataFusionResult<bool> {
    match slot_kind {
        SlotKind::SumI64 => {
            let Some(v) = read_num_i64(values, validity, row)? else {
                return Ok(false);
            };
            let cur = if d_valid {
                i64::from_ne_bytes(dst[0].to_ne_bytes())
            } else {
                0
            };
            dst[0] = u64::from_ne_bytes(cur.wrapping_add(v).to_ne_bytes());
            Ok(true)
        }
        SlotKind::SumU64 => {
            let Some(v) = read_num_u64(values, validity, row)? else {
                return Ok(false);
            };
            let cur = if d_valid { dst[0] } else { 0 };
            dst[0] = cur.wrapping_add(v);
            Ok(true)
        }
        SlotKind::SumF64 => {
            let Some(v) = read_num_f64(values, validity, row) else {
                return Ok(false);
            };
            let sum = if d_valid {
                float8_pl(f64::from_bits(dst[0]), v)?
            } else {
                v
            };
            dst[0] = sum.to_bits();
            Ok(true)
        }
        SlotKind::SumF32 => {
            let Some(v) = read_num_f64(values, validity, row) else {
                return Ok(false);
            };
            let sv = f64_to_f32_checked(v);
            let sum = if d_valid {
                float4_pl(f64_to_f32_checked(f64::from_bits(dst[0])), sv)?
            } else {
                sv
            };
            dst[0] = f64::from(sum).to_bits();
            Ok(true)
        }
        _ => Err(DataFusionError::Internal(
            "mismatched slot kind for numeric SUM rider".to_owned(),
        )),
    }
}

/// Folds a numeric `MIN`/`MAX` rider directly into `dst[0]` in place.
#[inline]
fn fold_num_extreme_in_place(
    slot_kind: SlotKind,
    values: ResolvedNumSlice<'_>,
    validity: ResolvedValidity<'_>,
    row: usize,
    dst: &mut [u64],
    d_valid: bool,
) -> DataFusionResult<bool> {
    match slot_kind {
        SlotKind::MinI64 | SlotKind::MaxI64 => {
            let Some(v) = read_num_i64(values, validity, row)? else {
                return Ok(false);
            };
            let cur = i64::from_ne_bytes(dst[0].to_ne_bytes());
            let take = !d_valid
                || (slot_kind == SlotKind::MinI64 && v < cur)
                || (slot_kind == SlotKind::MaxI64 && v > cur);
            if take {
                dst[0] = v.cast_unsigned();
            }
            Ok(true)
        }
        SlotKind::MinU64 | SlotKind::MaxU64 => {
            let Some(v) = read_num_u64(values, validity, row)? else {
                return Ok(false);
            };
            let take = !d_valid
                || (slot_kind == SlotKind::MinU64 && v < dst[0])
                || (slot_kind == SlotKind::MaxU64 && v > dst[0]);
            if take {
                dst[0] = v;
            }
            Ok(true)
        }
        SlotKind::MinF64 | SlotKind::MaxF64 => {
            let Some(v) = read_num_f64(values, validity, row) else {
                return Ok(false);
            };
            let cur = f64::from_bits(dst[0]);
            let ord = v.total_cmp(&cur);
            let take = !d_valid
                || (slot_kind == SlotKind::MinF64 && ord.is_lt())
                || (slot_kind == SlotKind::MaxF64 && ord.is_gt());
            if take {
                dst[0] = v.to_bits();
            }
            Ok(true)
        }
        _ => Err(DataFusionError::Internal(
            "mismatched slot kind for numeric extreme rider".to_owned(),
        )),
    }
}

/// Folds an ordinary rider value at `row` directly into `dst` in place,
/// returning `true` when non-null (`false` on SQL `NULL`).
///
/// # Errors
///
/// Returns [`DataFusionError`] on lane/type mismatch or floating-point overflow.
pub(super) fn fold_resolved_rider_in_place(
    kind: &RiderKind,
    slot_kind: SlotKind,
    col: Option<&ResolvedTileCol<'_>>,
    row: usize,
    dst: &mut [u64],
    d_valid: bool,
) -> DataFusionResult<bool> {
    match (kind, col) {
        (RiderKind::CountStar, _) => {
            dst[0] = dst[0].wrapping_add(1);
            Ok(true)
        }
        (
            RiderKind::Count { .. },
            Some(
                ResolvedTileCol::Numeric { validity, .. }
                | ResolvedTileCol::DictCodes { validity, .. }
                | ResolvedTileCol::DictFingerprints { validity, .. },
            ),
        ) => {
            if validity.is_valid(row) {
                dst[0] = dst[0].wrapping_add(1);
                Ok(true)
            } else {
                Ok(false)
            }
        }
        (RiderKind::Sum { .. }, Some(ResolvedTileCol::Numeric { values, validity })) => {
            fold_num_sum_in_place(slot_kind, *values, *validity, row, dst, d_valid)
        }
        (
            RiderKind::Min { .. } | RiderKind::Max { .. },
            Some(ResolvedTileCol::Numeric { values, validity }),
        ) => fold_num_extreme_in_place(slot_kind, *values, *validity, row, dst, d_valid),
        (RiderKind::Avg { .. }, Some(ResolvedTileCol::Numeric { values, validity })) => {
            let val = match values {
                ResolvedNumSlice::F32(_)
                | ResolvedNumSlice::F64(_)
                | ResolvedNumSlice::ArrowU64(_) => read_num_f64(*values, *validity, row),
                _ => read_num_i64(*values, *validity, row)?.map(|x| x as f64),
            };
            if let Some(v) = val {
                if d_valid {
                    dst[0] = (f64::from_bits(dst[0]) + v).to_bits();
                    dst[1] = dst[1].wrapping_add(1);
                } else {
                    dst[0] = v.to_bits();
                    dst[1] = 1;
                }
                Ok(true)
            } else {
                Ok(false)
            }
        }
        (_, Some(ResolvedTileCol::Fallback(view))) => {
            let mut tmp = [0_u64; 2];
            let valid = extract_rider_value(kind, view, row, &mut tmp[..slot_kind.words()])?;
            if valid {
                fold_rider_words_in_place(slot_kind, dst, &tmp[..slot_kind.words()], d_valid)?;
            }
            Ok(valid)
        }
        _ => Err(DataFusionError::Internal(
            "mismatched resolved tile column for in-place rider fold".to_owned(),
        )),
    }
}

/// One rider resolved once per tile into its typed fold, pair words, and
/// validity bit, so row and run loops skip per-row kind and column dispatch.
#[derive(Clone, Copy)]
pub(super) struct HoistedRider<'a> {
    fold: RunFold<'a>,
    dst_off: usize,
    word_len: usize,
    v_bit_mask: u64,
}

/// Resolves up to 8 riders once per tile outside the inner row loop.
#[inline]
pub(super) fn build_hoisted_riders<'a>(
    riders: &'a [RiderPlan],
    rider_v_pos: &[Option<usize>],
    col_at: impl Fn(usize) -> &'a ResolvedTileCol<'a>,
    key_words: usize,
) -> ([Option<HoistedRider<'a>>; 8], bool) {
    let mut out: [Option<HoistedRider<'a>>; 8] = [None; 8];
    for ((rider, pos), dst) in riders.iter().zip(rider_v_pos).zip(&mut out) {
        let col = pos.map(&col_at);
        let fold = match (&rider.kind, col) {
            (RiderKind::CountStar, _) => RunFold::CountStar,
            (
                RiderKind::Count { .. },
                Some(
                    ResolvedTileCol::Numeric { validity, .. }
                    | ResolvedTileCol::DictCodes { validity, .. }
                    | ResolvedTileCol::DictFingerprints { validity, .. },
                ),
            ) => RunFold::Count(*validity),
            (
                RiderKind::Sum { .. } | RiderKind::Min { .. } | RiderKind::Max { .. },
                Some(ResolvedTileCol::Numeric { values, validity }),
            ) => RunFold::Num(rider.slot_kind, *values, *validity),
            (RiderKind::Avg { .. }, Some(ResolvedTileCol::Numeric { values, validity })) => {
                RunFold::Avg(*values, *validity)
            }
            (kind, col) => RunFold::Row(kind, rider.slot_kind, col),
        };
        *dst = Some(HoistedRider {
            fold,
            dst_off: key_words + rider.rider_word_off,
            word_len: rider.word_len,
            v_bit_mask: 1_u64 << rider.valid_bit,
        });
    }
    let all_count_star = riders
        .iter()
        .all(|r| matches!(r.kind, RiderKind::CountStar));
    (out, all_count_star)
}

/// Folds one row of hoisted riders into `carried`, preserving sum, AVG
/// denominator, and validity across initial and continuation rows.
///
/// # Errors
///
/// Returns [`DataFusionError`] on lane/type mismatch or floating-point overflow.
#[inline]
pub(super) fn fold_hoisted_riders_row(
    hoisted: &[Option<HoistedRider<'_>>],
    row: usize,
    carried: &mut [u64],
    carried_valid: &mut u64,
    carried_null_seen: &mut bool,
    is_continuation: bool,
) -> DataFusionResult<()> {
    for hr in hoisted.iter().flatten() {
        let was_valid = is_continuation && (*carried_valid & hr.v_bit_mask) != 0;
        let (valid, nulls) = hr.fold_rows(row..row + 1, carried, was_valid)?;
        if valid {
            *carried_valid |= hr.v_bit_mask;
        }
        *carried_null_seen |= nulls;
    }
    Ok(())
}

/// Borrowed view list supporting stack-resident tiles (`<= 8` columns) with
/// zero heap allocation inside the hot loop.
#[derive(Clone, Copy)]
pub(super) enum TileViews<'a, 'b> {
    Slice(&'a [TileColView<'b>]),
    Stack(&'a [Option<TileColView<'b>>]),
}

impl<'a, 'b> TileViews<'a, 'b> {
    #[inline]
    pub(super) fn len(self) -> usize {
        match self {
            Self::Slice(s) => s.len(),
            Self::Stack(s) => s.len(),
        }
    }

    #[inline]
    pub(super) fn get(self, idx: usize) -> &'a TileColView<'b> {
        match self {
            Self::Slice(s) => &s[idx],
            Self::Stack(s) => s[idx].as_ref().expect("populated tile column slot"),
        }
    }
}

/// Stack-or-heap container for tile-resolved column views (`<= 8` columns stack-resident).
pub(super) struct ResolvedTileCols<'a> {
    stack: [Option<ResolvedTileCol<'a>>; 8],
    heap: Vec<ResolvedTileCol<'a>>,
    is_stack: bool,
}

impl<'a> ResolvedTileCols<'a> {
    pub(super) fn resolve<'b>(views: TileViews<'a, 'b>, tile_len: usize) -> Self
    where
        'b: 'a,
    {
        let num_cols = views.len();
        if num_cols <= 8 {
            let mut stack: [Option<ResolvedTileCol<'a>>; 8] = [const { None }; 8];
            for (idx, dst) in stack[..num_cols].iter_mut().enumerate() {
                *dst = Some(ResolvedTileCol::resolve(views.get(idx), tile_len));
            }
            Self {
                stack,
                heap: Vec::new(),
                is_stack: true,
            }
        } else {
            Self {
                stack: [const { None }; 8],
                heap: (0..num_cols)
                    .map(|idx| ResolvedTileCol::resolve(views.get(idx), tile_len))
                    .collect(),
                is_stack: false,
            }
        }
    }

    #[inline]
    pub(super) fn get(&self, idx: usize) -> &ResolvedTileCol<'a> {
        if self.is_stack {
            self.stack[idx].as_ref().expect("resolved slot")
        } else {
            &self.heap[idx]
        }
    }
}

/// Returns `true` when `col` is proven to carry identical group/distinct key
/// materialization at `row` and `prev` within the same tile without hashing strings.
#[inline]
pub(super) fn resolved_col_rows_equal(
    col: &ResolvedTileCol<'_>,
    a: usize,
    b: usize,
    allow_fp: bool,
) -> bool {
    match col {
        ResolvedTileCol::Numeric { values, validity } => {
            let va = validity.is_valid(a);
            let vb = validity.is_valid(b);
            if va != vb {
                return false;
            }
            if !va {
                return true;
            }
            match *values {
                ResolvedNumSlice::I8(s) => s[a] == s[b],
                ResolvedNumSlice::I16(s) => s[a] == s[b],
                ResolvedNumSlice::I32(s) => s[a] == s[b],
                ResolvedNumSlice::I64(s) => s[a] == s[b],
                ResolvedNumSlice::U8(s) => s[a] == s[b],
                ResolvedNumSlice::U16(s) => s[a] == s[b],
                ResolvedNumSlice::U32(s) => s[a] == s[b],
                ResolvedNumSlice::PrimU64(s) | ResolvedNumSlice::ArrowU64(s) => s[a] == s[b],
                ResolvedNumSlice::F32(s) => s[a].to_bits() == s[b].to_bits(),
                ResolvedNumSlice::F64(s) => s[a].to_bits() == s[b].to_bits(),
            }
        }
        ResolvedTileCol::DictCodes {
            codes, validity, ..
        } => {
            let va = validity.is_valid(a);
            let vb = validity.is_valid(b);
            va == vb && (!va || codes[a] == codes[b])
        }
        ResolvedTileCol::DictFingerprints {
            fingerprints,
            validity,
            ..
        } if allow_fp => {
            let va = validity.is_valid(a);
            let vb = validity.is_valid(b);
            va == vb && (!va || fingerprints[a] == fingerprints[b])
        }
        ResolvedTileCol::DictFingerprints { .. } | ResolvedTileCol::Fallback(_) => false,
    }
}

/// Reads an integer lane element as a canonical `u64` word (`i64::cast_unsigned`
/// when `signed`, zero-extended `u64` otherwise).
#[inline]
pub(super) fn read_int_slice_word(values: ResolvedNumSlice<'_>, row: usize, signed: bool) -> u64 {
    if signed {
        match values {
            ResolvedNumSlice::I8(s) => i64::from(s[row]).cast_unsigned(),
            ResolvedNumSlice::I16(s) => i64::from(s[row]).cast_unsigned(),
            ResolvedNumSlice::I32(s) => i64::from(s[row]).cast_unsigned(),
            ResolvedNumSlice::I64(s) => s[row].cast_unsigned(),
            ResolvedNumSlice::U8(s) => u64::from(s[row]),
            ResolvedNumSlice::U16(s) => u64::from(s[row]),
            ResolvedNumSlice::U32(s) => u64::from(s[row]),
            ResolvedNumSlice::PrimU64(s) | ResolvedNumSlice::ArrowU64(s) => s[row],
            ResolvedNumSlice::F32(_) | ResolvedNumSlice::F64(_) => 0,
        }
    } else {
        match values {
            ResolvedNumSlice::U8(s) => u64::from(s[row]),
            ResolvedNumSlice::U16(s) => u64::from(s[row]),
            ResolvedNumSlice::U32(s) => u64::from(s[row]),
            ResolvedNumSlice::PrimU64(s) | ResolvedNumSlice::ArrowU64(s) => s[row],
            ResolvedNumSlice::I8(s) => i64::from(s[row]).cast_unsigned(),
            ResolvedNumSlice::I16(s) => i64::from(s[row]).cast_unsigned(),
            ResolvedNumSlice::I32(s) => i64::from(s[row]).cast_unsigned(),
            ResolvedNumSlice::I64(s) => s[row].cast_unsigned(),
            ResolvedNumSlice::F32(_) | ResolvedNumSlice::F64(_) => 0,
        }
    }
}

/// Returns `true` if `values` is an integer slice compatible with `read_int_slice_word`.
#[inline]
pub(super) const fn is_int_num_slice(values: ResolvedNumSlice<'_>, signed: bool) -> bool {
    match values {
        ResolvedNumSlice::F32(_) | ResolvedNumSlice::F64(_) => false,
        ResolvedNumSlice::PrimU64(_) | ResolvedNumSlice::ArrowU64(_) if signed => false,
        _ => true,
    }
}

/// Folds `read(row)` over `rows` into a typed accumulator (`None` until the first
/// non-NULL value), returning the encoded accumulator and whether a NULL was seen.
///
/// # Errors
///
/// Propagates errors from `read` and `step`.
#[inline]
fn fold_lane_run<T: Copy, O>(
    rows: Range<usize>,
    read: impl Fn(usize) -> DataFusionResult<Option<T>>,
    mut acc: Option<T>,
    step: impl Fn(T, T) -> DataFusionResult<T>,
    encode: impl Fn(T) -> O,
) -> DataFusionResult<(Option<O>, bool)> {
    let mut nulls = false;
    for row in rows {
        match (read(row)?, acc) {
            (Some(v), Some(a)) => acc = Some(step(a, v)?),
            (Some(v), None) => acc = Some(v),
            (None, _) => nulls = true,
        }
    }
    Ok((acc.map(encode), nulls))
}

/// Folds a numeric `SUM`/`MIN`/`MAX` rider over a run with the readers and
/// arithmetic of [`fold_resolved_rider_in_place`]; returns `(valid, saw_null)`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on lane mismatch, floating-point overflow, or a
/// non-numeric slot.
fn fold_num_run(
    slot: SlotKind,
    (values, validity): (ResolvedNumSlice<'_>, ResolvedValidity<'_>),
    rows: Range<usize>,
    dst: &mut u64,
    was_valid: bool,
) -> DataFusionResult<(bool, bool)> {
    let i64_at = |row| read_num_i64(values, validity, row);
    let u64_at = |row| read_num_u64(values, validity, row);
    let f64_at = |row| Ok(read_num_f64(values, validity, row));
    let f32_at = |row| Ok(read_num_f64(values, validity, row).map(f64_to_f32_checked));
    let (si, su) = (
        was_valid.then_some(dst.cast_signed()),
        was_valid.then_some(*dst),
    );
    let sf = was_valid.then_some(f64::from_bits(*dst));
    let (word, nulls) = match slot {
        SlotKind::SumI64 => fold_lane_run(
            rows,
            i64_at,
            si,
            |a, v| Ok(a.wrapping_add(v)),
            i64::cast_unsigned,
        )?,
        SlotKind::MinI64 => {
            fold_lane_run(rows, i64_at, si, |a, v| Ok(a.min(v)), i64::cast_unsigned)?
        }
        SlotKind::MaxI64 => {
            fold_lane_run(rows, i64_at, si, |a, v| Ok(a.max(v)), i64::cast_unsigned)?
        }
        SlotKind::SumU64 => fold_lane_run(rows, u64_at, su, |a, v| Ok(a.wrapping_add(v)), |a| a)?,
        SlotKind::MinU64 => fold_lane_run(rows, u64_at, su, |a, v| Ok(a.min(v)), |a| a)?,
        SlotKind::MaxU64 => fold_lane_run(rows, u64_at, su, |a, v| Ok(a.max(v)), |a| a)?,
        SlotKind::SumF64 => fold_lane_run(rows, f64_at, sf, float8_pl, f64::to_bits)?,
        SlotKind::SumF32 => {
            let acc = sf.map(f64_to_f32_checked);
            fold_lane_run(rows, f32_at, acc, float4_pl, |a| f64::from(a).to_bits())?
        }
        SlotKind::MinF64 => {
            let min = |a, v| Ok(std::cmp::min_by(v, a, f64::total_cmp));
            fold_lane_run(rows, f64_at, sf, min, f64::to_bits)?
        }
        SlotKind::MaxF64 => {
            let max = |a, v| Ok(std::cmp::max_by(v, a, f64::total_cmp));
            fold_lane_run(rows, f64_at, sf, max, f64::to_bits)?
        }
        _ => {
            return Err(DataFusionError::Internal(format!(
                "mismatched slot kind {slot:?} for numeric run rider"
            )));
        }
    };
    if let Some(w) = word {
        *dst = w;
    }
    Ok((word.is_some(), nulls))
}

/// Typed run fold of one carried rider, decided once per tile.
#[derive(Clone, Copy)]
enum RunFold<'a> {
    /// `COUNT(*)`: adds the run length.
    CountStar,
    /// `COUNT(x)`: adds the run's valid rows.
    Count(ResolvedValidity<'a>),
    /// Numeric `SUM`/`MIN`/`MAX` folded by [`fold_num_run`].
    Num(SlotKind, ResolvedNumSlice<'a>, ResolvedValidity<'a>),
    /// Numeric `AVG` sum + count.
    Avg(ResolvedNumSlice<'a>, ResolvedValidity<'a>),
    /// Any other rider/column pairing, folded row by row.
    Row(&'a RiderKind, SlotKind, Option<&'a ResolvedTileCol<'a>>),
}

impl HoistedRider<'_> {
    /// Folds every row of `rows` into this rider's words of `carried`, where
    /// `was_valid` is the rider's current validity; returns `(valid, saw_null)`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on lane/type mismatch or floating-point overflow.
    #[inline]
    fn fold_rows(
        &self,
        rows: Range<usize>,
        carried: &mut [u64],
        was_valid: bool,
    ) -> DataFusionResult<(bool, bool)> {
        let d = self.dst_off;
        Ok(match self.fold {
            RunFold::CountStar => {
                let n = rows.len() as u64;
                carried[d] = if was_valid {
                    carried[d].wrapping_add(n)
                } else {
                    n
                };
                (true, false)
            }
            RunFold::Count(validity) => {
                let n = rows.clone().filter(|&row| validity.is_valid(row)).count();
                carried[d] = carried[d].wrapping_add(n as u64);
                (was_valid || n > 0, n < rows.len())
            }
            RunFold::Num(slot, values, validity) => fold_num_run(
                slot,
                (values, validity),
                rows.clone(),
                &mut carried[d],
                was_valid,
            )?,
            RunFold::Avg(values, validity) => {
                let float = matches!(
                    values,
                    ResolvedNumSlice::F32(_)
                        | ResolvedNumSlice::F64(_)
                        | ResolvedNumSlice::ArrowU64(_)
                );
                let read = |row| {
                    let v = if float {
                        read_num_f64(values, validity, row)
                    } else {
                        read_num_i64(values, validity, row)?.map(|x| x as f64)
                    };
                    Ok(v.map(|v| (v, 1_u64)))
                };
                let acc = was_valid.then_some((f64::from_bits(carried[d]), carried[d + 1]));
                let add = |a: (f64, u64), v: (f64, u64)| Ok((a.0 + v.0, a.1.wrapping_add(1)));
                let (out, nulls) = fold_lane_run(rows.clone(), read, acc, add, |a| a)?;
                if let Some((sum, n)) = out {
                    (carried[d], carried[d + 1]) = (sum.to_bits(), n);
                }
                (out.is_some(), nulls)
            }
            RunFold::Row(kind, slot, col) => {
                let (mut valid, mut nulls) = (was_valid, false);
                for row in rows.clone() {
                    let dst = &mut carried[d..d + self.word_len];
                    if fold_resolved_rider_in_place(kind, slot, col, row, dst, valid)? {
                        valid = true;
                    } else {
                        nulls = true;
                    }
                }
                (valid, nulls)
            }
        })
    }
}

/// Up to eight carried riders of one tile bound for run-at-a-time folding into a
/// pair whose validity bitmap and `null_seen` byte share one word. Every row of
/// a run contributes to every rider, so repeated pairs keep rider multiplicity.
pub(super) struct RunRiders<'a> {
    riders: [Option<HoistedRider<'a>>; 8],
    v_off: usize,
    null_seen_mask: u64,
}

impl<'a> RunRiders<'a> {
    /// Binds `riders` against this tile's resolved columns, or returns `None`
    /// when there are more than eight riders or validity spans several words.
    pub(super) fn bind(
        riders: &'a [RiderPlan],
        rider_v_pos: &[Option<usize>],
        col_at: impl Fn(usize) -> &'a ResolvedTileCol<'a>,
        pair_desc: &RecordDesc,
    ) -> Option<Self> {
        let v_off = pair_desc.validity?;
        if riders.len() > 8 || pair_desc.words() != v_off + 1 {
            return None;
        }
        let (out, _) = build_hoisted_riders(riders, rider_v_pos, col_at, pair_desc.key_words);
        let byte_idx = pair_desc.slots.len().div_ceil(8);
        Some(Self {
            riders: out,
            v_off,
            null_seen_mask: 1_u64 << ((byte_idx % 8) * 8),
        })
    }

    /// Folds every row of `rows` (one run of identical pair keys) into `pair`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on floating-point overflow or rider lane
    /// mismatch.
    pub(super) fn fold_run(&self, rows: Range<usize>, pair: &mut [u64]) -> DataFusionResult<()> {
        let mut valid_word = pair[self.v_off];
        let mut saw_null = false;
        for r in self.riders.iter().flatten() {
            let (valid, nulls) = r.fold_rows(rows.clone(), pair, valid_word & r.v_bit_mask != 0)?;
            if valid {
                valid_word |= r.v_bit_mask;
            }
            saw_null |= nulls;
        }
        if saw_null {
            valid_word |= self.null_seen_mask;
        }
        pair[self.v_off] = valid_word;
        Ok(())
    }
}

/// Distinct argument lane of a [`DictGroupPairTile`].
#[derive(Clone, Copy)]
enum DictPairArg<'a> {
    /// Integer argument read as one canonical word (`true` when signed).
    Int(ResolvedNumSlice<'a>, bool),
    /// Dictionary argument read as its 128-bit fingerprint.
    Fingerprints(&'a [[u64; 2]]),
}

/// One tile of the single-argument dictionary pair shape (one `Bytes` group on
/// prepared dictionary codes, one distinct argument, no ordinary riders) with
/// fingerprints, part, argument lane, and pair layout bound once. A NULL group
/// writes zero fingerprint words, its null flag, and an unset `MINCODE_NONE`
/// representative, so it never equals `''`; a NULL argument is zeroed and flagged.
/// Group identity is the same fingerprint image generic extraction writes.
pub(super) struct DictGroupPairTile<'a> {
    pair: SingleArgPairLayout,
    codes: &'a [u32],
    validity: ResolvedValidity<'a>,
    lane: &'a PreparedDictLane,
    part_id: u32,
    arg: DictPairArg<'a>,
    arg_validity: ResolvedValidity<'a>,
    /// Forced routing hash applied exactly as generic `Bytes` group extraction.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) forced_hash: Option<u64>,
    /// Valid group rows whose routing hash `forced_hash` overrode.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) forced_hits: usize,
}

impl<'a> DictGroupPairTile<'a> {
    /// Binds the tile, or returns `None` for any other layout, a group lane
    /// without prepared codes and fingerprints, an argument lane needing
    /// generic extraction, or Arrow-backed (ancestor-combined) validity.
    pub(super) fn bind(
        layout: &DistinctEngineLayout,
        group: &'a ResolvedTileCol<'a>,
        arg: &'a ResolvedTileCol<'a>,
    ) -> Option<Self> {
        if !layout.riders.is_empty()
            || layout.spec.distincts.len() != 1
            || !matches!(
                layout.group_cols[..],
                [GroupColRep::Bytes {
                    key_word: 0,
                    rep_rider_idx: 0,
                    ..
                }]
            )
        {
            return None;
        }
        let ResolvedTileCol::DictCodes {
            codes,
            validity,
            lane,
            part_id,
            ..
        } = *group
        else {
            return None;
        };
        let (arg, arg_validity) = match (layout.spec.distincts[0].val_kind, arg) {
            (
                kind @ (DistinctValKind::I32 | DistinctValKind::I64 | DistinctValKind::U64),
                &ResolvedTileCol::Numeric { values, validity },
            ) => {
                let signed = kind != DistinctValKind::U64;
                if !is_int_num_slice(values, signed)
                    || matches!(validity, ResolvedValidity::Arrow { .. })
                {
                    return None;
                }
                (DictPairArg::Int(values, signed), validity)
            }
            (
                DistinctValKind::Bytes,
                &ResolvedTileCol::DictFingerprints {
                    fingerprints,
                    validity,
                    ..
                },
            ) => (DictPairArg::Fingerprints(fingerprints), validity),
            _ => return None,
        };
        Some(Self {
            pair: SingleArgPairLayout::bind(&layout.fold)?,
            codes,
            validity,
            lane: lane.binding().fingerprints_slice().map(|_| lane)?,
            part_id,
            arg,
            arg_validity,
            #[cfg(any(test, feature = "test-support"))]
            forced_hash: None,
            #[cfg(any(test, feature = "test-support"))]
            forced_hits: 0,
        })
    }

    /// Writes one pair per row of `0..tile_len` into `push`, skipping a row
    /// whose representative and argument equal the previous row's (its pair
    /// is identical, so `T1` would absorb it).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when a valid code has no bound
    /// fingerprint, and propagates errors from `push`.
    pub(super) fn push_pairs(
        &mut self,
        tile_len: usize,
        mut push: impl FnMut(&[u64]) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        let mut pair = self.pair.template();
        let mut prev = None;
        for row in 0..tile_len {
            let (group, flags, rep) = if self.validity.is_valid(row) {
                let code = self.codes[row];
                let fp = self.lane.binding().fingerprint(code).ok_or_else(|| {
                    DataFusionError::Execution(format!("dict code {code} missing fingerprint"))
                })?;
                #[cfg(any(test, feature = "test-support"))]
                let fp = self.forced_hash.map_or(fp, |forced| {
                    let mut fp = fp;
                    force_route_collision(&mut fp, 0, forced);
                    self.forced_hits += 1;
                    fp
                });
                (fp, 0, CodeRepresentative::new(self.part_id, code).word())
            } else {
                ([0, 0], 1, MINCODE_NONE)
            };
            let arg = self.arg_validity.is_valid(row).then(|| match self.arg {
                DictPairArg::Int(values, signed) => [read_int_slice_word(values, row, signed), 0],
                DictPairArg::Fingerprints(fps) => fps[row],
            });
            if prev == Some((rep, arg)) {
                continue;
            }
            prev = Some((rep, arg));
            let arg_len = 1 + usize::from(matches!(self.arg, DictPairArg::Fingerprints(_)));
            let arg_words = arg.as_ref().map(|w| &w[..arg_len]);
            self.pair
                .write(&mut pair, &group, flags, arg_words, &[rep], flags ^ 1);
            push(&pair[..self.pair.words()])?;
        }
        Ok(())
    }
}
