//! Arrow [`RecordBatch`] emission from bounded [`OwnedOutput`] slices,
//! resolving retained dictionary representatives ONLY for winning rows.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{
    ArrayRef, BinaryBuilder, BinaryViewBuilder, BooleanBuilder, Date32Builder, Date64Builder,
    Decimal128Builder, Float64Builder, Int8Builder, Int16Builder, Int32Builder, Int64Builder,
    LargeBinaryBuilder, LargeStringBuilder, ListBuilder, StringBuilder, StringViewBuilder,
    TimestampMicrosecondBuilder, TimestampMillisecondBuilder, TimestampNanosecondBuilder,
    TimestampSecondBuilder, UInt8Builder, UInt16Builder, UInt32Builder, UInt64Builder,
    new_empty_array,
};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit};
use arrow::record_batch::RecordBatch;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
use tokio_util::sync::CancellationToken;

use crate::oracle::engine::distinct::extract_pair_tag_and_flag;
use crate::oracle::engine::region::{OWNER_HDR_BYTES, OwnedOutput, RUN_DIR_OFF, ResultForm};
use crate::oracle::engine::topk::{CANCEL_POLL_INTERVAL, check_cancel, unpack_u32_pair};
use crate::oracle::engine::{MINCODE_NONE, RecordDesc, fold_slot_between, record_valid};
use crate::oracle::fused::memory::FusedReservation;
use crate::oracle::fused::merge::{DistinctTopKOrderBy, DistinctTopKSpec, RiderKind};

use super::plan::{
    DistinctEngineLayout, GroupColRep, RiderPlan, TextPart, with_resolved_rep_bytes,
};
use super::spec::DistinctValKind;

/// Visits every live record inside `output` according to `form`, polling
/// `cancel` at [`CANCEL_POLL_INTERVAL`] intervals.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or visitor failure.
pub(crate) fn visit_owned_output_records(
    output: &OwnedOutput,
    form: ResultForm,
    rec_words: usize,
    cancel: &CancellationToken,
    mut visitor: impl FnMut(&[u64]) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    let words = output.words();
    if words.is_empty() {
        return Ok(());
    }
    let (len, _) = unpack_u32_pair(words[0]);
    if len == 0 {
        return Ok(());
    }
    match form {
        ResultForm::CountTopK { .. } => {
            let start = OWNER_HDR_BYTES / 8;
            let end = start + (len as usize) * rec_words;
            if end > words.len() {
                return Err(DataFusionError::Internal(
                    "OwnedOutput Top-K slice out of bounds".to_owned(),
                ));
            }
            for (idx, rec) in words[start..end].chunks_exact(rec_words).enumerate() {
                if idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    check_cancel(cancel)?;
                }
                visitor(rec)?;
            }
        }
        ResultForm::Runs => {
            let (_, num_runs) = unpack_u32_pair(words[1]);
            let mut visited = 0_usize;
            for r in 0..num_runs as usize {
                let (off_bytes, count) = unpack_u32_pair(words[RUN_DIR_OFF / 8 + r]);
                if count == 0 {
                    continue;
                }
                let start = (off_bytes as usize) / 8;
                let end = start + (count as usize) * rec_words;
                if end > words.len() {
                    return Err(DataFusionError::Internal(
                        "OwnedOutput run slice out of bounds".to_owned(),
                    ));
                }
                for rec in words[start..end].chunks_exact(rec_words) {
                    if visited.is_multiple_of(CANCEL_POLL_INTERVAL) {
                        check_cancel(cancel)?;
                    }
                    visited += 1;
                    visitor(rec)?;
                }
            }
        }
        #[cfg(test)]
        ResultForm::KeyTopK { .. } => {
            unreachable!("distinct_exec never uses ResultForm::KeyTopK");
        }
    }
    Ok(())
}

/// Ordering comparator value extracted from a group accumulator record for
/// Top-K selection when `Runs` or multi-owner merge is used.
#[derive(Clone, Copy)]
enum SortScalar {
    Null,
    I64(i64),
    U64(u64),
    F64(f64),
}

/// Compares two [`SortScalar`]s respecting `descending` and `nulls_first`.
fn cmp_sort_scalar(a: SortScalar, b: SortScalar, desc: bool, nulls_first: bool) -> Ordering {
    let base = match (a, b) {
        (SortScalar::Null, SortScalar::Null) => Ordering::Equal,
        (SortScalar::Null, _) => {
            return if nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        (_, SortScalar::Null) => {
            return if nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            };
        }
        (SortScalar::I64(x), SortScalar::I64(y)) => x.cmp(&y),
        (SortScalar::U64(x), SortScalar::U64(y)) => x.cmp(&y),
        (SortScalar::F64(x), SortScalar::F64(y)) => x.total_cmp(&y),
        _ => Ordering::Equal,
    };
    if desc { base.reverse() } else { base }
}

/// Extracts the primary Top-K sort scalar from an `acc_desc` record.
fn extract_topk_primary(
    rec: &[u64],
    layout: &DistinctEngineLayout,
    tk: DistinctTopKSpec,
) -> SortScalar {
    let acc_desc = &layout.fold.accumulator;
    match tk.order_by {
        DistinctTopKOrderBy::DistinctCount(d_idx) => {
            let slot_idx = layout.fold.distinct.as_ref().expect("distinct").count_slots[d_idx];
            let off = acc_desc.slots[slot_idx].offset;
            SortScalar::I64(i64::from_ne_bytes(rec[off].to_ne_bytes()))
        }
        DistinctTopKOrderBy::Rider(r_idx) => {
            let rider = &layout.riders[r_idx];
            let off = acc_desc.slots[rider.acc_slot_idx].offset;
            let valid =
                acc_desc.validity.is_none() || record_valid(acc_desc, rec, rider.acc_slot_idx);
            match &rider.kind {
                RiderKind::CountStar | RiderKind::Count { .. } => {
                    let v = if valid {
                        i64::from_ne_bytes(rec[off].to_ne_bytes())
                    } else {
                        0
                    };
                    SortScalar::I64(v)
                }
                RiderKind::Sum { output_type, .. }
                | RiderKind::Min {
                    data_type: output_type,
                }
                | RiderKind::Max {
                    data_type: output_type,
                } => {
                    if !valid {
                        return SortScalar::Null;
                    }
                    match output_type {
                        DataType::Float32 | DataType::Float64 => {
                            SortScalar::F64(f64::from_bits(rec[off]))
                        }
                        DataType::UInt8
                        | DataType::UInt16
                        | DataType::UInt32
                        | DataType::UInt64 => SortScalar::U64(rec[off]),
                        _ => SortScalar::I64(i64::from_ne_bytes(rec[off].to_ne_bytes())),
                    }
                }
                RiderKind::Avg { .. } => {
                    if !valid || rec[off + 1] == 0 {
                        SortScalar::Null
                    } else {
                        SortScalar::F64(f64::from_bits(rec[off]) / (rec[off + 1] as f64))
                    }
                }
            }
        }
    }
}

