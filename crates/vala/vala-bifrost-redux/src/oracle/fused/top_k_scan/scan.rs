/// Substrate diagnostic counter handles emitted by [`VortexTopKScanExec`].
#[derive(Clone)]
struct TopKSubstrateMetrics {
    /// Storage files opened across Phase 1 and Phase 2 workers.
    files_opened: Count,
    /// Physical scans built across Phase 1 and Phase 2 workers.
    scans_built: Count,
    /// Column segments scanned across Phase 1 workers.
    segments_scanned: Count,
    /// Scheduled storage bytes scanned across Phase 1 and Phase 2 workers.
    bytes_read: Count,
    /// Nanoseconds spent scheduling scan morsels (allocated only when `work_diagnostics_enabled()`).
    scan_schedule_ns: Option<Count>,
    /// Nanoseconds spent decoding/scanning batches (allocated only when `work_diagnostics_enabled()`).
    decode_ns: Option<Count>,
}

/// Executes one Phase 1 work-stealing worker, returning its bounded Top-K
/// candidate entries, owned candidate-key heap bytes, and retained
/// [`FusedReservation`].
///
/// When `morsel.ordered_prunable` is `true` and the claimed granule's exact
/// min/max bound strictly exceeds the active Top-K threshold, sets
/// `stop_claiming` and terminates claiming immediately so sibling workers do
/// not claim remaining tail granules.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if opening or decoding a Vortex scan batch
/// fails, if `worker_cancel` is cancelled, or if reserving worker heap memory
/// exceeds the pool limit.
#[expect(
    clippy::too_many_arguments,
    reason = "Phase 1 worker receives shared query-scoped handles"
)]
async fn run_phase1_worker(
    spec: Arc<TopKScanSpec>,
    phase1_scan: Arc<Phase1ScanHandle>,
    worker_slot: usize,
    morsels: Arc<Vec<std::sync::Mutex<Option<TopKMorsel>>>>,
    cursor: Arc<AtomicUsize>,
    stop_claiming: Arc<AtomicBool>,
    object_store: Arc<dyn object_store::ObjectStore>,
    needed_cols: Arc<[usize]>,
    pool: Arc<dyn MemoryPool>,
    shared_dicts: Arc<SharedProbeDictCache>,
    shared_bound: Arc<SharedTopKBound>,
    granules_pruned_metric: Option<datafusion::physical_plan::metrics::Count>,
    prepared_tiles_metric: Option<datafusion::physical_plan::metrics::Count>,
    opened_file_flags: Arc<Vec<AtomicBool>>,
    substrate: TopKSubstrateMetrics,
    worker_cancel: CancellationToken,
) -> DataFusionResult<(Vec<HeapEntry>, usize, FusedReservation)> {
    let heap_limit = spec.heap_limit();
    let mut ctx = phase1_scan.source.vortex_session().create_execution_ctx();
    let mut resolver =
        SpanProbeDictResolver::new(shared_dicts, &pool, "VortexTopKScanExec[prim_dict_probe]");
    let mut tracked = FusedReservation::new("VortexTopKScanExec[phase1_worker]", &pool);
    let primary_dt = &spec.narrow_types[spec.sort_narrow_indices[0]];
    let initial_worker_backing = heap_limit
        .saturating_add(1)
        .saturating_mul(std::mem::size_of::<HeapEntry>())
        .saturating_add(TopKPrimaryScratch::required_bytes_for_data_type(primary_dt));
    // Admit worker heap backing and boxed tile scratch BEFORE allocating.
    tracked.sync_exact(initial_worker_backing)?;
    let mut primary_tile_scratch = TopKPrimaryScratch::for_data_type(primary_dt);
    let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(heap_limit + 1);
    let mut heap_bytes = 0usize;
    let mut row_idx_buf: Vec<u64> = Vec::new();
    let mut row_idx_valid_buf: Vec<u8> = Vec::new();
    let mut w_files_opened = 0usize;
    let mut w_scans_built = 0usize;
    let mut w_segments_scanned = 0usize;
    let mut w_bytes_read = 0usize;
    let mut w_decode_ns = 0u64;
    let record_decode_ns = substrate.decode_ns.is_some();

    loop {
        check_cancelled(Some(&worker_cancel))?;
        if stop_claiming.load(AtomicOrdering::Acquire) {
            break;
        }
        let idx = cursor.fetch_add(1, AtomicOrdering::Relaxed);
        let Some(slot) = morsels.get(idx) else {
            break;
        };
        let Some(morsel) = slot
            .lock()
            .map_err(|_| DataFusionError::Execution("top-k morsel slot lock poisoned".to_owned()))?
            .take()
        else {
            continue;
        };
        if can_prune_morsel_by_bounds(&morsel, &spec, &heap, &shared_bound) {
            if let Some(counter) = &granules_pruned_metric {
                counter.add(morsel.granule_count);
            }
            if morsel.ordered_prunable {
                stop_claiming.store(true, AtomicOrdering::Release);
                break;
            }
            continue;
        }
        if !opened_file_flags[morsel.file_idx as usize].swap(true, AtomicOrdering::AcqRel) {
            w_files_opened = w_files_opened.saturating_add(1);
        }
        w_scans_built = w_scans_built.saturating_add(1);
        w_bytes_read = w_bytes_read.saturating_add(file_scanned_bytes(&morsel.file));
        let open_fut = phase1_scan.source.open_scan_batches(
            Arc::clone(&object_store),
            &phase1_scan.config,
            morsel.group_idx,
            morsel.file.clone(),
        )?;
        let mut stream = tokio::select! {
            biased;
            () = worker_cancel.cancelled() => {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            res = open_fut => res?,
        };
        loop {
            let next_item = tokio::select! {
                biased;
                () = worker_cancel.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                item = stream.next() => item,
            };
            let Some(item) = next_item else {
                break;
            };
            let batch = item?;
            let decode_start = record_decode_ns.then(std::time::Instant::now);
            let segs = peel_scan_batch(batch, &needed_cols, &mut ctx)?;
            for seg in &segs {
                if seg.len == 0 {
                    continue;
                }
                w_segments_scanned = w_segments_scanned.saturating_add(1);
                check_cancelled(Some(&worker_cancel))?;
                let (row_indices, row_idx_buf_bytes) = if spec.direct_emit_map.is_some() {
                    (None, 0_usize)
                } else {
                    let row_idx_col = seg.columns.last().expect("row_index column present");
                    let pre_row_idx_base = heap_bytes
                        .saturating_add(
                            heap.capacity()
                                .saturating_mul(std::mem::size_of::<HeapEntry>()),
                        )
                        .saturating_add(primary_tile_scratch.allocated_bytes());
                    let (ids, bytes) = extract_row_indices(
                        row_idx_col,
                        seg.len,
                        &mut row_idx_buf,
                        &mut row_idx_valid_buf,
                        &mut tracked,
                        pre_row_idx_base,
                        &mut resolver,
                        &mut ctx,
                    )?;
                    (Some(ids), bytes)
                };

                let seg_res = ingest_general_segment(
                    seg,
                    row_indices,
                    morsel.file_idx,
                    &spec,
                    &mut heap,
                    &mut heap_bytes,
                    row_idx_buf_bytes,
                    &mut tracked,
                    &mut primary_tile_scratch,
                    prepared_tiles_metric.as_ref(),
                    &mut resolver,
                    &mut ctx,
                    Some(&worker_cancel),
                );
                // Retire span-scoped decoded dictionaries immediately after this
                // segment finishes so dictionaries are never pinned for the query.
                resolver.retire_span();
                seg_res?;

                let total_bytes = heap_bytes
                    .saturating_add(
                        heap.capacity()
                            .saturating_mul(std::mem::size_of::<HeapEntry>()),
                    )
                    .saturating_add(primary_tile_scratch.allocated_bytes())
                    .saturating_add(row_idx_buf_bytes);
                tracked.sync(total_bytes)?;
                if heap.len() >= heap_limit
                    && let Some(worst) = heap.peek()
                {
                    shared_bound.tighten(&worst.keys[0]);
                } else {
                    shared_bound.report_worker_partial(worker_slot, &heap);
                }
            }
            if let Some(start) = decode_start {
                w_decode_ns = w_decode_ns
                    .saturating_add(u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX));
            }
        }
    }

    substrate.files_opened.add(w_files_opened);
    substrate.scans_built.add(w_scans_built);
    substrate.segments_scanned.add(w_segments_scanned);
    substrate.bytes_read.add(w_bytes_read);
    if let Some(counter) = &substrate.decode_ns {
        counter.add(usize::try_from(w_decode_ns).unwrap_or(usize::MAX));
    }

    resolver.retire_span();
    drop(row_idx_buf);
    drop(row_idx_valid_buf);
    drop(primary_tile_scratch);
    let entries = heap.into_vec();
    let retained_bytes = heap_bytes.saturating_add(
        entries
            .capacity()
            .saturating_mul(std::mem::size_of::<HeapEntry>()),
    );
    tracked.sync_exact(retained_bytes)?;
    Ok((entries, heap_bytes, tracked))
}

