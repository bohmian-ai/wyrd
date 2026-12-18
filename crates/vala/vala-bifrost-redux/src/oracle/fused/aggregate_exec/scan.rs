/// Residual scan state handed back to [`execute_scalar_scan`] when the
/// zoned-summary pass either does not apply or leaves fallback/narrowed files
/// to scan physically.
struct ScalarScanRemainder<'a> {
    /// Remaining file scan config for morsel scheduling.
    scan_config: Cow<'a, FileScanConfig>,
    /// Accumulated exact results from summarized files/zones, if any.
    final_acc: Option<ScalarAggAccumulator>,
    /// Reservation governing `final_acc`.
    final_reservation: Option<FusedReservation>,
    /// Reservation governing retained narrowed files and mixed row ranges.
    retained_zoned_sched_res: Option<FusedReservation>,
    /// Retained byte footprint of mixed row ranges inside `partial_narrowed_files`.
    retained_mixed_bytes_for_scan: usize,
    /// Reunited/narrowed files scheduled through the shared narrowed-files queue.
    partial_narrowed_files: Vec<(usize, PartitionedFile)>,
    /// Whether `scan_config` still contains fallback files for `MorselScheduler`.
    has_morsel_files: bool,
}

/// Result of attempting the zoned-summary fast path in [`execute_scalar_scan`].
enum ZonedSummaryPassResult<'a> {
    /// All files answered completely from footer/zone stats with zero data scan.
    Complete(arrow::record_batch::RecordBatch, FusedReservation),
    /// Remaining work that must execute through physical scan workers.
    Remainder(Box<ScalarScanRemainder<'a>>),
}

/// Mutable state folded across per-file [`FileZonedOutcome`]s during one
/// zoned-summary pass.
struct ZonedSummaryState {
    /// Running exact scalar accumulator merged across summarized files.
    summary_acc: ScalarAggAccumulator,
    /// Reservation governing `summary_acc`.
    summary_res: FusedReservation,
    /// Reservation governing fallback/narrowed file tracking and mixed ranges.
    zoned_sched_res: FusedReservation,
    /// Retained byte footprint of mixed row ranges inside `partial_narrowed_files`.
    retained_mixed_bytes: usize,
    /// Reunited/narrowed files scheduled through the shared narrowed-files queue.
    partial_narrowed_files: Vec<(usize, PartitionedFile)>,
    /// Per-group fallback files still requiring `MorselScheduler`.
    fallback_by_group: Vec<Vec<PartitionedFile>>,
    /// Whether any file fell back to `fallback_by_group`.
    any_fallback: bool,
}

impl ZonedSummaryState {
    /// Folds one [`FileZonedOutcome`] into the running summary accumulator,
    /// reservations, and fallback file buckets.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if pre-admitting merged
    /// accumulator or mixed-range memory fails.
    fn fold_outcome(&mut self, outcome: FileZonedOutcome) -> DataFusionResult<()> {
        match outcome {
            FileZonedOutcome::Exact(file_acc, file_res) => {
                let merge_budget = self
                    .summary_acc
                    .allocated_bytes()
                    .saturating_add(file_acc.allocated_bytes());
                self.summary_res.sync_exact(merge_budget)?;
                self.summary_acc.merge_from(&file_acc);
                drop(file_acc);
                drop(file_res);
                self.summary_res
                    .sync_exact(self.summary_acc.allocated_bytes())?;
            }
            FileZonedOutcome::Partial {
                acc: file_acc,
                file_res,
                mixed_ranges_bytes,
                group_idx,
                narrowed_file,
            } => {
                let merge_budget = self
                    .summary_acc
                    .allocated_bytes()
                    .saturating_add(file_acc.allocated_bytes());
                self.summary_res.sync_exact(merge_budget)?;
                self.summary_acc.merge_from(&file_acc);
                self.retained_mixed_bytes =
                    self.retained_mixed_bytes.saturating_add(mixed_ranges_bytes);
                self.zoned_sched_res.sync_exact(
                    self.zoned_sched_res
                        .reserved()
                        .saturating_add(mixed_ranges_bytes),
                )?;
                drop(file_acc);
                drop(file_res);
                self.summary_res
                    .sync_exact(self.summary_acc.allocated_bytes())?;
                self.partial_narrowed_files.push((group_idx, narrowed_file));
            }
            FileZonedOutcome::Fallback(group_idx, file)
                if file.range.is_none() && file.extensions.get::<VortexAccessPlan>().is_none() =>
            {
                // A summary already reunited this file. Keep the same
                // single-open boundary when it needs a physical scan.
                self.partial_narrowed_files.push((group_idx, file));
            }
            FileZonedOutcome::Fallback(group_idx, file) => {
                self.fallback_by_group[group_idx].push(file);
                self.any_fallback = true;
            }
        }
        Ok(())
    }

