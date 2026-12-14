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

/// Per-worker mutable state owned by [`run_compact_morsel_worker`].
struct CompactMorselWorkerState<'a> {
    /// Shared immutable worker configuration and metrics handles.
    shared: &'a CompactMorselWorkerShared,
    /// Worker-local compact fingerprint collector.
    collector: CompactFingerprintCollector,
    /// Worker-local governed memory reservation.
    reservation: FusedReservation,
    /// Reusable dictionary-code decode tile scratch.
    scratch: CodeTileScratch,
    /// Retained dictionary count buffer across consecutive spans and morsels.
    dict_state: RetainedDictState,
    /// Reusable Vortex execution context for this worker.
    ctx: vortex::array::ExecutionCtx,
    /// Per-worker file/scan/byte open counters.
    scan_counts: WorkerScanCounts,
    /// Number of scan batches consumed by this worker.
    segments_scanned: usize,
}

impl CompactMorselWorkerState<'_> {
    /// Consumes one scan `batch` into `self.collector` and increments
    /// `self.segments_scanned`.
    ///
    /// # Errors
    ///
    /// Propagates any decode, cancellation, or memory-pool error.
    fn consume_batch(&mut self, batch: VortexScanBatch) -> DataFusionResult<()> {
        self.segments_scanned = self.segments_scanned.saturating_add(1);
        let mut scan_ctx = CompactDictScanBatchCtx {
            source_scan_col: self.shared.spec.source_scan_col,
            source_field: &self.shared.spec.source_field,
            collector: &mut self.collector,
            scratch: &mut self.scratch,
            dict_state: &mut self.dict_state,
            ctx: &mut self.ctx,
            cancel: self.shared.cancel.as_ref(),
            work_diag: self.shared.work_diag.as_ref(),
            reservation: &mut self.reservation,
        };
        consume_dict_scan_batch_compact(batch, &mut scan_ctx)
    }

    /// Scans one `morsel` through either the shared file-scan pool or a direct
    /// per-morsel Vortex stream.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates any
    /// Vortex open/decode/memory-pool error.
    async fn process_morsel(&mut self, worker_idx: usize, morsel: Morsel) -> DataFusionResult<()> {
        if let Some(stream_mutex) = self
            .shared
            .scan_pool
            .get_or_open(
                &morsel,
                &self.shared.spec.vortex_source,
                &self.shared.object_store,
                &self.shared.spec.file_scan_config,
                self.shared.cancel.as_ref(),
                &mut self.scan_counts,
            )
            .await?
        {
            while let Some(batch) =
                next_shared_scan_batch(stream_mutex, self.shared.cancel.as_ref()).await?
            {
                self.consume_batch(batch)?;
            }
            return Ok(());
        }

        let morsel_units = morsel.units;
        let mut batch_stream = open_unshared_morsel_stream(
            morsel,
            &self.shared.spec.vortex_source,
            &self.shared.object_store,
            &self.shared.spec.file_scan_config,
            self.shared.cancel.as_ref(),
            &mut self.scan_counts,
        )
        .await?;
        let mut morsel_batches = 0usize;
        while let Some(batch) =
            next_unshared_scan_batch(&mut batch_stream, self.shared.cancel.as_ref()).await?
        {
            morsel_batches = morsel_batches.saturating_add(1);
            self.consume_batch(batch)?;
        }
        if morsel_batches == 0 {
            self.shared
                .scheduler
                .record_skipped_for_worker(worker_idx, morsel_units);
        }
        Ok(())
    }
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
    #[cfg(test)]
    let _worker_guard = shared.scheduler.enter_worker();
    let collector = CompactFingerprintCollector::new(&shared.spec.aggs, shared.num_parts);
    let mut reservation = FusedReservation::new(
        format!("FusedDictGroupExec[compact_w:{worker_idx}]"),
        &shared.pool,
    );
    let required_scratch =
        size_of::<PrimitiveTileScratch<u32>>().max(MIN_SCRATCH_RESERVATION_BYTES);
    reservation.sync_exact(required_scratch.saturating_add(collector.allocated_bytes()))?;

    #[cfg(test)]
    if let Some(barrier) = &shared.worker_barrier {
        wait_worker_barrier(barrier, shared.cancel.as_ref()).await?;
    }

    let vx_session = shared.spec.vortex_source.vortex_session().clone();
    let mut worker = CompactMorselWorkerState {
        shared: &shared,
        collector,
        reservation,
        scratch: CodeTileScratch::default(),
        dict_state: RetainedDictState::new(),
        ctx: vx_session.create_execution_ctx(),
        scan_counts: WorkerScanCounts::default(),
        segments_scanned: 0,
    };

    let mut next_morsel: Option<Morsel> = Some(seed_morsel);
    while let Some(morsel) = next_morsel {
        if shared
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        worker.process_morsel(worker_idx, morsel).await?;
        next_morsel = shared.scheduler.next_for_worker(worker_idx);
    }

    if worker.segments_scanned > 0 {
        #[cfg(test)]
        if let Some(active) = &shared.active_workers {
            active.fetch_add(1, Ordering::Relaxed);
        }
    }

    shared
        .substrate
        .files_opened
        .add(worker.scan_counts.files_opened);
    shared
        .substrate
        .scans_built
        .add(worker.scan_counts.scans_built);
    GROUPED_EXEC_SCANS_BUILT.fetch_add(
        u64::try_from(worker.scan_counts.scans_built).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
    shared
        .substrate
        .segments_scanned
        .add(worker.segments_scanned);
    shared
        .substrate
        .bytes_read
        .add(worker.scan_counts.bytes_read);
    worker.dict_state.flush_compact(
        &mut worker.collector,
        &worker.scratch,
        shared.cancel.as_ref(),
        &mut worker.reservation,
    )?;
    worker.dict_state.unbind();
    drop(worker.dict_state);
    drop(worker.scratch);
    worker
        .collector
        .finalize_fallback_into_partitions(&mut worker.reservation)?;
    worker
        .reservation
        .sync_exact(worker.collector.allocated_bytes())?;
    // Return `(reservation, collector)` so Rust's forward tuple drop order
    // releases `reservation` BEFORE `collector` drops and parks blocks in
    // `oracle_region_depot()` if a completed JoinSet result is discarded.
    Ok((worker.reservation, worker.collector))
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

/// Appends `src` compact Top-K candidates into `dst`, pre-admitting vector
/// growth on `dst_res` before reserving, then releases `src_res` and syncs
/// `dst_res` to `dst`'s exact byte footprint.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `dst_res` or vector
/// allocation fails.
fn append_reserved_compact_candidates(
    dst: &mut Vec<CompactTopKCandidate>,
    dst_res: &mut FusedReservation,
    mut src: Vec<CompactTopKCandidate>,
    src_res: FusedReservation,
    label: &'static str,
) -> DataFusionResult<()> {
    if src.is_empty() {
        drop(src);
        drop(src_res);
        return Ok(());
    }
    let new_len = dst.len().saturating_add(src.len());
    if new_len > dst.capacity() {
        let old_bytes = compact_candidates_allocated_bytes(dst);
        let next_bytes = new_len.saturating_mul(size_of::<CompactTopKCandidate>());
        dst_res.sync_exact(old_bytes.saturating_add(next_bytes))?;
        dst.try_reserve_exact(new_len - dst.len()).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("{label} allocation failed: {e}"))
        })?;
    }
    dst.append(&mut src);
    drop(src);
    drop(src_res);
    dst_res.sync_exact(compact_candidates_allocated_bytes(dst))
}