/// Reusable per-worker L1 tile scratch for the single active primary sort
/// column width (e.g. `EventTime` in Q23), allocated once per Phase 1 worker.
enum TopKPrimaryScratch {
    /// No integer/temporal tile scratch needed (e.g. string or float primary key).
    None,
    /// Signed 8-bit integer tile scratch.
    I8(Box<PrimitiveTileScratch<i8>>),
    /// Signed 16-bit integer tile scratch.
    I16(Box<PrimitiveTileScratch<i16>>),
    /// Signed 32-bit integer / `Date32` tile scratch.
    I32(Box<PrimitiveTileScratch<i32>>),
    /// Signed 64-bit integer / `Date64` / `Timestamp` tile scratch.
    I64(Box<PrimitiveTileScratch<i64>>),
    /// Unsigned 8-bit integer tile scratch.
    U8(Box<PrimitiveTileScratch<u8>>),
    /// Unsigned 16-bit integer tile scratch.
    U16(Box<PrimitiveTileScratch<u16>>),
    /// Unsigned 32-bit integer tile scratch.
    U32(Box<PrimitiveTileScratch<u32>>),
    /// Unsigned 64-bit integer tile scratch.
    U64(Box<PrimitiveTileScratch<u64>>),
}

impl TopKPrimaryScratch {
    /// Computes the exact heap bytes required by [`Self::for_data_type`]
    /// without allocating, so Phase 1 workers can pre-admit scratch against
    /// [`FusedReservation`] before allocation.
    fn required_bytes_for_data_type(dt: &DataType) -> usize {
        match dt {
            DataType::Int8 => size_of::<PrimitiveTileScratch<i8>>(),
            DataType::Int16 => size_of::<PrimitiveTileScratch<i16>>(),
            DataType::Int32 | DataType::Date32 => size_of::<PrimitiveTileScratch<i32>>(),
            DataType::Int64 | DataType::Date64 | DataType::Timestamp(_, _) => {
                size_of::<PrimitiveTileScratch<i64>>()
            }
            DataType::UInt8 => size_of::<PrimitiveTileScratch<u8>>(),
            DataType::UInt16 => size_of::<PrimitiveTileScratch<u16>>(),
            DataType::UInt32 => size_of::<PrimitiveTileScratch<u32>>(),
            DataType::UInt64 => size_of::<PrimitiveTileScratch<u64>>(),
            _ => 0,
        }
    }

