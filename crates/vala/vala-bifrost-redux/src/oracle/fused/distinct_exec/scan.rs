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
        return match prim.ptype() {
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
        };
    }
    if let Some(constant) = unwrapped.as_opt::<Constant>() {
        return scalar_as_usize(constant.scalar());
    }
    if let Some(bp) = unwrapped.as_opt::<BitPacked>() {
        let bw = match bp.bit_widths() {
            BitWidthsView::Global(w) => usize::from(w),
            BitWidthsView::Blocked(block_ends) => {
                // Each 1,024-element block of bit width `w` occupies `w * 128` bytes.
                let bytes_per_bit = FL_CHUNK_SIZE / 8;
                let max_block_bytes = match unwrap_shared(block_ends.clone()).as_opt::<Primitive>()
                {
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
        return Some(unpatched_max);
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
/// For `VarBinView`, `VarBin`, `FSST`, `OnPair`, `Constant`, `Slice`,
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
    if let Some(fsst) = unwrapped.as_opt::<FSST>()
        && let Some(max_len) = max_vortex_uint_value(fsst.uncompressed_lengths())
    {
        return max_len;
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

/// Estimates a conservative decoded Arrow buffer upper bound in bytes for a
/// single Vortex array converted to `target_dt` over `row_count` rows, BEFORE
/// `execute_arrow` allocates.
///
/// Accounts for compressed encodings whose encoded `nbytes()` is far smaller
/// than their decoded Arrow representation (`Constant`, `Dict`, `BitPacked`,
/// `RLE`, `FoR`, `FSST`, `Chunked`, `Struct`), returning at least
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
        return payload.saturating_add(validity_bytes).max(encoded_bytes);
    }

    if let Some(dict) = unwrapped.as_opt::<Dict>() {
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
        // Expanding a dictionary into a flat Arrow column can materialize up
        // to `row_count * max_value_bytes` payload bytes plus Arrow
        // view/offset buffers and validity bitmap.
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
        // zero-copy via `take_varbinview` and only allocates 16 B/row views
        // plus validity, never duplicating payload bytes per row.
        if matches!(target_dt, DataType::Utf8View | DataType::BinaryView) {
            return vals_decoded
                .saturating_add(row_count.saturating_mul(16))
                .saturating_add(validity_bytes)
                .max(encoded_bytes);
        }
        let max_val_bytes = max_vortex_value_bytes(values, target_dt, vals_decoded);
        return row_count
            .saturating_mul(max_val_bytes)
            .saturating_add(row_count.saturating_mul(16))
            .saturating_add(validity_bytes)
            .max(vals_decoded)
            .max(encoded_bytes);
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

/// Per-partition substrate diagnostic counter handles emitted by
/// [`FusedDistinctRidersExec`].
#[derive(Clone)]
struct DistinctSubstrateMetrics {
    /// Storage files opened across workers.
    files_opened: datafusion::physical_plan::metrics::Count,
    /// Physical scans built across workers.
    scans_built: datafusion::physical_plan::metrics::Count,
    /// Column segments scanned across workers.
    segments_scanned: datafusion::physical_plan::metrics::Count,
    /// Scheduled storage bytes scanned across workers.
    bytes_read: datafusion::physical_plan::metrics::Count,
    /// Key/distinct hashes computed across workers.
    hashes_computed: datafusion::physical_plan::metrics::Count,
    /// Dictionary slices materialized/bound across workers.
    dict_slices_materialized: datafusion::physical_plan::metrics::Count,
    /// Proven full-dictionary domains admitted onto cached owner runs across workers.
    full_dict_owner_run_hits: datafusion::physical_plan::metrics::Count,
    /// Rows whose dictionary codes or raw bytes were visited on fallback paths.
    row_code_visits: datafusion::physical_plan::metrics::Count,
    /// Query-arena bytes copied/allocated on fallback paths across workers.
    arena_copied_bytes: datafusion::physical_plan::metrics::Count,
    /// Global bytes distinct fallback tiles/batches across workers.
    fallback_hits: datafusion::physical_plan::metrics::Count,
    /// Nanoseconds spent in ingest (allocated only when `work_diagnostics_enabled()`).
    ingest_ns: Option<datafusion::physical_plan::metrics::Count>,
    /// Nanoseconds spent in merge (allocated only when `work_diagnostics_enabled()`).
    merge_ns: Option<datafusion::physical_plan::metrics::Count>,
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
    let attempt_cancel = crate::oracle::bindings::bindings_for_task(&context)
        .ok()
        .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()));

    crate::oracle::vortex_scan::bind_source_attempt_context(
        &spec.vortex_source,
        attempt_cancel.clone(),
        Some(Arc::clone(&pool)),
    );

    let filtered_fsc = partition_filter.map(|p| {
        let mut fsc = spec.file_scan_config.clone();
        fsc.file_groups = spec
            .file_scan_config
            .file_groups
            .get(p)
            .cloned()
            .into_iter()
            .collect();
        fsc
    });
    let effective_fsc = filtered_fsc.as_ref().unwrap_or(&spec.file_scan_config);
    let target_partitions = context.session_config().target_partitions().max(1);
    let merge_mode = spec.distinct_spec.output_mode;
    let effective_top_k = if merge_mode.is_partial() { None } else { top_k };

    if let Some(tk) = effective_top_k
        && tk.limit == 0
    {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
        ));
    }

    let mut coalesce_res = FusedReservation::new("FusedDistinctRidersExec[coalesce]", &pool);
    coalesce_res.sync_exact(estimate_distinct_coalesce_sched_bytes(
        &effective_fsc.file_groups,
    ))?;
    let coalesced_files = super::top_k_scan::coalesce_full_file_ranges(&effective_fsc.file_groups);
    let total_files = coalesced_files.len();

    let full_dict_col_idx = (!spec.has_filter
        && spec.distinct_spec.is_global()
        && spec.distinct_spec.riders.is_empty()
        && spec.distinct_spec.distincts.len() == 1
        && spec.distinct_spec.distincts[0].val_kind == DistinctValKind::Bytes)
        .then(|| spec.distinct_spec.distincts[0].col_idx);

    let mut whole_dict_files: Vec<(usize, PartitionedFile)> = Vec::new();
    let mut morsel_groups: Vec<Vec<PartitionedFile>> =
        vec![Vec::new(); effective_fsc.file_groups.len()];
    let mut morsel_file_count = 0usize;
    for (group_idx, file) in coalesced_files {
        if full_dict_col_idx.is_some()
            && file.range.is_none()
            && file.extensions.get::<VortexAccessPlan>().is_none()
        {
            whole_dict_files.push((group_idx, file));
        } else if let Some(slot) = morsel_groups.get_mut(group_idx) {
            slot.push(file);
            morsel_file_count = morsel_file_count.saturating_add(1);
        }
    }
    // Reverse so `.pop()` dispatches whole files in deterministic original order.
    whole_dict_files.reverse();
    whole_dict_files.shrink_to_fit();

    let mut scheduler_res = FusedReservation::new("FusedDistinctRidersExec[scheduler]", &pool);
    let (scheduler, mut seeded_morsels) = if morsel_file_count > 0 {
        let mut coalesced_fsc = effective_fsc.clone();
        coalesced_fsc.file_groups = morsel_groups.into_iter().map(FileGroup::new).collect();
        let seed_bytes = target_partitions.saturating_mul(size_of::<(usize, Morsel)>());
        let sched = Arc::new(MorselScheduler::try_new_reserved(
            &coalesced_fsc,
            target_partitions,
            seed_bytes,
            &mut scheduler_res,
        )?);
        let mut seeded = Vec::with_capacity(target_partitions);
        for worker_idx in 0..target_partitions {
            match sched.next_for_worker(worker_idx) {
                Some(first_morsel) => seeded.push(first_morsel),
                None => break,
            }
        }
        (Some(sched), seeded)
    } else {
        drop(morsel_groups);
        (None, Vec::new())
    };
    coalesce_res.sync_exact(estimate_retained_file_queue_bytes(
        &whole_dict_files,
        whole_dict_files.capacity(),
    ))?;

    let whole_dict_count = whole_dict_files.len();
    // Never cap below `seeded_morsels.len()`: a single multi-morsel file
    // (`total_files == 1`) can produce up to `target_partitions` seeded
    // morsels, and every seed must be handed to a worker.
    let worker_count = target_partitions.min(whole_dict_count.max(seeded_morsels.len()));

    let (raw_batch, mut output_res) = if total_files == 0 || worker_count == 0 {
        drop(whole_dict_files);
        drop(coalesce_res);
        drop(scheduler);
        drop(scheduler_res);
        merge_workers_parallel(
            spec.distinct_spec.clone(),
            Vec::new(),
            merge_mode,
            Arc::clone(&pool),
            target_partitions,
            attempt_cancel.as_ref(),
            effective_top_k,
        )
        .await?
    } else {
        let estimated_records = spec
            .file_scan_config
            .statistics()
            .num_rows
            .get_value()
            .map_or(0u64, |&n| u64::try_from(n).unwrap_or(u64::MAX));
        let share_bytes = match pool.memory_limit() {
            datafusion::execution::memory_pool::MemoryLimit::Finite(limit) => {
                let avail = limit.saturating_sub(pool.reserved());
                let divisor = worker_count.max(1).saturating_mul(2);
                u64::try_from((avail / divisor).min(crate::oracle::memory::MAX_OWNER_REGION_BYTES))
                    .unwrap_or(u64::MAX)
            }
            datafusion::execution::memory_pool::MemoryLimit::Infinite
            | datafusion::execution::memory_pool::MemoryLimit::Unknown => 0,
        };
        let whole_dict_queue = Arc::new(Mutex::new(whole_dict_files));
        let needed_cols: Arc<Vec<usize>> = Arc::new(collect_needed_columns(&spec.distinct_spec));
        let scratch_bytes = estimate_tile_scratch_bytes(&needed_cols, &spec.raw_schema);
        let object_store = context
            .runtime_env()
            .object_store(&spec.file_scan_config.object_store_url)?;
        let vx_session = spec.vortex_source.vortex_session().clone();
        let hash_only_cols = composite_front_coded_hash_only_col_ids(&spec);
        let _hash_only_guard = (!hash_only_cols.is_empty()).then(|| {
            crate::oracle::vortex_scan::scoped_bind_hash_only_cols(
                &spec.vortex_source,
                hash_only_cols,
            )
        });

        #[cfg(any(test, feature = "test-support"))]
        if let Some(ref probe) = scan_probe {
            probe
                .workers_spawned
                .store(worker_count, AtomicOrdering::SeqCst);
        }

        let invocation_cancel = match &attempt_cancel {
            Some(parent) => parent.child_token(),
            None => CancellationToken::new(),
        };
        let _cancel_on_drop = CancelOnDropGuard(invocation_cancel.clone());
        let ingest_start = substrate
            .ingest_ns
            .as_ref()
            .map(|_| std::time::Instant::now());
        let mut join_set: tokio::task::JoinSet<DataFusionResult<FusedDistinctAggregator>> =
            tokio::task::JoinSet::new();

        seeded_morsels.reverse();
        for worker_idx in 0..worker_count {
            let first_morsel = seeded_morsels.pop();
            let sched = scheduler.clone();
            let whole_queue = Arc::clone(&whole_dict_queue);
            let spec_w = Arc::clone(&spec);
            let needed_w = Arc::clone(&needed_cols);
            let store_w = Arc::clone(&object_store);
            let pool_w = Arc::clone(&pool);
            let sess_w = vx_session.clone();
            let cancel_w = Some(invocation_cancel.clone());
            let diag_w = diag_rider_rows.clone();
            let files_opened_w = substrate.files_opened.clone();
            let scans_built_w = substrate.scans_built.clone();
            let segments_scanned_w = substrate.segments_scanned.clone();
            let bytes_read_w = substrate.bytes_read.clone();
            let hashes_computed_w = substrate.hashes_computed.clone();
            let dict_slices_w = substrate.dict_slices_materialized.clone();
            let full_dict_owner_run_hits_w = substrate.full_dict_owner_run_hits.clone();
            let row_code_visits_w = substrate.row_code_visits.clone();
            let arena_copied_bytes_w = substrate.arena_copied_bytes.clone();
            let fallback_hits_w = substrate.fallback_hits.clone();
            #[cfg(any(test, feature = "test-support"))]
            let probe_w = scan_probe.clone();

            join_set.spawn(async move {
                let worker_id = u32::try_from(worker_idx).map_err(|_| {
                    DataFusionError::Internal(format!(
                        "worker index {worker_idx} exceeds u32::MAX"
                    ))
                })?;
                let mut aggregator = FusedDistinctAggregator::for_estimate(
                    spec_w.distinct_spec.clone(),
                    Arc::clone(&pool_w),
                    diag_w,
                    worker_id, estimated_records, worker_count.max(target_partitions), share_bytes,
                );
                if let Some(onpair_cache) =
                    crate::oracle::vortex_scan::session_decoded_onpair_cache(&sess_w)
                {
                    aggregator.set_owner_run_cache(Arc::clone(onpair_cache.owner_run_cache()));
                }
                let mut scratch_res = FusedReservation::new(
                    format!("FusedDistinctRidersExec::tile_scratch[{worker_idx}]"),
                    &pool_w,
                );
                scratch_res.sync_exact(scratch_bytes)?;
                let mut col_scratches: Vec<ColTileScratch> =
                    needed_w.iter().map(|_| ColTileScratch::default()).collect();
                let mut tile_cols = TileColsScratch::with_capacity(spec_w.raw_schema.fields().len());
                let mut ctx = sess_w.create_execution_ctx();
                let mut w_files_opened = 0usize;
                let mut w_scans_built = 0usize;
                let mut w_segments_scanned = 0usize;
                let mut w_bytes_read = 0usize;

                #[cfg(any(test, feature = "test-support"))]
                if let Some(ref probe) = probe_w {
                    #[cfg(test)]
                    aggregator.set_forced_composite_hash(probe.forced_composite_hash);
                    probe.enter();
                    if let Some(ref barrier) = probe.overlap_barrier {
                        barrier.wait().await;
                    }
                }

                let pop_whole_file = |queue: &Mutex<Vec<(usize, PartitionedFile)>>| {
                    queue.lock().ok().and_then(|mut guard| guard.pop())
                };

                let scan_res: DataFusionResult<()> = async {
                    // Phase 1: attempt full-dictionary-domain admission on
                    // whole coalesced files before any byte-range splitting.
                    while let Some((group_idx, file)) = pop_whole_file(&whole_queue) {
                        if cancel_w
                            .as_ref()
                            .is_some_and(CancellationToken::is_cancelled)
                        {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        let mut proven_whole_file_all_values_referenced = false;
                        if let Some(d_col_idx) = full_dict_col_idx {
                            let col_field = spec_w.raw_schema.field(d_col_idx);
                            match try_ingest_file_full_dict_domain(
                                &file,
                                col_field,
                                &sess_w,
                                &store_w,
                                &mut scratch_res,
                                &mut aggregator,
                                &mut ctx,
                                cancel_w.as_ref(),
                            )
                            .await?
                            {
                                FullDictFileAdmission::Admitted { slices } => {
                                    w_files_opened = w_files_opened.saturating_add(1);
                                    w_scans_built = w_scans_built.saturating_add(1);
                                    w_segments_scanned = w_segments_scanned.saturating_add(slices);
                                    w_bytes_read =
                                        w_bytes_read.saturating_add(file_scanned_bytes(&file));
                                    #[cfg(any(test, feature = "test-support"))]
                                    if let Some(ref probe) = probe_w {
                                        probe
                                            .full_dict_files_admitted
                                            .fetch_add(1, AtomicOrdering::SeqCst);
                                    }
                                    continue;
                                }
                                FullDictFileAdmission::ProvenWholeFileScan => {
                                    w_files_opened = w_files_opened.saturating_add(1);
                                    proven_whole_file_all_values_referenced = true;
                                }
                                FullDictFileAdmission::Declined { opened_file } => {
                                    if opened_file {
                                        w_files_opened = w_files_opened.saturating_add(1);
                                    }
                                }
                            }
                        }
                        // Open via `VortexSource::open_scan_batches`. When
                        // `proven_whole_file_all_values_referenced` is `true`,
                        // the file footer already proved every column slice is
                        // a fully-referenced `DictLayout` and `open_scan_batches`
                        // supplies `CachedSegments` / `SegmentIdentity` so
                        // `ImmutableFileCache` and `DictOwnerRunCache` hit in O(1).
                        #[cfg(any(test, feature = "test-support"))]
                        if let Some(ref probe) = probe_w {
                            if proven_whole_file_all_values_referenced {
                                probe
                                    .full_dict_files_admitted
                                    .fetch_add(1, AtomicOrdering::SeqCst);
                            } else {
                                probe.record_fallback(&file);
                            }
                        }
                        w_files_opened = w_files_opened.saturating_add(1);
                        w_scans_built = w_scans_built.saturating_add(1);
                        w_bytes_read = w_bytes_read.saturating_add(file_scanned_bytes(&file));
                        let actual_group_idx = partition_filter.unwrap_or(group_idx);
                        let open_fut = spec_w.vortex_source.open_scan_batches(
                            Arc::clone(&store_w),
                            &spec_w.file_scan_config,
                            actual_group_idx,
                            file,
                        )?;
                        let mut batch_stream = match &cancel_w {
                            Some(token) => tokio::select! {
                                biased;
                                () = token.cancelled() => {
                                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                                }
                                res = open_fut => res?,
                            },
                            None => open_fut.await?,
                        };
                        #[cfg(any(test, feature = "test-support"))]
                        if let Some(probe) = &probe_w {
                            probe.scan_opens.fetch_add(1, AtomicOrdering::SeqCst);
                        }
                        loop {
                            let next_item = match &cancel_w {
                                Some(token) => tokio::select! {
                                    biased;
                                    () = token.cancelled() => {
                                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                                    }
                                    item = batch_stream.next() => item,
                                },
                                None => batch_stream.next().await,
                            };
                            let Some(item) = next_item else {
                                break;
                            };
                            let scan_batch = item?;
                            w_segments_scanned = w_segments_scanned.saturating_add(1);
                            consume_distinct_scan_batch_inner(
                                scan_batch,
                                &spec_w.raw_schema,
                                &needed_w,
                                &mut col_scratches,
                                &mut tile_cols,
                                &mut scratch_res,
                                &mut aggregator,
                                &mut ctx,
                                cancel_w.as_ref(),
                                !spec_w.has_filter && spec_w.vortex_source.predicate().is_none(),
                                !spec_w.has_filter && spec_w.vortex_source.predicate().is_none(),
                                proven_whole_file_all_values_referenced
                                    && !spec_w.has_filter
                                    && spec_w.vortex_source.predicate().is_none(),
                            )?;
                        }
                    }

                    // Phase 2: scan morsel-scheduled files (partial byte ranges,
                    // access-planned files, filtered queries, and non-full-dict
                    // distinct queries).
                    let mut next_morsel = first_morsel.or_else(|| {
                        sched
                            .as_ref()
                            .and_then(|s| s.next_for_worker(worker_idx))
                    });
                    while let Some(morsel) = next_morsel {
                        if cancel_w
                            .as_ref()
                            .is_some_and(CancellationToken::is_cancelled)
                        {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        #[cfg(any(test, feature = "test-support"))]
                        if let Some(ref probe) = probe_w {
                            probe.record_fallback(&morsel.file);
                        }
                        let morsel_units = morsel.units;
                        w_files_opened = w_files_opened.saturating_add(1);
                        w_scans_built = w_scans_built.saturating_add(1);
                        w_bytes_read =
                            w_bytes_read.saturating_add(file_scanned_bytes(&morsel.file));
                        let morsel_is_whole_file = morsel.file.range.is_none()
                            && morsel.file.extensions.get::<VortexAccessPlan>().is_none();
                        let actual_group_idx = partition_filter.unwrap_or(morsel.group_idx);
                        let open_fut = spec_w.vortex_source.open_scan_batches(
                            Arc::clone(&store_w),
                            &spec_w.file_scan_config,
                            actual_group_idx,
                            morsel.file,
                        )?;
                        let mut batch_stream = match &cancel_w {
                            Some(token) => tokio::select! {
                                biased;
                                () = token.cancelled() => {
                                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                                }
                                res = open_fut => res?,
                            },
                            None => open_fut.await?,
                        };
                        #[cfg(any(test, feature = "test-support"))]
                        if let Some(probe) = &probe_w {
                            probe.scan_opens.fetch_add(1, AtomicOrdering::SeqCst);
                        }
                        let mut morsel_batches = 0usize;
                        loop {
                            let next_item = match &cancel_w {
                                Some(token) => tokio::select! {
                                    biased;
                                    () = token.cancelled() => {
                                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                                    }
                                    item = batch_stream.next() => item,
                                },
                                None => batch_stream.next().await,
                            };
                            let Some(item) = next_item else {
                                break;
                            };
                            let scan_batch = item?;
                            morsel_batches = morsel_batches.saturating_add(1);
                            w_segments_scanned = w_segments_scanned.saturating_add(1);
                            consume_distinct_scan_batch_inner(
                                scan_batch,
                                &spec_w.raw_schema,
                                &needed_w,
                                &mut col_scratches,
                                &mut tile_cols,
                                &mut scratch_res,
                                &mut aggregator,
                                &mut ctx,
                                cancel_w.as_ref(),
                                !spec_w.has_filter && spec_w.vortex_source.predicate().is_none(),
                                !spec_w.has_filter
                                    && spec_w.vortex_source.predicate().is_none()
                                    && morsel_is_whole_file,
                                false,
                            )?;
                        }
                        if morsel_batches == 0
                            && let Some(s) = sched.as_ref()
                        {
                            s.record_skipped_for_worker(worker_idx, morsel_units);
                        }
                        next_morsel = sched
                            .as_ref()
                            .and_then(|s| s.next_for_worker(worker_idx));
                    }
                    Ok(())
                }
                .await;

                #[cfg(any(test, feature = "test-support"))]
                if let Some(ref probe) = probe_w {
                    probe.leave();
                }

                aggregator.unbind_dict_caches();
                drop(tile_cols);
                drop(col_scratches);
                drop(scratch_res);
                scan_res?;
                files_opened_w.add(w_files_opened);
                scans_built_w.add(w_scans_built);
                segments_scanned_w.add(w_segments_scanned);
                bytes_read_w.add(w_bytes_read);
                hashes_computed_w.add(aggregator.hashes_computed());
                dict_slices_w.add(aggregator.dict_slices_materialized());
                full_dict_owner_run_hits_w.add(aggregator.full_dict_owner_run_hits());
                row_code_visits_w.add(aggregator.row_code_visits());
                arena_copied_bytes_w.add(aggregator.arena_copied_bytes());
                fallback_hits_w.add(aggregator.fallback_hits());
                Ok(aggregator)
            });
        }

        let mut workers = Vec::with_capacity(worker_count);
        while let Some(joined) = match &attempt_cancel {
            Some(token) => tokio::select! {
                biased;
                () = token.cancelled() => {
                    invocation_cancel.cancel();
                    abort_and_drain_join_set(&mut join_set).await;
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                res = join_set.join_next() => res,
            },
            None => join_set.join_next().await,
        } {
            match joined {
                Ok(Ok(agg)) => workers.push(agg),
                Ok(Err(err)) => {
                    invocation_cancel.cancel();
                    abort_and_drain_join_set(&mut join_set).await;
                    return Err(err);
                }
                Err(join_err) => {
                    invocation_cancel.cancel();
                    abort_and_drain_join_set(&mut join_set).await;
                    return Err(DataFusionError::Execution(format!(
                        "FusedDistinctRidersExec worker task failed: {join_err}"
                    )));
                }
            }
        }
        debug_assert!(
            seeded_morsels.is_empty(),
            "every seeded morsel must be dispatched to a worker"
        );
        drop(whole_dict_queue);
        drop(coalesce_res);
        drop(scheduler);
        drop(scheduler_res);
        if let (Some(start), Some(counter)) = (ingest_start, substrate.ingest_ns.as_ref()) {
            counter.add(usize::try_from(start.elapsed().as_nanos()).unwrap_or(usize::MAX));
        }

        let merge_start = substrate
            .merge_ns
            .as_ref()
            .map(|_| std::time::Instant::now());
        #[cfg(any(test, feature = "test-support"))]
        let merge_diag = scan_probe
            .as_ref()
            .map(|_| Arc::new(super::distinct::GroupedMergeDiagnostics::default()));
        #[cfg(any(test, feature = "test-support"))]
        if let Some(ref probe) = scan_probe {
            use std::sync::atomic::Ordering;
            for agg in &workers {
                probe
                    .composite_rows
                    .fetch_add(agg.composite_rows, Ordering::Relaxed);
                probe
                    .composite_dictionary_rows
                    .fetch_add(agg.composite_dictionary_rows, Ordering::Relaxed);
                probe
                    .composite_fallback_rows
                    .fetch_add(agg.composite_fallback_rows, Ordering::Relaxed);
                #[cfg(test)]
                probe
                    .composite_front_coded_rows
                    .fetch_add(agg.composite_front_coded_rows, Ordering::Relaxed);
                #[cfg(test)]
                probe
                    .forced_composite_hash_hits
                    .fetch_add(agg.forced_composite_hash_hits, Ordering::Relaxed);
                #[cfg(test)]
                probe
                    .arena_copied_bytes
                    .fetch_add(agg.arena_allocated_bytes(), Ordering::Relaxed);
            }
        }
        let merged = super::distinct::merge_workers_parallel_impl(
            spec.distinct_spec.clone(),
            workers,
            merge_mode,
            Arc::clone(&pool),
            target_partitions,
            Some(&invocation_cancel),
            effective_top_k,
            #[cfg(any(test, feature = "test-support"))]
            merge_diag.clone(),
        )
        .await?;
        #[cfg(any(test, feature = "test-support"))]
        if let (Some(probe), Some(diag)) = (scan_probe.as_ref(), merge_diag.as_ref()) {
            use std::sync::atomic::Ordering;
            probe.composite_groups_folded.fetch_add(
                diag.composite_groups_folded.load(Ordering::Relaxed),
                Ordering::Relaxed,
            );
            probe.composite_unique_pairs.fetch_add(
                diag.composite_unique_pairs.load(Ordering::Relaxed),
                Ordering::Relaxed,
            );
            probe.composite_candidate_allocations.fetch_add(
                diag.composite_candidate_allocations.load(Ordering::Relaxed),
                Ordering::Relaxed,
            );
            probe.composite_max_worker_heap_len.fetch_max(
                diag.composite_max_worker_heap_len.load(Ordering::Relaxed),
                Ordering::Relaxed,
            );
            probe.composite_max_final_heap_len.fetch_max(
                diag.composite_max_final_heap_len.load(Ordering::Relaxed),
                Ordering::Relaxed,
            );
            probe.composite_winner_strings.fetch_add(
                diag.composite_winner_strings.load(Ordering::Relaxed),
                Ordering::Relaxed,
            );
        }
        if let (Some(start), Some(counter)) = (merge_start, substrate.merge_ns.as_ref()) {
            counter.add(usize::try_from(start.elapsed().as_nanos()).unwrap_or(usize::MAX));
        }
        merged
    };

    if raw_batch.num_rows() == 0
        && spec.distinct_spec.is_global()
        && !spec.distinct_spec.output_mode.is_partial()
        && !effective_top_k.is_some_and(|tk| tk.limit == 0 || tk.offset >= 1)
    {
        let batch = emit_empty_global_distinct_batch(&spec)?;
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
