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

use crate::engine::distinct::extract_pair_tag_and_flag;
use crate::engine::region::{OWNER_HDR_BYTES, OwnedOutput, RUN_DIR_OFF, ResultForm};
use crate::engine::topk::{CANCEL_POLL_INTERVAL, check_cancel, unpack_u32_pair};
use crate::engine::{MINCODE_NONE, RecordDesc, fold_slot_between, record_valid};
use crate::fused::memory::FusedReservation;
use crate::fused::merge::{DistinctTopKOrderBy, DistinctTopKSpec, RiderKind};
use crate::resources::hashmap_bytes::{hashmap_backing_bytes, hashmap_next_backing_bytes};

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
/// A string or binary column's exact representative payload is admitted on
/// `res` before its builder allocates.
///
/// # Errors
///
/// Returns [`DataFusionError`] if the type is unsupported, `res` refuses the
/// payload, resolution or UTF-8 decoding fails, or execution is cancelled.
fn build_group_column_at(
    ctx: &GroupColOutCtx<'_>,
    records: &[&[u64]],
    res: &mut FusedReservation,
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
            let out_of_line_only = matches!(logical, DataType::Utf8View | DataType::BinaryView);
            let payload = rep_payload_bytes(
                records,
                rep_off,
                out_of_line_only,
                is_null_at,
                worker_parts,
                cancel,
            )?;
            res.try_grow(payload)?;
            build_bytes_group_col(
                logical,
                records,
                (rep_off, payload),
                is_null_at,
                worker_parts,
                cancel,
            )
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

/// Exact payload bytes the non-null representatives of `records` at word
/// `rep_off` resolve to. When `out_of_line_only` is true (Arrow view types),
/// values of 12 bytes or fewer live inline inside the 16-byte view descriptor
/// and contribute 0 out-of-line bytes.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or resolution failure.
fn rep_payload_bytes(
    records: &[&[u64]],
    rep_off: usize,
    out_of_line_only: bool,
    is_null_at: impl Fn(&[u64]) -> bool,
    worker_parts: &[Vec<TextPart>],
    cancel: &CancellationToken,
) -> DataFusionResult<usize> {
    const MAX_INLINE_VIEW_LEN: usize = 12;
    let mut payload = 0_usize;
    for (i, &rec) in records.iter().enumerate() {
        if i.is_multiple_of(CANCEL_POLL_INTERVAL) {
            check_cancel(cancel)?;
        }
        if !is_null_at(rec) && rec[rep_off] != MINCODE_NONE {
            let len = with_resolved_rep_bytes(worker_parts, rec[rep_off], |bs| Ok(bs.len()))?;
            if !out_of_line_only || len > MAX_INLINE_VIEW_LEN {
                payload = payload.saturating_add(len);
            }
        }
    }
    Ok(payload)
}

/// Fixed view-block size holding `payload` out-of-line bytes in one block, so
/// a view builder never allocates past the admitted payload.
fn view_block_size(payload: usize) -> u32 {
    u32::try_from(payload.max(1)).unwrap_or(u32::MAX)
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
    (rep_off, payload): (usize, usize),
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
                StringBuilder::with_capacity(n, payload),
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
                LargeStringBuilder::with_capacity(n, payload),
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
                StringViewBuilder::with_capacity(n).with_fixed_block_size(view_block_size(payload)),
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
    (rep_off, payload): (usize, usize),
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
                BinaryBuilder::with_capacity(n, payload),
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
                LargeBinaryBuilder::with_capacity(n, payload),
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
                BinaryViewBuilder::with_capacity(n).with_fixed_block_size(view_block_size(payload)),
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
/// emitting an Arrow string or binary array matching `dt` whose builder is
/// sized to the exact, already admitted `payload` bytes.
///
/// # Errors
///
/// Returns [`DataFusionError`] if `dt` is unsupported, UTF-8 decoding fails, or
/// execution is cancelled.
pub(crate) fn build_bytes_group_col(
    dt: &DataType,
    records: &[&[u64]],
    rep: (usize, usize),
    is_null_at: impl Fn(&[u64]) -> bool,
    worker_parts: &[Vec<TextPart>],
    cancel: &CancellationToken,
) -> DataFusionResult<ArrayRef> {
    match dt {
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => {
            build_utf8_group_col(dt, records, rep, is_null_at, worker_parts, cancel)
        }
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => {
            build_binary_group_col(dt, records, rep, is_null_at, worker_parts, cancel)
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

/// Calls `visit(start_word, count)` for each non-empty record run inside
/// `out` according to `form`.
fn for_each_record_run(out: &OwnedOutput, form: ResultForm, mut visit: impl FnMut(usize, usize)) {
    let words = out.words();
    if words.is_empty() {
        return;
    }
    let (len, _) = unpack_u32_pair(words[0]);
    if len == 0 {
        return;
    }
    match form {
        ResultForm::CountTopK { .. } => visit(OWNER_HDR_BYTES / 8, len as usize),
        ResultForm::Runs => {
            let (_, num_runs) = unpack_u32_pair(words[1]);
            for r in 0..num_runs as usize {
                let (off_bytes, count) = unpack_u32_pair(words[RUN_DIR_OFF / 8 + r]);
                if count != 0 {
                    visit((off_bytes as usize) / 8, count as usize);
                }
            }
        }
        #[cfg(test)]
        ResultForm::KeyTopK { .. } => {
            unreachable!("distinct_exec never uses ResultForm::KeyTopK");
        }
    }
}

/// Collects borrowed engine record slices from `outputs`, admitting the
/// exact record list against `res` before allocating it.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `res` refuses the list.
fn collect_owned_output_records<'a>(
    outputs: &'a [OwnedOutput],
    form: ResultForm,
    rw: usize,
    res: &mut FusedReservation,
) -> DataFusionResult<Vec<&'a [u64]>> {
    let mut total = 0_usize;
    for out in outputs {
        for_each_record_run(out, form, |_, count| total = total.saturating_add(count));
    }
    let mut records: Vec<&[u64]> = Vec::new();
    res.reserve_list(&mut records, total)?;
    for out in outputs {
        let words = out.words();
        for_each_record_run(out, form, |start, count| {
            records.extend(words[start..start + count * rw].chunks_exact(rw));
        });
    }
    Ok(records)
}

/// Admits the fixed-width footprint of `rows` output rows of `schema`
/// (values, validity, offsets, 16-byte `u128` byte-view descriptors, plus
/// `list_items` list values) against
/// `res` before any Arrow builder allocates; each string or binary column
/// admits its exact payload on top before its builder allocates.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `res` refuses the bound.
fn admit_output_columns(
    res: &mut FusedReservation,
    schema: &Schema,
    rows: usize,
    list_items: usize,
) -> DataFusionResult<()> {
    let offsets = rows.saturating_add(1).saturating_mul(size_of::<i64>());
    let bytes = schema.fields().iter().fold(0_usize, |acc, field| {
        let body = match field.data_type() {
            DataType::List(item) | DataType::LargeList(item) => {
                let width = match item.data_type() {
                    DataType::Utf8View | DataType::BinaryView => size_of::<u128>(),
                    dt => dt.primitive_width().unwrap_or(size_of::<i64>()),
                };
                offsets.saturating_add(list_items.saturating_mul(width))
            }
            DataType::Utf8View | DataType::BinaryView => rows.saturating_mul(size_of::<u128>()),
            dt => dt
                .primitive_width()
                .map_or(offsets, |w| rows.saturating_mul(w)),
        };
        acc.saturating_add(body).saturating_add(rows.div_ceil(8))
    });
    res.try_grow(bytes)
}

/// Emits the final `Single` or `Final` Arrow [`RecordBatch`] from finished
/// [`OwnedOutput`] slices, applying optional Top-K selection/sorting and
/// retaining output bytes under `FusedReservation`.
///
/// The record list, stable-sort scratch, and fixed-width output columns are
/// admitted before they allocate; the reservation settles to the batch.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or batch construction failure.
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
    let mut out_res = FusedReservation::new("DistinctOutputBatch", pool);
    let mut records = collect_owned_output_records(&outputs, form, rw, &mut out_res)?;

    if let Some(tk) = layout.top_k {
        let need_sort = outputs.len() > 1 || layout.native_count_topk.is_none();
        if need_sort && !records.is_empty() {
            // The stable sort's merge scratch never exceeds one slot per record.
            let held = out_res.reserved();
            out_res.try_grow(records.len().saturating_mul(size_of::<&[u64]>()))?;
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
            out_res.sync_exact(held)?;
            if let Some(err) = sort_err {
                return Err(err);
            }
        }
        records.truncate(tk.keep_count().min(records.len()));
        records.drain(..tk.offset.min(records.len()));
    }

    let raw_schema = build_raw_schema(layout, false);
    admit_output_columns(&mut out_res, &raw_schema, records.len(), 0)?;
    if records.is_empty() {
        let cols: Vec<ArrayRef> = raw_schema
            .fields()
            .iter()
            .map(|f| new_empty_array(f.data_type()))
            .collect();
        let batch = RecordBatch::try_new(raw_schema, cols)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
        drop(records);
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
            &mut out_res,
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
    drop(records);
    drop(outputs);
    out_res.sync_exact(batch.get_array_memory_size())?;
    Ok((batch, out_res))
}

/// `Partial`-mode group fold whose key map, accumulators, and per-distinct
/// lists grow only after `res` admits the growth.
struct PartialGroupFold {
    /// Group key words (plus masked flags word) to accumulator slot.
    group_map: HashMap<Vec<u64>, usize>,
    /// Per-group accumulator records.
    group_accs: Vec<Vec<u64>>,
    /// Per-group, per-distinct argument lists.
    group_lists: Vec<Vec<Vec<[u64; 2]>>>,
    /// Reusable probe key for `group_map`.
    scratch_key: Vec<u64>,
    /// Charge covering every structure above.
    res: FusedReservation,
}

impl PartialGroupFold {
    /// Opens an empty fold for `layout`, admitting its probe key.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pool` refuses the key.
    fn try_new(
        layout: &DistinctEngineLayout,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        let mut res = FusedReservation::new("DistinctPartialBatch", pool);
        let mut scratch_key = Vec::new();
        let key_words = layout.group_words + usize::from(layout.has_group_flags);
        res.reserve_list(&mut scratch_key, key_words)?;
        scratch_key.resize(key_words, 0);
        Ok(Self {
            group_map: HashMap::new(),
            group_accs: Vec::new(),
            group_lists: Vec::new(),
            scratch_key,
            res,
        })
    }

    /// Admits and inserts a new group slot for the current `scratch_key`,
    /// initializing its accumulator from `pair`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `res` refuses any
    /// growth, or an accumulator initialization error.
    fn insert_group(
        &mut self,
        layout: &DistinctEngineLayout,
        pair: &[u64],
    ) -> DataFusionResult<usize> {
        let acc_desc = &layout.fold.accumulator;
        let distinct = layout.fold.distinct.as_ref().expect("distinct desc");
        let num_d = layout.spec.distincts.len();
        let res = &mut self.res;
        res.reserve_list(&mut self.group_accs, 1)?;
        res.reserve_list(&mut self.group_lists, 1)?;
        if self.group_map.len() == self.group_map.capacity() {
            let cap = self.group_map.capacity();
            let old = hashmap_backing_bytes::<Vec<u64>, usize>(cap);
            let next = hashmap_next_backing_bytes::<Vec<u64>, usize>(cap);
            res.try_grow(next)?;
            self.group_map.reserve(1);
            let new = hashmap_backing_bytes::<Vec<u64>, usize>(self.group_map.capacity());
            res.sync_exact(
                res.reserved()
                    .saturating_sub(old + next)
                    .saturating_add(new),
            )?;
        }
        res.try_grow(
            (self.scratch_key.len() + acc_desc.words()).saturating_mul(size_of::<u64>())
                + num_d.saturating_mul(size_of::<Vec<[u64; 2]>>()),
        )?;
        let slot = self.group_accs.len();
        let mut acc = vec![0_u64; acc_desc.words()];
        crate::engine::distinct::init_distinct_accumulator_in_place(
            pair,
            &layout.fold.record,
            acc_desc,
            distinct,
            &mut acc,
        )?;
        self.group_map.insert(self.scratch_key.clone(), slot);
        self.group_accs.push(acc);
        self.group_lists.push(vec![Vec::new(); num_d]);
        Ok(slot)
    }

    /// Inserts one partial distinct pair into its group accumulator and
    /// per-distinct list.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `res` refuses any
    /// growth, or a pair decoding or rider fold error.
    ///
    /// # Panics
    ///
    /// Panics if `layout` lacks the distinct descriptor or its flag words.
    fn fold_pair(&mut self, layout: &DistinctEngineLayout, pair: &[u64]) -> DataFusionResult<()> {
        let pair_desc = &layout.fold.record;
        let acc_desc = &layout.fold.accumulator;
        let distinct = layout.fold.distinct.as_ref().expect("distinct desc");
        let gw = layout.group_words;

        self.scratch_key[..gw].copy_from_slice(&pair[..gw]);
        if layout.has_group_flags {
            let fw = distinct.flags_word.expect("flags_word");
            let bit = distinct.null_argument_bit.expect("null_arg_bit");
            self.scratch_key[gw] = pair[fw] & !(1_u64 << bit);
        }
        let (g_slot, is_new) = match self.group_map.get(self.scratch_key.as_slice()) {
            Some(&slot) => (slot, false),
            None => (self.insert_group(layout, pair)?, true),
        };
        let (tag, flagged) = extract_pair_tag_and_flag(pair, distinct)?;
        if !flagged {
            let arg_off = gw + usize::from(distinct.tags > 1);
            let mut w = [0_u64; 2];
            w[..distinct.argument_words]
                .copy_from_slice(&pair[arg_off..arg_off + distinct.argument_words]);
            let list = &mut self.group_lists[g_slot][tag];
            self.res.reserve_list(list, 1)?;
            list.push(w);
        }
        if !is_new && tag == 0 {
            let has_val = pair_desc.validity.is_some();
            for j in 0..pair_desc.riding_slots() {
                if has_val && !record_valid(pair_desc, pair, j) {
                    continue;
                }
                fold_slot_between(
                    acc_desc,
                    &mut self.group_accs[g_slot],
                    2 + j,
                    pair_desc,
                    pair,
                    j,
                )?;
            }
        }
        Ok(())
    }
}

/// Emits an `AggregateOutputMode::Partial` Arrow [`RecordBatch`] containing
/// `List<distinct_val>` per group and partial rider columns from deduplicated
/// Round-1 `pair_desc` outputs.
///
/// Group maps, accumulators, lists, record references, and fixed-width output
/// columns are admitted before they allocate; the reservation settles to the
/// batch once the fold state drops.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or batch construction failure.
pub(crate) fn emit_partial_output_batch(
    layout: &DistinctEngineLayout,
    outputs: Vec<OwnedOutput>,
    worker_parts: &[Vec<TextPart>],
    partial_arg_reps: &HashMap<[u64; 2], u64>,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<(RecordBatch, FusedReservation)> {
    let acc_desc = &layout.fold.accumulator;
    let pw = layout.fold.record.words();
    let gw = layout.group_words;

    let mut fold = PartialGroupFold::try_new(layout, pool)?;
    for out in &outputs {
        visit_owned_output_records(out, ResultForm::Runs, pw, cancel, |pair| {
            fold.fold_pair(layout, pair)
        })?;
    }
    let PartialGroupFold {
        group_map,
        group_accs,
        group_lists,
        scratch_key,
        res: mut out_res,
    } = fold;
    drop(group_map);
    drop(scratch_key);

    let raw_schema = build_raw_schema(layout, true);
    let list_items = group_lists
        .iter()
        .flatten()
        .fold(0_usize, |acc, list| acc.saturating_add(list.len()));
    admit_output_columns(&mut out_res, &raw_schema, group_accs.len(), list_items)?;
    if group_accs.is_empty() {
        let cols: Vec<ArrayRef> = raw_schema
            .fields()
            .iter()
            .map(|f| new_empty_array(f.data_type()))
            .collect();
        let batch = RecordBatch::try_new(raw_schema, cols)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
        out_res.sync_exact(batch.get_array_memory_size())?;
        return Ok((batch, out_res));
    }

    let mut rec_refs: Vec<&[u64]> = Vec::new();
    out_res.reserve_list(&mut rec_refs, group_accs.len())?;
    rec_refs.extend(group_accs.iter().map(Vec::as_slice));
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
            &mut out_res,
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
            (&group_lists, d_idx),
            worker_parts,
            partial_arg_reps,
            cancel,
            &mut out_res,
        )?);
    }

    for rider in &layout.riders {
        append_rider_columns(rider, acc_desc, &rec_refs, true, &mut cols, cancel)?;
    }

    let batch = RecordBatch::try_new(raw_schema, cols)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    drop(rec_refs);
    drop(group_accs);
    drop(group_lists);
    out_res.sync_exact(batch.get_array_memory_size())?;
    Ok((batch, out_res))
}

/// Builds a `List<item_dt>` Arrow column for `Partial` distinct argument
/// `d_idx` of `group_lists`; a bytes list admits its exact payload on `res`
/// before its builder allocates.
///
/// # Errors
///
/// Returns [`DataFusionError`] if `res` refuses the payload, a representative
/// is missing or fails to resolve, or execution is cancelled.
fn build_partial_list_col(
    item_dt: &DataType,
    val_kind: DistinctValKind,
    (group_lists, d_idx): (&[Vec<Vec<[u64; 2]>>], usize),
    worker_parts: &[Vec<TextPart>],
    partial_arg_reps: &HashMap<[u64; 2], u64>,
    cancel: &CancellationToken,
    res: &mut FusedReservation,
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
            item_dt,
            (group_lists, d_idx),
            worker_parts,
            partial_arg_reps,
            cancel,
            res,
        ),
    }
}

