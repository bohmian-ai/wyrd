/// Shared immutable configuration for Pass-1 parallel workers.
struct Pass1WorkerConfig {
    /// Narrowed 1-column scalar [`VortexSource`].
    source: Arc<VortexSource>,
    /// File scan configuration paired with [`Self::source`].
    config: Arc<FileScanConfig>,
    /// Object store backing the scanned Vortex files.
    object_store: Arc<dyn ObjectStore>,
    /// Logical key family of the Pass-1 scalar column.
    family: ScalarKeyFamily,
    /// Total singleton retention bound (`limit + offset`) for the per-worker floor.
    retention_bound: usize,
    /// Secondary ordering on the Pass-1 scalar key for tie-break-safe singleton admission.
    secondary_order: SecondaryScalarOrder,
    /// Query memory pool governing worker scratch and scatter buffers.
    pool: Arc<dyn MemoryPool>,
    /// Optional work-diagnostic counters.
    diag: Option<TwoPassDiagCounters>,
    /// Substrate I/O and scan counters.
    substrate: TwoPassSubstrateMetrics,
}

/// Shared Pass-1 merge state tying scan/floor/meta reservations to the
/// worker scatter slabs and bucket spans in one `Arc` so Rust's forward
/// struct field drop order parks worker slabs in the governed [`RegionDepot`]
/// (field 0) and frees bucket spans (field 1) strictly before the
/// reservations covering them release (field 2), even on early
/// cancellation, error, or unstarted-closure drop.
struct Pass1MergeShared {
    /// Worker-owned scatter slabs drop FIRST (field 0), parking in `RegionDepot`.
    worker_slabs: Vec<Pass1SlabPool>,
    /// Consumed Pass-1 buckets referencing [`Self::worker_slabs`].
    worker_batches: Vec<Vec<Pass1PrimBucket>>,
    /// Reservations drop LAST, after every backing they charge is gone.
    _retained_reservations: (Vec<FusedReservation>, FusedReservation, FusedReservation),
}

