/// Footer-derived uncompressed-size state for Phase 2 payload pre-admission.
enum Phase2FooterBound {
    /// Pre-open stage before touching object storage (uses physical file size
    /// floored by `64 B/value`).
    PreOpen,
    /// Proven exact uncompressed byte total for all projected variable-length
    /// and nested columns from the Vortex footer's `UncompressedSizeInBytes`
    /// metadata.
    UncompressedBytes(usize),
}

/// Estimates a decoded byte upper bound for one Phase 2 file gather over
/// `row_count` selected rows BEFORE materializing the batch.
///
/// Fixed-width columns are bounded by their exact per-row Arrow buffer widths
/// plus null validity bitmaps. Variable-length and nested columns reserve their
/// exact per-row structural buffers (offsets, views, validity) plus a payload
/// bound governed by `footer_bound`.
fn estimate_phase2_payload_bytes(
    output_schema: &SchemaRef,
    phase2_col_remap: Option<&[usize]>,
    row_count: usize,
    file_size_bytes: usize,
    footer_bound: Phase2FooterBound,
) -> usize {
    if row_count == 0 {
        return 0;
    }
    let validity_bytes = row_count.div_ceil(8);
    let mut seen_p2_cols: Vec<usize> = Vec::new();
    let mut fixed_and_overhead_bytes = 0usize;
    let mut varlen_or_nested_cols = 0usize;
    for (out_idx, field) in output_schema.fields().iter().enumerate() {
        if let Some(remap) = phase2_col_remap {
            let p2_idx = remap[out_idx];
            if seen_p2_cols.contains(&p2_idx) {
                continue;
            }
            seen_p2_cols.push(p2_idx);
        }
        let field_validity = if field.is_nullable() {
            validity_bytes
        } else {
            0
        };
        let col_overhead = match field.data_type() {
            DataType::Utf8 | DataType::Binary => {
                varlen_or_nested_cols = varlen_or_nested_cols.saturating_add(1);
                row_count
                    .saturating_add(1)
                    .saturating_mul(size_of::<i32>())
                    .saturating_add(field_validity)
            }
            DataType::LargeUtf8 | DataType::LargeBinary => {
                varlen_or_nested_cols = varlen_or_nested_cols.saturating_add(1);
                row_count
                    .saturating_add(1)
                    .saturating_mul(size_of::<i64>())
                    .saturating_add(field_validity)
            }
            DataType::Utf8View | DataType::BinaryView => {
                varlen_or_nested_cols = varlen_or_nested_cols.saturating_add(1);
                row_count.saturating_mul(16).saturating_add(field_validity)
            }
            DataType::Boolean => row_count.div_ceil(8).saturating_add(field_validity),
            DataType::FixedSizeBinary(w) => row_count
                .saturating_mul(usize::try_from(*w).unwrap_or(0))
                .saturating_add(field_validity),
            other => {
                if let Some(width) = other.primitive_width() {
                    row_count
                        .saturating_mul(width)
                        .saturating_add(field_validity)
                } else {
                    varlen_or_nested_cols = varlen_or_nested_cols.saturating_add(1);
                    row_count
                        .saturating_mul(size_of::<i64>())
                        .saturating_add(field_validity)
                }
            }
        };
        fixed_and_overhead_bytes = fixed_and_overhead_bytes.saturating_add(col_overhead);
    }
    let varlen_payload_bound = if varlen_or_nested_cols > 0 {
        let compressed_floor = varlen_or_nested_cols
            .saturating_mul(row_count)
            .saturating_mul(64);
        match footer_bound {
            Phase2FooterBound::UncompressedBytes(uncompressed_bytes) => {
                uncompressed_bytes.max(file_size_bytes)
            }
            Phase2FooterBound::PreOpen => file_size_bytes.max(compressed_floor),
        }
    } else {
        0
    };
    fixed_and_overhead_bytes.saturating_add(varlen_payload_bound)
}

