/// Returns the decoded byte width of a fixed-width Arrow [`DataType`], or
/// `None` for variable-width / nested types.
fn arrow_fixed_byte_width(dt: &DataType) -> Option<usize> {
    match dt {
        DataType::Int8 | DataType::UInt8 => Some(1),
        DataType::Int16 | DataType::UInt16 | DataType::Float16 => Some(2),
        DataType::Int32
        | DataType::UInt32
        | DataType::Float32
        | DataType::Date32
        | DataType::Time32(_) => Some(4),
        DataType::Int64
        | DataType::UInt64
        | DataType::Float64
        | DataType::Date64
        | DataType::Time64(_)
        | DataType::Timestamp(_, _)
        | DataType::Duration(_) => Some(8),
        DataType::Decimal128(_, _) | DataType::Interval(_) => Some(16),
        DataType::Decimal256(_, _) => Some(32),
        DataType::FixedSizeBinary(w) => usize::try_from(*w).ok(),
        _ => None,
    }
}

/// Extracts a non-negative `usize` from a primitive Vortex [`vortex::scalar::Scalar`].
fn scalar_as_usize(scalar: &vortex::scalar::Scalar) -> Option<usize> {
    let prim = scalar.as_primitive_opt()?;
    match prim.ptype() {
        PType::U8 => prim.as_::<u8>().map(usize::from),
        PType::U16 => prim.as_::<u16>().map(usize::from),
        PType::U32 => prim.as_::<u32>().and_then(|v| usize::try_from(v).ok()),
        PType::U64 => prim.as_::<u64>().and_then(|v| usize::try_from(v).ok()),
        PType::I8 => prim.as_::<i8>().and_then(|v| usize::try_from(v).ok()),
        PType::I16 => prim.as_::<i16>().and_then(|v| usize::try_from(v).ok()),
        PType::I32 => prim.as_::<i32>().and_then(|v| usize::try_from(v).ok()),
        PType::I64 => prim.as_::<i64>().and_then(|v| usize::try_from(v).ok()),
        _ => None,
    }
}

/// Computes the maximum non-negative integer value stored in a decoded Vortex
/// primitive array without allocating.
fn max_primitive_uint_value(prim: &ArrayView<'_, Primitive>) -> Option<usize> {
    match prim.ptype() {
        PType::U8 => Some(
            prim.as_slice::<u8>()
                .iter()
                .copied()
                .max()
                .map_or(0, usize::from),
        ),
        PType::U16 => Some(
            prim.as_slice::<u16>()
                .iter()
                .copied()
                .max()
                .map_or(0, usize::from),
        ),
        PType::U32 => Some(
            prim.as_slice::<u32>()
                .iter()
                .copied()
                .max()
                .map_or(0, |v| usize::try_from(v).unwrap_or(usize::MAX)),
        ),
        PType::U64 => Some(
            prim.as_slice::<u64>()
                .iter()
                .copied()
                .max()
                .map_or(0, |v| usize::try_from(v).unwrap_or(usize::MAX)),
        ),
        PType::I8 => Some(
            prim.as_slice::<i8>()
                .iter()
                .copied()
                .max()
                .map_or(0, |v| usize::try_from(v.max(0)).unwrap_or(0)),
        ),
        PType::I16 => Some(
            prim.as_slice::<i16>()
                .iter()
                .copied()
                .max()
                .map_or(0, |v| usize::try_from(v.max(0)).unwrap_or(0)),
        ),
        PType::I32 => Some(
            prim.as_slice::<i32>()
                .iter()
                .copied()
                .max()
                .map_or(0, |v| usize::try_from(v.max(0)).unwrap_or(0)),
        ),
        PType::I64 => Some(
            prim.as_slice::<i64>()
                .iter()
                .copied()
                .max()
                .map_or(0, |v| usize::try_from(v.max(0)).unwrap_or(0)),
        ),
        _ => None,
    }
}

/// Computes an upper bound on the maximum non-negative integer value stored in
/// a FastLanes `BitPacked` array (including any out-of-band patches).
fn max_bitpacked_uint_value(bp: &ArrayView<'_, BitPacked>) -> Option<usize> {
    let bw = match bp.bit_widths() {
        BitWidthsView::Global(w) => usize::from(w),
        BitWidthsView::Blocked(block_ends) => {
            // Each 1,024-element block of bit width `w` occupies `w * 128` bytes.
            let bytes_per_bit = FL_CHUNK_SIZE / 8;
            let max_block_bytes = match unwrap_shared(block_ends.clone()).as_opt::<Primitive>() {
                Some(prim) if prim.ptype() == PType::U32 => prim
                    .as_slice::<u32>()
                    .windows(2)
                    .map(|w| usize::try_from(w[1].saturating_sub(w[0])).unwrap_or(usize::MAX))
                    .max()
                    .unwrap_or(0),
                Some(prim) if prim.ptype() == PType::U64 => prim
                    .as_slice::<u64>()
                    .windows(2)
                    .map(|w| usize::try_from(w[1].saturating_sub(w[0])).unwrap_or(usize::MAX))
                    .max()
                    .unwrap_or(0),
                _ => return None,
            };
            max_block_bytes.div_ceil(bytes_per_bit)
        }
    };
    let unpatched_max = if bw == 0 {
        0
    } else if bw >= usize::BITS as usize {
        usize::MAX
    } else {
        (1usize << bw) - 1
    };
    if let Some(patches) = bp.patches() {
        let patch_max = max_vortex_uint_value(patches.values())?;
        return Some(unpatched_max.max(patch_max));
    }
    Some(unpatched_max)
}

/// Computes an `O(len)` (or `O(1)` for `BitPacked`/`FoR`/`Constant`) upper
/// bound on the maximum non-negative integer value stored in `arr`, without
/// decoding the array.
///
/// Returns `None` when `arr` uses an unsupported encoding.
fn max_vortex_uint_value(arr: &VortexArrayRef) -> Option<usize> {
    if arr.is_empty() {
        return Some(0);
    }
    let unwrapped = unwrap_shared(arr.clone());
    if let Some(prim) = unwrapped.as_opt::<Primitive>() {
        return max_primitive_uint_value(&prim);
    }
    if let Some(constant) = unwrapped.as_opt::<Constant>() {
        return scalar_as_usize(constant.scalar());
    }
    if let Some(bp) = unwrapped.as_opt::<BitPacked>() {
        return max_bitpacked_uint_value(&bp);
    }
    if let Some(for_arr) = unwrapped.as_opt::<FoR>() {
        let ref_val = match for_arr.references() {
            FoRReferences::Global(scalar) => scalar_as_usize(scalar)?,
            FoRReferences::Blocked(refs_arr) => max_vortex_uint_value(refs_arr)?,
        };
        let enc_max = max_vortex_uint_value(for_arr.encoded())?;
        return Some(ref_val.saturating_add(enc_max));
    }
    if let Some(rle) = unwrapped.as_opt::<RLE>() {
        return max_vortex_uint_value(rle.values());
    }
    if let Some(dict) = unwrapped.as_opt::<Dict>() {
        return max_vortex_uint_value(dict.values());
    }
    if let Some(slice) = unwrapped.as_opt::<Slice>() {
        return max_vortex_uint_value(slice.child());
    }
    if let Some(ext) = unwrapped.as_opt::<Extension>() {
        return max_vortex_uint_value(ext.storage_array());
    }
    if let Some(chunked) = unwrapped.as_opt::<Chunked>() {
        let mut max_val = 0usize;
        for chunk in chunked.chunks() {
            max_val = max_val.max(max_vortex_uint_value(&chunk)?);
        }
        return Some(max_val);
    }
    None
}

/// Computes a strict upper bound on the maximum consecutive difference
/// `offsets[i + 1] - offsets[i]` of a monotonically non-decreasing integer
/// offset array without decoding it.
///
/// Handles `Primitive`, global-reference `FoR`, `Constant`, `Slice`, and
/// FastLanes `Delta` (combining `deltas()` for within-stripe steps and
/// `max_vortex_offset_diff(bases())` for stripe/chunk boundaries).
fn max_vortex_offset_diff(offsets: &VortexArrayRef) -> Option<usize> {
    if offsets.len() < 2 {
        return Some(0);
    }
    let unwrapped = unwrap_shared(offsets.clone());
    if let Some(slice) = unwrapped.as_opt::<Slice>() {
        return max_vortex_offset_diff(slice.child());
    }
    if let Some(for_arr) = unwrapped.as_opt::<FoR>()
        && for_arr.references().is_global()
    {
        return max_vortex_offset_diff(for_arr.encoded());
    }
    if unwrapped.as_opt::<Constant>().is_some() {
        return Some(0);
    }
    if let Some(prim) = unwrapped.as_opt::<Primitive>() {
        return match prim.ptype() {
            PType::U8 => Some(
                prim.as_slice::<u8>()
                    .windows(2)
                    .map(|w| usize::from(w[1].saturating_sub(w[0])))
                    .max()
                    .unwrap_or(0),
            ),
            PType::U16 => Some(
                prim.as_slice::<u16>()
                    .windows(2)
                    .map(|w| usize::from(w[1].saturating_sub(w[0])))
                    .max()
                    .unwrap_or(0),
            ),
            PType::U32 => Some(
                prim.as_slice::<u32>()
                    .windows(2)
                    .map(|w| usize::try_from(w[1].saturating_sub(w[0])).unwrap_or(usize::MAX))
                    .max()
                    .unwrap_or(0),
            ),
            PType::U64 => Some(
                prim.as_slice::<u64>()
                    .windows(2)
                    .map(|w| usize::try_from(w[1].saturating_sub(w[0])).unwrap_or(usize::MAX))
                    .max()
                    .unwrap_or(0),
            ),
            PType::I32 => Some(
                prim.as_slice::<i32>()
                    .windows(2)
                    .map(|w| usize::try_from(w[1].saturating_sub(w[0]).max(0)).unwrap_or(0))
                    .max()
                    .unwrap_or(0),
            ),
            PType::I64 => Some(
                prim.as_slice::<i64>()
                    .windows(2)
                    .map(|w| usize::try_from(w[1].saturating_sub(w[0]).max(0)).unwrap_or(0))
                    .max()
                    .unwrap_or(0),
            ),
            _ => None,
        };
    }
    if let Some(delta) = unwrapped.as_opt::<Delta>() {
        let max_delta = max_vortex_uint_value(delta.deltas())?;
        let max_base_diff = max_vortex_offset_diff(delta.bases())?;
        return Some(max_delta.max(max_base_diff));
    }
    None
}

