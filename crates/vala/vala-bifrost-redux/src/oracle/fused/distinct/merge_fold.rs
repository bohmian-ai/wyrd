#[cfg(test)]
use super::{
    AtomicUsize, OWNER_TABLE_GROWTH_EVENTS, Ordering, SPARSE_SLOT_DELTA_MERGED_ENTRIES,
    combine_pair_hash,
};
use super::{
    ByteArena, CancellationToken, DataFusionError, DataFusionResult, DedupContext,
    DistinctDedupScratch, DistinctOwnerFilter, DistinctPair, DistinctScalar, DistinctValue,
    FlatTagTable, LocalByteHasher, LocalGroupCounts, MergeGroupKey, MergeTable, Mutex,
    OwnerFoldConfig, PairScratch, PairSource, PartitionMergeContext, SubSplitFilter,
    TrackedReservation, flat_tag_table_next_growth_peak, fold_owner_region_subsplit_ctrl,
    join_owner_producer, release_blocks, run_parallel_owner_region_dedup, table_hash,
    vec_realloc_peak_bytes_for,
};

/// Worker-local grouped value accumulator used by empty-table parallel
/// `Partial` folding so interleaved survivors (`A:v1, B:v1, A:v2`) are grouped
/// per key before transferring into [`MergeTable`] (inserting each group once
/// with 0 post-dedup re-probes).
pub(super) struct LocalGroupValues<K: MergeGroupKey> {
    /// Open-addressed table mapping `(hash, key)` to dense slot index.
    table: FlatTagTable<u32>,
    /// Unique group keys owned by this worker.
    pub(super) keys: Vec<K>,
    /// Precomputed 64-bit group hashes parallel to `keys`.
    hashes: Vec<u64>,
    /// Deduplicated scalar lists parallel to `keys`.
    pub(super) values: Vec<Vec<DistinctScalar>>,
    /// Incremental heap bytes for inner `values` vectors and scalar payloads.
    inner_bytes: usize,
    /// One-slot MRU cache `(key, slot)` for consecutive survivors of one group.
    last: Option<(K, usize)>,
}