/// Representative word of `Partial` distinct bytes value `w`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `w` has no representative.
fn partial_rep(partial_arg_reps: &HashMap<[u64; 2], u64>, w: &[u64; 2]) -> DataFusionResult<u64> {
    partial_arg_reps.get(w).copied().ok_or_else(|| {
        DataFusionError::Execution("missing partial bytes representative".to_owned())
    })
}

/// Builds a `List<item_dt>` array of binary or UTF-8 representatives for
/// `Partial` distinct bytes argument `d_idx`, its items exactly `item_dt`
/// (`Binary`, `LargeBinary`, `BinaryView`, `LargeUtf8`, `Utf8View`, else
/// `Utf8`) so the column matches the `Partial` aggregate's declared state
/// type. A first pass sums the exact item count and payload bytes, the
/// payload is admitted on `res`, and only then are the builders allocated at
/// exactly that capacity.
///
/// # Errors
///
/// Returns [`DataFusionError`] if `res` refuses the payload, a representative
/// is missing or fails to resolve, UTF-8 decoding fails, or execution is
/// cancelled.
fn build_partial_bytes_list_col(
    item_dt: &DataType,
    (group_lists, d_idx): (&[Vec<Vec<[u64; 2]>>], usize),
    worker_parts: &[Vec<TextPart>],
    partial_arg_reps: &HashMap<[u64; 2], u64>,
    cancel: &CancellationToken,
    res: &mut FusedReservation,
) -> DataFusionResult<ArrayRef> {
    let lists = PartialBytesLists {
        group_lists,
        d_idx,
        worker_parts,
        partial_arg_reps,
        cancel,
    };
    let (items, payload) = lists.measure()?;
    res.try_grow(payload)?;
    let blocks = view_block_size(payload);
    match item_dt {
        DataType::Binary => lists.fill(BinaryBuilder::with_capacity(items, payload), |b, bs| {
            b.append_value(bs);
            Ok(())
        }),
        DataType::LargeBinary => lists.fill(
            LargeBinaryBuilder::with_capacity(items, payload),
            |b, bs| {
                b.append_value(bs);
                Ok(())
            },
        ),
        DataType::BinaryView => lists.fill(
            BinaryViewBuilder::with_capacity(items).with_fixed_block_size(blocks),
            |b, bs| {
                b.append_value(bs);
                Ok(())
            },
        ),
        DataType::LargeUtf8 => lists.fill(
            LargeStringBuilder::with_capacity(items, payload),
            |b, bs| {
                b.append_value(utf8(bs)?);
                Ok(())
            },
        ),
        DataType::Utf8View => lists.fill(
            StringViewBuilder::with_capacity(items).with_fixed_block_size(blocks),
            |b, bs| {
                b.append_value(utf8(bs)?);
                Ok(())
            },
        ),
        _ => lists.fill(StringBuilder::with_capacity(items, payload), |b, bs| {
            b.append_value(utf8(bs)?);
            Ok(())
        }),
    }
}