    /// Consumes this summary state into either a completed single-row batch or
    /// the narrowed physical-scan remainder.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] or any Arrow emission
    /// error when emitting a completed batch.
    fn finish<'a>(
        self,
        spec: &FusedScalarSpec,
        scan_config: Cow<'a, FileScanConfig>,
        pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ) -> DataFusionResult<ZonedSummaryPassResult<'a>> {
        if !self.any_fallback && self.partial_narrowed_files.is_empty() {
            drop(self.fallback_by_group);
            drop(self.zoned_sched_res);
            let (batch, output_reservation) =
                emit_reserved_scalar_batch(spec, self.summary_acc.states(), pool)?;
            drop(self.summary_acc);
            drop(self.summary_res);
            return Ok(ZonedSummaryPassResult::Complete(batch, output_reservation));
        }

        let next_config = if self.any_fallback {
            let mut narrowed_config = scan_config.into_owned();
            for (fg, files) in narrowed_config
                .file_groups
                .iter_mut()
                .zip(self.fallback_by_group)
            {
                *fg = FileGroup::new(files);
            }
            Cow::Owned(narrowed_config)
        } else {
            scan_config
        };

        Ok(ZonedSummaryPassResult::Remainder(Box::new(
            ScalarScanRemainder {
                scan_config: next_config,
                final_acc: Some(self.summary_acc),
                final_reservation: Some(self.summary_res),
                retained_zoned_sched_res: Some(self.zoned_sched_res),
                retained_mixed_bytes_for_scan: self.retained_mixed_bytes,
                partial_narrowed_files: self.partial_narrowed_files,
                has_morsel_files: self.any_fallback,
            },
        )))
    }
}

/// Runs the exact `Zoned` / file-stats summary fast path when `spec` qualifies
/// and the memory pool admits its scheduling and summary reservations, falling
/// back cleanly with zero leaked reservations on `ResourcesExhausted`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or Vortex open error,
/// or [`DataFusionError::ResourcesExhausted`] if merging exact contributions
/// fails memory admission.
async fn try_run_zoned_summary_pass<'a>(
    spec: &Arc<FusedScalarSpec>,
    scan_config: Cow<'a, FileScanConfig>,
    object_store: &Arc<dyn ObjectStore>,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    exec_cancel: &CancellationToken,
    worker_budget: usize,
) -> DataFusionResult<ZonedSummaryPassResult<'a>> {
    let default_remainder = |cfg| {
        ZonedSummaryPassResult::Remainder(Box::new(ScalarScanRemainder {
            scan_config: cfg,
            final_acc: None,
            final_reservation: None,
            retained_zoned_sched_res: None,
            retained_mixed_bytes_for_scan: 0,
            partial_narrowed_files: Vec::new(),
            has_morsel_files: true,
        }))
    };
    let Some(zoned_plan) = classify_zoned_scalar_plan(spec) else {
        return Ok(default_remainder(scan_config));
    };

    let sched_est_bytes = estimate_zoned_summary_sched_bytes(&scan_config.file_groups);
    let initial_acc_bytes = spec.aggs.len().saturating_mul(size_of::<ScalarAggState>());
    let mut zoned_sched_res = FusedReservation::new("FusedScalarAggregateExec[zoned_sched]", pool);
    let mut summary_res = FusedReservation::new("FusedScalarAggregateExec[zoned_summary]", pool);
    if zoned_sched_res.sync_exact(sched_est_bytes).is_err()
        || summary_res.sync_exact(initial_acc_bytes).is_err()
    {
        drop(summary_res);
        drop(zoned_sched_res);
        return Ok(default_remainder(scan_config));
    }

    let summarizer = ZonedScalarSummarizer {
        plan: &zoned_plan,
        spec: spec.as_ref(),
        session: spec.vortex_source.vortex_session().clone(),
        object_store,
        pool,
        cancel: exec_cancel,
    };
    let coalesced = coalesce_full_file_ranges(&scan_config.file_groups);
    let mut state = ZonedSummaryState {
        summary_acc: ScalarAggAccumulator::new(&spec.aggs),
        summary_res,
        zoned_sched_res,
        retained_mixed_bytes: 0,
        partial_narrowed_files: Vec::new(),
        fallback_by_group: vec![Vec::new(); scan_config.file_groups.len()],
        any_fallback: false,
    };
    let mut outcomes = futures_util::stream::iter(coalesced)
        .map(|(group_idx, file)| summarizer.summarize_file(group_idx, file))
        .buffer_unordered(worker_budget.max(1));

    loop {
        let next_outcome = tokio::select! {
            biased;
            () = exec_cancel.cancelled() => {
                drop(outcomes);
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            item = outcomes.next() => item,
        };
        let Some(res) = next_outcome else {
            break;
        };
        state.fold_outcome(res?)?;
    }
    drop(outcomes);

    state.finish(spec, scan_config, pool)
}