impl<K: MergeGroupKey> LocalGroupValues<K> {
    /// Creates an empty [`LocalGroupValues`].
    pub(super) fn new() -> Self {
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            hashes: Vec::new(),
            values: Vec::new(),
            inner_bytes: 0,
            last: None,
        }
    }

    /// Estimates heap bytes currently retained by this accumulator.
    #[inline]
    pub(super) fn allocated_bytes(&self) -> usize {
        self.table
            .allocation_size()
            .saturating_add(self.keys.capacity().saturating_mul(size_of::<K>()))
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(
                self.values
                    .capacity()
                    .saturating_mul(size_of::<Vec<DistinctScalar>>()),
            )
            .saturating_add(self.inner_bytes)
    }

    /// Appends one deduplicated `(key, scalar)` into its worker-local group
    /// bucket, pre-admitting table, vector, and scalar payload growth via
    /// `tracked` before mutating state.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in one worker exceeds `u32::MAX`.
    #[expect(
        clippy::too_many_arguments,
        reason = "worker-local partial group-value append passing key, payload size, builder, arena, hasher, reservation, and base bytes"
    )]
    pub(super) fn try_add_value(
        &mut self,
        key: K,
        payload_bytes: usize,
        build_scalar: impl FnOnce() -> DistinctScalar,
        arena: &ByteArena,
        hasher: &LocalByteHasher,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        let slot = if let Some((lk, lslot)) = self.last
            && lk.eq_key(key, arena)
        {
            lslot
        } else {
            let h = key.hash_key(arena, hasher);
            let th = table_hash(h);
            let table_peak = flat_tag_table_next_growth_peak(&self.table);
            let vec_peak = vec_realloc_peak_bytes_for(&self.keys, 1)
                .saturating_add(vec_realloc_peak_bytes_for(&self.hashes, 1))
                .saturating_add(vec_realloc_peak_bytes_for(&self.values, 1));
            let total_peak = table_peak.saturating_add(vec_peak);
            let resolved = 'find: {
                if total_peak > 0 {
                    let keys_ref: &[K] = &self.keys;
                    let hashes_ref: &[u64] = &self.hashes;
                    if let Some(&existing) = self.table.find(th, |&s| {
                        let si = s as usize;
                        hashes_ref[si] == h && keys_ref[si].eq_key(key, arena)
                    }) {
                        break 'find existing as usize;
                    }
                    tracked.try_grow_to(
                        base_bytes
                            .saturating_add(self.allocated_bytes())
                            .saturating_add(total_peak),
                    )?;
                }
                let next_idx = u32::try_from(self.keys.len()).expect("local group fits in u32");
                let keys_ref: &[K] = &self.keys;
                let hashes_ref: &[u64] = &self.hashes;
                let (&mut idx, inserted) = self.table.get_or_insert_with(
                    th,
                    |&s| {
                        let si = s as usize;
                        hashes_ref[si] == h && keys_ref[si].eq_key(key, arena)
                    },
                    |&s| table_hash(hashes_ref[s as usize]),
                    || next_idx,
                );
                if inserted {
                    self.keys.push(key);
                    self.hashes.push(h);
                    self.values.push(Vec::new());
                    if total_peak > 0 {
                        tracked.sync_exact(base_bytes.saturating_add(self.allocated_bytes()))?;
                    }
                }
                idx as usize
            };
            self.last = Some((key, resolved));
            resolved
        };
        let cur_alloc = self.allocated_bytes();
        let dst = &mut self.values[slot];
        let cap_before = dst.capacity();
        let inner_peak = vec_realloc_peak_bytes_for(dst, 1);
        let need = inner_peak.saturating_add(payload_bytes);
        if need > 0 {
            tracked.try_grow_to(base_bytes.saturating_add(cur_alloc).saturating_add(need))?;
        }
        let scalar = build_scalar();
        dst.push(scalar);
        let cap_delta = dst.capacity().saturating_sub(cap_before);
        self.inner_bytes = self
            .inner_bytes
            .saturating_add(cap_delta.saturating_mul(size_of::<DistinctScalar>()))
            .saturating_add(payload_bytes);
        if inner_peak > 0 && cap_before > 0 {
            tracked.sync_exact(base_bytes.saturating_add(self.allocated_bytes()))?;
        }
        Ok(())
    }
}

