/// Returns `Some(tk)` when `spec` and `top_k` qualify for the compact
/// fingerprint-count Top-K fast path: single direct string/binary dictionary
/// `GROUP BY` (no `key_expr`) with `COUNT(*)` / `COUNT(col)` aggregates only
/// and a positive `ORDER BY count DESC LIMIT K` bound in `Single`/`Final` mode.
#[must_use]
fn is_compact_fingerprint_top_k_eligible(
    spec: &FusedDictGroupSpec,
    top_k: Option<DictTopKSpec>,
    having_count_floor: Option<DictHavingCountFloor>,
) -> Option<DictTopKSpec> {
    if spec.output_mode == AggregateOutputMode::Partial
        || spec.key_expr.is_some()
        || having_count_floor.is_some()
    {
        return None;
    }
    let tk = top_k?;
    if tk.limit == 0 || spec.aggs.is_empty() || tk.count_agg_idx >= spec.aggs.len() {
        return None;
    }
    if !spec.aggs.iter().all(|a| {
        matches!(
            a,
            DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol
        )
    }) {
        return None;
    }
    if !matches!(
        spec.key_output_type,
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    ) {
        return None;
    }
    Some(tk)
}

/// Derives the power-of-two owner radix partition count `P` for compact
/// fingerprint-count Top-K execution from CPU concurrency (`target_partitions`)
/// and `pool`'s configured memory limit.
#[must_use]
fn choose_compact_partition_count(
    worker_count: usize,
    target_partitions: usize,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> usize {
    let desired = target_partitions
        .max(1)
        .next_power_of_two()
        .saturating_mul(4);
    match pool.memory_limit() {
        MemoryLimit::Finite(limit) => {
            let header_budget = limit / 16;
            let per_part_headers = worker_count
                .max(1)
                .saturating_mul(size_of::<CompactPartitionBlocks>());
            let max_by_mem = header_budget
                .checked_div(per_part_headers)
                .map_or(desired, |v| v.max(1));
            let bounded = desired.min(max_by_mem);
            // Round down to the largest power of two <= bounded.
            let highest_bit = usize::BITS - 1 - bounded.leading_zeros();
            (1_usize << highest_bit).max(1)
        }
        _ => desired,
    }
}

/// Shared immutable context passed to each spawned [`run_compact_morsel_worker`].
struct CompactMorselWorkerShared {
    /// Work-stealing contiguous morsel scheduler.
    scheduler: Arc<MorselScheduler>,
    /// Per-pass shared file-scan pool opening one Vortex scan per physical file.
    scan_pool: Arc<SharedFileScanPool>,
    /// Immutable grouped-scan specification.
    spec: Arc<FusedDictGroupSpec>,
    /// Object store backing the Vortex files.
    object_store: Arc<dyn ObjectStore>,
    /// Number of owner radix partitions (`P`, power of two).
    num_parts: usize,
    /// Optional cooperative cancellation token.
    cancel: Option<CancellationToken>,
    /// Optional REQ-011 work-diagnostic counters.
    work_diag: Option<DictWorkDiagnosticCounts>,
    /// Substrate diagnostic counter handles.
    substrate: DictGroupSubstrateMetrics,
    /// Query memory pool for worker-local [`FusedReservation`].
    pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    /// Optional execution-local barrier for overlap and cancellation tests.
    #[cfg(test)]
    worker_barrier: Option<Arc<tokio::sync::Barrier>>,
    /// Optional execution-local counter incremented once per worker that
    /// processes at least one scan batch.
    #[cfg(test)]
    active_workers: Option<Arc<AtomicUsize>>,
}

/// Runs one work-stealing morsel worker for the compact fingerprint-count Top-K
/// path, counting live dictionary codes per slice and scattering 24-byte
/// [`super::dictionary::countwalk::CompactHashRecord`]s directly into `shared.num_parts` radix partitions
/// without worker-local string interning.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool rejects
/// scratch, counter, or partition growth; [`DataFusionError::Execution`] if
/// `shared.cancel` fires; or propagates any Vortex scan or decode error.
async fn run_compact_morsel_worker(
    worker_idx: usize,
    seed_morsel: Morsel,
    shared: Arc<CompactMorselWorkerShared>,
) -> DataFusionResult<(FusedReservation, CompactFingerprintCollector)> {
    let mut collector = CompactFingerprintCollector::new(&shared.spec.aggs, shared.num_parts);
    let mut reservation = FusedReservation::new(
        format!("FusedDictGroupExec[compact_w:{worker_idx}]"),
        &shared.pool,
    );
    let required_scratch =
        size_of::<PrimitiveTileScratch<u32>>().max(MIN_SCRATCH_RESERVATION_BYTES);
    reservation.sync_exact(required_scratch.saturating_add(collector.allocated_bytes()))?;
    let mut scratch = CodeTileScratch::new_u32();
    let mut dict_state = RetainedDictState::new();

    #[cfg(test)]
    if let Some(barrier) = &shared.worker_barrier {
        match &shared.cancel {
            Some(token) => tokio::select! {
                biased;
                () = token.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                _ = barrier.wait() => {}
            },
            None => {
                let _ = barrier.wait().await;
            }
        }
    }

    let vx_session = shared.spec.vortex_source.vortex_session().clone();
    let mut ctx = vx_session.create_execution_ctx();

    let mut scan_counts = WorkerScanCounts::default();
    let mut w_segments_scanned = 0usize;
    let mut next_morsel: Option<Morsel> = Some(seed_morsel);
    while let Some(morsel) = next_morsel {
        if shared
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }

        if let Some(stream_mutex) = shared
            .scan_pool
            .get_or_open(
                &morsel,
                &shared.spec.vortex_source,
                &shared.object_store,
                &shared.spec.file_scan_config,
                shared.cancel.as_ref(),
                &mut scan_counts,
            )
            .await?
        {
            while let Some(batch) =
                next_shared_scan_batch(stream_mutex, shared.cancel.as_ref()).await?
            {
                w_segments_scanned = w_segments_scanned.saturating_add(1);
                let mut scan_ctx = CompactDictScanBatchCtx {
                    source_scan_col: shared.spec.source_scan_col,
                    source_field: &shared.spec.source_field,
                    collector: &mut collector,
                    scratch: &mut scratch,
                    dict_state: &mut dict_state,
                    ctx: &mut ctx,
                    cancel: shared.cancel.as_ref(),
                    work_diag: shared.work_diag.as_ref(),
                    reservation: &mut reservation,
                };
                consume_dict_scan_batch_compact(batch, &mut scan_ctx)?;
            }
        } else {
            let morsel_units = morsel.units;
            scan_counts.files_opened = scan_counts.files_opened.saturating_add(1);
            scan_counts.scans_built = scan_counts.scans_built.saturating_add(1);
            scan_counts.bytes_read = scan_counts
                .bytes_read
                .saturating_add(file_scanned_bytes(&morsel.file));
            let open_fut = shared.spec.vortex_source.open_scan_batches(
                Arc::clone(&shared.object_store),
                &shared.spec.file_scan_config,
                morsel.group_idx,
                morsel.file,
            )?;

            let mut batch_stream = match &shared.cancel {
                Some(token) => tokio::select! {
                    biased;
                    () = token.cancelled() => {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    res = open_fut => res?,
                },
                None => open_fut.await?,
            };

            let mut morsel_batches = 0usize;
            loop {
                let next_item = match &shared.cancel {
                    Some(token) => tokio::select! {
                        biased;
                        () = token.cancelled() => {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        item = batch_stream.next() => item,
                    },
                    None => batch_stream.next().await,
                };
                let Some(item) = next_item else {
                    break;
                };
                let batch = item?;
                morsel_batches = morsel_batches.saturating_add(1);
                w_segments_scanned = w_segments_scanned.saturating_add(1);
                let mut scan_ctx = CompactDictScanBatchCtx {
                    source_scan_col: shared.spec.source_scan_col,
                    source_field: &shared.spec.source_field,
                    collector: &mut collector,
                    scratch: &mut scratch,
                    dict_state: &mut dict_state,
                    ctx: &mut ctx,
                    cancel: shared.cancel.as_ref(),
                    work_diag: shared.work_diag.as_ref(),
                    reservation: &mut reservation,
                };
                consume_dict_scan_batch_compact(batch, &mut scan_ctx)?;
            }
            if morsel_batches == 0 {
                shared
                    .scheduler
                    .record_skipped_for_worker(worker_idx, morsel_units);
            }
        }

        next_morsel = shared.scheduler.next_for_worker(worker_idx);
    }

    if w_segments_scanned > 0 {
        #[cfg(test)]
        if let Some(active) = &shared.active_workers {
            active.fetch_add(1, Ordering::Relaxed);
        }
    }

    shared.substrate.files_opened.add(scan_counts.files_opened);
    shared.substrate.scans_built.add(scan_counts.scans_built);
    GROUPED_EXEC_SCANS_BUILT.fetch_add(
        u64::try_from(scan_counts.scans_built).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
    shared.substrate.segments_scanned.add(w_segments_scanned);
    shared.substrate.bytes_read.add(scan_counts.bytes_read);
    dict_state.flush_compact(
        &mut collector,
        &scratch,
        shared.cancel.as_ref(),
        &mut reservation,
    )?;
    dict_state.unbind();
    drop(dict_state);
    drop(scratch);
    collector.finalize_fallback_into_partitions(&mut reservation)?;
    reservation.sync_exact(collector.allocated_bytes())?;
    // Return `(reservation, collector)` so Rust's forward tuple drop order
    // releases `reservation` BEFORE `collector` drops and parks blocks in
    // `oracle_region_depot()` if a completed JoinSet result is discarded.
    Ok((reservation, collector))
}

/// Borrowed execution context for [`execute_compact_fingerprint_top_k`].
struct CompactTopKExecCtx<'a> {
    /// Immutable grouped-scan specification.
    spec: &'a Arc<FusedDictGroupSpec>,
    /// Partition-filtered file scan configuration.
    filtered_config: &'a FileScanConfig,
    /// Object store backing the Vortex files.
    object_store: &'a Arc<dyn ObjectStore>,
    /// Configured parallel worker budget (`target_partitions`).
    target_partitions: usize,
    /// Validated count-descending Top-K contract.
    top_k: DictTopKSpec,
    /// Optional REQ-011 work-diagnostic counters.
    work_diag: Option<&'a DictWorkDiagnosticCounts>,
    /// Substrate diagnostic counter handles.
    substrate: &'a DictGroupSubstrateMetrics,
    /// Parent execution cancellation token (child token is created locally so
    /// OOM fallback does not cancel the parent execution).
    exec_cancel: &'a CancellationToken,
    /// Query memory pool.
    pool: &'a Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    /// Optional execution-local test hooks.
    #[cfg(test)]
    test_hooks: Option<&'a DictExecTestHooks>,
}

/// Per-worker chunk list for one owner compact radix partition.
type CompactPartChunkList = Vec<(u32, CompactPartitionBlocks)>;

/// Owned compact radix partition slot claimed exclusively by one merge worker.
type CompactPartSlot = std::sync::Mutex<Option<CompactPartChunkList>>;

/// RAII guard over a claimed compact radix partition's worker chunks that
/// releases each chunk's bytes from its scan-worker [`FusedReservation`] BEFORE
/// dropping [`CompactPartitionBlocks`] (which parks blocks back in
/// [`crate::oracle::memory::oracle_region_depot`]) on every exit path (normal
/// completion, error, cancellation, or unwind).
struct CompactPartChunksGuard<'a> {
    /// Claimed per-worker block chains for one owner radix partition.
    chunks: CompactPartChunkList,
    /// Shared per-worker reservations covering live [`CompactPartitionBlocks`].
    worker_reservations: &'a [std::sync::Mutex<FusedReservation>],
}

impl Drop for CompactPartChunksGuard<'_> {
    /// Shrinks each worker's [`FusedReservation`] (even across mutex poisoning)
    /// by its partition block chain's exact byte footprint before dropping
    /// [`CompactPartitionBlocks`] so parked depot blocks are never
    /// double-counted against active query reservations.
    fn drop(&mut self) {
        for (w_idx, part_blocks) in self.chunks.drain(..) {
            let freed_bytes = part_blocks.allocated_bytes();
            let mut res = self.worker_reservations[w_idx as usize]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            res.shrink_up_to(freed_bytes);
            drop(res);
            drop(part_blocks);
        }
    }
}

