//! Final `Single`/`Final` output emission for the distinct merge driver.
//!
//! Output emission reads the nullable carried-rider accumulator layout. This
//! module projects separated group-rider tables and identity (flag-free)
//! accumulators into that layout before handing records to
//! [`emit_acc_output_batch`].

use std::collections::HashMap;
use std::sync::Arc;

use arrow::record_batch::RecordBatch;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
use tokio_util::sync::CancellationToken;

use crate::oracle::engine::region::{
    OWNER_HDR_BYTES, OwnedOutput, OwnerRegion, RUN_DIR_OFF, ResultForm,
};
use crate::oracle::engine::topk::{CANCEL_POLL_INTERVAL, check_cancel, unpack_u32_pair};
use crate::oracle::engine::{
    record_null_seen, record_valid, set_record_null_seen, set_record_valid,
};
use crate::oracle::fused::memory::FusedReservation;
use crate::resources::memory::TrackedReservation;

use super::super::output::{emit_acc_output_batch, visit_owned_output_records};
use super::super::plan::{DistinctEngineLayout, GroupRiderTable, TextPart};

/// Paired `(distinct accumulator, separated rider record)` views per group.
type CombinedGroupEntries<'a> = Vec<(Option<&'a [u64]>, Option<&'a [u64]>)>;

/// Counts live records across `outputs` in `form`, appending borrowed
/// `rw`-word record slices to `dst` when provided.
///
/// # Panics
///
/// Panics on [`ResultForm::KeyTopK`], which distinct plans never select.
fn count_and_collect_owned_records<'a>(
    outputs: &'a [OwnedOutput],
    form: ResultForm,
    rw: usize,
    dst: Option<&mut Vec<&'a [u64]>>,
) -> usize {
    let mut total = 0_usize;
    let mut out_vec = dst;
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
                total = total.saturating_add(len as usize);
                if let Some(v) = out_vec.as_deref_mut() {
                    v.extend(words[start..end].chunks_exact(rw));
                }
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
                    total = total.saturating_add(count as usize);
                    if let Some(v) = out_vec.as_deref_mut() {
                        v.extend(words[start..end].chunks_exact(rw));
                    }
                }
            }
            #[cfg(test)]
            ResultForm::KeyTopK { .. } => unreachable!("distinct_exec never uses KeyTopK"),
        }
    }
    total
}