/// Builds the reserved [`MorselScheduler`] and collects all bounded seed claims
/// (`W = worker_budget.min(claims)`) BEFORE spawning any worker so fast workers
/// cannot steal sibling seeds and reduce effective parallelism below `W`.
///
/// Explicit [`VortexAccessPlan`] row ranges are scheduled as planned. When
/// `rows` proves a partitionable count for every whole file, the files become
/// row windows that each worker's [`WorkerScanCursor`] advances in place;
/// otherwise each file, with any byte
/// [`FileRange`](datafusion::datasource::listing::FileRange) slices reunited,
/// is one scan unit. `cancel` is checked before every seed claim, so a
/// query cancelled during the preceding asynchronous work claims nothing.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `scheduler_reservation`
/// cannot admit the scheduler and seed claims, and
/// [`DataFusionError::Execution`] when `cancel` fires before a seed claim;
/// claims already taken drop with the returned error.
fn build_scalar_scheduler_and_seeds(
    scan_config: &FileScanConfig,
    worker_budget: usize,
    scheduler_reservation: &mut FusedReservation,
    cancel: &CancellationToken,
    mut rows: impl FnMut(&PartitionedFile) -> Option<u64>,
) -> DataFusionResult<(Arc<MorselScheduler>, Vec<RunningClaim>)> {
    let seed_bytes = worker_budget.saturating_mul(size_of::<(usize, RunningClaim)>());
    let files = || {
        scan_config
            .file_groups
            .iter()
            .flat_map(datafusion::datasource::physical_plan::FileGroup::files)
    };
    let has_row_range_access_plan = files().any(|f| {
        f.extensions
            .get::<VortexAccessPlan>()
            .and_then(VortexAccessPlan::row_ranges)
            .is_some()
    });
    let sched = Arc::new(if has_row_range_access_plan {
        MorselScheduler::try_new_reserved(
            scan_config,
            worker_budget,
            seed_bytes,
            scheduler_reservation,
        )?
    } else if files().all(|f| f.range.is_none() && rows(f).is_some()) {
        MorselScheduler::try_new_row_partitioned_reserved(
            scan_config,
            worker_budget,
            seed_bytes,
            scheduler_reservation,
            rows,
        )?
    } else {
        MorselScheduler::try_new_per_file_reserved(
            scan_config,
            worker_budget,
            seed_bytes,
            scheduler_reservation,
        )?
    });
    let mut seeds = Vec::with_capacity(worker_budget);
    for worker_idx in 0..worker_budget {
        if cancel.is_cancelled() {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let Some(first_claim) = MorselScheduler::claim_for_worker(&sched, worker_idx) else {
            break;
        };
        seeds.push(first_claim);
    }
    Ok((sched, seeds))
}

/// Drains `join_set`, merging each completed worker accumulator into
/// `final_acc` under `final_reservation`, and aborting + draining all sibling
/// workers on cancellation, error, or join failure.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or worker join/scan
/// failure, or [`DataFusionError::ResourcesExhausted`] if merging exceeds the
/// memory pool.
async fn drain_scalar_workers(
    join_set: &mut tokio::task::JoinSet<DataFusionResult<(ScalarAggAccumulator, FusedReservation)>>,
    exec_cancel: &CancellationToken,
    final_acc: &mut Option<ScalarAggAccumulator>,
    final_reservation: &mut Option<FusedReservation>,
) -> DataFusionResult<()> {
    loop {
        let next_joined = tokio::select! {
            biased;
            () = exec_cancel.cancelled() => {
                abort_and_drain(exec_cancel, join_set).await;
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            joined = join_set.join_next() => joined,
        };
        let Some(joined) = next_joined else {
            break;
        };
        let (partial, partial_reservation) = match joined {
            Ok(Ok(res)) => res,
            Ok(Err(err)) => {
                abort_and_drain(exec_cancel, join_set).await;
                return Err(err);
            }
            Err(join_err) => {
                abort_and_drain(exec_cancel, join_set).await;
                return Err(DataFusionError::Execution(format!(
                    "FusedScalarAggregateExec worker join error: {join_err}"
                )));
            }
        };

        if let (Some(dst), Some(dst_res)) = (final_acc.as_mut(), final_reservation.as_mut()) {
            let merge_budget = dst
                .allocated_bytes()
                .saturating_add(partial.allocated_bytes());
            if let Err(err) = dst_res.sync_exact(merge_budget) {
                drop(partial);
                drop(partial_reservation);
                abort_and_drain(exec_cancel, join_set).await;
                return Err(err);
            }
            dst.merge_from(&partial);
            drop(partial);
            drop(partial_reservation);
            if let Err(err) = dst_res.sync_exact(dst.allocated_bytes()) {
                abort_and_drain(exec_cancel, join_set).await;
                return Err(err);
            }
        } else {
            *final_acc = Some(partial);
            *final_reservation = Some(partial_reservation);
        }
    }
    Ok(())
}

impl ScalarScanRemainder<'_> {
    /// Builds the optional [`MorselScheduler`] and bounded seed claims, bounding
    /// row windows by the counts `rows` proves, then reverses/shrinks `partial_narrowed_files` and syncs
    /// `retained_zoned_sched_res` to the exact retained narrowed-file bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if
    /// `scheduler_reservation` cannot admit the scheduler and seed claims, and
    /// [`DataFusionError::Execution`] when `cancel` fires before a seed claim.
    fn build_scheduler_and_prepare(
        &mut self,
        worker_budget: usize,
        scheduler_reservation: &mut FusedReservation,
        cancel: &CancellationToken,
        rows: impl FnMut(&PartitionedFile) -> Option<u64>,
    ) -> DataFusionResult<(Option<Arc<MorselScheduler>>, Vec<RunningClaim>)> {
        let pair = if self.has_morsel_files {
            let (sched, seeds) = build_scalar_scheduler_and_seeds(
                self.scan_config.as_ref(),
                worker_budget,
                scheduler_reservation,
                cancel,
                rows,
            )?;
            (Some(sched), seeds)
        } else {
            (None, Vec::new())
        };
        self.partial_narrowed_files.reverse();
        self.partial_narrowed_files.shrink_to_fit();
        if let Some(res) = self.retained_zoned_sched_res.as_mut() {
            let retained_narrowed_bytes = self.retained_mixed_bytes_for_scan.saturating_add(
                estimate_owned_narrowed_files_bytes(
                    &self.partial_narrowed_files,
                    self.partial_narrowed_files.capacity(),
                ),
            );
            let _ = res.sync_exact(retained_narrowed_bytes);
        }
        Ok(pair)
    }
}

impl ScalarWorkerShared {
    /// Spawns `total_workers` scalar scan tasks sharing `self`, popping one
    /// pre-claimed seed morsel per worker in deterministic order.
    fn spawn_join_set(
        self: &Arc<Self>,
        mut seed_claims: Vec<RunningClaim>,
        total_workers: usize,
    ) -> tokio::task::JoinSet<DataFusionResult<(ScalarAggAccumulator, FusedReservation)>> {
        seed_claims.reverse();
        let mut join_set = tokio::task::JoinSet::new();
        for worker_idx in 0..total_workers {
            let first_claim = seed_claims.pop();
            join_set.spawn(run_scalar_worker(worker_idx, first_claim, Arc::clone(self)));
        }
        join_set
    }
}

/// Resolves and binds the query-scoped attempt cancellation token and memory
/// pool onto `spec.vortex_source`, returning an execution-local child
/// [`CancellationToken`].
fn bind_scalar_exec_cancel(
    spec: &FusedScalarSpec,
    context: &TaskContext,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> CancellationToken {
    let attempt_cancel = crate::oracle::bindings::bindings_for_task(context)
        .ok()
        .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()))
        .or_else(|| crate::oracle::vortex_scan::source_attempt_cancel(&spec.vortex_source));

    crate::oracle::vortex_scan::bind_source_attempt_context(
        &spec.vortex_source,
        attempt_cancel.clone(),
        Some(Arc::clone(pool)),
    );

    attempt_cancel
        .as_ref()
        .map_or_else(CancellationToken::new, CancellationToken::child_token)
}