/// Computes a strict `O(dict_len)` upper bound on the maximum single-element
/// decoded payload width (in bytes) across `values`.
///
/// Used by [`estimate_vortex_decoded_array_bytes`] when expanding a Vortex
/// `Dict` into a flat Arrow column so skewed dictionaries (for example,
/// 65,536 rows selecting mostly one 4 KiB entry out of 256) never under-admit
/// before `execute_arrow`.
///
/// For `VarBinView`, `VarBin`, `OnPair`, `Constant`, `Slice`,
/// `Extension`, nested `Dict`, and `Chunked` value arrays this inspects
/// per-entry lengths directly without decoding or allocating. For truly opaque
/// value encodings where per-entry lengths cannot be read without decoding, it
/// falls back to `vals_decoded`, which is a mathematical upper bound on any
/// single entry.
fn max_vortex_value_bytes(
    values: &VortexArrayRef,
    target_dt: &DataType,
    vals_decoded: usize,
) -> usize {
    if values.is_empty() {
        return 0;
    }
    if let Some(w) = arrow_fixed_byte_width(target_dt) {
        return w;
    }
    if matches!(target_dt, DataType::Boolean) {
        return 1;
    }
    let unwrapped = unwrap_shared(values.clone());
    if let Some(slice) = unwrapped.as_opt::<Slice>() {
        return max_vortex_value_bytes(slice.child(), target_dt, vals_decoded);
    }
    if let Some(ext) = unwrapped.as_opt::<Extension>() {
        return max_vortex_value_bytes(ext.storage_array(), target_dt, vals_decoded);
    }
    if let Some(inner_dict) = unwrapped.as_opt::<Dict>() {
        return max_vortex_value_bytes(inner_dict.values(), target_dt, vals_decoded);
    }
    if let Some(vbv) = unwrapped.as_opt::<VarBinView>() {
        return vbv
            .views()
            .iter()
            .map(|v| usize::try_from(v.len()).unwrap_or(usize::MAX))
            .max()
            .unwrap_or(0);
    }
    if let Some(onpair) = unwrapped.as_opt::<OnPair>()
        && let Some(max_len) = max_vortex_uint_value(onpair.uncompressed_lengths())
    {
        return max_len;
    }
    if let Some(vb) = unwrapped.as_opt::<VarBin>()
        && let Some(max_diff) = max_vortex_offset_diff(vb.offsets())
    {
        return max_diff;
    }
    if let Some(constant) = unwrapped.as_opt::<Constant>() {
        let scalar = constant.scalar();
        return match target_dt {
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => scalar
                .as_utf8_opt()
                .and_then(|s| s.value())
                .map_or(0, |v| v.len()),
            DataType::Binary | DataType::LargeBinary | DataType::BinaryView => scalar
                .as_binary_opt()
                .and_then(|b| b.value())
                .map_or(0, vortex::buffer::Buffer::len),
            _ => vals_decoded,
        };
    }
    if let Some(chunked) = unwrapped.as_opt::<Chunked>() {
        return chunked
            .chunks()
            .iter()
            .map(|c| {
                let c_decoded = estimate_vortex_decoded_array_bytes(c, target_dt, c.len());
                max_vortex_value_bytes(c, target_dt, c_decoded)
            })
            .max()
            .unwrap_or(0);
    }
    vals_decoded
}

/// Estimates decoded Arrow buffer bytes for a `Constant` Vortex array.
fn estimate_constant_decoded_bytes(
    constant: &ArrayView<'_, Constant>,
    target_dt: &DataType,
    row_count: usize,
    validity_bytes: usize,
    encoded_bytes: usize,
) -> usize {
    let scalar = constant.scalar();
    let payload = if let Some(w) = arrow_fixed_byte_width(target_dt) {
        row_count.saturating_mul(w)
    } else if matches!(target_dt, DataType::Boolean) {
        row_count.div_ceil(8)
    } else {
        let elem_bytes = match target_dt {
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => scalar
                .as_utf8_opt()
                .and_then(|s| s.value())
                .map_or(0, |v| v.len()),
            DataType::Binary | DataType::LargeBinary | DataType::BinaryView => scalar
                .as_binary_opt()
                .and_then(|b| b.value())
                .map_or(0, vortex::buffer::Buffer::len),
            _ => 16,
        };
        row_count
            .saturating_mul(elem_bytes)
            .saturating_add(row_count.saturating_mul(16))
    };
    payload.saturating_add(validity_bytes).max(encoded_bytes)
}

/// Estimates decoded Arrow buffer bytes for a `Dict` Vortex array.
fn estimate_dict_decoded_bytes(
    dict: &ArrayView<'_, Dict>,
    target_dt: &DataType,
    row_count: usize,
    validity_bytes: usize,
    encoded_bytes: usize,
) -> usize {
    let codes = dict.codes();
    let values = dict.values();
    if let DataType::Dictionary(key_dt, val_dt) = target_dt {
        let codes_bytes = estimate_vortex_decoded_array_bytes(codes, key_dt, row_count);
        let vals_bytes = estimate_vortex_decoded_array_bytes(values, val_dt, values.len());
        return codes_bytes
            .saturating_add(vals_bytes)
            .saturating_add(validity_bytes)
            .max(encoded_bytes);
    }
    // Expanding a dictionary into a flat Arrow column can materialize up to
    // `row_count * max_value_bytes` payload bytes plus Arrow view/offset
    // buffers and validity bitmap.
    let vals_decoded = estimate_vortex_decoded_array_bytes(values, target_dt, values.len());
    if let Some(w) = arrow_fixed_byte_width(target_dt) {
        return row_count
            .saturating_mul(w)
            .saturating_add(validity_bytes)
            .max(vals_decoded)
            .max(encoded_bytes);
    }
    if matches!(target_dt, DataType::Boolean) {
        return row_count
            .div_ceil(8)
            .saturating_add(validity_bytes)
            .max(vals_decoded)
            .max(encoded_bytes);
    }
    // Arrow `Utf8View` / `BinaryView` shares `dict.values()` data buffers
    // zero-copy via `take_varbinview` and only allocates 16 B/row views plus
    // validity, never duplicating payload bytes per row.
    if matches!(target_dt, DataType::Utf8View | DataType::BinaryView) {
        return vals_decoded
            .saturating_add(row_count.saturating_mul(16))
            .saturating_add(validity_bytes)
            .max(encoded_bytes);
    }
    let max_val_bytes = max_vortex_value_bytes(values, target_dt, vals_decoded);
    row_count
        .saturating_mul(max_val_bytes)
        .saturating_add(row_count.saturating_mul(16))
        .saturating_add(validity_bytes)
        .max(vals_decoded)
        .max(encoded_bytes)
}

/// Estimates a conservative decoded Arrow buffer upper bound in bytes for a
/// single Vortex array converted to `target_dt` over `row_count` rows, BEFORE
/// `execute_arrow` allocates.
///
/// Accounts for compressed encodings whose encoded `nbytes()` is far smaller
/// than their decoded Arrow representation (`Constant`, `Dict`, `BitPacked`,
/// `RLE`, `FoR`, `Chunked`, `Struct`), returning at least
/// `array.nbytes()`.
pub(super) fn estimate_vortex_decoded_array_bytes(
    array: &VortexArrayRef,
    target_dt: &DataType,
    row_count: usize,
) -> usize {
    let unwrapped = unwrap_shared(array.clone());
    let encoded_bytes = usize::try_from(unwrapped.nbytes()).unwrap_or(usize::MAX);
    let validity_bytes = row_count.div_ceil(8);

    if let Some(chunked) = unwrapped.as_opt::<Chunked>() {
        let mut total = 0usize;
        for chunk in chunked.chunks() {
            let chunk_rows = chunk.len().min(row_count);
            total = total.saturating_add(estimate_vortex_decoded_array_bytes(
                &chunk, target_dt, chunk_rows,
            ));
        }
        return total.max(encoded_bytes);
    }

    if let Some(struct_arr) = unwrapped.as_opt::<VortexStruct>()
        && let DataType::Struct(fields) = target_dt
    {
        let mut total = validity_bytes;
        for (field_arr, field) in struct_arr.iter_unmasked_fields().zip(fields.iter()) {
            total = total.saturating_add(estimate_vortex_decoded_array_bytes(
                field_arr,
                field.data_type(),
                row_count,
            ));
        }
        return total.max(encoded_bytes);
    }

    if let Some(constant) = unwrapped.as_opt::<Constant>() {
        return estimate_constant_decoded_bytes(
            &constant,
            target_dt,
            row_count,
            validity_bytes,
            encoded_bytes,
        );
    }

    if let Some(dict) = unwrapped.as_opt::<Dict>() {
        return estimate_dict_decoded_bytes(
            &dict,
            target_dt,
            row_count,
            validity_bytes,
            encoded_bytes,
        );
    }

    let logical_dt = match target_dt {
        DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
        other => other,
    };
    if let Some(w) = arrow_fixed_byte_width(logical_dt) {
        return row_count
            .saturating_mul(w)
            .saturating_add(validity_bytes)
            .max(encoded_bytes);
    }
    match logical_dt {
        DataType::Boolean => row_count
            .div_ceil(8)
            .saturating_add(validity_bytes)
            .max(encoded_bytes),
        DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView => encoded_bytes
            .saturating_mul(8)
            .saturating_add(row_count.saturating_mul(16))
            .saturating_add(validity_bytes),
        _ => encoded_bytes
            .max(row_count.saturating_mul(16))
            .saturating_add(validity_bytes),
    }
}

/// Converts one [`VortexScanBatch`] into an Arrow [`RecordBatch`] matching
/// `raw_schema`, returning `Ok(None)` for empty batches.
///
/// Callers must pre-admit a decoded-size upper bound against
/// [`FusedReservation`] before calling this helper and reconcile the live
/// reservation to `batch.get_array_memory_size()` while the returned batch
/// remains alive.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if Vortex Arrow execution or batch
/// construction fails.
pub(super) fn scan_batch_to_record_batch(
    batch: VortexScanBatch,
    raw_schema: &SchemaRef,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<Option<RecordBatch>> {
    match batch {
        VortexScanBatch::Arrow(rb) => Ok((rb.num_rows() > 0).then_some(rb)),
        VortexScanBatch::Vortex(arr) => {
            if arr.is_empty() {
                return Ok(None);
            }
            let target_field = arrow::datatypes::Field::new(
                "root",
                DataType::Struct(raw_schema.fields().clone()),
                false,
            );
            let arrow_arr = arr
                .execute_arrow(Some(&target_field), ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let struct_arr = arrow_arr
                .as_any()
                .downcast_ref::<StructArray>()
                .ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "expected StructArray from Vortex scan batch, got {:?}",
                        arrow_arr.data_type()
                    ))
                })?;
            let rb = RecordBatch::try_new(Arc::clone(raw_schema), struct_arr.columns().to_vec())
                .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
            Ok((rb.num_rows() > 0).then_some(rb))
        }
    }
}

/// Optional opt-in (`WYRD_ORACLE_WORK_DIAGNOSTICS=1`) counters exposing
/// distinct pair emissions, partition skew, routing, and retry counts.
#[derive(Clone)]
struct DistinctDiagCounters {
    emitted_pairs: datafusion::physical_plan::metrics::Count,
    v2_emitted_pairs: datafusion::physical_plan::metrics::Count,
    v2_emitted_pair_bytes: datafusion::physical_plan::metrics::Count,
    v2_owner_splits: datafusion::physical_plan::metrics::Count,
    v2_pool_growths: datafusion::physical_plan::metrics::Count,
    max_partition_records: datafusion::physical_plan::metrics::Count,
    group_routed: datafusion::physical_plan::metrics::Count,
    resplit_triggered: datafusion::physical_plan::metrics::Count,
    bounded_insert_failures: datafusion::physical_plan::metrics::Count,
    subdivision_retries: datafusion::physical_plan::metrics::Count,
    region_growth_retries: datafusion::physical_plan::metrics::Count,
}

