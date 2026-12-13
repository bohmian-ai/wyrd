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

/// Maximum byte length stored inline inside an Arrow ByteView (`<= 12` B).
const VIEW_INLINE_MAX: usize = 12;

/// Computes the explicit fixed data-block size (`16 KiB..=2 MiB`) for Arrow
/// `StringViewBuilder` / `BinaryViewBuilder` when out-of-line (`> 12 B`)
/// payloads exist, or `None` when all values fit inline.
#[inline]
#[must_use]
fn view_builder_fixed_block_size(out_of_line_bytes: usize) -> Option<u32> {
    if out_of_line_bytes == 0 {
        None
    } else {
        let clamped = out_of_line_bytes.clamp(16 * 1024, 2 * 1024 * 1024);
        Some(u32::try_from(clamped).expect("clamped block size fits in u32"))
    }
}

/// Computes exact Next-Fit fixed data-block backing bytes (plus `completed`
/// `Vec<Buffer>` to `Arc<[Buffer]>` replacement overlap on `finish()`) for
/// Arrow `StringViewBuilder` / `BinaryViewBuilder` configured with
/// `.with_fixed_block_size(block_size)` over ordered payload `lengths`.
fn exact_view_builder_block_bytes(
    lengths: impl IntoIterator<Item = usize>,
    block_size: usize,
) -> usize {
    let mut total_bytes = 0usize;
    let mut blocks = 0usize;
    let mut cur_used = 0usize;
    for len in lengths {
        if len <= VIEW_INLINE_MAX {
            continue;
        }
        if cur_used == 0 || cur_used.saturating_add(len) > block_size {
            total_bytes = total_bytes.saturating_add(len.max(block_size));
            blocks = blocks.saturating_add(1);
            cur_used = if len >= block_size { 0 } else { len };
        } else {
            cur_used = cur_used.saturating_add(len);
        }
    }
    if blocks == 0 {
        return 0;
    }
    let completed_cap = blocks
        .next_power_of_two()
        .max(4)
        .saturating_mul(size_of::<arrow::buffer::Buffer>());
    total_bytes.saturating_add(completed_cap.saturating_mul(2))
}

/// Computes the total Arrow `GenericByteViewBuilder` admission bytes for `n`
/// rows with `block_bytes` of out-of-line data-block backing.
#[inline]
fn view_column_admitted_bytes(n: usize, block_bytes: usize) -> usize {
    let views = n.saturating_mul(size_of::<u128>());
    let null_buf = if n == 0 {
        0
    } else {
        n.div_ceil(8).next_multiple_of(64)
    };
    views.saturating_add(block_bytes).saturating_add(null_buf)
}

/// Builds a [`StringViewBuilder`] with bounded fixed block size derived from
/// `out_of_line_bytes`.
#[inline]
fn make_string_view_builder(capacity: usize, out_of_line_bytes: usize) -> StringViewBuilder {
    match view_builder_fixed_block_size(out_of_line_bytes) {
        Some(bs) => StringViewBuilder::with_capacity(capacity).with_fixed_block_size(bs),
        None => StringViewBuilder::with_capacity(capacity),
    }
}