/// Folds a fitting partition directly into group state. On exhaustion,
/// parallel owners use disjoint group prefixes and resolve existing rider slots.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
pub(super) fn fold_partition_into_merge_table<K: MergeGroupKey, V: DistinctValue>(
    chunks: DistinctPairBuckets<K, V>,
    distinct_idx: usize,
    table: &mut MergeTable<K>,
    ctx: &PartitionMergeContext<'_>,
    (table_tracked, base_bytes): (&mut TrackedReservation, usize),
    scratch: &mut PairScratch<DistinctDedupScratch<K, V>>,
    #[cfg(test)] (parallel_threshold, workers_probe): (usize, Option<&AtomicUsize>),
) -> DataFusionResult<()> {
    let arena = ctx.arena;
    let hasher = ctx.hasher;
    let memory_pool = ctx.memory_pool;
    let ingest_res = ctx.ingest_res;
    let max_dedup_threads = ctx.max_dedup_threads;
    let cancel = ctx.cancel;
    let collect_values = ctx.mode.is_partial();

    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let total_pairs: usize = chunks.iter().map(Vec::len).sum();
    if total_pairs == 0 {
        return Ok(());
    }

    #[cfg(test)]
    let max_dedup_threads = if total_pairs < parallel_threshold {
        1
    } else {
        max_dedup_threads
    };
    let dedup_ctx = DedupContext {
        arena,
        hasher,
        memory_pool,
        ingest_res,
        max_dedup_threads,
        cancel,
        partition_plan: ctx.partition_plan,
        owner_share: ctx.owner_share,
        phase_grant: ctx.phase_grant,
        #[cfg(test)]
        workers_probe,
    };
    let result = scratch.partition_fold(
        &dedup_ctx,
        &chunks,
        total_pairs,
        collect_values,
        |pairs, _, _| {
            for &entry in pairs {
                if collect_values {
                    table.try_fold_distinct_value(
                        entry.key,
                        distinct_idx,
                        entry.val,
                        ctx.rider_kinds,
                        arena,
                        hasher,
                        table_tracked,
                        base_bytes,
                    )?;
                } else {
                    table.try_fold_distinct_one(
                        entry.key,
                        distinct_idx,
                        ctx.rider_kinds,
                        arena,
                        hasher,
                        table_tracked,
                        base_bytes,
                    )?;
                }
            }
            Ok(0)
        },
    );
    let mut fold_cfg = match result {
        Ok(Some(cfg)) => cfg,
        other => {
            release_blocks(chunks, ingest_res);
            return other.map(|_| ());
        }
    };
    // Keep each group's updates on one owner even when riders already
    // populated the table. A hot group can still refine by pair hash.
    fold_cfg.filter_by_group_hash = true;
    if collect_values {
        if table.is_empty() {
            // Empty `MergeTable` (no riders): root splits filter by group
            // hash so every group belongs to strictly ONE worker with zero
            // destination-bucket copies and per-leaf emission into `table`.
            let shared_table = Mutex::new((&mut *table, &mut *table_tracked));
            run_parallel_owner_region_dedup(
                &chunks,
                &fold_cfg,
                &dedup_ctx,
                LocalGroupValues::<K>::new,
                |acc, k, v, tr, base_plus_dedup| {
                    let payload = v.scalar_extra_heap_bytes(arena);
                    acc.try_add_value(
                        k,
                        payload,
                        || v.to_scalar(arena),
                        arena,
                        hasher,
                        tr,
                        base_plus_dedup,
                    )?;
                    Ok(acc.allocated_bytes())
                },
                |local_vals, w_tracked| {
                    let mut guard = shared_table.lock().map_err(|_| {
                        DataFusionError::Execution("merge table lock poisoned".to_owned())
                    })?;
                    let (tbl, tbl_tracked) = &mut *guard;
                    for (k, scalars) in local_vals.keys.into_iter().zip(local_vals.values) {
                        let h = k.hash_key(arena, hasher);
                        let (slot, inserted) = tbl.try_probe_or_insert(
                            k,
                            h,
                            ctx.rider_kinds,
                            arena,
                            hasher,
                            tbl_tracked,
                            base_bytes,
                        )?;
                        #[cfg(test)]
                        tbl.record_post_dedup_probe(inserted);
                        #[cfg(not(test))]
                        let _ = inserted;
                        for scalar in scalars {
                            let payload = scalar.extra_heap_bytes();
                            tbl.try_add_distinct_value(
                                slot,
                                distinct_idx,
                                (payload, || scalar),
                                tbl_tracked,
                                base_bytes,
                            )?;
                            if payload > 0 {
                                w_tracked.shrink_up_to(payload);
                            }
                        }
                    }
                    Ok(())
                },
            )?;
        } else {
            // Rider-populated `Partial` mode: stream each bounded leaf
            // directly into `MergeTable` (resolving existing rider slots via
            // `find_slot` with 0 post-dedup re-probes and dropping each leaf
            // immediately without accumulating across leaves).
            let shared_table = Mutex::new((&mut *table, &mut *table_tracked));
            run_parallel_owner_region_dedup(
                &chunks,
                &fold_cfg,
                &dedup_ctx,
                LocalGroupValues::<K>::new,
                |acc, k, v, tr, base_plus_dedup| {
                    let payload = v.scalar_extra_heap_bytes(arena);
                    acc.try_add_value(
                        k,
                        payload,
                        || v.to_scalar(arena),
                        arena,
                        hasher,
                        tr,
                        base_plus_dedup,
                    )?;
                    Ok(acc.allocated_bytes())
                },
                |local_vals, w_tracked| {
                    let mut guard = shared_table.lock().map_err(|_| {
                        DataFusionError::Execution("merge table lock poisoned".to_owned())
                    })?;
                    let (tbl, tbl_tracked) = &mut *guard;
                    for (k, scalars) in local_vals.keys.into_iter().zip(local_vals.values) {
                        let slot = if let Some(existing) = tbl.find_slot(k, arena, hasher) {
                            existing
                        } else {
                            let h = k.hash_key(arena, hasher);
                            let (slot, inserted) = tbl.try_probe_or_insert(
                                k,
                                h,
                                ctx.rider_kinds,
                                arena,
                                hasher,
                                tbl_tracked,
                                base_bytes,
                            )?;
                            #[cfg(test)]
                            tbl.record_post_dedup_probe(inserted);
                            #[cfg(not(test))]
                            let _ = inserted;
                            slot
                        };
                        for scalar in scalars {
                            let payload = scalar.extra_heap_bytes();
                            tbl.try_add_distinct_value(
                                slot,
                                distinct_idx,
                                (payload, || scalar),
                                tbl_tracked,
                                base_bytes,
                            )?;
                            if payload > 0 {
                                w_tracked.shrink_up_to(payload);
                            }
                        }
                    }
                    Ok(())
                },
            )?;
        }
    } else if !table.is_empty() {
        // Rider-populated `MergeTable`: stream each bounded leaf directly
        // into `MergeTable` (resolving existing rider slots via `find_slot`
        // with 0 post-dedup re-probes and dropping each leaf immediately).
        let shared_table = Mutex::new((&mut *table, &mut *table_tracked));
        run_parallel_owner_region_dedup(
            &chunks,
            &fold_cfg,
            &dedup_ctx,
            LocalGroupCounts::<K>::new,
            |acc, k, _v, tr, base_plus_dedup| {
                acc.try_add_one(k, arena, hasher, tr, base_plus_dedup)?;
                Ok(acc.allocated_bytes())
            },
            |local_counts, _w_tracked| {
                let mut guard = shared_table.lock().map_err(|_| {
                    DataFusionError::Execution("merge table lock poisoned".to_owned())
                })?;
                let (tbl, tbl_tracked) = &mut *guard;
                #[cfg(test)]
                let mut merged_sparse_entries = 0usize;
                local_counts.emit_into(cancel, |group_key, delta| {
                    if let Some(slot) = tbl.find_slot(group_key, arena, hasher) {
                        tbl.add_distinct_count(slot, distinct_idx, delta);
                        #[cfg(test)]
                        {
                            merged_sparse_entries += 1;
                        }
                        return Ok(());
                    }
                    let h = group_key.hash_key(arena, hasher);
                    let (slot, inserted) = tbl.try_probe_or_insert(
                        group_key,
                        h,
                        ctx.rider_kinds,
                        arena,
                        hasher,
                        tbl_tracked,
                        base_bytes,
                    )?;
                    #[cfg(test)]
                    tbl.record_post_dedup_probe(inserted);
                    #[cfg(not(test))]
                    let _ = inserted;
                    tbl.add_distinct_count(slot, distinct_idx, delta);
                    Ok(())
                })?;
                #[cfg(test)]
                SPARSE_SLOT_DELTA_MERGED_ENTRIES
                    .fetch_add(merged_sparse_entries, Ordering::Relaxed);
                Ok(())
            },
        )?;
    } else {
        // Empty `MergeTable` (no riders): root splits filter by group hash
        // so every group belongs to strictly ONE worker thread and inserts
        // into `MergeTable` per leaf (`inserted == true`, 0 re-probes).
        let shared_table = Mutex::new((&mut *table, &mut *table_tracked));
        run_parallel_owner_region_dedup(
            &chunks,
            &fold_cfg,
            &dedup_ctx,
            LocalGroupCounts::<K>::new,
            |acc, k, _v, tr, base_plus_dedup| {
                acc.try_add_one(k, arena, hasher, tr, base_plus_dedup)?;
                Ok(acc.allocated_bytes())
            },
            |local_counts, _w_tracked| {
                let mut guard = shared_table.lock().map_err(|_| {
                    DataFusionError::Execution("merge table lock poisoned".to_owned())
                })?;
                let (tbl, tbl_tracked) = &mut *guard;
                local_counts.emit_into(cancel, |group_key, delta| {
                    let h = group_key.hash_key(arena, hasher);
                    let (slot, inserted) = tbl.try_probe_or_insert(
                        group_key,
                        h,
                        ctx.rider_kinds,
                        arena,
                        hasher,
                        tbl_tracked,
                        base_bytes,
                    )?;
                    #[cfg(test)]
                    tbl.record_post_dedup_probe(inserted);
                    #[cfg(not(test))]
                    let _ = inserted;
                    tbl.add_distinct_count(slot, distinct_idx, delta);
                    Ok(())
                })
            },
        )?;
    }
    release_blocks(chunks, ingest_res);
    Ok(())
}