impl DistinctDiagCounters {
    fn register(metrics: &ExecutionPlanMetricsSet, partition: usize) -> Self {
        use crate::diagnostics::v2_metrics;
        Self {
            emitted_pairs: MetricBuilder::new(metrics).counter("distinct_emitted_pairs", partition),
            v2_emitted_pairs: MetricBuilder::new(metrics)
                .counter(v2_metrics::EXEC_EMITTED_PAIRS, partition),
            v2_emitted_pair_bytes: MetricBuilder::new(metrics)
                .counter(v2_metrics::EXEC_EMITTED_PAIR_BYTES, partition),
            v2_owner_splits: MetricBuilder::new(metrics)
                .counter(v2_metrics::EXEC_OWNER_SPLITS, partition),
            v2_pool_growths: MetricBuilder::new(metrics)
                .counter(v2_metrics::EXEC_POOL_GROWTHS, partition),
            max_partition_records: MetricBuilder::new(metrics)
                .counter("distinct_max_partition_records", partition),
            group_routed: MetricBuilder::new(metrics).counter("distinct_group_routed", partition),
            resplit_triggered: MetricBuilder::new(metrics)
                .counter("distinct_resplit_triggered", partition),
            bounded_insert_failures: MetricBuilder::new(metrics)
                .counter("distinct_bounded_insert_failures", partition),
            subdivision_retries: MetricBuilder::new(metrics)
                .counter("distinct_subdivision_retries", partition),
            region_growth_retries: MetricBuilder::new(metrics)
                .counter("distinct_region_growth_retries", partition),
        }
    }

    fn flush_from(&self, exec_metrics: &DistinctExecutionMetrics, pair_record_bytes: usize) {
        let (emitted, max_part, group_routed, resplit, fail, sub, growth) =
            exec_metrics.work_diag_counts();
        let sat = |v: u64| usize::try_from(v).unwrap_or(usize::MAX);
        self.emitted_pairs.add(sat(emitted));
        self.v2_emitted_pairs.add(sat(emitted));
        self.v2_emitted_pair_bytes
            .add(sat(emitted.saturating_mul(pair_record_bytes as u64)));
        self.v2_owner_splits.add(sat(resplit));
        self.v2_pool_growths.add(sat(growth));
        self.max_partition_records.add(sat(max_part));
        self.group_routed.add(sat(group_routed));
        self.resplit_triggered.add(sat(resplit));
        self.bounded_insert_failures.add(sat(fail));
        self.subdivision_retries.add(sat(sub));
        self.region_growth_retries.add(sat(growth));
    }
}

/// Per-partition substrate diagnostic counter handles emitted by
/// [`FusedDistinctRidersExec`].
#[derive(Clone)]
struct DistinctSubstrateMetrics {
    /// Input rows read across workers before selection/filter masks.
    input_rows: datafusion::physical_plan::metrics::Count,
    /// Storage files opened across workers.
    files_opened: datafusion::physical_plan::metrics::Count,
    /// Physical scans built across workers.
    scans_built: datafusion::physical_plan::metrics::Count,
    /// Column segments scanned across workers.
    segments_scanned: datafusion::physical_plan::metrics::Count,
    /// Scheduled storage bytes scanned across workers.
    bytes_read: datafusion::physical_plan::metrics::Count,
    /// Dictionary entry hashes computed across workers.
    hashes_computed: datafusion::physical_plan::metrics::Count,
    /// Full dictionary slices materialized across workers.
    dict_slices: datafusion::physical_plan::metrics::Count,
    /// Query-arena bytes copied/allocated on fallback paths across workers.
    arena_copied_bytes: datafusion::physical_plan::metrics::Count,
    /// Optional work diagnostic: prepared 1,024-row tiles decoded.
    prepared_tiles_consumed: Option<datafusion::physical_plan::metrics::Count>,
    /// Optional work diagnostic: generic Arrow fallback spans decoded.
    generic_decode_spans: Option<datafusion::physical_plan::metrics::Count>,
    /// Optional work diagnostic: rows evaluated via string fallback.
    full_string_fallback_rows: Option<datafusion::physical_plan::metrics::Count>,
    /// Nanoseconds spent in ingest (allocated only when `work_diagnostics_enabled()`).
    ingest_ns: Option<datafusion::physical_plan::metrics::Count>,
    /// Nanoseconds spent in merge (allocated only when `work_diagnostics_enabled()`).
    merge_ns: Option<datafusion::physical_plan::metrics::Count>,
    /// Optional opt-in counters for distinct routing, emissions, and retries.
    diag_counters: Option<DistinctDiagCounters>,
    /// Optional opt-in distinct telemetry collector (allocated only when work
    /// diagnostics are enabled or in unit tests).
    exec_metrics: Option<Arc<DistinctExecutionMetrics>>,
}

/// Estimates conservative heap bytes needed for `coalesce_full_file_ranges`
/// temporary tables, coalesced output `PartitionedFile` clones, and per-group
/// routing vectors so [`execute_distinct_riders_scan`] pre-admits on the query
/// `MemoryPool` before allocating.
fn estimate_distinct_coalesce_sched_bytes(file_groups: &[FileGroup]) -> usize {
    let mut total_files = 0_usize;
    let mut owned_bytes = 0_usize;
    for fg in file_groups {
        for f in fg.files() {
            total_files = total_files.saturating_add(1);
            owned_bytes = owned_bytes
                .saturating_add(f.object_meta.location.as_ref().len())
                .saturating_add(f.object_meta.e_tag.as_ref().map_or(0, String::len))
                .saturating_add(f.object_meta.version.as_ref().map_or(0, String::len))
                .saturating_add(f.partition_values.len().saturating_mul(
                    size_of::<datafusion::scalar::ScalarValue>().saturating_add(32),
                ));
        }
    }
    let entries_bytes = total_files.saturating_mul(size_of::<(usize, usize)>());
    let by_path_bytes = total_files.saturating_mul(
        size_of::<&str>()
            .saturating_add(size_of::<Vec<usize>>())
            .saturating_add(size_of::<usize>())
            .saturating_add(24),
    );
    let actions_bytes = total_files;
    let out_bytes = total_files
        .saturating_mul(size_of::<(usize, PartitionedFile)>())
        .saturating_add(owned_bytes);
    let routing_outer_bytes = file_groups
        .len()
        .saturating_mul(size_of::<Vec<PartitionedFile>>());
    let routing_inner_bytes = total_files
        .saturating_mul(2)
        .saturating_mul(size_of::<(usize, PartitionedFile)>());
    entries_bytes
        .saturating_add(by_path_bytes)
        .saturating_add(actions_bytes)
        .saturating_add(out_bytes)
        .saturating_add(routing_outer_bytes)
        .saturating_add(routing_inner_bytes)
}

/// Estimates retained heap bytes for a `Vec<(usize, PartitionedFile)>` queue
/// (backing capacity plus owned `PartitionedFile` metadata).
fn estimate_retained_file_queue_bytes(
    files: &[(usize, PartitionedFile)],
    capacity: usize,
) -> usize {
    let owned_bytes: usize =
        files.iter().fold(0_usize, |acc, (_, f)| {
            acc.saturating_add(f.object_meta.location.as_ref().len())
                .saturating_add(f.object_meta.e_tag.as_ref().map_or(0, String::len))
                .saturating_add(f.object_meta.version.as_ref().map_or(0, String::len))
                .saturating_add(f.partition_values.len().saturating_mul(
                    size_of::<datafusion::scalar::ScalarValue>().saturating_add(32),
                ))
        });
    capacity
        .saturating_mul(size_of::<(usize, PartitionedFile)>())
        .saturating_add(owned_bytes)
}

/// Cost ratio (in tenths) of Round-2 accumulator re-sink work relative to
/// Round-1 distinct pair work used by group-vs-pair partition routing.
const GROUP_ROUTE_RESINK_X10: u64 = 66;

/// Tabulated `round(b * ln(2) * 2^16)` for partition exponents `b = 0..=20`.
const GROUP_ROUTE_LN_P_Q16: [u64; 21] = [
    0, 45_426, 90_852, 136_278, 181_704, 227_130, 272_557, 317_983, 363_409, 408_835, 454_261,
    499_687, 545_113, 590_539, 635_965, 681_391, 726_817, 772_244, 817_670, 863_096, 908_522,
];

/// Returns `true` when `groups` balanced groups across `2^bits` partitions and
/// `rows` estimated input rows pay off for one-round group-hash routing rather
/// than pair-hash two-stage routing.
#[must_use]
fn should_route_by_group(groups: u64, bits: u8, rows: u64, parallel: bool) -> bool {
    if groups == 0 {
        return false;
    }
    if !parallel {
        return true;
    }
    let b = bits.min(20);
    let p = 1_u128 << b;
    let g = u128::from(groups);
    let n = u128::from(rows);
    let ln = u128::from(GROUP_ROUTE_LN_P_Q16[usize::from(b)]);
    let r2 = u128::from(GROUP_ROUTE_RESINK_X10 * GROUP_ROUTE_RESINK_X10);
    if rows == 0 || g.saturating_mul(p) >= n {
        200 * p * ln <= (r2 * g) << 16
    } else {
        (200 * ln).saturating_mul(n.saturating_mul(n))
            <= (r2 << 16)
                .saturating_mul(g.saturating_mul(g))
                .saturating_mul(g)
                .saturating_mul(p)
    }
}

/// Returns `true` when group-hash routing remains profitable even with a
/// heavy group holding `top_q16` (`2^-16` units, `0` = unknown) of `rows`.
#[must_use]
fn should_route_by_group_skewed(
    groups: u64,
    bits: u8,
    rows: u64,
    parallel: bool,
    top_q16: u32,
) -> bool {
    if !should_route_by_group(groups, bits, rows, parallel) {
        return false;
    }
    if !parallel || top_q16 == 0 {
        return true;
    }
    let p = 1_u128 << bits.min(20);
    let load = u128::from(top_q16).min(1 << 16) * p;
    if load <= (1 << 16) {
        return true;
    }
    let excess = load - (1 << 16);
    let g = u128::from(groups);
    let n = u128::from(rows);
    let resink = u128::from(GROUP_ROUTE_RESINK_X10) << 16;
    if rows == 0 || g.saturating_mul(p) >= n {
        10 * excess <= resink
    } else {
        (10 * excess).saturating_mul(n) <= resink.saturating_mul(g).saturating_mul(p)
    }
}

/// Memory-admitted execution plan for one [`execute_distinct_riders_scan`]
/// invocation, holding live scheduler and coalesced-queue reservations until
/// worker drain completes.
struct PreparedDistinctScan {
    /// Physical distinct+rider specification.
    spec: Arc<FusedDistinctRidersSpec>,
    /// Query memory pool.
    pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    /// Optional attempt cancellation token.
    attempt_cancel: Option<CancellationToken>,
    /// Configured target parallelism (`>= 1`).
    target_partitions: usize,
    /// Effective Top-K pushdown specification (`None` in `Partial` mode).
    effective_top_k: Option<DistinctTopKSpec>,
    /// Optional single-partition file-group filter in `Partial` mode.
    partition_filter: Option<usize>,
    /// Optional column index eligible for whole-file full-dictionary admission.
    full_dict_col_idx: Option<usize>,
    /// Total coalesced files scheduled for this execution.
    total_files: usize,
    /// Number of parallel scan workers to spawn (resolved after footer inspection).
    worker_count: usize,
    /// Candidate whole files awaiting footer full-dictionary inspection.
    whole_dict_candidates: Vec<(usize, PartitionedFile)>,
    /// Per-group file lists destined for `MorselScheduler` (including declined candidates).
    morsel_groups: Vec<Vec<PartitionedFile>>,
    /// Number of files currently in `morsel_groups`.
    morsel_file_count: usize,
    /// Reservation tracking the coalesced file queue memory.
    coalesce_res: FusedReservation,
    /// Optional morsel scheduler for partial/filtered/non-full-dict files.
    scheduler: Option<Arc<MorselScheduler>>,
    /// Reservation tracking scheduler queue memory.
    scheduler_res: FusedReservation,
    /// Initial per-worker running claims pre-drawn from `scheduler`.
    seeded_claims: Vec<crate::vortex_scan::morsel::RunningClaim>,
}