/// Injects the global top-`K` Pass-1 floor keys twice into their radix
/// partitions so singleton candidates are guaranteed to appear in the duplicate
/// output set even when fewer than `retention_bound` true duplicates exist.
/// Returns total live bytes allocated in floor buffers.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or memory exhaustion.
fn inject_pass1_prim_floor_keys<T: Pass1ScalarKey>(
    global_floor: Pass1TopKFloor<T>,
    buckets: &mut [Pass1PrimBucket],
    floor_res: &mut FusedReservation,
    part_mask: usize,
    cancel: Option<&CancellationToken>,
    to_u64: impl Fn(T) -> u64,
) -> DataFusionResult<usize> {
    let floor_count = global_floor.len();
    if floor_count == 0 {
        return Ok(0);
    }
    let staging_bytes = floor_count.saturating_mul(size_of::<(usize, u64)>());
    let payload_bytes = floor_count
        .saturating_mul(2)
        .saturating_mul(size_of::<u64>());
    floor_res.sync_exact(staging_bytes.saturating_add(payload_bytes))?;

    let mut floor_pairs: Vec<(usize, u64)> = Vec::with_capacity(floor_count);
    for (idx, val) in global_floor.into_iter().enumerate() {
        if (idx & CANCEL_POLL_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        let raw = to_u64(val);
        let part = partition_for_raw_key(raw, part_mask);
        floor_pairs.push((part, raw));
    }
    floor_pairs.sort_unstable_by_key(|&(part, _)| part);

    let mut floor_live_bytes = 0usize;
    let mut i = 0usize;
    while i < floor_pairs.len() {
        let part = floor_pairs[i].0;
        let mut j = i + 1;
        while j < floor_pairs.len() && floor_pairs[j].0 == part {
            j += 1;
        }
        let bucket = &mut buckets[part];
        let add_elems = (j - i).saturating_mul(2);
        let old_cap = bucket.floor_keys.capacity();
        let need_bytes = old_cap
            .saturating_add(add_elems)
            .saturating_mul(size_of::<u64>());
        let overlap_extra = old_cap.saturating_mul(size_of::<u64>());
        let live_after_part = floor_live_bytes
            .saturating_sub(overlap_extra)
            .saturating_add(need_bytes);
        let peak_floor_bytes = staging_bytes
            .saturating_add(payload_bytes.max(live_after_part))
            .saturating_add(overlap_extra);
        floor_res.sync(peak_floor_bytes)?;
        bucket.floor_keys.reserve_exact(add_elems);
        for &(_, raw) in &floor_pairs[i..j] {
            bucket.extend_floor_keys(&[raw, raw]);
        }
        floor_live_bytes = floor_live_bytes.saturating_add(
            bucket
                .floor_keys
                .capacity()
                .saturating_sub(old_cap)
                .saturating_mul(size_of::<u64>()),
        );
        i = j;
    }
    drop(floor_pairs);
    floor_res.sync_exact(floor_live_bytes)?;
    Ok(floor_live_bytes)
}

/// Distributes non-empty Pass-1 primitive buckets round-robin across
/// `num_merge_workers` and bundles them with `worker_slabs` and all retained
/// reservations inside [`Pass1MergeShared`]. Parameter order guarantees
/// reservations drop before `worker_slabs` on any early error.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if metadata pre-admission
/// fails.
fn build_pass1_prim_merge_shared(
    buckets: Vec<Pass1PrimBucket>,
    worker_slabs: Vec<Pass1SlabPool>,
    (scan_reservations, mut floor_res, mut meta_res): (
        Vec<FusedReservation>,
        FusedReservation,
        FusedReservation,
    ),
    floor_live_bytes: usize,
    non_empty_count: usize,
    num_merge_workers: usize,
) -> DataFusionResult<Arc<Pass1MergeShared>> {
    let batch_meta_bytes = num_merge_workers
        .saturating_mul(size_of::<Vec<Pass1PrimBucket>>())
        .saturating_add(non_empty_count.saturating_mul(size_of::<Pass1PrimBucket>()));
    let live_span_headers_bytes: usize = buckets
        .iter()
        .map(|b| {
            b.spans
                .capacity()
                .saturating_mul(size_of::<Pass1BucketSpan>())
        })
        .sum();
    let peak_meta_bytes = meta_res
        .reserved()
        .saturating_add(batch_meta_bytes)
        .saturating_add(live_span_headers_bytes);
    meta_res.sync(peak_meta_bytes)?;

    let mut worker_batches: Vec<Vec<Pass1PrimBucket>> = (0..num_merge_workers)
        .map(|_| Vec::with_capacity(non_empty_count.div_ceil(num_merge_workers)))
        .collect();
    let mut non_empty_idx = 0usize;
    for bucket in buckets {
        if bucket.total_len > 0 {
            let w = non_empty_idx % num_merge_workers;
            worker_batches[w].push(bucket);
            non_empty_idx += 1;
        }
    }
    let settled_meta_bytes = worker_batches
        .capacity()
        .saturating_mul(size_of::<Vec<Pass1PrimBucket>>())
        .saturating_add(
            worker_batches
                .iter()
                .map(|wb| wb.capacity().saturating_mul(size_of::<Pass1PrimBucket>()))
                .sum::<usize>(),
        )
        .saturating_add(live_span_headers_bytes)
        .saturating_add(
            scan_reservations
                .capacity()
                .saturating_mul(size_of::<FusedReservation>()),
        )
        .saturating_add(
            worker_slabs
                .capacity()
                .saturating_mul(size_of::<Pass1SlabPool>()),
        );
    meta_res.sync_exact(settled_meta_bytes)?;
    if floor_live_bytes > 0 {
        floor_res.sync_exact(floor_live_bytes)?;
    }

    Ok(Arc::new(Pass1MergeShared {
        _retained_reservations: (scan_reservations, floor_res, meta_res),
        worker_slabs,
        worker_batches,
    }))
}

/// Pre-admits and counts per-partition scatter span headers and worker floor
/// totals before allocating Pass-1 primitive merge buckets. Returns
/// `(part_span_counts, global_floor_cap, buckets_meta_bytes)`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `meta_res` refuses the
/// pre-admission charge.
fn pre_admit_pass1_prim_buckets<T: Pass1ScalarKey>(
    scatters: &[Pass1PrimScatter<T>],
    p: usize,
    retention_bound: usize,
    meta_res: &mut FusedReservation,
) -> DataFusionResult<(Vec<usize>, usize, usize)> {
    let counts_bytes = p.saturating_mul(size_of::<usize>());
    meta_res.sync_exact(counts_bytes)?;
    let mut part_span_counts = vec![0usize; p];
    let mut total_worker_floor_keys = 0usize;
    for s in scatters {
        total_worker_floor_keys = total_worker_floor_keys.saturating_add(s.floor.len());
        for (part, count) in part_span_counts.iter_mut().enumerate() {
            *count = count.saturating_add(s.non_empty_block_count(part));
        }
    }
    let global_floor_cap = retention_bound.min(total_worker_floor_keys);
    let total_span_headers: usize = part_span_counts.iter().copied().sum();
    let buckets_meta_bytes = p
        .saturating_mul(size_of::<Pass1PrimBucket>())
        .saturating_add(total_span_headers.saturating_mul(size_of::<Pass1BucketSpan>()))
        .saturating_add(
            scatters
                .len()
                .saturating_mul(size_of::<FusedReservation>() + size_of::<Pass1SlabPool>()),
        )
        .saturating_add(global_floor_cap.saturating_mul(size_of::<T>()));
    meta_res.sync_exact(counts_bytes.saturating_add(buckets_meta_bytes))?;
    Ok((part_span_counts, global_floor_cap, buckets_meta_bytes))
}

/// Runs parallel Pass-1 primitive owner merge tasks over `shared`, parks
/// consumed slabs back into the governed [`RegionDepot`] strictly before releasing
/// the retained reservations, and combines the disjoint outputs.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, memory exhaustion, or task
/// failure.
async fn execute_pass1_prim_owner_merge(
    shared: Arc<Pass1MergeShared>,
    num_merge_workers: usize,
    (nullable, admit_null): (bool, bool),
    pool: &Arc<dyn MemoryPool>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<FlatU64AdmitSet> {
    let owner_tasks: Vec<_> = (0..num_merge_workers)
        .map(|worker_idx| {
            let pool_clone = Arc::clone(pool);
            let shared = Arc::clone(&shared);
            move |tok: CancellationToken| {
                merge_pass1_u64_buckets(
                    &shared.worker_batches[worker_idx],
                    &shared.worker_slabs,
                    &pool_clone,
                    mix_u64,
                    &tok,
                )
            }
        })
        .collect();

    let merge_outputs = run_parallel_owner_tasks(owner_tasks, num_merge_workers, cancel).await?;
    drop(shared);
    combine_pass1_u64_merge_outputs(merge_outputs, (nullable, admit_null), pool, cancel)
}

/// Test wrapper preserving the 7-argument signature for `tail_split.rs`,
/// deriving `nullable` from whether any scatter buffer observed `NULL`.
///
/// # Errors
///
/// Propagates errors from [`finalize_pass1_prim_scatter_with_nullability`].
#[cfg(test)]
async fn finalize_pass1_prim_scatter<T: Pass1ScalarKey>(
    scatters: Vec<Pass1PrimScatter<T>>,
    num_partitions: usize,
    admission_spec: TwoPassAdmissionSpec,
    target_partitions: usize,
    pool: &Arc<dyn MemoryPool>,
    cancel: Option<&CancellationToken>,
    to_u64: impl Fn(T) -> u64,
) -> DataFusionResult<FlatU64AdmitSet> {
    let nullable = scatters.iter().any(|s| s.has_null);
    finalize_pass1_prim_scatter_with_nullability(
        scatters,
        (num_partitions, nullable),
        admission_spec,
        target_partitions,
        pool,
        cancel,
        to_u64,
    )
    .await
}

/// Finalizes all Pass-1 primitive worker scatter buffers (`i64` or `u64`)
/// with schema-derived `nullable` image width: merges per-worker top-`K`
/// singleton floors into one global top-`K` floor, injects those `<= K` floor
/// keys twice into their radix partitions, distributes non-empty L2-sized
/// radix partitions across `W_merge` merge workers (each reusing one inline
/// `u64` duplicate table), and streams their disjoint admitted outputs into
/// [`FlatU64AdmitSet`].
///
/// Retains all scan-worker reservations, floor-buffer reservations, and merge
/// metadata reservations continuously while `run_parallel_owner_tasks` reads
/// scattered spans, and parks consumed slabs back into the governed
/// [`RegionDepot`] strictly before releasing those reservations (via
/// [`Pass1MergeShared`]).
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, memory exhaustion, overflow,
/// or merge-task failure.
///
/// # Panics
///
/// Panics if `scatters.len()` exceeds `u32::MAX` (`worker idx fits in u32`).
async fn finalize_pass1_prim_scatter_with_nullability<T: Pass1ScalarKey>(
    scatters: Vec<Pass1PrimScatter<T>>,
    (num_partitions, nullable): (usize, bool),
    admission_spec: TwoPassAdmissionSpec,
    target_partitions: usize,
    pool: &Arc<dyn MemoryPool>,
    cancel: Option<&CancellationToken>,
    to_u64: impl Fn(T) -> u64,
) -> DataFusionResult<FlatU64AdmitSet> {
    let p = num_partitions.max(1);
    let part_mask = p - 1;
    let retention_bound = admission_spec
        .limit()
        .saturating_add(admission_spec.offset());
    let order = admission_spec.secondary_order();

    let mut meta_res = FusedReservation::new("FusedTwoPassTopK::pass1_merge_meta", pool);
    let (part_span_counts, global_floor_cap, buckets_meta_bytes) =
        pre_admit_pass1_prim_buckets(&scatters, p, retention_bound, &mut meta_res)?;

    // Reservations are declared before the backing they charge, so reverse
    // local drop order on early return parks `worker_slabs` and frees
    // `buckets` FIRST, then releases `floor_res` and `scan_reservations`.
    let mut scan_reservations: Vec<FusedReservation> = Vec::with_capacity(scatters.len());
    let mut floor_res = FusedReservation::new("FusedTwoPassTopK::pass1_floor", pool);
    let mut worker_slabs: Vec<Pass1SlabPool> = Vec::with_capacity(scatters.len());
    let mut buckets: Vec<Pass1PrimBucket> = part_span_counts
        .into_iter()
        .map(|cnt| Pass1PrimBucket {
            spans: Vec::with_capacity(cnt),
            floor_keys: Vec::new(),
            total_len: 0,
        })
        .collect();
    meta_res.sync_exact(buckets_meta_bytes)?;
    let mut admit_null = false;
    let mut global_floor = Pass1TopKFloor::with_capacity(retention_bound, global_floor_cap, order);

    for (worker_idx, mut scatter) in scatters.into_iter().enumerate() {
        let w_u32 = u32::try_from(worker_idx).expect("worker idx fits in u32");
        admit_null |= scatter.has_null;
        scatter.drain_into_buckets(w_u32, &mut buckets);
        for (idx, val) in scatter.floor.into_iter().enumerate() {
            if (idx & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            global_floor.insert_preallocated(val);
        }
        worker_slabs.push(scatter.slabs);
        scan_reservations.push(scatter.reservation);
    }

    let floor_live_bytes = inject_pass1_prim_floor_keys(
        global_floor,
        &mut buckets,
        &mut floor_res,
        part_mask,
        cancel,
        to_u64,
    )?;

    let non_empty_count = buckets.iter().filter(|b| b.total_len > 0).count();
    if non_empty_count == 0 {
        drop(worker_slabs);
        drop(buckets);
        drop(floor_res);
        drop(scan_reservations);
        drop(meta_res);
        return FlatU64AdmitSet::try_from_keys_with_nullability(
            Vec::new(),
            nullable,
            admit_null,
            0,
            FusedReservation::new("FusedTwoPassTopK::pass1_admit", pool),
            cancel,
        );
    }

    let num_merge_workers = target_partitions.max(1).min(non_empty_count);
    let shared = build_pass1_prim_merge_shared(
        buckets,
        worker_slabs,
        (scan_reservations, floor_res, meta_res),
        floor_live_bytes,
        non_empty_count,
        num_merge_workers,
    )?;
    execute_pass1_prim_owner_merge(
        shared,
        num_merge_workers,
        (nullable, admit_null),
        pool,
        cancel,
    )
    .await
}

/// Mutable per-worker state passed through Pass-1 span decoding.
struct Pass1SpanCtx<'a> {
    state: &'a mut Pass1WorkerState,
    scratch: &'a mut ScalarTileScratch,
    scratch_res: &'a mut FusedReservation,
    ctx: &'a mut ExecutionCtx,
    cancel: Option<&'a CancellationToken>,
    diag: Option<&'a TwoPassDiagCounters>,
}

/// Constructs an empty [`CompactAdmitSet`] matching `family` when Pass 1 saw no
/// scanned morsels.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or memory exhaustion.
fn empty_compact_admit_set(
    family: ScalarKeyFamily,
    nullable: bool,
    pool: &Arc<dyn MemoryPool>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<CompactAdmitSet> {
    Ok(match family {
        ScalarKeyFamily::I64 => {
            CompactAdmitSet::I64(FlatU64AdmitSet::try_from_keys_with_nullability(
                Vec::new(),
                nullable,
                false,
                0,
                FusedReservation::new("FusedTwoPassTopK::pass1_admit", pool),
                cancel,
            )?)
        }
        ScalarKeyFamily::U64 => {
            CompactAdmitSet::U64(FlatU64AdmitSet::try_from_keys_with_nullability(
                Vec::new(),
                nullable,
                false,
                0,
                FusedReservation::new("FusedTwoPassTopK::pass1_admit", pool),
                cancel,
            )?)
        }
        ScalarKeyFamily::Bool => CompactAdmitSet::Bool(FlatBoolAdmitSet::new(
            false,
            false,
            false,
            0,
            FusedReservation::new("FusedTwoPassTopK::pass1_admit", pool),
        )),
        ScalarKeyFamily::Bytes => CompactAdmitSet::Bytes(FlatBytesAdmitSet::try_from_owned_keys(
            Vec::new(),
            StringArena::default(),
            false,
            0,
            FusedReservation::new("FusedTwoPassTopK::pass1_admit", pool),
            cancel,
        )?),
    })
}

/// Finalizes Pass-1 boolean worker states into [`CompactAdmitSet::Bool`].
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on worker state family mismatch.
fn finalize_pass1_bool_states(
    worker_states: Vec<Pass1WorkerState>,
    admission_spec: TwoPassAdmissionSpec,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<CompactAdmitSet> {
    let mut false_state = 0u8;
    let mut true_state = 0u8;
    let mut has_null = false;
    for ws in worker_states {
        let Pass1WorkerState::Bool {
            false_state: sf,
            true_state: st,
            has_null: sn,
            ..
        } = ws
        else {
            return Err(DataFusionError::Internal(
                "Pass-1 worker state family mismatch".to_owned(),
            ));
        };
        false_state = false_state.saturating_add(sf).min(2);
        true_state = true_state.saturating_add(st).min(2);
        has_null |= sn;
    }
    let retention_bound = admission_spec
        .limit()
        .saturating_add(admission_spec.offset());
    let mut admit_false = false_state >= 2;
    let mut admit_true = true_state >= 2;
    let mut singletons = Vec::new();
    if false_state == 1 {
        singletons.push(false);
    }
    if true_state == 1 {
        singletons.push(true);
    }
    let singleton_count = singletons.len();
    if matches!(
        admission_spec.secondary_order(),
        SecondaryScalarOrder::Desc { .. }
    ) {
        singletons.reverse();
    }
    let mut admitted_singletons = 0usize;
    for b in singletons.into_iter().take(retention_bound) {
        if b {
            admit_true = true;
        } else {
            admit_false = true;
        }
        admitted_singletons += 1;
    }
    let eliminated_rows = (singleton_count - admitted_singletons) as u64;
    Ok(CompactAdmitSet::Bool(FlatBoolAdmitSet::new(
        admit_false,
        admit_true,
        has_null,
        eliminated_rows,
        FusedReservation::new("FusedTwoPassTopK::pass1_admit", pool),
    )))
}

/// Finalizes Pass-1 byte-key worker states through parallel partition owners
/// into [`CompactAdmitSet::Bytes`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on state mismatch, cancellation, or memory
/// exhaustion.
async fn finalize_pass1_bytes_states(
    worker_states: Vec<Pass1WorkerState>,
    num_partitions: usize,
    admission_spec: TwoPassAdmissionSpec,
    target_partitions: usize,
    pool: &Arc<dyn MemoryPool>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<CompactAdmitSet> {
    let mut buckets: Vec<Vec<Pass1BytesBare>> = (0..num_partitions).map(|_| Vec::new()).collect();
    for ws in worker_states {
        let Pass1WorkerState::Bytes { shards, .. } = ws else {
            return Err(DataFusionError::Internal(
                "Pass-1 worker state family mismatch".to_owned(),
            ));
        };
        for (p, shard) in shards.into_iter().enumerate() {
            if !shard.is_empty() {
                buckets[p].push(shard);
            }
        }
    }
    let owner_tasks: Vec<_> = buckets
        .into_iter()
        .filter(|b| !b.is_empty())
        .map(|shards| {
            move |tok: CancellationToken| finalize_pass1_bytes_owner(shards, admission_spec, &tok)
        })
        .collect();
    let owners = run_parallel_owner_tasks(owner_tasks, target_partitions, cancel).await?;
    let set = combine_pass1_bytes_owners(owners, &admission_spec, pool, cancel)?;
    Ok(CompactAdmitSet::Bytes(set))
}

/// Finalizes non-empty Pass-1 worker states for `family` into the final
/// [`CompactAdmitSet`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on family mismatch, cancellation, or memory
/// exhaustion.
async fn finalize_pass1_worker_states(
    (family, nullable): (ScalarKeyFamily, bool),
    worker_states: Vec<Pass1WorkerState>,
    num_partitions: usize,
    admission_spec: TwoPassAdmissionSpec,
    target_partitions: usize,
    pool: &Arc<dyn MemoryPool>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<CompactAdmitSet> {
    match family {
        ScalarKeyFamily::I64 => {
            let scatters = worker_states
                .into_iter()
                .map(|ws| match ws {
                    Pass1WorkerState::I64(scatter) => Ok(scatter),
                    _ => Err(DataFusionError::Internal(
                        "Pass-1 worker state family mismatch".to_owned(),
                    )),
                })
                .collect::<DataFusionResult<Vec<_>>>()?;
            let set = finalize_pass1_prim_scatter_with_nullability(
                scatters,
                (num_partitions, nullable),
                admission_spec,
                target_partitions,
                pool,
                cancel,
                i64::cast_unsigned,
            )
            .await?;
            Ok(CompactAdmitSet::I64(set))
        }
        ScalarKeyFamily::U64 => {
            let scatters = worker_states
                .into_iter()
                .map(|ws| match ws {
                    Pass1WorkerState::U64(scatter) => Ok(scatter),
                    _ => Err(DataFusionError::Internal(
                        "Pass-1 worker state family mismatch".to_owned(),
                    )),
                })
                .collect::<DataFusionResult<Vec<_>>>()?;
            let set = finalize_pass1_prim_scatter_with_nullability(
                scatters,
                (num_partitions, nullable),
                admission_spec,
                target_partitions,
                pool,
                cancel,
                |v| v,
            )
            .await?;
            Ok(CompactAdmitSet::U64(set))
        }
        ScalarKeyFamily::Bool => finalize_pass1_bool_states(worker_states, admission_spec, pool),
        ScalarKeyFamily::Bytes => {
            finalize_pass1_bytes_states(
                worker_states,
                num_partitions,
                admission_spec,
                target_partitions,
                pool,
                cancel,
            )
            .await
        }
    }
}

/// Runs Pass 1 in parallel across [`MorselScheduler`] + `JoinSet` workers with
/// strict scalar-column-only projection, hash-partitioned worker shards, and
/// parallel owner merges + per-partition candidate selection.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if scalar projection narrowing fails, a worker
/// or owner fails or is cancelled, or memory reservation is exhausted.
async fn run_pass1_parallel(
    spec: &FusedTwoPassTopKSpec,
    object_store: &Arc<dyn ObjectStore>,
    cancel: Option<CancellationToken>,
    pool: &Arc<dyn MemoryPool>,
    target_partitions: usize,
    diag: Option<&TwoPassDiagCounters>,
    substrate: &TwoPassSubstrateMetrics,
) -> DataFusionResult<CompactAdmitSet> {
    let (scalar_scan_col, ref scalar_dt) = spec.group_scan_cols[spec.scalar_group_pos];
    let scalar_nullable = spec.raw_schema.field(scalar_scan_col).is_nullable();
    let family = ScalarKeyFamily::from_data_type(scalar_dt)?;

    let (pass1_source, pass1_config) =
        build_pass1_scalar_scan(spec, scalar_scan_col, cancel.clone(), pool)?;
    if let Some(d) = diag {
        d.pass1_projected_columns.add(1);
    }

    let retention_bound = spec
        .admission_spec
        .limit()
        .saturating_add(spec.admission_spec.offset());
    let secondary_order = spec.admission_spec.secondary_order();
    let estimated_rows = estimate_pass1_input_rows(&spec.file_scan_config);

    let shared = Arc::new(Pass1WorkerConfig {
        source: pass1_source,
        config: Arc::new(pass1_config),
        object_store: Arc::clone(object_store),
        family,
        retention_bound,
        secondary_order,
        pool: Arc::clone(pool),
        diag: diag.cloned(),
        substrate: substrate.clone(),
    });

    let partition_count_fn = move |worker_count: usize| match family {
        ScalarKeyFamily::I64 | ScalarKeyFamily::U64 => {
            pass1_prim_partition_count(worker_count, estimated_rows)
        }
        ScalarKeyFamily::Bool | ScalarKeyFamily::Bytes => owner_partition_count(worker_count),
    };

    let (num_partitions, worker_states) = collect_parallel_morsel_workers(
        &shared.config,
        target_partitions,
        pool,
        cancel.as_ref(),
        partition_count_fn,
        |worker_idx, num_parts, seed, scheduler, worker_cancel| {
            let cfg = Arc::clone(&shared);
            async move {
                run_pass1_worker(worker_idx, num_parts, seed, scheduler, worker_cancel, cfg).await
            }
        },
    )
    .await?;

    if worker_states.is_empty() {
        return empty_compact_admit_set(family, scalar_nullable, pool, cancel.as_ref());
    }

    finalize_pass1_worker_states(
        (family, scalar_nullable),
        worker_states,
        num_partitions,
        spec.admission_spec,
        target_partitions,
        pool,
        cancel.as_ref(),
    )
    .await
}

/// Executes one Pass-1 worker starting from `seed` and draining remaining
/// morsels from `scheduler`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, scan/decode error, or memory
/// exhaustion.
async fn run_pass1_worker(
    worker_idx: usize,
    num_partitions: usize,
    seed: Morsel,
    scheduler: Arc<MorselScheduler>,
    cancel: CancellationToken,
    cfg: Arc<Pass1WorkerConfig>,
) -> DataFusionResult<Pass1WorkerState> {
    let _overlap_guard = cfg.diag.as_ref().map(TwoPassDiagCounters::enter_worker);
    let mut state = Pass1WorkerState::try_new(
        cfg.family,
        num_partitions,
        cfg.retention_bound,
        cfg.secondary_order,
        &cfg.pool,
    )?;
    // Pre-admit the actual `PrimitiveTileScratch<i64>` size (19,456 B) for
    // primitive scalar keys before entering the scan loop so Pass-1 scratch
    // stays accurately charged until worker exit.
    let mut scratch_res = FusedReservation::new("FusedTwoPassTopKExec::pass1_scratch", &cfg.pool);
    if matches!(cfg.family, ScalarKeyFamily::I64 | ScalarKeyFamily::U64) {
        scratch_res.sync_exact(size_of::<PrimitiveTileScratch<i64>>())?;
    }
    let mut scratch = ScalarTileScratch::default();
    let vx_session = cfg.source.vortex_session().clone();
    let mut ctx = vx_session.create_execution_ctx();

    let mut scan = crate::vortex_scan::WorkerScanCursor::new(
        &cfg.source,
        Arc::clone(&cfg.object_store),
        &cfg.config,
    );
    let mut w_segments_scanned = 0usize;
    let mut w_bytes_read = 0usize;
    let mut w_input_rows = 0usize;
    let mut next_morsel = Some(seed);
    while let Some(morsel) = next_morsel {
        scan.check_cancel(&cancel)?;
        let morsel_units = morsel.units;
        w_bytes_read = w_bytes_read.saturating_add(file_scanned_bytes(&morsel.file));
        scan.advance(morsel, &cancel).await?;
        let mut morsel_batches = 0usize;
        while let Some(scan_batch) = scan.next_batch(&cancel).await? {
            morsel_batches = morsel_batches.saturating_add(1);
            w_segments_scanned = w_segments_scanned.saturating_add(1);
            let batch_rows = match &scan_batch {
                VortexScanBatch::Vortex(arr) => arr.len(),
                VortexScanBatch::Arrow(rb) => rb.num_rows(),
            };
            w_input_rows = w_input_rows.saturating_add(batch_rows);
            let mut span_ctx = Pass1SpanCtx {
                state: &mut state,
                scratch: &mut scratch,
                scratch_res: &mut scratch_res,
                ctx: &mut ctx,
                cancel: Some(&cancel),
                diag: cfg.diag.as_ref(),
            };
            consume_pass1_scan_batch(scan_batch, &mut span_ctx)?;
        }
        if morsel_batches == 0 {
            scheduler.record_skipped_for_worker(worker_idx, morsel_units);
        }
        next_morsel = scheduler.next_for_worker(worker_idx);
    }

    scan.release();
    let (w_files_opened, w_scans_built) = scan.stats().plan_metrics();
    cfg.substrate.files_opened.add(w_files_opened);
    cfg.substrate.scans_built.add(w_scans_built);
    cfg.substrate.segments_scanned.add(w_segments_scanned);
    cfg.substrate.bytes_read.add(w_bytes_read);
    cfg.substrate.input_rows.add(w_input_rows);

    drop(scratch);
    drop(scratch_res);
    Ok(state)
}

/// Consumes one scalar-projected [`VortexScanBatch`] into `span_ctx.state`,
/// using [`PreparedPrimitive`] zero-Arrow tiles for primitive scalar keys and
/// recording Arrow fallbacks on every non-prepared batch/span.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn consume_pass1_scan_batch(
    batch: VortexScanBatch,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<()> {
    match batch {
        VortexScanBatch::Arrow(rb) => {
            if rb.num_rows() == 0 {
                return Ok(());
            }
            if let Some(d) = span_ctx.diag {
                d.pass1_arrow_fallbacks.add(1);
                d.generic_decode_spans.add(1);
            }
            ingest_pass1_arrow_array(rb.column(0).as_ref(), None, span_ctx.state, span_ctx.cancel)
        }
        VortexScanBatch::Vortex(chunk) => {
            if chunk.is_empty() {
                return Ok(());
            }
            let mut outer_spans = Vec::new();
            peel_chunked_and_slice(&chunk, 0, chunk.len(), 0, &mut outer_spans);
            let mut col_spans = Vec::new();
            for (leaf, base_off, base_len, _) in outer_spans {
                if base_len == 0 {
                    continue;
                }
                check_cancelled(span_ctx.cancel)?;
                let struct_arr = leaf
                    .execute::<StructArray>(span_ctx.ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                let struct_validity = struct_arr
                    .as_ref()
                    .validity()
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                let base_ancestor = if base_off == 0 && base_len == struct_arr.len() {
                    struct_validity
                } else {
                    slice_validity(&struct_validity, base_off, base_len)?
                };
                col_spans.clear();
                peel_chunked_and_slice(
                    struct_arr.unmasked_field(0),
                    base_off,
                    base_len,
                    0,
                    &mut col_spans,
                );
                for &(ref col_leaf, span_off, span_len, local_start) in &col_spans {
                    if span_len == 0 {
                        continue;
                    }
                    check_cancelled(span_ctx.cancel)?;
                    let span_ancestor = if local_start == 0 && span_len == base_len {
                        base_ancestor.clone()
                    } else {
                        slice_validity(&base_ancestor, local_start, span_len)?
                    };
                    if try_pass1_prepared_prim_hot_loop(
                        col_leaf,
                        span_off,
                        span_len,
                        &span_ancestor,
                        span_ctx,
                    )? {
                        continue;
                    }
                    consume_pass1_column_span(
                        col_leaf.clone(),
                        span_off,
                        span_len,
                        span_ancestor,
                        span_ctx,
                    )?;
                }
            }
            Ok(())
        }
    }
}

/// Decodes one `<= FL_CHUNK_SIZE` tile of signed integers and collapses
/// consecutive runs into stack-resident `out_runs` with zero heap allocation.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if Vortex tile decoding fails.
fn decode_pass1_signed_tile<T: FastLanesChunkUnpack + SignedTileInt>(
    prepared: &PreparedPrimitive<T>,
    range: std::ops::Range<usize>,
    scratch: &mut PrimitiveTileScratch<T>,
    prev: &mut Option<i64>,
    run_dup: &mut bool,
    out_runs: &mut [(i64, bool); FL_CHUNK_SIZE],
) -> DataFusionResult<(usize, bool)> {
    let tile = prepared
        .decode_tile(range, scratch)
        .map_err(df_vortex_err)?;
    let mut out_len = 0usize;
    let mut saw_null = false;
    match tile.validity {
        TileValidity::AllNull => {
            if let Some(p) = prev.take() {
                out_runs[out_len] = (p, *run_dup);
                out_len += 1;
                *run_dup = false;
            }
            if !tile.values.is_empty() {
                saw_null = true;
            }
        }
        TileValidity::AllValid => {
            for &raw in tile.values {
                let v = raw.into_i64();
                if *prev == Some(v) {
                    *run_dup = true;
                } else {
                    if let Some(p) = *prev {
                        out_runs[out_len] = (p, *run_dup);
                        out_len += 1;
                    }
                    *prev = Some(v);
                    *run_dup = false;
                }
            }
        }
        TileValidity::Mask(mask) => {
            for (&raw, &is_valid) in tile.values.iter().zip(mask.iter()) {
                if !is_valid {
                    if let Some(p) = prev.take() {
                        out_runs[out_len] = (p, *run_dup);
                        out_len += 1;
                        *run_dup = false;
                    }
                    saw_null = true;
                    continue;
                }
                let v = raw.into_i64();
                if *prev == Some(v) {
                    *run_dup = true;
                } else {
                    if let Some(p) = *prev {
                        out_runs[out_len] = (p, *run_dup);
                        out_len += 1;
                    }
                    *prev = Some(v);
                    *run_dup = false;
                }
            }
        }
    }
    Ok((out_len, saw_null))
}

/// Runs the prepared-tile Pass-1 signed-integer hot loop with zero heap
/// allocations per tile while keeping setup and admitted scatter block growth
/// outside the hot-loop scope.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn run_pass1_prepared_signed_hot_loop<T: FastLanesChunkUnpack + SignedTileInt>(
    sliced: &VortexArrayRef,
    ancestor: &Validity,
    scatter: &mut Pass1PrimScatter<i64>,
    scratch: &mut PrimitiveTileScratch<T>,
    ctx: &mut ExecutionCtx,
    (cancel, diag): (Option<&CancellationToken>, Option<&TwoPassDiagCounters>),
) -> DataFusionResult<bool> {
    let ancestors = std::slice::from_ref(ancestor);
    let Some(prepared) = PreparedPrimitive::<T>::try_new(sliced.clone(), ancestors, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
    else {
        return Ok(false);
    };
    let len = prepared.len();
    let mut row = 0usize;
    let mut prev: Option<i64> = None;
    let mut run_dup = false;
    let mut out_runs = [(0_i64, false); FL_CHUNK_SIZE];
    while row < len {
        check_cancelled(cancel)?;
        let end = (row + FL_CHUNK_SIZE).min(len);
        let mut run_tile = || {
            decode_pass1_signed_tile(
                &prepared,
                row..end,
                scratch,
                &mut prev,
                &mut run_dup,
                &mut out_runs,
            )
        };
        #[cfg(any(test, feature = "test-support"))]
        let (out_len, saw_null) =
            crate::fused::worker_span::run_in_worker_hot_loop_scope(&mut run_tile)?;
        #[cfg(not(any(test, feature = "test-support")))]
        let (out_len, saw_null) = run_tile()?;
        if let Some(d) = diag {
            d.pass1_prepared_tiles.add(1);
        }
        for &(v, dup) in &out_runs[..out_len] {
            scatter.record_run(v, v.cast_unsigned(), dup)?;
        }
        if saw_null {
            scatter.record_null();
        }
        row = end;
    }
    if let Some(p) = prev {
        scatter.record_run(p, p.cast_unsigned(), run_dup)?;
    }
    Ok(true)
}

/// Attempts zero-alloc prepared-tile Pass-1 ingestion for signed integer spans
/// directly inside `pass1_workers.rs`, delegating all other encodings and types
/// to `consume_pass1_column_span`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn try_pass1_prepared_prim_hot_loop(
    col_leaf: &VortexArrayRef,
    span_off: usize,
    span_len: usize,
    ancestor: &Validity,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<bool> {
    if !matches!(span_ctx.state, Pass1WorkerState::I64(_)) {
        return Ok(false);
    }
    let raw = unwrap_prim_extension(unwrap_shared(col_leaf.clone()));
    let DType::Primitive(ptype, _) = *raw.dtype() else {
        return Ok(false);
    };
    if !matches!(ptype, PType::I8 | PType::I16 | PType::I32 | PType::I64) {
        return Ok(false);
    }
    let sliced = if span_off == 0 && span_len == raw.len() {
        raw
    } else {
        raw.slice(span_off..span_off + span_len)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };
    let prev_reserved = span_ctx.scratch_res.reserved();
    let scratch_before = span_ctx.scratch.allocated_bytes();
    let aux_bytes = match ptype {
        PType::I8 => prepared_primitive_aux_bytes::<i8>(sliced.len()),
        PType::I16 => prepared_primitive_aux_bytes::<i16>(sliced.len()),
        PType::I32 => prepared_primitive_aux_bytes::<i32>(sliced.len()),
        PType::I64 => prepared_primitive_aux_bytes::<i64>(sliced.len()),
        _ => return Ok(false),
    };
    let _ = reserve_temp_decode(span_ctx.scratch_res, aux_bytes)?;
    let cur_scratch_bytes = span_ctx.scratch.allocated_bytes();
    let Pass1WorkerState::I64(scatter) = &mut *span_ctx.state else {
        return Ok(false);
    };
    macro_rules! run_signed_slot {
        ($slot:ident) => {{
            let s = ScalarTileScratch::get_or_alloc(
                &mut span_ctx.scratch.$slot,
                cur_scratch_bytes,
                span_ctx.scratch_res,
            )?;
            run_pass1_prepared_signed_hot_loop(
                &sliced,
                ancestor,
                scatter,
                s,
                span_ctx.ctx,
                (span_ctx.cancel, span_ctx.diag),
            )
        }};
    }
    let res = match ptype {
        PType::I8 => run_signed_slot!(i8),
        PType::I16 => run_signed_slot!(i16),
        PType::I32 => run_signed_slot!(i32),
        PType::I64 => run_signed_slot!(i64),
        _ => Ok(false),
    };
    release_temp_decode(
        span_ctx.scratch_res,
        prev_reserved,
        scratch_before,
        span_ctx.scratch.allocated_bytes(),
    );
    res
}

/// Unwraps a primitive-backed extension array (including composite encodings
/// such as `DateTimeParts` whose storage dtype is primitive) into its
/// primitive storage array without converting to Arrow, pre-admitting
/// temporary decode bytes against `res` before executing composite encodings.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `res` cannot admit the
/// decoded storage buffer, or [`DataFusionError::External`] if Vortex fails to
/// execute a composite extension encoding to its canonical [`ExtensionArray`].
fn unwrap_or_exec_prim_extension(
    array: VortexArrayRef,
    ctx: &mut ExecutionCtx,
    res: &mut FusedReservation,
) -> DataFusionResult<VortexArrayRef> {
    let unwrapped = unwrap_prim_extension(unwrap_shared(array));
    if let DType::Extension(ext_dtype) = unwrapped.dtype()
        && let DType::Primitive(ptype, _) = *ext_dtype.storage_dtype()
    {
        let est_bytes = unwrapped
            .len()
            .saturating_mul(ptype.byte_width())
            .saturating_add(unwrapped.len().div_ceil(8));
        let _ = reserve_temp_decode(res, est_bytes)?;
        let ext_arr = unwrapped
            .execute::<ExtensionArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        return Ok(ext_arr.storage_array().clone());
    }
    Ok(unwrapped)
}

/// Conservatively estimates [`PreparedPrimitive<T>::try_new`] peak auxiliary
/// bytes (descriptor + 2 validity bitmaps + `len * size_of::<u64>()` covering
/// potential RLE values/indices, widened offsets, or materialized patches).
#[inline]
const fn prepared_primitive_aux_bytes<T: FastLanesChunkUnpack>(len: usize) -> usize {
    size_of::<PreparedPrimitive<T>>()
        .saturating_add(len.div_ceil(8).saturating_mul(2))
        .saturating_add(len.saturating_mul(size_of::<u64>()))
}

/// Prepares a [`PreparedPrimitive`] for an unsigned dictionary `codes` array,
/// pre-admitting preparation auxiliary bytes (conjoined validity mask +
/// descriptor + RLE/offset/patch peak) and any temporary canonicalization bytes
/// against `res` BEFORE calling [`PreparedPrimitive::try_new`], retained until
/// the caller's `release_temp_decode` after `prepared` drops.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `res` cannot admit the
/// preparation or decoded codes buffers, or [`DataFusionError::External`] if
/// Vortex preparation or execution fails.
fn prepare_dict_codes_unsigned<C: FastLanesChunkUnpack>(
    codes: &VortexArrayRef,
    ancestors: &[Validity],
    ctx: &mut ExecutionCtx,
    res: &mut FusedReservation,
) -> DataFusionResult<Option<PreparedPrimitive<C>>> {
    let prep_aux_bytes = prepared_primitive_aux_bytes::<C>(codes.len());
    let _ = reserve_temp_decode(res, prep_aux_bytes)?;
    if let Some(p) = PreparedPrimitive::<C>::try_new(codes.clone(), ancestors, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
    {
        return Ok(Some(p));
    }
    let est_bytes = codes
        .len()
        .saturating_mul(size_of::<C>())
        .saturating_add(codes.len().div_ceil(8));
    let _ = reserve_temp_decode(res, est_bytes)?;
    let prim = codes
        .clone()
        .execute::<PrimitiveArray>(ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    PreparedPrimitive::<C>::try_new(prim.into_array(), ancestors, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))
}

/// Reads an `i64` value at `idx` from a signed integer [`PrimitiveArray`],
/// returning `None` if `idx` is out of bounds or `arr` is not a signed integer.
#[inline]
fn prim_array_i64(arr: &PrimitiveArray, idx: usize) -> Option<i64> {
    match arr.ptype() {
        PType::I8 => arr.as_slice::<i8>().get(idx).copied().map(i64::from),
        PType::I16 => arr.as_slice::<i16>().get(idx).copied().map(i64::from),
        PType::I32 => arr.as_slice::<i32>().get(idx).copied().map(i64::from),
        PType::I64 => arr.as_slice::<i64>().get(idx).copied(),
        _ => None,
    }
}

/// Reads a `u64` value at `idx` from an unsigned integer [`PrimitiveArray`],
/// returning `None` if `idx` is out of bounds or `arr` is not an unsigned
/// integer.
#[inline]
fn prim_array_u64(arr: &PrimitiveArray, idx: usize) -> Option<u64> {
    match arr.ptype() {
        PType::U8 => arr.as_slice::<u8>().get(idx).copied().map(u64::from),
        PType::U16 => arr.as_slice::<u16>().get(idx).copied().map(u64::from),
        PType::U32 => arr.as_slice::<u32>().get(idx).copied().map(u64::from),
        PType::U64 => arr.as_slice::<u64>().get(idx).copied(),
        _ => None,
    }
}

/// Reads a `usize` run-end boundary at `idx` from a `RunEnd` `ends` array,
/// returning `None` if `idx` is out of bounds, negative, or non-integer.
#[inline]
fn run_end_usize(ends: &PrimitiveArray, idx: usize) -> Option<usize> {
    match ends.ptype() {
        PType::U8 => ends.as_slice::<u8>().get(idx).copied().map(usize::from),
        PType::U16 => ends.as_slice::<u16>().get(idx).copied().map(usize::from),
        PType::U32 => ends
            .as_slice::<u32>()
            .get(idx)
            .copied()
            .and_then(|v| usize::try_from(v).ok()),
        PType::U64 => ends
            .as_slice::<u64>()
            .get(idx)
            .copied()
            .and_then(|v| usize::try_from(v).ok()),
        PType::I8 => ends
            .as_slice::<i8>()
            .get(idx)
            .copied()
            .and_then(|v| usize::try_from(v).ok()),
        PType::I16 => ends
            .as_slice::<i16>()
            .get(idx)
            .copied()
            .and_then(|v| usize::try_from(v).ok()),
        PType::I32 => ends
            .as_slice::<i32>()
            .get(idx)
            .copied()
            .and_then(|v| usize::try_from(v).ok()),
        PType::I64 => ends
            .as_slice::<i64>()
            .get(idx)
            .copied()
            .and_then(|v| usize::try_from(v).ok()),
        _ => None,
    }
}

/// Returns a [`DataFusionError::Execution`] for a valid (non-NULL) dictionary
/// code that exceeds `dict_len`.
#[inline]
fn dict_code_oob_error(code: u64, dict_len: usize) -> DataFusionError {
    DataFusionError::Execution(format!(
        "dictionary code {code} out of bounds for dictionary of length {dict_len}"
    ))
}

/// Converts a raw unsigned dictionary code into a checked index within
/// `0..dict_len`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `raw_u64` does not fit in `usize`
/// or exceeds `dict_len`.
#[inline]
fn resolve_dict_prim_code(raw_u64: u64, dict_len: usize) -> DataFusionResult<usize> {
    let code = usize::try_from(raw_u64).map_err(|_| dict_code_oob_error(raw_u64, dict_len))?;
    if code >= dict_len {
        return Err(dict_code_oob_error(raw_u64, dict_len));
    }
    Ok(code)
}

/// Accumulates collapsed signed integer runs from one decoded Pass-1 dictionary
/// code tile into `out_runs`, returning `(out_len, saw_null, supported)`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on an out-of-bounds valid dictionary
/// code.
fn collapse_pass1_dict_signed_tile<C: UnsignedTileInt>(
    values: &[C],
    validity: TileValidity<'_>,
    values_prim: &PrimitiveArray,
    val_mask: &vortex::mask::Mask,
    run: &mut (Option<i64>, bool),
    out_runs: &mut [(i64, bool); FL_CHUNK_SIZE],
) -> DataFusionResult<(usize, bool, bool)> {
    let (prev, run_dup) = run;
    let mut out_len = 0usize;
    let mut saw_null = false;
    let mut push_opt_code = |opt_code: Option<C>| -> DataFusionResult<bool> {
        let Some(raw_code) = opt_code else {
            if let Some(p) = prev.take() {
                out_runs[out_len] = (p, *run_dup);
                out_len += 1;
                *run_dup = false;
            }
            saw_null = true;
            return Ok(true);
        };
        let code = resolve_dict_prim_code(raw_code.into_u64(), values_prim.len())?;
        if !val_mask.value(code) {
            if let Some(p) = prev.take() {
                out_runs[out_len] = (p, *run_dup);
                out_len += 1;
                *run_dup = false;
            }
            saw_null = true;
            return Ok(true);
        }
        let Some(v) = prim_array_i64(values_prim, code) else {
            return Ok(false);
        };
        if *prev == Some(v) {
            *run_dup = true;
        } else {
            if let Some(p) = *prev {
                out_runs[out_len] = (p, *run_dup);
                out_len += 1;
            }
            *prev = Some(v);
            *run_dup = false;
        }
        Ok(true)
    };
    match validity {
        TileValidity::AllNull => {
            if let Some(p) = prev.take() {
                out_runs[out_len] = (p, *run_dup);
                out_len += 1;
                *run_dup = false;
            }
            if !values.is_empty() {
                saw_null = true;
            }
        }
        TileValidity::AllValid => {
            for &raw_code in values {
                if !push_opt_code(Some(raw_code))? {
                    return Ok((0, false, false));
                }
            }
        }
        TileValidity::Mask(mask) => {
            for (&raw_code, &is_valid) in values.iter().zip(mask.iter()) {
                if !push_opt_code(is_valid.then_some(raw_code))? {
                    return Ok((0, false, false));
                }
            }
        }
    }
    Ok((out_len, saw_null, true))
}

/// Streams prepared signed-dictionary code tiles into a Pass-1 `i64` scatter.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, out-of-bounds code, decode
/// error, or memory exhaustion.
fn scan_pass1_dict_signed_codes<C: TileScratchSlot + UnsignedTileInt>(
    codes: &VortexArrayRef,
    ancestors: &[Validity],
    values_prim: &PrimitiveArray,
    val_mask: &vortex::mask::Mask,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<bool> {
    let Some(prepared) =
        prepare_dict_codes_unsigned::<C>(codes, ancestors, span_ctx.ctx, span_ctx.scratch_res)?
    else {
        return Ok(false);
    };
    let scratch = span_ctx
        .scratch
        .get_or_alloc_for::<C>(span_ctx.scratch_res)?;
    let Pass1WorkerState::I64(scatter) = &mut *span_ctx.state else {
        return Ok(false);
    };
    let len = prepared.len();
    let mut row = 0usize;
    let mut run = (None::<i64>, false);
    while row < len {
        check_cancelled(span_ctx.cancel)?;
        let end = (row + FL_CHUNK_SIZE).min(len);
        let mut out_runs = [(0_i64, false); FL_CHUNK_SIZE];
        let mut run_tile = || -> DataFusionResult<(usize, bool, bool)> {
            let tile = prepared
                .decode_tile(row..end, scratch)
                .map_err(df_vortex_err)?;
            collapse_pass1_dict_signed_tile(
                tile.values,
                tile.validity,
                values_prim,
                val_mask,
                &mut run,
                &mut out_runs,
            )
        };
        #[cfg(any(test, feature = "test-support"))]
        let (out_len, saw_null, supported) =
            crate::fused::worker_span::run_in_worker_hot_loop_scope(&mut run_tile)?;
        #[cfg(not(any(test, feature = "test-support")))]
        let (out_len, saw_null, supported) = run_tile()?;
        if !supported {
            return Ok(false);
        }
        if let Some(d) = span_ctx.diag {
            d.pass1_prepared_tiles.add(1);
        }
        for &(v, dup) in &out_runs[..out_len] {
            scatter.record_run(v, v.cast_unsigned(), dup)?;
        }
        if saw_null {
            scatter.record_null();
        }
        row = end;
    }
    if let Some(p) = run.0 {
        scatter.record_run(p, p.cast_unsigned(), run.1)?;
    }
    Ok(true)
}

/// Consumes one decoded unsigned-dictionary code tile into `scatter`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on out-of-bounds code or memory exhaustion.
fn consume_pass1_dict_unsigned_tile<C: UnsignedTileInt>(
    values: &[C],
    validity: TileValidity<'_>,
    values_prim: &PrimitiveArray,
    val_mask: &vortex::mask::Mask,
    run: &mut (Option<u64>, bool),
    scatter: &mut Pass1PrimScatter<u64>,
) -> DataFusionResult<bool> {
    let (prev, run_dup) = run;
    let mut record_opt_code = |opt_code: Option<C>| -> DataFusionResult<bool> {
        let Some(raw_code) = opt_code else {
            if let Some(p) = prev.take() {
                scatter.record_run(p, p, *run_dup)?;
                *run_dup = false;
            }
            scatter.record_null();
            return Ok(true);
        };
        let code = resolve_dict_prim_code(raw_code.into_u64(), values_prim.len())?;
        if !val_mask.value(code) {
            if let Some(p) = prev.take() {
                scatter.record_run(p, p, *run_dup)?;
                *run_dup = false;
            }
            scatter.record_null();
            return Ok(true);
        }
        let Some(v) = prim_array_u64(values_prim, code) else {
            return Ok(false);
        };
        if *prev == Some(v) {
            *run_dup = true;
        } else {
            if let Some(p) = *prev {
                scatter.record_run(p, p, *run_dup)?;
            }
            *prev = Some(v);
            *run_dup = false;
        }
        Ok(true)
    };
    match validity {
        TileValidity::AllNull => {
            if let Some(p) = prev.take() {
                scatter.record_run(p, p, *run_dup)?;
                *run_dup = false;
            }
            if !values.is_empty() {
                scatter.record_null();
            }
        }
        TileValidity::AllValid => {
            for &raw_code in values {
                if !record_opt_code(Some(raw_code))? {
                    return Ok(false);
                }
            }
        }
        TileValidity::Mask(mask) => {
            for (&raw_code, &is_valid) in values.iter().zip(mask.iter()) {
                if !record_opt_code(is_valid.then_some(raw_code))? {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

/// Streams prepared unsigned-dictionary code tiles into a Pass-1 `u64` scatter.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, out-of-bounds code, decode
/// error, or memory exhaustion.
fn scan_pass1_dict_unsigned_codes<C: TileScratchSlot + UnsignedTileInt>(
    codes: &VortexArrayRef,
    ancestors: &[Validity],
    values_prim: &PrimitiveArray,
    val_mask: &vortex::mask::Mask,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<bool> {
    let Some(prepared) =
        prepare_dict_codes_unsigned::<C>(codes, ancestors, span_ctx.ctx, span_ctx.scratch_res)?
    else {
        return Ok(false);
    };
    let scratch = span_ctx
        .scratch
        .get_or_alloc_for::<C>(span_ctx.scratch_res)?;
    let Pass1WorkerState::U64(scatter) = &mut *span_ctx.state else {
        return Ok(false);
    };
    let len = prepared.len();
    let mut row = 0usize;
    let mut run = (None::<u64>, false);
    while row < len {
        check_cancelled(span_ctx.cancel)?;
        let end = (row + FL_CHUNK_SIZE).min(len);
        let tile = prepared
            .decode_tile(row..end, scratch)
            .map_err(df_vortex_err)?;
        if let Some(d) = span_ctx.diag {
            d.pass1_prepared_tiles.add(1);
        }
        if !consume_pass1_dict_unsigned_tile(
            tile.values,
            tile.validity,
            values_prim,
            val_mask,
            &mut run,
            scatter,
        )? {
            return Ok(false);
        }
        row = end;
    }
    if let Some(p) = run.0 {
        scatter.record_run(p, p, run.1)?;
    }
    Ok(true)
}

/// Dispatches Pass-1 primitive dictionary code scanning across unsigned code
/// widths (`u8`/`u16`/`u32`/`u64`) and signed/unsigned value families.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, out-of-bounds code, decode
/// error, or memory exhaustion.
fn dispatch_pass1_dict_prim_codes(
    code_ptype: PType,
    is_signed: bool,
    codes: &VortexArrayRef,
    ancestors: &[Validity],
    values_prim: &PrimitiveArray,
    val_mask: &vortex::mask::Mask,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<bool> {
    match (code_ptype, is_signed) {
        (PType::U8, true) => {
            scan_pass1_dict_signed_codes::<u8>(codes, ancestors, values_prim, val_mask, span_ctx)
        }
        (PType::U16, true) => {
            scan_pass1_dict_signed_codes::<u16>(codes, ancestors, values_prim, val_mask, span_ctx)
        }
        (PType::U32, true) => {
            scan_pass1_dict_signed_codes::<u32>(codes, ancestors, values_prim, val_mask, span_ctx)
        }
        (PType::U64, true) => {
            scan_pass1_dict_signed_codes::<u64>(codes, ancestors, values_prim, val_mask, span_ctx)
        }
        (PType::U8, false) => {
            scan_pass1_dict_unsigned_codes::<u8>(codes, ancestors, values_prim, val_mask, span_ctx)
        }
        (PType::U16, false) => {
            scan_pass1_dict_unsigned_codes::<u16>(codes, ancestors, values_prim, val_mask, span_ctx)
        }
        (PType::U32, false) => {
            scan_pass1_dict_unsigned_codes::<u32>(codes, ancestors, values_prim, val_mask, span_ctx)
        }
        (PType::U64, false) => {
            scan_pass1_dict_unsigned_codes::<u64>(codes, ancestors, values_prim, val_mask, span_ctx)
        }
        _ => Ok(false),
    }
}

/// Consumes a primitive-valued `Dict` span in Pass 1 by decoding its compact
/// dictionary `values` once and scanning `codes` in `<= 1,024`-row tiles into
/// `span_ctx.scratch`, with zero Arrow conversion.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, out-of-bounds valid
/// dictionary code, decode error, or memory exhaustion.
fn try_pass1_dict_primitive(
    sliced: &VortexArrayRef,
    ancestor: &Validity,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<bool> {
    let Some(dict_arr) = sliced.as_opt::<Dict>() else {
        return Ok(false);
    };
    let prev_reserved = span_ctx.scratch_res.reserved();
    let scratch_before = span_ctx.scratch.allocated_bytes();
    let values_raw = unwrap_or_exec_prim_extension(
        dict_arr.values().clone(),
        span_ctx.ctx,
        span_ctx.scratch_res,
    )?;
    let DType::Primitive(val_ptype, _) = *values_raw.dtype() else {
        release_temp_decode(
            span_ctx.scratch_res,
            prev_reserved,
            scratch_before,
            span_ctx.scratch.allocated_bytes(),
        );
        return Ok(false);
    };
    let values_est = values_raw
        .len()
        .saturating_mul(val_ptype.byte_width())
        .saturating_add(values_raw.len().div_ceil(8));
    let _ = reserve_temp_decode(span_ctx.scratch_res, values_est)?;
    let values_prim = values_raw
        .execute::<PrimitiveArray>(span_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let val_mask = values_prim
        .as_ref()
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(values_prim.len(), span_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let codes = dict_arr.codes().clone();
    let is_signed = matches!(
        values_prim.ptype(),
        PType::I8 | PType::I16 | PType::I32 | PType::I64
    );
    let is_unsigned = matches!(
        values_prim.ptype(),
        PType::U8 | PType::U16 | PType::U32 | PType::U64
    );
    let result = match codes.dtype() {
        DType::Primitive(code_ptype, _) if is_signed || is_unsigned => {
            let ancestors = std::slice::from_ref(ancestor);
            dispatch_pass1_dict_prim_codes(
                *code_ptype,
                is_signed,
                &codes,
                ancestors,
                &values_prim,
                &val_mask,
                span_ctx,
            )
        }
        _ => Ok(false),
    };
    drop(values_prim);
    drop(val_mask);
    release_temp_decode(
        span_ctx.scratch_res,
        prev_reserved,
        scratch_before,
        span_ctx.scratch.allocated_bytes(),
    );
    result
}

/// Decoded primitive `RunEnd` span buffers shared across Pass-1 ingestion and
/// Pass-2 probing so both passes share pre-admission, binary search, and
/// ancestor-validity handling.
struct DecodedRunEndPrim {
    ends: PrimitiveArray,
    values: PrimitiveArray,
    val_mask: vortex::mask::Mask,
    ancestor_mask: Option<vortex::mask::Mask>,
    base_offset: usize,
    window_end: usize,
}

impl DecodedRunEndPrim {
    /// Pre-admits and executes the `ends`, `values`, and validity masks of a
    /// non-empty primitive `RunEnd` array, returning `Ok(None)` if `sliced` is
    /// not a primitive `RunEnd` array.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on decode failure or memory exhaustion.
    fn try_decode(
        sliced: &VortexArrayRef,
        ancestor: &Validity,
        ctx: &mut ExecutionCtx,
        res: &mut FusedReservation,
    ) -> DataFusionResult<Option<Self>> {
        let Some(ree) = sliced.as_opt::<RunEnd>() else {
            return Ok(None);
        };
        let DType::Primitive(val_ptype, _) = *ree.values().dtype() else {
            return Ok(None);
        };
        let span_len = ree.len();
        let ends_width = match ree.ends().dtype() {
            DType::Primitive(p, _) => p.byte_width(),
            _ => size_of::<u64>(),
        };
        let num_runs_est = ree.ends().len();
        let est_bytes = num_runs_est
            .saturating_mul(ends_width.saturating_add(val_ptype.byte_width()))
            .saturating_add(num_runs_est.div_ceil(8))
            .saturating_add(span_len.div_ceil(8));
        let _ = reserve_temp_decode(res, est_bytes)?;

        let ends = ree
            .ends()
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let values = ree
            .values()
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let val_mask = values
            .as_ref()
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?
            .execute_mask(values.len(), ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let ancestor_mask = match ancestor {
            Validity::NonNullable | Validity::AllValid => None,
            _ => Some(
                ancestor
                    .execute_mask(span_len, ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?,
            ),
        };
        let base_offset = ree.offset();
        Ok(Some(Self {
            ends,
            values,
            val_mask,
            ancestor_mask,
            base_offset,
            window_end: base_offset.saturating_add(span_len),
        }))
    }

    /// Binary-searches `self.ends` for the first run ending strictly past
    /// `self.base_offset`, returning `None` if an end index is non-integer.
    fn first_run_idx(&self) -> Option<usize> {
        let mut lo = 0usize;
        let mut hi = self.ends.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let end_val = run_end_usize(&self.ends, mid)?;
            if end_val <= self.base_offset {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Some(lo)
    }

    /// Counts valid rows in `local_start..local_end` under `self.ancestor_mask`,
    /// returning `(valid_count, saw_null)`.
    fn count_valid_rows(&self, local_start: usize, local_end: usize) -> (usize, bool) {
        match self.ancestor_mask.as_ref() {
            None => (local_end - local_start, false),
            Some(mask) => {
                let mut cnt = 0usize;
                let mut saw_null = false;
                for r in local_start..local_end {
                    if mask.value(r) {
                        cnt += 1;
                    } else {
                        saw_null = true;
                    }
                }
                (cnt, saw_null)
            }
        }
    }

    /// Consumes decoded runs into a Pass-1 typed scatter buffer.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation or memory exhaustion.
    fn consume_pass1<T: Pass1ScalarKey>(
        &self,
        scatter: &mut Pass1PrimScatter<T>,
        cancel: Option<&CancellationToken>,
        extract_val: impl Fn(&PrimitiveArray, usize) -> Option<T>,
        to_u64: impl Fn(T) -> u64,
    ) -> DataFusionResult<bool> {
        let Some(mut run_idx) = self.first_run_idx() else {
            return Ok(false);
        };
        let num_runs = self.ends.len();
        let mut pos = self.base_offset;
        while pos < self.window_end && run_idx < num_runs {
            check_cancelled(cancel)?;
            let Some(end_val) = run_end_usize(&self.ends, run_idx) else {
                return Ok(false);
            };
            let run_hi = end_val.min(self.window_end);
            if run_hi > pos {
                let local_start = pos - self.base_offset;
                let local_end = run_hi - self.base_offset;
                if self.val_mask.value(run_idx) {
                    let Some(v) = extract_val(&self.values, run_idx) else {
                        return Ok(false);
                    };
                    let (valid_count, saw_null) = self.count_valid_rows(local_start, local_end);
                    if saw_null {
                        scatter.record_null();
                    }
                    if valid_count > 0 {
                        scatter.record_run(v, to_u64(v), valid_count > 1)?;
                    }
                } else {
                    scatter.record_null();
                }
                pos = run_hi;
            }
            run_idx += 1;
        }
        Ok(true)
    }

    /// Probes decoded runs in Pass 2 against `admission`, appending admitted
    /// row indices offset by `local_start` into `admitted_rows`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    fn probe_pass2(
        &self,
        local_start: usize,
        admit_null: bool,
        admission: &CompactAdmitSet,
        admitted_rows: &mut Vec<u32>,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<bool> {
        let Some(mut run_idx) = self.first_run_idx() else {
            return Ok(false);
        };
        let num_runs = self.ends.len();
        let mut pos = self.base_offset;
        while pos < self.window_end && run_idx < num_runs {
            check_cancelled(cancel)?;
            let Some(end_val) = run_end_usize(&self.ends, run_idx) else {
                return Ok(false);
            };
            let run_hi = end_val.min(self.window_end);
            if run_hi > pos {
                let Some(val_admitted) = self.run_value_admitted(run_idx, admit_null, admission)
                else {
                    return Ok(false);
                };
                self.emit_admitted_run_rows(
                    local_start,
                    pos - self.base_offset,
                    run_hi - self.base_offset,
                    val_admitted,
                    admit_null,
                    admitted_rows,
                );
                pos = run_hi;
            }
            run_idx += 1;
        }
        Ok(true)
    }

    /// Checks whether the run value at `run_idx` is admitted under `admission`.
    fn run_value_admitted(
        &self,
        run_idx: usize,
        admit_null: bool,
        admission: &CompactAdmitSet,
    ) -> Option<bool> {
        if !self.val_mask.value(run_idx) {
            return Some(admit_null);
        }
        match admission {
            CompactAdmitSet::I64(set) => {
                let v = prim_array_i64(&self.values, run_idx)?;
                Some(set.is_admitted(v.cast_unsigned()))
            }
            CompactAdmitSet::U64(set) => {
                let v = prim_array_u64(&self.values, run_idx)?;
                Some(set.is_admitted(v))
            }
            _ => None,
        }
    }

    /// Appends admitted row indices for `run_local_start..run_local_end` into
    /// `admitted_rows`.
    fn emit_admitted_run_rows(
        &self,
        local_start: usize,
        run_local_start: usize,
        run_local_end: usize,
        val_admitted: bool,
        admit_null: bool,
        admitted_rows: &mut Vec<u32>,
    ) {
        match self.ancestor_mask.as_ref() {
            None => {
                if val_admitted {
                    for r in run_local_start..run_local_end {
                        admitted_rows.push(u32::try_from(local_start + r).unwrap_or(u32::MAX));
                    }
                }
            }
            Some(mask) => {
                for r in run_local_start..run_local_end {
                    let ok = if mask.value(r) {
                        val_admitted
                    } else {
                        admit_null
                    };
                    if ok {
                        admitted_rows.push(u32::try_from(local_start + r).unwrap_or(u32::MAX));
                    }
                }
            }
        }
    }
}

/// Consumes a primitive-valued `RunEnd` span in Pass 1 run-by-run without
/// expanding runs or converting to Arrow.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn try_pass1_run_end_primitive(
    sliced: &VortexArrayRef,
    ancestor: &Validity,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<bool> {
    if sliced.is_empty() && sliced.as_opt::<RunEnd>().is_some() {
        return Ok(matches!(
            sliced.as_opt::<RunEnd>().map(|r| r.values().dtype()),
            Some(DType::Primitive(_, _))
        ));
    }
    let prev_reserved = span_ctx.scratch_res.reserved();
    let scratch_before = span_ctx.scratch.allocated_bytes();
    let Some(decoded) =
        DecodedRunEndPrim::try_decode(sliced, ancestor, span_ctx.ctx, span_ctx.scratch_res)?
    else {
        return Ok(false);
    };
    let res = match &mut *span_ctx.state {
        Pass1WorkerState::I64(scatter) => {
            decoded.consume_pass1(scatter, span_ctx.cancel, prim_array_i64, i64::cast_unsigned)
        }
        Pass1WorkerState::U64(scatter) => {
            decoded.consume_pass1(scatter, span_ctx.cancel, prim_array_u64, |v| v)
        }
        _ => Ok(false),
    };
    if matches!(res, Ok(true))
        && let Some(d) = span_ctx.diag
    {
        d.pass1_prepared_tiles.add(1);
    }
    drop(decoded);
    release_temp_decode(
        span_ctx.scratch_res,
        prev_reserved,
        scratch_before,
        span_ctx.scratch.allocated_bytes(),
    );
    res
}

/// Consecutive-code run-collapsing state for Pass-1 byte-dictionary scanning.
#[derive(Default)]
struct Pass1DictBytesRun {
    last_code: Option<u32>,
    last_slot: Option<(usize, usize)>,
}

impl Pass1DictBytesRun {
    /// Clears the active run when a null value interrupts consecutive codes.
    #[inline]
    fn reset(&mut self) {
        self.last_code = None;
        self.last_slot = None;
    }

    /// Records one valid dictionary code into the owning byte shard, collapsing
    /// consecutive identical codes without rehashing.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on out-of-bounds code or memory exhaustion.
    fn record_code(
        &mut self,
        raw_u64: u64,
        dict_slice: &DictValuesSlice,
        shards: &mut [Pass1BytesBare],
        part_mask: usize,
        hasher: &LocalByteHasher,
    ) -> DataFusionResult<()> {
        let code =
            u32::try_from(raw_u64).map_err(|_| dict_code_oob_error(raw_u64, dict_slice.len()))?;
        if self.last_code == Some(code)
            && let Some((part, slot)) = self.last_slot
        {
            shards[part].mark_slot_dup(slot);
            return Ok(());
        }
        match dict_slice.get_opt_bytes(code)? {
            None => {
                self.reset();
                shards[0].record_null();
            }
            Some(b) => {
                let h = HashedStringKey::hash_bytes(b, hasher);
                let part = partition_for_hash(h, part_mask);
                let slot = shards[part].record_bytes_with_hash(b, h)?;
                self.last_code = Some(code);
                self.last_slot = Some((part, slot));
            }
        }
        Ok(())
    }
}

/// Streams prepared byte-dictionary code tiles of unsigned width `C` into
/// Pass-1 byte shards.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, out-of-bounds code, decode
/// error, or memory exhaustion.
fn scan_pass1_dict_bytes_codes<C: TileScratchSlot + UnsignedTileInt>(
    codes: &VortexArrayRef,
    ancestors: &[Validity],
    dict_slice: &DictValuesSlice,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<bool> {
    let Some(prepared) =
        prepare_dict_codes_unsigned::<C>(codes, ancestors, span_ctx.ctx, span_ctx.scratch_res)?
    else {
        return Ok(false);
    };
    let scratch = span_ctx
        .scratch
        .get_or_alloc_for::<C>(span_ctx.scratch_res)?;
    let Pass1WorkerState::Bytes {
        shards,
        part_mask,
        hasher,
    } = &mut *span_ctx.state
    else {
        return Ok(false);
    };
    let mask = *part_mask;
    let len = prepared.len();
    let mut row = 0usize;
    let mut run = Pass1DictBytesRun::default();
    while row < len {
        check_cancelled(span_ctx.cancel)?;
        let end = (row + FL_CHUNK_SIZE).min(len);
        let tile = prepared
            .decode_tile(row..end, scratch)
            .map_err(df_vortex_err)?;
        if let Some(d) = span_ctx.diag {
            d.pass1_prepared_tiles.add(1);
        }
        match tile.validity {
            TileValidity::AllNull => {
                run.reset();
                if !tile.values.is_empty() {
                    shards[0].record_null();
                }
            }
            TileValidity::AllValid => {
                for &raw_code in tile.values {
                    run.record_code(raw_code.into_u64(), dict_slice, shards, mask, hasher)?;
                }
            }
            TileValidity::Mask(tile_mask) => {
                for (&raw_code, &is_valid) in tile.values.iter().zip(tile_mask.iter()) {
                    if is_valid {
                        run.record_code(raw_code.into_u64(), dict_slice, shards, mask, hasher)?;
                    } else {
                        run.reset();
                        shards[0].record_null();
                    }
                }
            }
        }
        row = end;
    }
    Ok(true)
}

/// Consumes a string/binary `Dict` span in Pass 1 by resolving the dictionary
/// values slice once and scanning `codes` via [`PreparedPrimitive`] tiles into
/// `span_ctx.scratch`, with zero Arrow conversion.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn try_pass1_dict_bytes(
    sliced: &VortexArrayRef,
    ancestor: &Validity,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<bool> {
    let Some(dict_arr) = sliced.as_opt::<Dict>() else {
        return Ok(false);
    };
    let Some(dict_slice) = resolve_pass2_dict_values_slice(dict_arr.values(), span_ctx.ctx)? else {
        return Ok(false);
    };
    let codes = dict_arr.codes().clone();
    let DType::Primitive(code_ptype, _) = codes.dtype() else {
        return Ok(false);
    };
    let prev_reserved = span_ctx.scratch_res.reserved();
    let scratch_before = span_ctx.scratch.allocated_bytes();
    let ancestors = std::slice::from_ref(ancestor);
    let res = match code_ptype {
        PType::U8 => scan_pass1_dict_bytes_codes::<u8>(&codes, ancestors, &dict_slice, span_ctx),
        PType::U16 => scan_pass1_dict_bytes_codes::<u16>(&codes, ancestors, &dict_slice, span_ctx),
        PType::U32 => scan_pass1_dict_bytes_codes::<u32>(&codes, ancestors, &dict_slice, span_ctx),
        PType::U64 => scan_pass1_dict_bytes_codes::<u64>(&codes, ancestors, &dict_slice, span_ctx),
        _ => Ok(false),
    };
    release_temp_decode(
        span_ctx.scratch_res,
        prev_reserved,
        scratch_before,
        span_ctx.scratch.allocated_bytes(),
    );
    res
}

/// Consumes a `DType::Utf8` or `DType::Binary` span in Pass 1 directly via
/// [`VarBinViewArray`] without Arrow conversion.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn try_pass1_varbinview_bytes(
    sliced: &VortexArrayRef,
    ancestor: &Validity,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<bool> {
    if !matches!(sliced.dtype(), DType::Utf8(_) | DType::Binary(_)) {
        return Ok(false);
    }
    let est_bytes = sliced
        .len()
        .saturating_mul(16)
        .saturating_add(sliced.len().div_ceil(8).saturating_mul(2));
    let prev_reserved = reserve_temp_decode(span_ctx.scratch_res, est_bytes)?;
    let scratch_before = span_ctx.scratch.allocated_bytes();
    let Pass1WorkerState::Bytes {
        shards,
        part_mask,
        hasher,
    } = &mut *span_ctx.state
    else {
        release_temp_decode(
            span_ctx.scratch_res,
            prev_reserved,
            scratch_before,
            span_ctx.scratch.allocated_bytes(),
        );
        return Ok(false);
    };
    let vbv = sliced
        .clone()
        .execute::<VarBinViewArray>(span_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let len = vbv.len();
    let val_mask = vbv
        .as_ref()
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(len, span_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let anc_mask = match ancestor {
        Validity::NonNullable | Validity::AllValid => None,
        _ => Some(
            ancestor
                .execute_mask(len, span_ctx.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?,
        ),
    };
    let mask = *part_mask;
    let mut last_slot: Option<(usize, usize)> = None;
    let mut last_bytes: Option<&[u8]> = None;
    for row in 0..len {
        if (row & CANCEL_POLL_MASK) == 0 {
            check_cancelled(span_ctx.cancel)?;
        }
        if !ancestor_is_valid(anc_mask.as_ref(), row) || !val_mask.value(row) {
            last_slot = None;
            last_bytes = None;
            shards[0].record_null();
            continue;
        }
        let b = varbinview_bytes_at(&vbv, row);
        if let (Some((part, slot)), Some(prev_b)) = (last_slot, last_bytes)
            && prev_b == b
        {
            shards[part].mark_slot_dup(slot);
            continue;
        }
        let h = HashedStringKey::hash_bytes(b, hasher);
        let part = partition_for_hash(h, mask);
        let slot = shards[part].record_bytes_with_hash(b, h)?;
        last_slot = Some((part, slot));
        last_bytes = Some(b);
    }
    drop(vbv);
    drop(val_mask);
    drop(anc_mask);
    release_temp_decode(
        span_ctx.scratch_res,
        prev_reserved,
        scratch_before,
        span_ctx.scratch.allocated_bytes(),
    );
    Ok(true)
}

/// Consumes a `DType::Bool` span in Pass 1 directly via [`BoolArray`] without
/// Arrow conversion.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation or decode error.
fn try_pass1_bool(
    sliced: &VortexArrayRef,
    ancestor: &Validity,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<bool> {
    if !matches!(sliced.dtype(), DType::Bool(_)) {
        return Ok(false);
    }
    let est_bytes = sliced.len().div_ceil(8).saturating_mul(3);
    let prev_reserved = reserve_temp_decode(span_ctx.scratch_res, est_bytes)?;
    let scratch_before = span_ctx.scratch.allocated_bytes();
    let Pass1WorkerState::Bool {
        false_state,
        true_state,
        has_null,
    } = &mut *span_ctx.state
    else {
        release_temp_decode(
            span_ctx.scratch_res,
            prev_reserved,
            scratch_before,
            span_ctx.scratch.allocated_bytes(),
        );
        return Ok(false);
    };
    let bool_arr = sliced
        .clone()
        .execute::<BoolArray>(span_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let len = bool_arr.len();
    let val_mask = bool_arr
        .as_ref()
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(len, span_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let anc_mask = match ancestor {
        Validity::NonNullable | Validity::AllValid => None,
        _ => Some(
            ancestor
                .execute_mask(len, span_ctx.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?,
        ),
    };
    let bits = bool_arr.to_bit_buffer();
    for row in 0..len {
        if (row & CANCEL_POLL_MASK) == 0 {
            check_cancelled(span_ctx.cancel)?;
        }
        if !ancestor_is_valid(anc_mask.as_ref(), row) || !val_mask.value(row) {
            *has_null = true;
            continue;
        }
        if bits.value(row) {
            *true_state = true_state.saturating_add(1).min(2);
        } else {
            *false_state = false_state.saturating_add(1).min(2);
        }
    }
    drop(bits);
    drop(bool_arr);
    drop(val_mask);
    drop(anc_mask);
    release_temp_decode(
        span_ctx.scratch_res,
        prev_reserved,
        scratch_before,
        span_ctx.scratch.allocated_bytes(),
    );
    Ok(true)
}
