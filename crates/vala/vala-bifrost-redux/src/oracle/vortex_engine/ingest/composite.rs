//! Composite fixed + multi-string [`DictHandle`] key ingestion and native
//! `CASE WHEN <int_pred> THEN <dict_col> ELSE <const> END` handle selection.
//!
//! Avoids Arrow [`arrow::row::RowConverter`] materialization by packing fixed
//! columns, a separate string null-validity mask, and query-stable 64-bit
//! [`DictHandle`]s into compact arena records with semantic hashing and exact
//! cross-dictionary byte equality.

use std::sync::Arc;

use arrow::array::{
    Array as _, BinaryArray, BinaryViewArray, LargeBinaryArray, LargeStringArray, StringArray,
    StringViewArray,
};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryReservation};
use vortex::array::arrays::VarBinViewArray;
use vortex::dtype::PType;

use super::super::dict_eval::COMPACT_NULL_ID;
use super::super::german_str::{
    DictHandle, GermanStr, HashedGermanStr, STR_NULL_HASH, mix_u64, mix_u128,
};
use super::super::key_layout::{CaseIntPred, CompositeDictKeySchema, CompositeStrCol, IntCmpOp};
use super::super::vector::{
    DecodedSegment, VortexColumn, WorkerScratch, resolve_i64_segment, resolve_u64_segment,
    visit_dict_codes,
};
use crate::storage::CachedDecodedVarBinView;

/// Maximum composite arena record byte size (`16 B fixed + 8 B mask + 64 * 8 B handles`).
const MAX_COMPOSITE_RECORD_BYTES: usize = 16 + 8 + 64 * 8;

/// SQL three-valued logic encoding for [`eval_case_int_pred`].
const PRED_FALSE: u8 = 0;
/// SQL three-valued logic `TRUE`.
const PRED_TRUE: u8 = 1;
/// SQL three-valued logic `NULL`.
const PRED_NULL: u8 = 2;

/// Per-row resolved string handle entry `(valid, handle, semantic_hash)`.
#[derive(Clone, Copy)]
struct ResolvedHandleRow {
    /// `true` when non-null; `false` for SQL `NULL` (distinct from `""` and code `0`).
    valid: bool,
    /// Packed `(dict_slot << 32) | code` handle (`DictHandle::ZERO` when `!valid`).
    handle: DictHandle,
    /// Canonical 64-bit semantic hash (`STR_NULL_HASH` when `!valid`).
    hash: u64,
}

impl ResolvedHandleRow {
    /// Canonical SQL `NULL` row entry.
    const NULL: Self = Self {
        valid: false,
        handle: DictHandle::ZERO,
        hash: STR_NULL_HASH,
    };
}

