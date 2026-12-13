/// Dictionary-encoded string/binary primary-key segment ingestion backed by
/// the worker's [`DictThresholdVerdictCache`].
///
/// Every dictionary code is compared against the full heap's worst primary key
/// at most once per bound generation, by borrowing the dictionary bytes (no
/// copy). Codes strictly worse than the bound are rejected for all later rows
/// in O(1) without touching the dictionary. Equal-primary rows are decided by
/// [`tie_beats_worst`] and never cached; `NULL` codes and `NULL` dictionary
/// values follow the same `SortOptions` rules as the scalar path. Only winning
/// rows read and copy bytes, via [`admit_candidate_row`]. The bound generation
/// advances whenever admitting a row changes the heap's worst primary key.
///
/// Returns `Ok(false)` without consuming any row when the primary column is not
/// a string/binary [`VortexColumn::Dict`], when the cache is unavailable, or
/// when the pool cannot admit the per-code verdict table; the caller then runs
/// the scalar path.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, dictionary decode failure,
/// tie-break read failure, or memory reservation failure while admitting a
/// winner.
#[expect(
    clippy::too_many_arguments,
    reason = "segment ingestion updates bounded heap and reservation together"
)]
fn try_ingest_dict_string_primary(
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
    let primary_narrow = spec.sort_narrow_indices[0];
    if !matches!(
        spec.narrow_types[primary_narrow],
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    ) {
        return Ok(false);
    }
    let VortexColumn::Dict {
        codes,
        codes_validity,
        values,
        compacted,
        offset,
        ..
    } = &seg.columns[primary_narrow]
    else {
        return Ok(false);
    };
    let (dict_src, remap) = match compacted {
        Some(comp) => (&comp.unique_values, Some(comp.remap.as_slice())),
        None => (values, None),
    };
    let dict_bytes = resolver.get_str_dict_shared(dict_src, ctx)?;
    if resolver.is_primary_dict_non_null_byte_sorted(&dict_bytes) {
        ingest_sorted_dict_string_rows(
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
            &dict_bytes,
            (codes, codes_validity, *offset),
            remap,
        )?;
        return Ok(true);
    }
    let Some(mut cache) = resolver.verdicts.take() else {
        return Ok(false);
    };
    let outcome = ingest_dict_string_rows(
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
        &mut cache,
        &dict_bytes,
        (codes, codes_validity, *offset),
        (dict_src, remap),
    );
    resolver.verdicts = Some(cache);
    outcome
}