    /// Pre-allocates the single tile scratch needed for primary sort type `dt`.
    fn for_data_type(dt: &DataType) -> Self {
        match dt {
            DataType::Int8 => Self::I8(Box::default()),
            DataType::Int16 => Self::I16(Box::default()),
            DataType::Int32 | DataType::Date32 => Self::I32(Box::default()),
            DataType::Int64 | DataType::Date64 | DataType::Timestamp(_, _) => {
                Self::I64(Box::default())
            }
            DataType::UInt8 => Self::U8(Box::default()),
            DataType::UInt16 => Self::U16(Box::default()),
            DataType::UInt32 => Self::U32(Box::default()),
            DataType::UInt64 => Self::U64(Box::default()),
            _ => Self::None,
        }
    }

    /// Returns heap bytes currently allocated by this tile scratch.
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::None => 0,
            Self::I8(_) => size_of::<PrimitiveTileScratch<i8>>(),
            Self::I16(_) => size_of::<PrimitiveTileScratch<i16>>(),
            Self::I32(_) => size_of::<PrimitiveTileScratch<i32>>(),
            Self::I64(_) => size_of::<PrimitiveTileScratch<i64>>(),
            Self::U8(_) => size_of::<PrimitiveTileScratch<u8>>(),
            Self::U16(_) => size_of::<PrimitiveTileScratch<u16>>(),
            Self::U32(_) => size_of::<PrimitiveTileScratch<u32>>(),
            Self::U64(_) => size_of::<PrimitiveTileScratch<u64>>(),
        }
    }
}

/// Maps a primitive integer primary sort key into [`SortVal`] and compares it
/// against a stored [`SortVal`] without duplicating signed vs unsigned loops.
trait PrimarySortInt: Copy {
    /// Converts this primitive integer into its canonical [`SortVal`].
    fn into_sort_val(self) -> SortVal;

    /// Compares this value against a non-null [`SortVal`].
    fn cmp_sort_val(self, other: &SortVal) -> Ordering;
}

macro_rules! impl_primary_sort_signed {
    ($($t:ty),+ $(,)?) => {
        $(
            impl PrimarySortInt for $t {
                #[inline]
                fn into_sort_val(self) -> SortVal {
                    SortVal::I64(i64::from(self))
                }

                #[inline]
                fn cmp_sort_val(self, other: &SortVal) -> Ordering {
                    match other {
                        SortVal::I64(y) => i64::from(self).cmp(y),
                        _ => Ordering::Equal,
                    }
                }
            }
        )+
    };
}