/// Decodes one resolved representative as UTF-8.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if `bs` is not valid UTF-8.
fn utf8(bs: &[u8]) -> DataFusionResult<&str> {
    std::str::from_utf8(bs).map_err(|e| DataFusionError::External(Box::new(e)))
}

/// One `Partial` distinct bytes argument's per-group value lists and the
/// worker parts resolving their representatives.
struct PartialBytesLists<'a> {
    /// Per-group, per-distinct-argument value words.
    group_lists: &'a [Vec<Vec<[u64; 2]>>],
    /// Distinct argument emitted from each group's lists.
    d_idx: usize,
    /// Worker text parts the representatives resolve against.
    worker_parts: &'a [Vec<TextPart>],
    /// Representative of each value word.
    partial_arg_reps: &'a HashMap<[u64; 2], u64>,
    /// Execution-local cancellation token polled per group interval.
    cancel: &'a CancellationToken,
}

impl PartialBytesLists<'_> {
    /// Visits every group's resolved representative bytes in order, calling
    /// `end_group` after each group.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if a representative is missing or fails to
    /// resolve, a visitor fails, or execution is cancelled.
    fn visit(
        &self,
        mut value: impl FnMut(&[u8]) -> DataFusionResult<()>,
        mut end_group: impl FnMut(),
    ) -> DataFusionResult<()> {
        for (gi, g) in self.group_lists.iter().enumerate() {
            if gi.is_multiple_of(CANCEL_POLL_INTERVAL) {
                check_cancel(self.cancel)?;
            }
            for w in &g[self.d_idx] {
                let rep = partial_rep(self.partial_arg_reps, w)?;
                with_resolved_rep_bytes(self.worker_parts, rep, &mut value)?;
            }
            end_group();
        }
        Ok(())
    }

    /// Returns the exact `(items, payload bytes)` the lists hold.
    ///
    /// # Errors
    ///
    /// As [`Self::visit`].
    fn measure(&self) -> DataFusionResult<(usize, usize)> {
        let (mut items, mut payload) = (0_usize, 0_usize);
        self.visit(
            |bs| {
                (items, payload) = (items + 1, payload.saturating_add(bs.len()));
                Ok(())
            },
            || {},
        )?;
        Ok((items, payload))
    }

    /// Builds the `List` column over item builder `values`, appending each
    /// representative through `append`.
    ///
    /// # Errors
    ///
    /// As [`Self::visit`], and any `append` failure.
    fn fill<B: arrow::array::ArrayBuilder>(
        &self,
        values: B,
        mut append: impl FnMut(&mut B, &[u8]) -> DataFusionResult<()>,
    ) -> DataFusionResult<ArrayRef> {
        let lb =
            std::cell::RefCell::new(ListBuilder::with_capacity(values, self.group_lists.len()));
        self.visit(
            |bs| append(lb.borrow_mut().values(), bs),
            || lb.borrow_mut().append(true),
        )?;
        Ok(Arc::new(lb.into_inner().finish()))
    }
}