/// Row loop for byte-sorted, non-null string/binary dictionaries using an O(1)
/// integer-code [`OrderedCodeCutoff`] recomputed via binary search only when
/// the full heap's primary bound moves — zero per-row byte comparisons and zero
/// verdict-table allocation.
///
/// # Errors
///
/// Same as [`try_ingest_dict_string_primary`], plus [`DataFusionError::Execution`]
/// on out-of-range dictionary codes.
#[expect(
    clippy::too_many_arguments,
    reason = "segment ingestion updates bounded heap and reservation together"
)]
fn ingest_sorted_dict_string_rows(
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
    dict_bytes: &RetiringProbeDict,
    code_col: (&DictCodes, &Mask, usize),
    remap: Option<&[u32]>,
) -> DataFusionResult<()> {
    let (codes, codes_validity, offset) = code_col;
    let dict_len = dict_bytes.validity.len();
    let heap_limit = spec.heap_limit();
    let primary_opts = spec.sort_options[0];
    let mut active_cutoff: Option<OrderedCodeCutoff> = (heap.len() >= heap_limit)
        .then(|| heap.peek())
        .flatten()
        .map(|w| dict_bytes.ordered_code_cutoff(&w.keys[0], primary_opts));

    for r in 0..seg.len {
        let row_idx = row_indices.map_or(r as u64, |ids| ids[r]);
        if (r & CANCEL_POLL_ROW_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        if heap.len() >= heap_limit
            && let Some(worst) = heap.peek()
        {
            let cutoff = *active_cutoff.get_or_insert_with(|| {
                dict_bytes.ordered_code_cutoff(&worst.keys[0], primary_opts)
            });
            let idx = offset + r;
            let dict_id = if codes_validity.value(idx) {
                let code = codes.read_at(idx, ctx)?;
                let id = match remap {
                    Some(map) => {
                        let cid = *map.get(code).ok_or_else(|| {
                            DataFusionError::Execution(format!(
                                "dictionary code {code} out of range for {}-entry compacted remap",
                                map.len()
                            ))
                        })?;
                        (cid != COMPACT_NULL_ID).then_some(cid as usize)
                    }
                    None => Some(code),
                };
                if let Some(id) = id
                    && id >= dict_len
                {
                    return Err(DataFusionError::Execution(format!(
                        "dictionary id {id} out of range for {dict_len}-entry dictionary"
                    )));
                }
                id
            } else {
                None
            };
            #[cfg(test)]
            let reads_before = dict_bytes.bytes_opt_calls();
            let ord = match dict_id {
                Some(id) => {
                    let ord = cutoff.classify(id);
                    if ord == Ordering::Greater {
                        #[cfg(test)]
                        {
                            resolver.sorted_cutoff_rejections += 1;
                            resolver.rejected_row_byte_reads +=
                                dict_bytes.bytes_opt_calls().saturating_sub(reads_before);
                        }
                        continue;
                    }
                    ord
                }
                None => {
                    cmp_opt_against_sort_val(None::<&[u8]>, &worst.keys[0], primary_opts, |_, _| {
                        Ordering::Equal
                    })
                }
            };
            if ord == Ordering::Greater {
                #[cfg(test)]
                {
                    resolver.rejected_row_byte_reads +=
                        dict_bytes.bytes_opt_calls().saturating_sub(reads_before);
                }
                continue;
            }
            if ord == Ordering::Equal
                && !tie_beats_worst(seg, r, (file_idx, row_idx), spec, worst, resolver, ctx)?
            {
                continue;
            }
        }
        let evicted = admit_candidate_row(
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
        if let Some(old_worst) = evicted
            && heap.peek().is_some_and(|w| w.keys[0] != old_worst.keys[0])
        {
            active_cutoff = heap
                .peek()
                .map(|w| dict_bytes.ordered_code_cutoff(&w.keys[0], primary_opts));
        }
    }
    Ok(())
}

/// Row loop of [`try_ingest_dict_string_primary`] over one segment, using
/// `cache` for per-code verdicts.
///
/// `code_col` is `(codes, codes_validity, offset)`; `dict` is the dictionary
/// values array plus the optional compacted raw-code remap.
///
/// # Errors
///
/// Same as [`try_ingest_dict_string_primary`], and additionally an
/// [`DataFusionError::Execution`] when a raw code is outside the compacted
/// remap or a resolved dictionary id is outside the dictionary (malformed input,
/// never treated as SQL `NULL`); returns `Ok(false)` only when the verdict table
/// cannot be admitted.
#[expect(
    clippy::too_many_arguments,
    reason = "segment ingestion updates bounded heap and reservation together"
)]
fn ingest_dict_string_rows(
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
    cache: &mut DictThresholdVerdictCache,
    dict_bytes: &RetiringProbeDict,
    code_col: (&DictCodes, &Mask, usize),
    dict: (&VortexArrayRef, Option<&[u32]>),
) -> DataFusionResult<bool> {
    let (codes, codes_validity, offset) = code_col;
    let (dict_src, remap) = dict;
    let Ok(entry) = cache.entry_index(dict_src) else {
        return Ok(false);
    };
    let dict_len = dict_src.len();
    let heap_limit = spec.heap_limit();
    let primary_opts = spec.sort_options[0];
    let compare_bytes = |opt: Option<&[u8]>, worst: &SortVal| {
        cmp_opt_against_sort_val(opt, worst, primary_opts, |x, o| match o {
            SortVal::Bytes(y) => x.cmp(y.as_slice()),
            _ => Ordering::Equal,
        })
    };

    for r in 0..seg.len {
        let row_idx = row_indices.map_or(r as u64, |ids| ids[r]);
        if (r & CANCEL_POLL_ROW_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        if heap.len() >= heap_limit
            && let Some(worst) = heap.peek()
        {
            let idx = offset + r;
            let dict_id = if codes_validity.value(idx) {
                let code = codes.read_at(idx, ctx)?;
                let id = match remap {
                    Some(map) => {
                        let cid = *map.get(code).ok_or_else(|| {
                            DataFusionError::Execution(format!(
                                "dictionary code {code} out of range for {}-entry compacted remap",
                                map.len()
                            ))
                        })?;
                        (cid != COMPACT_NULL_ID).then_some(cid as usize)
                    }
                    None => Some(code),
                };
                if let Some(id) = id
                    && id >= dict_len
                {
                    return Err(DataFusionError::Execution(format!(
                        "dictionary id {id} out of range for {dict_len}-entry dictionary"
                    )));
                }
                id
            } else {
                None
            };
            let ord = match dict_id {
                Some(id) => {
                    if cache.is_rejected(entry, id) {
                        cache.cache_rejections += 1;
                        continue;
                    }
                    let ord = compare_bytes(dict_bytes.bytes_opt(id), &worst.keys[0]);
                    if ord == Ordering::Greater {
                        cache.reject(entry, id);
                    }
                    ord
                }
                None => compare_bytes(None, &worst.keys[0]),
            };
            if ord == Ordering::Greater {
                continue;
            }
            if ord == Ordering::Equal
                && !tie_beats_worst(seg, r, (file_idx, row_idx), spec, worst, resolver, ctx)?
            {
                continue;
            }
        }
        let evicted = admit_candidate_row(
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
        if let Some(old_worst) = evicted
            && heap.peek().is_some_and(|w| w.keys[0] != old_worst.keys[0])
        {
            cache.bound_changed();
        }
    }
    Ok(true)
}

/// Compares an optional borrowed row value against a stored [`SortVal`] under
/// SQL `SortOptions` (`descending`, `nulls_first`).
#[inline]
fn cmp_opt_against_sort_val<T>(
    row_val: Option<T>,
    other: &SortVal,
    opts: SortOptions,
    cmp_non_null: impl FnOnce(T, &SortVal) -> Ordering,
) -> Ordering {
    match (row_val, other) {
        (None, SortVal::Null) => Ordering::Equal,
        (None, _) => {
            if opts.nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (Some(_), SortVal::Null) => {
            if opts.nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (Some(v), other) => {
            let raw = cmp_non_null(v, other);
            if opts.descending { raw.reverse() } else { raw }
        }
    }
}

/// Compares a single row value in `col` against `other` under `opts` without
/// allocating owned [`SortVal::Bytes`] buffers.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails or `dt` is unsupported.
#[inline]
fn cmp_col_row_against_sort_val(
    col: &VortexColumn,
    dt: &DataType,
    row: usize,
    other: &SortVal,
    opts: SortOptions,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Ordering> {
    match dt {
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::Date32
        | DataType::Date64
        | DataType::Timestamp(_, _) => {
            let val = resolver.read_i64(col, row, ctx)?;
            Ok(cmp_opt_against_sort_val(val, other, opts, |x, o| match o {
                SortVal::I64(y) => x.cmp(y),
                _ => Ordering::Equal,
            }))
        }
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
            let val = resolver.read_u64(col, row, ctx)?;
            Ok(cmp_opt_against_sort_val(val, other, opts, |x, o| match o {
                SortVal::U64(y) => x.cmp(y),
                _ => Ordering::Equal,
            }))
        }
        DataType::Float32 | DataType::Float64 => {
            let val = resolver.read_f64(col, row, ctx)?;
            Ok(cmp_opt_against_sort_val(val, other, opts, |x, o| match o {
                SortVal::F64(y) => x.total_cmp(y),
                _ => Ordering::Equal,
            }))
        }
        DataType::Boolean => {
            let val = match col {
                VortexColumn::ArrowFallback { array, offset, .. } => {
                    let idx = *offset + row;
                    if array.is_null(idx) {
                        None
                    } else {
                        let b = array
                            .as_any()
                            .downcast_ref::<arrow::array::BooleanArray>()
                            .ok_or_else(|| {
                                DataFusionError::Execution("expected BooleanArray".to_owned())
                            })?;
                        Some(b.value(idx))
                    }
                }
                VortexColumn::Constant { scalar, .. } => {
                    if scalar.is_null() {
                        None
                    } else {
                        scalar.as_bool_opt().and_then(|b| b.value())
                    }
                }
                _ => {
                    return Err(DataFusionError::Execution(
                        "unsupported Boolean column representation in VortexTopKScanExec"
                            .to_owned(),
                    ));
                }
            };
            Ok(cmp_opt_against_sort_val(val, other, opts, |x, o| match o {
                SortVal::Bool(y) => x.cmp(y),
                _ => Ordering::Equal,
            }))
        }
        DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView => resolver.with_str_bytes(col, row, ctx, |opt| {
            cmp_opt_against_sort_val(opt, other, opts, |x, o| match o {
                SortVal::Bytes(y) => x.cmp(y.as_slice()),
                _ => Ordering::Equal,
            })
        }),
        other => Err(DataFusionError::Execution(format!(
            "unsupported sort key data type in VortexTopKScanExec: {other:?}"
        ))),
    }
}

/// Pushes `candidate` into bounded max-heap `heap` (`len <= heap_limit`), updating `heap_bytes`.
///
/// Returns the worst entry evicted to make room, or `None` when the heap was
/// not full or `candidate` did not beat the worst entry.
#[inline]
fn push_bounded_heap(
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    candidate: HeapEntry,
    heap_limit: usize,
) -> Option<HeapEntry> {
    if heap.len() < heap_limit {
        *heap_bytes = heap_bytes.saturating_add(candidate.heap_bytes());
        heap.push(candidate);
        None
    } else if let Some(worst) = heap.peek()
        && candidate.cmp_order(worst) == Ordering::Less
    {
        let evicted = heap.pop().expect("non-empty heap");
        *heap_bytes = heap_bytes
            .saturating_sub(evicted.heap_bytes())
            .saturating_add(candidate.heap_bytes());
        heap.push(candidate);
        Some(evicted)
    } else {
        None
    }
}

/// Borrows contiguous `u64` physical row indices directly when `col` is an
/// all-valid `u64` primitive slice, or pre-admits and reuses worker-owned
/// `buf` / `valid_buf` otherwise.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if reading a row index fails, produces `NULL`,
/// or reserving buffer capacity exceeds the memory pool.
#[expect(
    clippy::too_many_arguments,
    reason = "row-index extraction reuses worker-owned scratch buffers under reservation"
)]
fn extract_row_indices<'a>(
    col: &'a VortexColumn,
    len: usize,
    buf: &'a mut Vec<u64>,
    valid_buf: &mut Vec<u8>,
    tracked: &mut FusedReservation,
    base_bytes: usize,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<(&'a [u64], usize)> {
    if let VortexColumn::Primitive {
        array,
        validity,
        offset,
        ..
    } = col
        && array.ptype() == vortex::dtype::PType::U64
        && matches!(validity, Mask::AllTrue(_))
    {
        let live_buf_bytes = buf
            .capacity()
            .saturating_mul(size_of::<u64>())
            .saturating_add(valid_buf.capacity());
        return Ok((
            &array.as_slice::<u64>()[*offset..*offset + len],
            live_buf_bytes,
        ));
    }

    let is_packed = matches!(col, VortexColumn::PackedPrimitive { .. });
    let need_valid_cap = if is_packed { len } else { 0 };
    let target_buf_cap = buf.capacity().max(len);
    let target_valid_cap = valid_buf.capacity().max(need_valid_cap);
    // For PackedPrimitive, `resolve_u64_segment` materializes a transient
    // `PrimitiveArray` (`len * size_of::<u64>()`) simultaneously with `buf`.
    let transient_decode_bytes = if is_packed {
        len.saturating_mul(size_of::<u64>())
    } else {
        0
    };
    let buf_bytes = target_buf_cap
        .saturating_mul(size_of::<u64>())
        .saturating_add(target_valid_cap);
    tracked.sync(
        base_bytes
            .saturating_add(buf_bytes)
            .saturating_add(transient_decode_bytes),
    )?;

    buf.clear();
    if buf.capacity() < len {
        buf.reserve_exact(len.saturating_sub(buf.len()));
    }
    if is_packed {
        valid_buf.clear();
        if valid_buf.capacity() < len {
            valid_buf.reserve_exact(len.saturating_sub(valid_buf.len()));
        }
        let has_nulls =
            resolve_u64_segment(col, len, &mut resolver.prim_cache, ctx, buf, valid_buf)?;
        if has_nulls {
            return Err(DataFusionError::Execution(
                "row_index() produced NULL".to_owned(),
            ));
        }
    } else {
        for r in 0..len {
            let v = resolver.read_u64(col, r, ctx)?.ok_or_else(|| {
                DataFusionError::Execution("row_index() produced NULL".to_owned())
            })?;
            buf.push(v);
        }
    }
    let live_buf_bytes = buf
        .capacity()
        .saturating_mul(size_of::<u64>())
        .saturating_add(valid_buf.capacity());
    if transient_decode_bytes > 0 {
        tracked.sync_exact(base_bytes.saturating_add(live_buf_bytes))?;
    }
    Ok((buf.as_slice(), live_buf_bytes))
}

/// Reads a single row value from `col` as a [`SortVal`], admitting any owned
/// byte-buffer allocation against `tracked` BEFORE allocating.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails, `dt` is
/// unsupported, or memory reservation hits the pool limit.
fn read_sort_val(
    col: &VortexColumn,
    dt: &DataType,
    row: usize,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
    tracked: &mut FusedReservation,
    base_bytes: usize,
) -> DataFusionResult<SortVal> {
    match dt {
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::Date32
        | DataType::Date64
        | DataType::Timestamp(_, _) => Ok(resolver
            .read_i64(col, row, ctx)?
            .map_or(SortVal::Null, SortVal::I64)),
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => Ok(resolver
            .read_u64(col, row, ctx)?
            .map_or(SortVal::Null, SortVal::U64)),
        DataType::Float32 | DataType::Float64 => Ok(resolver
            .read_f64(col, row, ctx)?
            .map_or(SortVal::Null, SortVal::F64)),
        DataType::Boolean => match col {
            VortexColumn::ArrowFallback { array, offset, .. } => {
                let idx = *offset + row;
                if array.is_null(idx) {
                    return Ok(SortVal::Null);
                }
                let b = array
                    .as_any()
                    .downcast_ref::<arrow::array::BooleanArray>()
                    .ok_or_else(|| {
                        DataFusionError::Execution("expected BooleanArray".to_owned())
                    })?;
                Ok(SortVal::Bool(b.value(idx)))
            }
            VortexColumn::Constant { scalar, .. } => {
                if scalar.is_null() {
                    Ok(SortVal::Null)
                } else {
                    Ok(scalar
                        .as_bool_opt()
                        .and_then(|b| b.value())
                        .map_or(SortVal::Null, SortVal::Bool))
                }
            }
            _ => Err(DataFusionError::Execution(
                "unsupported Boolean column representation in VortexTopKScanExec".to_owned(),
            )),
        },
        DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView => resolver.with_str_bytes(col, row, ctx, |opt| {
            let Some(bytes) = opt else {
                return Ok(SortVal::Null);
            };
            if !bytes.is_empty() {
                tracked.sync(base_bytes.saturating_add(bytes.len()))?;
            }
            Ok(SortVal::Bytes(bytes.to_vec()))
        })?,
        other => Err(DataFusionError::Execution(format!(
            "unsupported sort key data type in VortexTopKScanExec: {other:?}"
        ))),
    }
}

/// Emits the final sorted [`RecordBatch`] directly from Phase 1 winners when
/// `projected_cols ⊆ sort_cols` (skipping Phase 2 completely).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if UTF-8 validation or `RecordBatch` construction fails.
fn emit_direct_from_winners(
    winners: &[HeapEntry],
    direct_map: &[usize],
    output_schema: &SchemaRef,
) -> DataFusionResult<RecordBatch> {
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(output_schema.fields().len());
    for (col_idx, &sort_pos) in direct_map.iter().enumerate() {
        let dt = output_schema.field(col_idx).data_type();
        columns.push(build_array_from_sort_vals(winners, sort_pos, dt)?);
    }
    RecordBatch::try_new(Arc::clone(output_schema), columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
}

/// Builds one Arrow column array from `winners[..].keys[sort_pos]`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if a UTF-8 sort value is invalid or `dt` is unsupported.
fn build_array_from_sort_vals(
    winners: &[HeapEntry],
    sort_pos: usize,
    dt: &DataType,
) -> DataFusionResult<ArrayRef> {
    let n = winners.len();
    macro_rules! emit_i64 {
        ($builder:expr, $conv:expr) => {{
            let mut b = $builder;
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::I64(v) => b.append_value($conv(*v)),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    macro_rules! emit_u64 {
        ($builder:expr, $conv:expr) => {{
            let mut b = $builder;
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::U64(v) => b.append_value($conv(*v)),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    macro_rules! emit_utf8 {
        ($builder:expr) => {{
            let mut b = $builder;
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::Bytes(bytes) => {
                        let s = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 sort value: {e}"))
                        })?;
                        b.append_value(s);
                    }
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    macro_rules! emit_bin {
        ($builder:expr) => {{
            let mut b = $builder;
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::Bytes(bytes) => b.append_value(bytes),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    match dt {
        DataType::Int8 => emit_i64!(Int8Builder::with_capacity(n), |v| i8::try_from(v)
            .unwrap_or(0)),
        DataType::Int16 => emit_i64!(Int16Builder::with_capacity(n), |v| i16::try_from(v)
            .unwrap_or(0)),
        DataType::Int32 => emit_i64!(Int32Builder::with_capacity(n), |v| i32::try_from(v)
            .unwrap_or(0)),
        DataType::Int64 => emit_i64!(Int64Builder::with_capacity(n), |v| v),
        DataType::Date32 => emit_i64!(Date32Builder::with_capacity(n), |v| i32::try_from(v)
            .unwrap_or(0)),
        DataType::Date64 => emit_i64!(Date64Builder::with_capacity(n), |v| v),
        DataType::UInt8 => emit_u64!(UInt8Builder::with_capacity(n), |v| u8::try_from(v)
            .unwrap_or(0)),
        DataType::UInt16 => emit_u64!(UInt16Builder::with_capacity(n), |v| u16::try_from(v)
            .unwrap_or(0)),
        DataType::UInt32 => emit_u64!(UInt32Builder::with_capacity(n), |v| u32::try_from(v)
            .unwrap_or(0)),
        DataType::UInt64 => emit_u64!(UInt64Builder::with_capacity(n), |v| v),
        DataType::Float32 => {
            let mut b = Float32Builder::with_capacity(n);
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::F64(v) => b.append_option(num_traits::ToPrimitive::to_f32(v)),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Float64 => {
            let mut b = Float64Builder::with_capacity(n);
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::F64(v) => b.append_value(*v),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Boolean => {
            let mut b = BooleanBuilder::with_capacity(n);
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::Bool(v) => b.append_value(*v),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Timestamp(TimeUnit::Second, tz) => {
            emit_i64!(
                TimestampSecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
                |v| v
            )
        }
        DataType::Timestamp(TimeUnit::Millisecond, tz) => {
            emit_i64!(
                TimestampMillisecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
                |v| v
            )
        }
        DataType::Timestamp(TimeUnit::Microsecond, tz) => {
            emit_i64!(
                TimestampMicrosecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
                |v| v
            )
        }
        DataType::Timestamp(TimeUnit::Nanosecond, tz) => {
            emit_i64!(
                TimestampNanosecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
                |v| v
            )
        }
        DataType::Utf8 => {
            let data_bytes = exact_sort_varlen_bytes(winners, sort_pos);
            emit_utf8!(StringBuilder::with_capacity(n, data_bytes))
        }
        DataType::LargeUtf8 => {
            let data_bytes = exact_sort_varlen_bytes(winners, sort_pos);
            emit_utf8!(LargeStringBuilder::with_capacity(n, data_bytes))
        }
        DataType::Utf8View => {
            let ool_block =
                view_builder_ool_block_bytes(exact_sort_view_out_of_line_bytes(winners, sort_pos));
            let builder = if let Ok(bs) = u32::try_from(ool_block)
                && bs > 0
            {
                StringViewBuilder::with_capacity(n).with_fixed_block_size(bs)
            } else {
                StringViewBuilder::with_capacity(n)
            };
            emit_utf8!(builder)
        }
        DataType::Binary => {
            let data_bytes = exact_sort_varlen_bytes(winners, sort_pos);
            emit_bin!(BinaryBuilder::with_capacity(n, data_bytes))
        }
        DataType::LargeBinary => {
            let data_bytes = exact_sort_varlen_bytes(winners, sort_pos);
            emit_bin!(LargeBinaryBuilder::with_capacity(n, data_bytes))
        }
        DataType::BinaryView => {
            let ool_block =
                view_builder_ool_block_bytes(exact_sort_view_out_of_line_bytes(winners, sort_pos));
            let builder = if let Ok(bs) = u32::try_from(ool_block)
                && bs > 0
            {
                BinaryViewBuilder::with_capacity(n).with_fixed_block_size(bs)
            } else {
                BinaryViewBuilder::with_capacity(n)
            };
            emit_bin!(builder)
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported direct-emit sort data type: {other:?}"
        ))),
    }
}