/// Collects combined `(dist_acc_opt, rider_rec_opt)` entries preserving all
/// DISTINCT groups and all rider-only groups (whose distinct args were all
/// NULL), charging all temporary buffers against [`FusedReservation`] before allocating.
/// `dist_flagged` reports whether distinct accumulators carry the group
/// null-flags word after the group word.
///
/// `dist_rw` is the accumulator record width that tiles every output, and
/// group-rider records start with the group word and its null flag. The
/// returned reservation charges the returned entries; drop the entries
/// first.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving or allocating
/// the temporary buffers fails, or [`DataFusionError::Execution`] on
/// cancellation.
///
/// # Panics
///
/// Panics if a distinct record is empty (or shorter than two words when
/// `dist_flagged`) or a group-rider record is shorter than two words.
fn build_combined_group_entries<'a>(
    outputs: &'a [OwnedOutput],
    form: ResultForm,
    (dist_rw, dist_flagged): (usize, bool),
    group_riders: &'a GroupRiderTable,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<(FusedReservation, CombinedGroupEntries<'a>)> {
    let dist_count = count_and_collect_owned_records(outputs, form, dist_rw, None);
    let gr_count = group_riders.occupied_count();
    let max_entries = dist_count.saturating_add(gr_count);
    let mut tmp_res = FusedReservation::new("DistinctCombinedMergeTmp", pool);
    let dist_vec_bytes = dist_count.saturating_mul(std::mem::size_of::<&[u64]>());
    let map_bytes =
        crate::resources::hashmap_bytes::hashmap_backing_bytes::<(u64, u64), usize>(dist_count);
    let entries_bytes = max_entries
        .saturating_mul(std::mem::size_of::<(Option<&[u64]>, Option<&[u64]>)>())
        .saturating_add(dist_count);
    tmp_res.sync_exact(dist_vec_bytes + map_bytes + entries_bytes)?;

    let mut entries = Vec::new();
    entries
        .try_reserve_exact(max_entries)
        .map_err(|e| DataFusionError::ResourcesExhausted(format!("combined vec alloc: {e}")))?;
    if dist_count == 0 {
        for rider_rec in group_riders.iter_occupied() {
            entries.push((None, Some(rider_rec)));
        }
        return Ok((tmp_res, entries));
    }

    let mut dist_records = Vec::new();
    dist_records.try_reserve_exact(dist_count).map_err(|e| {
        DataFusionError::ResourcesExhausted(format!("combined dist vec alloc: {e}"))
    })?;
    count_and_collect_owned_records(outputs, form, dist_rw, Some(&mut dist_records));

    let mut dist_map = HashMap::new();
    dist_map
        .try_reserve(dist_count)
        .map_err(|e| DataFusionError::ResourcesExhausted(format!("combined map alloc: {e}")))?;
    for (idx, d) in dist_records.iter().enumerate() {
        dist_map.insert((d[0], if dist_flagged { d[1] & 1 } else { 0 }), idx);
    }
    let mut matched = Vec::new();
    matched
        .try_reserve_exact(dist_count)
        .map_err(|e| DataFusionError::ResourcesExhausted(format!("combined flags alloc: {e}")))?;
    matched.resize(dist_count, false);
    for (idx, rider_rec) in group_riders.iter_occupied().enumerate() {
        if idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
            check_cancel(cancel)?;
        }
        if let Some(&d_idx) = dist_map.get(&(rider_rec[0], rider_rec[1])) {
            matched[d_idx] = true;
            entries.push((Some(dist_records[d_idx]), Some(rider_rec)));
        } else {
            entries.push((None, Some(rider_rec)));
        }
    }
    for (idx, &d) in dist_records.iter().enumerate() {
        if !matched[idx] {
            entries.push((Some(d), None));
        }
    }
    Ok((tmp_res, entries))
}