/// Deduplicates partition chunks and emits batched per-group unique counts.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
pub(super) fn dedup_partition_counts<K: MergeGroupKey, V: DistinctValue>(
    chunks: DistinctPairBuckets<K, V>,
    ctx: &DedupContext<'_>,
    scratch: &mut PairScratch<DistinctDedupScratch<K, V>>,
    mut on_unique_count: impl FnMut(K, u64) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    let arena = ctx.arena;
    let hasher = ctx.hasher;
    let ingest_res = ctx.ingest_res;
    let cancel = ctx.cancel;
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let total_pairs: usize = chunks.iter().map(Vec::len).sum();
    if total_pairs == 0 {
        return Ok(());
    }

    let result = scratch.partition_fold(
        ctx,
        &chunks,
        total_pairs,
        false,
        |pairs, tr, dedup_bytes| {
            let mut leaf_counts = LocalGroupCounts::new();
            for &entry in pairs {
                leaf_counts.try_add_one(entry.key, arena, hasher, tr, dedup_bytes)?;
            }
            leaf_counts.emit_into(cancel, &mut on_unique_count)?;
            tr.sync_exact(dedup_bytes)?;
            Ok(0)
        },
    );
    let fold_cfg = match result {
        Ok(Some(cfg)) => cfg,
        other => {
            release_blocks(chunks, ingest_res);
            return other.map(|_| ());
        }
    };
    let (tx, rx) = std::sync::mpsc::sync_channel::<(LocalGroupCounts<K>, TrackedReservation)>(0);
    let scope_res = std::thread::scope(|s| {
        let producer = s.spawn(|| {
            let res = run_parallel_owner_region_dedup(
                &chunks,
                &fold_cfg,
                ctx,
                LocalGroupCounts::<K>::new,
                |acc, k, _v, tr, base_plus_dedup| {
                    acc.try_add_one(k, arena, hasher, tr, base_plus_dedup)?;
                    Ok(acc.allocated_bytes())
                },
                |mut local_counts, w_tracked| {
                    let mut leaf_res = w_tracked.split(local_counts.allocated_bytes());
                    local_counts.release_caches();
                    leaf_res.sync_exact(local_counts.allocated_bytes())?;
                    tx.send((local_counts, leaf_res)).map_err(|_| {
                        DataFusionError::Execution("count emit channel closed".to_owned())
                    })
                },
            );
            drop(tx);
            res
        });
        let mut emit_err: Option<DataFusionError> = None;
        for (local_counts, _leaf_res) in rx {
            if emit_err.is_some() {
                drop(local_counts);
            } else if let Err(err) = local_counts.emit_into(cancel, &mut on_unique_count) {
                emit_err = Some(err);
            }
        }
        join_owner_producer(producer, emit_err)
    });
    release_blocks(chunks, ingest_res);
    scope_res
}