/// Compares tie-break group key `0` across two `acc_desc` records.
fn cmp_key0_tie(
    a: &[u64],
    b: &[u64],
    layout: &DistinctEngineLayout,
    worker_parts: &[Vec<TextPart>],
    desc: bool,
    nulls_first: bool,
) -> DataFusionResult<Ordering> {
    let Some(&rep) = layout.group_cols.first() else {
        return Ok(Ordering::Equal);
    };
    let a_null = (a[layout.group_words] & 1) != 0;
    let b_null = (b[layout.group_words] & 1) != 0;
    match (a_null, b_null) {
        (true, true) => return Ok(Ordering::Equal),
        (true, false) => {
            return Ok(if nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            });
        }
        (false, true) => {
            return Ok(if nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            });
        }
        (false, false) => {}
    }
    let ord = match rep {
        GroupColRep::SignedI64 { key_word, .. } => i64::from_ne_bytes(a[key_word].to_ne_bytes())
            .cmp(&i64::from_ne_bytes(b[key_word].to_ne_bytes())),
        GroupColRep::UnsignedU64 { key_word, .. } | GroupColRep::Boolean { key_word, .. } => {
            a[key_word].cmp(&b[key_word])
        }
        GroupColRep::Float64 { key_word, .. } => {
            f64::from_bits(a[key_word]).total_cmp(&f64::from_bits(b[key_word]))
        }
        GroupColRep::Decimal128 { key_word, .. } => {
            let av = (u128::from(a[key_word]) | (u128::from(a[key_word + 1]) << 64)).cast_signed();
            let bv = (u128::from(b[key_word]) | (u128::from(b[key_word + 1]) << 64)).cast_signed();
            av.cmp(&bv)
        }
        GroupColRep::Bytes { rep_rider_idx, .. } => {
            let acc_slot = 2 + rep_rider_idx;
            let a_rep = a[layout.fold.accumulator.slots[acc_slot].offset];
            let b_rep = b[layout.fold.accumulator.slots[acc_slot].offset];
            with_resolved_rep_bytes(worker_parts, a_rep, |ab| {
                with_resolved_rep_bytes(worker_parts, b_rep, |bb| Ok(ab.cmp(bb)))
            })?
        }
    };
    Ok(if desc { ord.reverse() } else { ord })
}

/// Context for building one group Arrow column from accumulator records.
struct GroupColOutCtx<'a> {
    rep: GroupColRep,
    g_idx: usize,
    logical_dt: &'a DataType,
    group_words: usize,
    acc_desc: &'a RecordDesc,
    worker_parts: &'a [Vec<TextPart>],
    cancel: &'a CancellationToken,
}

/// Core typed Arrow array builder for one group column.
/// Decodes a signed `i8` from the low byte of a `u64` record word.
#[inline]
fn word_to_i8(word: u64) -> i8 {
    i8::from_ne_bytes([u8::try_from(word & 0xff).unwrap_or(0)])
}

/// Decodes a signed `i16` from the low 16 bits of a `u64` record word.
#[inline]
fn word_to_i16(word: u64) -> i16 {
    i16::from_ne_bytes(u16::try_from(word & 0xffff).unwrap_or(0).to_ne_bytes())
}

/// Decodes a signed `i32` from the low 32 bits of a `u64` record word.
#[inline]
fn word_to_i32(word: u64) -> i32 {
    i32::from_ne_bytes(
        u32::try_from(word & u64::from(u32::MAX))
            .unwrap_or(0)
            .to_ne_bytes(),
    )
}

/// Decodes an `f32` from stored IEEE-754 `f64` bits without truncation lint.
#[inline]
fn word_to_f32(word: u64) -> f32 {
    num_traits::ToPrimitive::to_f32(&f64::from_bits(word)).unwrap_or(f32::NAN)
}

/// Builds a nullable primitive Arrow column from `records[..][word_off]`.
fn build_prim_col<P: arrow::datatypes::ArrowPrimitiveType>(
    records: &[&[u64]],
    word_off: usize,
    is_valid_at: impl Fn(&[u64]) -> bool,
    cancel: &CancellationToken,
    mut decode: impl FnMut(u64) -> P::Native,
) -> DataFusionResult<ArrayRef> {
    let mut builder = arrow::array::PrimitiveBuilder::<P>::with_capacity(records.len());
    for (row_idx, &rec) in records.iter().enumerate() {
        if row_idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
            check_cancel(cancel)?;
        }
        if is_valid_at(rec) {
            builder.append_value(decode(rec[word_off]));
        } else {
            builder.append_null();
        }
    }
    Ok(Arc::new(builder.finish()))
}

/// Builds a `List<P>` Arrow column from `group_lists[..][d_idx]`.
fn build_prim_list_col<P: arrow::datatypes::ArrowPrimitiveType>(
    group_lists: &[Vec<Vec<[u64; 2]>>],
    d_idx: usize,
    item_builder: arrow::array::PrimitiveBuilder<P>,
    cancel: &CancellationToken,
    mut decode: impl FnMut(u64) -> P::Native,
) -> DataFusionResult<ArrayRef> {
    let mut lb = ListBuilder::new(item_builder);
    for (gi, g) in group_lists.iter().enumerate() {
        if gi.is_multiple_of(CANCEL_POLL_INTERVAL) {
            check_cancel(cancel)?;
        }
        for w in &g[d_idx] {
            lb.values().append_value(decode(w[0]));
        }
        lb.append(true);
    }
    Ok(Arc::new(lb.finish()))
}

/// Builds a boolean group output array from record flags/words.
fn build_boolean_group_col(
    records: &[&[u64]],
    kw: usize,
    is_null_at: impl Fn(&[u64]) -> bool,
    cancel: &CancellationToken,
) -> DataFusionResult<ArrayRef> {
    let mut builder = BooleanBuilder::with_capacity(records.len());
    for (row_idx, &rec) in records.iter().enumerate() {
        if row_idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
            check_cancel(cancel)?;
        }
        if is_null_at(rec) {
            builder.append_null();
        } else {
            builder.append_value(rec[kw] != 0);
        }
    }
    Ok(Arc::new(builder.finish()))
}