/// Fetches the strictly ascending `row_ranks` rows from one touched physical
/// Vortex file via one coalesced `Selection::IncludeByIndex` scan, reusing any
/// Phase-1 retained [`vortex::file::VortexFile`] handle (for zero-IO footer
/// pre-admission) without intermediate batch concatenation.
///
/// When `opened_file` is `None` and variable-length/nested columns require
/// footer inspection, opens the footer locally via
/// [`crate::oracle::vortex_scan::open_session_footer`], increments
/// `files_opened_metric` immediately, and drops the fallback footer before
/// opening the payload scan stream.
///
/// Pre-admits transient selection buffers, `file_batches` vector backing, a
/// pre-open floor BEFORE any Phase-2 I/O, and a proven decoded payload upper
/// bound from the Vortex footer's `UncompressedSizeInBytes` metadata BEFORE
/// `opener.open(file)` / `stream.next()` materializes the projected batch.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if the file cannot be opened/read, if
/// `cancel` triggers, if memory reservation exceeds the pool limit, or if the
/// returned row count does not match `row_ranks.len()`.
#[expect(
    clippy::too_many_arguments,
    reason = "Phase 2 file gather receives store, session, retained file handle, schema, remap, varlen columns, metrics, reservation, and cancellation handles"
)]
async fn fetch_phase2_file(
    opener: &Arc<dyn FileOpener>,
    object_store: &Arc<dyn datafusion::object_store::ObjectStore>,
    vortex_session: &VortexSession,
    base_file: &PartitionedFile,
    opened_file: Option<&Arc<vortex::file::VortexFile>>,
    row_ranks: Vec<(u64, usize)>,
    output_schema: &SchemaRef,
    phase2_col_remap: Option<&[usize]>,
    phase2_varlen_col_names: &[String],
    phase2_selected_rows_metric: Option<&Count>,
    files_opened_metric: &Count,
    res: &mut FusedReservation,
    base_retained_bytes: usize,
    cancel: &CancellationToken,
) -> DataFusionResult<Phase2FetchedFile> {
    check_cancelled(Some(cancel))?;
    let sel_bytes = row_ranks.len().saturating_mul(size_of::<u64>());
    let file_size_bytes = usize::try_from(base_file.object_meta.size).unwrap_or(usize::MAX);
    let pre_open_est = estimate_phase2_payload_bytes(
        output_schema,
        phase2_col_remap,
        row_ranks.len(),
        file_size_bytes,
        Phase2FooterBound::PreOpen,
    );
    let with_sel_base = base_retained_bytes.saturating_add(sel_bytes);
    // Stage 1 pre-admission: refuse incompressible wide files and large row
    // counts BEFORE any Phase-2 object-store read.
    res.sync_exact(with_sel_base.saturating_add(pre_open_est))?;

    // Stage 2 pre-admission: when variable-length or nested columns are
    // projected, inspect the Vortex file footer's `UncompressedSizeInBytes`
    // metadata BEFORE calling `opener.open(file)` / `stream.next()` so highly
    // compressible wide payloads (tiny on-disk file, huge decoded strings) are
    // refused before payload materialization. Reuses Phase 1's retained
    // `VortexFile` handle whenever available to avoid redundant footer opens;
    // any fallback footer stays strictly local and is dropped immediately after
    // reading its stats.
    let est_payload_bytes = if !phase2_varlen_col_names.is_empty() && !row_ranks.is_empty() {
        let uncompressed_opt = if let Some(vxf) = opened_file {
            footer_varlen_uncompressed_bytes(vxf.footer(), phase2_varlen_col_names)
        } else {
            let open_footer_fut = crate::oracle::vortex_scan::open_session_footer(
                vortex_session,
                object_store,
                base_file,
            );
            let footer = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                opened = open_footer_fut => opened?,
            };
            // Record the fallback open immediately so `files_opened` stays
            // accurate even if a subsequent pre-admission or scan step fails.
            files_opened_metric.add(1);
            let uncompressed = footer_varlen_uncompressed_bytes(&footer, phase2_varlen_col_names);
            drop(footer);
            uncompressed
        };
        let Some(uncompressed_bytes) = uncompressed_opt else {
            return Err(DataFusionError::ResourcesExhausted(format!(
                "VortexTopKScanExec[phase2_fetch]: refusing Phase-2 payload materialization for {} because footer lacks exact UncompressedSizeInBytes statistics for all projected variable-length/nested columns ({phase2_varlen_col_names:?})",
                base_file.object_meta.location
            )));
        };
        let decoded_est = estimate_phase2_payload_bytes(
            output_schema,
            phase2_col_remap,
            row_ranks.len(),
            file_size_bytes,
            Phase2FooterBound::UncompressedBytes(uncompressed_bytes),
        )
        .max(pre_open_est);
        res.sync_exact(with_sel_base.saturating_add(decoded_est))?;
        decoded_est
    } else {
        pre_open_est
    };
    let mut sorted_indices: Vec<u64> = Vec::with_capacity(row_ranks.len());
    for &(r, _) in &row_ranks {
        sorted_indices.push(r);
    }
    let strict = StrictSortedBuffer::try_new(Buffer::from(sorted_indices))
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let selection = Selection::IncludeByIndex(strict);
    let mut file = base_file.clone();
    file.range = None;
    let _ = std::mem::take(&mut file.extensions);
    let file = file.with_extension(VortexAccessPlan::default().with_selection(selection));

    // Instrument the actual `Selection::IncludeByIndex` selected-row count
    // directly at the Vortex `FileOpener::open` read boundary.
    if let Some(counter) = phase2_selected_rows_metric
        && let Some(selected_rows) =
            file.extensions
                .get::<VortexAccessPlan>()
                .and_then(|plan| match plan.selection() {
                    Some(Selection::IncludeByIndex(indices)) => Some(indices.len()),
                    _ => None,
                })
    {
        counter.add(selected_rows);
    }

    let open_fut = opener.open(file)?;
    let mut stream = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = open_fut => res?,
    };
    let mut file_batches: Vec<RecordBatch> = Vec::new();
    let mut file_batches_bytes = 0usize;
    let mut total_rows = 0usize;
    loop {
        let next_batch = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            item = stream.next() => item,
        };
        let Some(batch) = next_batch else {
            break;
        };
        let b = batch?;
        let n = b.num_rows();
        if n > 0 {
            total_rows = total_rows.saturating_add(n);
            file_batches_bytes = file_batches_bytes.saturating_add(b.get_array_memory_size());
            let projected_cap = if file_batches.len() == file_batches.capacity() {
                file_batches.capacity().saturating_mul(2).max(4)
            } else {
                file_batches.capacity()
            };
            let projected_vec_bytes = projected_cap.saturating_mul(size_of::<RecordBatch>());
            res.sync_exact(
                with_sel_base
                    .saturating_add(file_batches_bytes.max(est_payload_bytes))
                    .saturating_add(projected_vec_bytes),
            )?;
            file_batches.push(b);
        }
    }
    drop(stream);
    if total_rows != row_ranks.len() {
        return Err(DataFusionError::Execution(format!(
            "VortexTopKScanExec Phase 2 row count mismatch: expected {}, got {total_rows}",
            row_ranks.len()
        )));
    }
    let file_batches_vec_bytes = file_batches
        .capacity()
        .saturating_mul(size_of::<RecordBatch>());
    res.sync_exact(
        base_retained_bytes
            .saturating_add(file_batches_bytes)
            .saturating_add(file_batches_vec_bytes),
    )?;
    Ok(Phase2FetchedFile {
        batches: file_batches,
        row_ranks,
        batch_bytes: file_batches_bytes,
        batches_vec_bytes: file_batches_vec_bytes,
    })
}