/// Shared queue of independently readable full-dictionary-domain slices
/// consumed in parallel across all scan workers.
type FullDictSliceQueue = Arc<Mutex<Vec<FullDictSliceTask>>>;

/// Per-worker scan task state executing parallel dictionary-slice ingestion
/// and parallel morsel scanning into [`ingest::EngineIngestWorker`].
struct DistinctScanWorker {
    /// Zero-based worker index.
    worker_idx: usize,
    /// Total worker count spawned for this scan.
    worker_count: usize,
    /// Estimated total input records across the scan.
    estimated_records: u64,
    /// Pre-planned common fitted `T1` phase shared across all workers.
    t1_budget: crate::engine::t1::T1PhasePlan,
    /// Optional initial running claim seeded before spawning.
    first_claim: Option<crate::vortex_scan::morsel::RunningClaim>,
    /// Optional morsel scheduler for subsequent claim steals.
    scheduler: Option<Arc<MorselScheduler>>,
    /// Shared queue of proven full-dictionary slices.
    dict_slice_queue: FullDictSliceQueue,
    /// Physical distinct+rider specification.
    spec: Arc<FusedDistinctRidersSpec>,
    /// Compiled engine descriptor layout.
    layout: Arc<plan::DistinctEngineLayout>,
    /// Optional partition filter override for `open_scan_batches`.
    partition_filter: Option<usize>,
    /// Object store backing the scanned Vortex files.
    object_store: Arc<dyn ObjectStore>,
    /// Query memory pool.
    pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    /// Vortex session used to open files and create execution contexts.
    vx_session: VortexSession,
    /// Invocation-scoped cooperative cancellation token.
    cancel: CancellationToken,
    /// Shared substrate diagnostic counters.
    substrate: DistinctSubstrateMetrics,
    /// Optional test-only parallel scan probe.
    #[cfg(any(test, feature = "test-support"))]
    probe: Option<Arc<ParallelScanProbe>>,
}

/// Worker-local scan counters accumulated during Phase 1 and Phase 2 and
/// flushed into [`DistinctSubstrateMetrics`] once the worker finishes.
#[derive(Default)]
struct WorkerScanCounts {
    /// Raw input rows read across Phase 2 batches.
    input_rows: usize,
    /// Storage files opened by this worker.
    files_opened: usize,
    /// Physical scans built by this worker.
    scans_built: usize,
    /// Column segments / batches scanned by this worker.
    segments_scanned: usize,
    /// Scheduled storage bytes scanned by this worker.
    bytes_read: usize,
    /// Full dictionary slices materialized by this worker.
    dict_slices_materialized: usize,
}

/// Computes the maximum worker count whose minimum per-worker scratch
/// allocation fits inside remaining memory-pool headroom.
fn admitted_distinct_worker_cap(
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    target_partitions: usize,
) -> usize {
    let target = target_partitions.max(1);
    match pool.memory_limit() {
        datafusion::execution::memory_pool::MemoryLimit::Finite(limit) => {
            let avail = limit.saturating_sub(pool.reserved());
            let min_per_worker = crate::engine::t1::T1_PHASE_MIN_BYTES.saturating_mul(2);
            (avail / min_per_worker).clamp(1, target)
        }
        datafusion::execution::memory_pool::MemoryLimit::Infinite
        | datafusion::execution::memory_pool::MemoryLimit::Unknown => target,
    }
}

/// Builds a reserved [`MorselScheduler`] and pre-draws one initial running
/// claim per worker up to `sched_workers` when `morsel_file_count > 0`.
///
/// Like every Stage 1 scan, it partitions whole files whose row counts are
/// proven ([`crate::vortex_scan::partitionable_file_rows`]) into row
/// windows a worker's cursor advances in place, keeps explicit
/// [`VortexAccessPlan`] row ranges and selections as planned, and splits
/// other files by bytes.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving scheduler
/// memory exceeds the query memory pool.
fn build_distinct_morsel_scheduler(
    effective_fsc: &FileScanConfig,
    (vortex_source, object_store): (&VortexSource, &Arc<dyn ObjectStore>),
    morsel_groups: Vec<Vec<PartitionedFile>>,
    morsel_file_count: usize,
    sched_workers: usize,
    scheduler_res: &mut FusedReservation,
) -> DataFusionResult<(
    Option<Arc<MorselScheduler>>,
    Vec<crate::vortex_scan::morsel::RunningClaim>,
)> {
    use crate::vortex_scan::morsel::RunningClaim;

    if morsel_file_count == 0 {
        return Ok((None, Vec::new()));
    }
    let mut coalesced_fsc = effective_fsc.clone();
    coalesced_fsc.file_groups = morsel_groups.into_iter().map(FileGroup::new).collect();
    let workers = sched_workers.max(1);
    let seed_bytes = workers.saturating_mul(size_of::<(usize, RunningClaim)>());
    let sched = Arc::new(MorselScheduler::try_new_row_partitioned_reserved(
        &coalesced_fsc,
        workers,
        seed_bytes,
        scheduler_res,
        |file| crate::vortex_scan::partitionable_file_rows(vortex_source, object_store, file),
    )?);
    let mut seeded = Vec::with_capacity(workers);
    for worker_idx in 0..workers {
        match MorselScheduler::claim_for_worker(&sched, worker_idx) {
            Some(first_claim) => seeded.push(first_claim),
            None => break,
        }
    }
    Ok((Some(sched), seeded))
}

/// Returns `base` narrowed to `partition_filter`'s file group when `Some`.
fn effective_scan_config(
    base: &FileScanConfig,
    partition_filter: Option<usize>,
) -> std::borrow::Cow<'_, FileScanConfig> {
    match partition_filter {
        Some(p) => {
            let mut fsc = base.clone();
            fsc.file_groups = base.file_groups.get(p).cloned().into_iter().collect();
            std::borrow::Cow::Owned(fsc)
        }
        None => std::borrow::Cow::Borrowed(base),
    }
}

impl PreparedDistinctScan {
    /// Prepares coalesced whole-file and morsel queues under query-governed
    /// reservations for one [`execute_distinct_riders_scan`] invocation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving scheduler
    /// or file-queue memory exceeds the query memory pool.
    fn prepare(
        spec: Arc<FusedDistinctRidersSpec>,
        pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
        attempt_cancel: Option<CancellationToken>,
        effective_top_k: Option<DistinctTopKSpec>,
        target_partitions: usize,
        partition_filter: Option<usize>,
    ) -> DataFusionResult<Self> {
        let effective_fsc = effective_scan_config(&spec.file_scan_config, partition_filter);

        let mut coalesce_res = FusedReservation::new("FusedDistinctRidersExec[coalesce]", &pool);
        coalesce_res.sync_exact(estimate_distinct_coalesce_sched_bytes(
            &effective_fsc.file_groups,
        ))?;
        let coalesced_files =
            super::top_k_scan::coalesce_full_file_ranges(&effective_fsc.file_groups);
        let total_files = coalesced_files.len();

        let full_dict_col_idx = (!spec.has_filter
            && !spec.distinct_spec.output_mode.is_partial()
            && spec.distinct_spec.is_global()
            && spec.distinct_spec.riders.is_empty()
            && spec.distinct_spec.distincts.len() == 1
            && spec.distinct_spec.distincts[0].val_kind == DistinctValKind::Bytes)
            .then(|| spec.distinct_spec.distincts[0].col_idx);

        let mut whole_dict_candidates: Vec<(usize, PartitionedFile)> = Vec::new();
        let mut morsel_groups: Vec<Vec<PartitionedFile>> =
            vec![Vec::new(); effective_fsc.file_groups.len()];
        let mut morsel_file_count = 0usize;
        for (group_idx, file) in coalesced_files {
            if full_dict_col_idx.is_some()
                && file.range.is_none()
                && file.extensions.get::<VortexAccessPlan>().is_none()
            {
                whole_dict_candidates.push((group_idx, file));
            } else if let Some(slot) = morsel_groups.get_mut(group_idx) {
                slot.push(file);
                morsel_file_count = morsel_file_count.saturating_add(1);
            }
        }
        whole_dict_candidates.shrink_to_fit();
        coalesce_res.sync_exact(estimate_retained_file_queue_bytes(
            &whole_dict_candidates,
            whole_dict_candidates.capacity(),
        ))?;

        let scheduler_res = FusedReservation::new("FusedDistinctRidersExec[scheduler]", &pool);
        Ok(Self {
            spec,
            pool,
            attempt_cancel,
            target_partitions,
            effective_top_k,
            partition_filter,
            full_dict_col_idx,
            total_files,
            worker_count: 0,
            whole_dict_candidates,
            morsel_groups,
            morsel_file_count,
            coalesce_res,
            scheduler: None,
            scheduler_res,
            seeded_claims: Vec::new(),
        })
    }

    /// Records admitted full-dictionary file metrics and scan probes.
    fn record_dict_admission(
        admitted_files: usize,
        admitted_bytes: usize,
        substrate: &DistinctSubstrateMetrics,
        #[cfg(any(test, feature = "test-support"))] scan_probe: Option<&Arc<ParallelScanProbe>>,
    ) {
        if admitted_files > 0 {
            substrate.files_opened.add(admitted_files);
            substrate.scans_built.add(admitted_files);
            substrate.bytes_read.add(admitted_bytes);
            #[cfg(any(test, feature = "test-support"))]
            if let Some(probe) = scan_probe {
                probe
                    .full_dict_files_admitted
                    .fetch_add(admitted_files, AtomicOrdering::SeqCst);
            }
        }
    }