/// Encodes all rows of `seg` under `composite` into `(HashedGermanStr, hash)`
/// entries in `out_khs`, storing fixed-size composite records in
/// `scratch.arena` and registering referenced dictionaries/constants in
/// `scratch.shared_dicts`.
///
/// Refreshes `scratch.local_dicts` whenever new dictionary slots are registered
/// so downstream L2/scatter probes can resolve every [`DictHandle`] lock-free.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if fixed-key packing, dictionary decoding,
/// hash-buffer reservation, or slot/code bounds checking fails.
pub(crate) fn encode_composite_segment(
    composite: &CompositeDictKeySchema,
    seg: &DecodedSegment,
    scratch: &mut WorkerScratch<'_>,
    fixed_keys: &mut Vec<u128>,
    out_khs: &mut Vec<(HashedGermanStr, u64)>,
) -> DataFusionResult<()> {
    let n = seg.len;
    if !composite.fixed_schema.cols.is_empty() {
        composite.fixed_schema.pack_segment_u128(
            seg,
            scratch.dict_cache,
            scratch.ctx,
            fixed_keys,
        )?;
    }

    let num_strs = composite.str_cols.len();
    let has_case = composite.str_cols.iter().any(|c| c.case_sel.is_some());
    let mut scratch_res = MemoryConsumer::new("VortexAggregateExec[composite_scratch]")
        .register(scratch.shared_dicts.memory_pool());
    let col_rows_bytes = num_strs
        .checked_mul(n)
        .and_then(|elems| elems.checked_mul(size_of::<ResolvedHandleRow>()))
        .ok_or_else(|| {
            DataFusionError::Execution("composite scratch buffer size overflow".to_owned())
        })?;
    let pred_bytes = if has_case { n } else { 0 };
    scratch_res.try_grow(col_rows_bytes.saturating_add(pred_bytes))?;

    let mut col_rows: Vec<Vec<ResolvedHandleRow>> = Vec::with_capacity(num_strs);
    let mut pred_buf: Vec<u8> = Vec::with_capacity(pred_bytes);
    for str_col in &composite.str_cols {
        let mut rows = Vec::with_capacity(n);
        resolve_composite_str_col(
            str_col,
            seg,
            scratch,
            &mut scratch_res,
            &mut pred_buf,
            &mut rows,
        )?;
        col_rows.push(rows);
    }

    // Ensure `scratch.local_dicts` sees every slot registered during this segment.
    let mut max_slot: Option<usize> = None;
    for col in &col_rows {
        for row in col {
            if row.valid {
                let s = row.handle.slot() as usize;
                max_slot = Some(max_slot.map_or(s, |m| m.max(s)));
            }
        }
    }
    if let Some(ms) = max_slot
        && scratch.local_dicts.len() <= ms
    {
        *scratch.local_dicts = scratch.shared_dicts.snapshot();
    }

    let fixed_bytes = composite.fixed_bytes();
    let valid_bytes = composite.valid_bytes();
    let header_bytes = fixed_bytes + valid_bytes;
    let record_bytes = composite.record_bytes();
    let num_strs_u8 = u8::try_from(num_strs).expect("composite str_cols bounded by 64");

    out_khs.clear();
    out_khs.reserve(n);
    let mut rec = [0u8; MAX_COMPOSITE_RECORD_BYTES];

    let mut prev_fixed: Option<u128> = None;

    for r in 0..n {
        let fixed_word = if fixed_bytes > 0 { fixed_keys[r] } else { 0 };
        if let Some(pf) = prev_fixed
            && pf == fixed_word
            && col_rows.iter().all(|col| {
                let cur = col[r];
                let prev = col[r - 1];
                cur.valid == prev.valid && (!cur.valid || cur.handle == prev.handle)
            })
        {
            out_khs.push(out_khs[r - 1]);
            continue;
        }
        prev_fixed = Some(fixed_word);
        if fixed_bytes == 8 {
            let lo = u64::try_from(fixed_word).expect("64-bit fixed key fits in u64");
            rec[0..8].copy_from_slice(&lo.to_le_bytes());
        } else if fixed_bytes == 16 {
            rec[0..16].copy_from_slice(&fixed_word.to_le_bytes());
        }

        let mut valid_mask: u64 = 0;
        let mut h = mix_u128(fixed_word);
        for (s_idx, col) in col_rows.iter().enumerate() {
            let entry = col[r];
            let off = header_bytes + s_idx * 8;
            if entry.valid {
                valid_mask |= 1u64 << s_idx;
                rec[off..off + 8].copy_from_slice(&entry.handle.to_le_bytes());
            } else {
                rec[off..off + 8].copy_from_slice(&DictHandle::ZERO.to_le_bytes());
            }
            let rot = u32::try_from((s_idx * 17) & 63).expect("rotation fits in u32");
            h = mix_u64(h ^ entry.hash.rotate_left(rot));
        }
        if valid_bytes == 1 {
            rec[fixed_bytes] = u8::try_from(valid_mask).expect("<=8 string cols fit in u8 mask");
        } else {
            rec[fixed_bytes..fixed_bytes + 8].copy_from_slice(&valid_mask.to_le_bytes());
        }
        let valid_mix = valid_mask.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        h = mix_u64(h ^ valid_mix);

        // Semantic prefix4 depends ONLY on fixed bits and string nullability
        // (never on dictionary slot/code numbers or string hashes), guaranteeing
        // equal semantic keys always match prefix4 even under forced collisions.
        let prefix_word = mix_u128(fixed_word) ^ valid_mix;
        let p_bytes = prefix_word.to_le_bytes();
        let prefix4 = [p_bytes[0], p_bytes[1], p_bytes[2], p_bytes[3]];

        let gs = GermanStr::from_composite_bytes_in_arena(
            &rec[..record_bytes],
            composite.fixed_class,
            num_strs_u8,
            prefix4,
            scratch.arena,
        );
        out_khs.push((HashedGermanStr::new(gs, h), h));
    }
    Ok(())
}

