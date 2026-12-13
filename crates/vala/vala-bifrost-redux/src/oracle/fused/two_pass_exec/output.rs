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
            return Ok(());
        }
        (_, _) if !row_valid => return Ok(()),
        (RiderKind::Count { .. }, RiderState::Count(dst)) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("COUNT(col) rider missing input array".to_owned())
            })?;
            if rider_array_is_valid(arr, row)? {
                *dst = dst.wrapping_add(1);
            }
        }
        (RiderKind::Sum { .. }, RiderState::SumI64 { sum, has_value }) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("SUM(i64) rider missing input array".to_owned())
            })?;
            if let Some(v) = extract_rider_i64(arr, row)? {
                *sum = sum.wrapping_add(v);
                *has_value = true;
            }
        }
        (RiderKind::Sum { .. }, RiderState::SumU64 { sum, has_value }) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("SUM(u64) rider missing input array".to_owned())
            })?;
            if let Some(v) = extract_rider_u64(arr, row)? {
                *sum = sum.wrapping_add(v);
                *has_value = true;
            }
        }
        (RiderKind::Sum { .. }, RiderState::SumF64 { sum, has_value }) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("SUM(f64) rider missing input array".to_owned())
            })?;
            if let Some(v) = extract_rider_f64(arr, row)? {
                *sum += v;
                *has_value = true;
            }
        }
        (RiderKind::Avg { .. }, RiderState::Avg { sum, count }) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("AVG(col) rider missing input array".to_owned())
            })?;
            if let Some(v) = extract_rider_f64(arr, row)? {
                *sum += v;
                *count = count.saturating_add(1);
            }
        }
        (RiderKind::Min { .. }, RiderState::MinI64 { value, has_value }) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("MIN(i64) rider missing input array".to_owned())
            })?;
            if let Some(v) = extract_rider_i64(arr, row)? {
                if !*has_value || v < *value {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (RiderKind::Min { .. }, RiderState::MinU64 { value, has_value }) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("MIN(u64) rider missing input array".to_owned())
            })?;
            if let Some(v) = extract_rider_u64(arr, row)? {
                if !*has_value || v < *value {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (RiderKind::Min { .. }, RiderState::MinF64 { value, has_value }) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("MIN(f64) rider missing input array".to_owned())
            })?;
            if let Some(v) = extract_rider_f64(arr, row)? {
                if !*has_value || v.total_cmp(value) == Ordering::Less {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (RiderKind::Max { .. }, RiderState::MaxI64 { value, has_value }) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("MAX(i64) rider missing input array".to_owned())
            })?;
            if let Some(v) = extract_rider_i64(arr, row)? {
                if !*has_value || v > *value {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (RiderKind::Max { .. }, RiderState::MaxU64 { value, has_value }) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("MAX(u64) rider missing input array".to_owned())
            })?;
            if let Some(v) = extract_rider_u64(arr, row)? {
                if !*has_value || v > *value {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (RiderKind::Max { .. }, RiderState::MaxF64 { value, has_value }) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("MAX(f64) rider missing input array".to_owned())
            })?;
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
    let n = refs.len();
    let rider_at = |p_idx: usize, row_idx: usize| -> &RiderState {
        let part = &parts[p_idx];
        &part.riders[row_idx * part.num_riders + rider_idx]
    };
    let i64_opt = |p_idx: usize, row_idx: usize| -> DataFusionResult<Option<i64>> {
        match rider_at(p_idx, row_idx) {
            RiderState::MinI64 { value, has_value } | RiderState::MaxI64 { value, has_value } => {
                Ok(has_value.then_some(*value))
            }
            other => Err(DataFusionError::Internal(format!(
                "mismatched two-pass i64 minmax rider state for {dt:?}: {other:?}"
            ))),
        }
    };
    let u64_opt = |p_idx: usize, row_idx: usize| -> DataFusionResult<Option<u64>> {
        match rider_at(p_idx, row_idx) {
            RiderState::MinU64 { value, has_value } | RiderState::MaxU64 { value, has_value } => {
                Ok(has_value.then_some(*value))
            }
            other => Err(DataFusionError::Internal(format!(
                "mismatched two-pass u64 minmax rider state for {dt:?}: {other:?}"
            ))),
        }
    };
    let f64_opt = |p_idx: usize, row_idx: usize| -> DataFusionResult<Option<f64>> {
        match rider_at(p_idx, row_idx) {
            RiderState::MinF64 { value, has_value } | RiderState::MaxF64 { value, has_value } => {
                Ok(has_value.then_some(*value))
            }
            other => Err(DataFusionError::Internal(format!(
                "mismatched two-pass f64 minmax rider state for {dt:?}: {other:?}"
            ))),
        }
    };

    match dt {
        DataType::Int8 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(
                    i64_opt(p_idx, row_idx)?
                        .map(|v| {
                            i8::try_from(v).map_err(|_| {
                                DataFusionError::Internal("i8 minmax overflow".to_owned())
                            })
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(Int8Array::from(vals)))
        }
        DataType::Int16 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(
                    i64_opt(p_idx, row_idx)?
                        .map(|v| {
                            i16::try_from(v).map_err(|_| {
                                DataFusionError::Internal("i16 minmax overflow".to_owned())
                            })
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(Int16Array::from(vals)))
        }
        DataType::Int32 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(
                    i64_opt(p_idx, row_idx)?
                        .map(|v| {
                            i32::try_from(v).map_err(|_| {
                                DataFusionError::Internal("i32 minmax overflow".to_owned())
                            })
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(Int32Array::from(vals)))
        }
        DataType::Int64 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(i64_opt(p_idx, row_idx)?);
            }
            Ok(Arc::new(Int64Array::from(vals)))
        }
        DataType::Date32 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(
                    i64_opt(p_idx, row_idx)?
                        .map(|v| {
                            i32::try_from(v).map_err(|_| {
                                DataFusionError::Internal("Date32 minmax overflow".to_owned())
                            })
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(Date32Array::from(vals)))
        }
        DataType::Date64 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(i64_opt(p_idx, row_idx)?);
            }
            Ok(Arc::new(Date64Array::from(vals)))
        }
        DataType::Timestamp(unit, tz) => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(i64_opt(p_idx, row_idx)?);
            }
            let arr: ArrayRef = match unit {
                TimeUnit::Second => {
                    Arc::new(TimestampSecondArray::from(vals).with_timezone_opt(tz.clone()))
                }
                TimeUnit::Millisecond => {
                    Arc::new(TimestampMillisecondArray::from(vals).with_timezone_opt(tz.clone()))
                }
                TimeUnit::Microsecond => {
                    Arc::new(TimestampMicrosecondArray::from(vals).with_timezone_opt(tz.clone()))
                }
                TimeUnit::Nanosecond => {
                    Arc::new(TimestampNanosecondArray::from(vals).with_timezone_opt(tz.clone()))
                }
            };
            Ok(arr)
        }
        DataType::UInt8 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(
                    u64_opt(p_idx, row_idx)?
                        .map(|v| {
                            u8::try_from(v).map_err(|_| {
                                DataFusionError::Internal("u8 minmax overflow".to_owned())
                            })
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(UInt8Array::from(vals)))
        }
        DataType::UInt16 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(
                    u64_opt(p_idx, row_idx)?
                        .map(|v| {
                            u16::try_from(v).map_err(|_| {
                                DataFusionError::Internal("u16 minmax overflow".to_owned())
                            })
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(UInt16Array::from(vals)))
        }
        DataType::UInt32 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(
                    u64_opt(p_idx, row_idx)?
                        .map(|v| {
                            u32::try_from(v).map_err(|_| {
                                DataFusionError::Internal("u32 minmax overflow".to_owned())
                            })
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(UInt32Array::from(vals)))
        }
        DataType::UInt64 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(u64_opt(p_idx, row_idx)?);
            }
            Ok(Arc::new(UInt64Array::from(vals)))
        }
        DataType::Float64 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(f64_opt(p_idx, row_idx)?);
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
    let n = refs.len();
    let mut inline_buf = [0u8; INLINE_STR_MAX];
    match dt {
        DataType::Utf8 => {
            let (total_bytes, _) = winning_bytes_lengths(parts, col_pos, refs);
            let mut b = StringBuilder::with_capacity(n, total_bytes);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Bytes(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Utf8".to_owned(),
                    ));
                };
                match v[row_idx] {
                    None => b.append_null(),
                    Some(k) => {
                        let bytes =
                            k.as_bytes(&parts[p_idx].arena, &parts[p_idx].dicts, &mut inline_buf);
                        let text = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Internal(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        b.append_value(text);
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeUtf8 => {
            let (total_bytes, _) = winning_bytes_lengths(parts, col_pos, refs);
            let mut b = LargeStringBuilder::with_capacity(n, total_bytes);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Bytes(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for LargeUtf8".to_owned(),
                    ));
                };
                match v[row_idx] {
                    None => b.append_null(),
                    Some(k) => {
                        let bytes =
                            k.as_bytes(&parts[p_idx].arena, &parts[p_idx].dicts, &mut inline_buf);
                        let text = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Internal(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        b.append_value(text);
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Utf8View => {
            let (_, out_of_line) = winning_bytes_lengths(parts, col_pos, refs);
            let mut b = match view_builder_fixed_block_size(out_of_line) {
                Some(bs) => StringViewBuilder::with_capacity(n).with_fixed_block_size(bs),
                None => StringViewBuilder::with_capacity(n),
            };
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Bytes(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Utf8View".to_owned(),
                    ));
                };
                match v[row_idx] {
                    None => b.append_null(),
                    Some(k) => {
                        let bytes =
                            k.as_bytes(&parts[p_idx].arena, &parts[p_idx].dicts, &mut inline_buf);
                        let text = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Internal(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        b.append_value(text);
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Binary => {
            let (total_bytes, _) = winning_bytes_lengths(parts, col_pos, refs);
            let mut b = BinaryBuilder::with_capacity(n, total_bytes);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Bytes(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Binary".to_owned(),
                    ));
                };
                match v[row_idx] {
                    None => b.append_null(),
                    Some(k) => b.append_value(k.as_bytes(
                        &parts[p_idx].arena,
                        &parts[p_idx].dicts,
                        &mut inline_buf,
                    )),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeBinary => {
            let (total_bytes, _) = winning_bytes_lengths(parts, col_pos, refs);
            let mut b = LargeBinaryBuilder::with_capacity(n, total_bytes);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Bytes(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for LargeBinary".to_owned(),
                    ));
                };
                match v[row_idx] {
                    None => b.append_null(),
                    Some(k) => b.append_value(k.as_bytes(
                        &parts[p_idx].arena,
                        &parts[p_idx].dicts,
                        &mut inline_buf,
                    )),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::BinaryView => {
            let (_, out_of_line) = winning_bytes_lengths(parts, col_pos, refs);
            let mut b = match view_builder_fixed_block_size(out_of_line) {
                Some(bs) => BinaryViewBuilder::with_capacity(n).with_fixed_block_size(bs),
                None => BinaryViewBuilder::with_capacity(n),
            };
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Bytes(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for BinaryView".to_owned(),
                    ));
                };
                match v[row_idx] {
                    None => b.append_null(),
                    Some(k) => b.append_value(k.as_bytes(
                        &parts[p_idx].arena,
                        &parts[p_idx].dicts,
                        &mut inline_buf,
                    )),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Boolean => {
            let mut b = BooleanBuilder::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Bool(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Boolean".to_owned(),
                    ));
                };
                match v[row_idx] {
                    None => b.append_null(),
                    Some(x) => b.append_value(x),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Int8 => {
            let mut vals: Vec<Option<i8>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Int64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Int8".to_owned(),
                    ));
                };
                vals.push(
                    v[row_idx]
                        .map(|x| {
                            i8::try_from(x)
                                .map_err(|_| DataFusionError::Internal("i8 overflow".to_owned()))
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(Int8Array::from(vals)))
        }
        DataType::Int16 => {
            let mut vals: Vec<Option<i16>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Int64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Int16".to_owned(),
                    ));
                };
                vals.push(
                    v[row_idx]
                        .map(|x| {
                            i16::try_from(x)
                                .map_err(|_| DataFusionError::Internal("i16 overflow".to_owned()))
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(Int16Array::from(vals)))
        }
        DataType::Int32 => {
            let mut vals: Vec<Option<i32>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Int64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Int32".to_owned(),
                    ));
                };
                vals.push(
                    v[row_idx]
                        .map(|x| {
                            i32::try_from(x)
                                .map_err(|_| DataFusionError::Internal("i32 overflow".to_owned()))
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(Int32Array::from(vals)))
        }
        DataType::Int64 => {
            let mut vals: Vec<Option<i64>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Int64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Int64".to_owned(),
                    ));
                };
                vals.push(v[row_idx]);
            }
            Ok(Arc::new(Int64Array::from(vals)))
        }
        DataType::Date32 => {
            let mut vals: Vec<Option<i32>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Int64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Date32".to_owned(),
                    ));
                };
                vals.push(
                    v[row_idx]
                        .map(|x| {
                            i32::try_from(x).map_err(|_| {
                                DataFusionError::Internal("Date32 overflow".to_owned())
                            })
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(Date32Array::from(vals)))
        }
        DataType::Date64 => {
            let mut vals: Vec<Option<i64>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Int64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Date64".to_owned(),
                    ));
                };
                vals.push(v[row_idx]);
            }
            Ok(Arc::new(Date64Array::from(vals)))
        }
        DataType::Timestamp(unit, tz) => {
            let mut vals: Vec<Option<i64>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Int64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Timestamp".to_owned(),
                    ));
                };
                vals.push(v[row_idx]);
            }
            let arr: ArrayRef = match unit {
                TimeUnit::Second => {
                    Arc::new(TimestampSecondArray::from(vals).with_timezone_opt(tz.clone()))
                }
                TimeUnit::Millisecond => {
                    Arc::new(TimestampMillisecondArray::from(vals).with_timezone_opt(tz.clone()))
                }
                TimeUnit::Microsecond => {
                    Arc::new(TimestampMicrosecondArray::from(vals).with_timezone_opt(tz.clone()))
                }
                TimeUnit::Nanosecond => {
                    Arc::new(TimestampNanosecondArray::from(vals).with_timezone_opt(tz.clone()))
                }
            };
            Ok(arr)
        }
        DataType::UInt8 => {
            let mut vals: Vec<Option<u8>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::UInt64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for UInt8".to_owned(),
                    ));
                };
                vals.push(
                    v[row_idx]
                        .map(|x| {
                            u8::try_from(x)
                                .map_err(|_| DataFusionError::Internal("u8 overflow".to_owned()))
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(UInt8Array::from(vals)))
        }
        DataType::UInt16 => {
            let mut vals: Vec<Option<u16>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::UInt64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for UInt16".to_owned(),
                    ));
                };
                vals.push(
                    v[row_idx]
                        .map(|x| {
                            u16::try_from(x)
                                .map_err(|_| DataFusionError::Internal("u16 overflow".to_owned()))
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(UInt16Array::from(vals)))
        }
        DataType::UInt32 => {
            let mut vals: Vec<Option<u32>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::UInt64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for UInt32".to_owned(),
                    ));
                };
                vals.push(
                    v[row_idx]
                        .map(|x| {
                            u32::try_from(x)
                                .map_err(|_| DataFusionError::Internal("u32 overflow".to_owned()))
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(UInt32Array::from(vals)))
        }
        DataType::UInt64 => {
            let mut vals: Vec<Option<u64>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::UInt64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for UInt64".to_owned(),
                    ));
                };
                vals.push(v[row_idx]);
            }
            Ok(Arc::new(UInt64Array::from(vals)))
        }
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
        DataType::Utf8 => {
            let mut b = StringBuilder::new();
            for (k, _) in winners {
                match &k[pos] {
                    CompositeKeyVal::Str(s) => b.append_value(s),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched Utf8 value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeUtf8 => {
            let mut b = LargeStringBuilder::new();
            for (k, _) in winners {
                match &k[pos] {
                    CompositeKeyVal::Str(s) => b.append_value(s),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched LargeUtf8 value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Utf8View => {
            let mut b = StringViewBuilder::new();
            for (k, _) in winners {
                match &k[pos] {
                    CompositeKeyVal::Str(s) => b.append_value(s),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched Utf8View value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Binary => {
            let mut b = BinaryBuilder::new();
            for (k, _) in winners {
                match &k[pos] {
                    CompositeKeyVal::Bytes(v) => b.append_value(v),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched Binary value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeBinary => {
            let mut b = LargeBinaryBuilder::new();
            for (k, _) in winners {
                match &k[pos] {
                    CompositeKeyVal::Bytes(v) => b.append_value(v),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched LargeBinary value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::BinaryView => {
            let mut b = BinaryViewBuilder::new();
            for (k, _) in winners {
                match &k[pos] {
                    CompositeKeyVal::Bytes(v) => b.append_value(v),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched BinaryView value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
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
        DataType::Int8 => {
            let vals: Vec<Option<i8>> = winners
                .iter()
                .map(|(k, _)| match k[pos] {
                    CompositeKeyVal::Int64(v) => {
                        Ok(Some(i8::try_from(v).map_err(|_| {
                            DataFusionError::Internal("i8 overflow".to_owned())
                        })?))
                    }
                    CompositeKeyVal::Null => Ok(None),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched Int8 value: {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int8Array::from(vals)))
        }
        DataType::Int16 => {
            let vals: Vec<Option<i16>> = winners
                .iter()
                .map(|(k, _)| match k[pos] {
                    CompositeKeyVal::Int64(v) => {
                        Ok(Some(i16::try_from(v).map_err(|_| {
                            DataFusionError::Internal("i16 overflow".to_owned())
                        })?))
                    }
                    CompositeKeyVal::Null => Ok(None),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched Int16 value: {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int16Array::from(vals)))
        }
        DataType::Int32 => {
            let vals: Vec<Option<i32>> = winners
                .iter()
                .map(|(k, _)| match k[pos] {
                    CompositeKeyVal::Int64(v) => {
                        Ok(Some(i32::try_from(v).map_err(|_| {
                            DataFusionError::Internal("i32 overflow".to_owned())
                        })?))
                    }
                    CompositeKeyVal::Null => Ok(None),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched Int32 value: {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int32Array::from(vals)))
        }
        DataType::Int64 => {
            let vals: Vec<Option<i64>> = winners
                .iter()
                .map(|(k, _)| match k[pos] {
                    CompositeKeyVal::Int64(v) => Ok(Some(v)),
                    CompositeKeyVal::Null => Ok(None),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched Int64 value: {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int64Array::from(vals)))
        }
        DataType::Date32 => {
            let vals: Vec<Option<i32>> =
                winners
                    .iter()
                    .map(|(k, _)| match k[pos] {
                        CompositeKeyVal::Int64(v) => Ok(Some(i32::try_from(v).map_err(|_| {
                            DataFusionError::Internal("Date32 overflow".to_owned())
                        })?)),
                        CompositeKeyVal::Null => Ok(None),
                        ref other => Err(DataFusionError::Internal(format!(
                            "mismatched Date32 value: {other:?}"
                        ))),
                    })
                    .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Date32Array::from(vals)))
        }
        DataType::Date64 => {
            let vals: Vec<Option<i64>> = winners
                .iter()
                .map(|(k, _)| match k[pos] {
                    CompositeKeyVal::Int64(v) => Ok(Some(v)),
                    CompositeKeyVal::Null => Ok(None),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched Date64 value: {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Date64Array::from(vals)))
        }
        DataType::Timestamp(unit, tz) => {
            let vals: Vec<Option<i64>> = winners
                .iter()
                .map(|(k, _)| match k[pos] {
                    CompositeKeyVal::Int64(v) => Ok(Some(v)),
                    CompositeKeyVal::Null => Ok(None),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched Timestamp value: {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            let arr: ArrayRef = match unit {
                TimeUnit::Second => {
                    Arc::new(TimestampSecondArray::from(vals).with_timezone_opt(tz.clone()))
                }
                TimeUnit::Millisecond => {
                    Arc::new(TimestampMillisecondArray::from(vals).with_timezone_opt(tz.clone()))
                }
                TimeUnit::Microsecond => {
                    Arc::new(TimestampMicrosecondArray::from(vals).with_timezone_opt(tz.clone()))
                }
                TimeUnit::Nanosecond => {
                    Arc::new(TimestampNanosecondArray::from(vals).with_timezone_opt(tz.clone()))
                }
            };
            Ok(arr)
        }
        DataType::UInt8 => {
            let vals: Vec<Option<u8>> = winners
                .iter()
                .map(|(k, _)| match k[pos] {
                    CompositeKeyVal::UInt64(v) => {
                        Ok(Some(u8::try_from(v).map_err(|_| {
                            DataFusionError::Internal("u8 overflow".to_owned())
                        })?))
                    }
                    CompositeKeyVal::Null => Ok(None),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched UInt8 value: {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(UInt8Array::from(vals)))
        }
        DataType::UInt16 => {
            let vals: Vec<Option<u16>> = winners
                .iter()
                .map(|(k, _)| match k[pos] {
                    CompositeKeyVal::UInt64(v) => {
                        Ok(Some(u16::try_from(v).map_err(|_| {
                            DataFusionError::Internal("u16 overflow".to_owned())
                        })?))
                    }
                    CompositeKeyVal::Null => Ok(None),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched UInt16 value: {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(UInt16Array::from(vals)))
        }
        DataType::UInt32 => {
            let vals: Vec<Option<u32>> = winners
                .iter()
                .map(|(k, _)| match k[pos] {
                    CompositeKeyVal::UInt64(v) => {
                        Ok(Some(u32::try_from(v).map_err(|_| {
                            DataFusionError::Internal("u32 overflow".to_owned())
                        })?))
                    }
                    CompositeKeyVal::Null => Ok(None),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched UInt32 value: {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(UInt32Array::from(vals)))
        }
        DataType::UInt64 => {
            let vals: Vec<Option<u64>> = winners
                .iter()
                .map(|(k, _)| match k[pos] {
                    CompositeKeyVal::UInt64(v) => Ok(Some(v)),
                    CompositeKeyVal::Null => Ok(None),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched UInt64 value: {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(UInt64Array::from(vals)))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported emitted two-pass key type: {other:?}"
        ))),
    }
}