#[cfg(test)]
mod tests {
    use arrow::array::{Array as _, AsArray as _};
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    use super::*;
    use crate::engine::SlotKind;
    use crate::engine::key::CodeRepresentative;

    /// One raw-bytes worker part holding `n` distinct 100-byte UTF-8 values,
    /// plus each value's representative word.
    fn long_text_part(n: u32) -> (Vec<Vec<TextPart>>, Vec<u64>) {
        let mut data = Vec::new();
        let mut offsets = Vec::new();
        for code in 0..n {
            let start = u32::try_from(data.len()).expect("u32");
            data.extend(std::iter::repeat_n(
                b'a' + u8::try_from(code).expect("u8"),
                100,
            ));
            offsets.push((start, 100));
        }
        let reps = (0..n)
            .map(|c| CodeRepresentative::new(0, c).word())
            .collect();
        (vec![vec![TextPart::RawBytes { offsets, data }]], reps)
    }

    /// A UTF-8 group column admits its output columns and exact 300-byte
    /// payload before its builders allocate: a pool one byte short refuses,
    /// an exact one builds an array whose buffers never outgrow that
    /// admission. `Utf8View` charges 16-byte `u128` descriptors per row, so
    /// its descriptors plus out-of-line block fit the exact pool. The pool
    /// settles to zero.
    ///
    /// # Panics
    ///
    /// Panics if an assertion does not hold.
    #[test]
    fn utf8_group_column_admits_exact_payload_before_building() {
        let (parts, reps) = long_text_part(3);
        let acc = RecordDesc::try_new(1, 0, &[SlotKind::Count; 3], None, false).expect("desc");
        let rep_off = acc.slots[2].offset;
        let rows: Vec<Vec<u64>> = reps
            .iter()
            .map(|&rep| {
                let mut rec = vec![0; acc.words];
                rec[rep_off] = rep;
                rec
            })
            .collect();
        let records: Vec<&[u64]> = rows.iter().map(Vec::as_slice).collect();
        let cancel = CancellationToken::new();
        // Offsets 4 * 8 or views 3 * 16, validity 1, payload 300.
        for (dt, exact) in [(DataType::Utf8, 333), (DataType::Utf8View, 349)] {
            let schema = Schema::new(vec![Field::new("g", dt.clone(), true)]);
            for limit in [exact - 1, exact] {
                let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
                let mut res = FusedReservation::new("distinct_output", &pool);
                let ctx = GroupColOutCtx {
                    rep: GroupColRep::Bytes {
                        col_idx: 0,
                        key_word: 0,
                        rep_rider_idx: 0,
                    },
                    g_idx: 0,
                    logical_dt: &dt,
                    group_words: 0,
                    acc_desc: &acc,
                    worker_parts: &parts,
                    cancel: &cancel,
                };
                let built = admit_output_columns(&mut res, &schema, records.len(), 0)
                    .and_then(|()| build_group_column_at(&ctx, &records, &mut res));
                if limit < exact {
                    let err = built.expect_err("one byte short refuses");
                    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
                } else {
                    let arr = built.expect("exact admission builds");
                    assert_eq!(res.reserved(), exact, "{dt}: pool never grows");
                    let (allocated, ceiling) = if dt == DataType::Utf8 {
                        (arr.as_string::<i32>().values().capacity(), 320)
                    } else {
                        let views = arr.as_string_view();
                        let blocks: usize = views
                            .data_buffers()
                            .iter()
                            .map(arrow::buffer::Buffer::capacity)
                            .sum();
                        (views.views().inner().capacity() + blocks, exact)
                    };
                    assert!(allocated <= ceiling, "{dt}: {allocated} outgrew admission");
                }
                drop(res);
                assert_eq!(pool.reserved(), 0);
            }
        }
    }