/// Resolves one [`CompositeStrCol`] (direct column or native `CASE` handle
/// selection) into per-row [`ResolvedHandleRow`] entries.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if predicate evaluation, dictionary decoding,
/// constant registration, or memory reservation fails.
fn resolve_composite_str_col(
    str_col: &CompositeStrCol,
    seg: &DecodedSegment,
    scratch: &mut WorkerScratch<'_>,
    scratch_res: &mut MemoryReservation,
    pred_buf: &mut Vec<u8>,
    out: &mut Vec<ResolvedHandleRow>,
) -> DataFusionResult<()> {
    let n = seg.len;
    let Some(case_sel) = &str_col.case_sel else {
        return resolve_vortex_str_col_handles(&seg.columns[str_col.proj_col], n, scratch, out);
    };

    eval_case_int_pred(&case_sel.pred, seg, scratch, scratch_res, pred_buf)?;
    let any_true = pred_buf.contains(&PRED_TRUE);
    let any_else = pred_buf.iter().any(|&v| v != PRED_TRUE);

    let else_row = if any_else {
        match &case_sel.else_bytes {
            Some(bytes) => {
                let (handle, hash) = scratch.shared_dicts.register_constant(bytes)?;
                ResolvedHandleRow {
                    valid: true,
                    handle,
                    hash,
                }
            }
            None => ResolvedHandleRow::NULL,
        }
    } else {
        ResolvedHandleRow::NULL
    };

    if !any_true {
        // Every row took ELSE (false or NULL predicate): skip touching the THEN column entirely.
        out.clear();
        out.resize(n, else_row);
        return Ok(());
    }

    resolve_vortex_str_col_handles(&seg.columns[str_col.proj_col], n, scratch, out)?;
    if any_else {
        for (row, &p) in out.iter_mut().zip(pred_buf.iter()) {
            // SQL CASE WHEN semantics: both FALSE (0) and NULL (2) take ELSE.
            if p != PRED_TRUE {
                *row = else_row;
            }
        }
    }
    Ok(())
}

