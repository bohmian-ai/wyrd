use super::{
    Arc, ByteArena, DataFusionError, DataFusionResult, DictMergedGroup, DistinctStreamSet,
    DistinctSwwcStage, DistinctValue, DistinctWorkerStream, FusedDistinctAggregator,
    FusedDistinctSpec, FusedGroupKey, GroupReservations, GroupedScratchKey, IngestBudget,
    MemoryPool, MergeGroupKey, MergedGroup, RiderColSpec, RiderKind, RiderState, TileColumn,
    TileScratch, TrackedReservation, TypedDistinctStream, WorkerGroupTable, WorkerStringCaches,
    mix_u64, update_rider_from_tile_col,
};
#[cfg(test)]
use super::{Cell, DistinctScalar, LocalByteHasher};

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
pub(super) fn convert_int_merged_groups_admitted<K: MergeGroupKey + Into<FusedGroupKey>>(
    int_groups: Vec<MergedGroup<K>>,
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
        .saturating_mul(size_of::<MergedGroup<K>>());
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

/// Pushes a contiguous non-null slice of primitive distinct values into
/// `stream` with consecutive-run dedup, returning the number of value hashes
/// computed.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if staging exceeds `budget`.
#[inline]
fn push_grouped_contiguous_prim<K, Raw, V>(
    stream: &mut DistinctWorkerStream<K, V>,
    vals: &[Raw],
    scratch: &mut TileScratch,
    conv_and_hash: (impl Fn(Raw) -> V, impl Fn(V) -> u64),
    arena: &ByteArena,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize>
where
    K: GroupedScratchKey,
    Raw: Copy,
    V: DistinctValue + Eq,
{
    let (conv, hash_val) = conv_and_hash;
    let (row_keys, row_hashes, any_distinct) = K::scratch_lanes(scratch);
    if !any_distinct.is_empty() {
        any_distinct.fill(true);
    }
    let mut stage = DistinctSwwcStage::from_stream(stream.prepare_stage(budget)?);
    let mut prev: Option<(K, u64, V)> = None;
    let mut last_pushed: Option<(K, V)> = None;
    let mut tile_hashes = 0usize;
    for (r, &raw) in vals.iter().enumerate() {
        let gk = row_keys[r];
        let gh = row_hashes[r];
        let val = conv(raw);
        if let Some((pk, ph, pv)) = prev
            && pv == val
            && ph == gh
            && gk.eq_key(pk, arena)
        {
            stream.consecutive_hits = stream.consecutive_hits.saturating_add(1);
            continue;
        }
        let is_first = prev.is_none();
        prev = Some((gk, gh, val));
        let vh = hash_val(val);
        tile_hashes = tile_hashes.saturating_add(1);
        if is_first {
            stage.try_push((gk, gh), (val, vh), arena, stream, budget)?;
        } else {
            stage.try_push_skip_last((gk, gh), (val, vh), arena, stream, budget)?;
        }
        last_pushed = Some((gk, val));
    }
    stage.set_staged_last(last_pushed);
    stage.try_flush(stream, budget)?;
    Ok(tile_hashes)
}

/// Pushes a nullable primitive distinct column into `stream` row by row,
/// recording group presence for SQL `NULL` distinct values when needed.
///
/// # Errors
///
/// Returns [`DataFusionError`] on extraction failure or OOM.
#[inline]
fn push_grouped_nullable_prim<K, V>(
    stream: &mut DistinctWorkerStream<K, V>,
    scratch: &mut TileScratch,
    extract_and_hash: (
        impl Fn(usize) -> DataFusionResult<Option<V>>,
        impl Fn(V) -> u64,
    ),
    mut null_groups: Option<&mut WorkerGroupTable<K>>,
    arena: &ByteArena,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize>
where
    K: GroupedScratchKey,
    V: DistinctValue + Eq,
{
    let (extract, hash_val) = extract_and_hash;
    let (row_keys, row_hashes, any_distinct) = K::scratch_lanes(scratch);
    let num_rows = row_hashes.len();
    let has_multi_mask = !any_distinct.is_empty();
    let mut stage = DistinctSwwcStage::from_stream(stream.prepare_stage(budget)?);
    let mut prev: Option<(K, u64, V)> = None;
    let mut last_pushed: Option<(K, V)> = None;
    let mut tile_hashes = 0usize;
    for r in 0..num_rows {
        if let Some(val) = extract(r)? {
            if has_multi_mask {
                any_distinct[r] = true;
            }
            let gk = row_keys[r];
            let gh = row_hashes[r];
            if let Some((pk, ph, pv)) = prev
                && pv == val
                && ph == gh
                && gk.eq_key(pk, arena)
            {
                stream.consecutive_hits = stream.consecutive_hits.saturating_add(1);
                continue;
            }
            let is_first = prev.is_none();
            prev = Some((gk, gh, val));
            let vh = hash_val(val);
            tile_hashes = tile_hashes.saturating_add(1);
            if is_first {
                stage.try_push((gk, gh), (val, vh), arena, stream, budget)?;
            } else {
                stage.try_push_skip_last((gk, gh), (val, vh), arena, stream, budget)?;
            }
            last_pushed = Some((gk, val));
        } else if let Some(groups) = null_groups.as_deref_mut() {
            let _ = groups.try_probe_or_insert(row_keys[r], row_hashes[r], arena, budget)?;
        }
    }
    stage.set_staged_last(last_pushed);
    stage.try_flush(stream, budget)?;
    Ok(tile_hashes)
}

/// Resolves group slots and folds ordinary riders (or prepares null-presence
/// tracking when `spec.riders.is_empty()`).
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM or rider folding failure.
fn prepare_grouped_riders<K: GroupedScratchKey>(
    spec: &FusedDistinctSpec,
    cols: &[Option<TileColumn<'_>>],
    scratch: &mut TileScratch,
    slots_prepopulated: bool,
    groups: &mut WorkerGroupTable<K>,
    arena: &ByteArena,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<()> {
    let num_rows = scratch.hashes.len();
    let num_riders = spec.riders.len();
    let num_distincts = spec.distincts.len();
    if num_riders > 0 {
        if !slots_prepopulated {
            let (row_keys, row_hashes, row_slots) = K::scratch_slot_lanes(scratch);
            groups.resolve_slots_batch(row_keys, row_hashes, num_rows, row_slots, arena, budget)?;
        }
        groups.fold_riders_tile(&spec.riders, cols, &scratch.slots, num_rows)?;
        scratch.any_distinct.clear();
    } else if num_distincts == 0 {
        let row_keys = K::scratch_keys(scratch);
        for (&row_key, &row_hash) in row_keys[..num_rows].iter().zip(&scratch.hashes[..num_rows]) {
            let _ = groups.try_probe_or_insert(row_key, row_hash, arena, budget)?;
        }
        scratch.any_distinct.clear();
    } else if num_distincts > 1 {
        scratch.any_distinct.clear();
        scratch.any_distinct.resize(num_rows, false);
    } else {
        scratch.any_distinct.clear();
    }
    Ok(())
}

/// Ingests one grouped distinct column `d_idx` into `stream`, returning the
/// number of value hashes computed.
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM, missing column, or unsupported type.
fn ingest_one_grouped_stream<K: GroupedScratchKey>(
    stream: &mut TypedDistinctStream<K>,
    col_and_idx: (&TileColumn<'_>, usize),
    caches: &mut WorkerStringCaches,
    scratch: &mut TileScratch,
    null_groups: Option<&mut WorkerGroupTable<K>>,
    arena: &mut ByteArena,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    let (col, d_idx) = col_and_idx;
    let num_rows = scratch.hashes.len();
    match stream {
        TypedDistinctStream::I32(stream) => {
            let hash_i32 = |v: i32| mix_u64(u64::from(v.cast_unsigned()));
            if let Some(vals) = col.as_contiguous_i32_slice(num_rows) {
                push_grouped_contiguous_prim(
                    stream,
                    vals,
                    scratch,
                    (|v| v, hash_i32),
                    arena,
                    budget,
                )
            } else {
                push_grouped_nullable_prim(
                    stream,
                    scratch,
                    (|r| col.extract_i32(r), hash_i32),
                    null_groups,
                    arena,
                    budget,
                )
            }
        }
        TypedDistinctStream::I64(stream) => {
            let hash_i64 = |v: i64| mix_u64(v.cast_unsigned());
            if let Some(vals) = col.as_contiguous_i64_slice(num_rows) {
                push_grouped_contiguous_prim(
                    stream,
                    vals,
                    scratch,
                    (|v| v, hash_i64),
                    arena,
                    budget,
                )
            } else if let Some(vals) = col.as_contiguous_i32_slice(num_rows) {
                push_grouped_contiguous_prim(
                    stream,
                    vals,
                    scratch,
                    (i64::from, hash_i64),
                    arena,
                    budget,
                )
            } else {
                push_grouped_nullable_prim(
                    stream,
                    scratch,
                    (|r| col.extract_i64(r), hash_i64),
                    null_groups,
                    arena,
                    budget,
                )
            }
        }
        TypedDistinctStream::U64(stream) => {
            if let Some(vals) = col.as_contiguous_u64_slice(num_rows) {
                push_grouped_contiguous_prim(stream, vals, scratch, (|v| v, mix_u64), arena, budget)
            } else {
                push_grouped_nullable_prim(
                    stream,
                    scratch,
                    (|r| col.extract_u64(r), mix_u64),
                    null_groups,
                    arena,
                    budget,
                )
            }
        }
        TypedDistinctStream::Bytes(stream) => {
            let mut interner = caches.bytes_interner(d_idx);
            stream.ingest_grouped_bytes(col, &mut interner, scratch, null_groups, arena, budget)?;
            Ok(0)
        }
    }
}

/// Runs grouped rider folding and per-distinct streaming for any
/// [`GroupedScratchKey`] specialization.
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM, missing column, or unsupported type.
fn ingest_grouped_streams_for_key<K: GroupedScratchKey>(
    spec: &FusedDistinctSpec,
    cols: &[Option<TileColumn<'_>>],
    slots_prepopulated: bool,
    target: (&mut WorkerGroupTable<K>, &mut [TypedDistinctStream<K>]),
    state: (&mut WorkerStringCaches, &mut TileScratch),
    arena: &mut ByteArena,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    let (groups, streams) = target;
    let (caches, scratch) = state;
    prepare_grouped_riders(
        spec,
        cols,
        scratch,
        slots_prepopulated,
        groups,
        arena,
        budget,
    )?;
    let track_single_null = spec.riders.is_empty() && spec.distincts.len() == 1;
    let mut tile_hashes = 0usize;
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
        let added = ingest_one_grouped_stream(
            &mut streams[d_idx],
            (col, d_idx),
            caches,
            scratch,
            track_single_null.then_some(&mut *groups),
            arena,
            budget,
        )?;
        tile_hashes = tile_hashes.saturating_add(added);
    }
    if !scratch.any_distinct.is_empty() {
        let row_keys = K::scratch_keys(scratch);
        for (r, &had_distinct) in scratch.any_distinct.iter().enumerate() {
            if !had_distinct {
                let _ =
                    groups.try_probe_or_insert(row_keys[r], scratch.hashes[r], arena, budget)?;
            }
        }
    }
    Ok(tile_hashes)
}

impl FusedDistinctAggregator {
    /// Ingests `num_rows` of a grouped tile for already-extracted group keys
    /// and hashes in [`Self::scratch`], folding riders column-by-column without
    /// per-row [`RiderState`] dispatch and streaming non-null distinct values
    /// through specialized primitive loops and [`LocalDedupFront`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on OOM, missing column, or unsupported type.
    pub(super) fn ingest_grouped_tile_for_keys(
        &mut self,
        cols: &[Option<TileColumn<'_>>],
        _num_rows: usize,
        slots_prepopulated: bool,
        accounted: &mut usize,
    ) -> DataFusionResult<usize> {
        let mut budget = IngestBudget::new(&mut self.ingest_reservation, *accounted);
        let tile_hashes = match &mut self.stream_set {
            DistinctStreamSet::GroupedInt32 { groups, streams } => ingest_grouped_streams_for_key(
                &self.spec,
                cols,
                slots_prepopulated,
                (groups, streams),
                (&mut self.caches, &mut self.scratch),
                &mut self.arena,
                &mut budget,
            )?,
            DistinctStreamSet::GroupedInt64 { groups, streams } => ingest_grouped_streams_for_key(
                &self.spec,
                cols,
                slots_prepopulated,
                (groups, streams),
                (&mut self.caches, &mut self.scratch),
                &mut self.arena,
                &mut budget,
            )?,
            DistinctStreamSet::Grouped { groups, streams } => ingest_grouped_streams_for_key(
                &self.spec,
                cols,
                slots_prepopulated,
                (groups, streams),
                (&mut self.caches, &mut self.scratch),
                &mut self.arena,
                &mut budget,
            )?,
            _ => {
                return Err(DataFusionError::Internal(
                    "ingest_grouped_tile_for_keys requires Grouped or GroupedInt64 stream set"
                        .to_owned(),
                ));
            }
        };
        *accounted = budget.accounted;
        Ok(tile_hashes)
    }
}