    /// `Utf8View` excludes inline strings (`<= 12` bytes) from out-of-line
    /// payload admission for both all-inline and mixed-length group columns.
    ///
    /// # Panics
    ///
    /// Panics if an assertion does not hold.
    #[test]
    fn utf8_view_admits_only_out_of_line_payload_for_inline_and_mixed_rows() {
        let acc = RecordDesc::try_new(1, 0, &[SlotKind::Count; 3], None, false).expect("desc");
        let rep_off = acc.slots[2].offset;
        let schema = Schema::new(vec![Field::new("g", DataType::Utf8View, true)]);
        let cancel = CancellationToken::new();
        let long = "x".repeat(40);
        let cases: &[(&[&str], usize)] = &[
            (&["short", "tiny", "twelve_bytes"], 0),
            (&["short", &long, "tiny"], 40),
        ];
        for (vals, ool) in cases {
            let (mut data, mut offsets) = (Vec::new(), Vec::new());
            for s in *vals {
                let start = u32::try_from(data.len()).expect("u32");
                data.extend_from_slice(s.as_bytes());
                offsets.push((start, u32::try_from(s.len()).expect("u32")));
            }
            let parts = vec![vec![TextPart::RawBytes { offsets, data }]];
            let rows: Vec<Vec<u64>> = (0..vals.len())
                .map(|c| {
                    let mut r = vec![0; acc.words];
                    r[rep_off] = CodeRepresentative::new(0, u32::try_from(c).expect("u32")).word();
                    r
                })
                .collect();
            let records: Vec<&[u64]> = rows.iter().map(Vec::as_slice).collect();
            // 3 * 16 views + 1 validity + exact out-of-line bytes only.
            let exact = 3 * 16 + 1 + ool;
            for limit in [exact - 1, exact] {
                let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
                let mut res = FusedReservation::new("distinct_view_out", &pool);
                let ctx = GroupColOutCtx {
                    rep: GroupColRep::Bytes {
                        col_idx: 0,
                        key_word: 0,
                        rep_rider_idx: 0,
                    },
                    g_idx: 0,
                    logical_dt: &DataType::Utf8View,
                    group_words: 0,
                    acc_desc: &acc,
                    worker_parts: &parts,
                    cancel: &cancel,
                };
                let built = admit_output_columns(&mut res, &schema, records.len(), 0)
                    .and_then(|()| build_group_column_at(&ctx, &records, &mut res));
                if limit < exact {
                    assert!(matches!(
                        built.expect_err("short refuses"),
                        DataFusionError::ResourcesExhausted(_)
                    ));
                } else {
                    let arr = built.expect("exact builds");
                    assert_eq!(res.reserved(), exact);
                    assert_eq!(arr.as_string_view().len(), vals.len());
                }
                drop(res);
                assert_eq!(pool.reserved(), 0);
            }
        }
    }