/// Runs the scalar scan across bounded parallel [`MorselScheduler`] +
/// [`tokio::task::JoinSet`] workers (restricted to `partition_filter`'s file
/// group in `Partial` mode, sharing one execution-wide `target_partitions`
/// worker budget across all `Partial` partitions) and emits the single-row
/// result [`arrow::record_batch::RecordBatch`].
///
/// Collects all bounded seed morsels (`W = worker_budget.min(morsels.len())`)
/// before spawning any worker so early workers cannot steal sibling seeds and
/// shrink effective parallelism. Signals an execution-local child
/// [`CancellationToken`] before aborting and draining all sibling workers on
/// any error, cancellation, or drop so CPU loops exit promptly and all governed
/// memory reservations settle deterministically to zero.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or worker join/scan
/// failure, [`DataFusionError::ResourcesExhausted`] if memory admission fails,
/// or any object-store / Arrow emission error.
async fn execute_scalar_scan(
    spec: Arc<FusedScalarSpec>,
    context: Arc<TaskContext>,
    partition_filter: Option<usize>,
    partial_worker_sem: Arc<OnceLock<Arc<Semaphore>>>,
    work_diag: Option<WorkDiagnosticCounts>,
    substrate: ScalarSubstrateMetrics,
) -> DataFusionResult<(arrow::record_batch::RecordBatch, FusedReservation)> {
    let pool = Arc::clone(context.memory_pool());
    let exec_cancel = bind_scalar_exec_cancel(&spec, &context, &pool);
    let _cancel_guard = CancelOnDropGuard(exec_cancel.clone());
    if exec_cancel.is_cancelled() {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let scoped_config = scoped_file_scan_config(&spec.file_scan_config, partition_filter);
    if !scoped_config
        .file_groups
        .iter()
        .any(|fg| !fg.files().is_empty())
    {
        return emit_empty_scalar_batch(&spec, &pool);
    }

    let object_store = context
        .runtime_env()
        .object_store(&spec.file_scan_config.object_store_url)?;
    let target_partitions = context.session_config().target_partitions().max(1);
    let (worker_budget, needs_partial_gate) =
        resolve_worker_budget(&spec, partition_filter, target_partitions);
    let _partial_permit = if needs_partial_gate {
        Some(
            acquire_partial_worker_permit(&partial_worker_sem, target_partitions, &exec_cancel)
                .await?,
        )
    } else {
        None
    };

    let mut remainder = match try_run_zoned_summary_pass(
        &spec,
        scoped_config,
        &object_store,
        &pool,
        &exec_cancel,
        worker_budget,
    )
    .await?
    {
        ZonedSummaryPassResult::Complete(batch, res) => return Ok((batch, res)),
        ZonedSummaryPassResult::Remainder(rem) => *rem,
    };

    let mut scheduler_reservation =
        FusedReservation::new("FusedScalarAggregateExec[scheduler]", &pool);
    let (scheduler, seed_claims) = remainder.build_scheduler_and_prepare(
        worker_budget,
        &mut scheduler_reservation,
        &exec_cancel,
        |file| partitionable_file_rows(&spec.vortex_source, &object_store, file),
    )?;
    let ScalarScanRemainder {
        scan_config,
        mut final_acc,
        mut final_reservation,
        retained_zoned_sched_res,
        partial_narrowed_files,
        ..
    } = remainder;
    drop(scan_config);

    let total_workers = worker_budget
        .min(partial_narrowed_files.len())
        .max(seed_claims.len());
    let shared = Arc::new(ScalarWorkerShared {
        spec: Arc::clone(&spec),
        object_store,
        narrowed_files: Mutex::new(partial_narrowed_files),
        scheduler,
        cancel: exec_cancel.clone(),
        work_diag,
        substrate,
        pool: Arc::clone(&pool),
    });

    let mut join_set = shared.spawn_join_set(seed_claims, total_workers);
    drain_scalar_workers(
        &mut join_set,
        &exec_cancel,
        &mut final_acc,
        &mut final_reservation,
    )
    .await?;

    drop(shared);
    drop(scheduler_reservation);
    drop(retained_zoned_sched_res);

    if let Some(acc) = final_acc {
        let (batch, output_reservation) = emit_reserved_scalar_batch(&spec, acc.states(), &pool)?;
        drop(acc);
        drop(final_reservation);
        Ok((batch, output_reservation))
    } else {
        emit_empty_scalar_batch(&spec, &pool)
    }
}
