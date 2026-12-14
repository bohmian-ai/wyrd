/// Resolves one dictionary code at `idx` through optional compacted `remap`
/// and validates bounds against `dict_len`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if reading the code fails or if the
/// code/resolved id is out of bounds.
#[inline]
fn resolve_dict_code_id(
    codes: &DictCodes,
    codes_validity: &Mask,
    idx: usize,
    remap: Option<&[u32]>,
    dict_len: usize,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<usize>> {
    if !codes_validity.value(idx) {
        return Ok(None);
    }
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
    Ok(id)
}

impl Phase1SegmentIngestor<'_> {
    /// Dictionary-encoded string/binary primary-key segment ingestion backed by
    /// the worker's [`DictThresholdVerdictCache`] or O(1) sorted-code cutoff.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on cancellation, dictionary decode failure,
    /// tie-break read failure, or memory reservation failure while admitting a
    /// winner.
    fn try_ingest_dict_string_primary(&mut self, rows: SegmentRows<'_>) -> DataFusionResult<bool> {
        let primary_narrow = self.spec.sort_narrow_indices[0];
        if !matches!(
            self.spec.narrow_types[primary_narrow],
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
        } = &rows.seg.columns[primary_narrow]
        else {
            return Ok(false);
        };
        let (dict_src, remap) = match compacted {
            Some(comp) => (&comp.unique_values, Some(comp.remap.as_slice())),
            None => (values, None),
        };
        let dict_bytes = self.resolver.get_str_dict_shared(dict_src, self.ctx)?;
        if self
            .resolver
            .is_primary_dict_non_null_byte_sorted(&dict_bytes)
        {
            self.ingest_sorted_dict_string_rows(
                rows,
                &dict_bytes,
                (codes, codes_validity, *offset),
                remap,
            )?;
            return Ok(true);
        }
        let Some(mut cache) = self.resolver.verdicts.take() else {
            return Ok(false);
        };
        let outcome = self.ingest_dict_string_rows(
            rows,
            &mut cache,
            &dict_bytes,
            (codes, codes_validity, *offset),
            (dict_src, remap),
        );
        self.resolver.verdicts = Some(cache);
        outcome
    }

    /// Row loop for byte-sorted, non-null string/binary dictionaries using an
    /// O(1) integer-code [`OrderedCodeCutoff`] recomputed via binary search
    /// only when the full heap's primary bound moves.
    ///
    /// # Errors
    ///
    /// Same as [`Self::try_ingest_dict_string_primary`], plus
    /// [`DataFusionError::Execution`] on out-of-range dictionary codes.
    fn ingest_sorted_dict_string_rows(
        &mut self,
        rows: SegmentRows<'_>,
        dict_bytes: &RetiringProbeDict,
        code_col: (&DictCodes, &Mask, usize),
        remap: Option<&[u32]>,
    ) -> DataFusionResult<()> {
        let (codes, codes_validity, offset) = code_col;
        let dict_len = dict_bytes.validity.len();
        let heap_limit = self.spec.heap_limit();
        let primary_opts = self.spec.sort_options[0];
        let mut active_cutoff: Option<OrderedCodeCutoff> = (self.heap.len() >= heap_limit)
            .then(|| self.heap.peek())
            .flatten()
            .map(|w| dict_bytes.ordered_code_cutoff(&w.keys[0], primary_opts));

        for r in 0..rows.seg.len {
            let row_idx = rows.row_idx(r);
            if (r & CANCEL_POLL_ROW_MASK) == 0 {
                check_cancelled(self.cancel)?;
            }
            if self.heap.len() >= heap_limit
                && let Some(worst) = self.heap.peek()
            {
                let cutoff = *active_cutoff.get_or_insert_with(|| {
                    dict_bytes.ordered_code_cutoff(&worst.keys[0], primary_opts)
                });
                let dict_id = resolve_dict_code_id(
                    codes,
                    codes_validity,
                    offset + r,
                    remap,
                    dict_len,
                    self.ctx,
                )?;
                #[cfg(test)]
                let reads_before = dict_bytes.bytes_opt_calls();
                let ord = match dict_id {
                    Some(id) => {
                        let ord = cutoff.classify(id);
                        if ord == Ordering::Greater {
                            #[cfg(test)]
                            {
                                self.resolver.sorted_cutoff_rejections += 1;
                                self.resolver.rejected_row_byte_reads +=
                                    dict_bytes.bytes_opt_calls().saturating_sub(reads_before);
                            }
                            continue;
                        }
                        ord
                    }
                    None => cmp_opt_against_sort_val(
                        None::<&[u8]>,
                        &worst.keys[0],
                        primary_opts,
                        |_, _| Ordering::Equal,
                    ),
                };
                if ord == Ordering::Greater {
                    #[cfg(test)]
                    {
                        self.resolver.rejected_row_byte_reads +=
                            dict_bytes.bytes_opt_calls().saturating_sub(reads_before);
                    }
                    continue;
                }
                if ord == Ordering::Equal
                    && !tie_beats_worst(
                        rows.seg,
                        r,
                        (rows.file_idx, row_idx),
                        self.spec,
                        worst,
                        self.resolver,
                        self.ctx,
                    )?
                {
                    continue;
                }
            }
            let evicted = self.admit_candidate_row(rows, r, row_idx, None)?;
            if let Some(old_worst) = evicted
                && self
                    .heap
                    .peek()
                    .is_some_and(|w| w.keys[0] != old_worst.keys[0])
            {
                active_cutoff = self
                    .heap
                    .peek()
                    .map(|w| dict_bytes.ordered_code_cutoff(&w.keys[0], primary_opts));
            }
        }
        Ok(())
    }

    /// Row loop of [`Self::try_ingest_dict_string_primary`] over one segment,
    /// using `cache` for per-code verdicts.
    ///
    /// # Errors
    ///
    /// Same as [`Self::try_ingest_dict_string_primary`], plus
    /// [`DataFusionError::Execution`] on out-of-range codes; returns
    /// `Ok(false)` only when the verdict table cannot be admitted.
    fn ingest_dict_string_rows(
        &mut self,
        rows: SegmentRows<'_>,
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
        let heap_limit = self.spec.heap_limit();
        let primary_opts = self.spec.sort_options[0];
        let compare_bytes = |opt: Option<&[u8]>, worst: &SortVal| {
            cmp_opt_against_sort_val(opt, worst, primary_opts, |x, o| match o {
                SortVal::Bytes(y) => x.cmp(y.as_slice()),
                _ => Ordering::Equal,
            })
        };

        for r in 0..rows.seg.len {
            let row_idx = rows.row_idx(r);
            if (r & CANCEL_POLL_ROW_MASK) == 0 {
                check_cancelled(self.cancel)?;
            }
            if self.heap.len() >= heap_limit
                && let Some(worst) = self.heap.peek()
            {
                let dict_id = resolve_dict_code_id(
                    codes,
                    codes_validity,
                    offset + r,
                    remap,
                    dict_len,
                    self.ctx,
                )?;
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
                    && !tie_beats_worst(
                        rows.seg,
                        r,
                        (rows.file_idx, row_idx),
                        self.spec,
                        worst,
                        self.resolver,
                        self.ctx,
                    )?
                {
                    continue;
                }
            }
            let evicted = self.admit_candidate_row(rows, r, row_idx, None)?;
            if let Some(old_worst) = evicted
                && self
                    .heap
                    .peek()
                    .is_some_and(|w| w.keys[0] != old_worst.keys[0])
            {
                cache.bound_changed();
            }
        }
        Ok(true)
    }

    /// Borrows contiguous `u64` physical row indices directly when `col` is an
    /// all-valid `u64` primitive slice, or pre-admits and reuses worker-owned
    /// `buf` / `valid_buf` otherwise.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if reading a row index fails, produces
    /// `NULL`, or reserving buffer capacity exceeds the memory pool.
    fn extract_row_indices<'a>(
        &mut self,
        col: &'a VortexColumn,
        len: usize,
        buf: &'a mut Vec<u64>,
        valid_buf: &mut Vec<u8>,
        base_bytes: usize,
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
        let transient_decode_bytes = if is_packed {
            len.saturating_mul(size_of::<u64>())
        } else {
            0
        };
        let buf_bytes = target_buf_cap
            .saturating_mul(size_of::<u64>())
            .saturating_add(target_valid_cap);
        self.tracked.sync(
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
            let has_nulls = resolve_u64_segment(
                col,
                len,
                &mut self.resolver.prim_cache,
                self.ctx,
                buf,
                valid_buf,
            )?;
            if has_nulls {
                return Err(DataFusionError::Execution(
                    "row_index() produced NULL".to_owned(),
                ));
            }
        } else {
            for r in 0..len {
                let v = self.resolver.read_u64(col, r, self.ctx)?.ok_or_else(|| {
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
            self.tracked
                .sync_exact(base_bytes.saturating_add(live_buf_bytes))?;
        }
        Ok((buf.as_slice(), live_buf_bytes))
    }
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

/// Builds a signed integer / temporal Arrow primitive array from `SortVal::I64`.
fn build_i64_sort_array<T>(
    winners: &[HeapEntry],
    sort_pos: usize,
    mut builder: arrow::array::PrimitiveBuilder<T>,
    conv: impl Fn(i64) -> T::Native,
) -> ArrayRef
where
    T: arrow::array::ArrowPrimitiveType,
{
    for w in winners {
        match &w.keys[sort_pos] {
            SortVal::I64(v) => builder.append_value(conv(*v)),
            _ => builder.append_null(),
        }
    }
    Arc::new(builder.finish())
}

/// Builds an unsigned integer Arrow primitive array from `SortVal::U64`.
fn build_u64_sort_array<T>(
    winners: &[HeapEntry],
    sort_pos: usize,
    mut builder: arrow::array::PrimitiveBuilder<T>,
    conv: impl Fn(u64) -> T::Native,
) -> ArrayRef
where
    T: arrow::array::ArrowPrimitiveType,
{
    for w in winners {
        match &w.keys[sort_pos] {
            SortVal::U64(v) => builder.append_value(conv(*v)),
            _ => builder.append_null(),
        }
    }
    Arc::new(builder.finish())
}

/// Builds a float or boolean Arrow array from `winners[..].keys[sort_pos]`.
fn build_float_or_bool_sort_array(
    winners: &[HeapEntry],
    sort_pos: usize,
    dt: &DataType,
) -> Option<ArrayRef> {
    let n = winners.len();
    match dt {
        DataType::Float32 => {
            let mut b = Float32Builder::with_capacity(n);
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::F64(v) => b.append_option(num_traits::ToPrimitive::to_f32(v)),
                    _ => b.append_null(),
                }
            }
            Some(Arc::new(b.finish()))
        }
        DataType::Float64 => {
            let mut b = Float64Builder::with_capacity(n);
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::F64(v) => b.append_value(*v),
                    _ => b.append_null(),
                }
            }
            Some(Arc::new(b.finish()))
        }
        DataType::Boolean => {
            let mut b = BooleanBuilder::with_capacity(n);
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::Bool(v) => b.append_value(*v),
                    _ => b.append_null(),
                }
            }
            Some(Arc::new(b.finish()))
        }
        _ => None,
    }
}