/// Pre-admits full `old + next` `Vec<T>` reallocation overlap peak plus
/// `extra_bytes` against `res` BEFORE constructing and pushing `build()`, then
/// settles `res` back to exact post-reallocation retained bytes.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `res` cannot admit the
/// upcoming push before `build()` allocates or `vec` grows.
#[inline]
pub(in crate::oracle::fused) fn push_admitted_vec_with<T>(
    vec: &mut Vec<T>,
    extra_bytes: usize,
    tracked_bytes: &mut usize,
    base_bytes: usize,
    res: &mut TrackedReservation,
    build: impl FnOnce() -> T,
) -> DataFusionResult<()> {
    let cap_before = vec.capacity();
    let realloc_peak = vec_realloc_peak_bytes_for(vec, 1);
    let est_bytes = (*tracked_bytes)
        .saturating_add(realloc_peak)
        .saturating_add(extra_bytes);
    res.try_grow_to(base_bytes.saturating_add(est_bytes))?;
    let item = build();
    vec.push(item);
    let cap_growth = vec.capacity().saturating_sub(cap_before);
    *tracked_bytes = (*tracked_bytes)
        .saturating_add(cap_growth.saturating_mul(size_of::<T>()))
        .saturating_add(extra_bytes);
    if realloc_peak > 0 {
        res.sync_exact(base_bytes.saturating_add(*tracked_bytes))?;
    }
    Ok(())
}