/// Builds a `Decimal128` group output array from two-word record keys.
fn build_decimal128_group_col(
    records: &[&[u64]],
    kw: usize,
    prec: u8,
    scale: i8,
    is_null_at: impl Fn(&[u64]) -> bool,
    cancel: &CancellationToken,
) -> DataFusionResult<ArrayRef> {
    let mut builder = Decimal128Builder::with_capacity(records.len());
    for (row_idx, &rec) in records.iter().enumerate() {
        if row_idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
            check_cancel(cancel)?;
        }
        if is_null_at(rec) {
            builder.append_null();
        } else {
            let raw = (u128::from(rec[kw]) | (u128::from(rec[kw + 1]) << 64)).cast_signed();
            builder.append_value(raw);
        }
    }
    let arr = builder
        .finish()
        .with_precision_and_scale(prec, scale)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    Ok(Arc::new(arr))
}

/// Builds integer, date, and timestamp group columns from record words.
fn build_temporal_or_int_group_col(
    logical: &DataType,
    records: &[&[u64]],
    kw: usize,
    is_valid_at: impl Fn(&[u64]) -> bool,
    is_null_at: impl Fn(&[u64]) -> bool,
    cancel: &CancellationToken,
) -> DataFusionResult<ArrayRef> {
    match logical {
        DataType::Int8 => build_prim_col::<arrow::datatypes::Int8Type>(
            records,
            kw,
            is_valid_at,
            cancel,
            word_to_i8,
        ),
        DataType::Int16 => build_prim_col::<arrow::datatypes::Int16Type>(
            records,
            kw,
            is_valid_at,
            cancel,
            word_to_i16,
        ),
        DataType::Int32 => build_prim_col::<arrow::datatypes::Int32Type>(
            records,
            kw,
            is_valid_at,
            cancel,
            word_to_i32,
        ),
        DataType::Int64 => {
            build_prim_col::<arrow::datatypes::Int64Type>(records, kw, is_valid_at, cancel, |w| {
                i64::from_ne_bytes(w.to_ne_bytes())
            })
        }
        DataType::Date32 => build_prim_col::<arrow::datatypes::Date32Type>(
            records,
            kw,
            is_valid_at,
            cancel,
            word_to_i32,
        ),
        DataType::Date64 => {
            build_prim_col::<arrow::datatypes::Date64Type>(records, kw, is_valid_at, cancel, |w| {
                i64::from_ne_bytes(w.to_ne_bytes())
            })
        }
        DataType::Timestamp(unit, tz) => {
            build_timestamp_col(*unit, tz.clone(), records, kw, is_null_at, cancel)
        }
        DataType::UInt8 => {
            build_prim_col::<arrow::datatypes::UInt8Type>(records, kw, is_valid_at, cancel, |w| {
                u8::try_from(w & 0xff).unwrap_or(0)
            })
        }
        DataType::UInt16 => {
            build_prim_col::<arrow::datatypes::UInt16Type>(records, kw, is_valid_at, cancel, |w| {
                u16::try_from(w & 0xffff).unwrap_or(0)
            })
        }
        DataType::UInt32 => {
            build_prim_col::<arrow::datatypes::UInt32Type>(records, kw, is_valid_at, cancel, |w| {
                u32::try_from(w & u64::from(u32::MAX)).unwrap_or(0)
            })
        }
        DataType::UInt64 => {
            build_prim_col::<arrow::datatypes::UInt64Type>(records, kw, is_valid_at, cancel, |w| w)
        }
        other => Err(DataFusionError::Plan(format!(
            "unsupported integer/temporal group output type {other:?}"
        ))),
    }
}

/// Builds one group output column from final/partial [`OwnedOutput`] records.
fn build_group_column_at(
    ctx: &GroupColOutCtx<'_>,
    records: &[&[u64]],
) -> DataFusionResult<ArrayRef> {
    let GroupColOutCtx {
        rep,
        g_idx,
        logical_dt,
        group_words,
        acc_desc,
        worker_parts,
        cancel,
    } = *ctx;
    let is_null_at = |rec: &[u64]| ((rec[group_words] >> g_idx) & 1) != 0;
    let is_valid_at = |rec: &[u64]| ((rec[group_words] >> g_idx) & 1) == 0;
    let kw = match rep {
        GroupColRep::SignedI64 { key_word, .. }
        | GroupColRep::UnsignedU64 { key_word, .. }
        | GroupColRep::Boolean { key_word, .. }
        | GroupColRep::Float64 { key_word, .. }
        | GroupColRep::Decimal128 { key_word, .. }
        | GroupColRep::Bytes { key_word, .. } => key_word,
    };

    let logical = match logical_dt {
        DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
        other => other,
    };

    match logical {
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::Date32
        | DataType::Date64
        | DataType::Timestamp(..)
        | DataType::UInt8
        | DataType::UInt16
        | DataType::UInt32
        | DataType::UInt64 => {
            build_temporal_or_int_group_col(logical, records, kw, is_valid_at, is_null_at, cancel)
        }
        DataType::Boolean => build_boolean_group_col(records, kw, is_null_at, cancel),
        DataType::Float32 => build_prim_col::<arrow::datatypes::Float32Type>(
            records,
            kw,
            is_valid_at,
            cancel,
            word_to_f32,
        ),
        DataType::Float64 => build_prim_col::<arrow::datatypes::Float64Type>(
            records,
            kw,
            is_valid_at,
            cancel,
            f64::from_bits,
        ),
        DataType::Decimal128(prec, scale) => {
            build_decimal128_group_col(records, kw, *prec, *scale, is_null_at, cancel)
        }
        DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView => {
            let GroupColRep::Bytes { rep_rider_idx, .. } = rep else {
                return Err(DataFusionError::Internal(
                    "expected Bytes group rep".to_owned(),
                ));
            };
            let rep_off = acc_desc.slots[2 + rep_rider_idx].offset;
            build_bytes_group_col(logical, records, rep_off, is_null_at, worker_parts, cancel)
        }
        other => Err(DataFusionError::Plan(format!(
            "unsupported group output type {other:?}"
        ))),
    }
}

