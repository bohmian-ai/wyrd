/// Unwraps the required Arrow input array for a non-`COUNT(*)` rider.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] if `array` is `None`.
#[inline]
fn require_rider_array<'a>(
    array: Option<&'a dyn Array>,
    label: &str,
) -> DataFusionResult<&'a dyn Array> {
    array.ok_or_else(|| DataFusionError::Internal(format!("{label} rider missing input array")))
}

/// Updates a `MIN`/`MAX` [`RiderState`] accumulator from an Arrow array at `row`.
///
/// # Errors
///
/// Returns [`DataFusionError`] if the input array is missing, mismatched, or
/// has an unsupported column type.
fn update_minmax_rider_from_arrow(
    state: &mut RiderState,
    kind: &RiderKind,
    array: Option<&dyn Array>,
    row: usize,
) -> DataFusionResult<()> {
    match (kind, state) {
        (RiderKind::Min { .. }, RiderState::MinI64 { value, has_value }) => {
            let arr = require_rider_array(array, "MIN(i64)")?;
            if let Some(v) = extract_rider_i64(arr, row)? {
                if !*has_value || v < *value {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (RiderKind::Min { .. }, RiderState::MinU64 { value, has_value }) => {
            let arr = require_rider_array(array, "MIN(u64)")?;
            if let Some(v) = extract_rider_u64(arr, row)? {
                if !*has_value || v < *value {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (RiderKind::Min { .. }, RiderState::MinF64 { value, has_value }) => {
            let arr = require_rider_array(array, "MIN(f64)")?;
            if let Some(v) = extract_rider_f64(arr, row)? {
                if !*has_value || v.total_cmp(value) == Ordering::Less {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (RiderKind::Max { .. }, RiderState::MaxI64 { value, has_value }) => {
            let arr = require_rider_array(array, "MAX(i64)")?;
            if let Some(v) = extract_rider_i64(arr, row)? {
                if !*has_value || v > *value {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (RiderKind::Max { .. }, RiderState::MaxU64 { value, has_value }) => {
            let arr = require_rider_array(array, "MAX(u64)")?;
            if let Some(v) = extract_rider_u64(arr, row)? {
                if !*has_value || v > *value {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (RiderKind::Max { .. }, RiderState::MaxF64 { value, has_value }) => {
            let arr = require_rider_array(array, "MAX(f64)")?;
            if let Some(v) = extract_rider_f64(arr, row)? {
                if !*has_value || v.total_cmp(value) == Ordering::Greater {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (kind, other) => {
            return Err(DataFusionError::Internal(format!(
                "mismatched two-pass rider kind {kind:?} and state {other:?}"
            )));
        }
    }
    Ok(())
}

/// Updates one [`RiderState`] accumulator from an Arrow rider column at `row`,
/// preserving exact SQL `NULL`, overflow, and `total_cmp` semantics.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] if a non-`COUNT(*)` rider is missing
/// its input array or mismatches `kind`, or [`DataFusionError::Execution`] on
/// unsupported column types.
fn update_rider_state_from_arrow(
    state: &mut RiderState,
    kind: &RiderKind,
    array: Option<&dyn Array>,
    row: usize,
    row_valid: bool,
) -> DataFusionResult<()> {
    match (kind, state) {
        (RiderKind::CountStar, RiderState::Count(dst)) => {
            *dst = dst.wrapping_add(1);
            Ok(())
        }
        (_, _) if !row_valid => Ok(()),
        (RiderKind::Count { .. }, RiderState::Count(dst)) => {
            let arr = require_rider_array(array, "COUNT(col)")?;
            if rider_array_is_valid(arr, row)? {
                *dst = dst.wrapping_add(1);
            }
            Ok(())
        }
        (RiderKind::Sum { .. }, RiderState::SumI64 { sum, has_value }) => {
            let arr = require_rider_array(array, "SUM(i64)")?;
            if let Some(v) = extract_rider_i64(arr, row)? {
                *sum = sum.wrapping_add(v);
                *has_value = true;
            }
            Ok(())
        }
        (RiderKind::Sum { .. }, RiderState::SumU64 { sum, has_value }) => {
            let arr = require_rider_array(array, "SUM(u64)")?;
            if let Some(v) = extract_rider_u64(arr, row)? {
                *sum = sum.wrapping_add(v);
                *has_value = true;
            }
            Ok(())
        }
        (RiderKind::Sum { .. }, RiderState::SumF64 { sum, has_value }) => {
            let arr = require_rider_array(array, "SUM(f64)")?;
            if let Some(v) = extract_rider_f64(arr, row)? {
                *sum += v;
                *has_value = true;
            }
            Ok(())
        }
        (RiderKind::Avg { .. }, RiderState::Avg { sum, count }) => {
            let arr = require_rider_array(array, "AVG(col)")?;
            if let Some(v) = extract_rider_f64(arr, row)? {
                *sum += v;
                *count = count.saturating_add(1);
            }
            Ok(())
        }
        (RiderKind::Min { .. } | RiderKind::Max { .. }, state) => {
            update_minmax_rider_from_arrow(state, kind, array, row)
        }
        (kind, other) => Err(DataFusionError::Internal(format!(
            "mismatched two-pass rider kind {kind:?} and state {other:?}"
        ))),
    }
}

/// Emits the final sorted and sliced Top-K [`RecordBatch`] from a single
/// [`WinningRows`] partition for ONLY `indices`, reusing built `ArrayRef`s for
/// duplicate output projections and sizing every Arrow builder explicitly.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if array encoding or batch construction fails.
fn emit_winning_rows_batch(
    spec: &FusedTwoPassTopKSpec,
    winners: &WinningRows,
    indices: &[usize],
) -> DataFusionResult<RecordBatch> {
    let refs: Vec<(usize, usize)> = indices.iter().map(|&i| (0, i)).collect();
    emit_multi_partition_winners_batch(spec, std::slice::from_ref(winners), &refs)
}

/// Emits the final sorted and sliced Top-K [`RecordBatch`] from
/// `parts` indexed by `(part_idx, row_idx)` pairs in `refs`, reusing built
/// [`ArrayRef`]s for duplicate output projections and sizing every Arrow
/// builder explicitly from `refs.len()` and winning payload byte length.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if array encoding or batch construction fails.
fn emit_multi_partition_winners_batch(
    spec: &FusedTwoPassTopKSpec,
    parts: &[WinningRows],
    refs: &[(usize, usize)],
) -> DataFusionResult<RecordBatch> {
    let mut built_groups: Vec<Option<ArrayRef>> = vec![None; spec.group_scan_cols.len()];
    let mut built_count: Option<ArrayRef> = None;
    let mut built_riders: Vec<Option<ArrayRef>> = vec![None; spec.riders.len()];
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(spec.output_col_map.len());
    for (out_idx, mapping) in spec.output_col_map.iter().enumerate() {
        let out_dt = spec.output_schema.field(out_idx).data_type();
        let col: ArrayRef = match *mapping {
            TwoPassOutputCol::CountStar => {
                if let Some(ref cached) = built_count {
                    Arc::clone(cached)
                } else {
                    let mut vals = Vec::with_capacity(refs.len());
                    for &(p_idx, row_idx) in refs {
                        vals.push(i64::try_from(parts[p_idx].counts[row_idx]).unwrap_or(i64::MAX));
                    }
                    let arr: ArrayRef = Arc::new(Int64Array::from(vals));
                    built_count = Some(Arc::clone(&arr));
                    arr
                }
            }
            TwoPassOutputCol::GroupCol(pos) => {
                if let Some(ref cached) = built_groups[pos] {
                    Arc::clone(cached)
                } else {
                    let arr = emit_compact_key_column(out_dt, parts, pos, refs)?;
                    built_groups[pos] = Some(Arc::clone(&arr));
                    arr
                }
            }
            TwoPassOutputCol::Rider(r_idx) => {
                if let Some(ref cached) = built_riders[r_idx] {
                    Arc::clone(cached)
                } else {
                    let arr =
                        emit_rider_column(&spec.riders[r_idx].kind, out_dt, parts, r_idx, refs)?;
                    built_riders[r_idx] = Some(Arc::clone(&arr));
                    arr
                }
            }
        };
        columns.push(col);
    }
    RecordBatch::try_new(Arc::clone(&spec.output_schema), columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
}

/// Emits one finalized ordinary scalar rider column across `parts` at
/// `rider_idx` for `refs` matching `out_dt`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on rider state/type mismatch or
/// narrowing overflow.
fn emit_rider_column(
    kind: &RiderKind,
    out_dt: &DataType,
    parts: &[WinningRows],
    rider_idx: usize,
    refs: &[(usize, usize)],
) -> DataFusionResult<ArrayRef> {
    let n = refs.len();
    let rider_at = |p_idx: usize, row_idx: usize| -> &RiderState {
        let part = &parts[p_idx];
        &part.riders[row_idx * part.num_riders + rider_idx]
    };
    match kind {
        RiderKind::CountStar | RiderKind::Count { .. } => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                match rider_at(p_idx, row_idx) {
                    RiderState::Count(c) => vals.push(*c),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched two-pass count rider state: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(Int64Array::from(vals)))
        }
        RiderKind::Sum { output_type, .. } => match output_type {
            DataType::UInt64 => {
                let mut vals: Vec<Option<u64>> = Vec::with_capacity(n);
                for &(p_idx, row_idx) in refs {
                    match rider_at(p_idx, row_idx) {
                        RiderState::SumU64 { sum, has_value } => {
                            vals.push(has_value.then_some(*sum));
                        }
                        other => {
                            return Err(DataFusionError::Internal(format!(
                                "mismatched two-pass SumU64 rider state: {other:?}"
                            )));
                        }
                    }
                }
                Ok(Arc::new(UInt64Array::from(vals)))
            }
            DataType::Float64 => {
                let mut vals: Vec<Option<f64>> = Vec::with_capacity(n);
                for &(p_idx, row_idx) in refs {
                    match rider_at(p_idx, row_idx) {
                        RiderState::SumF64 { sum, has_value } => {
                            vals.push(has_value.then_some(*sum));
                        }
                        other => {
                            return Err(DataFusionError::Internal(format!(
                                "mismatched two-pass SumF64 rider state: {other:?}"
                            )));
                        }
                    }
                }
                Ok(Arc::new(Float64Array::from(vals)))
            }
            _ => {
                let mut vals: Vec<Option<i64>> = Vec::with_capacity(n);
                for &(p_idx, row_idx) in refs {
                    match rider_at(p_idx, row_idx) {
                        RiderState::SumI64 { sum, has_value } => {
                            vals.push(has_value.then_some(*sum));
                        }
                        other => {
                            return Err(DataFusionError::Internal(format!(
                                "mismatched two-pass SumI64 rider state: {other:?}"
                            )));
                        }
                    }
                }
                Ok(Arc::new(Int64Array::from(vals)))
            }
        },
        RiderKind::Avg { .. } => {
            let mut vals: Vec<Option<f64>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                match rider_at(p_idx, row_idx) {
                    RiderState::Avg { sum, count } => {
                        vals.push((*count > 0).then(|| *sum / (*count as f64)));
                    }
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched two-pass Avg rider state: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(Float64Array::from(vals)))
        }
        RiderKind::Min { .. } | RiderKind::Max { .. } => {
            emit_rider_minmax_column(out_dt, parts, rider_idx, refs)
        }
    }
}

/// Builds a typed Arrow timestamp array for `vals` with `unit` and optional
/// timezone `tz`.
fn emit_timestamp_array(vals: Vec<Option<i64>>, unit: TimeUnit, tz: Option<&Arc<str>>) -> ArrayRef {
    match unit {
        TimeUnit::Second => {
            Arc::new(TimestampSecondArray::from(vals).with_timezone_opt(tz.cloned()))
        }
        TimeUnit::Millisecond => {
            Arc::new(TimestampMillisecondArray::from(vals).with_timezone_opt(tz.cloned()))
        }
        TimeUnit::Microsecond => {
            Arc::new(TimestampMicrosecondArray::from(vals).with_timezone_opt(tz.cloned()))
        }
        TimeUnit::Nanosecond => {
            Arc::new(TimestampNanosecondArray::from(vals).with_timezone_opt(tz.cloned()))
        }
    }
}

/// Collects signed `MIN`/`MAX` rider values for `refs`, narrowing to `T`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on rider state mismatch or overflow.
fn collect_rider_minmax_i64<T: TryFrom<i64>>(
    dt: &DataType,
    parts: &[WinningRows],
    rider_idx: usize,
    refs: &[(usize, usize)],
    overflow_label: &str,
) -> DataFusionResult<Vec<Option<T>>> {
    let mut vals = Vec::with_capacity(refs.len());
    for &(p_idx, row_idx) in refs {
        let part = &parts[p_idx];
        let opt = match &part.riders[row_idx * part.num_riders + rider_idx] {
            RiderState::MinI64 { value, has_value } | RiderState::MaxI64 { value, has_value } => {
                has_value.then_some(*value)
            }
            other => {
                return Err(DataFusionError::Internal(format!(
                    "mismatched two-pass i64 minmax rider state for {dt:?}: {other:?}"
                )));
            }
        };
        vals.push(
            opt.map(|v| {
                T::try_from(v).map_err(|_| {
                    DataFusionError::Internal(format!("{overflow_label} minmax overflow"))
                })
            })
            .transpose()?,
        );
    }
    Ok(vals)
}

/// Collects unsigned `MIN`/`MAX` rider values for `refs`, narrowing to `T`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on rider state mismatch or overflow.
fn collect_rider_minmax_u64<T: TryFrom<u64>>(
    dt: &DataType,
    parts: &[WinningRows],
    rider_idx: usize,
    refs: &[(usize, usize)],
    overflow_label: &str,
) -> DataFusionResult<Vec<Option<T>>> {
    let mut vals = Vec::with_capacity(refs.len());
    for &(p_idx, row_idx) in refs {
        let part = &parts[p_idx];
        let opt = match &part.riders[row_idx * part.num_riders + rider_idx] {
            RiderState::MinU64 { value, has_value } | RiderState::MaxU64 { value, has_value } => {
                has_value.then_some(*value)
            }
            other => {
                return Err(DataFusionError::Internal(format!(
                    "mismatched two-pass u64 minmax rider state for {dt:?}: {other:?}"
                )));
            }
        };
        vals.push(
            opt.map(|v| {
                T::try_from(v).map_err(|_| {
                    DataFusionError::Internal(format!("{overflow_label} minmax overflow"))
                })
            })
            .transpose()?,
        );
    }
    Ok(vals)
}

/// Emits one finalized numeric/temporal `MIN`/`MAX` rider column across
/// `parts` at `rider_idx` for `refs` matching `dt`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on rider state/type mismatch or
/// narrowing overflow, or [`DataFusionError::Execution`] on unsupported types.
fn emit_rider_minmax_column(
    dt: &DataType,
    parts: &[WinningRows],
    rider_idx: usize,
    refs: &[(usize, usize)],
) -> DataFusionResult<ArrayRef> {
    match dt {
        DataType::Int8 => Ok(Arc::new(Int8Array::from(collect_rider_minmax_i64::<i8>(
            dt, parts, rider_idx, refs, "i8",
        )?))),
        DataType::Int16 => Ok(Arc::new(Int16Array::from(collect_rider_minmax_i64::<i16>(
            dt, parts, rider_idx, refs, "i16",
        )?))),
        DataType::Int32 => Ok(Arc::new(Int32Array::from(collect_rider_minmax_i64::<i32>(
            dt, parts, rider_idx, refs, "i32",
        )?))),
        DataType::Int64 => Ok(Arc::new(Int64Array::from(collect_rider_minmax_i64::<i64>(
            dt, parts, rider_idx, refs, "i64",
        )?))),
        DataType::Date32 => Ok(Arc::new(Date32Array::from(
            collect_rider_minmax_i64::<i32>(dt, parts, rider_idx, refs, "Date32")?,
        ))),
        DataType::Date64 => Ok(Arc::new(Date64Array::from(
            collect_rider_minmax_i64::<i64>(dt, parts, rider_idx, refs, "Date64")?,
        ))),
        DataType::Timestamp(unit, tz) => Ok(emit_timestamp_array(
            collect_rider_minmax_i64::<i64>(dt, parts, rider_idx, refs, "Timestamp")?,
            *unit,
            tz.as_ref(),
        )),
        DataType::UInt8 => Ok(Arc::new(UInt8Array::from(collect_rider_minmax_u64::<u8>(
            dt, parts, rider_idx, refs, "u8",
        )?))),
        DataType::UInt16 => Ok(Arc::new(UInt16Array::from(
            collect_rider_minmax_u64::<u16>(dt, parts, rider_idx, refs, "u16")?,
        ))),
        DataType::UInt32 => Ok(Arc::new(UInt32Array::from(
            collect_rider_minmax_u64::<u32>(dt, parts, rider_idx, refs, "u32")?,
        ))),
        DataType::UInt64 => Ok(Arc::new(UInt64Array::from(
            collect_rider_minmax_u64::<u64>(dt, parts, rider_idx, refs, "u64")?,
        ))),
        DataType::Float64 => {
            let mut vals = Vec::with_capacity(refs.len());
            for &(p_idx, row_idx) in refs {
                let part = &parts[p_idx];
                match &part.riders[row_idx * part.num_riders + rider_idx] {
                    RiderState::MinF64 { value, has_value }
                    | RiderState::MaxF64 { value, has_value } => {
                        vals.push(has_value.then_some(*value));
                    }
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched two-pass f64 minmax rider state for {dt:?}: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(Float64Array::from(vals)))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported emitted two-pass minmax rider type: {other:?}"
        ))),
    }
}

/// Computes exact total byte length and out-of-line (`> 12 B`) byte length of
/// all non-null byte values for group column `col_pos` across `refs` so Arrow
/// string/binary and view builders can be sized explicitly matching pre-admission.
fn winning_bytes_lengths(
    parts: &[WinningRows],
    col_pos: usize,
    refs: &[(usize, usize)],
) -> (usize, usize) {
    let mut total = 0usize;
    let mut out_of_line = 0usize;
    let mut inline_buf = [0u8; INLINE_STR_MAX];
    for &(p_idx, row_idx) in refs {
        if let CompactKeyCol::Bytes(v) = &parts[p_idx].cols[col_pos]
            && let Some(k) = v[row_idx]
        {
            let len = k
                .as_bytes(&parts[p_idx].arena, &parts[p_idx].dicts, &mut inline_buf)
                .len();
            total = total.saturating_add(len);
            if len > INLINE_STR_MAX {
                out_of_line = out_of_line.saturating_add(len);
            }
        }
    }
    (total, out_of_line)
}

/// Iterates over UTF-8 strings for `CompactKeyCol::Bytes` at `col_pos` across
/// `refs`, invoking `on_val` with `Option<&str>`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on column family mismatch or invalid
/// UTF-8.
fn for_each_compact_utf8(
    parts: &[WinningRows],
    col_pos: usize,
    refs: &[(usize, usize)],
    type_label: &str,
    mut on_val: impl FnMut(Option<&str>),
) -> DataFusionResult<()> {
    let mut inline_buf = [0u8; INLINE_STR_MAX];
    for &(p_idx, row_idx) in refs {
        let CompactKeyCol::Bytes(v) = &parts[p_idx].cols[col_pos] else {
            return Err(DataFusionError::Internal(format!(
                "unexpected column family for {type_label}"
            )));
        };
        match v[row_idx] {
            None => on_val(None),
            Some(k) => {
                let bytes = k.as_bytes(&parts[p_idx].arena, &parts[p_idx].dicts, &mut inline_buf);
                let text = std::str::from_utf8(bytes).map_err(|e| {
                    DataFusionError::Internal(format!("invalid UTF-8 group key: {e}"))
                })?;
                on_val(Some(text));
            }
        }
    }
    Ok(())
}

/// Iterates over raw byte slices for `CompactKeyCol::Bytes` at `col_pos` across
/// `refs`, invoking `on_val` with `Option<&[u8]>`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on column family mismatch.
fn for_each_compact_bytes(
    parts: &[WinningRows],
    col_pos: usize,
    refs: &[(usize, usize)],
    type_label: &str,
    mut on_val: impl FnMut(Option<&[u8]>),
) -> DataFusionResult<()> {
    let mut inline_buf = [0u8; INLINE_STR_MAX];
    for &(p_idx, row_idx) in refs {
        let CompactKeyCol::Bytes(v) = &parts[p_idx].cols[col_pos] else {
            return Err(DataFusionError::Internal(format!(
                "unexpected column family for {type_label}"
            )));
        };
        match v[row_idx] {
            None => on_val(None),
            Some(k) => on_val(Some(k.as_bytes(
                &parts[p_idx].arena,
                &parts[p_idx].dicts,
                &mut inline_buf,
            ))),
        }
    }
    Ok(())
}

/// Emits a string or binary [`CompactKeyCol`] column into an explicitly sized
/// Arrow array matching `dt`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on family mismatch, invalid UTF-8, or
/// unsupported byte type.
fn emit_compact_bytes_key_column(
    dt: &DataType,
    parts: &[WinningRows],
    col_pos: usize,
    refs: &[(usize, usize)],
) -> DataFusionResult<ArrayRef> {
    let n = refs.len();
    match dt {
        DataType::Utf8 => {
            let (total_bytes, _) = winning_bytes_lengths(parts, col_pos, refs);
            let mut b = StringBuilder::with_capacity(n, total_bytes);
            for_each_compact_utf8(parts, col_pos, refs, "Utf8", |v| b.append_option(v))?;
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeUtf8 => {
            let (total_bytes, _) = winning_bytes_lengths(parts, col_pos, refs);
            let mut b = LargeStringBuilder::with_capacity(n, total_bytes);
            for_each_compact_utf8(parts, col_pos, refs, "LargeUtf8", |v| b.append_option(v))?;
            Ok(Arc::new(b.finish()))
        }
        DataType::Utf8View => {
            let (_, out_of_line) = winning_bytes_lengths(parts, col_pos, refs);
            let mut b = match view_builder_fixed_block_size(out_of_line) {
                Some(bs) => StringViewBuilder::with_capacity(n).with_fixed_block_size(bs),
                None => StringViewBuilder::with_capacity(n),
            };
            for_each_compact_utf8(parts, col_pos, refs, "Utf8View", |v| b.append_option(v))?;
            Ok(Arc::new(b.finish()))
        }
        DataType::Binary => {
            let (total_bytes, _) = winning_bytes_lengths(parts, col_pos, refs);
            let mut b = BinaryBuilder::with_capacity(n, total_bytes);
            for_each_compact_bytes(parts, col_pos, refs, "Binary", |v| b.append_option(v))?;
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeBinary => {
            let (total_bytes, _) = winning_bytes_lengths(parts, col_pos, refs);
            let mut b = LargeBinaryBuilder::with_capacity(n, total_bytes);
            for_each_compact_bytes(parts, col_pos, refs, "LargeBinary", |v| b.append_option(v))?;
            Ok(Arc::new(b.finish()))
        }
        DataType::BinaryView => {
            let (_, out_of_line) = winning_bytes_lengths(parts, col_pos, refs);
            let mut b = match view_builder_fixed_block_size(out_of_line) {
                Some(bs) => BinaryViewBuilder::with_capacity(n).with_fixed_block_size(bs),
                None => BinaryViewBuilder::with_capacity(n),
            };
            for_each_compact_bytes(parts, col_pos, refs, "BinaryView", |v| b.append_option(v))?;
            Ok(Arc::new(b.finish()))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported emitted two-pass key type: {other:?}"
        ))),
    }
}

/// Collects signed integer values from `CompactKeyCol::Int64` across `refs`,
/// narrowing each value to `T`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on column family mismatch or overflow.
fn collect_compact_signed<T: TryFrom<i64>>(
    parts: &[WinningRows],
    col_pos: usize,
    refs: &[(usize, usize)],
    type_label: &str,
    overflow_label: &str,
) -> DataFusionResult<Vec<Option<T>>> {
    let mut vals = Vec::with_capacity(refs.len());
    for &(p_idx, row_idx) in refs {
        let CompactKeyCol::Int64(v) = &parts[p_idx].cols[col_pos] else {
            return Err(DataFusionError::Internal(format!(
                "unexpected column family for {type_label}"
            )));
        };
        vals.push(
            v[row_idx]
                .map(|x| {
                    T::try_from(x).map_err(|_| {
                        DataFusionError::Internal(format!("{overflow_label} overflow"))
                    })
                })
                .transpose()?,
        );
    }
    Ok(vals)
}

/// Collects unsigned integer values from `CompactKeyCol::UInt64` across `refs`,
/// narrowing each value to `T`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on column family mismatch or overflow.
fn collect_compact_unsigned<T: TryFrom<u64>>(
    parts: &[WinningRows],
    col_pos: usize,
    refs: &[(usize, usize)],
    type_label: &str,
    overflow_label: &str,
) -> DataFusionResult<Vec<Option<T>>> {
    let mut vals = Vec::with_capacity(refs.len());
    for &(p_idx, row_idx) in refs {
        let CompactKeyCol::UInt64(v) = &parts[p_idx].cols[col_pos] else {
            return Err(DataFusionError::Internal(format!(
                "unexpected column family for {type_label}"
            )));
        };
        vals.push(
            v[row_idx]
                .map(|x| {
                    T::try_from(x).map_err(|_| {
                        DataFusionError::Internal(format!("{overflow_label} overflow"))
                    })
                })
                .transpose()?,
        );
    }
    Ok(vals)
}

/// Encodes one [`CompactKeyCol`] across `parts` at `col_pos` for `refs` into an
/// explicitly sized Arrow array of `dt`, materializing zero-copy dictionary
/// representatives only for the final Top-K winners.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on invalid UTF-8 bytes, integer overflow, or
/// unsupported output types.
fn emit_compact_key_column(
    dt: &DataType,
    parts: &[WinningRows],
    col_pos: usize,
    refs: &[(usize, usize)],
) -> DataFusionResult<ArrayRef> {
    match dt {
        DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView => emit_compact_bytes_key_column(dt, parts, col_pos, refs),
        DataType::Boolean => {
            let mut b = BooleanBuilder::with_capacity(refs.len());
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Bool(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Boolean".to_owned(),
                    ));
                };
                b.append_option(v[row_idx]);
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Int8 => Ok(Arc::new(Int8Array::from(collect_compact_signed::<i8>(
            parts, col_pos, refs, "Int8", "i8",
        )?))),
        DataType::Int16 => Ok(Arc::new(Int16Array::from(collect_compact_signed::<i16>(
            parts, col_pos, refs, "Int16", "i16",
        )?))),
        DataType::Int32 => Ok(Arc::new(Int32Array::from(collect_compact_signed::<i32>(
            parts, col_pos, refs, "Int32", "i32",
        )?))),
        DataType::Int64 => Ok(Arc::new(Int64Array::from(collect_compact_signed::<i64>(
            parts, col_pos, refs, "Int64", "i64",
        )?))),
        DataType::Date32 => Ok(Arc::new(Date32Array::from(collect_compact_signed::<i32>(
            parts, col_pos, refs, "Date32", "Date32",
        )?))),
        DataType::Date64 => Ok(Arc::new(Date64Array::from(collect_compact_signed::<i64>(
            parts, col_pos, refs, "Date64", "Date64",
        )?))),
        DataType::Timestamp(unit, tz) => Ok(emit_timestamp_array(
            collect_compact_signed::<i64>(parts, col_pos, refs, "Timestamp", "Timestamp")?,
            *unit,
            tz.as_ref(),
        )),
        DataType::UInt8 => Ok(Arc::new(UInt8Array::from(collect_compact_unsigned::<u8>(
            parts, col_pos, refs, "UInt8", "u8",
        )?))),
        DataType::UInt16 => Ok(Arc::new(UInt16Array::from(
            collect_compact_unsigned::<u16>(parts, col_pos, refs, "UInt16", "u16")?,
        ))),
        DataType::UInt32 => Ok(Arc::new(UInt32Array::from(
            collect_compact_unsigned::<u32>(parts, col_pos, refs, "UInt32", "u32")?,
        ))),
        DataType::UInt64 => Ok(Arc::new(UInt64Array::from(
            collect_compact_unsigned::<u64>(parts, col_pos, refs, "UInt64", "u64")?,
        ))),
        other => Err(DataFusionError::Execution(format!(
            "unsupported emitted two-pass key type: {other:?}"
        ))),
    }
}

/// Extracts one [`CompositeKeyVal`] from `array` at `row`, unwrapping
/// dictionary encoding when present (shared with sibling fused operators).
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on unsupported Arrow data types or
/// invalid dictionary indices.
pub(super) fn extract_composite_key_val(
    array: &dyn Array,
    row: usize,
) -> DataFusionResult<CompositeKeyVal> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(CompositeKeyVal::Null);
        };
        return extract_composite_key_val(values, idx);
    }
    if array.is_null(row) {
        return Ok(CompositeKeyVal::Null);
    }
    match array.data_type() {
        DataType::Utf8 => {
            let a = downcast_arr::<StringArray>(array)?;
            Ok(CompositeKeyVal::Str(a.value(row).to_owned()))
        }
        DataType::LargeUtf8 => {
            let a = downcast_arr::<LargeStringArray>(array)?;
            Ok(CompositeKeyVal::Str(a.value(row).to_owned()))
        }
        DataType::Utf8View => {
            let a = downcast_arr::<StringViewArray>(array)?;
            Ok(CompositeKeyVal::Str(a.value(row).to_owned()))
        }
        DataType::Binary => {
            let a = downcast_arr::<BinaryArray>(array)?;
            Ok(CompositeKeyVal::Bytes(a.value(row).to_vec()))
        }
        DataType::LargeBinary => {
            let a = downcast_arr::<LargeBinaryArray>(array)?;
            Ok(CompositeKeyVal::Bytes(a.value(row).to_vec()))
        }
        DataType::BinaryView => {
            let a = downcast_arr::<BinaryViewArray>(array)?;
            Ok(CompositeKeyVal::Bytes(a.value(row).to_vec()))
        }
        DataType::Boolean => {
            let a = downcast_arr::<BooleanArray>(array)?;
            Ok(CompositeKeyVal::Bool(a.value(row)))
        }
        DataType::Int8 => Ok(CompositeKeyVal::Int64(i64::from(
            downcast_arr::<Int8Array>(array)?.value(row),
        ))),
        DataType::Int16 => Ok(CompositeKeyVal::Int64(i64::from(
            downcast_arr::<Int16Array>(array)?.value(row),
        ))),
        DataType::Int32 => Ok(CompositeKeyVal::Int64(i64::from(
            downcast_arr::<Int32Array>(array)?.value(row),
        ))),
        DataType::Int64 => Ok(CompositeKeyVal::Int64(
            downcast_arr::<Int64Array>(array)?.value(row),
        )),
        DataType::Date32 => Ok(CompositeKeyVal::Int64(i64::from(
            downcast_arr::<Date32Array>(array)?.value(row),
        ))),
        DataType::Date64 => Ok(CompositeKeyVal::Int64(
            downcast_arr::<Date64Array>(array)?.value(row),
        )),
        DataType::Timestamp(unit, _) => {
            let v = match unit {
                TimeUnit::Second => downcast_arr::<TimestampSecondArray>(array)?.value(row),
                TimeUnit::Millisecond => {
                    downcast_arr::<TimestampMillisecondArray>(array)?.value(row)
                }
                TimeUnit::Microsecond => {
                    downcast_arr::<TimestampMicrosecondArray>(array)?.value(row)
                }
                TimeUnit::Nanosecond => downcast_arr::<TimestampNanosecondArray>(array)?.value(row),
            };
            Ok(CompositeKeyVal::Int64(v))
        }
        DataType::UInt8 => Ok(CompositeKeyVal::UInt64(u64::from(
            downcast_arr::<UInt8Array>(array)?.value(row),
        ))),
        DataType::UInt16 => Ok(CompositeKeyVal::UInt64(u64::from(
            downcast_arr::<UInt16Array>(array)?.value(row),
        ))),
        DataType::UInt32 => Ok(CompositeKeyVal::UInt64(u64::from(
            downcast_arr::<UInt32Array>(array)?.value(row),
        ))),
        DataType::UInt64 => Ok(CompositeKeyVal::UInt64(
            downcast_arr::<UInt64Array>(array)?.value(row),
        )),
        other => Err(DataFusionError::Execution(format!(
            "unsupported two-pass composite key type: {other:?}"
        ))),
    }
}

/// Downcasts `array` to concrete type `T`, returning an internal error on mismatch.
fn downcast_arr<T: 'static>(array: &dyn Array) -> DataFusionResult<&T> {
    array.as_any().downcast_ref::<T>().ok_or_else(|| {
        DataFusionError::Internal(format!(
            "Arrow array downcast mismatch for {:?}",
            array.data_type()
        ))
    })
}

/// Iterates over UTF-8 string values at `pos` in `winners`, invoking `on_val`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on mismatched [`CompositeKeyVal`] variant.
fn for_each_composite_str<'a>(
    winners: &'a [(Vec<CompositeKeyVal>, i64)],
    pos: usize,
    type_label: &str,
    mut on_val: impl FnMut(Option<&'a str>),
) -> DataFusionResult<()> {
    for (k, _) in winners {
        match &k[pos] {
            CompositeKeyVal::Str(s) => on_val(Some(s.as_str())),
            CompositeKeyVal::Null => on_val(None),
            other => {
                return Err(DataFusionError::Internal(format!(
                    "mismatched {type_label} value: {other:?}"
                )));
            }
        }
    }
    Ok(())
}

/// Iterates over binary values at `pos` in `winners`, invoking `on_val`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on mismatched [`CompositeKeyVal`] variant.
fn for_each_composite_bytes<'a>(
    winners: &'a [(Vec<CompositeKeyVal>, i64)],
    pos: usize,
    type_label: &str,
    mut on_val: impl FnMut(Option<&'a [u8]>),
) -> DataFusionResult<()> {
    for (k, _) in winners {
        match &k[pos] {
            CompositeKeyVal::Bytes(v) => on_val(Some(v.as_slice())),
            CompositeKeyVal::Null => on_val(None),
            other => {
                return Err(DataFusionError::Internal(format!(
                    "mismatched {type_label} value: {other:?}"
                )));
            }
        }
    }
    Ok(())
}

/// Emits a string or binary [`CompositeKeyVal`] column from `winners` at `pos`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on mismatched value variant or unsupported type.
fn emit_composite_varlen_key_column(
    dt: &DataType,
    winners: &[(Vec<CompositeKeyVal>, i64)],
    pos: usize,
) -> DataFusionResult<ArrayRef> {
    match dt {
        DataType::Utf8 => {
            let mut b = StringBuilder::new();
            for_each_composite_str(winners, pos, "Utf8", |v| b.append_option(v))?;
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeUtf8 => {
            let mut b = LargeStringBuilder::new();
            for_each_composite_str(winners, pos, "LargeUtf8", |v| b.append_option(v))?;
            Ok(Arc::new(b.finish()))
        }
        DataType::Utf8View => {
            let mut b = StringViewBuilder::new();
            for_each_composite_str(winners, pos, "Utf8View", |v| b.append_option(v))?;
            Ok(Arc::new(b.finish()))
        }
        DataType::Binary => {
            let mut b = BinaryBuilder::new();
            for_each_composite_bytes(winners, pos, "Binary", |v| b.append_option(v))?;
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeBinary => {
            let mut b = LargeBinaryBuilder::new();
            for_each_composite_bytes(winners, pos, "LargeBinary", |v| b.append_option(v))?;
            Ok(Arc::new(b.finish()))
        }
        DataType::BinaryView => {
            let mut b = BinaryViewBuilder::new();
            for_each_composite_bytes(winners, pos, "BinaryView", |v| b.append_option(v))?;
            Ok(Arc::new(b.finish()))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported emitted two-pass key type: {other:?}"
        ))),
    }
}

/// Collects signed integer values from `winners` at `pos`, narrowing to `T`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on mismatched value variant or overflow.
fn collect_composite_signed<T: TryFrom<i64>>(
    winners: &[(Vec<CompositeKeyVal>, i64)],
    pos: usize,
    type_label: &str,
    overflow_label: &str,
) -> DataFusionResult<Vec<Option<T>>> {
    winners
        .iter()
        .map(|(k, _)| match k[pos] {
            CompositeKeyVal::Int64(v) => {
                Ok(Some(T::try_from(v).map_err(|_| {
                    DataFusionError::Internal(format!("{overflow_label} overflow"))
                })?))
            }
            CompositeKeyVal::Null => Ok(None),
            ref other => Err(DataFusionError::Internal(format!(
                "mismatched {type_label} value: {other:?}"
            ))),
        })
        .collect()
}

/// Collects unsigned integer values from `winners` at `pos`, narrowing to `T`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on mismatched value variant or overflow.
fn collect_composite_unsigned<T: TryFrom<u64>>(
    winners: &[(Vec<CompositeKeyVal>, i64)],
    pos: usize,
    type_label: &str,
    overflow_label: &str,
) -> DataFusionResult<Vec<Option<T>>> {
    winners
        .iter()
        .map(|(k, _)| match k[pos] {
            CompositeKeyVal::UInt64(v) => {
                Ok(Some(T::try_from(v).map_err(|_| {
                    DataFusionError::Internal(format!("{overflow_label} overflow"))
                })?))
            }
            CompositeKeyVal::Null => Ok(None),
            ref other => Err(DataFusionError::Internal(format!(
                "mismatched {type_label} value: {other:?}"
            ))),
        })
        .collect()
}

/// Encodes group key column `pos` from `winners` into an Arrow array of `dt`
/// (shared with sibling fused operators).
///
/// # Errors
///
/// Returns a [`DataFusionError`] on mismatched value types or integer overflow.
pub(super) fn emit_key_column(
    dt: &DataType,
    winners: &[(Vec<CompositeKeyVal>, i64)],
    pos: usize,
) -> DataFusionResult<ArrayRef> {
    match dt {
        DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView => emit_composite_varlen_key_column(dt, winners, pos),
        DataType::Boolean => {
            let mut b = BooleanBuilder::new();
            for (k, _) in winners {
                match &k[pos] {
                    CompositeKeyVal::Bool(v) => b.append_value(*v),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched Boolean value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Int8 => Ok(Arc::new(Int8Array::from(collect_composite_signed::<i8>(
            winners, pos, "Int8", "i8",
        )?))),
        DataType::Int16 => Ok(Arc::new(Int16Array::from(collect_composite_signed::<i16>(
            winners, pos, "Int16", "i16",
        )?))),
        DataType::Int32 => Ok(Arc::new(Int32Array::from(collect_composite_signed::<i32>(
            winners, pos, "Int32", "i32",
        )?))),
        DataType::Int64 => Ok(Arc::new(Int64Array::from(collect_composite_signed::<i64>(
            winners, pos, "Int64", "i64",
        )?))),
        DataType::Date32 => Ok(Arc::new(Date32Array::from(
            collect_composite_signed::<i32>(winners, pos, "Date32", "Date32")?,
        ))),
        DataType::Date64 => Ok(Arc::new(Date64Array::from(
            collect_composite_signed::<i64>(winners, pos, "Date64", "Date64")?,
        ))),
        DataType::Timestamp(unit, tz) => Ok(emit_timestamp_array(
            collect_composite_signed::<i64>(winners, pos, "Timestamp", "Timestamp")?,
            *unit,
            tz.as_ref(),
        )),
        DataType::UInt8 => Ok(Arc::new(UInt8Array::from(
            collect_composite_unsigned::<u8>(winners, pos, "UInt8", "u8")?,
        ))),
        DataType::UInt16 => Ok(Arc::new(UInt16Array::from(collect_composite_unsigned::<
            u16,
        >(
            winners, pos, "UInt16", "u16",
        )?))),
        DataType::UInt32 => Ok(Arc::new(UInt32Array::from(collect_composite_unsigned::<
            u32,
        >(
            winners, pos, "UInt32", "u32",
        )?))),
        DataType::UInt64 => Ok(Arc::new(UInt64Array::from(collect_composite_unsigned::<
            u64,
        >(
            winners, pos, "UInt64", "u64",
        )?))),
        other => Err(DataFusionError::Execution(format!(
            "unsupported emitted two-pass key type: {other:?}"
        ))),
    }
}