/// Executes one bounded Phase 2 concurrent winner-gather worker claiming
/// RowId-sorted per-file requests from `tasks` until exhausted.
///
/// Pre-admits per-worker rank-vector memory, transient selection/stream
/// buffers, estimated projected payload bytes, fetched batch arrays, and
/// output container backing against `pool` before allocating.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if any claimed file gather fails, if `cancel`
/// triggers, or if reserving fetched payload bytes exceeds `pool`.
#[expect(
    clippy::too_many_arguments,
    reason = "Phase 2 gather worker receives shared query-scoped handles"
)]
async fn run_phase2_gather_worker(
    opener: Arc<dyn FileOpener>,
    object_store: Arc<dyn datafusion::object_store::ObjectStore>,
    vortex_session: VortexSession,
    handles: Arc<Phase2FileHandles>,
    tasks: Arc<Vec<std::sync::Mutex<Option<Phase2FileTask>>>>,
    cursor: Arc<AtomicUsize>,
    output_schema: SchemaRef,
    phase2_col_remap: Option<Vec<usize>>,
    phase2_varlen_col_names: Arc<[String]>,
    phase2_selected_rows_metric: Option<Count>,
    substrate: TopKSubstrateMetrics,
    pool: Arc<dyn MemoryPool>,
    cancel: CancellationToken,
) -> DataFusionResult<Phase2WorkerOutput> {
    let mut worker_res = FusedReservation::new("VortexTopKScanExec[phase2_fetch]", &pool);
    let mut worker_batches: Vec<Phase2GatheredFile> = Vec::new();
    let mut worker_retained_bytes = 0usize;
    let mut w_files_opened = 0usize;
    let mut w_scans_built = 0usize;
    let mut w_bytes_read = 0usize;

    loop {
        check_cancelled(Some(&cancel))?;
        let idx = cursor.fetch_add(1, AtomicOrdering::Relaxed);
        let Some(slot) = tasks.get(idx) else {
            break;
        };
        let Some(task) = slot
            .lock()
            .map_err(|_| DataFusionError::Execution("phase2 gather slot lock poisoned".to_owned()))?
            .take()
        else {
            continue;
        };
        let rank_bytes = task
            .row_ranks
            .capacity()
            .saturating_mul(size_of::<(u64, usize)>());
        let worker_vec_bytes = worker_batches
            .capacity()
            .saturating_mul(size_of::<Phase2GatheredFile>());
        let in_flight_base = worker_vec_bytes
            .saturating_add(worker_retained_bytes)
            .saturating_add(rank_bytes);
        worker_res.sync_exact(in_flight_base)?;

        let win_idx = task.win_idx;
        let p2_file = &handles.winning_files[win_idx];
        if !handles.opened_file_flags[win_idx].swap(true, AtomicOrdering::AcqRel) {
            w_files_opened = w_files_opened.saturating_add(1);
        }
        w_scans_built = w_scans_built.saturating_add(1);
        w_bytes_read = w_bytes_read.saturating_add(file_scanned_bytes(p2_file));
        let fetched = fetch_phase2_file(
            &opener,
            &object_store,
            &vortex_session,
            p2_file,
            handles.opened_files[win_idx].as_ref(),
            task.row_ranks,
            &output_schema,
            phase2_col_remap.as_deref(),
            &phase2_varlen_col_names,
            phase2_selected_rows_metric.as_ref(),
            &substrate.files_opened,
            &mut worker_res,
            in_flight_base,
            &cancel,
        )
        .await?;
        let Phase2FetchedFile {
            batches: file_batches,
            row_ranks,
            batch_bytes,
            batches_vec_bytes: file_batches_vec_bytes,
        } = fetched;
        let next_retained = worker_retained_bytes
            .saturating_add(rank_bytes)
            .saturating_add(batch_bytes)
            .saturating_add(file_batches_vec_bytes);
        let projected_cap = if worker_batches.len() == worker_batches.capacity() {
            worker_batches.capacity().saturating_mul(2).max(4)
        } else {
            worker_batches.capacity()
        };
        let projected_vec_bytes = projected_cap.saturating_mul(size_of::<Phase2GatheredFile>());
        worker_res.sync_exact(next_retained.saturating_add(projected_vec_bytes))?;
        worker_retained_bytes = next_retained;
        worker_batches.push((file_batches, row_ranks));
        let actual_vec_bytes = worker_batches
            .capacity()
            .saturating_mul(size_of::<Phase2GatheredFile>());
        worker_res.sync_exact(worker_retained_bytes.saturating_add(actual_vec_bytes))?;
    }

    substrate.files_opened.add(w_files_opened);
    substrate.scans_built.add(w_scans_built);
    substrate.bytes_read.add(w_bytes_read);

    Ok((worker_batches, worker_retained_bytes, worker_res))
}