/// Builds a [`BinaryViewBuilder`] with bounded fixed block size derived from
/// `out_of_line_bytes`.
#[inline]
fn make_binary_view_builder(capacity: usize, out_of_line_bytes: usize) -> BinaryViewBuilder {
    match view_builder_fixed_block_size(out_of_line_bytes) {
        Some(bs) => BinaryViewBuilder::with_capacity(capacity).with_fixed_block_size(bs),
        None => BinaryViewBuilder::with_capacity(capacity),
    }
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
/// Estimates the Arrow buffer bytes for the group-key column of `groups`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation.
fn estimate_arena_group_key_bytes(
    group_dt: &DataType,
    arena: &ByteArena,
    groups: &[MergedGroup<FusedGroupKey>],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<usize> {
    let n = groups.len();
    let bitmap_bytes = n.div_ceil(8);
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
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if let FusedGroupKey::Str(Some(s)) = g.key {
                    let len = arena.as_bytes(s).len();
                    if len > VIEW_INLINE_MAX {
                        out_of_line = out_of_line.saturating_add(len);
                    }
                }
            }
            let data_bufs = match view_builder_fixed_block_size(out_of_line) {
                Some(bs) => exact_view_builder_block_bytes(
                    groups.iter().filter_map(|g| match g.key {
                        FusedGroupKey::Str(Some(s)) => Some(arena.as_bytes(s).len()),
                        _ => None,
                    }),
                    bs as usize,
                ),
                None => 0,
            };
            view_column_admitted_bytes(n, data_bufs)
        }
        _ => n
            .saturating_mul(size_of::<i64>())
            .saturating_add(bitmap_bytes),
    };
    Ok(key_bytes)
}

/// Estimates Arrow buffer bytes for one `Partial` distinct list column across
/// `groups`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation.
fn estimate_partial_distinct_col_bytes<G: MergedGroupView>(
    item_dt: &DataType,
    d_idx: usize,
    groups: &[G],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<usize> {
    let n = groups.len();
    let bitmap_bytes = n.div_ceil(8);
    let list_offsets = n.saturating_add(1).saturating_mul(size_of::<i32>());
    let mut total_items = 0usize;
    for (i, g) in groups.iter().enumerate() {
        if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        total_items = total_items.saturating_add(g.distinct_values()[d_idx].len());
    }
    let item_bitmap = total_items.div_ceil(8);
    let item_bytes = match item_dt {
        DataType::Utf8 | DataType::Binary | DataType::LargeUtf8 | DataType::LargeBinary => {
            let mut payload = 0usize;
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                for s in &g.distinct_values()[d_idx] {
                    payload = payload.saturating_add(s.extra_heap_bytes());
                }
            }
            let offset_width = if matches!(item_dt, DataType::LargeUtf8 | DataType::LargeBinary) {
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
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                for s in &g.distinct_values()[d_idx] {
                    let len = s.extra_heap_bytes();
                    if len > VIEW_INLINE_MAX {
                        out_of_line = out_of_line.saturating_add(len);
                    }
                }
            }
            let data_bufs = match view_builder_fixed_block_size(out_of_line) {
                Some(bs) => exact_view_builder_block_bytes(
                    groups.iter().flat_map(|g| {
                        g.distinct_values()[d_idx]
                            .iter()
                            .map(DistinctScalar::extra_heap_bytes)
                    }),
                    bs as usize,
                ),
                None => 0,
            };
            view_column_admitted_bytes(total_items, data_bufs)
        }
        _ => total_items
            .saturating_mul(size_of::<u64>())
            .saturating_add(item_bitmap),
    };
    Ok(list_offsets
        .saturating_add(bitmap_bytes)
        .saturating_add(item_bytes))
}