/// Deduplicates partition chunks and emits each unique `(group_key, scalar)`
/// pair for `Partial` state construction using the same partition fit as counts.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
pub(super) fn dedup_partition_values<K: MergeGroupKey, V: DistinctValue>(
    chunks: DistinctPairBuckets<K, V>,
    ctx: &DedupContext<'_>,
    scratch: &mut PairScratch<DistinctDedupScratch<K, V>>,
    mut on_unique_value: impl FnMut(K, DistinctScalar) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    let arena = ctx.arena;
    let ingest_res = ctx.ingest_res;
    let cancel = ctx.cancel;
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let total_pairs: usize = chunks.iter().map(Vec::len).sum();
    if total_pairs == 0 {
        return Ok(());
    }

    let result =
        scratch.partition_fold(ctx, &chunks, total_pairs, true, |pairs, tr, dedup_bytes| {
            for (i, &entry) in pairs.iter().enumerate() {
                if i.is_multiple_of(1_024) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let payload = entry.val.scalar_extra_heap_bytes(arena);
                if payload > 0 {
                    tr.try_grow_to(dedup_bytes.saturating_add(payload))?;
                }
                let result = on_unique_value(entry.key, entry.val.to_scalar(arena));
                if payload > 0 {
                    tr.shrink_up_to(payload);
                }
                result?;
            }
            Ok(0)
        });
    let fold_cfg = match result {
        Ok(Some(cfg)) => cfg,
        other => {
            release_blocks(chunks, ingest_res);
            return other.map(|_| ());
        }
    };
    let (tx, rx) =
        std::sync::mpsc::sync_channel::<(Vec<(K, DistinctScalar)>, TrackedReservation)>(0);
    let scope_res = std::thread::scope(|s| {
        let producer = s.spawn(|| {
            let res = run_parallel_owner_region_dedup(
                &chunks,
                &fold_cfg,
                ctx,
                || (Vec::<(K, DistinctScalar)>::new(), 0usize),
                |acc, k, v, tr, base_plus_dedup| {
                    let payload = v.scalar_extra_heap_bytes(arena);
                    push_admitted_vec_with(
                        &mut acc.0,
                        payload,
                        &mut acc.1,
                        base_plus_dedup,
                        tr,
                        || (k, v.to_scalar(arena)),
                    )?;
                    Ok(acc.1)
                },
                |(vals, bytes), w_tracked| {
                    let leaf_res = w_tracked.split(bytes);
                    tx.send((vals, leaf_res)).map_err(|_| {
                        DataFusionError::Execution("value emit channel closed".to_owned())
                    })
                },
            );
            drop(tx);
            res
        });
        let mut emit_err: Option<DataFusionError> = None;
        for (vals, mut leaf_res) in rx {
            if emit_err.is_some() {
                drop(vals);
            } else {
                for (i, (k, scalar)) in vals.into_iter().enumerate() {
                    if i.is_multiple_of(1_024)
                        && cancel.is_some_and(CancellationToken::is_cancelled)
                    {
                        emit_err = Some(DataFusionError::Execution("query cancelled".to_owned()));
                        break;
                    }
                    let payload = scalar.extra_heap_bytes();
                    if let Err(err) = on_unique_value(k, scalar) {
                        emit_err = Some(err);
                        break;
                    }
                    if payload > 0 {
                        leaf_res.shrink_up_to(payload);
                    }
                }
            }
        }
        join_owner_producer(producer, emit_err)
    });
    release_blocks(chunks, ingest_res);
    scope_res
}