/// Joins distinct accumulators with the separated group-rider table into one
/// nullable-layout output region keyed by `(group word, group null flag)`;
/// identity accumulators contribute a zero group null flag.
///
/// Every output tiles `layout.fold.accumulator` records, and the nullable
/// output layout places the group word and null flag in words `0` and `1`,
/// then one count slot per distinct argument and one slot per rider at its
/// `acc_slot_idx`, each as wide as the source slot it copies.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or layout compilation failure.
///
/// # Panics
///
/// Panics if the nullable output layout's slots disagree with the source
/// accumulator and group-rider slots in count or width.
fn combine_separated_group_riders(
    layout: &DistinctEngineLayout,
    outputs: Vec<OwnedOutput>,
    form: ResultForm,
    group_riders: GroupRiderTable,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<(DistinctEngineLayout, Vec<OwnedOutput>, ResultForm)> {
    let output_layout = layout.nullable_output_layout()?;
    let dist_acc_desc = &layout.fold.accumulator;
    let dist_distinct = layout
        .fold
        .distinct
        .as_ref()
        .ok_or_else(|| DataFusionError::Internal("missing distinct desc".to_owned()))?;
    // `tmp_res` binds before `entries` so early returns destroy the entries
    // before releasing their charge.
    let (tmp_res, entries) = build_combined_group_entries(
        &outputs,
        form,
        (dist_acc_desc.words(), layout.has_group_flags),
        &group_riders,
        pool,
        cancel,
    )?;
    let n = entries.len();
    if n == 0 {
        drop(entries);
        drop(tmp_res);
        drop(outputs);
        drop(group_riders);
        return Ok((output_layout, Vec::new(), ResultForm::Runs));
    }

    let out_acc_desc = &output_layout.fold.accumulator;
    let out_rw = out_acc_desc.words();
    let out_distinct = output_layout
        .fold
        .distinct
        .as_ref()
        .ok_or_else(|| DataFusionError::Internal("missing output distinct desc".to_owned()))?;
    let rider_desc = group_riders.rider_desc();
    let out_form = ResultForm::CountTopK {
        k: n,
        count_slot: 0,
    };
    let plan = output_layout.one_round_owner_plan(
        out_acc_desc.clone(),
        n,
        Some(u64::try_from(n).unwrap_or(u64::MAX)),
        0,
        out_form,
        1,
    );
    let bytes = plan.min_bytes()?;
    let mut region = OwnerRegion::try_open(
        TrackedReservation::new("DistinctCombinedAcc", pool),
        bytes,
        &plan,
    )?;
    let hdr_words = OWNER_HDR_BYTES / 8;
    {
        let result = region.split().result;
        result[0] = u64::from(u32::try_from(n).unwrap_or(u32::MAX));
        for (idx, &(dist_opt, rider_opt)) in entries.iter().enumerate() {
            if idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
                check_cancel(cancel)?;
            }
            let dst = &mut result[hdr_words + idx * out_rw..hdr_words + (idx + 1) * out_rw];
            dst.fill(0);
            let (g_word, g_flag) = match (dist_opt, rider_opt) {
                (Some(d), _) => (d[0], if layout.has_group_flags { d[1] } else { 0 }),
                (None, Some(r)) => (r[0], r[1]),
                (None, None) => continue,
            };
            dst[0] = g_word;
            dst[1] = g_flag;
            dst[out_acc_desc.slots[0].offset] = 1;
            set_record_valid(out_acc_desc, dst, 0);
            for (d_idx, &dist_c_slot) in dist_distinct.count_slots.iter().enumerate() {
                let out_c_slot = out_distinct.count_slots[d_idx];
                dst[out_acc_desc.slots[out_c_slot].offset] = dist_opt.map_or(0, |dist_acc| {
                    dist_acc[dist_acc_desc.slots[dist_c_slot].offset]
                });
                set_record_valid(out_acc_desc, dst, out_c_slot);
            }
            if let Some(rider_rec) = rider_opt {
                if record_null_seen(rider_desc, rider_rec) {
                    set_record_null_seen(out_acc_desc, dst);
                }
                for (j, rider) in output_layout.riders.iter().enumerate() {
                    if record_valid(rider_desc, rider_rec, j) {
                        let s = &rider_desc.slots[j];
                        let d = &out_acc_desc.slots[rider.acc_slot_idx];
                        dst[d.offset..d.offset + d.words]
                            .copy_from_slice(&rider_rec[s.offset..s.offset + s.words]);
                        set_record_valid(out_acc_desc, dst, rider.acc_slot_idx);
                    }
                }
            }
        }
    }
    drop(entries);
    drop(tmp_res);
    drop(outputs);
    drop(group_riders);
    let combined = region.into_output(hdr_words + n * out_rw)?;
    Ok((output_layout, vec![combined], out_form))
}

