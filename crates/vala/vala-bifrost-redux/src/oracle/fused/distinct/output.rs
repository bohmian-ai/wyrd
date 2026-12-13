use super::{
    AggregateOutputMode, Arc, ArrayRef, BinaryBuilder, BinaryViewBuilder, ByteArena,
    CancellationToken, DataFusionError, DataFusionResult, DataType, Date32Array, Date32Type,
    Date64Array, Date64Type, DictMergedGroup, DictRegistry, DistinctScalar, Field, Float32Array,
    Float64Array, FusedDistinctSpec, FusedGroupKey, FusedReservation, Int8Array, Int8Type,
    Int16Array, Int16Type, Int32Array, Int32Type, Int64Array, Int64Type, LargeBinaryBuilder,
    LargeStringBuilder, ListBuilder, MemoryPool, MergedGroup, MergedGroupView, PrimitiveArray,
    RecordBatch, RiderKind, RiderState, Schema, SchemaRef, StringBuilder, StringViewBuilder,
    TimeUnit, TimestampMicrosecondArray, TimestampMicrosecondType, TimestampMillisecondArray,
    TimestampMillisecondType, TimestampNanosecondArray, TimestampNanosecondType,
    TimestampSecondArray, TimestampSecondType, UInt8Array, UInt8Type, UInt16Array, UInt16Type,
    UInt32Array, UInt32Type, UInt64Array, UInt64Type,
};

/// Returns a conservative upper bound on Arrow `GenericBytesViewBuilder` data
/// block allocations for `out_of_line` bytes (strings/binary `> 12` bytes).
///
/// Arrow's `GenericBytesViewBuilder` starts at 8 KiB and doubles geometrically
/// (`16 KiB`, `32 KiB`, ...) on each new block, so total block capacity is
/// bounded by `2 * next_power_of_two(out_of_line).max(16 KiB)`.
#[inline]
fn estimate_view_data_block_bytes(out_of_line: usize) -> usize {
    if out_of_line == 0 {
        return 0;
    }
    let min_block = 16 * 1024;
    let rounded = out_of_line
        .checked_next_power_of_two()
        .unwrap_or(usize::MAX)
        .max(min_block);
    rounded.saturating_mul(2)
}