/// RAII cleanup guard for unclaimed [`CompactPartSlot`]s in `shared_parts` so
/// early return, cancellation, or unwind shrinks each scan-worker
/// [`FusedReservation`] BEFORE dropping [`CompactPartitionBlocks`] (which parks
/// blocks back into [`crate::oracle::memory::oracle_region_depot`]).
struct CompactSharedPartsCleanupGuard {
    /// Shared owner radix partition slots that may still hold unclaimed chunks
    /// on early cancellation or merge error.
    shared_parts: Arc<Vec<CompactPartSlot>>,
    /// Shared per-worker reservations covering live [`CompactPartitionBlocks`].
    worker_reservations: Arc<Vec<std::sync::Mutex<FusedReservation>>>,
}

impl Drop for CompactSharedPartsCleanupGuard {
    /// Drains any unclaimed partition slots, shrinking each chunk's worker
    /// [`FusedReservation`] (even across mutex poisoning) before dropping
    /// [`CompactPartitionBlocks`] so blocks are never parked in
    /// [`crate::oracle::memory::oracle_region_depot`] while still charged.
    fn drop(&mut self) {
        for slot in self.shared_parts.iter() {
            let mut slot_guard = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(chunks) = slot_guard.take() {
                drop(slot_guard);
                for (w_idx, part_blocks) in chunks {
                    let freed_bytes = part_blocks.allocated_bytes();
                    let mut res = self.worker_reservations[w_idx as usize]
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    res.shrink_up_to(freed_bytes);
                    drop(res);
                    drop(part_blocks);
                }
            }
        }
    }
}