/// Projects identity accumulators, keyed on group words alone, into the
/// nullable layout output emission reads: group words are copied, the group
/// null-flags word is zero (every key column is proven non-null), and each
/// valid slot plus the `null_seen` marker is carried over.
///
/// Every output tiles `layout.fold.accumulator` records whose first
/// `layout.group_words` words are the group key, and the nullable output
/// layout keeps the source slots in order at equal widths.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or layout compilation failure.
///
/// # Panics
///
/// Panics if an output slot is narrower than its source slot or out of
/// bounds for the output record.
fn widen_identity_outputs(
    layout: &DistinctEngineLayout,
    outputs: Vec<OwnedOutput>,
    form: ResultForm,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<(DistinctEngineLayout, Vec<OwnedOutput>, ResultForm)> {
    let output_layout = layout.nullable_output_layout()?;
    let src = &layout.fold.accumulator;
    let src_rw = src.words();
    let n = count_and_collect_owned_records(&outputs, form, src_rw, None);
    if n == 0 {
        return Ok((output_layout, Vec::new(), ResultForm::Runs));
    }
    let out = &output_layout.fold.accumulator;
    let out_rw = out.words();
    let gw = layout.group_words;
    let out_form = ResultForm::CountTopK {
        k: n,
        count_slot: 0,
    };
    let plan = output_layout.one_round_owner_plan(
        out.clone(),
        n,
        Some(u64::try_from(n).unwrap_or(u64::MAX)),
        0,
        out_form,
        1,
    );
    let mut region = OwnerRegion::try_open(
        TrackedReservation::new("DistinctIdentityOutput", pool),
        plan.min_bytes()?,
        &plan,
    )?;
    let hdr_words = OWNER_HDR_BYTES / 8;
    {
        let result = region.split().result;
        result[0] = u64::from(u32::try_from(n).unwrap_or(u32::MAX));
        let mut records = result[hdr_words..hdr_words + n * out_rw].chunks_exact_mut(out_rw);
        for output in &outputs {
            visit_owned_output_records(output, form, src_rw, cancel, |rec| {
                let dst = records.next().ok_or_else(|| {
                    DataFusionError::Internal("identity output record overflow".to_owned())
                })?;
                dst.fill(0);
                dst[..gw].copy_from_slice(&rec[..gw]);
                for (j, (s, d)) in src.slots.iter().zip(out.slots.iter()).enumerate() {
                    if record_valid(src, rec, j) {
                        dst[d.offset..d.offset + d.words]
                            .copy_from_slice(&rec[s.offset..s.offset + s.words]);
                        set_record_valid(out, dst, j);
                    }
                }
                if record_null_seen(src, rec) {
                    set_record_null_seen(out, dst);
                }
                Ok(())
            })?;
        }
    }
    drop(outputs);
    let widened = region.into_output(hdr_words + n * out_rw)?;
    Ok((output_layout, vec![widened], out_form))
}

/// Emits the final `Single`/`Final` batch, first projecting separated-rider or
/// identity accumulators into the nullable output layout.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or batch construction failure.
pub(super) fn emit_final_distinct_batch(
    layout: &Arc<DistinctEngineLayout>,
    outputs: Vec<OwnedOutput>,
    form: ResultForm,
    group_riders: Option<GroupRiderTable>,
    text_parts: &[Vec<TextPart>],
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<(RecordBatch, FusedReservation)> {
    if let Some(gr) = group_riders {
        let (out_layout, combined_outputs, combined_form) =
            combine_separated_group_riders(layout, outputs, form, gr, pool, cancel)?;
        emit_acc_output_batch(
            &out_layout,
            combined_outputs,
            combined_form,
            text_parts,
            pool,
            cancel,
        )
    } else if layout.identity_pairs() {
        let (out_layout, widened, widened_form) =
            widen_identity_outputs(layout, outputs, form, pool, cancel)?;
        emit_acc_output_batch(&out_layout, widened, widened_form, text_parts, pool, cancel)
    } else {
        emit_acc_output_batch(layout, outputs, form, text_parts, pool, cancel)
    }
}

/// Emits an empty batch matching `layout.spec` (expanding separated group
/// riders or identity accumulators into the nullable output layout).
///
/// # Errors
///
/// Returns [`DataFusionError`] if the output layout or empty batch cannot be built.
pub(super) fn emit_empty_final_batch(
    layout: &Arc<DistinctEngineLayout>,
    text_parts: &[Vec<TextPart>],
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<(RecordBatch, FusedReservation)> {
    let out_layout = if layout.group_rider_plan.is_some() || layout.identity_pairs() {
        Arc::new(layout.nullable_output_layout()?)
    } else {
        Arc::clone(layout)
    };
    emit_acc_output_batch(
        &out_layout,
        Vec::new(),
        out_layout.final_result_form(),
        text_parts,
        pool,
        cancel,
    )
}
