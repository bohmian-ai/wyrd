use super::{
    Arc, BoundedStringInterner, ByteArena, DataFusionError, DataFusionResult, DictCodeCache,
    DictMergedGroup, DistinctSwwcStage, FusedDistinctSpec, FusedGroupKey, GroupReservations,
    IngestBudget, Int64GroupKey, LocalByteHasher, MemoryPool, MergeGroupKey, MergedGroup,
    RiderColSpec, RiderKind, RiderState, TileColumn, TrackedReservation, TypedDistinctStream,
    WorkerGroupTable, ingest_grouped_bytes_distinct, mix_u64, update_rider_from_tile_col,
};
#[cfg(test)]
use super::{Cell, DistinctScalar, DistinctValue};

/// Pushes `PartialDistinctGroup` scalar values into a typed stream (tests only).
#[cfg(test)]
pub(super) fn push_partial_distinct_vals<K: MergeGroupKey>(
    stream: &mut TypedDistinctStream<K>,
    gk: K,
    gh: u64,
    vals: Vec<DistinctScalar>,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
) -> DataFusionResult<()> {
    match stream {
        TypedDistinctStream::I32(stream) => {
            let mut stage = DistinctSwwcStage::new(stream.plan);
            for v in vals {
                let DistinctScalar::I32(i) = v else {
                    return Err(DataFusionError::Internal(
                        "expected I32 DistinctScalar in partial merge".to_owned(),
                    ));
                };
                let vh = i.hash_val(arena, hasher);
                stage.push(gk, gh, i, vh, arena, stream);
            }
            stage.flush(stream);
        }
        TypedDistinctStream::I64(stream) => {
            let mut stage = DistinctSwwcStage::new(stream.plan);
            for v in vals {
                let DistinctScalar::I64(i) = v else {
                    return Err(DataFusionError::Internal(
                        "expected I64 DistinctScalar in partial merge".to_owned(),
                    ));
                };
                let vh = i.hash_val(arena, hasher);
                stage.push(gk, gh, i, vh, arena, stream);
            }
            stage.flush(stream);
        }
        TypedDistinctStream::U64(stream) => {
            let mut stage = DistinctSwwcStage::new(stream.plan);
            for v in vals {
                let DistinctScalar::U64(u) = v else {
                    return Err(DataFusionError::Internal(
                        "expected U64 DistinctScalar in partial merge".to_owned(),
                    ));
                };
                let vh = u.hash_val(arena, hasher);
                stage.push(gk, gh, u, vh, arena, stream);
            }
            stage.flush(stream);
        }
        TypedDistinctStream::Bytes(stream) => {
            let mut stage = DistinctSwwcStage::new(stream.plan);
            for v in vals {
                let DistinctScalar::Bytes(b) = v else {
                    return Err(DataFusionError::Internal(
                        "expected Bytes DistinctScalar in partial merge".to_owned(),
                    ));
                };
                let interned = arena.push_bytes(&b, hasher)?;
                stage.push(gk, gh, interned, interned.hash, arena, stream);
            }
            stage.flush(stream);
        }
    }
    Ok(())
}

/// Converts a specialized [`MergedGroup<K>`] into [`MergedGroup<FusedGroupKey>`]
/// for Arrow batch emission.
#[inline]
fn into_fused_merged_group<K: MergeGroupKey + Into<FusedGroupKey>>(
    g: MergedGroup<K>,
) -> MergedGroup<FusedGroupKey> {
    MergedGroup {
        key: g.key.into(),
        distinct_counts: g.distinct_counts,
        distinct_values: g.distinct_values,
        riders: g.riders,
    }
}

/// Admits leaf payloads and the replacement group list before taking ownership.
///
/// # Errors
/// Refusal leaves existing groups and their charge intact.
pub(super) fn extend_dict_groups(
    dst: &mut Vec<DictMergedGroup>,
    src: Vec<DictMergedGroup>,
    res: &mut TrackedReservation,
) -> DataFusionResult<()> {
    let extra = src
        .iter()
        .map(DictMergedGroup::extra_heap_bytes)
        .sum::<usize>();
    let before = res.reserved_bytes();
    res.try_grow_to(before.saturating_add(extra))?;
    if let Err(err) = res.reserve_list(dst, src.len()) {
        res.shrink_up_to(extra);
        return Err(err);
    }
    dst.extend(src);
    Ok(())
}