/// Executes the compact fingerprint-count Top-K fast path across parallel scan
/// workers and parallel owner radix partition resolvers.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if any compact buffer or
/// hash-bucket table exceeds `ctx.pool` (allowing the caller to fall back
/// cleanly to the bounded generic path), [`DataFusionError::Execution`] on
/// cancellation or worker join failure, or propagates any scan/decode error.
async fn execute_compact_fingerprint_top_k(
    ctx: CompactTopKExecCtx<'_>,
) -> DataFusionResult<RetainedBatches> {
    let spec = ctx.spec;
    let filtered_config = ctx.filtered_config;
    let object_store = ctx.object_store;
    let target_partitions = ctx.target_partitions;
    let top_k = ctx.top_k;
    let work_diag = ctx.work_diag;
    let substrate = ctx.substrate;
    let pool = ctx.pool;
    #[cfg(test)]
    let test_hooks = ctx.test_hooks;

    let compact_cancel = ctx.exec_cancel.child_token();
    let _compact_cancel_guard = CancelOnDropGuard(compact_cancel.clone());

    // Bind `hash_only_cols` strictly for the proven-eligible grouped column
    // (no pushed/residual predicate, projection, partition, or unknown
    // dependency on its bytes). The RAII guard clears `hash_only_cols` on
    // completion, error, OOM fallback, or cancellation.
    let _hash_only_guard = prove_compact_hash_only_col_id(spec).map(|col_id| {
        crate::oracle::vortex_scan::scoped_bind_hash_only_cols(&spec.vortex_source, [col_id])
    });

    let mut scheduler_reservation = FusedReservation::new("FusedDictGroupExec[scheduler]", pool);
    let seed_bytes = target_partitions.saturating_mul(size_of::<(usize, Morsel)>());
    let scheduler = Arc::new(MorselScheduler::try_new_per_file_reserved(
        filtered_config,
        target_partitions,
        seed_bytes,
        &mut scheduler_reservation,
    )?);
    let scan_pool = Arc::new(SharedFileScanPool::try_new_reserved(
        filtered_config,
        &mut scheduler_reservation,
    )?);

    let mut seeds: Vec<(usize, Morsel)> = Vec::with_capacity(target_partitions);
    for worker_idx in 0..target_partitions {
        if let Some(morsel) = scheduler.next_for_worker(worker_idx) {
            seeds.push((worker_idx, morsel));
        }
    }
    if seeds.is_empty() {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }

    #[cfg(test)]
    if let Some(hooks) = test_hooks {
        hooks.spawned_workers.store(seeds.len(), Ordering::Relaxed);
    }

    let worker_count = seeds.len();
    let num_parts = choose_compact_partition_count(worker_count, target_partitions, pool);
    #[cfg(test)]
    if let Some(hooks) = test_hooks {
        hooks
            .compact_render_metrics
            .radix_partitions
            .store(num_parts, Ordering::Relaxed);
    }

    let shared_worker = Arc::new(CompactMorselWorkerShared {
        scheduler: Arc::clone(&scheduler),
        scan_pool: Arc::clone(&scan_pool),
        spec: Arc::clone(spec),
        object_store: Arc::clone(object_store),
        num_parts,
        cancel: Some(compact_cancel.clone()),
        work_diag: work_diag.cloned(),
        substrate: substrate.clone(),
        pool: Arc::clone(pool),
        #[cfg(test)]
        worker_barrier: test_hooks.and_then(|h| h.worker_barrier.clone()),
        #[cfg(test)]
        active_workers: test_hooks.map(|h| Arc::clone(&h.active_workers)),
    });
    let mut scan_join: JoinSet<DataFusionResult<(FusedReservation, CompactFingerprintCollector)>> =
        JoinSet::new();
    for (worker_idx, seed_morsel) in seeds {
        scan_join.spawn(run_compact_morsel_worker(
            worker_idx,
            seed_morsel,
            Arc::clone(&shared_worker),
        ));
    }

    let mut worker_registries: Vec<CompactWorkerRegistry> = Vec::with_capacity(worker_count);
    // Declared before `worker_reservations` so on early scan error/cancellation/unwind,
    // Rust's reverse-declaration drop order releases `worker_reservations` BEFORE
    // `part_chunks` drops and parks `CompactPartitionBlocks` in `oracle_region_depot()`.
    let mut part_chunks: Vec<CompactPartChunkList> = (0..num_parts).map(|_| Vec::new()).collect();
    let mut worker_reservations: Vec<FusedReservation> = Vec::with_capacity(worker_count);
    let mut total_null_count = 0_u64;
    let mut has_null_group = false;

    while let Some(joined) = tokio::select! {
        biased;
        () = compact_cancel.cancelled() => {
            abort_and_drain_join_set(&mut scan_join).await;
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = scan_join.join_next() => res,
    } {
        let (res, collector) = match joined {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) => {
                compact_cancel.cancel();
                abort_and_drain_join_set(&mut scan_join).await;
                return Err(err);
            }
            Err(join_err) => {
                compact_cancel.cancel();
                abort_and_drain_join_set(&mut scan_join).await;
                return Err(DataFusionError::Execution(format!(
                    "compact morsel worker join error: {join_err}"
                )));
            }
        };
        if collector.is_empty() {
            continue;
        }
        let w_u32 = u32::try_from(worker_registries.len()).expect("worker index fits in u32");
        let (registry, parts, null_cnt, worker_has_null) = collector.into_parts();
        total_null_count = total_null_count.saturating_add(null_cnt);
        has_null_group |= worker_has_null;
        worker_registries.push(registry);
        worker_reservations.push(res);
        for (p_idx, recs) in parts.into_iter().enumerate() {
            if !recs.is_empty() {
                part_chunks[p_idx].push((w_u32, recs));
            }
        }
    }

    drop(shared_worker);
    drop(scan_pool);
    drop(scheduler);
    drop(scheduler_reservation);

    let non_empty_parts: Vec<CompactPartSlot> = part_chunks
        .into_iter()
        .filter(|chunks| !chunks.is_empty())
        .map(|chunks| std::sync::Mutex::new(Some(chunks)))
        .collect();

    if non_empty_parts.is_empty() {
        drop(worker_registries);
        drop(worker_reservations);
        let mut output_res = FusedReservation::new("FusedDictGroupExec[output]", pool);
        let batch = merge_and_emit_compact_top_k(
            Vec::new(),
            &CompactEmitOpts {
                total_null_count,
                has_null_group,
                aggs: &spec.aggs,
                top_k,
                output_schema: &spec.output_schema,
                key_output_type: &spec.key_output_type,
            },
            &mut output_res,
        )?;
        return Ok(RetainedBatches::single(batch, output_res));
    }

    let vx_session = spec.vortex_source.vortex_session().clone();
    let registries_arc = Arc::new(worker_registries);
    let worker_reservations_arc: Arc<Vec<std::sync::Mutex<FusedReservation>>> = Arc::new(
        worker_reservations
            .into_iter()
            .map(std::sync::Mutex::new)
            .collect(),
    );
    let shared_parts = Arc::new(non_empty_parts);
    let shared_parts_cleanup = CompactSharedPartsCleanupGuard {
        shared_parts: Arc::clone(&shared_parts),
        worker_reservations: Arc::clone(&worker_reservations_arc),
    };
    let cursor = Arc::new(AtomicUsize::new(0));
    let merge_workers = target_partitions.max(1).min(shared_parts.len());

    let mut floor_res = FusedReservation::new("FusedDictGroupExec[compact_global_floor]", pool);
    let global_floor = Arc::new(CompactGlobalCountFloor::try_new_reserved(
        top_k.limit,
        &mut floor_res,
    )?);
    if has_null_group || total_null_count > 0 {
        let null_sort_count = if matches!(
            spec.aggs.get(top_k.count_agg_idx),
            Some(DictGroupAggKind::CountStar)
        ) {
            total_null_count
        } else {
            0
        };
        global_floor.observe_count(null_sort_count);
    }

    let merge_cancel = compact_cancel.child_token();
    let _merge_cancel_guard = CancelOnDropGuard(merge_cancel.clone());
    let mut merge_join: JoinSet<DataFusionResult<(Vec<CompactTopKCandidate>, FusedReservation)>> =
        JoinSet::new();

    for merge_idx in 0..merge_workers {
        let worker_res_w = Arc::clone(&worker_reservations_arc);
        let parts_w = Arc::clone(&shared_parts);
        let registries_w = Arc::clone(&registries_arc);
        let cursor_w = Arc::clone(&cursor);
        let global_floor_w = Arc::clone(&global_floor);
        let pool_w = Arc::clone(pool);
        let cancel_w = merge_cancel.clone();
        let vx_session_w = vx_session.clone();
        #[cfg(test)]
        let render_metrics_w = test_hooks.map(|h| Arc::clone(&h.compact_render_metrics));

        merge_join.spawn(async move {
            let mut table = CompactHashBucketTable::new();
            let mut table_res = FusedReservation::new(
                format!("FusedDictGroupExec[compact_merge:{merge_idx}]"),
                &pool_w,
            );
            let mut local_candidates: Vec<CompactTopKCandidate> = Vec::new();
            let mut local_candidates_res = FusedReservation::new(
                format!("FusedDictGroupExec[compact_local_candidates:{merge_idx}]"),
                &pool_w,
            );
            let mut resolve_ctx = vx_session_w.create_execution_ctx();

            loop {
                if cancel_w.is_cancelled() {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let task_idx = cursor_w.fetch_add(1, Ordering::Relaxed);
                if task_idx >= parts_w.len() {
                    break;
                }
                let chunks = {
                    let mut guard = parts_w[task_idx].lock().map_err(|_| {
                        DataFusionError::Internal("compact partition mutex poisoned".to_owned())
                    })?;
                    guard.take().unwrap_or_default()
                };
                if chunks.is_empty() {
                    continue;
                }
                let chunks_guard = CompactPartChunksGuard {
                    chunks,
                    worker_reservations: &worker_res_w,
                };
                table.ingest_partition(&chunks_guard.chunks, &mut table_res, 0, Some(&cancel_w))?;
                let (mut part_cands, part_cands_res) =
                    table.extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                        part_chunks: &chunks_guard.chunks,
                        workers: &registries_w,
                        spec: top_k,
                        global_floor: Some(&global_floor_w),
                        cancel: Some(&cancel_w),
                        pool: &pool_w,
                        exec_ctx: Some(&mut resolve_ctx),
                        #[cfg(test)]
                        render_metrics: render_metrics_w.as_deref(),
                    })?;
                drop(chunks_guard);
                if part_cands.is_empty() {
                    drop(part_cands);
                    drop(part_cands_res);
                } else {
                    global_floor_w.observe_candidates(&part_cands);
                    let new_len = local_candidates.len().saturating_add(part_cands.len());
                    if new_len > local_candidates.capacity() {
                        let old_bytes = compact_candidates_allocated_bytes(&local_candidates);
                        let next_bytes = new_len.saturating_mul(size_of::<CompactTopKCandidate>());
                        local_candidates_res.sync_exact(old_bytes.saturating_add(next_bytes))?;
                        local_candidates
                            .try_reserve_exact(new_len - local_candidates.len())
                            .map_err(|e| {
                                DataFusionError::ResourcesExhausted(format!(
                                    "compact local candidate vector allocation failed: {e}"
                                ))
                            })?;
                    }
                    local_candidates.append(&mut part_cands);
                    drop(part_cands);
                    drop(part_cands_res);
                    local_candidates_res
                        .sync_exact(compact_candidates_allocated_bytes(&local_candidates))?;
                }
                if local_candidates.len() > top_k.limit.saturating_mul(4) {
                    let cur_floor = global_floor_w.floor();
                    if cur_floor > 0 {
                        let before_len = local_candidates.len();
                        local_candidates.retain(|c| c.count >= cur_floor);
                        #[cfg(test)]
                        if let Some(m) = render_metrics_w.as_deref() {
                            m.globally_eliminated_candidates.fetch_add(
                                before_len.saturating_sub(local_candidates.len()),
                                Ordering::Relaxed,
                            );
                        }
                        #[cfg(not(test))]
                        let _ = before_len;
                    }
                }
                tokio::task::yield_now().await;
            }
            drop(table);
            drop(table_res);
            Ok((local_candidates, local_candidates_res))
        });
    }

    let mut all_candidates: Vec<CompactTopKCandidate> = Vec::new();
    let mut all_candidates_res =
        FusedReservation::new("FusedDictGroupExec[compact_all_candidates]", pool);
    while let Some(joined) = tokio::select! {
        biased;
        () = merge_cancel.cancelled() => {
            abort_and_drain_join_set(&mut merge_join).await;
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = merge_join.join_next() => res,
    } {
        let (mut cands, cands_res) = match joined {
            Ok(Ok(c)) => c,
            Ok(Err(err)) => {
                merge_cancel.cancel();
                abort_and_drain_join_set(&mut merge_join).await;
                return Err(err);
            }
            Err(join_err) => {
                merge_cancel.cancel();
                abort_and_drain_join_set(&mut merge_join).await;
                return Err(DataFusionError::Execution(format!(
                    "compact merge worker join error: {join_err}"
                )));
            }
        };
        if cands.is_empty() {
            drop(cands);
            drop(cands_res);
        } else {
            let new_len = all_candidates.len().saturating_add(cands.len());
            if new_len > all_candidates.capacity() {
                let old_bytes = compact_candidates_allocated_bytes(&all_candidates);
                let next_bytes = new_len.saturating_mul(size_of::<CompactTopKCandidate>());
                all_candidates_res.sync_exact(old_bytes.saturating_add(next_bytes))?;
                all_candidates
                    .try_reserve_exact(new_len - all_candidates.len())
                    .map_err(|e| {
                        DataFusionError::ResourcesExhausted(format!(
                            "compact global candidate vector allocation failed: {e}"
                        ))
                    })?;
            }
            all_candidates.append(&mut cands);
            drop(cands);
            drop(cands_res);
            all_candidates_res.sync_exact(compact_candidates_allocated_bytes(&all_candidates))?;
        }
    }

    drop(shared_parts_cleanup);
    drop(shared_parts);
    drop(global_floor);
    drop(floor_res);

    let mut final_resolve_ctx = vx_session.create_execution_ctx();
    let emit_opts = CompactEmitOpts {
        total_null_count,
        has_null_group,
        aggs: &spec.aggs,
        top_k,
        output_schema: &spec.output_schema,
        key_output_type: &spec.key_output_type,
    };
    let mut output_res = FusedReservation::new("FusedDictGroupExec[output]", pool);
    let batch = reduce_and_emit_compact_top_k_candidates(
        all_candidates,
        all_candidates_res,
        CompactLateReduceCtx {
            workers: &registries_arc,
            opts: &emit_opts,
            exec_ctx: Some(&mut final_resolve_ctx),
            cancel: Some(&compact_cancel),
            pool,
            #[cfg(test)]
            render_metrics: test_hooks.map(|h| h.compact_render_metrics.as_ref()),
        },
        &mut output_res,
    )?;
    drop(registries_arc);
    drop(worker_reservations_arc);
    Ok(RetainedBatches::single(batch, output_res))
}