macro_rules! impl_primary_sort_unsigned {
    ($($t:ty),+ $(,)?) => {
        $(
            impl PrimarySortInt for $t {
                #[inline]
                fn into_sort_val(self) -> SortVal {
                    SortVal::U64(u64::from(self))
                }

                #[inline]
                fn cmp_sort_val(self, other: &SortVal) -> Ordering {
                    match other {
                        SortVal::U64(y) => u64::from(self).cmp(y),
                        _ => Ordering::Equal,
                    }
                }
            }
        )+
    };
}

impl_primary_sort_signed!(i8, i16, i32, i64);
impl_primary_sort_unsigned!(u8, u16, u32, u64);

/// Compares secondary sort columns `1..num_sort_cols` (and finally the
/// deterministic `(file_idx, row_idx)` tie-breaker) at row `r` against `worst`
/// by borrowing without allocating owned [`SortVal::Bytes`] or `Vec<SortVal>`.
///
/// Returns `Ok(true)` only when the complete tuple strictly improves `worst`
/// and must be materialized into the bounded heap.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if reading a secondary sort column fails.
#[inline]
fn tie_beats_worst(
    seg: &DecodedSegment,
    r: usize,
    row_pos: (u32, u64),
    spec: &TopKScanSpec,
    worst: &HeapEntry,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<bool> {
    for s_idx in 1..spec.sort_options.len() {
        let ni = spec.sort_narrow_indices[s_idx];
        let dt = &spec.narrow_types[ni];
        let ord = cmp_col_row_against_sort_val(
            &seg.columns[ni],
            dt,
            r,
            &worst.keys[s_idx],
            spec.sort_options[s_idx],
            resolver,
            ctx,
        )?;
        match ord {
            Ordering::Less => return Ok(true),
            Ordering::Greater => return Ok(false),
            Ordering::Equal => {}
        }
    }
    Ok(row_pos < (worst.file_idx, worst.row_idx))
}

/// Materializes candidate sort keys for winning row `r` (pre-admitting heap
/// bytes against `tracked` BEFORE allocation, preserving live
/// `extra_scratch_bytes`) and pushes the entry into `heap`.
///
/// Returns the entry evicted from a full heap, if any, so callers can detect
/// a tightened bound without cloning keys.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if reading a sort key or reserving memory fails.
#[expect(
    clippy::too_many_arguments,
    reason = "candidate admission updates bounded heap and memory reservation together"
)]
fn admit_candidate_row(
    seg: &DecodedSegment,
    r: usize,
    file_idx: u32,
    row_idx: u64,
    predecoded_primary: Option<SortVal>,
    spec: &TopKScanSpec,
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    extra_scratch_bytes: usize,
    tracked: &mut FusedReservation,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<HeapEntry>> {
    let heap_limit = spec.heap_limit();
    let num_sort_cols = spec.sort_options.len();
    let fixed_keys_bytes = num_sort_cols.saturating_mul(std::mem::size_of::<SortVal>());
    let base_bytes = heap_bytes
        .saturating_add(
            heap.capacity()
                .saturating_mul(std::mem::size_of::<HeapEntry>()),
        )
        .saturating_add(extra_scratch_bytes);
    let mut pending_bytes = fixed_keys_bytes;
    tracked.sync(base_bytes.saturating_add(pending_bytes))?;
    let mut keys = Vec::with_capacity(num_sort_cols);
    for s_idx in 0..num_sort_cols {
        let val = if s_idx == 0
            && let Some(primary) = predecoded_primary.clone()
        {
            primary
        } else {
            let ni = spec.sort_narrow_indices[s_idx];
            let dt = &spec.narrow_types[ni];
            read_sort_val(
                &seg.columns[ni],
                dt,
                r,
                resolver,
                ctx,
                tracked,
                base_bytes.saturating_add(pending_bytes),
            )?
        };
        pending_bytes = pending_bytes.saturating_add(val.heap_bytes());
        keys.push(val);
    }
    let candidate = HeapEntry {
        keys,
        options: Arc::clone(&spec.sort_options),
        file_idx,
        row_idx,
    };
    Ok(push_bounded_heap(heap, heap_bytes, candidate, heap_limit))
}

/// Evaluates one decoded primitive primary sort key `row_val` against the
/// bounded heap threshold, checking secondary tie-break columns by borrowing
/// via [`tie_beats_worst`] before admitting a winning row.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if tie-break reading or memory reservation fails.
#[inline]
#[expect(
    clippy::too_many_arguments,
    reason = "row admission updates bounded heap and memory reservation together"
)]
fn consider_primary_row<T: PrimarySortInt>(
    row_val: Option<T>,
    r: usize,
    file_idx: u32,
    row_idx: u64,
    seg: &DecodedSegment,
    spec: &TopKScanSpec,
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    extra_scratch_bytes: usize,
    tracked: &mut FusedReservation,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<()> {
    let heap_limit = spec.heap_limit();
    let primary_opts = spec.sort_options[0];
    if heap.len() >= heap_limit
        && let Some(worst) = heap.peek()
    {
        let ord = cmp_opt_against_sort_val(row_val, &worst.keys[0], primary_opts, |x, o| {
            x.cmp_sort_val(o)
        });
        if ord == Ordering::Greater {
            return Ok(());
        }
        if ord == Ordering::Equal
            && !tie_beats_worst(seg, r, (file_idx, row_idx), spec, worst, resolver, ctx)?
        {
            return Ok(());
        }
    }
    let primary_sv = row_val.map_or(SortVal::Null, PrimarySortInt::into_sort_val);
    admit_candidate_row(
        seg,
        r,
        file_idx,
        row_idx,
        Some(primary_sv),
        spec,
        heap,
        heap_bytes,
        extra_scratch_bytes,
        tracked,
        resolver,
        ctx,
    )
    .map(drop)
}

/// Attempts [`PreparedPrimitive<T>`] tile ingestion for a primitive or
/// `PackedPrimitive` integer/temporal primary sort column, returning `Ok(true)`
/// when handled or `Ok(false)` to fall back to generic per-row ingestion.
///
/// Pre-admits [`PreparedPrimitive<T>`] auxiliary buffers (RLE child buffers,
/// validity bitmaps, chunk offsets) against `tracked` BEFORE preparation.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if tile decoding, tie-break reading,
/// cancellation, or memory reservation fails.
#[expect(
    clippy::too_many_arguments,
    reason = "prepared-tile Top-K ingestion updates bounded heap and reservation together"
)]
fn try_ingest_prepared_primary<T: FastLanesChunkUnpack + PrimarySortInt>(
    array: &vortex::array::ArrayRef,
    validity: &Mask,
    offset: usize,
    seg_len: usize,
    seg: &DecodedSegment,
    row_indices: Option<&[u64]>,
    file_idx: u32,
    spec: &TopKScanSpec,
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    row_idx_buf_bytes: usize,
    tracked: &mut FusedReservation,
    tile_scratch: &mut PrimitiveTileScratch<T>,
    prepared_tiles_metric: Option<&datafusion::physical_plan::metrics::Count>,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<bool> {
    let sliced = if offset == 0 && seg_len == array.len() {
        array.clone()
    } else {
        array
            .slice(offset..offset + seg_len)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };
    let aux_bytes = prepared_primitive_aux_bytes_from_mask::<T>(&sliced, validity);
    let extra_scratch_bytes = size_of::<PrimitiveTileScratch<T>>()
        .saturating_add(row_idx_buf_bytes)
        .saturating_add(aux_bytes);
    let pre_prep_bytes = heap_bytes
        .saturating_add(
            heap.capacity()
                .saturating_mul(std::mem::size_of::<HeapEntry>()),
        )
        .saturating_add(extra_scratch_bytes);
    tracked.sync(pre_prep_bytes)?;

    let Some(prepared) = PreparedPrimitive::<T>::try_new(sliced, &[], ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
    else {
        return Ok(false);
    };

    let check_outer_mask = !matches!(validity, Mask::AllTrue(_));
    let all_outer_null = matches!(validity, Mask::AllFalse(_));
    let heap_limit = spec.heap_limit();
    let primary_opts = spec.sort_options[0];

    let mut tile_start = 0_usize;
    let mut candidates: [(u16, Option<T>); FL_CHUNK_SIZE] = [(0, None); FL_CHUNK_SIZE];
    while tile_start < seg_len {
        check_cancelled(cancel)?;
        let tile_end = (tile_start + FL_CHUNK_SIZE).min(seg_len);
        let worst_primary = (heap.len() >= heap_limit)
            .then(|| heap.peek().map(|w| &w.keys[0]))
            .flatten();
        let run_tile = || -> DataFusionResult<usize> {
            let tile = prepared
                .decode_tile(tile_start..tile_end, tile_scratch)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            if let Some(counter) = prepared_tiles_metric {
                counter.add(1);
            }

            let mut cand_len = 0_usize;
            for (local_r, &raw_v) in tile.values.iter().enumerate() {
                let r = tile_start + local_r;
                let is_valid = if all_outer_null {
                    false
                } else {
                    let tile_ok = match tile.validity {
                        TileValidity::AllNull => false,
                        TileValidity::AllValid => true,
                        TileValidity::Mask(m) => m[local_r],
                    };
                    tile_ok && (!check_outer_mask || validity.value(offset + r))
                };
                let val_opt = is_valid.then_some(raw_v);
                if let Some(worst_key) = worst_primary {
                    let ord = cmp_opt_against_sort_val(
                        val_opt,
                        worst_key,
                        primary_opts,
                        PrimarySortInt::cmp_sort_val,
                    );
                    if ord == Ordering::Greater {
                        continue;
                    }
                }
                candidates[cand_len] = (u16::try_from(local_r).unwrap_or(u16::MAX), val_opt);
                cand_len += 1;
            }
            Ok(cand_len)
        };
        #[cfg(test)]
        let cand_len = super::test_support::run_in_worker_hot_loop_scope(run_tile)?;
        #[cfg(not(test))]
        let cand_len = {
            let mut run_tile = run_tile;
            run_tile()?
        };

        for &(local_r_u16, val_opt) in &candidates[..cand_len] {
            let local_r = usize::from(local_r_u16);
            let r = tile_start + local_r;
            let row_idx = row_indices.map_or(r as u64, |ids| ids[r]);
            consider_primary_row(
                val_opt,
                r,
                file_idx,
                row_idx,
                seg,
                spec,
                heap,
                heap_bytes,
                extra_scratch_bytes,
                tracked,
                resolver,
                ctx,
            )?;
        }
        tile_start = tile_end;
    }
    Ok(true)
}

/// Tight register-loop ingestion for a contiguous slice of primitive integer or
/// temporal primary sort keys (used for Arrow fallback primary columns so
/// `DataType` dispatch and array downcasting happen ONCE per segment instead
/// of per row).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if tie-break reading, cancellation, or memory
/// reservation fails.
#[expect(
    clippy::too_many_arguments,
    reason = "segment slice ingestion updates bounded heap and reservation together"
)]
fn ingest_primary_slice<T: PrimarySortInt>(
    values: &[T],
    nulls: Option<&arrow::buffer::NullBuffer>,
    offset: usize,
    seg: &DecodedSegment,
    row_indices: Option<&[u64]>,
    file_idx: u32,
    spec: &TopKScanSpec,
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    extra_scratch_bytes: usize,
    tracked: &mut FusedReservation,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let slice = &values[offset..offset + seg.len];
    let heap_limit = spec.heap_limit();
    let primary_opts = spec.sort_options[0];
    let mut tile_start = 0_usize;
    let mut candidates = [0_u16; FL_CHUNK_SIZE];
    while tile_start < slice.len() {
        check_cancelled(cancel)?;
        let tile_end = (tile_start + FL_CHUNK_SIZE).min(slice.len());
        let worst_primary = (heap.len() >= heap_limit)
            .then(|| heap.peek().map(|w| &w.keys[0]))
            .flatten();
        let run_tile = || -> usize {
            let mut cand_len = 0_usize;
            for (local_r, &raw_v) in slice[tile_start..tile_end].iter().enumerate() {
                let r = tile_start + local_r;
                let row_val = nulls
                    .is_none_or(|nb| nb.is_valid(offset + r))
                    .then_some(raw_v);
                if let Some(worst_key) = worst_primary {
                    let ord = cmp_opt_against_sort_val(
                        row_val,
                        worst_key,
                        primary_opts,
                        PrimarySortInt::cmp_sort_val,
                    );
                    if ord == Ordering::Greater {
                        continue;
                    }
                }
                candidates[cand_len] = u16::try_from(local_r).unwrap_or(u16::MAX);
                cand_len += 1;
            }
            cand_len
        };
        #[cfg(test)]
        let cand_len = super::test_support::run_in_worker_hot_loop_scope(run_tile);
        #[cfg(not(test))]
        let cand_len = {
            let mut run_tile = run_tile;
            run_tile()
        };

        for &local_r_u16 in &candidates[..cand_len] {
            let r = tile_start + usize::from(local_r_u16);
            let row_val = nulls
                .is_none_or(|nb| nb.is_valid(offset + r))
                .then_some(slice[r]);
            consider_primary_row(
                row_val,
                r,
                file_idx,
                row_indices.map_or(r as u64, |ids| ids[r]),
                seg,
                spec,
                heap,
                heap_bytes,
                extra_scratch_bytes,
                tracked,
                resolver,
                ctx,
            )?;
        }
        tile_start = tile_end;
    }
    Ok(())
}