/// Builds a timestamp column from signed 64-bit record words.
fn build_timestamp_col(
    unit: TimeUnit,
    tz: Option<Arc<str>>,
    records: &[&[u64]],
    kw: usize,
    is_null_at: impl Fn(&[u64]) -> bool,
    cancel: &CancellationToken,
) -> DataFusionResult<ArrayRef> {
    let n = records.len();
    match unit {
        TimeUnit::Second => {
            let mut b = TimestampSecondBuilder::with_capacity(n).with_timezone_opt(tz);
            for (i, &rec) in records.iter().enumerate() {
                if i.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    check_cancel(cancel)?;
                }
                if is_null_at(rec) {
                    b.append_null();
                } else {
                    b.append_value(i64::from_ne_bytes(rec[kw].to_ne_bytes()));
                }
            }
            Ok(Arc::new(b.finish()))
        }
        TimeUnit::Millisecond => {
            let mut b = TimestampMillisecondBuilder::with_capacity(n).with_timezone_opt(tz);
            for (i, &rec) in records.iter().enumerate() {
                if i.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    check_cancel(cancel)?;
                }
                if is_null_at(rec) {
                    b.append_null();
                } else {
                    b.append_value(i64::from_ne_bytes(rec[kw].to_ne_bytes()));
                }
            }
            Ok(Arc::new(b.finish()))
        }
        TimeUnit::Microsecond => {
            let mut b = TimestampMicrosecondBuilder::with_capacity(n).with_timezone_opt(tz);
            for (i, &rec) in records.iter().enumerate() {
                if i.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    check_cancel(cancel)?;
                }
                if is_null_at(rec) {
                    b.append_null();
                } else {
                    b.append_value(i64::from_ne_bytes(rec[kw].to_ne_bytes()));
                }
            }
            Ok(Arc::new(b.finish()))
        }
        TimeUnit::Nanosecond => {
            let mut b = TimestampNanosecondBuilder::with_capacity(n).with_timezone_opt(tz);
            for (i, &rec) in records.iter().enumerate() {
                if i.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    check_cancel(cancel)?;
                }
                if is_null_at(rec) {
                    b.append_null();
                } else {
                    b.append_value(i64::from_ne_bytes(rec[kw].to_ne_bytes()));
                }
            }
            Ok(Arc::new(b.finish()))
        }
    }
}

/// Builds a UTF-8 or binary Arrow array by resolving `CodeRepresentative`
/// words for emitted rows only.
/// Shared builder loop resolving string/binary representative slices once per
/// output record into `B`.
fn build_bytes_col_with<B>(
    records: &[&[u64]],
    rep_off: usize,
    is_null_at: impl Fn(&[u64]) -> bool,
    worker_parts: &[Vec<TextPart>],
    cancel: &CancellationToken,
    mut builder: B,
    append_bytes: impl FnMut(&mut B, Option<&[u8]>) -> DataFusionResult<()>,
) -> DataFusionResult<B> {
    let mut append_bytes = append_bytes;
    for (i, &rec) in records.iter().enumerate() {
        if i.is_multiple_of(CANCEL_POLL_INTERVAL) {
            check_cancel(cancel)?;
        }
        if is_null_at(rec) || rec[rep_off] == MINCODE_NONE {
            append_bytes(&mut builder, None)?;
        } else {
            with_resolved_rep_bytes(worker_parts, rec[rep_off], |bs| {
                append_bytes(&mut builder, Some(bs))
            })?;
        }
    }
    Ok(builder)
}

/// Appends a UTF-8 string slice or null into `builder`.
fn push_utf8_opt<B>(
    bs: Option<&[u8]>,
    builder: &mut B,
    append_str: impl FnOnce(&mut B, &str),
    append_null: impl FnOnce(&mut B),
) -> DataFusionResult<()> {
    match bs {
        Some(bytes) => {
            let s =
                std::str::from_utf8(bytes).map_err(|e| DataFusionError::External(Box::new(e)))?;
            append_str(builder, s);
        }
        None => append_null(builder),
    }
    Ok(())
}