/// Owned execution inputs for [`execute_dict_group_scan`].
struct DictGroupScanCtx {
    /// Immutable grouped-scan specification.
    spec: Arc<FusedDictGroupSpec>,
    /// DataFusion task context supplying memory pool, object store, and config.
    context: Arc<TaskContext>,
    /// Optional single-partition index in `AggregateOutputMode::Partial`.
    partition_filter: Option<usize>,
    /// Optional count-descending Top-K contract.
    top_k: Option<DictTopKSpec>,
    /// Optional `HAVING COUNT(*) >= min_count` lower bound.
    having_count_floor: Option<DictHavingCountFloor>,
    /// Optional REQ-011 work-diagnostic counters.
    work_diag: Option<DictWorkDiagnosticCounts>,
    /// Substrate diagnostic counter handles.
    substrate: DictGroupSubstrateMetrics,
    /// Optional execution-local test hooks.
    #[cfg(test)]
    test_hooks: Option<DictExecTestHooks>,
}

/// Runs the dictionary-domain grouped scan across bounded parallel
/// `MorselScheduler` + `JoinSet` workers (`W = min(target_partitions, actual_morsels)`,
/// restricted to `partition_filter`'s file group in `Partial` mode) and emits
/// the result [`RecordBatch`]es.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on memory-pool refusal,
/// [`DataFusionError::Execution`] on cancellation or worker join failure, or
/// propagates any object-store, Vortex decoding, or emission error. All sibling
/// workers are aborted and drained before returning any error.
///
/// # Panics
///
/// Panics if the single-partial branch invariant (`partials.len() == 1`) is
/// violated (unreachable).
async fn execute_dict_group_scan(ctx: DictGroupScanCtx) -> DataFusionResult<RetainedBatches> {
    let DictGroupScanCtx {
        spec,
        context,
        partition_filter,
        top_k,
        having_count_floor,
        work_diag,
        substrate,
        #[cfg(test)]
        test_hooks,
    } = ctx;
    let pool = Arc::clone(context.memory_pool());
    #[cfg(test)]
    let cancel_override = test_hooks.as_ref().and_then(|h| h.cancel_override.clone());
    #[cfg(not(test))]
    let cancel_override: Option<CancellationToken> = None;

    let attempt_cancel = cancel_override.or_else(|| {
        crate::oracle::bindings::bindings_for_task(&context)
            .ok()
            .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()))
    });
    // Bind the query-scoped `attempt_cancel` (NEVER the per-partition
    // `CancelOnDropGuard`-backed `exec_cancel`) into the shared `vortex_source`
    // so one partition finishing in `AggregateOutputMode::Partial` cannot
    // cancel concurrent sibling partitions.
    crate::oracle::vortex_scan::bind_source_attempt_context(
        &spec.vortex_source,
        attempt_cancel.clone(),
        Some(Arc::clone(&pool)),
    );

    // Execution-local child cancellation token cancelled on sibling error or
    // early stream drop so CPU workers stop promptly and settle reservations.
    let exec_cancel = match &attempt_cancel {
        Some(parent) => parent.child_token(),
        None => CancellationToken::new(),
    };
    let _exec_cancel_guard = CancelOnDropGuard(exec_cancel.clone());

    if exec_cancel.is_cancelled() {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let filtered_config =
        filter_scan_config_for_partition(&spec.file_scan_config, partition_filter);
    let total_files: usize = filtered_config
        .file_groups
        .iter()
        .map(|fg| fg.files().len())
        .sum();
    if total_files == 0 {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }

    let object_store = context
        .runtime_env()
        .object_store(&spec.file_scan_config.object_store_url)?;

    let target_partitions = context.session_config().target_partitions().max(1);

    if spec.output_mode != AggregateOutputMode::Partial && top_k.is_some_and(|tk| tk.limit == 0) {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }

    if let Some(compact_top_k) =
        is_compact_fingerprint_top_k_eligible(&spec, top_k, having_count_floor)
    {
        match execute_compact_fingerprint_top_k(CompactTopKExecCtx {
            spec: &spec,
            filtered_config: &filtered_config,
            object_store: &object_store,
            target_partitions,
            top_k: compact_top_k,
            work_diag: work_diag.as_ref(),
            substrate: &substrate,
            exec_cancel: &exec_cancel,
            pool: &pool,
            #[cfg(test)]
            test_hooks: test_hooks.as_ref(),
        })
        .await
        {
            Ok(retained) => return Ok(retained),
            Err(DataFusionError::ResourcesExhausted(msg)) => {
                tracing::debug!(
                    reason = %msg,
                    "compact fingerprint-count Top-K path exhausted memory pool; falling back to bounded generic path"
                );
            }
            Err(err) => return Err(err),
        }
    }

    let mut scheduler_reservation = FusedReservation::new("FusedDictGroupExec[scheduler]", &pool);
    let seed_bytes = target_partitions.saturating_mul(size_of::<(usize, Morsel)>());
    let scheduler = Arc::new(MorselScheduler::try_new_per_file_reserved(
        &filtered_config,
        target_partitions,
        seed_bytes,
        &mut scheduler_reservation,
    )?);
    let scan_pool = Arc::new(SharedFileScanPool::try_new_reserved(
        &filtered_config,
        &mut scheduler_reservation,
    )?);

    // Pre-claim up to `target_partitions` seed morsels BEFORE spawning so we
    // spawn exactly `W = min(target_partitions.max(1), actual_morsels)` workers
    // with zero idle tasks and zero startup race between workers.
    let mut seeds: Vec<(usize, Morsel)> = Vec::with_capacity(target_partitions);
    for worker_idx in 0..target_partitions {
        if let Some(morsel) = scheduler.next_for_worker(worker_idx) {
            seeds.push((worker_idx, morsel));
        }
    }
    if seeds.is_empty() {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }

    #[cfg(test)]
    if let Some(ref hooks) = test_hooks {
        hooks.spawned_workers.store(seeds.len(), Ordering::Relaxed);
    }

    let derived_key_cache = spec.key_expr.as_ref().and_then(|expr| {
        let input_schema = Arc::new(arrow::datatypes::Schema::new(vec![Arc::clone(
            &spec.source_field,
        )]));
        matches!(
            detect_native_kernel(expr, &input_schema),
            Some(NativeKernel::PrefixDelimExtract(_))
        )
        .then(|| Arc::new(DerivedDictKeyCache::new(Arc::clone(&pool))))
    });

    let worker_count = seeds.len();
    let shared_worker = Arc::new(MorselWorkerShared {
        scheduler: Arc::clone(&scheduler),
        scan_pool: Arc::clone(&scan_pool),
        spec: Arc::clone(&spec),
        object_store: Arc::clone(&object_store),
        cancel: Some(exec_cancel.clone()),
        work_diag: work_diag.clone(),
        substrate,
        pool: Arc::clone(&pool),
        derived_key_cache,
        #[cfg(test)]
        worker_barrier: test_hooks.as_ref().and_then(|h| h.worker_barrier.clone()),
        #[cfg(test)]
        active_workers: test_hooks.as_ref().map(|h| Arc::clone(&h.active_workers)),
    });
    let mut join_set: JoinSet<DataFusionResult<(DictGroupAccumulator, FusedReservation)>> =
        JoinSet::new();
    for (worker_idx, seed_morsel) in seeds {
        join_set.spawn(run_morsel_worker(
            worker_idx,
            seed_morsel,
            Arc::clone(&shared_worker),
        ));
    }

    let mut partials: Vec<(DictGroupAccumulator, FusedReservation)> =
        Vec::with_capacity(worker_count);
    while let Some(joined) = tokio::select! {
        biased;
        () = exec_cancel.cancelled() => {
            abort_and_drain_join_set(&mut join_set).await;
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = join_set.join_next() => res,
    } {
        let (acc, res) = match joined {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) => {
                exec_cancel.cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(err);
            }
            Err(join_err) => {
                exec_cancel.cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(DataFusionError::Execution(format!(
                    "morsel worker join error: {join_err}"
                )));
            }
        };
        if !acc.is_empty() {
            partials.push((acc, res));
        }
    }

    drop(shared_worker);
    drop(scheduler);
    drop(scheduler_reservation);

    if partials.is_empty() {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }

    if partials.len() == 1 {
        let (acc, acc_res) = partials
            .into_iter()
            .next()
            .expect("single partial branch has one element");
        let mut output_res = FusedReservation::new("FusedDictGroupExec[output]", &pool);
        let batch = acc.emit_batch_with_reservation(
            &EmitBatchOpts {
                output_schema: &spec.output_schema,
                key_output_type: &spec.key_output_type,
                output_mode: spec.output_mode,
                top_k,
                having_count_floor,
                work_diag: work_diag.as_ref(),
            },
            Some(&pool),
            Some((&mut output_res, 0)),
        )?;
        drop(acc);
        drop(acc_res);
        return Ok(RetainedBatches::single(batch, output_res));
    }

    let total_groups: usize = partials.iter().map(|(a, _)| a.len()).sum();
    if total_groups >= PARALLEL_MERGE_THRESHOLD && target_partitions > 1 {
        return merge_partials_parallel_radix(
            partials,
            RadixMergeCtx {
                spec: &spec,
                target_partitions,
                top_k,
                having_count_floor,
                work_diag: work_diag.as_ref(),
                cancel: Some(&exec_cancel),
                pool: &pool,
                #[cfg(test)]
                merge_barrier: None,
                #[cfg(test)]
                merge_stats: None,
            },
        )
        .await;
    }

    // Sequential cached-hash merge into the largest partial accumulator to
    // minimize string arena copies.
    let largest_idx = partials
        .iter()
        .enumerate()
        .max_by_key(|(_, (a, _))| a.len())
        .map_or(0, |(idx, _)| idx);
    let (mut final_acc, mut final_reservation) = partials.swap_remove(largest_idx);

    for (partial, partial_reservation) in partials {
        let reg_growth = final_acc
            .registry_growth_bytes(partial.registry().dicts().len())
            .saturating_add(partial.registry().varbinview_bytes());
        let ext_hint = if final_acc.has_extremum() {
            partial.allocated_bytes()
        } else {
            0
        };
        let merge_budget = final_acc
            .allocated_bytes()
            .saturating_add(final_acc.worst_case_growth_bytes_for_lengths(
                partial.len(),
                partial.out_of_line_key_lengths(),
            ))
            .saturating_add(reg_growth)
            .saturating_add(ext_hint);
        final_reservation.sync_exact(merge_budget)?;
        final_acc.merge_from(partial)?;
        drop(partial_reservation);
        final_reservation.sync_exact(final_acc.allocated_bytes())?;
    }

    let mut output_res = FusedReservation::new("FusedDictGroupExec[output]", &pool);
    let batch = final_acc.emit_batch_with_reservation(
        &EmitBatchOpts {
            output_schema: &spec.output_schema,
            key_output_type: &spec.key_output_type,
            output_mode: spec.output_mode,
            top_k,
            having_count_floor,
            work_diag: work_diag.as_ref(),
        },
        Some(&pool),
        Some((&mut output_res, 0)),
    )?;
    drop(final_acc);
    drop(final_reservation);
    Ok(RetainedBatches::single(batch, output_res))
}