/// Appends validated optional UTF-8 sort values into a string builder via `append_opt`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if a stored sort value is not valid UTF-8.
fn populate_utf8_sort_values(
    winners: &[HeapEntry],
    sort_pos: usize,
    mut append_opt: impl FnMut(Option<&str>),
) -> DataFusionResult<()> {
    for w in winners {
        match &w.keys[sort_pos] {
            SortVal::Bytes(bytes) => {
                let s = std::str::from_utf8(bytes).map_err(|e| {
                    DataFusionError::Execution(format!("invalid UTF-8 sort value: {e}"))
                })?;
                append_opt(Some(s));
            }
            _ => append_opt(None),
        }
    }
    Ok(())
}

/// Appends optional binary sort values via `append_opt`.
fn populate_binary_sort_values(
    winners: &[HeapEntry],
    sort_pos: usize,
    mut append_opt: impl FnMut(Option<&[u8]>),
) {
    for w in winners {
        match &w.keys[sort_pos] {
            SortVal::Bytes(bytes) => append_opt(Some(bytes)),
            _ => append_opt(None),
        }
    }
}

/// Builds a string or binary Arrow column array from `winners[..].keys[sort_pos]`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if UTF-8 validation fails or `dt` is unsupported.
fn build_varlen_array_from_sort_vals(
    winners: &[HeapEntry],
    sort_pos: usize,
    dt: &DataType,
) -> DataFusionResult<ArrayRef> {
    let n = winners.len();
    match dt {
        DataType::Utf8 => {
            let mut b = StringBuilder::with_capacity(n, exact_sort_varlen_bytes(winners, sort_pos));
            populate_utf8_sort_values(winners, sort_pos, |opt| b.append_option(opt))?;
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeUtf8 => {
            let mut b =
                LargeStringBuilder::with_capacity(n, exact_sort_varlen_bytes(winners, sort_pos));
            populate_utf8_sort_values(winners, sort_pos, |opt| b.append_option(opt))?;
            Ok(Arc::new(b.finish()))
        }
        DataType::Utf8View => {
            let ool_block =
                view_builder_ool_block_bytes(exact_sort_view_out_of_line_bytes(winners, sort_pos));
            let mut b = match u32::try_from(ool_block) {
                Ok(bs) if bs > 0 => StringViewBuilder::with_capacity(n).with_fixed_block_size(bs),
                _ => StringViewBuilder::with_capacity(n),
            };
            populate_utf8_sort_values(winners, sort_pos, |opt| b.append_option(opt))?;
            Ok(Arc::new(b.finish()))
        }
        DataType::Binary => {
            let mut b = BinaryBuilder::with_capacity(n, exact_sort_varlen_bytes(winners, sort_pos));
            populate_binary_sort_values(winners, sort_pos, |opt| b.append_option(opt));
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeBinary => {
            let mut b =
                LargeBinaryBuilder::with_capacity(n, exact_sort_varlen_bytes(winners, sort_pos));
            populate_binary_sort_values(winners, sort_pos, |opt| b.append_option(opt));
            Ok(Arc::new(b.finish()))
        }
        DataType::BinaryView => {
            let ool_block =
                view_builder_ool_block_bytes(exact_sort_view_out_of_line_bytes(winners, sort_pos));
            let mut b = match u32::try_from(ool_block) {
                Ok(bs) if bs > 0 => BinaryViewBuilder::with_capacity(n).with_fixed_block_size(bs),
                _ => BinaryViewBuilder::with_capacity(n),
            };
            populate_binary_sort_values(winners, sort_pos, |opt| b.append_option(opt));
            Ok(Arc::new(b.finish()))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported direct-emit sort data type: {other:?}"
        ))),
    }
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
    if let Some(arr) = build_float_or_bool_sort_array(winners, sort_pos, dt) {
        return Ok(arr);
    }
    let n = winners.len();
    let arr = match dt {
        DataType::Int8 => {
            build_i64_sort_array(winners, sort_pos, Int8Builder::with_capacity(n), |v| {
                i8::try_from(v).unwrap_or(0)
            })
        }
        DataType::Int16 => {
            build_i64_sort_array(winners, sort_pos, Int16Builder::with_capacity(n), |v| {
                i16::try_from(v).unwrap_or(0)
            })
        }
        DataType::Int32 => {
            build_i64_sort_array(winners, sort_pos, Int32Builder::with_capacity(n), |v| {
                i32::try_from(v).unwrap_or(0)
            })
        }
        DataType::Int64 => {
            build_i64_sort_array(winners, sort_pos, Int64Builder::with_capacity(n), |v| v)
        }
        DataType::Date32 => {
            build_i64_sort_array(winners, sort_pos, Date32Builder::with_capacity(n), |v| {
                i32::try_from(v).unwrap_or(0)
            })
        }
        DataType::Date64 => {
            build_i64_sort_array(winners, sort_pos, Date64Builder::with_capacity(n), |v| v)
        }
        DataType::UInt8 => {
            build_u64_sort_array(winners, sort_pos, UInt8Builder::with_capacity(n), |v| {
                u8::try_from(v).unwrap_or(0)
            })
        }
        DataType::UInt16 => {
            build_u64_sort_array(winners, sort_pos, UInt16Builder::with_capacity(n), |v| {
                u16::try_from(v).unwrap_or(0)
            })
        }
        DataType::UInt32 => {
            build_u64_sort_array(winners, sort_pos, UInt32Builder::with_capacity(n), |v| {
                u32::try_from(v).unwrap_or(0)
            })
        }
        DataType::UInt64 => {
            build_u64_sort_array(winners, sort_pos, UInt64Builder::with_capacity(n), |v| v)
        }
        DataType::Timestamp(TimeUnit::Second, tz) => build_i64_sort_array(
            winners,
            sort_pos,
            TimestampSecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
            |v| v,
        ),
        DataType::Timestamp(TimeUnit::Millisecond, tz) => build_i64_sort_array(
            winners,
            sort_pos,
            TimestampMillisecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
            |v| v,
        ),
        DataType::Timestamp(TimeUnit::Microsecond, tz) => build_i64_sort_array(
            winners,
            sort_pos,
            TimestampMicrosecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
            |v| v,
        ),
        DataType::Timestamp(TimeUnit::Nanosecond, tz) => build_i64_sort_array(
            winners,
            sort_pos,
            TimestampNanosecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
            |v| v,
        ),
        _ => return build_varlen_array_from_sort_vals(winners, sort_pos, dt),
    };
    Ok(arr)
}