    /// Inspects candidate whole files for proven full-dictionary coverage,
    /// scheduling independently readable dictionary slices in parallel and
    /// returning any declined files to [`MorselScheduler`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, object-store/Vortex footer
    /// failure, or scheduler memory refusal.
    async fn resolve_scan_queues(
        &mut self,
        object_store: &Arc<dyn ObjectStore>,
        invocation_cancel: &CancellationToken,
        substrate: &DistinctSubstrateMetrics,
        #[cfg(any(test, feature = "test-support"))] scan_probe: Option<&Arc<ParallelScanProbe>>,
    ) -> DataFusionResult<Vec<FullDictSliceTask>> {
        let mut dict_slice_tasks = Vec::new();
        let mut declined_bytes = 0_usize;
        let mut declined_count = 0_usize;
        let candidates = std::mem::take(&mut self.whole_dict_candidates);
        if !candidates.is_empty()
            && let Some(d_col_idx) = self.full_dict_col_idx
        {
            let col_name: Arc<str> =
                Arc::from(self.spec.raw_schema.field(d_col_idx).name().as_str());
            let vx_session = self.spec.vortex_source.vortex_session();
            let (mut admitted_files, mut admitted_bytes) = (0_usize, 0_usize);
            let mut inspections =
                futures_util::stream::iter(candidates.into_iter().map(|(group_idx, file)| {
                    let col_ref = Arc::clone(&col_name);
                    async move {
                        let inspected = inspect_file_full_dict_slices(
                            &file,
                            &col_ref,
                            object_store,
                            vx_session,
                            Some(invocation_cancel),
                        )
                        .await?;
                        Ok::<_, DataFusionError>((group_idx, file, inspected))
                    }
                }))
                .buffer_unordered(self.target_partitions.max(1));

            while let Some(res) = tokio::select! {
                biased;
                () = invocation_cancel.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                item = inspections.next() => item,
            } {
                let (group_idx, file, inspected) = res?;
                match inspected {
                    InspectedWholeDictFile::Proven {
                        slices,
                        segment_source,
                    } => {
                        admitted_files = admitted_files.saturating_add(1);
                        admitted_bytes = admitted_bytes.saturating_add(file_scanned_bytes(&file));
                        self.coalesce_res
                            .reserve_list(&mut dict_slice_tasks, slices.len())?;
                        for slice in slices {
                            dict_slice_tasks.push(FullDictSliceTask {
                                col_name: Arc::clone(&col_name),
                                slice,
                                segment_source: Arc::clone(&segment_source),
                            });
                        }
                    }
                    InspectedWholeDictFile::Declined => {
                        declined_count = declined_count.saturating_add(1);
                        declined_bytes = declined_bytes.saturating_add(file_scanned_bytes(&file));
                        if let Some(slot) = self.morsel_groups.get_mut(group_idx) {
                            slot.push(file);
                            self.morsel_file_count = self.morsel_file_count.saturating_add(1);
                        }
                    }
                }
            }
            Self::record_dict_admission(
                admitted_files,
                admitted_bytes,
                substrate,
                #[cfg(any(test, feature = "test-support"))]
                scan_probe,
            );
        }
        dict_slice_tasks.reverse();

        let effective_fsc =
            effective_scan_config(&self.spec.file_scan_config, self.partition_filter);
        let single_tiny_declined_dict =
            self.morsel_file_count == 1 && declined_count == 1 && declined_bytes < (64 << 10);
        let admitted_cap = admitted_distinct_worker_cap(&self.pool, self.target_partitions);
        let sched_workers = if single_tiny_declined_dict {
            1
        } else {
            admitted_cap
        };
        let (scheduler, seeded_claims) = build_distinct_morsel_scheduler(
            effective_fsc.as_ref(),
            (&self.spec.vortex_source, object_store),
            std::mem::take(&mut self.morsel_groups),
            self.morsel_file_count,
            sched_workers,
            &mut self.scheduler_res,
        )?;
        self.scheduler = scheduler;
        self.seeded_claims = seeded_claims;
        let dict_queue_bytes = dict_slice_tasks
            .capacity()
            .saturating_mul(size_of::<FullDictSliceTask>());
        self.coalesce_res.sync_exact(dict_queue_bytes)?;
        let eligible_claims = dict_slice_tasks.len().max(self.seeded_claims.len());
        self.worker_count = admitted_cap.min(eligible_claims);
        Ok(dict_slice_tasks)
    }

    /// Spawns `self.worker_count` admitted scan worker tasks into `join_set`.
    fn spawn_workers(
        &mut self,
        ctx: &WorkerSpawnCtx<'_>,
        dict_slice_tasks: Vec<FullDictSliceTask>,
        join_set: &mut tokio::task::JoinSet<DataFusionResult<ingest::WorkerIngestResult>>,
        #[cfg(any(test, feature = "test-support"))] scan_probe: Option<Arc<ParallelScanProbe>>,
    ) -> FullDictSliceQueue {
        let estimated_records = self
            .spec
            .file_scan_config
            .statistics()
            .num_rows
            .get_value()
            .map_or(0u64, |&n| u64::try_from(n).unwrap_or(u64::MAX));
        let dict_slice_queue = Arc::new(Mutex::new(dict_slice_tasks));
        let vx_session = self.spec.vortex_source.vortex_session().clone();

        #[cfg(any(test, feature = "test-support"))]
        if let Some(ref probe) = scan_probe {
            probe
                .workers_spawned
                .store(self.worker_count, AtomicOrdering::SeqCst);
        }

        self.seeded_claims.reverse();
        for worker_idx in 0..self.worker_count {
            let worker = DistinctScanWorker {
                worker_idx,
                worker_count: self.worker_count,
                estimated_records,
                t1_budget: ctx.t1_budget,
                first_claim: self.seeded_claims.pop(),
                scheduler: self.scheduler.clone(),
                dict_slice_queue: Arc::clone(&dict_slice_queue),
                spec: Arc::clone(&self.spec),
                layout: Arc::clone(ctx.layout),
                partition_filter: self.partition_filter,
                object_store: Arc::clone(ctx.object_store),
                pool: Arc::clone(&self.pool),
                vx_session: vx_session.clone(),
                cancel: ctx.invocation_cancel.clone(),
                substrate: ctx.substrate.clone(),
                #[cfg(any(test, feature = "test-support"))]
                probe: scan_probe.clone(),
            };
            join_set.spawn(tracing::Instrument::instrument(
                worker.run(),
                tracing::Span::current(),
            ));
        }
        dict_slice_queue
    }

    /// Releases scheduling queues/reservations and runs the zero-worker merge
    /// path when no input files or workers are scheduled.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on cancellation, OOM, or merge failure.
    async fn execute_empty_merge(
        self,
        layout: Arc<plan::DistinctEngineLayout>,
        metrics: Option<Arc<DistinctExecutionMetrics>>,
    ) -> DataFusionResult<(RecordBatch, FusedReservation)> {
        let Self {
            pool,
            attempt_cancel,
            target_partitions,
            whole_dict_candidates,
            morsel_groups,
            coalesce_res,
            scheduler,
            scheduler_res,
            ..
        } = self;
        drop(whole_dict_candidates);
        drop(morsel_groups);
        drop(coalesce_res);
        drop(scheduler);
        drop(scheduler_res);
        let cancel = attempt_cancel.unwrap_or_default();
        merge::execute_engine_merge(layout, Vec::new(), target_partitions, pool, cancel, metrics)
            .await
    }

    /// Estimates `(groups, top_group_share_q16, dense_domain)` from scan
    /// statistics for cardinality- and skew-aware pair routing and guarded
    /// dense folding.
    fn estimate_group_shape(&self, est_rows: u64) -> (u64, u32, Option<(i64, u32)>) {
        estimate_group_shape_for_spec(&self.spec, est_rows)
    }

    /// Builds the engine layout after deciding group-vs-pair routing from
    /// cardinality, Top-K count-rider shape, and skew statistics.
    fn build_routed_layout(
        &self,
        est_rows: u64,
        est_groups: u64,
        top_q16: u32,
        dense_domain: Option<(i64, u32)>,
    ) -> DataFusionResult<Arc<plan::DistinctEngineLayout>> {
        build_routed_layout_with_pool(
            &self.spec,
            self.effective_top_k,
            self.target_partitions,
            (est_rows, est_groups, top_q16),
            dense_domain,
            Some(&self.pool),
        )
    }

    /// Runs admitted parallel workers, drains all tasks with cooperative
    /// cancellation, releases scheduling reservations, and executes bounded
    /// [`crate::engine::owner::OwnerFold`] merge.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on cancellation, worker scan failure,
    /// join failure, OOM, or merge failure.
    async fn execute_and_merge(
        mut self,
        context: &TaskContext,
        diag_rider_rows: Option<datafusion::physical_plan::metrics::Count>,
        substrate: &DistinctSubstrateMetrics,
        #[cfg(any(test, feature = "test-support"))] scan_probe: Option<Arc<ParallelScanProbe>>,
    ) -> DataFusionResult<(RecordBatch, FusedReservation)> {
        let est_rows = self
            .spec
            .file_scan_config
            .statistics()
            .num_rows
            .get_value()
            .map_or(0_u64, |&n| u64::try_from(n).unwrap_or(u64::MAX));
        let (est_groups, top_q16, dense_domain) = self.estimate_group_shape(est_rows);
        let layout = self.build_routed_layout(est_rows, est_groups, top_q16, dense_domain)?;
        if self.total_files == 0 {
            return self
                .execute_empty_merge(layout, substrate.exec_metrics.clone())
                .await;
        }
        let (t1_est_groups, t1_est_rows) = if self.spec.has_filter && est_rows > 16_384 {
            ((est_groups / 8).max(16), (est_rows / 8).max(16_384))
        } else {
            (est_groups, est_rows.max(1))
        };
        // Round-1 T1 partitions distinct `(group, arg)` pairs, not final groups
        // (global COUNT(DISTINCT) has 1 final group but millions of pairs). No
        // statistic estimates the pairs, so they are bounded by the input rows.
        let t1_est_pairs = t1_est_groups.max(t1_est_rows);
        let _ = ingest::plan_t1_budget(&layout, t1_est_pairs, t1_est_rows, 1, &self.pool)?;

        let hash_only_cols = composite_front_coded_hash_only_col_ids(&self.spec);
        let _hash_only_guard = (!hash_only_cols.is_empty()).then(|| {
            crate::vortex_scan::scoped_bind_hash_only_cols(
                &self.spec.vortex_source,
                hash_only_cols,
            )
        });
        let invocation_cancel = match &self.attempt_cancel {
            Some(parent) => parent.child_token(),
            None => CancellationToken::new(),
        };
        let _cancel_on_drop = CancelOnDropGuard(invocation_cancel.clone());
        let raw_object_store = context
            .runtime_env()
            .object_store(&self.spec.file_scan_config.object_store_url)?;
        let (object_store, read_tracker) =
            super::memory::TrackedReadStore::wrap(raw_object_store);
        let dict_slice_tasks = Self::settle_on_err(
            self.resolve_scan_queues(
                &object_store,
                &invocation_cancel,
                substrate,
                #[cfg(any(test, feature = "test-support"))]
                scan_probe.as_ref(),
            )
            .await,
            &invocation_cancel,
            &read_tracker,
        )
        .await?;
        if self.worker_count == 0 {
            return self
                .execute_empty_merge(layout, substrate.exec_metrics.clone())
                .await;
        }

        let t1_budget = ingest::plan_t1_budget(
            &layout,
            t1_est_pairs,
            t1_est_rows,
            self.worker_count,
            &self.pool,
        )?;
        let workers = Self::settle_on_err(
            self.run_workers(
                &WorkerSpawnCtx {
                    object_store: &object_store,
                    invocation_cancel: &invocation_cancel,
                    layout: &layout,
                    t1_budget,
                    substrate,
                },
                dict_slice_tasks,
                diag_rider_rows,
                #[cfg(any(test, feature = "test-support"))]
                scan_probe.clone(),
            )
            .await,
            &invocation_cancel,
            &read_tracker,
        )
        .await?;

        merge_worker_results(
            layout,
            workers,
            self.target_partitions,
            &self.pool,
            invocation_cancel,
            substrate,
            #[cfg(any(test, feature = "test-support"))]
            scan_probe,
        )
        .await
    }

    /// On error, cancels `invocation_cancel` and awaits settlement of every
    /// tracked [`ObjectStore`] read future before propagating the error.
    ///
    /// # Errors
    ///
    /// Propagates the original [`DataFusionError`] from `result` once all
    /// in-flight reads have settled.
    async fn settle_on_err<T>(
        result: DataFusionResult<T>,
        invocation_cancel: &CancellationToken,
        read_tracker: &super::memory::InFlightReadTracker,
    ) -> DataFusionResult<T> {
        match result {
            Ok(value) => Ok(value),
            Err(err) => {
                invocation_cancel.cancel();
                read_tracker.wait_idle().await;
                Err(err)
            }
        }
    }