/// Resolves any string/binary [`VortexColumn`] encoding (`Dict`, `Constant`,
/// `ArrowFallback`, `OnPair`, `RunEnd`) into per-row [`ResolvedHandleRow`]s.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if decoding, dictionary registration, hash
/// buffer reservation, or slot/code bounds checking fails.
fn resolve_vortex_str_col_handles(
    col: &VortexColumn,
    n: usize,
    scratch: &mut WorkerScratch<'_>,
    out: &mut Vec<ResolvedHandleRow>,
) -> DataFusionResult<()> {
    out.clear();
    out.reserve(n);
    match col {
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            compacted,
            offset,
            ..
        } => {
            let off = *offset;
            if let Some(comp) = compacted {
                let (slot, cached) = scratch
                    .shared_dicts
                    .get_or_decode_varbinview(&comp.unique_values, scratch.ctx)?;
                let hashes = scratch
                    .shared_dicts
                    .entry_hashes_for_decoded(slot, &cached)?;
                let hash_slice = hashes.as_slice();
                let remap = comp.remap.as_slice();
                if codes_validity.all_true() {
                    visit_dict_codes(codes, off, n, scratch.ctx, |_, code| {
                        let cid = remap[code];
                        if cid == COMPACT_NULL_ID {
                            out.push(ResolvedHandleRow::NULL);
                        } else {
                            out.push(ResolvedHandleRow {
                                valid: true,
                                handle: DictHandle::new(slot, cid),
                                hash: hash_slice[cid as usize],
                            });
                        }
                    })?;
                } else {
                    visit_dict_codes(codes, off, n, scratch.ctx, |r, code| {
                        if codes_validity.value(off + r) {
                            let cid = remap[code];
                            if cid == COMPACT_NULL_ID {
                                out.push(ResolvedHandleRow::NULL);
                            } else {
                                out.push(ResolvedHandleRow {
                                    valid: true,
                                    handle: DictHandle::new(slot, cid),
                                    hash: hash_slice[cid as usize],
                                });
                            }
                        } else {
                            out.push(ResolvedHandleRow::NULL);
                        }
                    })?;
                }
                return Ok(());
            }

            let (slot, cached) = scratch
                .shared_dicts
                .get_or_decode_varbinview(values, scratch.ctx)?;
            let val_validity = cached.validity_mask(scratch.ctx)?;
            let hashes = scratch
                .shared_dicts
                .entry_hashes_for_decoded(slot, &cached)?;
            let hash_slice = hashes.as_slice();
            let codes_all_valid = codes_validity.all_true();
            let vals_all_valid = val_validity.all_true();
            if codes_all_valid && vals_all_valid {
                visit_dict_codes(codes, off, n, scratch.ctx, |_, code| {
                    let code_u32 =
                        u32::try_from(code).expect("dictionary code validated within u32");
                    out.push(ResolvedHandleRow {
                        valid: true,
                        handle: DictHandle::new(slot, code_u32),
                        hash: hash_slice[code],
                    });
                })?;
            } else {
                visit_dict_codes(codes, off, n, scratch.ctx, |r, code| {
                    let is_valid = (codes_all_valid || codes_validity.value(off + r))
                        && (vals_all_valid || val_validity.value(code));
                    if is_valid {
                        let code_u32 =
                            u32::try_from(code).expect("dictionary code validated within u32");
                        out.push(ResolvedHandleRow {
                            valid: true,
                            handle: DictHandle::new(slot, code_u32),
                            hash: hash_slice[code],
                        });
                    } else {
                        out.push(ResolvedHandleRow::NULL);
                    }
                })?;
            }
            Ok(())
        }
        VortexColumn::Constant { scalar, .. } => {
            if scalar.is_null() {
                out.resize(n, ResolvedHandleRow::NULL);
                return Ok(());
            }
            let bytes: Vec<u8> = if let Ok(s) = scalar.as_utf8_opt().ok_or(()) {
                s.value().map(|b| b.as_bytes().to_vec()).unwrap_or_default()
            } else if let Ok(b) = scalar.as_binary_opt().ok_or(()) {
                b.value().map(|b| b.as_slice().to_vec()).unwrap_or_default()
            } else {
                return Err(DataFusionError::Execution(format!(
                    "unsupported constant string/binary scalar in composite key: {:?}",
                    scalar.dtype()
                )));
            };
            let (handle, hash) = scratch.shared_dicts.register_constant(&bytes)?;
            out.resize(
                n,
                ResolvedHandleRow {
                    valid: true,
                    handle,
                    hash,
                },
            );
            Ok(())
        }
        VortexColumn::OnPair { array, offset, len } => {
            let sliced = if *offset == 0 && *len == array.len() {
                array.clone()
            } else {
                array
                    .slice(*offset..*offset + *len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            let vbv = sliced
                .execute::<VarBinViewArray>(scratch.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            register_non_dict_varbinview(vbv, n, scratch, out)
        }
        VortexColumn::ArrowFallback { array, offset, len } => {
            let vbv = arrow_str_slice_to_varbinview(array.as_ref(), *offset, *len)?;
            register_non_dict_varbinview(vbv, n, scratch, out)
        }
        VortexColumn::RunEnd {
            source,
            source_offset,
            len,
            ..
        } => {
            let sliced = if *source_offset == 0 && *len == source.len() {
                source.clone()
            } else {
                source
                    .slice(*source_offset..*source_offset + *len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            let vbv = sliced
                .execute::<VarBinViewArray>(scratch.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            register_non_dict_varbinview(vbv, n, scratch, out)
        }
        VortexColumn::Primitive { .. } | VortexColumn::PackedPrimitive { .. } => {
            Err(DataFusionError::Execution(
                "unexpected primitive column in composite string key slot".to_owned(),
            ))
        }
    }
}

/// Registers an owned non-dictionary [`VarBinViewArray`] segment slice in
/// `scratch.shared_dicts` and emits per-row [`ResolvedHandleRow`]s.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if registration, validity extraction, or
/// charged hash-buffer reservation fails.
fn register_non_dict_varbinview(
    vbv: VarBinViewArray,
    n: usize,
    scratch: &mut WorkerScratch<'_>,
    out: &mut Vec<ResolvedHandleRow>,
) -> DataFusionResult<()> {
    let cached = Arc::new(CachedDecodedVarBinView::new_uncached(vbv));
    let validity = cached.validity_mask(scratch.ctx)?;
    let slot = scratch
        .shared_dicts
        .register_owned_decoded(Arc::clone(&cached))?;
    let hashes = scratch
        .shared_dicts
        .entry_hashes_for_decoded(slot, &cached)?;
    let hash_slice = hashes.as_slice();
    let all_valid = validity.all_true();
    for (r, &h) in hash_slice.iter().enumerate().take(n) {
        if !all_valid && !validity.value(r) {
            out.push(ResolvedHandleRow::NULL);
        } else {
            let code = u32::try_from(r).expect("segment row fits in u32");
            out.push(ResolvedHandleRow {
                valid: true,
                handle: DictHandle::new(slot, code),
                hash: h,
            });
        }
    }
    Ok(())
}

/// Converts a sliced Arrow string/binary array into a [`VarBinViewArray`].
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `array` is not a supported
/// Arrow string or binary array type.
fn arrow_str_slice_to_varbinview(
    array: &dyn arrow::array::Array,
    offset: usize,
    len: usize,
) -> DataFusionResult<VarBinViewArray> {
    let end = offset + len;
    if let Some(a) = array.as_any().downcast_ref::<StringViewArray>() {
        return Ok(VarBinViewArray::from_iter_nullable_str(
            (offset..end).map(|i| (!a.is_null(i)).then(|| a.value(i))),
        ));
    }
    if let Some(a) = array.as_any().downcast_ref::<StringArray>() {
        return Ok(VarBinViewArray::from_iter_nullable_str(
            (offset..end).map(|i| (!a.is_null(i)).then(|| a.value(i))),
        ));
    }
    if let Some(a) = array.as_any().downcast_ref::<LargeStringArray>() {
        return Ok(VarBinViewArray::from_iter_nullable_str(
            (offset..end).map(|i| (!a.is_null(i)).then(|| a.value(i))),
        ));
    }
    if let Some(a) = array.as_any().downcast_ref::<BinaryViewArray>() {
        return Ok(VarBinViewArray::from_iter_nullable_bin(
            (offset..end).map(|i| (!a.is_null(i)).then(|| a.value(i))),
        ));
    }
    if let Some(a) = array.as_any().downcast_ref::<BinaryArray>() {
        return Ok(VarBinViewArray::from_iter_nullable_bin(
            (offset..end).map(|i| (!a.is_null(i)).then(|| a.value(i))),
        ));
    }
    if let Some(a) = array.as_any().downcast_ref::<LargeBinaryArray>() {
        return Ok(VarBinViewArray::from_iter_nullable_bin(
            (offset..end).map(|i| (!a.is_null(i)).then(|| a.value(i))),
        ));
    }
    Err(DataFusionError::Execution(format!(
        "unsupported ArrowFallback string/binary array type in composite key: {:?}",
        array.data_type()
    )))
}

/// Evaluates `pred` over `seg` using exact SQL three-valued logic (`0` = false,
/// `1` = true, `2` = `NULL`).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if resolving a predicate column fails.
fn eval_case_int_pred(
    pred: &CaseIntPred,
    seg: &DecodedSegment,
    scratch: &mut WorkerScratch<'_>,
    scratch_res: &mut MemoryReservation,
    out: &mut Vec<u8>,
) -> DataFusionResult<()> {
    match pred {
        CaseIntPred::ColCmpI64 { proj_col, op, rhs } => eval_col_cmp_i64(
            &seg.columns[*proj_col],
            seg.len,
            *op,
            *rhs,
            scratch,
            scratch_res,
            out,
        ),
        CaseIntPred::ColCmpU64 { proj_col, op, rhs } => eval_col_cmp_u64(
            &seg.columns[*proj_col],
            seg.len,
            *op,
            *rhs,
            scratch,
            scratch_res,
            out,
        ),
        CaseIntPred::And(lhs, rhs) => {
            eval_case_int_pred(lhs, seg, scratch, scratch_res, out)?;
            scratch_res.try_grow(seg.len)?;
            let mut rhs_buf = Vec::with_capacity(seg.len);
            let res = eval_case_int_pred(rhs, seg, scratch, scratch_res, &mut rhs_buf);
            if res.is_ok() {
                for (a, &b) in out.iter_mut().zip(rhs_buf.iter()) {
                    *a = if *a == PRED_FALSE || b == PRED_FALSE {
                        PRED_FALSE
                    } else if *a == PRED_TRUE && b == PRED_TRUE {
                        PRED_TRUE
                    } else {
                        PRED_NULL
                    };
                }
            }
            drop(rhs_buf);
            scratch_res.shrink(seg.len.min(scratch_res.size()));
            res
        }
        CaseIntPred::Or(lhs, rhs) => {
            eval_case_int_pred(lhs, seg, scratch, scratch_res, out)?;
            scratch_res.try_grow(seg.len)?;
            let mut rhs_buf = Vec::with_capacity(seg.len);
            let res = eval_case_int_pred(rhs, seg, scratch, scratch_res, &mut rhs_buf);
            if res.is_ok() {
                for (a, &b) in out.iter_mut().zip(rhs_buf.iter()) {
                    *a = if *a == PRED_TRUE || b == PRED_TRUE {
                        PRED_TRUE
                    } else if *a == PRED_FALSE && b == PRED_FALSE {
                        PRED_FALSE
                    } else {
                        PRED_NULL
                    };
                }
            }
            drop(rhs_buf);
            scratch_res.shrink(seg.len.min(scratch_res.size()));
            res
        }
        CaseIntPred::Not(inner) => {
            eval_case_int_pred(inner, seg, scratch, scratch_res, out)?;
            for v in out.iter_mut() {
                if *v != PRED_NULL {
                    *v = 1 - *v;
                }
            }
            Ok(())
        }
    }
}

/// Evaluates `<col> <op> <rhs>` for signed/narrow integer columns with exact
/// SQL `NULL` propagation.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if reserving temporary buffers or resolving
/// a non-primitive column fails.
fn eval_col_cmp_i64(
    col: &VortexColumn,
    n: usize,
    op: IntCmpOp,
    rhs: i64,
    scratch: &mut WorkerScratch<'_>,
    scratch_res: &mut MemoryReservation,
    out: &mut Vec<u8>,
) -> DataFusionResult<()> {
    out.clear();
    out.reserve(n);
    if let VortexColumn::Primitive {
        array,
        validity,
        offset,
        ..
    } = col
    {
        let off = *offset;
        let end = off + n;
        let all_valid = validity.all_true();
        macro_rules! cmp_prim {
            ($slice:expr, $conv:expr) => {{
                if all_valid {
                    for &v in $slice {
                        out.push(u8::from(op.eval_i64(($conv)(v), rhs)));
                    }
                } else {
                    for (r, &v) in $slice.iter().enumerate() {
                        if !validity.value(off + r) {
                            out.push(PRED_NULL);
                        } else {
                            out.push(u8::from(op.eval_i64(($conv)(v), rhs)));
                        }
                    }
                }
                return Ok(());
            }};
        }
        match array.ptype() {
            PType::I8 => cmp_prim!(&array.as_slice::<i8>()[off..end], i64::from),
            PType::I16 => cmp_prim!(&array.as_slice::<i16>()[off..end], i64::from),
            PType::I32 => cmp_prim!(&array.as_slice::<i32>()[off..end], i64::from),
            PType::I64 => cmp_prim!(&array.as_slice::<i64>()[off..end], |v: i64| v),
            PType::U8 => cmp_prim!(&array.as_slice::<u8>()[off..end], i64::from),
            PType::U16 => cmp_prim!(&array.as_slice::<u16>()[off..end], i64::from),
            PType::U32 => cmp_prim!(&array.as_slice::<u32>()[off..end], i64::from),
            _ => {}
        }
    }
    let tmp_bytes = n.saturating_mul(size_of::<i64>().saturating_add(1));
    scratch_res.try_grow(tmp_bytes)?;
    let mut vals = Vec::with_capacity(n);
    let mut valid = Vec::with_capacity(n);
    let res = resolve_i64_segment(
        col,
        n,
        scratch.dict_cache,
        scratch.ctx,
        &mut vals,
        &mut valid,
    );
    if let Ok(has_nulls) = res {
        if has_nulls {
            for (&v, &ok) in vals.iter().zip(valid.iter()) {
                if ok == 0 {
                    out.push(PRED_NULL);
                } else {
                    out.push(u8::from(op.eval_i64(v, rhs)));
                }
            }
        } else {
            for &v in &vals {
                out.push(u8::from(op.eval_i64(v, rhs)));
            }
        }
    }
    drop(vals);
    drop(valid);
    scratch_res.shrink(tmp_bytes.min(scratch_res.size()));
    res.map(|_| ())
}

/// Evaluates `<col> <op> <rhs>` for `UInt64` columns with exact SQL `NULL`
/// propagation.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if reserving temporary buffers or resolving
/// the column fails.
fn eval_col_cmp_u64(
    col: &VortexColumn,
    n: usize,
    op: IntCmpOp,
    rhs: u64,
    scratch: &mut WorkerScratch<'_>,
    scratch_res: &mut MemoryReservation,
    out: &mut Vec<u8>,
) -> DataFusionResult<()> {
    out.clear();
    out.reserve(n);
    let tmp_bytes = n.saturating_mul(size_of::<u64>().saturating_add(1));
    scratch_res.try_grow(tmp_bytes)?;
    let mut vals = Vec::with_capacity(n);
    let mut valid = Vec::with_capacity(n);
    let res = resolve_u64_segment(
        col,
        n,
        scratch.dict_cache,
        scratch.ctx,
        &mut vals,
        &mut valid,
    );
    if let Ok(has_nulls) = res {
        if has_nulls {
            for (&v, &ok) in vals.iter().zip(valid.iter()) {
                if ok == 0 {
                    out.push(PRED_NULL);
                } else {
                    out.push(u8::from(op.eval_u64(v, rhs)));
                }
            }
        } else {
            for &v in &vals {
                out.push(u8::from(op.eval_u64(v, rhs)));
            }
        }
    }
    drop(vals);
    drop(valid);
    scratch_res.shrink(tmp_bytes.min(scratch_res.size()));
    res.map(|_| ())
}