/// Appends `src` groups and their `src_res` reservations into `dst` / `dst_res`,
/// pre-admitting any outer [`Vec`] spine reallocation on `spine_res` BEFORE
/// extending `dst` and releasing `src`'s dropped outer spine bytes from
/// `src_res`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `dst` spine growth
/// exceeds the query memory pool.
pub(super) fn extend_admitted_merged_groups<K: MergeGroupKey>(
    dst: &mut Vec<MergedGroup<K>>,
    dst_res: &mut GroupReservations,
    spine_res: &mut TrackedReservation,
    src: Vec<MergedGroup<K>>,
    mut src_res: GroupReservations,
) -> DataFusionResult<()> {
    if src.is_empty() {
        return Ok(());
    }
    if dst.is_empty() {
        *dst = src;
        *dst_res = src_res;
        return Ok(());
    }
    spine_res.reserve_list(dst, src.len())?;
    let dropped_src_spine = src.capacity().saturating_mul(size_of::<MergedGroup<K>>());
    dst.extend(src);
    src_res.release_spine(dropped_src_spine);
    dst_res.append(src_res)?;
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// Thread-local counter incremented right before allocating the destination
    /// `Vec<MergedGroup<FusedGroupKey>>` spine in
    /// [`convert_int64_merged_groups_admitted`] so OOM tests prove refusal strictly
    /// precedes destination allocation.
    static INT64_CONVERSION_DST_ALLOCS: Cell<usize> = const { Cell::new(0) };
}

/// Resets the test-only `int64 -> fused` destination-allocation counter on the
/// current thread.
#[cfg(test)]
pub(super) fn reset_int64_conversion_dst_allocs() {
    INT64_CONVERSION_DST_ALLOCS.with(|c| c.set(0));
}

/// Returns the test-only `int64 -> fused` destination-allocation count on the
/// current thread.
#[cfg(test)]
pub(super) fn int64_conversion_dst_allocs() -> usize {
    INT64_CONVERSION_DST_ALLOCS.with(Cell::get)
}