    /// Spawns workers, drains their ingest results, and releases scan queues.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on cancellation or worker failure.
    async fn run_workers(
        &mut self,
        ctx: &WorkerSpawnCtx<'_>,
        dict_slice_tasks: Vec<FullDictSliceTask>,
        diag_rider_rows: Option<datafusion::physical_plan::metrics::Count>,
        #[cfg(any(test, feature = "test-support"))] scan_probe: Option<Arc<ParallelScanProbe>>,
    ) -> DataFusionResult<Vec<ingest::WorkerIngestResult>> {
        let ingest_start = ctx
            .substrate
            .ingest_ns
            .as_ref()
            .map(|_| std::time::Instant::now());
        let mut join_set: tokio::task::JoinSet<DataFusionResult<ingest::WorkerIngestResult>> =
            tokio::task::JoinSet::new();
        let dict_slice_queue = self.spawn_workers(
            ctx,
            dict_slice_tasks,
            &mut join_set,
            #[cfg(any(test, feature = "test-support"))]
            scan_probe,
        );
        let workers = drain_distinct_workers(
            &mut join_set,
            self.worker_count,
            self.attempt_cancel.as_ref(),
            ctx.invocation_cancel,
        )
        .await?;
        debug_assert!(
            self.seeded_claims.is_empty(),
            "every seeded claim must be dispatched to a worker"
        );
        drop(dict_slice_queue);
        drop(self.coalesce_res.sync_exact(0));
        drop(self.scheduler.take());
        drop(self.scheduler_res.sync_exact(0));
        if let (Some(start), Some(counter)) = (ingest_start, ctx.substrate.ingest_ns.as_ref()) {
            counter.add(usize::try_from(start.elapsed().as_nanos()).unwrap_or(usize::MAX));
        }
        if let Some(counter) = diag_rider_rows {
            let total_q: usize = workers.iter().map(|w| w.qualifying_rows).sum();
            counter.add(total_q);
        }
        Ok(workers)
    }
}

/// Shared immutable context passed into [`PreparedDistinctScan::spawn_workers`].
struct WorkerSpawnCtx<'a> {
    object_store: &'a Arc<dyn ObjectStore>,
    invocation_cancel: &'a CancellationToken,
    layout: &'a Arc<plan::DistinctEngineLayout>,
    t1_budget: crate::engine::t1::T1PhasePlan,
    substrate: &'a DistinctSubstrateMetrics,
}

/// Merges finished worker results and records merge timing/probe stats.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, OOM, or merge failure.
async fn merge_worker_results(
    layout: Arc<plan::DistinctEngineLayout>,
    workers: Vec<ingest::WorkerIngestResult>,
    target_partitions: usize,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    invocation_cancel: CancellationToken,
    substrate: &DistinctSubstrateMetrics,
    #[cfg(any(test, feature = "test-support"))] scan_probe: Option<Arc<ParallelScanProbe>>,
) -> DataFusionResult<(RecordBatch, FusedReservation)> {
    let merge_start = substrate
        .merge_ns
        .as_ref()
        .map(|_| std::time::Instant::now());
    #[cfg(any(test, feature = "test-support"))]
    let collect_stats = scan_probe.is_some();
    #[cfg(not(any(test, feature = "test-support")))]
    let collect_stats = false;
    let pair_record_bytes = layout.fold.record.words() * size_of::<u64>();
    let (batch, out_res, merge_stats) = merge::execute_engine_merge_with_stats(
        layout,
        workers,
        target_partitions,
        Arc::clone(pool),
        invocation_cancel,
        substrate.exec_metrics.clone(),
        collect_stats,
    )
    .await?;
    #[cfg(any(test, feature = "test-support"))]
    record_probe_merge_stats(scan_probe.as_deref(), &merge_stats);
    #[cfg(not(any(test, feature = "test-support")))]
    let _ = &merge_stats;
    if let (Some(start), Some(counter)) = (merge_start, substrate.merge_ns.as_ref()) {
        counter.add(usize::try_from(start.elapsed().as_nanos()).unwrap_or(usize::MAX));
    }
    if let (Some(diag), Some(exec_metrics)) = (
        substrate.diag_counters.as_ref(),
        substrate.exec_metrics.as_ref(),
    ) {
        diag.flush_from(exec_metrics, pair_record_bytes);
    }
    Ok((batch, out_res))
}

/// Records merge statistics into an optional test scan probe.
#[cfg(any(test, feature = "test-support"))]
fn record_probe_merge_stats(
    scan_probe: Option<&ParallelScanProbe>,
    merge_stats: &merge::MergeProbeStats,
) {
    if let Some(probe) = scan_probe {
        probe
            .composite_unique_pairs
            .store(merge_stats.unique_pairs, AtomicOrdering::Relaxed);
        probe
            .composite_groups_folded
            .store(merge_stats.groups_folded, AtomicOrdering::Relaxed);
        probe
            .composite_winner_strings
            .store(merge_stats.winner_strings, AtomicOrdering::Relaxed);
        probe
            .composite_max_worker_heap_len
            .store(merge_stats.max_worker_heap_len, AtomicOrdering::Relaxed);
        probe
            .composite_max_final_heap_len
            .store(merge_stats.max_final_heap_len, AtomicOrdering::Relaxed);
    }
    #[cfg(not(any(test, feature = "test-support")))]
    let _ = (scan_probe, merge_stats);
}

impl DistinctScanWorker {
    /// Executes Phase 1 whole-file admission and Phase 2 morsel scanning for
    /// this worker, flushes worker counters into `self.substrate`, and returns
    /// the completed [`ingest::WorkerIngestResult`].
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on cancellation, OOM, or Vortex scan error.
    async fn run(mut self) -> DataFusionResult<ingest::WorkerIngestResult> {
        #[cfg(test)]
        let _worker_guard = self
            .scheduler
            .as_deref()
            .and_then(MorselScheduler::enter_worker)
            .or_else(|| {
                super::test_support::active_execution_lifecycle_observer()
                    .map(|obs| obs.enter_worker())
            });
        let est_rows = self.estimated_records.max(1);
        let est_groups = (est_rows / 4).max(16);
        let mut worker = ingest::EngineIngestWorker::try_new_with_budget(
            Arc::clone(&self.layout),
            self.worker_idx,
            est_groups,
            self.worker_count,
            self.t1_budget,
            &self.pool,
            self.cancel.clone(),
        )?;
        #[cfg(any(test, feature = "test-support"))]
        if let Some(ref probe) = self.probe {
            worker.set_forced_composite_hash(probe.forced_composite_hash);
        }
        let (pco_scratch_res, worker_session) =
            crate::vortex_scan::worker_session::create_worker_execution_session(
                &self.vx_session,
                &self.pool,
                &format!("FusedDistinctRidersExec::pco_scratch[{}]", self.worker_idx),
            );
        let mut ctx = worker_session.create_execution_ctx();
        drop(worker_session);
        let mut counts = WorkerScanCounts::default();
        let spec = Arc::clone(&self.spec);
        let mut cursor = crate::vortex_scan::WorkerScanCursor::new(
            &spec.vortex_source,
            Arc::clone(&self.object_store),
            &spec.file_scan_config,
        );

        #[cfg(any(test, feature = "test-support"))]
        if let Some(ref probe) = self.probe {
            probe.enter();
            if let Some(ref barrier) = probe.overlap_barrier {
                barrier.wait().await;
            }
        }

        let first_claim = self.first_claim.take();
        let scan_res = async {
            self.scan_whole_dict_slices(&mut worker, &mut ctx, &mut counts)
                .await?;
            self.scan_morsels(first_claim, &mut cursor, &mut worker, &mut ctx, &mut counts)
                .await
        }
        .await;

        #[cfg(any(test, feature = "test-support"))]
        if let Some(ref probe) = self.probe {
            probe.leave();
        }

        cursor.release();
        (counts.files_opened, counts.scans_built) = cursor.stats().plan_metrics();
        drop(ctx);
        drop(pco_scratch_res);
        scan_res?;
        let res = worker.finish()?;
        self.record_metrics(&res, &counts);
        Ok(res)
    }

