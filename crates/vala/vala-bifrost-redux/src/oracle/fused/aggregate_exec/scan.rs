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
    let attempt_cancel = crate::oracle::bindings::bindings_for_task(&context)
        .ok()
        .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()));

    crate::oracle::vortex_scan::bind_source_attempt_context(
        &spec.vortex_source,
        attempt_cancel.clone(),
        Some(Arc::clone(&pool)),
    );

    let exec_cancel = attempt_cancel
        .as_ref()
        .map_or_else(CancellationToken::new, CancellationToken::child_token);
    let _cancel_guard = CancelOnDropGuard(exec_cancel.clone());

    if exec_cancel.is_cancelled() {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let scoped_config = scoped_file_scan_config(&spec.file_scan_config, partition_filter);
    let has_files = scoped_config
        .file_groups
        .iter()
        .any(|fg| !fg.files().is_empty());

    if !has_files {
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

    let mut final_acc: Option<ScalarAggAccumulator> = None;
    let mut final_reservation: Option<FusedReservation> = None;

    // Exact `Zoned` / file-stats summary fast path (`Q01`/`Q02`/`Q03`):
    // pre-admit coalescing, fallback-group, and accumulator memory on `pool`
    // BEFORE allocating; fall back cleanly to the ordinary scan path on
    // `ResourcesExhausted` with zero leaked reservation.
    let mut scan_config = scoped_config;
    let mut retained_zoned_sched_res: Option<FusedReservation> = None;
    let mut retained_mixed_bytes_for_scan = 0_usize;
    let mut partial_narrowed_files: Vec<(usize, PartitionedFile)> = Vec::new();
    let mut has_morsel_files = true;
    if let Some(zoned_plan) = classify_zoned_scalar_plan(&spec) {
        let sched_est_bytes = estimate_zoned_summary_sched_bytes(&scan_config.file_groups);
        let initial_acc_bytes = spec.aggs.len().saturating_mul(size_of::<ScalarAggState>());
        let mut zoned_sched_res =
            FusedReservation::new("FusedScalarAggregateExec[zoned_sched]", &pool);
        let mut summary_res =
            FusedReservation::new("FusedScalarAggregateExec[zoned_summary]", &pool);
        if zoned_sched_res.sync_exact(sched_est_bytes).is_ok()
            && summary_res.sync_exact(initial_acc_bytes).is_ok()
        {
            let coalesced = coalesce_full_file_ranges(&scan_config.file_groups);
            let mut summary_acc = ScalarAggAccumulator::new(&spec.aggs);
            let session = spec.vortex_source.vortex_session().clone();
            let plan_ref = &zoned_plan;
            let spec_ref = spec.as_ref();
            let session_ref = &session;
            let store_ref = &object_store;
            let pool_ref = &pool;
            let cancel_ref = &exec_cancel;

            let mut outcomes = futures_util::stream::iter(coalesced)
                .map(|(group_idx, file)| async move {
                    try_summarize_file(
                        group_idx,
                        file,
                        plan_ref,
                        spec_ref,
                        session_ref,
                        store_ref,
                        pool_ref,
                        cancel_ref,
                    )
                    .await
                })
                .buffer_unordered(worker_budget.max(1));

            let mut fallback_by_group: Vec<Vec<PartitionedFile>> =
                vec![Vec::new(); scan_config.file_groups.len()];
            let mut any_fallback = false;
            let mut retained_mixed_bytes = 0_usize;
            while let Some(res) = outcomes.next().await {
                match res? {
                    FileZonedOutcome::Exact(file_acc, file_res) => {
                        let merge_budget = summary_acc
                            .allocated_bytes()
                            .saturating_add(file_acc.allocated_bytes());
                        summary_res.sync_exact(merge_budget)?;
                        summary_acc.merge_from(&file_acc);
                        drop(file_acc);
                        drop(file_res);
                        summary_res.sync_exact(summary_acc.allocated_bytes())?;
                    }
                    FileZonedOutcome::Partial {
                        acc: file_acc,
                        file_res,
                        mixed_ranges_bytes,
                        group_idx,
                        narrowed_file,
                    } => {
                        let merge_budget = summary_acc
                            .allocated_bytes()
                            .saturating_add(file_acc.allocated_bytes());
                        summary_res.sync_exact(merge_budget)?;
                        summary_acc.merge_from(&file_acc);
                        retained_mixed_bytes =
                            retained_mixed_bytes.saturating_add(mixed_ranges_bytes);
                        zoned_sched_res.sync_exact(
                            zoned_sched_res
                                .reserved()
                                .saturating_add(mixed_ranges_bytes),
                        )?;
                        drop(file_acc);
                        drop(file_res);
                        summary_res.sync_exact(summary_acc.allocated_bytes())?;
                        partial_narrowed_files.push((group_idx, narrowed_file));
                    }
                    FileZonedOutcome::Fallback(group_idx, file)
                        if file.range.is_none()
                            && file.extensions.get::<VortexAccessPlan>().is_none() =>
                    {
                        // A summary already reunited this file. Keep the same
                        // single-open boundary when it needs a physical scan.
                        partial_narrowed_files.push((group_idx, file));
                    }
                    FileZonedOutcome::Fallback(group_idx, file) => {
                        fallback_by_group[group_idx].push(file);
                        any_fallback = true;
                    }
                }
            }
            drop(outcomes);

            if !any_fallback && partial_narrowed_files.is_empty() {
                drop(fallback_by_group);
                drop(zoned_sched_res);
                let (batch, output_reservation) =
                    emit_reserved_scalar_batch(&spec, summary_acc.states(), &pool)?;
                drop(summary_acc);
                drop(summary_res);
                return Ok((batch, output_reservation));
            }

            final_acc = Some(summary_acc);
            final_reservation = Some(summary_res);
            has_morsel_files = any_fallback;
            if any_fallback {
                let mut narrowed_config = scan_config.into_owned();
                for (fg, files) in narrowed_config
                    .file_groups
                    .iter_mut()
                    .zip(fallback_by_group)
                {
                    *fg = FileGroup::new(files);
                }
                scan_config = Cow::Owned(narrowed_config);
            }
            retained_mixed_bytes_for_scan = retained_mixed_bytes;
            retained_zoned_sched_res = Some(zoned_sched_res);
        } else {
            drop(summary_res);
            drop(zoned_sched_res);
        }
    }

    let mut scheduler_reservation =
        FusedReservation::new("FusedScalarAggregateExec[scheduler]", &pool);
    let (scheduler, mut seed_claims) = if has_morsel_files {
        let seed_bytes = worker_budget.saturating_mul(size_of::<(usize, RunningClaim)>());
        let has_row_range_access_plan = scan_config.file_groups.iter().any(|fg| {
            fg.files().iter().any(|f| {
                f.extensions
                    .get::<VortexAccessPlan>()
                    .and_then(VortexAccessPlan::row_ranges)
                    .is_some()
            })
        });
        // Coalesce contiguous/overlapping byte `FileRange`s into one scan unit
        // per physical file; preserve explicit `VortexAccessPlan` row ranges
        // (and disconnected byte ranges) verbatim.
        let sched = Arc::new(if has_row_range_access_plan {
            MorselScheduler::try_new_reserved(
                scan_config.as_ref(),
                worker_budget,
                seed_bytes,
                &mut scheduler_reservation,
            )?
        } else {
            MorselScheduler::try_new_per_file_reserved(
                scan_config.as_ref(),
                worker_budget,
                seed_bytes,
                &mut scheduler_reservation,
            )?
        });
        // Collect all bounded seed claims (`W = worker_budget.min(claims)`) BEFORE
        // spawning any worker so fast workers cannot drain seeds and reduce
        // effective parallelism below `W`.
        let mut seeds = Vec::with_capacity(worker_budget);
        for worker_idx in 0..worker_budget {
            let Some(first_claim) = MorselScheduler::claim_for_worker(&sched, worker_idx) else {
                break;
            };
            seeds.push(first_claim);
        }
        (Some(sched), seeds)
    } else {
        (None, Vec::new())
    };
    drop(scan_config);
    // Reverse so `.pop()` visits narrowed files in deterministic original order.
    partial_narrowed_files.reverse();
    partial_narrowed_files.shrink_to_fit();
    if let Some(res) = retained_zoned_sched_res.as_mut() {
        let retained_narrowed_bytes =
            retained_mixed_bytes_for_scan.saturating_add(estimate_owned_narrowed_files_bytes(
                &partial_narrowed_files,
                partial_narrowed_files.capacity(),
            ));
        let _ = res.sync_exact(retained_narrowed_bytes);
    }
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

    seed_claims.reverse();
    let mut join_set = tokio::task::JoinSet::new();
    for worker_idx in 0..total_workers {
        let first_claim = seed_claims.pop();
        join_set.spawn(run_scalar_worker(
            worker_idx,
            first_claim,
            Arc::clone(&shared),
        ));
    }

    loop {
        let next_joined = tokio::select! {
            biased;
            () = exec_cancel.cancelled() => {
                abort_and_drain(&exec_cancel, &mut join_set).await;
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
                abort_and_drain(&exec_cancel, &mut join_set).await;
                return Err(err);
            }
            Err(join_err) => {
                abort_and_drain(&exec_cancel, &mut join_set).await;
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
                abort_and_drain(&exec_cancel, &mut join_set).await;
                return Err(err);
            }
            dst.merge_from(&partial);
            drop(partial);
            drop(partial_reservation);
            if let Err(err) = dst_res.sync_exact(dst.allocated_bytes()) {
                abort_and_drain(&exec_cancel, &mut join_set).await;
                return Err(err);
            }
        } else {
            final_acc = Some(partial);
            final_reservation = Some(partial_reservation);
        }
    }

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