/// Dispatches an Arrow primitive primary column once per segment into a tight
/// register loop, returning `Ok(true)` if handled.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if tie-break reading, cancellation, or memory
/// reservation fails.
#[expect(
    clippy::too_many_arguments,
    reason = "segment slice dispatch forwards heap and reservation handles"
)]
fn try_ingest_arrow_primary_primitive(
    array: &dyn arrow::array::Array,
    dt: &DataType,
    offset: usize,
    seg: &DecodedSegment,
    row_indices: Option<&[u64]>,
    file_idx: u32,
    spec: &TopKScanSpec,
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    extra_scratch_bytes: usize,
    tracked: &mut FusedReservation,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<bool> {
    macro_rules! run_prim {
        ($arr_ty:ty) => {
            if let Some(a) = array.as_any().downcast_ref::<$arr_ty>() {
                ingest_primary_slice(
                    a.values().as_ref(),
                    a.nulls(),
                    offset,
                    seg,
                    row_indices,
                    file_idx,
                    spec,
                    heap,
                    heap_bytes,
                    extra_scratch_bytes,
                    tracked,
                    resolver,
                    ctx,
                    cancel,
                )?;
                return Ok(true);
            }
        };
    }

    match dt {
        DataType::Int8 => run_prim!(arrow::array::Int8Array),
        DataType::Int16 => run_prim!(arrow::array::Int16Array),
        DataType::Int32 => run_prim!(arrow::array::Int32Array),
        DataType::Int64 => run_prim!(arrow::array::Int64Array),
        DataType::Date32 => run_prim!(arrow::array::Date32Array),
        DataType::Date64 => run_prim!(arrow::array::Date64Array),
        DataType::Timestamp(TimeUnit::Second, _) => {
            run_prim!(arrow::array::TimestampSecondArray);
        }
        DataType::Timestamp(TimeUnit::Millisecond, _) => {
            run_prim!(arrow::array::TimestampMillisecondArray);
        }
        DataType::Timestamp(TimeUnit::Microsecond, _) => {
            run_prim!(arrow::array::TimestampMicrosecondArray);
        }
        DataType::Timestamp(TimeUnit::Nanosecond, _) => {
            run_prim!(arrow::array::TimestampNanosecondArray);
        }
        DataType::UInt8 => run_prim!(arrow::array::UInt8Array),
        DataType::UInt16 => run_prim!(arrow::array::UInt16Array),
        DataType::UInt32 => run_prim!(arrow::array::UInt32Array),
        DataType::UInt64 => run_prim!(arrow::array::UInt64Array),
        _ => {}
    }
    Ok(false)
}

/// General multi-column / primitive / string segment ingestion.
///
/// Prepares `PackedPrimitive` / `Primitive` integer/temporal primary sort
/// columns once per segment via [`PreparedPrimitive`] tiles so primary-key
/// comparisons run in registers without per-row scalar decoding. On
/// primary-key ties, compares secondary sort columns by borrowing via
/// [`tie_beats_worst`] BEFORE allocating owned candidate keys. Candidate key
/// buffers are admitted against `tracked` BEFORE allocation.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if reading or decoding a sort-key value fails,
/// on cancellation, or if memory reservation hits the pool limit.
#[expect(
    clippy::too_many_arguments,
    reason = "segment ingestion updates bounded heap and reservation together"
)]
fn ingest_general_segment(
    seg: &DecodedSegment,
    row_indices: Option<&[u64]>,
    file_idx: u32,
    spec: &TopKScanSpec,
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    row_idx_buf_bytes: usize,
    tracked: &mut FusedReservation,
    primary_tile_scratch: &mut TopKPrimaryScratch,
    prepared_tiles_metric: Option<&datafusion::physical_plan::metrics::Count>,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let heap_limit = spec.heap_limit();
    let primary_narrow = spec.sort_narrow_indices[0];
    let primary_dt = &spec.narrow_types[primary_narrow];
    let primary_opts = spec.sort_options[0];
    let extra_scratch_bytes = primary_tile_scratch
        .allocated_bytes()
        .saturating_add(row_idx_buf_bytes);

    // Fast path: prepare primitive / FastLanes-packed primary sort keys once per
    // segment (e.g. `EventTime` in Q23) via `PreparedPrimitive<T>` tiles instead
    // of per-row scalar decoding.
    let prepared_primary = match &seg.columns[primary_narrow] {
        VortexColumn::PackedPrimitive {
            array,
            validity,
            offset,
            len,
        } => Some((array.clone(), validity, *offset, *len)),
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            len,
        } => Some((array.clone().into_array(), validity, *offset, *len)),
        _ => None,
    };
    if let Some((array, validity, offset, len)) = prepared_primary {
        let consumed = match primary_tile_scratch {
            TopKPrimaryScratch::I8(ts) => try_ingest_prepared_primary::<i8>(
                &array,
                validity,
                offset,
                len,
                seg,
                row_indices,
                file_idx,
                spec,
                heap,
                heap_bytes,
                row_idx_buf_bytes,
                tracked,
                ts,
                prepared_tiles_metric,
                resolver,
                ctx,
                cancel,
            )?,
            TopKPrimaryScratch::I16(ts) => try_ingest_prepared_primary::<i16>(
                &array,
                validity,
                offset,
                len,
                seg,
                row_indices,
                file_idx,
                spec,
                heap,
                heap_bytes,
                row_idx_buf_bytes,
                tracked,
                ts,
                prepared_tiles_metric,
                resolver,
                ctx,
                cancel,
            )?,
            TopKPrimaryScratch::I32(ts) => try_ingest_prepared_primary::<i32>(
                &array,
                validity,
                offset,
                len,
                seg,
                row_indices,
                file_idx,
                spec,
                heap,
                heap_bytes,
                row_idx_buf_bytes,
                tracked,
                ts,
                prepared_tiles_metric,
                resolver,
                ctx,
                cancel,
            )?,
            TopKPrimaryScratch::I64(ts) => try_ingest_prepared_primary::<i64>(
                &array,
                validity,
                offset,
                len,
                seg,
                row_indices,
                file_idx,
                spec,
                heap,
                heap_bytes,
                row_idx_buf_bytes,
                tracked,
                ts,
                prepared_tiles_metric,
                resolver,
                ctx,
                cancel,
            )?,
            TopKPrimaryScratch::U8(ts) => try_ingest_prepared_primary::<u8>(
                &array,
                validity,
                offset,
                len,
                seg,
                row_indices,
                file_idx,
                spec,
                heap,
                heap_bytes,
                row_idx_buf_bytes,
                tracked,
                ts,
                prepared_tiles_metric,
                resolver,
                ctx,
                cancel,
            )?,
            TopKPrimaryScratch::U16(ts) => try_ingest_prepared_primary::<u16>(
                &array,
                validity,
                offset,
                len,
                seg,
                row_indices,
                file_idx,
                spec,
                heap,
                heap_bytes,
                row_idx_buf_bytes,
                tracked,
                ts,
                prepared_tiles_metric,
                resolver,
                ctx,
                cancel,
            )?,
            TopKPrimaryScratch::U32(ts) => try_ingest_prepared_primary::<u32>(
                &array,
                validity,
                offset,
                len,
                seg,
                row_indices,
                file_idx,
                spec,
                heap,
                heap_bytes,
                row_idx_buf_bytes,
                tracked,
                ts,
                prepared_tiles_metric,
                resolver,
                ctx,
                cancel,
            )?,
            TopKPrimaryScratch::U64(ts) => try_ingest_prepared_primary::<u64>(
                &array,
                validity,
                offset,
                len,
                seg,
                row_indices,
                file_idx,
                spec,
                heap,
                heap_bytes,
                row_idx_buf_bytes,
                tracked,
                ts,
                prepared_tiles_metric,
                resolver,
                ctx,
                cancel,
            )?,
            TopKPrimaryScratch::None => false,
        };
        if consumed {
            return Ok(());
        }
    }

    // Hoisted Arrow primitive fast path: downcast once per segment into a
    // contiguous `&[T]` slice instead of per-row `DataType` matching.
    if let VortexColumn::ArrowFallback { array, offset, .. } = &seg.columns[primary_narrow]
        && try_ingest_arrow_primary_primitive(
            array.as_ref(),
            primary_dt,
            *offset,
            seg,
            row_indices,
            file_idx,
            spec,
            heap,
            heap_bytes,
            extra_scratch_bytes,
            tracked,
            resolver,
            ctx,
            cancel,
        )?
    {
        return Ok(());
    }

    if try_ingest_dict_string_primary(
        seg,
        row_indices,
        file_idx,
        spec,
        heap,
        heap_bytes,
        extra_scratch_bytes,
        tracked,
        resolver,
        ctx,
        cancel,
    )? {
        return Ok(());
    }

    for r in 0..seg.len {
        let row_idx = row_indices.map_or(r as u64, |ids| ids[r]);
        if (r & CANCEL_POLL_ROW_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        if heap.len() >= heap_limit
            && let Some(worst) = heap.peek()
        {
            let ord = cmp_col_row_against_sort_val(
                &seg.columns[primary_narrow],
                primary_dt,
                r,
                &worst.keys[0],
                primary_opts,
                resolver,
                ctx,
            )?;
            if ord == Ordering::Greater {
                continue;
            }
            if ord == Ordering::Equal
                && !tie_beats_worst(seg, r, (file_idx, row_idx), spec, worst, resolver, ctx)?
            {
                continue;
            }
        }
        admit_candidate_row(
            seg,
            r,
            file_idx,
            row_idx,
            None,
            spec,
            heap,
            heap_bytes,
            extra_scratch_bytes,
            tracked,
            resolver,
            ctx,
        )?;
    }
    Ok(())
}