/// Resolves retained dictionary representatives for winning `records` only,
/// emitting an Arrow UTF-8 (`Utf8`, `LargeUtf8`, `Utf8View`) array.
fn build_utf8_group_col(
    dt: &DataType,
    records: &[&[u64]],
    rep_off: usize,
    is_null_at: impl Fn(&[u64]) -> bool,
    worker_parts: &[Vec<TextPart>],
    cancel: &CancellationToken,
) -> DataFusionResult<ArrayRef> {
    let n = records.len();
    match dt {
        DataType::Utf8 => {
            let mut b = build_bytes_col_with(
                records,
                rep_off,
                is_null_at,
                worker_parts,
                cancel,
                StringBuilder::with_capacity(n, n.saturating_mul(16)),
                |b, bs| push_utf8_opt(bs, b, |b, s| b.append_value(s), StringBuilder::append_null),
            )?;
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeUtf8 => {
            let mut b = build_bytes_col_with(
                records,
                rep_off,
                is_null_at,
                worker_parts,
                cancel,
                LargeStringBuilder::with_capacity(n, n.saturating_mul(16)),
                |b, bs| {
                    push_utf8_opt(
                        bs,
                        b,
                        |b, s| b.append_value(s),
                        LargeStringBuilder::append_null,
                    )
                },
            )?;
            Ok(Arc::new(b.finish()))
        }
        DataType::Utf8View => {
            let mut b = build_bytes_col_with(
                records,
                rep_off,
                is_null_at,
                worker_parts,
                cancel,
                StringViewBuilder::with_capacity(n),
                |b, bs| {
                    push_utf8_opt(
                        bs,
                        b,
                        |b, s| b.append_value(s),
                        StringViewBuilder::append_null,
                    )
                },
            )?;
            Ok(Arc::new(b.finish()))
        }
        other => Err(DataFusionError::Plan(format!(
            "unsupported utf8 output type {other:?}"
        ))),
    }
}

/// Resolves retained dictionary representatives for winning `records` only,
/// emitting an Arrow binary (`Binary`, `LargeBinary`, `BinaryView`) array.
fn build_binary_group_col(
    dt: &DataType,
    records: &[&[u64]],
    rep_off: usize,
    is_null_at: impl Fn(&[u64]) -> bool,
    worker_parts: &[Vec<TextPart>],
    cancel: &CancellationToken,
) -> DataFusionResult<ArrayRef> {
    let n = records.len();
    match dt {
        DataType::Binary => {
            let mut b = build_bytes_col_with(
                records,
                rep_off,
                is_null_at,
                worker_parts,
                cancel,
                BinaryBuilder::with_capacity(n, n.saturating_mul(16)),
                |b, bs| {
                    match bs {
                        Some(v) => b.append_value(v),
                        None => b.append_null(),
                    }
                    Ok(())
                },
            )?;
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeBinary => {
            let mut b = build_bytes_col_with(
                records,
                rep_off,
                is_null_at,
                worker_parts,
                cancel,
                LargeBinaryBuilder::with_capacity(n, n.saturating_mul(16)),
                |b, bs| {
                    match bs {
                        Some(v) => b.append_value(v),
                        None => b.append_null(),
                    }
                    Ok(())
                },
            )?;
            Ok(Arc::new(b.finish()))
        }
        DataType::BinaryView => {
            let mut b = build_bytes_col_with(
                records,
                rep_off,
                is_null_at,
                worker_parts,
                cancel,
                BinaryViewBuilder::with_capacity(n),
                |b, bs| {
                    match bs {
                        Some(v) => b.append_value(v),
                        None => b.append_null(),
                    }
                    Ok(())
                },
            )?;
            Ok(Arc::new(b.finish()))
        }
        other => Err(DataFusionError::Plan(format!(
            "unsupported binary output type {other:?}"
        ))),
    }
}

/// Resolves retained dictionary representatives for winning `records` only,
/// emitting an Arrow string or binary array matching `dt`.
///
/// # Errors
///
/// Returns [`DataFusionError`] if `dt` is unsupported, UTF-8 decoding fails, or
/// execution is cancelled.
pub(crate) fn build_bytes_group_col(
    dt: &DataType,
    records: &[&[u64]],
    rep_off: usize,
    is_null_at: impl Fn(&[u64]) -> bool,
    worker_parts: &[Vec<TextPart>],
    cancel: &CancellationToken,
) -> DataFusionResult<ArrayRef> {
    match dt {
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => {
            build_utf8_group_col(dt, records, rep_off, is_null_at, worker_parts, cancel)
        }
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => {
            build_binary_group_col(dt, records, rep_off, is_null_at, worker_parts, cancel)
        }
        other => Err(DataFusionError::Plan(format!(
            "unsupported bytes output type {other:?}"
        ))),
    }
}

/// Appends one ordinary rider column (or 2 columns for `Partial` `Avg`) into `cols`.
fn append_rider_columns(
    rider: &RiderPlan,
    acc_desc: &RecordDesc,
    records: &[&[u64]],
    is_partial: bool,
    cols: &mut Vec<ArrayRef>,
    cancel: &CancellationToken,
) -> DataFusionResult<()> {
    let n = records.len();
    let off = acc_desc.slots[rider.acc_slot_idx].offset;
    let is_valid_at = |rec: &[u64]| {
        acc_desc.validity.is_none() || record_valid(acc_desc, rec, rider.acc_slot_idx)
    };

    match &rider.kind {
        RiderKind::CountStar | RiderKind::Count { .. } => {
            let mut b = Int64Builder::with_capacity(n);
            for (i, &rec) in records.iter().enumerate() {
                if i.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    check_cancel(cancel)?;
                }
                let v = if is_valid_at(rec) {
                    i64::from_ne_bytes(rec[off].to_ne_bytes())
                } else {
                    0
                };
                b.append_value(v);
            }
            cols.push(Arc::new(b.finish()));
        }
        RiderKind::Avg { .. } if is_partial => {
            let mut cb = UInt64Builder::with_capacity(n);
            let mut sb = Float64Builder::with_capacity(n);
            for (i, &rec) in records.iter().enumerate() {
                if i.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    check_cancel(cancel)?;
                }
                if is_valid_at(rec) && rec[off + 1] > 0 {
                    cb.append_value(rec[off + 1]);
                    sb.append_value(f64::from_bits(rec[off]));
                } else {
                    cb.append_value(0);
                    sb.append_null();
                }
            }
            cols.push(Arc::new(cb.finish()));
            cols.push(Arc::new(sb.finish()));
        }
        RiderKind::Avg { .. } => {
            let mut b = Float64Builder::with_capacity(n);
            for (i, &rec) in records.iter().enumerate() {
                if i.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    check_cancel(cancel)?;
                }
                if is_valid_at(rec) && rec[off + 1] > 0 {
                    b.append_value(f64::from_bits(rec[off]) / (rec[off + 1] as f64));
                } else {
                    b.append_null();
                }
            }
            cols.push(Arc::new(b.finish()));
        }
        RiderKind::Sum { output_type, .. }
        | RiderKind::Min {
            data_type: output_type,
        }
        | RiderKind::Max {
            data_type: output_type,
        } => {
            cols.push(build_numeric_rider_col(
                output_type,
                records,
                off,
                is_valid_at,
                cancel,
            )?);
        }
    }
    Ok(())
}

/// Builds a typed numeric Arrow array for `SUM`/`MIN`/`MAX` rider slots.
fn build_numeric_rider_col(
    dt: &DataType,
    records: &[&[u64]],
    off: usize,
    is_valid_at: impl Fn(&[u64]) -> bool,
    cancel: &CancellationToken,
) -> DataFusionResult<ArrayRef> {
    match dt {
        DataType::Int8 => build_prim_col::<arrow::datatypes::Int8Type>(
            records,
            off,
            &is_valid_at,
            cancel,
            word_to_i8,
        ),
        DataType::Int16 => build_prim_col::<arrow::datatypes::Int16Type>(
            records,
            off,
            &is_valid_at,
            cancel,
            word_to_i16,
        ),
        DataType::Int32 => build_prim_col::<arrow::datatypes::Int32Type>(
            records,
            off,
            &is_valid_at,
            cancel,
            word_to_i32,
        ),
        DataType::Int64 => {
            build_prim_col::<arrow::datatypes::Int64Type>(records, off, &is_valid_at, cancel, |w| {
                i64::from_ne_bytes(w.to_ne_bytes())
            })
        }
        DataType::UInt8 => {
            build_prim_col::<arrow::datatypes::UInt8Type>(records, off, &is_valid_at, cancel, |w| {
                u8::try_from(w & 0xff).unwrap_or(0)
            })
        }
        DataType::UInt16 => build_prim_col::<arrow::datatypes::UInt16Type>(
            records,
            off,
            &is_valid_at,
            cancel,
            |w| u16::try_from(w & 0xffff).unwrap_or(0),
        ),
        DataType::UInt32 => build_prim_col::<arrow::datatypes::UInt32Type>(
            records,
            off,
            &is_valid_at,
            cancel,
            |w| u32::try_from(w & u64::from(u32::MAX)).unwrap_or(0),
        ),
        DataType::UInt64 => build_prim_col::<arrow::datatypes::UInt64Type>(
            records,
            off,
            &is_valid_at,
            cancel,
            |w| w,
        ),
        DataType::Float32 => build_prim_col::<arrow::datatypes::Float32Type>(
            records,
            off,
            &is_valid_at,
            cancel,
            word_to_f32,
        ),
        DataType::Float64 => build_prim_col::<arrow::datatypes::Float64Type>(
            records,
            off,
            &is_valid_at,
            cancel,
            f64::from_bits,
        ),
        DataType::Date32 => build_prim_col::<arrow::datatypes::Date32Type>(
            records,
            off,
            &is_valid_at,
            cancel,
            word_to_i32,
        ),
        DataType::Date64 => build_prim_col::<arrow::datatypes::Date64Type>(
            records,
            off,
            &is_valid_at,
            cancel,
            |w| i64::from_ne_bytes(w.to_ne_bytes()),
        ),
        DataType::Timestamp(unit, tz) => {
            build_timestamp_col(*unit, tz.clone(), records, off, |r| !is_valid_at(r), cancel)
        }
        other => Err(DataFusionError::Plan(format!(
            "unsupported numeric rider output type {other:?}"
        ))),
    }
}