/// Computes the combined 64-bit hash of `(group_key, distinct_val)`.
#[cfg(test)]
#[inline]
pub(super) fn pair_hash<K: MergeGroupKey, V: DistinctValue>(
    k: K,
    v: V,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
) -> u64 {
    let kh = k.hash_key(arena, hasher);
    let vh = v.hash_val(arena, hasher);
    combine_pair_hash(kh, vh)
}

/// Radix-scattered distinct [`DistinctPair<K, V>`] buckets.
pub(super) type DistinctPairBuckets<K, V> = Vec<Vec<DistinctPair<K, V>>>;

/// Folds typed `(group_key, val)` source chunks matching `group_filter`
/// directly into `table` without exceeding `max_groups`, using bounded source-run owner folding
/// with zero physical pair scatter.
///
/// Returns `Ok(true)` if all matching pairs were folded, or `Ok(false)` if a
/// new distinct group key would exceed `max_groups`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if bounded dedup or table
/// memory exceeds `ctx.memory_pool` / `ctx.phase_grant`, or
/// [`DataFusionError::Execution`] on cancellation.
pub(super) fn fold_filtered_pairs_into_merge_table<K: MergeGroupKey, V: DistinctValue>(
    chunks: PairSource<'_, K, V>,
    distinct_idx: usize,
    (group_filter, max_groups): (SubSplitFilter, usize),
    table: &mut MergeTable<K>,
    ctx: &PartitionMergeContext<'_>,
    (table_tracked, base_bytes): (&mut TrackedReservation, usize),
    scratch: &mut PairScratch<DistinctDedupScratch<K, V>>,
) -> DataFusionResult<bool> {
    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    if chunks.compact.is_none() && chunks.native.iter().all(Vec::is_empty) {
        return Ok(true);
    }

    let collect_values = ctx.mode.is_partial();
    let dedup_budget = scratch.budget;
    let (dedup, dedup_tracked) =
        scratch.typed(ctx.mode.is_partial(), ctx.memory_pool, ctx.phase_grant)?;
    #[cfg(test)]
    let alloc_after_init = dedup.allocated_bytes();
    let fold_cfg = OwnerFoldConfig {
        arena: ctx.arena,
        hasher: ctx.hasher,
        cancel: ctx.cancel,
        max_pair_slots: dedup.seen.capacity(),
        filter_by_group_hash: false,
        partial_region_bytes: collect_values.then_some(dedup_budget),
    };
    let filter = if group_filter.bits > 0 {
        DistinctOwnerFilter::with_group_and_root_pair(
            group_filter,
            ctx.partition_plan.radix_shift(),
        )
    } else {
        DistinctOwnerFilter::root(ctx.partition_plan.radix_shift())
    };

    let mut acc_bytes = 0usize;
    let flow = fold_owner_region_subsplit_ctrl(
        chunks,
        filter,
        &fold_cfg,
        dedup,
        dedup_tracked,
        &mut acc_bytes,
        &mut |pairs, _tr, _dedup_bytes| {
            for (i, &entry) in pairs.iter().enumerate() {
                if i.is_multiple_of(4_096)
                    && ctx.cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if table.len() >= max_groups
                    && table.find_slot(entry.key, ctx.arena, ctx.hasher).is_none()
                {
                    return Ok(std::ops::ControlFlow::Break(()));
                }
                if collect_values {
                    table.try_fold_distinct_value(
                        entry.key,
                        distinct_idx,
                        entry.val,
                        ctx.rider_kinds,
                        ctx.arena,
                        ctx.hasher,
                        table_tracked,
                        base_bytes,
                    )?;
                } else {
                    table.try_fold_distinct_one(
                        entry.key,
                        distinct_idx,
                        ctx.rider_kinds,
                        ctx.arena,
                        ctx.hasher,
                        table_tracked,
                        base_bytes,
                    )?;
                }
            }
            Ok(std::ops::ControlFlow::Continue(0))
        },
    )?;
    #[cfg(test)]
    if dedup.allocated_bytes() > alloc_after_init {
        OWNER_TABLE_GROWTH_EVENTS.fetch_add(1, Ordering::Relaxed);
    }
    Ok(flow.is_continue())
}