/// Estimates Arrow output batch memory bytes for arena-keyed [`MergedGroup`]
/// rows so [`emit_merged_batch`] can pre-admit output buffers before building.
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
    if let Some((_, group_dt)) = spec.group_cols.first() {
        total = total.saturating_add(estimate_arena_group_key_bytes(
            group_dt, arena, groups, cancel,
        )?);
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
            total = total.saturating_add(estimate_partial_distinct_col_bytes(
                item_dt, d_idx, groups, cancel,
            )?);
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
#[cfg(test)]
pub(super) fn estimate_dict_merged_batch_bytes(
    spec: &FusedDistinctSpec,
    mode: AggregateOutputMode,
    dicts: &DictRegistry,
    groups: &[DictMergedGroup],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<usize> {
    estimate_dict_merged_batch_bytes_with_payloads(spec, mode, dicts, groups, cancel)
        .map(|(total, _)| total)
}

/// Estimates Arrow output bytes for one single-column dictionary group key.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation.
fn estimate_single_dict_group_col_bytes(
    logical_dt: &DataType,
    dicts: &DictRegistry,
    groups: &[DictMergedGroup],
    bitmap_bytes: usize,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<usize> {
    let n = groups.len();
    Ok(match logical_dt {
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
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if !g.key.is_null() {
                    let len = dicts.get_bytes(g.key).len();
                    if len > VIEW_INLINE_MAX {
                        out_of_line = out_of_line.saturating_add(len);
                    }
                }
            }
            let data_bufs = match view_builder_fixed_block_size(out_of_line) {
                Some(bs) => exact_view_builder_block_bytes(
                    groups
                        .iter()
                        .filter(|g| !g.key.is_null())
                        .map(|g| dicts.get_bytes(g.key).len()),
                    bs as usize,
                ),
                None => 0,
            };
            view_column_admitted_bytes(n, data_bufs)
        }
        _ => n
            .saturating_mul(size_of::<i64>())
            .saturating_add(bitmap_bytes),
    })
}

/// Estimates Arrow output batch memory bytes for [`DictMergedGroup`] rows and
/// returns `(admitted_bytes, composite_payload_bytes)` so composite
/// variable-width builders receive exact measured payload capacity.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation, or propagates lazy
/// front-coded dictionary resolution errors when sizing composite string keys.
fn estimate_dict_merged_batch_bytes_with_payloads(
    spec: &FusedDistinctSpec,
    mode: AggregateOutputMode,
    dicts: &DictRegistry,
    groups: &[DictMergedGroup],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<(usize, [usize; 2])> {
    let n = groups.len();
    if n == 0 {
        return Ok((0, [0, 0]));
    }
    let bitmap_bytes = n.div_ceil(8).next_multiple_of(64);
    let mut total = 0usize;
    let mut composite_payloads = [0usize; 2];

    if spec.group_width() == 2 {
        let mut fp_scratch = None;
        for (col_idx, (_, group_dt)) in spec.group_cols.iter().enumerate() {
            let logical_dt = match group_dt {
                DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
                other => other,
            };
            let (key_bytes, payload_bytes) = estimate_composite_group_col_bytes(
                col_idx,
                logical_dt,
                dicts,
                groups,
                bitmap_bytes,
                &mut fp_scratch,
                cancel,
            )?;
            composite_payloads[col_idx] = payload_bytes;
            total = total.saturating_add(key_bytes);
        }
    } else if let Some((_, group_dt)) = spec.group_cols.first() {
        let logical_dt = match group_dt {
            DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
            other => other,
        };
        let key_bytes =
            estimate_single_dict_group_col_bytes(logical_dt, dicts, groups, bitmap_bytes, cancel)?;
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
            total = total.saturating_add(estimate_partial_distinct_col_bytes(
                item_dt, d_idx, groups, cancel,
            )?);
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

    Ok((total, composite_payloads))
}

/// Emits a finalized or `Partial` Arrow [`RecordBatch`] from
/// [`DictMergedGroup`] rows by resolving [`DictCodeRef`] group keys directly
/// from `dicts` (zero [`ByteArena`] copies).
///
/// # Errors
/// Appends all distinct count or `Partial` list columns for `groups` into
/// `(fields, columns)`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or Arrow conversion
/// errors.
fn emit_distinct_output_columns(
    spec: &FusedDistinctSpec,
    mode: AggregateOutputMode,
    groups: &[DictMergedGroup],
    fields: &mut Vec<Field>,
    columns: &mut Vec<ArrayRef>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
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
    Ok(())
}

/// Emits one Arrow [`RecordBatch`] from dictionary-keyed [`DictMergedGroup`]
/// rows, pre-admitting output buffers against `memory_pool` before building.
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
    #[cfg(any(test, feature = "test-support"))] diagnostics: Option<
        &super::GroupedMergeDiagnostics,
    >,
) -> DataFusionResult<(RecordBatch, FusedReservation)> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let mut output_res = FusedReservation::new("FusedDistinct::emit_dict_output", memory_pool);
    let (est_bytes, composite_payloads) =
        estimate_dict_merged_batch_bytes_with_payloads(spec, mode, dicts, groups, cancel)?;
    output_res.sync_exact(est_bytes)?;

    let mut fields: Vec<Field> = Vec::new();
    let mut columns: Vec<ArrayRef> = Vec::new();

    if spec.group_width() == 2 {
        for (col_idx, (_, group_dt)) in spec.group_cols.iter().enumerate() {
            let logical_dt = match group_dt {
                DataType::Dictionary(_, val_dt) => val_dt.as_ref().clone(),
                other => other.clone(),
            };
            fields.push(Field::new(
                format!("group_key_{col_idx}"),
                logical_dt.clone(),
                true,
            ));
            let col = emit_composite_group_column(
                col_idx,
                &logical_dt,
                composite_payloads[col_idx],
                dicts,
                groups,
                cancel,
                #[cfg(any(test, feature = "test-support"))]
                diagnostics,
            )?;
            columns.push(col);
        }
    } else if let Some((_, group_dt)) = spec.group_cols.first() {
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

    emit_distinct_output_columns(spec, mode, groups, &mut fields, &mut columns, cancel)?;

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

/// Estimates `(admitted_bytes, payload_bytes)` for one column of a two-column
/// composite group key, resolving byte lengths only for surviving `groups`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation, or propagates lazy
/// front-coded dictionary resolution errors.
fn estimate_composite_group_col_bytes(
    column: usize,
    logical_dt: &DataType,
    dicts: &DictRegistry,
    groups: &[DictMergedGroup],
    bitmap_bytes: usize,
    fp_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<(usize, usize)> {
    let n = groups.len();
    let sum_bytes =
        |out_of_line_only: bool,
         fp_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>|
         -> DataFusionResult<usize> {
            let mut total = 0usize;
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if let super::CompositePart::Bytes(r) = dicts.composite(g.key).parts[column] {
                    let len = dicts.try_with_bytes(r, fp_scratch, <[u8]>::len)?;
                    if !out_of_line_only || len > VIEW_INLINE_MAX {
                        total = total.saturating_add(len);
                    }
                }
            }
            Ok(total)
        };
    Ok(match logical_dt {
        DataType::Int32 => (
            n.saturating_mul(size_of::<i32>())
                .saturating_add(bitmap_bytes),
            0,
        ),
        DataType::Utf8 | DataType::Binary => {
            let payload = sum_bytes(false, fp_scratch)?;
            let offsets = n.saturating_add(1).saturating_mul(size_of::<i32>());
            (
                payload.saturating_add(offsets).saturating_add(bitmap_bytes),
                payload,
            )
        }
        DataType::LargeUtf8 | DataType::LargeBinary => {
            let payload = sum_bytes(false, fp_scratch)?;
            let offsets = n.saturating_add(1).saturating_mul(size_of::<i64>());
            (
                payload.saturating_add(offsets).saturating_add(bitmap_bytes),
                payload,
            )
        }
        DataType::Utf8View | DataType::BinaryView => {
            let out_of_line = sum_bytes(true, fp_scratch)?;
            let data_bufs = match view_builder_fixed_block_size(out_of_line) {
                Some(bs) => {
                    let bs_usize = bs as usize;
                    let mut total_blocks = 0usize;
                    let mut blocks = 0usize;
                    let mut cur_used = 0usize;
                    for g in groups {
                        if let super::CompositePart::Bytes(r) = dicts.composite(g.key).parts[column]
                        {
                            let len = dicts.try_with_bytes(r, fp_scratch, <[u8]>::len)?;
                            if len <= VIEW_INLINE_MAX {
                                continue;
                            }
                            if cur_used == 0 || cur_used.saturating_add(len) > bs_usize {
                                total_blocks = total_blocks.saturating_add(len.max(bs_usize));
                                blocks = blocks.saturating_add(1);
                                cur_used = if len >= bs_usize { 0 } else { len };
                            } else {
                                cur_used = cur_used.saturating_add(len);
                            }
                        }
                    }
                    let completed_cap = blocks
                        .next_power_of_two()
                        .max(4)
                        .saturating_mul(size_of::<arrow::buffer::Buffer>());
                    total_blocks.saturating_add(completed_cap.saturating_mul(2))
                }
                None => 0,
            };
            (view_column_admitted_bytes(n, data_bufs), out_of_line)
        }
        _ => (
            n.saturating_mul(size_of::<i64>())
                .saturating_add(bitmap_bytes),
            0,
        ),
    })
}

/// Emits one integer composite group key column (`Int32`, `Int64`, or `UInt64`).
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or an unsupported
/// output [`DataType`], or [`DataFusionError::Internal`] on a mismatched
/// composite part or `Int32` range overflow.
fn emit_composite_int_column(
    column: usize,
    data_type: &DataType,
    dicts: &DictRegistry,
    groups: &[DictMergedGroup],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<ArrayRef> {
    let n = groups.len();
    match data_type {
        DataType::Int32 => {
            let mut b = arrow::array::Int32Builder::with_capacity(n);
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                match dicts.composite(g.key).parts[column] {
                    super::CompositePart::Null => b.append_null(),
                    super::CompositePart::Signed(v) => {
                        b.append_value(i32::try_from(v).map_err(|_| {
                            DataFusionError::Internal(format!(
                                "composite Int32 group key {v} out of range"
                            ))
                        })?);
                    }
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "unexpected composite part {other:?} for Int32 column {column}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Int64 => {
            let mut b = arrow::array::Int64Builder::with_capacity(n);
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                match dicts.composite(g.key).parts[column] {
                    super::CompositePart::Null => b.append_null(),
                    super::CompositePart::Signed(v) => b.append_value(v),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "unexpected composite part {other:?} for Int64 column {column}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::UInt64 => {
            let mut b = arrow::array::UInt64Builder::with_capacity(n);
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                match dicts.composite(g.key).parts[column] {
                    super::CompositePart::Null => b.append_null(),
                    super::CompositePart::Unsigned(v) => b.append_value(v),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "unexpected composite part {other:?} for UInt64 column {column}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported composite integer group key output type: {other:?}"
        ))),
    }
}

/// Visits every byte representative in composite `column` in group order,
/// invoking `on_item(None)` for SQL `NULL` or `on_item(Some(bytes))` while
/// resolving front-coded entries lazily.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation,
/// [`DataFusionError::Internal`] on a non-byte composite part, or propagates
/// lazy front-coded resolution errors and `on_item` failures.
fn visit_composite_bytes(
    column: usize,
    dicts: &DictRegistry,
    groups: &[DictMergedGroup],
    cancel: Option<&CancellationToken>,
    #[cfg(any(test, feature = "test-support"))] diagnostics: Option<
        &super::GroupedMergeDiagnostics,
    >,
    mut on_item: impl FnMut(Option<&[u8]>) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    let mut fp_scratch = None;
    for (i, g) in groups.iter().enumerate() {
        if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        match dicts.composite(g.key).parts[column] {
            super::CompositePart::Null => on_item(None)?,
            super::CompositePart::Bytes(r) => {
                #[cfg(any(test, feature = "test-support"))]
                if let Some(diag) = diagnostics {
                    diag.composite_winner_strings
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                dicts.try_with_bytes(r, &mut fp_scratch, |bytes| on_item(Some(bytes)))??;
            }
            other => {
                return Err(DataFusionError::Internal(format!(
                    "unexpected composite part {other:?} for byte column {column}"
                )));
            }
        }
    }
    Ok(())
}

/// Emits one grouping column (`column` in `0..2`) for composite
/// [`DictMergedGroup`] rows, resolving byte representatives only for emitted
/// winners and pre-sizing variable-width builders with measured `payload_bytes`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation, invalid UTF-8, or
/// an unsupported output [`DataType`].
fn emit_composite_group_column(
    column: usize,
    data_type: &DataType,
    payload_bytes: usize,
    dicts: &DictRegistry,
    groups: &[DictMergedGroup],
    cancel: Option<&CancellationToken>,
    #[cfg(any(test, feature = "test-support"))] diagnostics: Option<
        &super::GroupedMergeDiagnostics,
    >,
) -> DataFusionResult<ArrayRef> {
    let n = groups.len();
    macro_rules! emit_utf8 {
        ($builder:expr) => {{
            let mut b = $builder;
            visit_composite_bytes(
                column,
                dicts,
                groups,
                cancel,
                #[cfg(any(test, feature = "test-support"))]
                diagnostics,
                |opt| match opt {
                    None => {
                        b.append_null();
                        Ok(())
                    }
                    Some(bytes) => {
                        let s = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Execution(format!(
                                "invalid UTF-8 composite group key: {e}"
                            ))
                        })?;
                        b.append_value(s);
                        Ok(())
                    }
                },
            )?;
            Ok(Arc::new(b.finish()))
        }};
    }
    macro_rules! emit_bin {
        ($builder:expr) => {{
            let mut b = $builder;
            visit_composite_bytes(
                column,
                dicts,
                groups,
                cancel,
                #[cfg(any(test, feature = "test-support"))]
                diagnostics,
                |opt| match opt {
                    None => {
                        b.append_null();
                        Ok(())
                    }
                    Some(bytes) => {
                        b.append_value(bytes);
                        Ok(())
                    }
                },
            )?;
            Ok(Arc::new(b.finish()))
        }};
    }
    match data_type {
        DataType::Int32 | DataType::Int64 | DataType::UInt64 => {
            emit_composite_int_column(column, data_type, dicts, groups, cancel)
        }
        DataType::Utf8 => emit_utf8!(StringBuilder::with_capacity(n, payload_bytes)),
        DataType::LargeUtf8 => emit_utf8!(LargeStringBuilder::with_capacity(n, payload_bytes)),
        DataType::Utf8View => emit_utf8!(make_string_view_builder(n, payload_bytes)),
        DataType::Binary => emit_bin!(BinaryBuilder::with_capacity(n, payload_bytes)),
        DataType::LargeBinary => emit_bin!(LargeBinaryBuilder::with_capacity(n, payload_bytes)),
        DataType::BinaryView => emit_bin!(make_binary_view_builder(n, payload_bytes)),
        other => Err(DataFusionError::Execution(format!(
            "unsupported composite group key output type: {other:?}"
        ))),
    }
}

/// Emits the string/binary group key column directly from [`DictRegistry`] for
/// [`DictMergedGroup`] rows, polling `cancel` every 4,096 groups.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation, invalid UTF-8 in
/// string group keys, or an unsupported output [`DataType`].
/// Emits a UTF-8 or binary dictionary group key column via `emit_dict_group_key_column`.
fn emit_dict_group_key_column(
    dt: &DataType,
    dicts: &DictRegistry,
    groups: &[DictMergedGroup],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<ArrayRef> {
    let n = groups.len();
    macro_rules! build_utf8_dict {
        ($builder:expr) => {{
            let mut builder = $builder;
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
        }};
    }
    macro_rules! build_bin_dict {
        ($builder:expr) => {{
            let mut builder = $builder;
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
        }};
    }
    let view_ool = || -> usize {
        groups
            .iter()
            .filter(|g| !g.key.is_null())
            .map(|g| dicts.get_bytes(g.key).len())
            .filter(|&len| len > VIEW_INLINE_MAX)
            .sum()
    };
    match dt {
        DataType::Utf8 => build_utf8_dict!(StringBuilder::with_capacity(
            n,
            sum_dict_group_str_payload_bytes(dicts, groups, cancel)?
        )),
        DataType::LargeUtf8 => build_utf8_dict!(LargeStringBuilder::with_capacity(
            n,
            sum_dict_group_str_payload_bytes(dicts, groups, cancel)?
        )),
        DataType::Utf8View => build_utf8_dict!(make_string_view_builder(n, view_ool())),
        DataType::Binary => build_bin_dict!(BinaryBuilder::with_capacity(
            n,
            sum_dict_group_str_payload_bytes(dicts, groups, cancel)?
        )),
        DataType::LargeBinary => build_bin_dict!(LargeBinaryBuilder::with_capacity(
            n,
            sum_dict_group_str_payload_bytes(dicts, groups, cancel)?
        )),
        DataType::BinaryView => build_bin_dict!(make_binary_view_builder(n, view_ool())),
        other => Err(DataFusionError::Execution(format!(
            "unsupported dictionary group key output type: {other:?}"
        ))),
    }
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

    if let Some((_, group_dt)) = spec.group_cols.first() {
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

/// Emits a UTF-8 or binary arena-keyed group key column.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or invalid UTF-8, or
/// [`DataFusionError::Internal`] on a mismatched key variant.
fn emit_arena_bytes_group_key_column(
    dt: &DataType,
    arena: &ByteArena,
    groups: &[MergedGroup<FusedGroupKey>],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<ArrayRef> {
    let n = groups.len();
    let view_ool = || -> usize {
        groups
            .iter()
            .filter_map(|g| match g.key {
                FusedGroupKey::Str(Some(s)) => {
                    let len = arena.as_bytes(s).len();
                    (len > VIEW_INLINE_MAX).then_some(len)
                }
                _ => None,
            })
            .sum()
    };
    macro_rules! build_str_keys {
        ($builder:expr) => {{
            let mut builder = $builder;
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
        }};
    }
    macro_rules! build_binary_keys {
        ($builder:expr) => {{
            let mut builder = $builder;
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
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
        DataType::Utf8 => build_str_keys!(StringBuilder::with_capacity(
            n,
            sum_group_str_payload_bytes(arena, groups, cancel)?
        )),
        DataType::LargeUtf8 => build_str_keys!(LargeStringBuilder::with_capacity(
            n,
            sum_group_str_payload_bytes(arena, groups, cancel)?
        )),
        DataType::Utf8View => build_str_keys!(make_string_view_builder(n, view_ool())),
        DataType::Binary => build_binary_keys!(BinaryBuilder::with_capacity(
            n,
            sum_group_str_payload_bytes(arena, groups, cancel)?
        )),
        DataType::LargeBinary => build_binary_keys!(LargeBinaryBuilder::with_capacity(
            n,
            sum_group_str_payload_bytes(arena, groups, cancel)?
        )),
        DataType::BinaryView => build_binary_keys!(make_binary_view_builder(n, view_ool())),
        _ => unreachable!("matched byte group key variants"),
    }
}

/// Emits the group key column for `groups` using pre-sized Arrow builders
/// matching [`estimate_merged_batch_bytes`], polling `cancel` every 4,096 groups.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation, invalid UTF-8, or
/// unsupported group key types, or [`DataFusionError::Internal`] on mismatched
/// key variants.
fn emit_group_key_column(
    dt: &DataType,
    arena: &ByteArena,
    groups: &[MergedGroup<FusedGroupKey>],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<ArrayRef> {
    let n = groups.len();
    match dt {
        DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView => emit_arena_bytes_group_key_column(dt, arena, groups, cancel),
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

/// Emits one `Partial` `ListArray` column for UTF-8 or binary distinct items.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on invalid UTF-8 or
/// [`DataFusionError::Internal`] on scalar variant mismatches.
fn emit_partial_distinct_bytes_list<G: MergedGroupView>(
    item_dt: &DataType,
    distinct_idx: usize,
    groups: &[G],
    total_items: usize,
) -> DataFusionResult<ArrayRef> {
    let num_groups = groups.len();
    let total_payload_bytes = || -> usize {
        groups
            .iter()
            .flat_map(|g| g.distinct_values()[distinct_idx].iter())
            .map(DistinctScalar::extra_heap_bytes)
            .sum()
    };
    let view_ool = || -> usize {
        groups
            .iter()
            .flat_map(|g| g.distinct_values()[distinct_idx].iter())
            .map(DistinctScalar::extra_heap_bytes)
            .filter(|&len| len > VIEW_INLINE_MAX)
            .sum()
    };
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
        DataType::Utf8 => build_str_list!(StringBuilder::with_capacity(
            total_items,
            total_payload_bytes()
        )),
        DataType::LargeUtf8 => build_str_list!(LargeStringBuilder::with_capacity(
            total_items,
            total_payload_bytes()
        )),
        DataType::Utf8View => build_str_list!(make_string_view_builder(total_items, view_ool())),
        DataType::Binary => build_bin_list!(BinaryBuilder::with_capacity(
            total_items,
            total_payload_bytes()
        )),
        DataType::LargeBinary => build_bin_list!(LargeBinaryBuilder::with_capacity(
            total_items,
            total_payload_bytes()
        )),
        DataType::BinaryView => build_bin_list!(make_binary_view_builder(total_items, view_ool())),
        _ => unreachable!("matched byte partial distinct list variants"),
    }
}

/// Emits one `Partial` `ListArray` column holding the deduplicated distinct
/// values for `distinct_idx` per group, preserving exact admitted Arrow element
/// types (narrow integers, dates/timestamps, and string/binary view/large types).
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] for unsupported item types or invalid
/// UTF-8, or [`DataFusionError::Internal`] on scalar variant mismatches.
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
    if matches!(
        item_dt,
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    ) {
        return emit_partial_distinct_bytes_list(item_dt, distinct_idx, groups, total_items);
    }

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
                    builder.values().append_value($convert(*v)?);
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
    let narrow_err = |ty: &str| DataFusionError::Internal(format!("{ty} distinct overflow"));
    match item_dt {
        DataType::Int8 => build_prim_list!(Int8Type, I32, |v: i32| i8::try_from(v)
            .map_err(|_| narrow_err("i8"))),
        DataType::Int16 => build_prim_list!(Int16Type, I32, |v: i32| i16::try_from(v)
            .map_err(|_| narrow_err("i16"))),
        DataType::Int32 => build_prim_list!(Int32Type, I32, Ok::<_, DataFusionError>),
        DataType::UInt8 => build_prim_list!(UInt8Type, I32, |v: i32| u8::try_from(v)
            .map_err(|_| narrow_err("u8"))),
        DataType::UInt16 => build_prim_list!(UInt16Type, I32, |v: i32| u16::try_from(v)
            .map_err(|_| narrow_err("u16"))),
        DataType::Date32 => build_prim_list!(Date32Type, I32, Ok::<_, DataFusionError>),
        DataType::Int64 => build_prim_list!(Int64Type, I64, Ok::<_, DataFusionError>),
        DataType::UInt32 => build_prim_list!(UInt32Type, I64, |v: i64| u32::try_from(v)
            .map_err(|_| narrow_err("u32"))),
        DataType::Date64 => build_prim_list!(Date64Type, I64, Ok::<_, DataFusionError>),
        DataType::Timestamp(TimeUnit::Second, _) => build_ts_list!(TimestampSecondType),
        DataType::Timestamp(TimeUnit::Millisecond, _) => build_ts_list!(TimestampMillisecondType),
        DataType::Timestamp(TimeUnit::Microsecond, _) => build_ts_list!(TimestampMicrosecondType),
        DataType::Timestamp(TimeUnit::Nanosecond, _) => build_ts_list!(TimestampNanosecondType),
        DataType::UInt64 => build_prim_list!(UInt64Type, U64, Ok::<_, DataFusionError>),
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