    /// Phase 1: claims independently readable full-dictionary slices from
    /// `self.dict_slice_queue` in parallel across workers and ingests their
    /// dictionary values directly without scanning row codes.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on cancellation, OOM, or Vortex I/O error.
    async fn scan_whole_dict_slices(
        &self,
        worker: &mut ingest::EngineIngestWorker,
        ctx: &mut ExecutionCtx,
        counts: &mut WorkerScanCounts,
    ) -> DataFusionResult<()> {
        let reader_ctx = LayoutReaderContext::default();
        while let Some(task) = self.dict_slice_queue.lock().ok().and_then(|mut g| g.pop()) {
            if self.cancel.is_cancelled() {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            if task.slice.values_layout.row_count() == 0 {
                worker.add_empty_input_rows(task.slice.row_count);
                counts.segments_scanned = counts.segments_scanned.saturating_add(1);
                continue;
            }
            if task.slice.is_front_coded
                && let Some(dictionary) = task.slice.dictionary.as_ref()
                && worker.try_pin_resident_domain_runs(dictionary, task.slice.row_count)?
            {
                counts.segments_scanned = counts.segments_scanned.saturating_add(1);
                continue;
            }
            let raw_values = read_full_dict_slice_values(
                &task.slice,
                &task.col_name,
                task.segment_source,
                ctx.session(),
                &reader_ctx,
                Some(&self.cancel),
            )
            .await?;
            worker
                .ingest_full_dict_domain_values(
                    &raw_values,
                    task.slice.row_count,
                    task.slice.is_front_coded,
                    ctx,
                )
                .await?;
            counts.segments_scanned = counts.segments_scanned.saturating_add(1);
            counts.dict_slices_materialized = counts.dict_slices_materialized.saturating_add(1);
        }
        Ok(())
    }

    /// Phase 2: scans morsel-scheduled files through the worker's `cursor`,
    /// built before the first claim, taking each claim's coalesced morsels
    /// so every drained window of a file rearms the retained reader in
    /// place. Cancellation is checked before each claim and morsel is taken,
    /// so a cancelled worker leaves unstarted work with the scheduler.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on cancellation, OOM, or Vortex I/O error.
    async fn scan_morsels(
        &self,
        first_claim: Option<crate::vortex_scan::morsel::RunningClaim>,
        cursor: &mut crate::vortex_scan::WorkerScanCursor<'_>,
        worker: &mut ingest::EngineIngestWorker,
        ctx: &mut ExecutionCtx,
        counts: &mut WorkerScanCounts,
    ) -> DataFusionResult<()> {
        let coalesce = self.spec.file_scan_config.limit.is_none();
        let mut current_claim = first_claim;
        while let Some(mut claim) = {
            cursor.check_cancel(&self.cancel)?;
            current_claim.take().or_else(|| {
                let scheduler = self.scheduler.as_ref()?;
                MorselScheduler::claim_for_worker(scheduler, self.worker_idx)
            })
        } {
            while let Some(mut morsel) = {
                cursor.check_cancel(&self.cancel)?;
                claim.next_scan_morsel(coalesce)
            } {
                #[cfg(any(test, feature = "test-support"))]
                if let Some(ref probe) = self.probe {
                    probe.record_fallback(&morsel.file);
                    probe.scan_opens.fetch_add(1, AtomicOrdering::SeqCst);
                }
                let morsel_units = morsel.units;
                counts.bytes_read = counts
                    .bytes_read
                    .saturating_add(file_scanned_bytes(&morsel.file));
                morsel.group_idx = self.partition_filter.unwrap_or(morsel.group_idx);
                cursor.advance(morsel, &self.cancel).await?;
                if self.consume_window(cursor, worker, ctx, counts).await? == 0 {
                    claim.record_skipped(morsel_units);
                }
            }
        }
        Ok(())
    }

    /// Feeds every batch of `cursor`'s current window into `worker`,
    /// returning the batch count.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on cancellation, OOM, or scan failure;
    /// the cursor releases itself on its own errors.
    async fn consume_window(
        &self,
        cursor: &mut crate::vortex_scan::WorkerScanCursor<'_>,
        worker: &mut ingest::EngineIngestWorker,
        ctx: &mut ExecutionCtx,
        counts: &mut WorkerScanCounts,
    ) -> DataFusionResult<usize> {
        let mut batches = 0usize;
        while let Some(scan_batch) = cursor.next_batch(&self.cancel).await? {
            let batch_rows = match &scan_batch {
                VortexScanBatch::Vortex(arr) => arr.len(),
                VortexScanBatch::Arrow(rb) => rb.num_rows(),
            };
            counts.input_rows = counts.input_rows.saturating_add(batch_rows);
            batches = batches.saturating_add(1);
            counts.segments_scanned = counts.segments_scanned.saturating_add(1);
            match scan_batch {
                VortexScanBatch::Vortex(chunk) => {
                    worker.consume_vortex_chunk(chunk, ctx)?;
                }
                VortexScanBatch::Arrow(rb) => {
                    worker.consume_arrow_batch(&rb)?;
                }
            }
        }
        Ok(batches)
    }

    /// Flushes this worker's accumulated scan and ingest counters into `self.substrate`.
    fn record_metrics(&self, res: &ingest::WorkerIngestResult, counts: &WorkerScanCounts) {
        let effective_input_rows = counts.input_rows.max(res.input_rows);
        self.substrate.input_rows.add(effective_input_rows);
        if let Some(exec_metrics) = self.substrate.exec_metrics.as_ref() {
            exec_metrics.record_ingest(
                #[cfg(test)]
                effective_input_rows,
                #[cfg(test)]
                res.qualifying_rows,
                #[cfg(test)]
                res.local_duplicate_hits,
                res.emitted_pairs,
                #[cfg(test)]
                res.rider_contributions,
            );
            #[cfg(test)]
            exec_metrics.record_pair_record_words(self.layout.fold.record.words());
        }
        self.substrate.files_opened.add(counts.files_opened);
        self.substrate.scans_built.add(counts.scans_built);
        self.substrate.segments_scanned.add(counts.segments_scanned);
        self.substrate.bytes_read.add(counts.bytes_read);
        self.substrate.hashes_computed.add(res.hashes_computed);
        self.substrate
            .dict_slices
            .add(counts.dict_slices_materialized);
        if let Some(ref c) = self.substrate.prepared_tiles_consumed {
            c.add(res.prepared_tiles_consumed);
        }
        if let Some(ref c) = self.substrate.generic_decode_spans {
            c.add(res.generic_decode_spans);
        }
        if let Some(ref c) = self.substrate.full_string_fallback_rows {
            c.add(res.full_string_fallback_rows);
        }
        self.substrate
            .arena_copied_bytes
            .add(res.arena_copied_bytes());
        #[cfg(any(test, feature = "test-support"))]
        if let Some(ref probe) = self.probe {
            probe
                .composite_rows
                .fetch_add(res.composite_rows, AtomicOrdering::Relaxed);
            probe
                .composite_dictionary_rows
                .fetch_add(res.composite_dictionary_rows, AtomicOrdering::Relaxed);
            probe
                .composite_front_coded_rows
                .fetch_add(res.composite_front_coded_rows, AtomicOrdering::Relaxed);
            probe
                .composite_fallback_rows
                .fetch_add(res.full_string_fallback_rows, AtomicOrdering::Relaxed);
            probe
                .forced_composite_hash_hits
                .fetch_add(res.forced_composite_hash_hits, AtomicOrdering::Relaxed);
            probe
                .arena_copied_bytes
                .fetch_add(res.arena_copied_bytes(), AtomicOrdering::Relaxed);
        }
    }
}

/// Joins all spawned worker tasks while honoring cooperative cancellation.
async fn drain_distinct_workers(
    join_set: &mut tokio::task::JoinSet<DataFusionResult<ingest::WorkerIngestResult>>,
    worker_count: usize,
    attempt_cancel: Option<&CancellationToken>,
    invocation_cancel: &CancellationToken,
) -> DataFusionResult<Vec<ingest::WorkerIngestResult>> {
    let mut workers = Vec::with_capacity(worker_count);
    while let Some(joined) = match attempt_cancel {
        Some(token) => tokio::select! {
            biased;
            () = token.cancelled() => {
                invocation_cancel.cancel();
                abort_and_drain_join_set(join_set).await;
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            res = join_set.join_next() => res,
        },
        None => join_set.join_next().await,
    } {
        match joined {
            Ok(Ok(res)) => workers.push(res),
            Ok(Err(err)) => {
                invocation_cancel.cancel();
                abort_and_drain_join_set(join_set).await;
                return Err(err);
            }
            Err(join_err) => {
                invocation_cancel.cancel();
                abort_and_drain_join_set(join_set).await;
                return Err(DataFusionError::Execution(format!(
                    "FusedDistinctRidersExec worker task failed: {join_err}"
                )));
            }
        }
    }
    workers.sort_by_key(|w| w.worker_idx);
    Ok(workers)
}

/// Remaps merged distinct+rider columns into `spec.output_schema` order (or
/// emits the SQL-standard single-row zero/null result for empty global
/// distinct) and reconciles `output_res` to the final batch size.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if a remap index is out of bounds, Arrow
/// batch construction fails, or reservation reconciliation exceeds memory.
fn remap_distinct_output(
    spec: &FusedDistinctRidersSpec,
    effective_top_k: Option<DistinctTopKSpec>,
    raw_batch: &RecordBatch,
    mut output_res: FusedReservation,
) -> DataFusionResult<(RecordBatch, Option<FusedReservation>)> {
    if raw_batch.num_rows() == 0
        && spec.distinct_spec.is_global()
        && !spec.distinct_spec.output_mode.is_partial()
        && !effective_top_k.is_some_and(|tk| tk.limit == 0 || tk.offset >= 1)
    {
        let batch = emit_empty_global_distinct_batch(spec)?;
        output_res.sync_exact(batch.get_array_memory_size())?;
        return Ok((batch, Some(output_res)));
    }

    let mut ordered_cols: Vec<ArrayRef> = Vec::with_capacity(spec.output_col_remap.len());
    for &src_idx in &spec.output_col_remap {
        let col = raw_batch.columns().get(src_idx).ok_or_else(|| {
            DataFusionError::Internal(format!(
                "FusedDistinctRidersExec remap index {src_idx} out of bounds for {} columns",
                raw_batch.num_columns()
            ))
        })?;
        ordered_cols.push(Arc::clone(col));
    }

    let out_batch = RecordBatch::try_new(Arc::clone(&spec.output_schema), ordered_cols)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    output_res.sync_exact(out_batch.get_array_memory_size())?;
    Ok((out_batch, Some(output_res)))
}

/// Executes the fused distinct+rider scan across all files (or only
/// `partition_filter`'s file group in `Partial` mode) using bounded parallel
/// `MorselScheduler` + `tokio::task::JoinSet` workers (`W = min(target_partitions, morsels)`)
/// and emits a single [`RecordBatch`] matching `spec.output_schema` paired with
/// its live output [`FusedReservation`] to retain in stream state until
/// emitted or dropped.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, object-store/Vortex scan
/// error, memory pool exhaustion, or Arrow batch construction error.
async fn execute_distinct_riders_scan(
    spec: Arc<FusedDistinctRidersSpec>,
    top_k: Option<DistinctTopKSpec>,
    context: Arc<TaskContext>,
    partition_filter: Option<usize>,
    diag_rider_rows: Option<datafusion::physical_plan::metrics::Count>,
    substrate: DistinctSubstrateMetrics,
    #[cfg(any(test, feature = "test-support"))] scan_probe: Option<Arc<ParallelScanProbe>>,
) -> DataFusionResult<(RecordBatch, Option<FusedReservation>)> {
    let pool = Arc::clone(context.memory_pool());
    let attempt_cancel = crate::attempt::ExecutionAttempt::cancellation_for_task(&context);
    crate::vortex_scan::bind_source_attempt_context(
        &spec.vortex_source,
        attempt_cancel.clone(),
        Some(Arc::clone(&pool)),
    );

    let target_partitions = context.session_config().target_partitions().max(1);
    let effective_top_k = if spec.distinct_spec.output_mode.is_partial() {
        None
    } else {
        top_k
    };
    if let Some(tk) = effective_top_k
        && tk.limit == 0
    {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
        ));
    }

    let prepared = PreparedDistinctScan::prepare(
        Arc::clone(&spec),
        pool,
        attempt_cancel,
        effective_top_k,
        target_partitions,
        partition_filter,
    )?;
    let (raw_batch, output_res) = prepared
        .execute_and_merge(
            &context,
            diag_rider_rows,
            &substrate,
            #[cfg(any(test, feature = "test-support"))]
            scan_probe,
        )
        .await?;
    remap_distinct_output(&spec, effective_top_k, &raw_batch, output_res)
}