/// Builds canonical schema `[group_0..G, distinct_0..D, rider_0..R]` matching
/// `spec.output_col_remap`.
fn build_raw_schema(layout: &DistinctEngineLayout, is_partial: bool) -> SchemaRef {
    let mut fields = Vec::new();
    for (_, dt) in &layout.spec.group_cols {
        let logical = match dt {
            DataType::Dictionary(_, val_dt) => val_dt.as_ref().clone(),
            other => other.clone(),
        };
        fields.push(Field::new("g", logical, true));
    }
    for d in &layout.spec.distincts {
        if is_partial {
            let item_dt = match &d.data_type {
                DataType::Dictionary(_, val_dt) => val_dt.as_ref().clone(),
                other => other.clone(),
            };
            fields.push(Field::new(
                "d",
                DataType::List(Arc::new(Field::new("item", item_dt, true))),
                true,
            ));
        } else {
            fields.push(Field::new("d", DataType::Int64, false));
        }
    }
    for r in &layout.spec.riders {
        match &r.kind {
            RiderKind::CountStar | RiderKind::Count { .. } => {
                fields.push(Field::new("r", DataType::Int64, false));
            }
            RiderKind::Sum { output_type, .. } => {
                fields.push(Field::new("r", output_type.clone(), true));
            }
            RiderKind::Avg { .. } if is_partial => {
                fields.push(Field::new("r_cnt", DataType::UInt64, false));
                fields.push(Field::new("r_sum", DataType::Float64, true));
            }
            RiderKind::Avg { .. } => {
                fields.push(Field::new("r", DataType::Float64, true));
            }
            RiderKind::Min { data_type } | RiderKind::Max { data_type } => {
                fields.push(Field::new("r", data_type.clone(), true));
            }
        }
    }
    Arc::new(Schema::new(fields))
}

/// Emits the final `Single` or `Final` Arrow [`RecordBatch`] from finished
/// [`OwnedOutput`] slices, applying optional Top-K selection/sorting and
/// retaining output bytes under `FusedReservation`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or batch construction failure.
/// Collects borrowed engine record slices from a slice of [`OwnedOutput`]s.
pub(crate) fn collect_owned_output_records(
    outputs: &[OwnedOutput],
    form: ResultForm,
    rw: usize,
) -> Vec<&[u64]> {
    let mut records: Vec<&[u64]> = Vec::new();
    for out in outputs {
        let words = out.words();
        if words.is_empty() {
            continue;
        }
        let (len, _) = unpack_u32_pair(words[0]);
        if len == 0 {
            continue;
        }
        match form {
            ResultForm::CountTopK { .. } => {
                let start = OWNER_HDR_BYTES / 8;
                let end = start + (len as usize) * rw;
                records.extend(words[start..end].chunks_exact(rw));
            }
            ResultForm::Runs => {
                let (_, num_runs) = unpack_u32_pair(words[1]);
                for r in 0..num_runs as usize {
                    let (off_bytes, count) = unpack_u32_pair(words[RUN_DIR_OFF / 8 + r]);
                    if count == 0 {
                        continue;
                    }
                    let start = (off_bytes as usize) / 8;
                    let end = start + (count as usize) * rw;
                    records.extend(words[start..end].chunks_exact(rw));
                }
            }
            #[cfg(test)]
            ResultForm::KeyTopK { .. } => {
                unreachable!("distinct_exec never uses ResultForm::KeyTopK");
            }
        }
    }
    records
}