    /// A `Partial` text list admits its exact payload before its builders
    /// allocate: a pool one byte short refuses, an exact one builds the list.
    ///
    /// # Panics
    ///
    /// Panics if an assertion does not hold.
    #[test]
    fn partial_text_list_admits_exact_payload_before_building() {
        let (parts, reps) = long_text_part(3);
        let words: Vec<[u64; 2]> = (0..3).map(|i| [i, 0]).collect();
        let reps: HashMap<[u64; 2], u64> = words.iter().copied().zip(reps).collect();
        let lists = vec![vec![words]];
        let cancel = CancellationToken::new();
        for limit in [299, 300] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
            let mut res = FusedReservation::new("distinct_output", &pool);
            let built = build_partial_bytes_list_col(
                &DataType::Utf8,
                (&lists, 0),
                &parts,
                &reps,
                &cancel,
                &mut res,
            );
            if limit < 300 {
                let err = built.expect_err("one byte short refuses");
                assert!(
                    matches!(err, DataFusionError::ResourcesExhausted(_)),
                    "{err}"
                );
            } else {
                let list = built.expect("exact payload builds");
                let values = list.as_list::<i32>().values().as_string::<i32>().clone();
                assert_eq!(values.len(), 3);
                assert!(
                    values.values().capacity() <= 320,
                    "payload outgrew admission"
                );
            }
            drop(res);
            assert_eq!(pool.reserved(), 0);
        }
    }

    /// A `Partial` bytes list carries exactly the distinct argument's item
    /// type, so a `Utf8View` or `BinaryView` column's state matches the
    /// `List<Utf8View>` / `List<BinaryView>` the `Partial` aggregate declares.
    ///
    /// # Panics
    ///
    /// Panics if any built list's item type differs from the requested one or
    /// its values differ from the representatives.
    #[test]
    fn partial_bytes_list_items_match_the_declared_item_type() {
        let (parts, reps) = long_text_part(3);
        let words: Vec<[u64; 2]> = (0..3).map(|i| [i, 0]).collect();
        let reps: HashMap<[u64; 2], u64> = words.iter().copied().zip(reps).collect();
        let lists = vec![vec![words]];
        let cancel = CancellationToken::new();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
        for item_dt in [
            DataType::Utf8,
            DataType::LargeUtf8,
            DataType::Utf8View,
            DataType::Binary,
            DataType::LargeBinary,
            DataType::BinaryView,
        ] {
            let mut res = FusedReservation::new("distinct_output", &pool);
            let list = build_partial_bytes_list_col(
                &item_dt,
                (&lists, 0),
                &parts,
                &reps,
                &cancel,
                &mut res,
            )
            .expect("list builds");
            let values = list.as_list::<i32>().values();
            assert_eq!(values.data_type(), &item_dt, "item type for {item_dt}");
            let texts = arrow::compute::cast(values, &DataType::Utf8).expect("cast to Utf8");
            let first = "a".repeat(100);
            assert_eq!(texts.as_string::<i32>().value(0), first.as_str());
            assert_eq!(texts.len(), 3);
        }
    }

    /// Proves `admit_output_columns` charges 16 bytes (`size_of::<u128>()`)
    /// per nested `Utf8View` / `BinaryView` list item (not 8 bytes) and
    /// refuses when the memory pool is 1 byte short of that exact budget.
    ///
    /// # Panics
    ///
    /// Panics if `admit_output_columns` under-charges nested view items or
    /// refuses at the exact required byte budget.
    #[test]
    fn admit_output_columns_charges_16_bytes_per_nested_byte_view_item() {
        let rows = 4_usize;
        let list_items = 64_usize;
        let expected_bytes =
            (rows + 1) * size_of::<i64>() + list_items * size_of::<u128>() + rows.div_ceil(8);
        for item_dt in [DataType::Utf8View, DataType::BinaryView] {
            let schema = Schema::new(vec![Field::new(
                "distinct_vals",
                DataType::List(Arc::new(Field::new("item", item_dt.clone(), true))),
                true,
            )]);
            let tight_pool: Arc<dyn MemoryPool> =
                Arc::new(GreedyMemoryPool::new(expected_bytes - 1));
            let mut tight_res = FusedReservation::new("distinct_output", &tight_pool);
            assert!(
                admit_output_columns(&mut tight_res, &schema, rows, list_items).is_err(),
                "nested {item_dt} must refuse when 1 byte below 16B/view budget"
            );

            let exact_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(expected_bytes));
            let mut exact_res = FusedReservation::new("distinct_output", &exact_pool);
            admit_output_columns(&mut exact_res, &schema, rows, list_items)
                .expect("nested view admission succeeds at exact 16B/view budget");
            assert_eq!(exact_res.reserved(), expected_bytes);
        }
    }
}