/// Output of the compact fingerprint scan phase before owner-partition merge.
struct CompactScanPhaseOutput {
    /// Per-worker dictionary registries referenced by partition records.
    worker_registries: Vec<CompactWorkerRegistry>,
    /// Per-worker scan reservations (declared BEFORE `non_empty_parts` so
    /// Rust's forward struct-field drop order releases reservations BEFORE
    /// `CompactPartitionBlocks` drop and park in `oracle_region_depot()`).
    worker_reservations: Vec<FusedReservation>,
    /// Non-empty owner radix partition slots.
    non_empty_parts: Vec<CompactPartSlot>,
    /// Total null-key row count summed across scan workers.
    total_null_count: u64,
    /// Whether any scan worker observed a SQL `NULL` key.
    has_null_group: bool,
}

/// Drains `scan_join` compact scan workers into owner-partition slots and
/// per-worker registries, preserving drop order so `worker_reservations` drop
/// BEFORE `part_chunks` on early cancellation, error, or unwind.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or join failure, or
/// propagates the first worker error.
///
/// # Panics
///
/// Panics if the number of non-empty scan workers exceeds `u32::MAX`.
async fn drain_compact_scan_workers(
    scan_join: &mut JoinSet<DataFusionResult<(FusedReservation, CompactFingerprintCollector)>>,
    compact_cancel: &CancellationToken,
    worker_count: usize,
    num_parts: usize,
) -> DataFusionResult<CompactScanPhaseOutput> {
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
            abort_and_drain_join_set(scan_join).await;
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = scan_join.join_next() => res,
    } {
        let (res, collector) = match joined {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) => {
                compact_cancel.cancel();
                abort_and_drain_join_set(scan_join).await;
                return Err(err);
            }
            Err(join_err) => {
                compact_cancel.cancel();
                abort_and_drain_join_set(scan_join).await;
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

    let non_empty_parts: Vec<CompactPartSlot> = part_chunks
        .into_iter()
        .filter(|chunks| !chunks.is_empty())
        .map(|chunks| std::sync::Mutex::new(Some(chunks)))
        .collect();

    Ok(CompactScanPhaseOutput {
        worker_registries,
        worker_reservations,
        non_empty_parts,
        total_null_count,
        has_null_group,
    })
}

/// Spawns and drains compact scan workers for [`execute_compact_fingerprint_top_k`],
/// returning `Ok(None)` when the scan has zero seed morsels.
///
/// # Errors
///
/// Propagates any scheduling, scan, cancellation, or memory-pool error.
async fn run_compact_scan_phase(
    ctx: &CompactTopKExecCtx<'_>,
    compact_cancel: &CancellationToken,
) -> DataFusionResult<Option<CompactScanPhaseOutput>> {
    let mut scheduler_reservation =
        FusedReservation::new("FusedDictGroupExec[scheduler]", ctx.pool);
    let seed_bytes = ctx
        .target_partitions
        .saturating_mul(size_of::<(usize, Morsel)>());
    let scheduler = Arc::new(MorselScheduler::try_new_per_file_reserved(
        ctx.filtered_config,
        ctx.target_partitions,
        seed_bytes,
        &mut scheduler_reservation,
    )?);
    let scan_pool = Arc::new(SharedFileScanPool::try_new_reserved(
        ctx.filtered_config,
        &mut scheduler_reservation,
    )?);

    let mut seeds: Vec<(usize, Morsel)> = Vec::with_capacity(ctx.target_partitions);
    for worker_idx in 0..ctx.target_partitions {
        if let Some(morsel) = scheduler.next_for_worker(worker_idx) {
            seeds.push((worker_idx, morsel));
        }
    }
    if seeds.is_empty() {
        return Ok(None);
    }

    #[cfg(test)]
    if let Some(hooks) = ctx.test_hooks {
        hooks.spawned_workers.store(seeds.len(), Ordering::Relaxed);
    }

    let worker_count = seeds.len();
    let num_parts = choose_compact_partition_count(worker_count, ctx.target_partitions, ctx.pool);
    #[cfg(test)]
    if let Some(hooks) = ctx.test_hooks {
        hooks
            .compact_render_metrics
            .radix_partitions
            .store(num_parts, Ordering::Relaxed);
    }

    let shared_worker = Arc::new(CompactMorselWorkerShared {
        scheduler: Arc::clone(&scheduler),
        scan_pool: Arc::clone(&scan_pool),
        spec: Arc::clone(ctx.spec),
        object_store: Arc::clone(ctx.object_store),
        num_parts,
        cancel: Some(compact_cancel.clone()),
        work_diag: ctx.work_diag.cloned(),
        substrate: ctx.substrate.clone(),
        pool: Arc::clone(ctx.pool),
        #[cfg(test)]
        worker_barrier: ctx.test_hooks.and_then(|h| h.worker_barrier.clone()),
        #[cfg(test)]
        active_workers: ctx.test_hooks.map(|h| Arc::clone(&h.active_workers)),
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

    let out =
        drain_compact_scan_workers(&mut scan_join, compact_cancel, worker_count, num_parts).await?;
    drop(shared_worker);
    drop(scan_pool);
    drop(scheduler);
    drop(scheduler_reservation);
    Ok(Some(out))
}

/// Shared immutable state for compact owner-partition merge workers.
struct CompactMergeWorkerShared {
    /// Per-worker scan reservations shrunk as partitions are consumed.
    worker_reservations: Arc<Vec<std::sync::Mutex<FusedReservation>>>,
    /// Shared non-empty compact radix partition slots.
    shared_parts: Arc<Vec<CompactPartSlot>>,
    /// Per-worker dictionary registries for candidate string resolution.
    registries: Arc<Vec<CompactWorkerRegistry>>,
    /// Next partition slot index to claim.
    cursor: Arc<AtomicUsize>,
    /// Shared monotonic Top-K count floor across merge workers.
    global_floor: Arc<CompactGlobalCountFloor>,
    /// Query memory pool.
    pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    /// Child cancellation token scoped to the merge phase.
    cancel: CancellationToken,
    /// Vortex session for creating per-worker execution contexts.
    vx_session: vortex::session::VortexSession,
    /// Validated count-descending Top-K contract.
    top_k: DictTopKSpec,
    /// Optional test metrics for candidate pruning/rendering.
    #[cfg(test)]
    render_metrics: Option<Arc<CompactTopKRenderMetrics>>,
}

/// Runs one compact merge worker, resolving claimed owner partitions into
/// bounded local Top-K candidates and releasing `table` + `table_res` before
/// returning.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation,
/// [`DataFusionError::Internal`] on mutex poisoning, or propagates any
/// memory-pool / resolution error.
async fn run_compact_merge_worker(
    merge_idx: usize,
    shared: Arc<CompactMergeWorkerShared>,
) -> DataFusionResult<(Vec<CompactTopKCandidate>, FusedReservation)> {
    let mut table = CompactHashBucketTable::new();
    let mut table_res = FusedReservation::new(
        format!("FusedDictGroupExec[compact_merge:{merge_idx}]"),
        &shared.pool,
    );
    let mut local_candidates: Vec<CompactTopKCandidate> = Vec::new();
    let mut local_candidates_res = FusedReservation::new(
        format!("FusedDictGroupExec[compact_local_candidates:{merge_idx}]"),
        &shared.pool,
    );
    let mut resolve_ctx = shared.vx_session.create_execution_ctx();

    loop {
        if shared.cancel.is_cancelled() {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let task_idx = shared.cursor.fetch_add(1, Ordering::Relaxed);
        if task_idx >= shared.shared_parts.len() {
            break;
        }
        let chunks = {
            let mut guard = shared.shared_parts[task_idx].lock().map_err(|_| {
                DataFusionError::Internal("compact partition mutex poisoned".to_owned())
            })?;
            guard.take().unwrap_or_default()
        };
        if chunks.is_empty() {
            continue;
        }
        let chunks_guard = CompactPartChunksGuard {
            chunks,
            worker_reservations: &shared.worker_reservations,
        };
        table.ingest_partition(
            &chunks_guard.chunks,
            &mut table_res,
            0,
            Some(&shared.cancel),
        )?;
        let (part_cands, part_cands_res) =
            table.extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                part_chunks: &chunks_guard.chunks,
                workers: &shared.registries,
                spec: shared.top_k,
                global_floor: Some(&shared.global_floor),
                cancel: Some(&shared.cancel),
                pool: &shared.pool,
                exec_ctx: Some(&mut resolve_ctx),
                #[cfg(test)]
                render_metrics: shared.render_metrics.as_deref(),
            })?;
        drop(chunks_guard);
        if !part_cands.is_empty() {
            shared.global_floor.observe_candidates(&part_cands);
        }
        append_reserved_compact_candidates(
            &mut local_candidates,
            &mut local_candidates_res,
            part_cands,
            part_cands_res,
            "compact local candidate vector",
        )?;
        if local_candidates.len() > shared.top_k.limit.saturating_mul(4) {
            let cur_floor = shared.global_floor.floor();
            if cur_floor > 0 {
                let before_len = local_candidates.len();
                local_candidates.retain(|c| c.count >= cur_floor);
                #[cfg(test)]
                if let Some(m) = shared.render_metrics.as_deref() {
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
    // Release `table_res` BEFORE dropping `table` so `CompactHashBucketTable::drop`
    // parks its resident buffers into `oracle_region_depot()` without momentary
    // double-charging against the active query memory pool.
    drop(table_res);
    drop(table);
    Ok((local_candidates, local_candidates_res))
}

/// Drains `merge_join` compact merge workers into one reserved candidate vector,
/// aborting and draining siblings on cancellation, error, or join failure.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or join failure, or
/// propagates any worker or memory-pool error.
async fn drain_compact_merge_workers(
    merge_join: &mut JoinSet<DataFusionResult<(Vec<CompactTopKCandidate>, FusedReservation)>>,
    merge_cancel: &CancellationToken,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<(Vec<CompactTopKCandidate>, FusedReservation)> {
    let mut all_candidates: Vec<CompactTopKCandidate> = Vec::new();
    let mut all_candidates_res =
        FusedReservation::new("FusedDictGroupExec[compact_all_candidates]", pool);
    while let Some(joined) = tokio::select! {
        biased;
        () = merge_cancel.cancelled() => {
            abort_and_drain_join_set(merge_join).await;
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = merge_join.join_next() => res,
    } {
        let (cands, cands_res) = match joined {
            Ok(Ok(c)) => c,
            Ok(Err(err)) => {
                merge_cancel.cancel();
                abort_and_drain_join_set(merge_join).await;
                return Err(err);
            }
            Err(join_err) => {
                merge_cancel.cancel();
                abort_and_drain_join_set(merge_join).await;
                return Err(DataFusionError::Execution(format!(
                    "compact merge worker join error: {join_err}"
                )));
            }
        };
        append_reserved_compact_candidates(
            &mut all_candidates,
            &mut all_candidates_res,
            cands,
            cands_res,
            "compact global candidate vector",
        )?;
    }
    Ok((all_candidates, all_candidates_res))
}

/// Initializes the shared [`CompactGlobalCountFloor`] reserved on `ctx.pool`
/// and seeds it with the SQL `NULL` group count when present.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving the floor
/// buffer fails.
fn init_compact_global_floor(
    ctx: &CompactTopKExecCtx<'_>,
    total_null_count: u64,
    has_null_group: bool,
) -> DataFusionResult<(Arc<CompactGlobalCountFloor>, FusedReservation)> {
    let mut floor_res = FusedReservation::new("FusedDictGroupExec[compact_global_floor]", ctx.pool);
    let global_floor = Arc::new(CompactGlobalCountFloor::try_new_reserved(
        ctx.top_k.limit,
        &mut floor_res,
    )?);
    if has_null_group || total_null_count > 0 {
        let null_sort_count = if matches!(
            ctx.spec.aggs.get(ctx.top_k.count_agg_idx),
            Some(DictGroupAggKind::CountStar)
        ) {
            total_null_count
        } else {
            0
        };
        global_floor.observe_count(null_sort_count);
    }
    Ok((global_floor, floor_res))
}

/// Runs the parallel owner-partition merge phase over `scan_out` and emits the
/// final Top-K [`RetainedBatches`].
///
/// # Errors
///
/// Propagates any cancellation, memory-pool, resolution, or emission error.
async fn run_compact_merge_and_emit(
    ctx: &CompactTopKExecCtx<'_>,
    scan_out: CompactScanPhaseOutput,
    compact_cancel: &CancellationToken,
) -> DataFusionResult<RetainedBatches> {
    let CompactScanPhaseOutput {
        worker_registries,
        worker_reservations,
        non_empty_parts,
        total_null_count,
        has_null_group,
    } = scan_out;
    let vx_session = ctx.spec.vortex_source.vortex_session().clone();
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
    let merge_workers = ctx.target_partitions.max(1).min(shared_parts.len());
    let (global_floor, floor_res) =
        init_compact_global_floor(ctx, total_null_count, has_null_group)?;

    let merge_cancel = compact_cancel.child_token();
    let _merge_cancel_guard = CancelOnDropGuard(merge_cancel.clone());
    let shared_merge = Arc::new(CompactMergeWorkerShared {
        worker_reservations: Arc::clone(&worker_reservations_arc),
        shared_parts: Arc::clone(&shared_parts),
        registries: Arc::clone(&registries_arc),
        cursor: Arc::new(AtomicUsize::new(0)),
        global_floor: Arc::clone(&global_floor),
        pool: Arc::clone(ctx.pool),
        cancel: merge_cancel.clone(),
        vx_session: vx_session.clone(),
        top_k: ctx.top_k,
        #[cfg(test)]
        render_metrics: ctx
            .test_hooks
            .map(|h| Arc::clone(&h.compact_render_metrics)),
    });
    let mut merge_join: JoinSet<DataFusionResult<(Vec<CompactTopKCandidate>, FusedReservation)>> =
        JoinSet::new();
    for merge_idx in 0..merge_workers {
        merge_join.spawn(run_compact_merge_worker(
            merge_idx,
            Arc::clone(&shared_merge),
        ));
    }

    let (all_candidates, all_candidates_res) =
        drain_compact_merge_workers(&mut merge_join, &merge_cancel, ctx.pool).await?;

    drop(shared_merge);
    drop(shared_parts_cleanup);
    drop(shared_parts);
    drop(global_floor);
    drop(floor_res);

    let mut final_resolve_ctx = vx_session.create_execution_ctx();
    let emit_opts = CompactEmitOpts {
        total_null_count,
        has_null_group,
        aggs: &ctx.spec.aggs,
        top_k: ctx.top_k,
        output_schema: &ctx.spec.output_schema,
        key_output_type: &ctx.spec.key_output_type,
    };
    let mut output_res = FusedReservation::new("FusedDictGroupExec[output]", ctx.pool);
    let batch = reduce_and_emit_compact_top_k_candidates(
        all_candidates,
        all_candidates_res,
        CompactLateReduceCtx {
            workers: &registries_arc,
            opts: &emit_opts,
            exec_ctx: Some(&mut final_resolve_ctx),
            cancel: Some(compact_cancel),
            pool: ctx.pool,
            #[cfg(test)]
            render_metrics: ctx.test_hooks.map(|h| h.compact_render_metrics.as_ref()),
        },
        &mut output_res,
    )?;
    drop(registries_arc);
    drop(worker_reservations_arc);
    Ok(RetainedBatches::single(batch, output_res))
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
    let compact_cancel = ctx.exec_cancel.child_token();
    let _compact_cancel_guard = CancelOnDropGuard(compact_cancel.clone());

    // Bind `hash_only_cols` strictly for the proven-eligible grouped column
    // (no pushed/residual predicate, projection, partition, or unknown
    // dependency on its bytes). The RAII guard clears `hash_only_cols` on
    // completion, error, OOM fallback, or cancellation.
    let _hash_only_guard = prove_compact_hash_only_col_id(ctx.spec).map(|col_id| {
        crate::oracle::vortex_scan::scoped_bind_hash_only_cols(&ctx.spec.vortex_source, [col_id])
    });

    let Some(scan_out) = run_compact_scan_phase(&ctx, &compact_cancel).await? else {
        return Ok(RetainedBatches::empty(Arc::clone(&ctx.spec.output_schema)));
    };

    if scan_out.non_empty_parts.is_empty() {
        let total_null_count = scan_out.total_null_count;
        let has_null_group = scan_out.has_null_group;
        drop(scan_out);
        let mut output_res = FusedReservation::new("FusedDictGroupExec[output]", ctx.pool);
        let batch = merge_and_emit_compact_top_k(
            Vec::new(),
            &CompactEmitOpts {
                total_null_count,
                has_null_group,
                aggs: &ctx.spec.aggs,
                top_k: ctx.top_k,
                output_schema: &ctx.spec.output_schema,
                key_output_type: &ctx.spec.key_output_type,
            },
            &mut output_res,
        )?;
        return Ok(RetainedBatches::single(batch, output_res));
    }

    run_compact_merge_and_emit(&ctx, scan_out, &compact_cancel).await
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

/// Drains `join_set` of generic dictionary scan workers, aborting and draining
/// siblings on cancellation, worker error, or join failure.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or join failure, or
/// propagates the first worker error.
async fn drain_generic_scan_workers(
    join_set: &mut JoinSet<DataFusionResult<(DictGroupAccumulator, FusedReservation)>>,
    exec_cancel: &CancellationToken,
    worker_count: usize,
) -> DataFusionResult<Vec<(DictGroupAccumulator, FusedReservation)>> {
    let mut partials: Vec<(DictGroupAccumulator, FusedReservation)> =
        Vec::with_capacity(worker_count);
    while let Some(joined) = tokio::select! {
        biased;
        () = exec_cancel.cancelled() => {
            abort_and_drain_join_set(join_set).await;
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = join_set.join_next() => res,
    } {
        let (acc, res) = match joined {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) => {
                exec_cancel.cancel();
                abort_and_drain_join_set(join_set).await;
                return Err(err);
            }
            Err(join_err) => {
                exec_cancel.cancel();
                abort_and_drain_join_set(join_set).await;
                return Err(DataFusionError::Execution(format!(
                    "morsel worker join error: {join_err}"
                )));
            }
        };
        if !acc.is_empty() {
            partials.push((acc, res));
        }
    }
    Ok(partials)
}

impl DictGroupScanCtx {
    /// Resolves and binds the query-scoped attempt cancellation token and
    /// memory pool onto `self.spec.vortex_source`, returning an execution-local
    /// child [`CancellationToken`].
    fn bind_exec_cancel(
        &self,
        pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ) -> CancellationToken {
        #[cfg(test)]
        let cancel_override = self
            .test_hooks
            .as_ref()
            .and_then(|h| h.cancel_override.clone());
        #[cfg(not(test))]
        let cancel_override: Option<CancellationToken> = None;

        let attempt_cancel = cancel_override.or_else(|| {
            crate::oracle::bindings::bindings_for_task(&self.context)
                .ok()
                .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()))
        });
        // Bind the query-scoped `attempt_cancel` (NEVER the per-partition
        // `CancelOnDropGuard`-backed `exec_cancel`) into the shared
        // `vortex_source` so one partition finishing in
        // `AggregateOutputMode::Partial` cannot cancel concurrent sibling
        // partitions.
        crate::oracle::vortex_scan::bind_source_attempt_context(
            &self.spec.vortex_source,
            attempt_cancel.clone(),
            Some(Arc::clone(pool)),
        );
        match &attempt_cancel {
            Some(parent) => parent.child_token(),
            None => CancellationToken::new(),
        }
    }

    /// Runs the generic work-stealing morsel scan workers and returns all
    /// non-empty worker-local partial accumulators with their reservations.
    ///
    /// # Errors
    ///
    /// Propagates any scheduling, scan, cancellation, or memory-pool error.
    async fn run_generic_scan_workers(
        &self,
        filtered_config: &FileScanConfig,
        object_store: &Arc<dyn ObjectStore>,
        target_partitions: usize,
        exec_cancel: &CancellationToken,
        pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ) -> DataFusionResult<Vec<(DictGroupAccumulator, FusedReservation)>> {
        let mut scheduler_reservation =
            FusedReservation::new("FusedDictGroupExec[scheduler]", pool);
        let seed_bytes = target_partitions.saturating_mul(size_of::<(usize, Morsel)>());
        let scheduler = Arc::new(MorselScheduler::try_new_per_file_reserved(
            filtered_config,
            target_partitions,
            seed_bytes,
            &mut scheduler_reservation,
        )?);
        let scan_pool = Arc::new(
            if target_partitions <= 1 && !SharedFileScanPool::needs_pooling(filtered_config) {
                SharedFileScanPool::empty()
            } else {
                SharedFileScanPool::try_new_reserved(filtered_config, &mut scheduler_reservation)?
            },
        );

        // Pre-claim up to `target_partitions` seed morsels BEFORE spawning so we
        // spawn exactly `W = min(target_partitions.max(1), actual_morsels)`
        // workers with zero idle tasks and zero startup race between workers.
        let mut seeds: Vec<(usize, Morsel)> = Vec::with_capacity(target_partitions);
        for worker_idx in 0..target_partitions {
            if let Some(morsel) = scheduler.next_for_worker(worker_idx) {
                seeds.push((worker_idx, morsel));
            }
        }
        if seeds.is_empty() {
            return Ok(Vec::new());
        }

        #[cfg(test)]
        if let Some(ref hooks) = self.test_hooks {
            hooks.spawned_workers.store(seeds.len(), Ordering::Relaxed);
        }

        let derived_key_cache = self.spec.key_expr.as_ref().and_then(|expr| {
            let input_schema = Arc::new(arrow::datatypes::Schema::new(vec![Arc::clone(
                &self.spec.source_field,
            )]));
            matches!(
                detect_native_kernel(expr, &input_schema),
                Some(NativeKernel::PrefixDelimExtract(_))
            )
            .then(|| Arc::new(DerivedDictKeyCache::new(Arc::clone(pool))))
        });

        let worker_count = seeds.len();
        let shared_worker = Arc::new(MorselWorkerShared {
            scheduler: Arc::clone(&scheduler),
            scan_pool: Arc::clone(&scan_pool),
            spec: Arc::clone(&self.spec),
            object_store: Arc::clone(object_store),
            cancel: Some(exec_cancel.clone()),
            work_diag: self.work_diag.clone(),
            substrate: self.substrate.clone(),
            pool: Arc::clone(pool),
            derived_key_cache,
            #[cfg(test)]
            worker_barrier: self
                .test_hooks
                .as_ref()
                .and_then(|h| h.worker_barrier.clone()),
            #[cfg(test)]
            active_workers: self
                .test_hooks
                .as_ref()
                .map(|h| Arc::clone(&h.active_workers)),
        });
        let partials = if worker_count == 1 {
            let (worker_idx, seed_morsel) = seeds
                .into_iter()
                .next()
                .expect("worker_count == 1 guarantees one seed morsel");
            let work = run_morsel_worker(worker_idx, seed_morsel, Arc::clone(&shared_worker));
            let partial = tokio::select! {
                biased;
                () = exec_cancel.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                res = work => res?,
            };
            vec![partial]
        } else {
            let mut join_set: JoinSet<DataFusionResult<(DictGroupAccumulator, FusedReservation)>> =
                JoinSet::new();
            for (worker_idx, seed_morsel) in seeds {
                join_set.spawn(run_morsel_worker(
                    worker_idx,
                    seed_morsel,
                    Arc::clone(&shared_worker),
                ));
            }
            drain_generic_scan_workers(&mut join_set, exec_cancel, worker_count).await?
        };
        drop(shared_worker);
        drop(scan_pool);
        drop(scheduler);
        drop(scheduler_reservation);
        Ok(partials)
    }

    /// Emits a single-accumulator or sequentially-merged result batch under a
    /// dedicated output [`FusedReservation`].
    ///
    /// # Errors
    ///
    /// Propagates any memory-pool, merge, or Arrow emission error.
    fn merge_sequential_and_emit(
        &self,
        mut partials: Vec<(DictGroupAccumulator, FusedReservation)>,
        pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ) -> DataFusionResult<RetainedBatches> {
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

        let mut output_res = FusedReservation::new("FusedDictGroupExec[output]", pool);
        let batch = final_acc.emit_batch_with_reservation(
            &EmitBatchOpts {
                output_schema: &self.spec.output_schema,
                key_output_type: &self.spec.key_output_type,
                output_mode: self.spec.output_mode,
                top_k: self.top_k,
                having_count_floor: self.having_count_floor,
                work_diag: self.work_diag.as_ref(),
            },
            Some(pool),
            Some((&mut output_res, 0)),
        )?;
        drop(final_acc);
        drop(final_reservation);
        Ok(RetainedBatches::single(batch, output_res))
    }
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
async fn execute_dict_group_scan(ctx: DictGroupScanCtx) -> DataFusionResult<RetainedBatches> {
    let pool = Arc::clone(ctx.context.memory_pool());
    let exec_cancel = ctx.bind_exec_cancel(&pool);
    let _exec_cancel_guard = CancelOnDropGuard(exec_cancel.clone());
    if exec_cancel.is_cancelled() {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let filtered_config =
        filter_scan_config_for_partition(&ctx.spec.file_scan_config, ctx.partition_filter);
    let total_files: usize = filtered_config
        .file_groups
        .iter()
        .map(|fg| fg.files().len())
        .sum();
    if total_files == 0 {
        return Ok(RetainedBatches::empty(Arc::clone(&ctx.spec.output_schema)));
    }

    let object_store = ctx
        .context
        .runtime_env()
        .object_store(&ctx.spec.file_scan_config.object_store_url)?;
    let target_partitions = ctx.context.session_config().target_partitions().max(1);

    if ctx.spec.output_mode != AggregateOutputMode::Partial
        && ctx.top_k.is_some_and(|tk| tk.limit == 0)
    {
        return Ok(RetainedBatches::empty(Arc::clone(&ctx.spec.output_schema)));
    }

    if let Some(compact_top_k) =
        is_compact_fingerprint_top_k_eligible(&ctx.spec, ctx.top_k, ctx.having_count_floor)
    {
        match execute_compact_fingerprint_top_k(CompactTopKExecCtx {
            spec: &ctx.spec,
            filtered_config: &filtered_config,
            object_store: &object_store,
            target_partitions,
            top_k: compact_top_k,
            work_diag: ctx.work_diag.as_ref(),
            substrate: &ctx.substrate,
            exec_cancel: &exec_cancel,
            pool: &pool,
            #[cfg(test)]
            test_hooks: ctx.test_hooks.as_ref(),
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

    let partials = ctx
        .run_generic_scan_workers(
            &filtered_config,
            &object_store,
            target_partitions,
            &exec_cancel,
            &pool,
        )
        .await?;
    if partials.is_empty() {
        return Ok(RetainedBatches::empty(Arc::clone(&ctx.spec.output_schema)));
    }

    let total_groups: usize = partials.iter().map(|(a, _)| a.len()).sum();
    if partials.len() > 1 && total_groups >= PARALLEL_MERGE_THRESHOLD && target_partitions > 1 {
        return merge_partials_parallel_radix(
            partials,
            RadixMergeCtx {
                spec: &ctx.spec,
                target_partitions,
                top_k: ctx.top_k,
                having_count_floor: ctx.having_count_floor,
                work_diag: ctx.work_diag.as_ref(),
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

    ctx.merge_sequential_and_emit(partials, &pool)
}