/// Sums string/binary group-key byte lengths across `groups`, polling `cancel`
/// every 4,096 groups.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation.
fn sum_group_str_payload_bytes(
    arena: &ByteArena,
    groups: &[MergedGroup<FusedGroupKey>],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<usize> {
    let mut payload = 0usize;
    for (i, g) in groups.iter().enumerate() {
        if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        if let FusedGroupKey::Str(Some(s)) = g.key {
            payload = payload.saturating_add(arena.as_bytes(s).len());
        }
    }
    Ok(payload)
}

/// Estimates output Arrow builder memory required by [`emit_merged_batch`] so
/// output construction overlap with live `groups` and `arena` is strictly
/// pre-admitted against `memory_pool` before allocating pre-sized Arrow
/// builders, polling `cancel` every 4,096 groups.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation.
pub(super) fn estimate_merged_batch_bytes(
    spec: &FusedDistinctSpec,
    mode: AggregateOutputMode,
    arena: &ByteArena,
    groups: &[MergedGroup<FusedGroupKey>],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<usize> {
    let n = groups.len();
    if n == 0 {
        return Ok(0);
    }
    let bitmap_bytes = n.div_ceil(8);
    let mut total = 0usize;

    if let Some((_, ref group_dt)) = spec.group_col {
        let logical_dt = match group_dt {
            DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
            other => other,
        };
        let key_bytes = match logical_dt {
            DataType::Utf8 | DataType::Binary => {
                let payload = sum_group_str_payload_bytes(arena, groups, cancel)?;
                let offsets = n.saturating_add(1).saturating_mul(size_of::<i32>());
                payload.saturating_add(offsets).saturating_add(bitmap_bytes)
            }
            DataType::LargeUtf8 | DataType::LargeBinary => {
                let payload = sum_group_str_payload_bytes(arena, groups, cancel)?;
                let offsets = n.saturating_add(1).saturating_mul(size_of::<i64>());
                payload.saturating_add(offsets).saturating_add(bitmap_bytes)
            }
            DataType::Utf8View | DataType::BinaryView => {
                let mut out_of_line = 0usize;
                for (i, g) in groups.iter().enumerate() {
                    if i.is_multiple_of(4_096)
                        && cancel.is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    if let FusedGroupKey::Str(Some(s)) = g.key {
                        let len = arena.as_bytes(s).len();
                        if len > 12 {
                            out_of_line = out_of_line.saturating_add(len);
                        }
                    }
                }
                let views = n.saturating_mul(size_of::<u128>());
                let data_bufs = estimate_view_data_block_bytes(out_of_line);
                views.saturating_add(data_bufs).saturating_add(bitmap_bytes)
            }
            _ => n
                .saturating_mul(size_of::<i64>())
                .saturating_add(bitmap_bytes),
        };
        total = total.saturating_add(key_bytes);
    }

    for (d_idx, d_spec) in spec.distincts.iter().enumerate() {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        if mode.is_partial() {
            let item_dt = match &d_spec.data_type {
                DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
                other => other,
            };
            let list_offsets = n.saturating_add(1).saturating_mul(size_of::<i32>());
            let mut total_items = 0usize;
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                total_items = total_items.saturating_add(g.distinct_values[d_idx].len());
            }
            let item_bitmap = total_items.div_ceil(8);
            let item_bytes = match item_dt {
                DataType::Utf8 | DataType::Binary | DataType::LargeUtf8 | DataType::LargeBinary => {
                    let mut payload = 0usize;
                    for (i, g) in groups.iter().enumerate() {
                        if i.is_multiple_of(4_096)
                            && cancel.is_some_and(CancellationToken::is_cancelled)
                        {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        for s in &g.distinct_values[d_idx] {
                            payload = payload.saturating_add(s.extra_heap_bytes());
                        }
                    }
                    let offset_width =
                        if matches!(item_dt, DataType::LargeUtf8 | DataType::LargeBinary) {
                            size_of::<i64>()
                        } else {
                            size_of::<i32>()
                        };
                    let offsets = total_items.saturating_add(1).saturating_mul(offset_width);
                    payload.saturating_add(offsets).saturating_add(item_bitmap)
                }
                DataType::Utf8View | DataType::BinaryView => {
                    let mut out_of_line = 0usize;
                    for (i, g) in groups.iter().enumerate() {
                        if i.is_multiple_of(4_096)
                            && cancel.is_some_and(CancellationToken::is_cancelled)
                        {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        for s in &g.distinct_values[d_idx] {
                            let len = s.extra_heap_bytes();
                            if len > 12 {
                                out_of_line = out_of_line.saturating_add(len);
                            }
                        }
                    }
                    let views = total_items.saturating_mul(size_of::<u128>());
                    let data_bufs = estimate_view_data_block_bytes(out_of_line);
                    views.saturating_add(data_bufs).saturating_add(item_bitmap)
                }
                _ => total_items
                    .saturating_mul(size_of::<u64>())
                    .saturating_add(item_bitmap),
            };
            total = total
                .saturating_add(list_offsets)
                .saturating_add(bitmap_bytes)
                .saturating_add(item_bytes);
        } else {
            total = total.saturating_add(n.saturating_mul(size_of::<i64>()));
        }
    }

    for rider_spec in &spec.riders {
        let col_bytes = match (&rider_spec.kind, mode.is_partial()) {
            (RiderKind::Avg { .. }, true) => n
                .saturating_mul(size_of::<u64>().saturating_add(size_of::<f64>()))
                .saturating_add(bitmap_bytes.saturating_mul(2)),
            _ => n
                .saturating_mul(size_of::<i64>())
                .saturating_add(bitmap_bytes),
        };
        total = total.saturating_add(col_bytes);
    }

    Ok(total)
}

/// Emits one Arrow [`RecordBatch`] from merged groups in either `Single`/`Final`
/// or `Partial` mode, pre-admitting output Arrow builder buffers against
/// `memory_pool` before allocating while `groups` and `arena` remain live, and
/// returning the live output [`FusedReservation`] reconciled to
/// `batch.get_array_memory_size()`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving output buffers
/// exceeds `memory_pool`, or a [`DataFusionError`] on UTF-8 / Arrow errors.
/// Sums total byte payload length across all non-null [`DictCodeRef`] group
/// keys, polling `cancel` every 4,096 groups.
fn sum_dict_group_str_payload_bytes(
    dicts: &DictRegistry,
    groups: &[DictMergedGroup],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<usize> {
    let mut total = 0usize;
    for (i, g) in groups.iter().enumerate() {
        if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        if !g.key.is_null() {
            total = total.saturating_add(dicts.get_bytes(g.key).len());
        }
    }
    Ok(total)
}

/// Estimates Arrow output batch memory bytes for [`DictMergedGroup`] rows so
/// [`emit_dict_merged_batch`] can pre-admit output buffers before building.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation.
pub(super) fn estimate_dict_merged_batch_bytes(
    spec: &FusedDistinctSpec,
    mode: AggregateOutputMode,
    dicts: &DictRegistry,
    groups: &[DictMergedGroup],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<usize> {
    let n = groups.len();
    if n == 0 {
        return Ok(0);
    }
    let bitmap_bytes = n.div_ceil(8);
    let mut total = 0usize;

    if let Some((_, ref group_dt)) = spec.group_col {
        let logical_dt = match group_dt {
            DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
            other => other,
        };
        let key_bytes = match logical_dt {
            DataType::Utf8 | DataType::Binary => {
                let payload = sum_dict_group_str_payload_bytes(dicts, groups, cancel)?;
                let offsets = n.saturating_add(1).saturating_mul(size_of::<i32>());
                payload.saturating_add(offsets).saturating_add(bitmap_bytes)
            }
            DataType::LargeUtf8 | DataType::LargeBinary => {
                let payload = sum_dict_group_str_payload_bytes(dicts, groups, cancel)?;
                let offsets = n.saturating_add(1).saturating_mul(size_of::<i64>());
                payload.saturating_add(offsets).saturating_add(bitmap_bytes)
            }
            DataType::Utf8View | DataType::BinaryView => {
                let mut out_of_line = 0usize;
                for (i, g) in groups.iter().enumerate() {
                    if i.is_multiple_of(4_096)
                        && cancel.is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    if !g.key.is_null() {
                        let len = dicts.get_bytes(g.key).len();
                        if len > 12 {
                            out_of_line = out_of_line.saturating_add(len);
                        }
                    }
                }
                let views = n.saturating_mul(size_of::<u128>());
                let data_bufs = estimate_view_data_block_bytes(out_of_line);
                views.saturating_add(data_bufs).saturating_add(bitmap_bytes)
            }
            _ => n
                .saturating_mul(size_of::<i64>())
                .saturating_add(bitmap_bytes),
        };
        total = total.saturating_add(key_bytes);
    }

    for (d_idx, d_spec) in spec.distincts.iter().enumerate() {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        if mode.is_partial() {
            let item_dt = match &d_spec.data_type {
                DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
                other => other,
            };
            let mut total_items = 0usize;
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                total_items = total_items.saturating_add(g.distinct_values[d_idx].len());
            }
            let list_offsets = n.saturating_add(1).saturating_mul(size_of::<i32>());
            let items_bytes = match item_dt {
                DataType::Utf8 | DataType::Binary => {
                    let mut payload = 0usize;
                    for g in groups {
                        for s in &g.distinct_values[d_idx] {
                            payload = payload.saturating_add(s.extra_heap_bytes());
                        }
                    }
                    payload.saturating_add(
                        total_items
                            .saturating_add(1)
                            .saturating_mul(size_of::<i32>()),
                    )
                }
                DataType::LargeUtf8 | DataType::LargeBinary => {
                    let mut payload = 0usize;
                    for g in groups {
                        for s in &g.distinct_values[d_idx] {
                            payload = payload.saturating_add(s.extra_heap_bytes());
                        }
                    }
                    payload.saturating_add(
                        total_items
                            .saturating_add(1)
                            .saturating_mul(size_of::<i64>()),
                    )
                }
                DataType::Utf8View | DataType::BinaryView => {
                    let mut out_of_line = 0usize;
                    for g in groups {
                        for s in &g.distinct_values[d_idx] {
                            let len = s.extra_heap_bytes();
                            if len > 12 {
                                out_of_line = out_of_line.saturating_add(len);
                            }
                        }
                    }
                    total_items
                        .saturating_mul(size_of::<u128>())
                        .saturating_add(estimate_view_data_block_bytes(out_of_line))
                }
                _ => total_items.saturating_mul(size_of::<i64>()),
            };
            total = total
                .saturating_add(list_offsets)
                .saturating_add(items_bytes)
                .saturating_add(bitmap_bytes);
        } else {
            total = total.saturating_add(n.saturating_mul(size_of::<i64>()));
        }
    }

    for rider_spec in &spec.riders {
        let rider_bytes = match (&rider_spec.kind, mode.is_partial()) {
            (RiderKind::Avg { .. }, true) => n
                .saturating_mul(size_of::<u64>().saturating_add(size_of::<f64>()))
                .saturating_add(bitmap_bytes.saturating_mul(2)),
            _ => n
                .saturating_mul(size_of::<i64>())
                .saturating_add(bitmap_bytes),
        };
        total = total.saturating_add(rider_bytes);
    }

    Ok(total)
}

/// Emits a finalized or `Partial` Arrow [`RecordBatch`] from
/// [`DictMergedGroup`] rows by resolving [`DictCodeRef`] group keys directly
/// from `dicts` (zero [`ByteArena`] copies).
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or a
/// [`DataFusionError`] on UTF-8 / Arrow errors.
pub(super) fn emit_dict_merged_batch(
    spec: &FusedDistinctSpec,
    mode: AggregateOutputMode,
    dicts: &DictRegistry,
    groups: &[DictMergedGroup],
    memory_pool: &Arc<dyn MemoryPool>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<(RecordBatch, FusedReservation)> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let mut output_res = FusedReservation::new("FusedDistinct::emit_dict_output", memory_pool);
    let est_bytes = estimate_dict_merged_batch_bytes(spec, mode, dicts, groups, cancel)?;
    output_res.sync_exact(est_bytes)?;

    let mut fields: Vec<Field> = Vec::new();
    let mut columns: Vec<ArrayRef> = Vec::new();

    if let Some((_, ref group_dt)) = spec.group_col {
        let logical_dt = match group_dt {
            DataType::Dictionary(_, val_dt) => val_dt.as_ref().clone(),
            other => other.clone(),
        };
        fields.push(Field::new("group_key", logical_dt.clone(), true));
        columns.push(emit_dict_group_key_column(
            &logical_dt,
            dicts,
            groups,
            cancel,
        )?);
    }

    for (d_idx, d_spec) in spec.distincts.iter().enumerate() {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        if mode.is_partial() {
            let item_dt = match &d_spec.data_type {
                DataType::Dictionary(_, val_dt) => val_dt.as_ref().clone(),
                other => other.clone(),
            };
            let list_field = Arc::new(Field::new("item", item_dt.clone(), true));
            fields.push(Field::new(
                format!("distinct_{d_idx}"),
                DataType::List(list_field),
                true,
            ));
            columns.push(emit_partial_distinct_list(&item_dt, d_idx, groups)?);
        } else {
            fields.push(Field::new(
                format!("count_distinct_{d_idx}"),
                DataType::Int64,
                false,
            ));
            let mut counts = Vec::with_capacity(groups.len());
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                counts.push(i64::try_from(g.distinct_counts[d_idx]).unwrap_or(i64::MAX));
            }
            columns.push(Arc::new(Int64Array::from(counts)));
        }
    }

    for (r_idx, rider_spec) in spec.riders.iter().enumerate() {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        emit_rider_column(
            &rider_spec.kind,
            r_idx,
            mode,
            groups,
            &mut fields,
            &mut columns,
            cancel,
        )?;
    }

    let schema: SchemaRef = Arc::new(Schema::new(fields));
    let batch = RecordBatch::try_new(schema, columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    output_res.sync_exact(batch.get_array_memory_size())?;
    Ok((batch, output_res))
}

/// Emits the string/binary group key column directly from [`DictRegistry`] for
/// [`DictMergedGroup`] rows, polling `cancel` every 4,096 groups.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation, invalid UTF-8 in
/// string group keys, or an unsupported output [`DataType`].
fn emit_dict_group_key_column(
    dt: &DataType,
    dicts: &DictRegistry,
    groups: &[DictMergedGroup],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<ArrayRef> {
    let n = groups.len();
    match dt {
        DataType::Utf8 => {
            let mut builder = StringBuilder::with_capacity(
                n,
                sum_dict_group_str_payload_bytes(dicts, groups, cancel)?,
            );
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if g.key.is_null() {
                    builder.append_null();
                } else {
                    let text = std::str::from_utf8(dicts.get_bytes(g.key)).map_err(|e| {
                        DataFusionError::Execution(format!("invalid UTF-8 group key: {e}"))
                    })?;
                    builder.append_value(text);
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::LargeUtf8 => {
            let mut builder = LargeStringBuilder::with_capacity(
                n,
                sum_dict_group_str_payload_bytes(dicts, groups, cancel)?,
            );
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if g.key.is_null() {
                    builder.append_null();
                } else {
                    let text = std::str::from_utf8(dicts.get_bytes(g.key)).map_err(|e| {
                        DataFusionError::Execution(format!("invalid UTF-8 group key: {e}"))
                    })?;
                    builder.append_value(text);
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::Utf8View => {
            let mut builder = StringViewBuilder::with_capacity(n);
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if g.key.is_null() {
                    builder.append_null();
                } else {
                    let text = std::str::from_utf8(dicts.get_bytes(g.key)).map_err(|e| {
                        DataFusionError::Execution(format!("invalid UTF-8 group key: {e}"))
                    })?;
                    builder.append_value(text);
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::Binary => {
            let mut builder = BinaryBuilder::with_capacity(
                n,
                sum_dict_group_str_payload_bytes(dicts, groups, cancel)?,
            );
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if g.key.is_null() {
                    builder.append_null();
                } else {
                    builder.append_value(dicts.get_bytes(g.key));
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::LargeBinary => {
            let mut builder = LargeBinaryBuilder::with_capacity(
                n,
                sum_dict_group_str_payload_bytes(dicts, groups, cancel)?,
            );
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if g.key.is_null() {
                    builder.append_null();
                } else {
                    builder.append_value(dicts.get_bytes(g.key));
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::BinaryView => {
            let mut builder = BinaryViewBuilder::with_capacity(n);
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if g.key.is_null() {
                    builder.append_null();
                } else {
                    builder.append_value(dicts.get_bytes(g.key));
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported dictionary group key output type: {other:?}"
        ))),
    }
}

pub(super) fn emit_merged_batch(
    spec: &FusedDistinctSpec,
    mode: AggregateOutputMode,
    arena: &ByteArena,
    groups: &[MergedGroup<FusedGroupKey>],
    memory_pool: &Arc<dyn MemoryPool>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<(RecordBatch, FusedReservation)> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let mut output_res = FusedReservation::new("FusedDistinct::emit_output", memory_pool);
    let est_bytes = estimate_merged_batch_bytes(spec, mode, arena, groups, cancel)?;
    output_res.sync_exact(est_bytes)?;

    let mut fields: Vec<Field> = Vec::new();
    let mut columns: Vec<ArrayRef> = Vec::new();

    if let Some((_, ref group_dt)) = spec.group_col {
        let logical_dt = match group_dt {
            DataType::Dictionary(_, val_dt) => val_dt.as_ref().clone(),
            other => other.clone(),
        };
        fields.push(Field::new("group_key", logical_dt.clone(), true));
        columns.push(emit_group_key_column(&logical_dt, arena, groups, cancel)?);
    }

    for (d_idx, d_spec) in spec.distincts.iter().enumerate() {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        if mode.is_partial() {
            let item_dt = match &d_spec.data_type {
                DataType::Dictionary(_, val_dt) => val_dt.as_ref().clone(),
                other => other.clone(),
            };
            let list_field = Arc::new(Field::new("item", item_dt.clone(), true));
            fields.push(Field::new(
                format!("distinct_{d_idx}"),
                DataType::List(list_field),
                true,
            ));
            columns.push(emit_partial_distinct_list(&item_dt, d_idx, groups)?);
        } else {
            fields.push(Field::new(
                format!("count_distinct_{d_idx}"),
                DataType::Int64,
                false,
            ));
            let mut counts = Vec::with_capacity(groups.len());
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                counts.push(i64::try_from(g.distinct_counts[d_idx]).unwrap_or(i64::MAX));
            }
            columns.push(Arc::new(Int64Array::from(counts)));
        }
    }

    for (r_idx, rider_spec) in spec.riders.iter().enumerate() {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        emit_rider_column(
            &rider_spec.kind,
            r_idx,
            mode,
            groups,
            &mut fields,
            &mut columns,
            cancel,
        )?;
    }

    let schema: SchemaRef = Arc::new(Schema::new(fields));
    let batch = RecordBatch::try_new(schema, columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    output_res.sync_exact(batch.get_array_memory_size())?;
    Ok((batch, output_res))
}

/// Emits the group key column for `groups` using pre-sized Arrow builders
/// matching [`estimate_merged_batch_bytes`], polling `cancel` every 4,096 groups.
fn emit_group_key_column(
    dt: &DataType,
    arena: &ByteArena,
    groups: &[MergedGroup<FusedGroupKey>],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<ArrayRef> {
    let n = groups.len();
    match dt {
        DataType::Utf8 => {
            let mut builder = StringBuilder::with_capacity(
                n,
                sum_group_str_payload_bytes(arena, groups, cancel)?,
            );
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                match g.key {
                    FusedGroupKey::Str(Some(s)) => {
                        let text = std::str::from_utf8(arena.as_bytes(s)).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        builder.append_value(text);
                    }
                    FusedGroupKey::Str(None) => builder.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched string group key {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::LargeUtf8 => {
            let mut builder = LargeStringBuilder::with_capacity(
                n,
                sum_group_str_payload_bytes(arena, groups, cancel)?,
            );
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                match g.key {
                    FusedGroupKey::Str(Some(s)) => {
                        let text = std::str::from_utf8(arena.as_bytes(s)).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        builder.append_value(text);
                    }
                    FusedGroupKey::Str(None) => builder.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched string group key {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::Utf8View => {
            let mut builder = StringViewBuilder::with_capacity(n);
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                match g.key {
                    FusedGroupKey::Str(Some(s)) => {
                        let text = std::str::from_utf8(arena.as_bytes(s)).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        builder.append_value(text);
                    }
                    FusedGroupKey::Str(None) => builder.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched string group key {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => {
            macro_rules! build_binary_keys {
                ($builder:expr) => {{
                    let mut builder = $builder;
                    for (i, g) in groups.iter().enumerate() {
                        if i.is_multiple_of(4_096)
                            && cancel.is_some_and(CancellationToken::is_cancelled)
                        {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        match g.key {
                            FusedGroupKey::Str(Some(s)) => builder.append_value(arena.as_bytes(s)),
                            FusedGroupKey::Str(None) => builder.append_null(),
                            other => {
                                return Err(DataFusionError::Internal(format!(
                                    "mismatched binary group key {other:?}"
                                )));
                            }
                        }
                    }
                    Ok(Arc::new(builder.finish()))
                }};
            }
            match dt {
                DataType::Binary => build_binary_keys!(BinaryBuilder::with_capacity(
                    n,
                    sum_group_str_payload_bytes(arena, groups, cancel)?
                )),
                DataType::LargeBinary => build_binary_keys!(LargeBinaryBuilder::with_capacity(
                    n,
                    sum_group_str_payload_bytes(arena, groups, cancel)?
                )),
                DataType::BinaryView => build_binary_keys!(BinaryViewBuilder::with_capacity(n)),
                _ => unreachable!("matched binary group key variants"),
            }
        }
        DataType::Int64 => {
            let mut builder = arrow::array::Int64Builder::with_capacity(n);
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                match g.key {
                    FusedGroupKey::Int64(v) => builder.append_option(v),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched i64 group key {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::Int32 => {
            let mut builder = arrow::array::Int32Builder::with_capacity(n);
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                match g.key {
                    FusedGroupKey::Int64(v) => {
                        builder.append_option(v.map(|i| i32::try_from(i).unwrap_or(0)));
                    }
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched i32 group key {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::UInt64 => {
            let mut builder = arrow::array::UInt64Builder::with_capacity(n);
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                match g.key {
                    FusedGroupKey::UInt64(v) => builder.append_option(v),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched u64 group key {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported emitted group key type: {other:?}"
        ))),
    }
}

/// Emits one `Partial` `ListArray` column holding the deduplicated distinct
/// values for `distinct_idx` per group, preserving exact admitted Arrow element
/// types (narrow integers, dates/timestamps, and string/binary view/large types).
fn emit_partial_distinct_list<G: MergedGroupView>(
    item_dt: &DataType,
    distinct_idx: usize,
    groups: &[G],
) -> DataFusionResult<ArrayRef> {
    let num_groups = groups.len();
    let total_items: usize = groups
        .iter()
        .map(|g| g.distinct_values()[distinct_idx].len())
        .sum();
    let total_payload_bytes = || -> usize {
        groups
            .iter()
            .flat_map(|g| g.distinct_values()[distinct_idx].iter())
            .map(DistinctScalar::extra_heap_bytes)
            .sum()
    };

    macro_rules! build_prim_list {
        ($arrow_ty:ty, $scalar_pat:ident, $convert:expr) => {{
            let mut builder = ListBuilder::with_capacity(
                PrimitiveArray::<$arrow_ty>::builder(total_items),
                num_groups,
            );
            for g in groups {
                for val in &g.distinct_values()[distinct_idx] {
                    let DistinctScalar::$scalar_pat(v) = val else {
                        return Err(DataFusionError::Internal(format!(
                            "expected {} distinct value for {item_dt:?}",
                            stringify!($scalar_pat)
                        )));
                    };
                    let conv = $convert(*v)?;
                    builder.values().append_value(conv);
                }
                builder.append(true);
            }
            Ok(Arc::new(builder.finish()))
        }};
    }

    macro_rules! build_ts_list {
        ($arrow_ty:ty) => {{
            let val_builder =
                PrimitiveArray::<$arrow_ty>::builder(total_items).with_data_type(item_dt.clone());
            let mut builder = ListBuilder::with_capacity(val_builder, num_groups)
                .with_field(Arc::new(Field::new("item", item_dt.clone(), true)));
            for g in groups {
                for val in &g.distinct_values()[distinct_idx] {
                    let DistinctScalar::I64(v) = val else {
                        return Err(DataFusionError::Internal(format!(
                            "expected I64 distinct value for {item_dt:?}"
                        )));
                    };
                    builder.values().append_value(*v);
                }
                builder.append(true);
            }
            Ok(Arc::new(builder.finish()))
        }};
    }

    macro_rules! build_str_list {
        ($builder:expr) => {{
            let mut builder = ListBuilder::with_capacity($builder, num_groups);
            for g in groups {
                for val in &g.distinct_values()[distinct_idx] {
                    let DistinctScalar::Bytes(b) = val else {
                        return Err(DataFusionError::Internal(format!(
                            "expected Bytes distinct value for {item_dt:?} list"
                        )));
                    };
                    let text = std::str::from_utf8(b).map_err(|e| {
                        DataFusionError::Execution(format!("invalid UTF-8 distinct value: {e}"))
                    })?;
                    builder.values().append_value(text);
                }
                builder.append(true);
            }
            Ok(Arc::new(builder.finish()))
        }};
    }

    macro_rules! build_bin_list {
        ($builder:expr) => {{
            let mut builder = ListBuilder::with_capacity($builder, num_groups);
            for g in groups {
                for val in &g.distinct_values()[distinct_idx] {
                    let DistinctScalar::Bytes(b) = val else {
                        return Err(DataFusionError::Internal(format!(
                            "expected Bytes distinct value for {item_dt:?} list"
                        )));
                    };
                    builder.values().append_value(b);
                }
                builder.append(true);
            }
            Ok(Arc::new(builder.finish()))
        }};
    }

    match item_dt {
        DataType::Utf8 => {
            build_str_list!(StringBuilder::with_capacity(
                total_items,
                total_payload_bytes()
            ))
        }
        DataType::LargeUtf8 => {
            build_str_list!(LargeStringBuilder::with_capacity(
                total_items,
                total_payload_bytes()
            ))
        }
        DataType::Utf8View => build_str_list!(StringViewBuilder::with_capacity(total_items)),
        DataType::Binary => {
            build_bin_list!(BinaryBuilder::with_capacity(
                total_items,
                total_payload_bytes()
            ))
        }
        DataType::LargeBinary => {
            build_bin_list!(LargeBinaryBuilder::with_capacity(
                total_items,
                total_payload_bytes()
            ))
        }
        DataType::BinaryView => build_bin_list!(BinaryViewBuilder::with_capacity(total_items)),
        DataType::Int8 => build_prim_list!(Int8Type, I32, |v: i32| {
            i8::try_from(v)
                .map_err(|_| DataFusionError::Internal("i8 distinct overflow".to_owned()))
        }),
        DataType::Int16 => build_prim_list!(Int16Type, I32, |v: i32| {
            i16::try_from(v)
                .map_err(|_| DataFusionError::Internal("i16 distinct overflow".to_owned()))
        }),
        DataType::Int32 => build_prim_list!(Int32Type, I32, |v: i32| Ok::<_, DataFusionError>(v)),
        DataType::UInt8 => build_prim_list!(UInt8Type, I32, |v: i32| {
            u8::try_from(v)
                .map_err(|_| DataFusionError::Internal("u8 distinct overflow".to_owned()))
        }),
        DataType::UInt16 => build_prim_list!(UInt16Type, I32, |v: i32| {
            u16::try_from(v)
                .map_err(|_| DataFusionError::Internal("u16 distinct overflow".to_owned()))
        }),
        DataType::Date32 => build_prim_list!(Date32Type, I32, |v: i32| Ok::<_, DataFusionError>(v)),
        DataType::Int64 => build_prim_list!(Int64Type, I64, |v: i64| Ok::<_, DataFusionError>(v)),
        DataType::UInt32 => build_prim_list!(UInt32Type, I64, |v: i64| {
            u32::try_from(v)
                .map_err(|_| DataFusionError::Internal("u32 distinct overflow".to_owned()))
        }),
        DataType::Date64 => build_prim_list!(Date64Type, I64, |v: i64| Ok::<_, DataFusionError>(v)),
        DataType::Timestamp(TimeUnit::Second, _) => build_ts_list!(TimestampSecondType),
        DataType::Timestamp(TimeUnit::Millisecond, _) => build_ts_list!(TimestampMillisecondType),
        DataType::Timestamp(TimeUnit::Microsecond, _) => build_ts_list!(TimestampMicrosecondType),
        DataType::Timestamp(TimeUnit::Nanosecond, _) => build_ts_list!(TimestampNanosecondType),
        DataType::UInt64 => build_prim_list!(UInt64Type, U64, |v: u64| Ok::<_, DataFusionError>(v)),
        other => Err(DataFusionError::Execution(format!(
            "unsupported partial distinct list item type: {other:?}"
        ))),
    }
}

/// Emits one ordinary rider column (or `[count, sum]` pair for `AVG` in
/// `Partial` mode), polling `cancel` every 4,096 groups.
fn emit_rider_column<G: MergedGroupView>(
    kind: &RiderKind,
    rider_idx: usize,
    mode: AggregateOutputMode,
    groups: &[G],
    fields: &mut Vec<Field>,
    columns: &mut Vec<ArrayRef>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let poll_cancel = |i: usize| -> DataFusionResult<()> {
        if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        Ok(())
    };
    match kind {
        RiderKind::CountStar | RiderKind::Count { .. } => {
            fields.push(Field::new(
                format!("rider_{rider_idx}"),
                DataType::Int64,
                false,
            ));
            let vals: Vec<i64> = groups
                .iter()
                .enumerate()
                .map(|(i, g)| {
                    poll_cancel(i)?;
                    match g.riders()[rider_idx] {
                        RiderState::Count(c) => Ok(c),
                        ref other => Err(DataFusionError::Internal(format!(
                            "mismatched count rider state: {other:?}"
                        ))),
                    }
                })
                .collect::<DataFusionResult<_>>()?;
            columns.push(Arc::new(Int64Array::from(vals)));
        }
        RiderKind::Sum { output_type, .. } => {
            fields.push(Field::new(
                format!("rider_{rider_idx}"),
                output_type.clone(),
                true,
            ));
            match output_type {
                DataType::UInt64 => {
                    let vals: Vec<Option<u64>> = groups
                        .iter()
                        .enumerate()
                        .map(|(i, g)| {
                            poll_cancel(i)?;
                            match g.riders()[rider_idx] {
                                RiderState::SumU64 { sum, has_value } => {
                                    Ok(has_value.then_some(sum))
                                }
                                ref other => Err(DataFusionError::Internal(format!(
                                    "mismatched SumU64 state: {other:?}"
                                ))),
                            }
                        })
                        .collect::<DataFusionResult<_>>()?;
                    columns.push(Arc::new(UInt64Array::from(vals)));
                }
                DataType::Float64 => {
                    let vals: Vec<Option<f64>> = groups
                        .iter()
                        .enumerate()
                        .map(|(i, g)| {
                            poll_cancel(i)?;
                            match g.riders()[rider_idx] {
                                RiderState::SumF64 { sum, has_value } => {
                                    Ok(has_value.then_some(sum))
                                }
                                ref other => Err(DataFusionError::Internal(format!(
                                    "mismatched SumF64 state: {other:?}"
                                ))),
                            }
                        })
                        .collect::<DataFusionResult<_>>()?;
                    columns.push(Arc::new(Float64Array::from(vals)));
                }
                _ => {
                    let vals: Vec<Option<i64>> = groups
                        .iter()
                        .enumerate()
                        .map(|(i, g)| {
                            poll_cancel(i)?;
                            match g.riders()[rider_idx] {
                                RiderState::SumI64 { sum, has_value } => {
                                    Ok(has_value.then_some(sum))
                                }
                                ref other => Err(DataFusionError::Internal(format!(
                                    "mismatched SumI64 state: {other:?}"
                                ))),
                            }
                        })
                        .collect::<DataFusionResult<_>>()?;
                    columns.push(Arc::new(Int64Array::from(vals)));
                }
            }
        }
        RiderKind::Avg { .. } => {
            if mode.is_partial() {
                fields.push(Field::new(
                    format!("rider_{rider_idx}_count"),
                    DataType::UInt64,
                    true,
                ));
                fields.push(Field::new(
                    format!("rider_{rider_idx}_sum"),
                    DataType::Float64,
                    true,
                ));
                let mut counts = Vec::with_capacity(groups.len());
                let mut sums = Vec::with_capacity(groups.len());
                for (i, g) in groups.iter().enumerate() {
                    poll_cancel(i)?;
                    match g.riders()[rider_idx] {
                        RiderState::Avg { sum, count } if count > 0 => {
                            counts.push(Some(count));
                            sums.push(Some(sum));
                        }
                        RiderState::Avg { .. } => {
                            counts.push(None);
                            sums.push(None);
                        }
                        ref other => {
                            return Err(DataFusionError::Internal(format!(
                                "mismatched Avg state: {other:?}"
                            )));
                        }
                    }
                }
                columns.push(Arc::new(UInt64Array::from(counts)));
                columns.push(Arc::new(Float64Array::from(sums)));
            } else {
                fields.push(Field::new(
                    format!("rider_{rider_idx}"),
                    DataType::Float64,
                    true,
                ));
                let vals: Vec<Option<f64>> = groups
                    .iter()
                    .enumerate()
                    .map(|(i, g)| {
                        poll_cancel(i)?;
                        match g.riders()[rider_idx] {
                            RiderState::Avg { sum, count } => {
                                Ok((count > 0).then(|| sum / (count as f64)))
                            }
                            ref other => Err(DataFusionError::Internal(format!(
                                "mismatched Avg state: {other:?}"
                            ))),
                        }
                    })
                    .collect::<DataFusionResult<_>>()?;
                columns.push(Arc::new(Float64Array::from(vals)));
            }
        }
        RiderKind::Min { data_type } | RiderKind::Max { data_type } => {
            fields.push(Field::new(
                format!("rider_{rider_idx}"),
                data_type.clone(),
                true,
            ));
            columns.push(emit_numeric_minmax_column(
                data_type, rider_idx, groups, cancel,
            )?);
        }
    }
    Ok(())
}

/// Emits an exact Arrow array for a numeric or temporal `MIN`/`MAX` rider
/// column matching the admitted input [`DataType`], polling `cancel` every
/// 4,096 groups.
fn emit_numeric_minmax_column<G: MergedGroupView>(
    dt: &DataType,
    rider_idx: usize,
    groups: &[G],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<ArrayRef> {
    let idx = std::cell::Cell::new(0usize);
    let poll_cancel = || -> DataFusionResult<()> {
        let i = idx.get();
        idx.set(i.wrapping_add(1));
        if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        Ok(())
    };
    let extract_i64_opt = |g: &G| {
        poll_cancel()?;
        match g.riders()[rider_idx] {
            RiderState::MinI64 { value, has_value } | RiderState::MaxI64 { value, has_value } => {
                Ok(has_value.then_some(value))
            }
            ref other => Err(DataFusionError::Internal(format!(
                "mismatched i64 minmax state for {dt:?}: {other:?}"
            ))),
        }
    };
    let extract_u64_opt = |g: &G| {
        poll_cancel()?;
        match g.riders()[rider_idx] {
            RiderState::MinU64 { value, has_value } | RiderState::MaxU64 { value, has_value } => {
                Ok(has_value.then_some(value))
            }
            ref other => Err(DataFusionError::Internal(format!(
                "mismatched u64 minmax state for {dt:?}: {other:?}"
            ))),
        }
    };
    let extract_f64_opt = |g: &G| {
        poll_cancel()?;
        match g.riders()[rider_idx] {
            RiderState::MinF64 { value, has_value } | RiderState::MaxF64 { value, has_value } => {
                Ok(has_value.then_some(value))
            }
            ref other => Err(DataFusionError::Internal(format!(
                "mismatched f64 minmax state for {dt:?}: {other:?}"
            ))),
        }
    };

    match dt {
        DataType::Int8 => {
            let vals: Vec<Option<i8>> = groups
                .iter()
                .map(|g| {
                    extract_i64_opt(g)?
                        .map(|v| {
                            i8::try_from(v).map_err(|_| {
                                DataFusionError::Internal("i8 minmax overflow".to_owned())
                            })
                        })
                        .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int8Array::from(vals)))
        }
        DataType::Int16 => {
            let vals: Vec<Option<i16>> = groups
                .iter()
                .map(|g| {
                    extract_i64_opt(g)?
                        .map(|v| {
                            i16::try_from(v).map_err(|_| {
                                DataFusionError::Internal("i16 minmax overflow".to_owned())
                            })
                        })
                        .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int16Array::from(vals)))
        }
        DataType::Int32 => {
            let vals: Vec<Option<i32>> = groups
                .iter()
                .map(|g| {
                    extract_i64_opt(g)?
                        .map(|v| {
                            i32::try_from(v).map_err(|_| {
                                DataFusionError::Internal("i32 minmax overflow".to_owned())
                            })
                        })
                        .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int32Array::from(vals)))
        }
        DataType::Int64 => {
            let vals: Vec<Option<i64>> = groups
                .iter()
                .map(extract_i64_opt)
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int64Array::from(vals)))
        }
        DataType::UInt8 => {
            let vals: Vec<Option<u8>> = groups
                .iter()
                .map(|g| {
                    extract_u64_opt(g)?
                        .map(|v| {
                            u8::try_from(v).map_err(|_| {
                                DataFusionError::Internal("u8 minmax overflow".to_owned())
                            })
                        })
                        .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(UInt8Array::from(vals)))
        }
        DataType::UInt16 => {
            let vals: Vec<Option<u16>> = groups
                .iter()
                .map(|g| {
                    extract_u64_opt(g)?
                        .map(|v| {
                            u16::try_from(v).map_err(|_| {
                                DataFusionError::Internal("u16 minmax overflow".to_owned())
                            })
                        })
                        .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(UInt16Array::from(vals)))
        }
        DataType::UInt32 => {
            let vals: Vec<Option<u32>> = groups
                .iter()
                .map(|g| {
                    extract_u64_opt(g)?
                        .map(|v| {
                            u32::try_from(v).map_err(|_| {
                                DataFusionError::Internal("u32 minmax overflow".to_owned())
                            })
                        })
                        .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(UInt32Array::from(vals)))
        }
        DataType::UInt64 => {
            let vals: Vec<Option<u64>> = groups
                .iter()
                .map(extract_u64_opt)
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(UInt64Array::from(vals)))
        }
        DataType::Float32 => {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "Float32 MIN/MAX values originated from lossless f64::from(f32)"
            )]
            let vals: Vec<Option<f32>> = groups
                .iter()
                .map(|g| Ok(extract_f64_opt(g)?.map(|v| v as f32)))
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Float32Array::from(vals)))
        }
        DataType::Float64 => {
            let vals: Vec<Option<f64>> = groups
                .iter()
                .map(extract_f64_opt)
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Float64Array::from(vals)))
        }
        DataType::Date32 => {
            let vals: Vec<Option<i32>> = groups
                .iter()
                .map(|g| {
                    extract_i64_opt(g)?
                        .map(|v| {
                            i32::try_from(v).map_err(|_| {
                                DataFusionError::Internal("Date32 minmax overflow".to_owned())
                            })
                        })
                        .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Date32Array::from(vals)))
        }
        DataType::Date64 => {
            let vals: Vec<Option<i64>> = groups
                .iter()
                .map(extract_i64_opt)
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Date64Array::from(vals)))
        }
        DataType::Timestamp(TimeUnit::Second, tz) => {
            let vals: Vec<Option<i64>> = groups
                .iter()
                .map(extract_i64_opt)
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(
                TimestampSecondArray::from(vals).with_timezone_opt(tz.clone()),
            ))
        }
        DataType::Timestamp(TimeUnit::Millisecond, tz) => {
            let vals: Vec<Option<i64>> = groups
                .iter()
                .map(extract_i64_opt)
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(
                TimestampMillisecondArray::from(vals).with_timezone_opt(tz.clone()),
            ))
        }
        DataType::Timestamp(TimeUnit::Microsecond, tz) => {
            let vals: Vec<Option<i64>> = groups
                .iter()
                .map(extract_i64_opt)
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(
                TimestampMicrosecondArray::from(vals).with_timezone_opt(tz.clone()),
            ))
        }
        DataType::Timestamp(TimeUnit::Nanosecond, tz) => {
            let vals: Vec<Option<i64>> = groups
                .iter()
                .map(extract_i64_opt)
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(
                TimestampNanosecondArray::from(vals).with_timezone_opt(tz.clone()),
            ))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported numeric/temporal minmax rider type: {other:?}"
        ))),
    }
}