/// Converts `int_groups` into `Vec<MergedGroup<FusedGroupKey>>`, pre-admitting
/// the full destination outer [`Vec`] spine BEFORE allocating while
/// `int_groups` is still live, then releasing `int_groups`'s dropped spine from
/// `reservations`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the converted spine
/// exceeds `memory_pool`.
pub(super) fn convert_int64_merged_groups_admitted(
    int_groups: Vec<MergedGroup<Int64GroupKey>>,
    mut reservations: GroupReservations,
    memory_pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<(Vec<MergedGroup<FusedGroupKey>>, GroupReservations)> {
    if int_groups.is_empty() {
        return Ok((Vec::new(), reservations));
    }
    let mut fused_spine_res =
        TrackedReservation::new("FusedDistinct::int64_to_fused_groups", memory_pool);
    let fused_spine_bytes = int_groups
        .len()
        .saturating_mul(size_of::<MergedGroup<FusedGroupKey>>());
    fused_spine_res.try_grow_to(fused_spine_bytes)?;
    let dropped_int_spine = int_groups
        .capacity()
        .saturating_mul(size_of::<MergedGroup<Int64GroupKey>>());
    #[cfg(test)]
    INT64_CONVERSION_DST_ALLOCS.with(|c| c.set(c.get().saturating_add(1)));
    let mut fused_groups = Vec::with_capacity(int_groups.len());
    fused_groups.extend(int_groups.into_iter().map(into_fused_merged_group));
    reservations.release_spine(dropped_int_spine);
    fused_spine_res.sync_exact(
        fused_groups
            .capacity()
            .saturating_mul(size_of::<MergedGroup<FusedGroupKey>>()),
    )?;
    if fused_spine_res.reserved_bytes() > 0 {
        reservations.push(fused_spine_res)?;
    }
    Ok((fused_groups, reservations))
}

/// Folds one tile of one ordinary rider column directly into a global scalar
/// [`RiderState`] without per-row [`RiderKind`]/[`RiderState`] enum dispatch.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] if the rider column is missing or
/// mismatched, or [`DataFusionError::Execution`] on unsupported input types.
pub(super) fn fold_global_rider_tile(
    state: &mut RiderState,
    rider_spec: &RiderColSpec,
    cols: &[Option<TileColumn<'_>>],
    num_rows: usize,
) -> DataFusionResult<()> {
    if let (RiderKind::CountStar, RiderState::Count(dst)) = (&rider_spec.kind, &mut *state) {
        let delta = i64::try_from(num_rows).unwrap_or(i64::MAX);
        *dst = dst.wrapping_add(delta);
        return Ok(());
    }
    let get_col = |label: &str| -> DataFusionResult<&TileColumn<'_>> {
        let col_idx = rider_spec
            .col_idx
            .ok_or_else(|| DataFusionError::Internal(format!("{label} rider missing col_idx")))?;
        cols.get(col_idx).and_then(Option::as_ref).ok_or_else(|| {
            DataFusionError::Internal(format!(
                "missing rider column {col_idx} in fused distinct tile"
            ))
        })
    };
    match (&rider_spec.kind, state) {
        (RiderKind::Sum { .. }, RiderState::SumI64 { sum, has_value }) => {
            let col = get_col("SUM(col)")?;
            if let Some(vals) = col.as_contiguous_i64_slice(num_rows) {
                if !vals.is_empty() {
                    let mut acc = *sum;
                    for &v in vals {
                        acc = acc.wrapping_add(v);
                    }
                    *sum = acc;
                    *has_value = true;
                }
                return Ok(());
            }
            if let Some(vals) = col.as_contiguous_i32_slice(num_rows) {
                if !vals.is_empty() {
                    let mut acc = *sum;
                    for &v in vals {
                        acc = acc.wrapping_add(i64::from(v));
                    }
                    *sum = acc;
                    *has_value = true;
                }
                return Ok(());
            }
            for r in 0..num_rows {
                if let Some(v) = col.extract_i64(r)? {
                    *sum = sum.wrapping_add(v);
                    *has_value = true;
                }
            }
            Ok(())
        }
        (RiderKind::Avg { .. }, RiderState::Avg { sum, count }) => {
            let col = get_col("AVG(col)")?;
            if let Some(vals) = col.as_contiguous_i64_slice(num_rows) {
                let mut acc = *sum;
                for &v in vals {
                    acc += v as f64;
                }
                *sum = acc;
                *count = count.saturating_add(vals.len() as u64);
                return Ok(());
            }
            if let Some(vals) = col.as_contiguous_i32_slice(num_rows) {
                let mut acc = *sum;
                for &v in vals {
                    acc += f64::from(v);
                }
                *sum = acc;
                *count = count.saturating_add(vals.len() as u64);
                return Ok(());
            }
            if let Some(vals) = col.as_contiguous_f64_slice(num_rows) {
                let mut acc = *sum;
                for &v in vals {
                    acc += v;
                }
                *sum = acc;
                *count = count.saturating_add(vals.len() as u64);
                return Ok(());
            }
            for r in 0..num_rows {
                if let Some(v) = col.extract_f64(r)? {
                    *sum += v;
                    *count = count.saturating_add(1);
                }
            }
            Ok(())
        }
        (_, other_state) => {
            for r in 0..num_rows {
                update_rider_from_tile_col(other_state, cols, r, rider_spec)?;
            }
            Ok(())
        }
    }
}

/// Ingests one grouped tile for already-extracted typed group keys `row_keys`
/// and hashes `row_hashes`, folding riders column-by-column without per-row
/// [`RiderState`] dispatch and streaming non-null distinct values through
/// specialized primitive loops and [`LocalDedupFront`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM, missing column, or unsupported type.
#[expect(
    clippy::too_many_arguments,
    reason = "internal grouped tile ingestion helper passing spec, columns, key/hash/slot/mask scratches, group table, distinct streams, caches, interner, arena, hasher, and memory budget"
)]
pub(super) fn ingest_grouped_tile_for_keys<K: MergeGroupKey>(
    spec: &FusedDistinctSpec,
    cols: &[Option<TileColumn<'_>>],
    num_rows: usize,
    row_keys: &[K],
    row_hashes: &[u64],
    row_slots_scratch: &mut Vec<usize>,
    slots_prepopulated: bool,
    row_any_distinct_scratch: &mut Vec<bool>,
    groups: &mut WorkerGroupTable<K>,
    streams: &mut [TypedDistinctStream<K>],
    distinct_dict_caches: &mut [DictCodeCache],
    str_interner: &mut BoundedStringInterner,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    let mut tile_hashes = 0usize;
    let num_riders = spec.riders.len();
    let num_distincts = spec.distincts.len();

    // 1. Resolve dense group slots and fold ordinary riders column-by-column
    //    into `WorkerGroupTable` (zero per-row `RiderState` enum dispatch).
    if num_riders > 0 {
        if !slots_prepopulated {
            groups.resolve_slots_batch(
                row_keys,
                row_hashes,
                num_rows,
                row_slots_scratch,
                arena,
                budget,
            )?;
        }
        groups.fold_riders_tile(&spec.riders, cols, row_slots_scratch, num_rows)?;
    } else if num_distincts == 0 {
        for r in 0..num_rows {
            let _ = groups.try_probe_or_insert(row_keys[r], row_hashes[r], arena, budget)?;
        }
    } else if num_distincts > 1 {
        row_any_distinct_scratch.clear();
        row_any_distinct_scratch.resize(num_rows, false);
    }

    // 2. Push non-NULL distinct values into isolated streams; when
    //    `num_riders == 0`, record group presence ONLY for rows whose distinct
    //    values are all NULL.
    let track_single_null_presence = num_riders == 0 && num_distincts == 1;
    let track_multi_null_presence = num_riders == 0 && num_distincts > 1;
    for (d_idx, d_spec) in spec.distincts.iter().enumerate() {
        let col = cols
            .get(d_spec.col_idx)
            .and_then(Option::as_ref)
            .ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "missing distinct column {} in fused distinct tile",
                    d_spec.col_idx
                ))
            })?;
        match &mut streams[d_idx] {
            TypedDistinctStream::I32(stream) => {
                let mut stage = DistinctSwwcStage::from_stream(stream.prepare_stage(budget)?);
                if let Some(vals) = col.as_contiguous_i32_slice(num_rows) {
                    if track_multi_null_presence {
                        row_any_distinct_scratch[..num_rows].fill(true);
                    }
                    let mut prev: Option<(K, u64, i32)> = None;
                    let mut last_pushed: Option<(K, i32)> = None;
                    for (r, &val) in vals.iter().enumerate() {
                        let gk = row_keys[r];
                        let gh = row_hashes[r];
                        if let Some((pk, ph, pv)) = prev
                            && pv == val
                            && ph == gh
                            && gk.eq_key(pk, arena)
                        {
                            continue;
                        }
                        let is_first = prev.is_none();
                        prev = Some((gk, gh, val));
                        let vh = mix_u64(u64::from(val.cast_unsigned()));
                        tile_hashes = tile_hashes.saturating_add(1);
                        if is_first {
                            stage.try_push((gk, gh), (val, vh), arena, stream, budget)?;
                        } else {
                            stage.try_push_skip_last((gk, gh), (val, vh), arena, stream, budget)?;
                        }
                        last_pushed = Some((gk, val));
                    }
                    stage.set_staged_last(last_pushed);
                } else {
                    let mut prev: Option<(K, u64, i32)> = None;
                    for r in 0..num_rows {
                        if let Some(val) = col.extract_i32(r)? {
                            if track_multi_null_presence {
                                row_any_distinct_scratch[r] = true;
                            }
                            let gk = row_keys[r];
                            let gh = row_hashes[r];
                            if let Some((pk, ph, pv)) = prev
                                && pv == val
                                && ph == gh
                                && gk.eq_key(pk, arena)
                            {
                                continue;
                            }
                            prev = Some((gk, gh, val));
                            let vh = mix_u64(u64::from(val.cast_unsigned()));
                            tile_hashes = tile_hashes.saturating_add(1);
                            stage.try_push((gk, gh), (val, vh), arena, stream, budget)?;
                        } else if track_single_null_presence {
                            let _ = groups.try_probe_or_insert(
                                row_keys[r],
                                row_hashes[r],
                                arena,
                                budget,
                            )?;
                        }
                    }
                }
                stage.try_flush(stream, budget)?;
            }
            TypedDistinctStream::I64(stream) => {
                let mut stage = DistinctSwwcStage::from_stream(stream.prepare_stage(budget)?);
                let mut prev: Option<(K, u64, i64)> = None;
                let mut last_pushed: Option<(K, i64)> = None;
                let mut push_pair = |gk: K,
                                     gh: u64,
                                     val: i64,
                                     budget: &mut IngestBudget<'_>|
                 -> DataFusionResult<()> {
                    if let Some((pk, ph, pv)) = prev
                        && pv == val
                        && ph == gh
                        && gk.eq_key(pk, arena)
                    {
                        return Ok(());
                    }
                    let is_first = prev.is_none();
                    prev = Some((gk, gh, val));
                    let vh = mix_u64(val.cast_unsigned());
                    tile_hashes = tile_hashes.saturating_add(1);
                    if is_first {
                        stage.try_push((gk, gh), (val, vh), arena, stream, budget)?;
                    } else {
                        stage.try_push_skip_last((gk, gh), (val, vh), arena, stream, budget)?;
                    }
                    last_pushed = Some((gk, val));
                    Ok(())
                };
                if let Some(vals) = col.as_contiguous_i64_slice(num_rows) {
                    if track_multi_null_presence {
                        row_any_distinct_scratch[..num_rows].fill(true);
                    }
                    for (r, &val) in vals.iter().enumerate() {
                        push_pair(row_keys[r], row_hashes[r], val, budget)?;
                    }
                } else if let Some(vals) = col.as_contiguous_i32_slice(num_rows) {
                    if track_multi_null_presence {
                        row_any_distinct_scratch[..num_rows].fill(true);
                    }
                    for (r, &val) in vals.iter().enumerate() {
                        push_pair(row_keys[r], row_hashes[r], i64::from(val), budget)?;
                    }
                } else {
                    for r in 0..num_rows {
                        if let Some(val) = col.extract_i64(r)? {
                            if track_multi_null_presence {
                                row_any_distinct_scratch[r] = true;
                            }
                            push_pair(row_keys[r], row_hashes[r], val, budget)?;
                        } else if track_single_null_presence {
                            let _ = groups.try_probe_or_insert(
                                row_keys[r],
                                row_hashes[r],
                                arena,
                                budget,
                            )?;
                        }
                    }
                }
                stage.set_staged_last(last_pushed);
                stage.try_flush(stream, budget)?;
            }
            TypedDistinctStream::U64(stream) => {
                let mut stage = DistinctSwwcStage::from_stream(stream.prepare_stage(budget)?);
                let mut prev: Option<(K, u64, u64)> = None;
                let mut last_pushed: Option<(K, u64)> = None;
                let mut push_pair = |gk: K,
                                     gh: u64,
                                     val: u64,
                                     budget: &mut IngestBudget<'_>|
                 -> DataFusionResult<()> {
                    if let Some((pk, ph, pv)) = prev
                        && pv == val
                        && ph == gh
                        && gk.eq_key(pk, arena)
                    {
                        return Ok(());
                    }
                    let is_first = prev.is_none();
                    prev = Some((gk, gh, val));
                    let vh = mix_u64(val);
                    tile_hashes = tile_hashes.saturating_add(1);
                    if is_first {
                        stage.try_push((gk, gh), (val, vh), arena, stream, budget)?;
                    } else {
                        stage.try_push_skip_last((gk, gh), (val, vh), arena, stream, budget)?;
                    }
                    last_pushed = Some((gk, val));
                    Ok(())
                };
                if let Some(vals) = col.as_contiguous_u64_slice(num_rows) {
                    if track_multi_null_presence {
                        row_any_distinct_scratch[..num_rows].fill(true);
                    }
                    for (r, &val) in vals.iter().enumerate() {
                        push_pair(row_keys[r], row_hashes[r], val, budget)?;
                    }
                } else {
                    for r in 0..num_rows {
                        if let Some(val) = col.extract_u64(r)? {
                            if track_multi_null_presence {
                                row_any_distinct_scratch[r] = true;
                            }
                            push_pair(row_keys[r], row_hashes[r], val, budget)?;
                        } else if track_single_null_presence {
                            let _ = groups.try_probe_or_insert(
                                row_keys[r],
                                row_hashes[r],
                                arena,
                                budget,
                            )?;
                        }
                    }
                }
                stage.set_staged_last(last_pushed);
                stage.try_flush(stream, budget)?;
            }
            TypedDistinctStream::Bytes(stream) => {
                let dict_cache = &mut distinct_dict_caches[d_idx];
                ingest_grouped_bytes_distinct(
                    col,
                    num_rows,
                    row_keys,
                    row_hashes,
                    dict_cache,
                    str_interner,
                    arena,
                    hasher,
                    stream,
                    track_single_null_presence.then_some(groups),
                    track_multi_null_presence.then_some(row_any_distinct_scratch.as_mut_slice()),
                    budget,
                )?;
            }
        }
    }

    if track_multi_null_presence {
        for r in 0..num_rows {
            if !row_any_distinct_scratch[r] {
                let _ = groups.try_probe_or_insert(row_keys[r], row_hashes[r], arena, budget)?;
            }
        }
    }
    Ok(tile_hashes)
}