pub(crate) fn emit_acc_output_batch(
    layout: &DistinctEngineLayout,
    outputs: Vec<OwnedOutput>,
    form: ResultForm,
    worker_parts: &[Vec<TextPart>],
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<(RecordBatch, FusedReservation)> {
    let acc_desc = &layout.fold.accumulator;
    let rw = acc_desc.words();
    let mut records = collect_owned_output_records(&outputs, form, rw);

    if let Some(tk) = layout.top_k {
        let need_sort = outputs.len() > 1 || layout.native_count_topk.is_none();
        if need_sort && !records.is_empty() {
            let mut sort_err: Option<DataFusionError> = None;
            records.sort_by(|&a, &b| {
                let sa = extract_topk_primary(a, layout, tk);
                let sb = extract_topk_primary(b, layout, tk);
                let ord = cmp_sort_scalar(sa, sb, tk.descending, tk.nulls_first);
                if ord != Ordering::Equal {
                    return ord;
                }
                if let Some((sec_desc, sec_nf)) = tk.key_tie_break {
                    match cmp_key0_tie(a, b, layout, worker_parts, sec_desc, sec_nf) {
                        Ok(o) => return o,
                        Err(e) => {
                            sort_err = Some(e);
                            return Ordering::Equal;
                        }
                    }
                }
                Ordering::Equal
            });
            if let Some(err) = sort_err {
                return Err(err);
            }
        }
        if tk.offset >= records.len() {
            records.clear();
        } else {
            let end = tk.keep_count().min(records.len());
            records = records[tk.offset..end].to_vec();
        }
    }

    let raw_schema = build_raw_schema(layout, false);
    if records.is_empty() {
        let cols: Vec<ArrayRef> = raw_schema
            .fields()
            .iter()
            .map(|f| new_empty_array(f.data_type()))
            .collect();
        let batch = RecordBatch::try_new(raw_schema, cols)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
        let mut out_res = FusedReservation::new("DistinctOutputBatch", pool);
        out_res.sync_exact(batch.get_array_memory_size())?;
        return Ok((batch, out_res));
    }

    let mut cols: Vec<ArrayRef> = Vec::with_capacity(raw_schema.fields().len());
    for (g_idx, &rep) in layout.group_cols.iter().enumerate() {
        let dt = &layout.spec.group_cols[g_idx].1;
        cols.push(build_group_column_at(
            &GroupColOutCtx {
                rep,
                g_idx,
                logical_dt: dt,
                group_words: layout.group_words,
                acc_desc,
                worker_parts,
                cancel,
            },
            &records,
        )?);
    }

    let distinct = layout.fold.distinct.as_ref().expect("distinct desc");
    for &c_slot in distinct.count_slots.iter() {
        let off = acc_desc.slots[c_slot].offset;
        let mut b = Int64Builder::with_capacity(records.len());
        for (i, &rec) in records.iter().enumerate() {
            if i.is_multiple_of(CANCEL_POLL_INTERVAL) {
                check_cancel(cancel)?;
            }
            b.append_value(i64::from_ne_bytes(rec[off].to_ne_bytes()));
        }
        cols.push(Arc::new(b.finish()));
    }

    for rider in &layout.riders {
        append_rider_columns(rider, acc_desc, &records, false, &mut cols, cancel)?;
    }

    let batch = RecordBatch::try_new(raw_schema, cols)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    let mut out_res = FusedReservation::new("DistinctOutputBatch", pool);
    out_res.sync_exact(batch.get_array_memory_size())?;
    drop(records);
    drop(outputs);
    Ok((batch, out_res))
}

/// Emits an `AggregateOutputMode::Partial` Arrow [`RecordBatch`] containing
/// `List<distinct_val>` per group and partial rider columns from deduplicated
/// Round-1 `pair_desc` outputs.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or batch construction failure.
/// Inserts one partial distinct pair into group accumulators and per-distinct lists.
fn fold_partial_pair(
    layout: &DistinctEngineLayout,
    pair: &[u64],
    scratch_key: &mut [u64],
    group_map: &mut HashMap<Vec<u64>, usize>,
    group_accs: &mut Vec<Vec<u64>>,
    group_lists: &mut Vec<Vec<Vec<[u64; 2]>>>,
) -> DataFusionResult<()> {
    let pair_desc = &layout.fold.record;
    let acc_desc = &layout.fold.accumulator;
    let distinct = layout.fold.distinct.as_ref().expect("distinct desc");
    let gw = layout.group_words;
    let num_d = layout.spec.distincts.len();

    scratch_key[..gw].copy_from_slice(&pair[..gw]);
    if layout.has_group_flags {
        let fw = distinct.flags_word.expect("flags_word");
        let bit = distinct.null_argument_bit.expect("null_arg_bit");
        scratch_key[gw] = pair[fw] & !(1_u64 << bit);
    }
    let (g_slot, is_new) = if let Some(&slot) = group_map.get(scratch_key) {
        (slot, false)
    } else {
        let slot = group_accs.len();
        group_map.insert(scratch_key.to_vec(), slot);
        let mut acc = vec![0_u64; acc_desc.words()];
        crate::oracle::engine::distinct::init_distinct_accumulator_in_place(
            pair, pair_desc, acc_desc, distinct, &mut acc,
        )?;
        group_accs.push(acc);
        group_lists.push(vec![Vec::new(); num_d]);
        (slot, true)
    };
    let (tag, flagged) = extract_pair_tag_and_flag(pair, distinct)?;
    if !flagged {
        let arg_off = gw + usize::from(distinct.tags > 1);
        let mut w = [0_u64; 2];
        w[..distinct.argument_words]
            .copy_from_slice(&pair[arg_off..arg_off + distinct.argument_words]);
        group_lists[g_slot][tag].push(w);
    }
    if !is_new && tag == 0 {
        let has_val = pair_desc.validity.is_some();
        for j in 0..pair_desc.riding_slots() {
            if has_val && !record_valid(pair_desc, pair, j) {
                continue;
            }
            fold_slot_between(acc_desc, &mut group_accs[g_slot], 2 + j, pair_desc, pair, j)?;
        }
    }
    Ok(())
}

pub(crate) fn emit_partial_output_batch(
    layout: &DistinctEngineLayout,
    outputs: Vec<OwnedOutput>,
    worker_parts: &[Vec<TextPart>],
    partial_arg_reps: &HashMap<[u64; 2], u64>,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<(RecordBatch, FusedReservation)> {
    let pair_desc = &layout.fold.record;
    let acc_desc = &layout.fold.accumulator;
    let pw = pair_desc.words();
    let gw = layout.group_words;

    let mut group_map: HashMap<Vec<u64>, usize> = HashMap::new();
    let mut group_accs: Vec<Vec<u64>> = Vec::new();
    let mut group_lists: Vec<Vec<Vec<[u64; 2]>>> = Vec::new();
    let mut scratch_key = vec![0_u64; gw + usize::from(layout.has_group_flags)];

    for out in &outputs {
        visit_owned_output_records(out, ResultForm::Runs, pw, cancel, |pair| {
            fold_partial_pair(
                layout,
                pair,
                &mut scratch_key,
                &mut group_map,
                &mut group_accs,
                &mut group_lists,
            )
        })?;
    }

    let raw_schema = build_raw_schema(layout, true);
    if group_accs.is_empty() {
        let cols: Vec<ArrayRef> = raw_schema
            .fields()
            .iter()
            .map(|f| new_empty_array(f.data_type()))
            .collect();
        let batch = RecordBatch::try_new(raw_schema, cols)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
        let mut out_res = FusedReservation::new("DistinctPartialBatch", pool);
        out_res.sync_exact(batch.get_array_memory_size())?;
        return Ok((batch, out_res));
    }

    let rec_refs: Vec<&[u64]> = group_accs.iter().map(Vec::as_slice).collect();
    let mut cols: Vec<ArrayRef> = Vec::with_capacity(raw_schema.fields().len());
    for (g_idx, &rep) in layout.group_cols.iter().enumerate() {
        let dt = &layout.spec.group_cols[g_idx].1;
        cols.push(build_group_column_at(
            &GroupColOutCtx {
                rep,
                g_idx,
                logical_dt: dt,
                group_words: gw,
                acc_desc,
                worker_parts,
                cancel,
            },
            &rec_refs,
        )?);
    }

    for (d_idx, d_spec) in layout.spec.distincts.iter().enumerate() {
        let item_dt = match &d_spec.data_type {
            DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
            other => other,
        };
        cols.push(build_partial_list_col(
            item_dt,
            d_spec.val_kind,
            &group_lists,
            d_idx,
            worker_parts,
            partial_arg_reps,
            cancel,
        )?);
    }

    for rider in &layout.riders {
        append_rider_columns(rider, acc_desc, &rec_refs, true, &mut cols, cancel)?;
    }

    let batch = RecordBatch::try_new(raw_schema, cols)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    let mut out_res = FusedReservation::new("DistinctPartialBatch", pool);
    out_res.sync_exact(batch.get_array_memory_size())?;
    Ok((batch, out_res))
}

/// Builds a `List<item_dt>` Arrow column for one `Partial` distinct argument.
fn build_partial_list_col(
    item_dt: &DataType,
    val_kind: DistinctValKind,
    group_lists: &[Vec<Vec<[u64; 2]>>],
    d_idx: usize,
    worker_parts: &[Vec<TextPart>],
    partial_arg_reps: &HashMap<[u64; 2], u64>,
    cancel: &CancellationToken,
) -> DataFusionResult<ArrayRef> {
    match val_kind {
        DistinctValKind::I32 | DistinctValKind::I64 => match item_dt {
            DataType::Int8 => {
                build_prim_list_col(group_lists, d_idx, Int8Builder::new(), cancel, word_to_i8)
            }
            DataType::Int16 => {
                build_prim_list_col(group_lists, d_idx, Int16Builder::new(), cancel, word_to_i16)
            }
            DataType::Int32 => {
                build_prim_list_col(group_lists, d_idx, Int32Builder::new(), cancel, word_to_i32)
            }
            DataType::UInt8 => {
                build_prim_list_col(group_lists, d_idx, UInt8Builder::new(), cancel, |w| {
                    u8::try_from(w & 0xff).unwrap_or(0)
                })
            }
            DataType::UInt16 => {
                build_prim_list_col(group_lists, d_idx, UInt16Builder::new(), cancel, |w| {
                    u16::try_from(w & 0xffff).unwrap_or(0)
                })
            }
            DataType::UInt32 => {
                build_prim_list_col(group_lists, d_idx, UInt32Builder::new(), cancel, |w| {
                    u32::try_from(w & u64::from(u32::MAX)).unwrap_or(0)
                })
            }
            DataType::Date32 => build_prim_list_col(
                group_lists,
                d_idx,
                Date32Builder::new(),
                cancel,
                word_to_i32,
            ),
            DataType::Date64 => {
                build_prim_list_col(group_lists, d_idx, Date64Builder::new(), cancel, |w| {
                    i64::from_ne_bytes(w.to_ne_bytes())
                })
            }
            DataType::Timestamp(TimeUnit::Microsecond, tz) => build_prim_list_col(
                group_lists,
                d_idx,
                TimestampMicrosecondBuilder::new().with_timezone_opt(tz.clone()),
                cancel,
                |w| i64::from_ne_bytes(w.to_ne_bytes()),
            ),
            DataType::Timestamp(TimeUnit::Millisecond, tz) => build_prim_list_col(
                group_lists,
                d_idx,
                TimestampMillisecondBuilder::new().with_timezone_opt(tz.clone()),
                cancel,
                |w| i64::from_ne_bytes(w.to_ne_bytes()),
            ),
            DataType::Timestamp(TimeUnit::Second, tz) => build_prim_list_col(
                group_lists,
                d_idx,
                TimestampSecondBuilder::new().with_timezone_opt(tz.clone()),
                cancel,
                |w| i64::from_ne_bytes(w.to_ne_bytes()),
            ),
            DataType::Timestamp(TimeUnit::Nanosecond, tz) => build_prim_list_col(
                group_lists,
                d_idx,
                TimestampNanosecondBuilder::new().with_timezone_opt(tz.clone()),
                cancel,
                |w| i64::from_ne_bytes(w.to_ne_bytes()),
            ),
            _ => build_prim_list_col(group_lists, d_idx, Int64Builder::new(), cancel, |w| {
                i64::from_ne_bytes(w.to_ne_bytes())
            }),
        },
        DistinctValKind::U64 => {
            build_prim_list_col(group_lists, d_idx, UInt64Builder::new(), cancel, |w| w)
        }
        DistinctValKind::Bytes => build_partial_bytes_list_col(
            matches!(
                item_dt,
                DataType::Binary | DataType::LargeBinary | DataType::BinaryView
            ),
            group_lists,
            d_idx,
            worker_parts,
            partial_arg_reps,
            cancel,
        ),
    }
}

/// Builds a `List` array of binary or UTF-8 representatives for `Partial`
/// distinct bytes arguments.
fn build_partial_bytes_list_col(
    is_binary: bool,
    group_lists: &[Vec<Vec<[u64; 2]>>],
    d_idx: usize,
    worker_parts: &[Vec<TextPart>],
    partial_arg_reps: &HashMap<[u64; 2], u64>,
    cancel: &CancellationToken,
) -> DataFusionResult<ArrayRef> {
    if is_binary {
        let mut lb = ListBuilder::new(BinaryBuilder::new());
        for (gi, g) in group_lists.iter().enumerate() {
            if gi.is_multiple_of(CANCEL_POLL_INTERVAL) {
                check_cancel(cancel)?;
            }
            for w in &g[d_idx] {
                let rep = partial_arg_reps.get(w).copied().ok_or_else(|| {
                    DataFusionError::Execution("missing partial bytes representative".to_owned())
                })?;
                with_resolved_rep_bytes(worker_parts, rep, |bs| {
                    lb.values().append_value(bs);
                    Ok(())
                })?;
            }
            lb.append(true);
        }
        return Ok(Arc::new(lb.finish()));
    }
    let mut lb = ListBuilder::new(StringBuilder::new());
    for (gi, g) in group_lists.iter().enumerate() {
        if gi.is_multiple_of(CANCEL_POLL_INTERVAL) {
            check_cancel(cancel)?;
        }
        for w in &g[d_idx] {
            let rep = partial_arg_reps.get(w).copied().ok_or_else(|| {
                DataFusionError::Execution("missing partial string representative".to_owned())
            })?;
            with_resolved_rep_bytes(worker_parts, rep, |bs| {
                let s =
                    std::str::from_utf8(bs).map_err(|e| DataFusionError::External(Box::new(e)))?;
                lb.values().append_value(s);
                Ok(())
            })?;
        }
        lb.append(true);
    }
    Ok(Arc::new(lb.finish()))
}