/// Emits the SQL-standard single-row result for a global (zero-group-key)
/// `COUNT(DISTINCT)` + rider aggregate over zero input rows: `0` for every
/// `COUNT` / `COUNT(DISTINCT)` column and `NULL` for `SUM`/`AVG`/`MIN`/`MAX`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if Arrow batch construction fails.
fn emit_empty_global_distinct_batch(
    spec: &FusedDistinctRidersSpec,
) -> DataFusionResult<RecordBatch> {
    let num_distincts = spec.distinct_spec.distincts.len();
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(spec.output_schema.fields().len());
    for (out_idx, &src_idx) in spec.output_col_remap.iter().enumerate() {
        let field = spec.output_schema.field(out_idx);
        let is_zero_count = if src_idx < num_distincts {
            true
        } else {
            let rider_idx = src_idx - num_distincts;
            let empty_is_null = spec
                .rider_empty_is_null
                .get(rider_idx)
                .copied()
                .unwrap_or(false);
            !empty_is_null
                && spec.distinct_spec.riders.get(rider_idx).is_some_and(|r| {
                    matches!(
                        r.kind,
                        super::merge::RiderKind::CountStar | super::merge::RiderKind::Count { .. }
                    )
                })
        };
        if is_zero_count {
            columns.push(Arc::new(arrow::array::Int64Array::from(vec![0_i64])));
        } else {
            columns.push(new_null_array(field.data_type(), 1));
        }
    }
    RecordBatch::try_new(Arc::clone(&spec.output_schema), columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
}

/// Estimates `(groups, top_group_share_q16, dense_domain)` from scan
/// statistics for cardinality- and skew-aware pair routing and guarded dense
/// folding. Under a filter the top share is unknown (`0`) unless the column
/// holds at most one value, because unfiltered heavy-hitter shares overstate
/// skew when the filter removes the heavy value.
fn estimate_group_shape_for_spec(
    spec: &FusedDistinctRidersSpec,
    est_rows: u64,
) -> (u64, u32, Option<(i64, u32)>) {
    let group_cols = &spec.distinct_spec.group_cols;
    if group_cols.is_empty() {
        return (1, 0, None);
    }
    let stats = spec.file_scan_config.statistics();
    let mut ndv_product = Some(1_u64);
    for &(col_idx, _) in group_cols {
        let col_ndv = stats
            .column_statistics
            .get(col_idx)
            .and_then(|c| c.distinct_count.get_value().copied())
            .and_then(|n| u64::try_from(n).ok());
        ndv_product = match (ndv_product, col_ndv) {
            (Some(acc), Some(n)) => Some(acc.saturating_mul(n.max(1))),
            _ => None,
        };
    }

    let mut domain_span_cap = None;
    let mut dense_domain = None;
    if group_cols.len() == 1
        && matches!(
            group_cols[0].1,
            DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64
        )
        && let Some((lo, hi)) = crate::fused::planner::leaf::scan_col_exact_i64_bounds(
            &spec.file_scan_config,
            &spec.raw_schema,
            Some(&stats),
            group_cols[0].0,
        )
    {
        let span_u128 = (i128::from(hi) - i128::from(lo) + 1).max(1).cast_unsigned();
        let span_u64 = u64::try_from(span_u128).unwrap_or(u64::MAX);
        domain_span_cap = Some(span_u64.saturating_add(1));
        if (crate::engine::region::DENSE_LO_MIN
            ..=crate::engine::region::DENSE_LO_MAX)
            .contains(&lo)
            && span_u64 <= crate::engine::owner::DENSE_SPAN_MAX
            && let Ok(span_u32) = u32::try_from(span_u64)
        {
            dense_domain = Some((lo, span_u32));
        }
    }

    let est_groups = if let Some(ndv) = ndv_product {
        let bounded = domain_span_cap.map_or(ndv, |cap| ndv.min(cap));
        if est_rows > 0 {
            bounded.min(est_rows).max(1)
        } else {
            bounded.max(1)
        }
    } else {
        let fallback = (est_rows / 4).max(16);
        match domain_span_cap {
            Some(cap) if est_rows > 0 => fallback.min(cap).min(est_rows).max(1),
            Some(cap) => fallback.min(cap).max(1),
            None => fallback,
        }
    };
    let top_q16 = if est_rows > 0 && group_cols.len() == 1 {
        let col_idx = group_cols[0].0;
        let col_stats = stats.column_statistics.get(col_idx);
        if col_stats
            .and_then(|c| c.distinct_count.get_value().copied())
            .is_some_and(|n| n <= 1)
        {
            1 << 16
        } else if spec.has_filter {
            // Null and footer shares describe the unfiltered file; a filter on
            // the group column (`c <> ''`, `c IS NOT NULL`) drops that value
            // whole, so post-filter skew is left to the merge-time owner check.
            0
        } else {
            let null_top_q16 = col_stats
                .and_then(|c| c.null_count.get_value().copied())
                .filter(|&nc| nc > 0)
                .map_or(0, |nc| {
                    let scaled = (u128::from(u64::try_from(nc).unwrap_or(u64::MAX)) << 16)
                        / u128::from(est_rows);
                    u32::try_from(scaled.clamp(1, 1 << 16)).unwrap_or(1 << 16)
                });
            null_top_q16.max(crate::vortex_scan::session_column_top_q16(
                spec.vortex_source.vortex_session(),
                spec.raw_schema.field(col_idx).name(),
            ))
        }
    } else {
        0
    };
    (est_groups, top_q16, dense_domain)
}

/// Returns `true` when expected maximum single-group owner load is unbounded
/// or exceeds `owner_safe_rows`, indicating `Route::Pair` should be chosen up front.
fn group_skew_exceeds_owner_capacity(
    spec: &FusedDistinctRidersSpec,
    est_rows: u64,
    top_q16: u32,
    owner_safe_rows: u64,
) -> bool {
    if est_rows == 0 {
        return true;
    }
    if top_q16 > 0 && !spec.has_filter {
        let expected_top_rows = (u128::from(est_rows) * u128::from(top_q16)) >> 16;
        if expected_top_rows > u128::from(owner_safe_rows) {
            return true;
        }
    }
    false
}

/// Returns `true` when a grouped distinct query qualifies for separated
/// group-local ordinary rider accumulation (`Single`/`Final`, single integer
/// group column, low cardinality).
fn is_separated_group_rider_eligible(
    spec: &FusedDistinctRidersSpec,
    est_groups: u64,
    dense_domain: Option<(i64, u32)>,
) -> bool {
    if spec.distinct_spec.output_mode.is_partial()
        || spec.distinct_spec.riders.is_empty()
        || spec.distinct_spec.group_cols.len() != 1
    {
        return false;
    }
    let logical_dt = match &spec.distinct_spec.group_cols[0].1 {
        DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
        other => other,
    };
    let single_int = matches!(
        logical_dt,
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _)
    );
    single_int && (est_groups <= 131_072 || dense_domain.is_some_and(|(_, span)| span <= 131_072))
}

/// Derives the single-group hash-table row ceiling on one owner from its memory grant.
fn owner_safe_single_group_rows(
    pair_rec_bytes: u64,
    owners: usize,
    pool: Option<&Arc<dyn datafusion::execution::memory_pool::MemoryPool>>,
) -> u64 {
    let grant_floor = crate::engine::region::GRANT_FLOOR_BYTES;
    let owner_grant = match pool {
        Some(pool) => match pool.memory_limit() {
            datafusion::execution::memory_pool::MemoryLimit::Finite(limit) => {
                let avail = limit.saturating_sub(pool.reserved());
                let share = u64::try_from(avail / owners.max(1)).unwrap_or(u64::MAX);
                share.min(grant_floor)
            }
            datafusion::execution::memory_pool::MemoryLimit::Infinite
            | datafusion::execution::memory_pool::MemoryLimit::Unknown => grant_floor,
        },
        None => grant_floor,
    };
    let single_group_table_budget = owner_grant / 4;
    (single_group_table_budget / pair_rec_bytes.max(16)).max(16_384)
}

/// Builds the [`plan::DistinctEngineLayout`] after deciding group-vs-pair
/// routing from cardinality, descending count-rider Top-K exclusion, and skew.
#[cfg(test)]
fn build_routed_layout_for_spec(
    spec: &FusedDistinctRidersSpec,
    effective_top_k: Option<DistinctTopKSpec>,
    target_partitions: usize,
    shape: (u64, u64, u32),
    dense_domain: Option<(i64, u32)>,
) -> DataFusionResult<Arc<plan::DistinctEngineLayout>> {
    build_routed_layout_with_pool(
        spec,
        effective_top_k,
        target_partitions,
        shape,
        dense_domain,
        None,
    )
}

/// Proves every grouping and `COUNT(DISTINCT)` argument column free of SQL
/// `NULL` from a non-nullable raw schema field or exact zero-null scan
/// statistics; any unproven column keeps the nullable pair layout.
fn key_nullability_for_spec(spec: &FusedDistinctRidersSpec) -> plan::KeyNullability {
    let stats = spec.file_scan_config.statistics();
    let d = &spec.distinct_spec;
    let proven = d
        .group_cols
        .iter()
        .map(|&(idx, _)| idx)
        .chain(d.distincts.iter().map(|c| c.col_idx))
        .all(|idx| {
            spec.raw_schema.fields().get(idx).is_some_and(|f| {
                !f.is_nullable()
                    || crate::fused::planner::leaf::scan_col_has_exact_zero_nulls(
                        &spec.file_scan_config,
                        &spec.raw_schema,
                        Some(&stats),
                        idx,
                    )
            })
        });
    if proven {
        plan::KeyNullability::ProvenNonNull
    } else {
        plan::KeyNullability::Nullable
    }
}

/// Compiles the scan's [`plan::DistinctEngineLayout`] for `shape`
/// (`(est_rows, est_groups, top_q16)`), choosing group-hash or full-pair
/// routing, separated group riders, and proven key nullability, and sizing
/// single-group safety against `pool` when one is bound.
///
/// # Errors
///
/// Returns [`DataFusionError`] if the provisional or final layout fails to
/// compile.
fn build_routed_layout_with_pool(
    spec: &FusedDistinctRidersSpec,
    effective_top_k: Option<DistinctTopKSpec>,
    target_partitions: usize,
    shape: (u64, u64, u32),
    dense_domain: Option<(i64, u32)>,
    pool: Option<&Arc<dyn datafusion::execution::memory_pool::MemoryPool>>,
) -> DataFusionResult<Arc<plan::DistinctEngineLayout>> {
    let (est_rows, est_groups, top_q16) = shape;
    let separate_group_riders = is_separated_group_rider_eligible(spec, est_groups, dense_domain);
    let nullability = key_nullability_for_spec(spec);
    let provisional = plan::DistinctEngineLayout::try_new_with_nullability(
        &spec.distinct_spec,
        effective_top_k,
        (false, separate_group_riders),
        nullability,
    )?;
    let pair_rec_bytes = u64::try_from(provisional.fold.record.bytes().max(8)).unwrap_or(u64::MAX);
    let route_bits = crate::engine::t1::partition_bits(
        est_groups,
        pair_rec_bytes,
        u64::try_from(crate::engine::t1::PARTITION_SLICE).unwrap_or(u64::MAX),
    );
    let descending_rider_count_topk = effective_top_k.is_some_and(|tk| {
        tk.descending
            && matches!(
                tk.order_by,
                super::merge::DistinctTopKOrderBy::Rider(idx)
                    if matches!(
                        spec.distinct_spec.riders.get(idx).map(|r| &r.kind),
                        Some(
                            crate::fused::merge::RiderKind::CountStar
                                | crate::fused::merge::RiderKind::Count { .. }
                        )
                    )
            )
    });
    let descending_distinct_count_topk = effective_top_k.is_some_and(|tk| {
        tk.descending
            && matches!(
                tk.order_by,
                super::merge::DistinctTopKOrderBy::DistinctCount(_)
            )
    });
    let is_integer_or_dense_group = dense_domain.is_some()
        || matches!(
            provisional.group_key_kind,
            crate::engine::region::GroupKeyKind::SignedInt
                | crate::engine::region::GroupKeyKind::UnsignedInt
        );
    let owners = target_partitions.min(1_usize << route_bits).max(1);
    let owner_safe_single_group_rows = owner_safe_single_group_rows(pair_rec_bytes, owners, pool);
    let group_capacity_unsafe = (is_integer_or_dense_group && descending_distinct_count_topk)
        || (target_partitions > 1
            && group_skew_exceeds_owner_capacity(
                spec,
                est_rows,
                top_q16,
                owner_safe_single_group_rows,
            ));
    let group_routed = !spec.distinct_spec.output_mode.is_partial()
        && !spec.distinct_spec.is_global()
        && !descending_rider_count_topk
        && !group_capacity_unsafe
        && should_route_by_group_skewed(
            est_groups,
            route_bits,
            est_rows,
            target_partitions > 1,
            top_q16,
        );
    let chosen = if group_routed {
        plan::DistinctEngineLayout::try_new_with_nullability(
            &spec.distinct_spec,
            effective_top_k,
            (true, separate_group_riders),
            nullability,
        )?
    } else {
        provisional
    };
    Ok(Arc::new(
        chosen
            .with_domain_hints(Some(est_groups), dense_domain)
            .with_est_rows((est_rows > 0).then_some(est_rows)),
    ))
}

#[cfg(test)]
mod c4_tests {
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool, UnboundedMemoryPool};

    use super::*;

    #[test]
    fn admitted_distinct_worker_cap_scales_with_headroom_and_bounds_tight_pools() {
        let unbounded: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
        assert_eq!(admitted_distinct_worker_cap(&unbounded, 16), 16);

        let generous: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
        assert_eq!(admitted_distinct_worker_cap(&generous, 16), 16);

        let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(
            crate::engine::t1::T1_PHASE_MIN_BYTES * 6,
        ));
        assert_eq!(admitted_distinct_worker_cap(&tight, 16), 3);

        let tiny: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024));
        assert_eq!(admitted_distinct_worker_cap(&tiny, 8), 1);
    }
}
