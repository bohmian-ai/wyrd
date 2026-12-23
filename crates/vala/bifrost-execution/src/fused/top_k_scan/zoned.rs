/// Maximum concurrent Vortex file opens when reading per-granule `Zoned`
/// statistics for the leading sort column.
const ZONED_BOUND_READ_CONCURRENCY: usize = 16;

/// Maps a typed primitive slice plus its validity mask into `Vec<Option<StatScalar>>`.
fn map_zoned_prim_slice<T: Copy>(
    slice: &[T],
    mask: &Mask,
    convert: impl Fn(T) -> StatScalar,
) -> Vec<Option<StatScalar>> {
    let all_valid = matches!(mask, Mask::AllTrue(_));
    slice
        .iter()
        .enumerate()
        .map(|(i, &v)| (all_valid || mask.value(i)).then(|| convert(v)))
        .collect()
}

/// Canonicalizes a primitive `Zoned` stats column into `Vec<Option<StatScalar>>`.
fn extract_zoned_primitive_scalars(
    arr: &VortexArrayRef,
    exec: &mut ExecutionCtx,
) -> Vec<Option<StatScalar>> {
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::dtype::PType;

    let len = arr.len();
    let Ok(prim) = arr.clone().execute::<PrimitiveArray>(exec) else {
        return vec![None; len];
    };
    let Ok(mask) = prim.validity().and_then(|v| v.execute_mask(len, exec)) else {
        return vec![None; len];
    };
    match prim.ptype() {
        PType::I8 => map_zoned_prim_slice(prim.as_slice::<i8>(), &mask, |v| {
            StatScalar::I64(i64::from(v))
        }),
        PType::I16 => map_zoned_prim_slice(prim.as_slice::<i16>(), &mask, |v| {
            StatScalar::I64(i64::from(v))
        }),
        PType::I32 => map_zoned_prim_slice(prim.as_slice::<i32>(), &mask, |v| {
            StatScalar::I64(i64::from(v))
        }),
        PType::I64 => map_zoned_prim_slice(prim.as_slice::<i64>(), &mask, StatScalar::I64),
        PType::U8 => map_zoned_prim_slice(prim.as_slice::<u8>(), &mask, |v| {
            StatScalar::U64(u64::from(v))
        }),
        PType::U16 => map_zoned_prim_slice(prim.as_slice::<u16>(), &mask, |v| {
            StatScalar::U64(u64::from(v))
        }),
        PType::U32 => map_zoned_prim_slice(prim.as_slice::<u32>(), &mask, |v| {
            StatScalar::U64(u64::from(v))
        }),
        PType::U64 => map_zoned_prim_slice(prim.as_slice::<u64>(), &mask, StatScalar::U64),
        PType::F16 => map_zoned_prim_slice(
            prim.as_slice::<vortex::array::dtype::half::f16>(),
            &mask,
            |v| StatScalar::F64(f64::from(v)),
        ),
        PType::F32 => map_zoned_prim_slice(prim.as_slice::<f32>(), &mask, |v| {
            StatScalar::F64(f64::from(v))
        }),
        PType::F64 => map_zoned_prim_slice(prim.as_slice::<f64>(), &mask, StatScalar::F64),
    }
}

/// Canonicalizes a `Zoned` stats `min`/`max` column into `Vec<Option<StatScalar>>`,
/// unwrapping `DType::Extension` (e.g., `Timestamp`/`Date`) into its storage array.
fn extract_zoned_stat_scalars(
    arr: &VortexArrayRef,
    exec: &mut ExecutionCtx,
) -> Vec<Option<StatScalar>> {
    use vortex::array::arrays::bool::BoolArrayExt as _;
    use vortex::array::arrays::extension::ExtensionArrayExt as _;
    use vortex::array::arrays::{BoolArray, ExtensionArray};
    use vortex::array::dtype::DType;

    let len = arr.len();
    match arr.dtype() {
        DType::Extension(_) => {
            let Ok(ext) = arr.clone().execute::<ExtensionArray>(exec) else {
                return vec![None; len];
            };
            extract_zoned_stat_scalars(ext.storage_array(), exec)
        }
        DType::Primitive(_, _) => extract_zoned_primitive_scalars(arr, exec),
        DType::Bool(_) => {
            let Ok(bool_arr) = arr.clone().execute::<BoolArray>(exec) else {
                return vec![None; len];
            };
            let Ok(mask) = bool_arr.validity().and_then(|v| v.execute_mask(len, exec)) else {
                return vec![None; len];
            };
            let all_valid = matches!(mask, Mask::AllTrue(_));
            let bits = bool_arr.to_bit_buffer();
            (0..len)
                .map(|i| (all_valid || mask.value(i)).then(|| StatScalar::Bool(bits.value(i))))
                .collect()
        }
        DType::Utf8(_) | DType::Binary(_) => {
            let Ok(vbv) = arr.clone().execute::<VarBinViewArray>(exec) else {
                return vec![None; len];
            };
            let Ok(mask) = vbv.validity().and_then(|v| v.execute_mask(len, exec)) else {
                return vec![None; len];
            };
            let all_valid = matches!(mask, Mask::AllTrue(_));
            (0..len)
                .map(|i| {
                    (all_valid || mask.value(i))
                        .then(|| StatScalar::Bytes(vbv.bytes_at(i).as_slice().to_vec()))
                })
                .collect()
        }
        _ => vec![None; len],
    }
}

/// Canonicalizes a boolean truncation flag column from a `Zoned` stats struct.
fn extract_zoned_bool_flags(arr: &VortexArrayRef, exec: &mut ExecutionCtx) -> Vec<bool> {
    use vortex::array::arrays::BoolArray;
    use vortex::array::arrays::bool::BoolArrayExt as _;

    let len = arr.len();
    let Ok(bool_arr) = arr.clone().execute::<BoolArray>(exec) else {
        return vec![true; len];
    };
    let Ok(mask) = bool_arr.validity().and_then(|v| v.execute_mask(len, exec)) else {
        return vec![true; len];
    };
    let all_valid = matches!(mask, Mask::AllTrue(_));
    let bits = bool_arr.to_bit_buffer();
    (0..len)
        .map(|i| (all_valid || mask.value(i)) && bits.value(i))
        .collect()
}

/// Canonicalizes an unsigned integer count column (`null_count` / `nan_count`)
/// from a `Zoned` stats struct.
fn extract_zoned_u64_counts(arr: &VortexArrayRef, exec: &mut ExecutionCtx) -> Vec<Option<u64>> {
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::dtype::PType;

    let len = arr.len();
    let Ok(prim) = arr.clone().execute::<PrimitiveArray>(exec) else {
        return vec![None; len];
    };
    let Ok(mask) = prim.validity().and_then(|v| v.execute_mask(len, exec)) else {
        return vec![None; len];
    };
    let all_valid = matches!(mask, Mask::AllTrue(_));
    let mut out = Vec::with_capacity(len);
    match prim.ptype() {
        PType::U8 => {
            for (i, &v) in prim.as_slice::<u8>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(u64::from(v)));
            }
        }
        PType::U16 => {
            for (i, &v) in prim.as_slice::<u16>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(u64::from(v)));
            }
        }
        PType::U32 => {
            for (i, &v) in prim.as_slice::<u32>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(u64::from(v)));
            }
        }
        PType::U64 => {
            for (i, &v) in prim.as_slice::<u64>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(v));
            }
        }
        PType::I32 => {
            for (i, &v) in prim.as_slice::<i32>().iter().enumerate() {
                out.push(
                    (all_valid || mask.value(i))
                        .then(|| u64::try_from(v).ok())
                        .flatten(),
                );
            }
        }
        PType::I64 => {
            for (i, &v) in prim.as_slice::<i64>().iter().enumerate() {
                out.push(
                    (all_valid || mask.value(i))
                        .then(|| u64::try_from(v).ok())
                        .flatten(),
                );
            }
        }
        _ => out.resize(len, None),
    }
    out
}

/// One contiguous `Zoned` layout span inside a column's layout tree.
struct ZonedLayoutSpan {
    /// Cumulative file-relative starting row index of this `Zoned` span.
    row_offset: u64,
    /// Row count owned strictly by this `Zoned` span.
    row_count: u64,
    /// Number of zones recorded in this `Zoned` span's stats child.
    nzones: usize,
    /// Zone length (rows per full zone) in this `Zoned` span.
    zone_len: usize,
    /// Whether the underlying column dtype is nullable.
    col_nullable: bool,
    /// Whether the underlying column dtype is floating-point (`F16`/`F32`/`F64`).
    is_float_col: bool,
    /// Reference to the `Zoned` layout node.
    layout: vortex::layout::LayoutRef,
}

/// Opened Vortex file paired with its leading column layout and pre-counted
/// `Zoned` span count (discovered with zero `Vec<ZonedLayoutSpan>` allocation
/// so spans are pre-admitted on `sched_res` before materialization).
struct OpenedZonedColumnHeader {
    /// Opened Vortex file handle providing `segment_source` and retained for Phase 2.
    file: Arc<vortex::file::VortexFile>,
    /// Total row count of the file.
    row_count: u64,
    /// Root column layout for the leading sort column (empty file -> `None`).
    col_layout: Option<vortex::layout::LayoutRef>,
    /// Exact number of `ZonedLayoutSpan`s beneath `col_layout`.
    span_count: usize,
    /// Total number of zones across all `Zoned` spans beneath `col_layout`.
    total_nzones: usize,
}

/// Opened Vortex file paired with its materialized, pre-admitted contiguous
/// `Zoned` layout spans for the leading sort column.
struct OpenedZonedColumnPlan {
    /// Opened Vortex file handle providing `segment_source`.
    file: Arc<vortex::file::VortexFile>,
    /// Total row count of the file.
    row_count: u64,
    /// Ordered, contiguous `Zoned` spans covering `0..row_count`.
    spans: Vec<ZonedLayoutSpan>,
}

/// Collects every `Zoned` layout span beneath `layout` in exact row order with
/// cumulative file-relative row offsets into pre-reserved `out` via the
/// canonical [`crate::vortex::evidence::visit_zoned_spans`] walker.
///
/// Returns `false` if ANY branch lacks `Zoned` coverage or fails to match
/// `layout.row_count()` contiguously so callers decline expansion instead of
/// dropping chunks or extending bounds past a chunk boundary.
fn collect_zoned_spans(layout: &vortex::layout::LayoutRef, out: &mut Vec<ZonedLayoutSpan>) -> bool {
    use vortex::array::dtype::{DType, PType};

    crate::vortex::evidence::visit_zoned_spans(layout, |span| {
        let col_nullable = span.layout.dtype().is_nullable();
        let is_float_col = matches!(
            span.layout.dtype(),
            DType::Primitive(PType::F16 | PType::F32 | PType::F64, _)
        );
        out.push(ZonedLayoutSpan {
            row_offset: span.row_offset,
            row_count: span.row_count,
            nzones: span.nzones,
            zone_len: span.zone_len,
            col_nullable,
            is_float_col,
            layout: span.layout.clone(),
        });
        true
    })
}

/// Opens one unsliced Vortex file and counts its `Zoned` layout spans for
/// `leading_col_name` with zero `Vec<ZonedLayoutSpan>` or stats-array
/// allocation so callers can pre-admit span storage on `sched_res` first.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
async fn open_primary_col_zoned_header(
    session: &VortexSession,
    object_store: &Arc<dyn datafusion::object_store::ObjectStore>,
    file: &PartitionedFile,
    leading_col_name: &str,
    cancel: &CancellationToken,
) -> DataFusionResult<Option<OpenedZonedColumnHeader>> {
    check_cancelled(Some(cancel))?;
    let open_fut =
        crate::vortex_scan::open_session_vortex_file(session, object_store, file);
    let opened = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = open_fut => match res {
            Ok(f) => f,
            Err(_) => return Ok(None),
        },
    };

    // Only `leading_col_name`'s zones are read through this handle before
    // payload, so acquire them alone rather than as part of a coalesced span.
    let opened = Arc::new(crate::vortex_scan::acquire_session_metadata(
        session,
        object_store,
        file,
        opened,
    ));
    let row_count = opened.row_count();
    if row_count == 0 {
        return Ok(Some(OpenedZonedColumnHeader {
            file: opened,
            row_count: 0,
            col_layout: None,
            span_count: 0,
            total_nzones: 0,
        }));
    }
    let Some(struct_fields) = opened.footer().dtype().as_struct_fields_opt() else {
        return Ok(None);
    };
    let Some(col_idx) = struct_fields.find(leading_col_name) else {
        return Ok(None);
    };
    // In Vortex `StructLayout`, slot 0 is reserved for optional struct validity
    // and field `col_idx` always occupies slot `col_idx + 1`.
    let Ok(Some(col_layout)) = opened.footer().layout().slot(col_idx + 1) else {
        return Ok(None);
    };
    if col_layout.row_count() != row_count {
        return Ok(None);
    }

    let Some((span_count, total_nzones)) = crate::vortex::evidence::count_zoned_spans(&col_layout)
    else {
        return Ok(None);
    };

    Ok(Some(OpenedZonedColumnHeader {
        file: opened,
        row_count,
        col_layout: Some(col_layout),
        span_count,
        total_nzones,
    }))
}

/// Materializes an [`OpenedZonedColumnHeader`] into an [`OpenedZonedColumnPlan`]
/// after the caller has pre-admitted `header.span_count * size_of::<ZonedLayoutSpan>()`
/// against `sched_res`.
fn materialize_zoned_column_plan(header: OpenedZonedColumnHeader) -> Option<OpenedZonedColumnPlan> {
    let Some(col_layout) = header.col_layout else {
        return Some(OpenedZonedColumnPlan {
            file: header.file,
            row_count: 0,
            spans: Vec::new(),
        });
    };
    let mut spans = Vec::with_capacity(header.span_count);
    if !collect_zoned_spans(&col_layout, &mut spans) {
        return None;
    }
    let mut expected_cursor = 0_u64;
    for span in &spans {
        if span.row_offset != expected_cursor {
            return None;
        }
        expected_cursor = expected_cursor.saturating_add(span.row_count);
    }
    if expected_cursor != header.row_count {
        return None;
    }
    Some(OpenedZonedColumnPlan {
        file: header.file,
        row_count: header.row_count,
        spans,
    })
}

/// Test convenience helper that opens and materializes one file's zoned plan.
#[cfg(test)]
async fn open_primary_col_zoned_plan(
    session: &VortexSession,
    object_store: &Arc<dyn datafusion::object_store::ObjectStore>,
    file: &PartitionedFile,
    leading_col_name: &str,
    cancel: &CancellationToken,
) -> DataFusionResult<Option<OpenedZonedColumnPlan>> {
    let header =
        open_primary_col_zoned_header(session, object_store, file, leading_col_name, cancel)
            .await?;
    Ok(header.and_then(materialize_zoned_column_plan))
}

/// Appends decoded [`GranuleStats`] from one `Zoned` stats struct array into
/// `granules`, returning `false` when neither `min` nor `max` is present or
/// when the zones fail to cover `0..span.row_count`.
fn append_zoned_span_stats(
    stats: &vortex::array::arrays::StructArray,
    span: &ZonedLayoutSpan,
    exec: &mut ExecutionCtx,
    granules: &mut Vec<GranuleStats>,
) -> bool {
    use vortex::array::arrays::struct_::StructArrayExt as _;

    let names = stats.names();
    let find_col = |prefixes: &[&str]| -> Option<usize> {
        names.iter().position(|n| {
            let s = n.as_ref();
            prefixes.iter().any(|p| s == *p || s.starts_with(p))
        })
    };
    let min_idx = find_col(&["min", "vortex.min", "vortex.bounded_min"]);
    let max_idx = find_col(&["max", "vortex.max", "vortex.bounded_max"]);
    if min_idx.is_none() && max_idx.is_none() {
        return false;
    }
    let min_trunc_idx = find_col(&["min_is_truncated"]);
    let max_trunc_idx = find_col(&["max_is_truncated"]);
    let null_idx = find_col(&["null_count", "vortex.null_count"]);
    let nan_idx = find_col(&["nan_count", "vortex.nan_count"]);

    let mut mins_iter = min_idx
        .map(|i| extract_zoned_stat_scalars(stats.unmasked_field(i), exec))
        .map(IntoIterator::into_iter);
    let mut maxs_iter = max_idx
        .map(|i| extract_zoned_stat_scalars(stats.unmasked_field(i), exec))
        .map(IntoIterator::into_iter);
    let min_truncs = min_trunc_idx.map(|i| extract_zoned_bool_flags(stats.unmasked_field(i), exec));
    let max_truncs = max_trunc_idx.map(|i| extract_zoned_bool_flags(stats.unmasked_field(i), exec));
    let nulls = null_idx.map(|i| extract_zoned_u64_counts(stats.unmasked_field(i), exec));
    let nans = nan_idx.map(|i| extract_zoned_u64_counts(stats.unmasked_field(i), exec));

    let mut chunk_covered = 0_u64;
    for z in 0..stats.len() {
        let local_start = (z as u64).saturating_mul(span.zone_len as u64);
        let local_end = local_start
            .saturating_add(span.zone_len as u64)
            .min(span.row_count);
        if local_start >= local_end {
            continue;
        }
        let zone_rows = local_end.saturating_sub(local_start);
        chunk_covered = local_end;
        let min = mins_iter.as_mut().and_then(Iterator::next).flatten();
        let max = maxs_iter.as_mut().and_then(Iterator::next).flatten();
        let truncated = min_truncs
            .as_ref()
            .and_then(|v| v.get(z).copied())
            .unwrap_or(false)
            || max_truncs
                .as_ref()
                .and_then(|v| v.get(z).copied())
                .unwrap_or(false);
        let raw_nulls = nulls.as_ref().and_then(|v| v.get(z).copied().flatten());
        let raw_nans = nans.as_ref().and_then(|v| v.get(z).copied().flatten());
        let null_count = raw_nulls.or((!span.col_nullable).then_some(0));
        let nan_count = raw_nans.or((!span.is_float_col).then_some(0));
        let exact = !truncated && null_count.is_some() && nan_count.is_some();
        let non_null =
            null_count.map(|nc| u32::try_from(zone_rows.saturating_sub(nc)).unwrap_or(u32::MAX));
        granules.push(GranuleStats {
            row_range: (
                span.row_offset.saturating_add(local_start),
                span.row_offset.saturating_add(local_end),
            ),
            min,
            max,
            non_null,
            null_count: null_count.map(|nc| u32::try_from(nc).unwrap_or(u32::MAX)),
            nan_count: nan_count.map(|nc| u32::try_from(nc).unwrap_or(u32::MAX)),
            sum_i128: None,
            sum_overflow: false,
            dict_code_range: None,
            exact,
        });
    }
    chunk_covered == span.row_count
}

/// Decodes every `Zoned` span in `plan` into contiguous file-relative
/// [`GranuleStats`] with chunk-local row clamping.
///
/// Returns `Ok(None)` if any span lacks readable stats or fails to cover
/// `0..plan.row_count` contiguously.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
async fn read_zoned_plan_granules(
    session: &VortexSession,
    plan: &OpenedZonedColumnPlan,
    cancel: &CancellationToken,
) -> DataFusionResult<Option<Vec<GranuleStats>>> {
    use vortex::array::arrays::StructArray;
    use vortex::layout::LayoutReaderContext;

    if plan.row_count == 0 {
        return Ok(Some(Vec::new()));
    }
    let total_nzones: usize = plan
        .spans
        .iter()
        .map(|s| s.nzones)
        .fold(0_usize, usize::saturating_add);
    let mut granules = Vec::with_capacity(total_nzones);

    for span in &plan.spans {
        check_cancelled(Some(cancel))?;
        let Ok(Some(stats_layout)) = span.layout.slot(1) else {
            return Ok(None);
        };
        let Ok(reader) = stats_layout.new_reader(
            Arc::from("topk_zoned_bounds"),
            plan.file.segment_source(),
            session,
            &LayoutReaderContext::default(),
        ) else {
            return Ok(None);
        };
        let Ok(expr) = vortex::expr::root().bind(stats_layout.dtype()) else {
            return Ok(None);
        };
        let Ok(eval_fut) = reader.projection_evaluation(
            &(0..span.nzones as u64),
            &expr,
            vortex::array::MaskFuture::ready(Mask::new_true(span.nzones)),
        ) else {
            return Ok(None);
        };
        let stats_arr = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            res = eval_fut => match res {
                Ok(a) => a,
                Err(_) => return Ok(None),
            },
        };
        let mut exec = session.create_execution_ctx();
        let Ok(stats) = stats_arr.execute::<StructArray>(&mut exec) else {
            return Ok(None);
        };
        if !append_zoned_span_stats(&stats, span, &mut exec, &mut granules) {
            return Ok(None);
        }
    }

    // Final exact contiguous coverage guard over `[0, plan.row_count)`.
    let mut cursor = 0_u64;
    for g in &granules {
        if g.row_range.0 != cursor || g.row_range.1 <= g.row_range.0 {
            return Ok(None);
        }
        cursor = g.row_range.1;
    }
    Ok((cursor == plan.row_count).then_some(granules))
}

/// Collapses repartitioned byte-range slices that contiguously and
/// non-overlappingly cover an entire physical file (`0..file.object_meta.size`)
/// with no [`VortexAccessPlan`] extension back into a single unsliced
/// [`PartitionedFile`] (`range: None`), returning `(group_idx, file)` pairs in
/// deterministic order.
///
/// Any file whose slices do not contiguously cover `0..size` (partial subsets,
/// gaps, overlaps, mismatched sizes or partition values, zero-byte files, or
/// any slice carrying a [`VortexAccessPlan`]) is left completely untouched with
/// its original ranged slices preserved verbatim. Already-unsliced files
/// (`range: None`) are preserved untouched.
#[must_use]
pub(crate) fn coalesce_full_file_ranges(
    file_groups: &[datafusion::datasource::physical_plan::FileGroup],
) -> Vec<(usize, PartitionedFile)> {
    /// Per-entry action decided after inspecting all slices for a physical path.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CoalesceAction {
        /// Keep the original `PartitionedFile` unchanged.
        KeepOriginal,
        /// Collapse all slices of this path into one unsliced `PartitionedFile`.
        CollapseToUnsliced,
        /// Drop this secondary slice because it was merged into `CollapseToUnsliced`.
        DropMerged,
    }

    let total: usize = file_groups.iter().map(|group| group.files().len()).sum();
    let mut entries: Vec<(usize, &PartitionedFile)> = Vec::with_capacity(total);
    for (group_idx, group) in file_groups.iter().enumerate() {
        for file in group.files() {
            entries.push((group_idx, file));
        }
    }
    if entries.is_empty() {
        return Vec::new();
    }

    let mut by_path: HashMap<&str, Vec<usize>> = HashMap::with_capacity(entries.len());
    for (idx, (_, file)) in entries.iter().enumerate() {
        by_path
            .entry(file.object_meta.location.as_ref())
            .or_default()
            .push(idx);
    }

    let mut actions = vec![CoalesceAction::KeepOriginal; entries.len()];
    for indices in by_path.values() {
        let first = entries[indices[0]].1;
        let file_size = first.object_meta.size;
        let Ok(size_i64) = i64::try_from(file_size) else {
            continue;
        };
        if size_i64 <= 0 {
            continue;
        }
        let mut ranges: Vec<(i64, i64)> = Vec::with_capacity(indices.len());
        let mut eligible = true;
        for &entry_idx in indices {
            let file = entries[entry_idx].1;
            let Some(ref range) = file.range else {
                eligible = false;
                break;
            };
            if file.object_meta.size != file_size
                || file.partition_values != first.partition_values
                || file.extensions.get::<VortexAccessPlan>().is_some()
            {
                eligible = false;
                break;
            }
            ranges.push((range.start, range.end));
        }
        if !eligible {
            continue;
        }
        ranges.sort_unstable();
        let mut cursor = 0_i64;
        let mut contiguous = true;
        for (start, end) in ranges {
            if start != cursor || end <= start {
                contiguous = false;
                break;
            }
            cursor = end;
        }
        if contiguous && cursor == size_i64 {
            actions[indices[0]] = CoalesceAction::CollapseToUnsliced;
            for &entry_idx in &indices[1..] {
                actions[entry_idx] = CoalesceAction::DropMerged;
            }
        }
    }

    let mut out = Vec::with_capacity(entries.len());
    for ((group_idx, file), action) in entries.into_iter().zip(actions) {
        match action {
            CoalesceAction::KeepOriginal => out.push((group_idx, file.clone())),
            CoalesceAction::CollapseToUnsliced => {
                let mut unsliced = file.clone();
                unsliced.range = None;
                out.push((group_idx, unsliced));
            }
            CoalesceAction::DropMerged => {}
        }
    }
    out
}

/// Upper bound on the heap bytes [`coalesce_full_file_ranges`] holds at its
/// peak over `file_groups`: the entry, path-index, action, and range tables it
/// builds plus the returned `(group_idx, file)` clones, so a caller can admit
/// the whole peak before coalescing.
///
/// Per-path index lists grow by doubling from four slots, so each holds at
/// most four slots per entry; every other table is sized exactly.
#[must_use]
pub(crate) fn coalesce_full_file_ranges_peak_bytes(
    file_groups: &[datafusion::datasource::physical_plan::FileGroup],
) -> usize {
    let (count, owned) = file_groups
        .iter()
        .flat_map(datafusion::datasource::physical_plan::FileGroup::files)
        .fold((0_usize, 0_usize), |(count, owned), file| {
            (
                count.saturating_add(1),
                owned.saturating_add(partitioned_file_owned_bytes(file)),
            )
        });
    let per_entry = size_of::<(usize, &PartitionedFile)>()
        .saturating_add(size_of::<usize>().saturating_mul(4))
        .saturating_add(size_of::<u8>())
        .saturating_add(size_of::<(i64, i64)>())
        .saturating_add(size_of::<(usize, PartitionedFile)>());
    count
        .saturating_mul(per_entry)
        .saturating_add(swiss_table_backing_bytes::<&str, Vec<usize>>(count))
        .saturating_add(owned)
}

/// Minimum average granules per file in the first rank-ordered wave for
/// filtered (or non-pre-pruned) `Zoned` Top-K scans.
///
/// Starting at `2` granules/file (~16K rows/file) lets filtered queries
/// (`Q23`–`Q26`) arm the K-th winning bound and push the dynamic bound filter
/// into subsequent waves immediately while geometric `4x` growth keeps total
/// `VortexAccessPlan` opens bounded at `O(files * log4(granules))`.
const MIN_GRANULES_PER_FILE_WAVE: usize = 2;

/// Geometric growth multiplier between consecutive rank-ordered waves so total
/// `VortexAccessPlan` opens stay bounded (`O(files * log(granules))`) even when
/// a selective predicate must scan through many waves.
const ZONED_BATCH_GROWTH_FACTOR: usize = 4;

/// Computes the exact provable pre-scan leading-key cutoff for an unfiltered
/// `ORDER BY col LIMIT heap_limit` query from exact per-granule `(min, max,
/// null_count, non_null)` statistics.
///
/// Returns `Ok(Some(cutoff))` when exact, NaN-free granules guarantee at least
/// `heap_limit` rows with leading key `<= cutoff` under `primary_opts`. Any
/// granule whose `best_possible` is strictly greater than `cutoff`
/// (`Ordering::Greater`) cannot contribute to the top `heap_limit` (not even
/// via ties, which compare `Ordering::Equal`) and may be dropped before opening
/// any scan.
///
/// Pre-admits all temporary bucket and sort scratch memory on `sched_res`
/// BEFORE allocating; returns `Err(())` on reservation failure so the caller
/// can fall back cleanly.
///
/// Caller MUST only invoke this when the Phase 1 scan has NO filter predicate
/// (`predicate.is_none()`).
fn compute_unfiltered_prescan_cutoff(
    prunable_granules: &[(SortVal, usize, usize, GranuleStats)],
    primary_dt: &DataType,
    primary_opts: SortOptions,
    heap_limit: usize,
    base_live_bytes: usize,
    sched_res: &mut FusedReservation,
) -> Result<Option<SortVal>, ()> {
    if heap_limit == 0 || prunable_granules.is_empty() {
        return Ok(None);
    }
    let is_float = matches!(primary_dt, DataType::Float32 | DataType::Float64);

    // Zero-allocation sizing pass for pre-admission.
    let mut bucket_count = 0_usize;
    let mut bucket_heap_bytes = 0_usize;
    for (_, _, _, g) in prunable_granules {
        if !g.exact || (is_float && g.nan_count != Some(0)) {
            continue;
        }
        let total_rows = g.row_range.1.saturating_sub(g.row_range.0);
        if total_rows == 0 {
            continue;
        }
        let (Some(nc), Some(nn)) = (g.null_count, g.non_null) else {
            continue;
        };
        if u64::from(nc).saturating_add(u64::from(nn)) > total_rows {
            continue;
        }
        if nc > 0 {
            bucket_count = bucket_count.saturating_add(1);
        }
        if nn > 0 {
            let raw_worst = if primary_opts.descending {
                g.min.as_ref()
            } else {
                g.max.as_ref()
            };
            if let Some(raw) = raw_worst
                && SortVal::from_stat_scalar(raw, primary_dt).is_some()
            {
                bucket_count = bucket_count.saturating_add(1);
                bucket_heap_bytes = bucket_heap_bytes.saturating_add(stat_scalar_heap_bytes(raw));
            }
        }
    }
    if bucket_count == 0 {
        return Ok(None);
    }

    let vec_bytes = bucket_count
        .saturating_mul(size_of::<(SortVal, u64)>())
        .saturating_add(bucket_heap_bytes);
    if sched_res
        .sync_exact(base_live_bytes.saturating_add(vec_bytes))
        .is_err()
    {
        return Err(());
    }

    let mut buckets: Vec<(SortVal, u64)> = Vec::with_capacity(bucket_count);
    for (_, _, _, g) in prunable_granules {
        if !g.exact || (is_float && g.nan_count != Some(0)) {
            continue;
        }
        let total_rows = g.row_range.1.saturating_sub(g.row_range.0);
        if total_rows == 0 {
            continue;
        }
        let (Some(nc), Some(nn)) = (g.null_count, g.non_null) else {
            continue;
        };
        if u64::from(nc).saturating_add(u64::from(nn)) > total_rows {
            continue;
        }
        if nc > 0 {
            buckets.push((SortVal::Null, u64::from(nc)));
        }
        if nn > 0 {
            let raw_worst = if primary_opts.descending {
                g.min.as_ref()
            } else {
                g.max.as_ref()
            };
            if let Some(worst) =
                raw_worst.and_then(|raw| SortVal::from_stat_scalar(raw, primary_dt))
            {
                buckets.push((worst, u64::from(nn)));
            }
        }
    }

    buckets.sort_unstable_by(|a, b| a.0.cmp_with(&b.0, primary_opts));

    let target = u64::try_from(heap_limit).unwrap_or(u64::MAX);
    let mut cum_rows = 0_u64;
    for (bound, count) in buckets {
        cum_rows = cum_rows.saturating_add(count);
        if cum_rows >= target {
            return Ok(Some(bound));
        }
    }
    Ok(None)
}

/// Sorts half-open `(start, end)` row ranges ascending and merges adjacent or
/// overlapping ranges into minimal disjoint `Range<u64>` spans.
fn coalesce_row_ranges(mut ranges: Vec<(u64, u64)>) -> Vec<std::ops::Range<u64>> {
    ranges.sort_unstable_by_key(|&(start, end)| (start, end));
    let mut merged: Vec<std::ops::Range<u64>> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        if start >= end {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && start <= last.end
        {
            if end > last.end {
                last.end = end;
            }
            continue;
        }
        merged.push(start..end);
    }
    merged
}

/// Attaches a [`VortexAccessPlan`] covering `ranges` onto `file`.
fn attach_row_ranges_plan(file: &mut PartitionedFile, mut ranges: Vec<std::ops::Range<u64>>) {
    let plan = if ranges.len() == 1 {
        VortexAccessPlan::default().with_row_range(ranges.pop().expect("single range"))
    } else {
        VortexAccessPlan::default().with_row_ranges(ranges)
    };
    file.extensions.insert(plan);
}

/// Merges a non-empty slice of exact prunable [`GranuleStats`] belonging to one
/// file-wave into a conservative aggregate [`GranuleStats`] whose
/// [`granule_best_possible_value`] equals the best (minimum under `opts`)
/// possible leading-key value across all constituent granules.
fn merge_batch_granule_stats(granules: &[&GranuleStats], dt: &DataType) -> Option<GranuleStats> {
    let first = *granules.first()?;
    let mut min_start = first.row_range.0;
    let mut max_end = first.row_range.1;
    let mut exact = first.exact;
    let mut null_count = first.null_count;
    let mut non_null = first.non_null;
    let mut nan_count = first.nan_count;
    let mut min_val: Option<StatScalar> = None;
    let mut max_val: Option<StatScalar> = None;
    let mut min_known = true;
    let mut max_known = true;
    let asc_opts = SortOptions {
        descending: false,
        nulls_first: false,
    };

    for (idx, &g) in granules.iter().enumerate() {
        if idx > 0 {
            min_start = min_start.min(g.row_range.0);
            max_end = max_end.max(g.row_range.1);
            exact &= g.exact;
            null_count = match (null_count, g.null_count) {
                (Some(a), Some(b)) => Some(a.saturating_add(b)),
                _ => None,
            };
            non_null = match (non_null, g.non_null) {
                (Some(a), Some(b)) => Some(a.saturating_add(b)),
                _ => None,
            };
            nan_count = match (nan_count, g.nan_count) {
                (Some(a), Some(b)) => Some(a.saturating_add(b)),
                _ => None,
            };
        }
        if g.non_null != Some(0) {
            if min_known {
                match (&min_val, &g.min) {
                    (None, Some(cand)) => min_val = Some(cand.clone()),
                    (Some(cur), Some(cand)) => {
                        match (
                            SortVal::from_stat_scalar(cur, dt),
                            SortVal::from_stat_scalar(cand, dt),
                        ) {
                            (Some(a), Some(b)) if b.cmp_with(&a, asc_opts) == Ordering::Less => {
                                min_val = Some(cand.clone());
                            }
                            (Some(_), Some(_)) => {}
                            _ => {
                                min_val = None;
                                min_known = false;
                            }
                        }
                    }
                    (_, None) => {
                        min_val = None;
                        min_known = false;
                    }
                }
            }
            if max_known {
                match (&max_val, &g.max) {
                    (None, Some(cand)) => max_val = Some(cand.clone()),
                    (Some(cur), Some(cand)) => {
                        match (
                            SortVal::from_stat_scalar(cur, dt),
                            SortVal::from_stat_scalar(cand, dt),
                        ) {
                            (Some(a), Some(b)) if b.cmp_with(&a, asc_opts) == Ordering::Greater => {
                                max_val = Some(cand.clone());
                            }
                            (Some(_), Some(_)) => {}
                            _ => {
                                max_val = None;
                                max_known = false;
                            }
                        }
                    }
                    (_, None) => {
                        max_val = None;
                        max_known = false;
                    }
                }
            }
        }
    }

    Some(GranuleStats {
        row_range: (min_start, max_end),
        min: min_val,
        max: max_val,
        non_null,
        null_count,
        nan_count,
        sum_i128: None,
        sum_overflow: false,
        dict_code_range: None,
        exact,
    })
}

/// Attempts to expand unsliced Vortex files in `raw_morsels` into batched
/// per-file wave [`TopKMorsel`]s ordered by exact `Zoned` leading-column bounds
/// (`min` ASC or `max` DESC, preserving `NULLS FIRST`/`NULLS LAST`, `NaN`s, and
/// ties).
///
/// - When `!has_predicate`, computes the exact provable `heap_limit`-th row
///   `max_bound` (ASC) / `min_bound` (DESC) cutoff from exact per-granule
///   statistics, immediately drops every granule with `best_possible > cutoff`,
///   and coalesces surviving granules per file into ONE [`VortexAccessPlan`]
///   per surviving file.
/// - When `has_predicate` (or when the unfiltered pre-scan cutoff prunes zero
///   granules), groups globally rank-ordered granules into progressive
///   multi-granule waves per file (coalescing each file-wave's row ranges into
///   ONE [`VortexAccessPlan`]) so `opener.open_scan_batches` is called
///   `O(files * log(granules))` times instead of once per granule while
///   preserving strict monotonicity for early-stop pruning.
/// - Returns `Ok(None)` when `Zoned` bounds cannot prune any granule (all
///   granules share identical `best_possible` with no unprunable prefix) or
///   when `sched_res` cannot pre-admit the scheduling buffers, restoring
///   `sched_res` to `caller_live_bytes` for clean fallback to `split_morsels`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
/// Classified and bound-sorted zoned granules ready for cutoff pruning and wave
/// coalescing.
struct ClassifiedZonedGranules {
    /// Unprunable file/granule descriptors `(raw_morsel_idx, optional_row_range)`.
    unprunable_indices: Vec<(usize, Option<(u64, u64)>)>,
    /// Prunable granules sorted by `(best_possible, raw_morsel_idx, granule_idx)`.
    prunable_granules: Vec<(SortVal, usize, usize, GranuleStats)>,
    /// Live memory bytes of both classification vectors and their owned payloads.
    transient_live_bytes: usize,
    /// Owned heap bytes of [`GranuleStats`] inside `prunable_granules`.
    prunable_stats_heap_bytes: usize,
}

/// Stateful planner expanding unsliced physical Vortex files with `Zoned`
/// statistics into bound-ordered per-file wave [`TopKMorsel`]s under strict
/// [`FusedReservation`] pre-admission.
pub(super) struct ZonedMorselExpander<'a> {
    /// Active Vortex session for reading footers and `Zoned` stats layouts.
    pub(super) session: &'a VortexSession,
    /// Object store backing the scanned physical files.
    pub(super) object_store: &'a Arc<dyn datafusion::object_store::ObjectStore>,
    /// Optional Iceberg field ID of the leading sort column, allowing
    /// [`ZonedMorselExpander`] to consume cached [`PartSortEvidence::prepared_index`]
    /// granule bounds directly with zero footer opens or zone-segment reads.
    pub(super) leading_field_id: Option<u32>,
    /// Leading sort column name used to locate the `Zoned` layout.
    pub(super) leading_col_name: &'a str,
    /// Arrow data type of the leading sort column.
    pub(super) primary_dt: &'a DataType,
    /// Leading sort column ordering options.
    pub(super) primary_opts: SortOptions,
    /// Bounded heap limit (`skip + fetch`).
    pub(super) heap_limit: usize,
    /// Whether Phase 1 has a pushed filter predicate (disables unfiltered cutoff).
    pub(super) has_predicate: bool,
    /// Caller-owned live bytes already charged to `sched_res`.
    pub(super) caller_live_bytes: usize,
    /// Scheduling reservation updated before every transient allocation.
    pub(super) sched_res: &'a mut FusedReservation,
    /// Optional table for caching opened [`vortex::file::VortexFile`] footers.
    pub(super) opened_files: Option<&'a mut [Option<Arc<vortex::file::VortexFile>>]>,
    /// Cancellation token polled around async IO boundaries.
    pub(super) cancel: &'a CancellationToken,
    /// Emits one morsel per prunable granule instead of per-file waves, so a
    /// claimer compares every granule's own bound with the live bound before
    /// opening it and never reads a granule beyond it alongside a lower one.
    pub(super) granule_morsels: bool,
}

impl ZonedMorselExpander<'_> {
    /// Runs all zoned-expansion stages (header open, stats decode, bound
    /// classification/sort, unfiltered pre-scan cutoff, and wave coalescing),
    /// returning `Ok(None)` and restoring `sched_res` to `caller_live_bytes`
    /// whenever fallback to `split_morsels` is cleaner or tighter on memory.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    pub(super) async fn expand(
        &mut self,
        raw_morsels: &[TopKMorsel],
    ) -> DataFusionResult<Option<(Vec<TopKMorsel>, usize, usize)>> {
        let (preloaded, remaining_indices) = self.extract_prepared_index_granules(raw_morsels);
        let classified = if remaining_indices.is_empty() {
            let Some(c) = self.classify_and_sort_borrowed_granules(&preloaded) else {
                return Ok(None);
            };
            c
        } else {
            let Some((opened_headers, total_spans, total_nzones)) =
                self.open_unsliced_headers(raw_morsels, &remaining_indices).await?
            else {
                return Ok(None);
            };
            let Some((mut decoded, mut live_bytes)) = self
                .decode_morsel_granules(raw_morsels, opened_headers, total_spans, total_nzones)
                .await?
            else {
                return Ok(None);
            };
            let mut extra_bytes = 0_usize;
            for (idx, gopt) in preloaded.iter().enumerate() {
                if let Some(slice) = gopt
                    && decoded[idx].is_none()
                {
                    extra_bytes = extra_bytes
                        .saturating_add(slice.len().saturating_mul(size_of::<GranuleStats>()));
                    for g in *slice {
                        extra_bytes = extra_bytes.saturating_add(granule_stats_heap_bytes(g));
                    }
                }
            }
            if extra_bytes > 0 {
                live_bytes = live_bytes.saturating_add(extra_bytes);
                if self
                    .sched_res
                    .sync_exact(self.caller_live_bytes.saturating_add(live_bytes))
                    .is_err()
                {
                    drop(decoded);
                    let _ = self.sched_res.sync_exact(self.caller_live_bytes);
                    return Ok(None);
                }
                for (idx, gopt) in preloaded.iter().enumerate() {
                    if let Some(slice) = gopt
                        && decoded[idx].is_none()
                    {
                        decoded[idx] = Some(slice.to_vec());
                    }
                }
            }
            let Some(c) = self.classify_and_sort_granules(decoded, live_bytes) else {
                return Ok(None);
            };
            c
        };
        let mut classified = classified;
        let Some(pre_pruned_granules) = self.apply_cutoff_and_selectivity_gate(&mut classified)
        else {
            return Ok(None);
        };
        self.build_wave_morsels(raw_morsels, classified, pre_pruned_granules)
    }

    /// Classifies and sorts granules directly from borrowed `PreparedFileIndex`
    /// slices with zero intermediate `Vec<GranuleStats>` cloning and strict
    /// prior reservation charging before any allocation.
    fn classify_and_sort_borrowed_granules(
        &mut self,
        preloaded: &[Option<&[GranuleStats]>],
    ) -> Option<ClassifiedZonedGranules> {
        let (prunable_count, unprunable_count, prunable_best_heap_bytes, prunable_stats_heap_bytes) =
            measure_granule_classifications(preloaded, self.primary_dt, self.primary_opts);
        if prunable_count <= 1 {
            let _ = self.sched_res.sync_exact(self.caller_live_bytes);
            return None;
        }
        let unprunable_vec_bytes =
            unprunable_count.saturating_mul(size_of::<(usize, Option<(u64, u64)>)>());
        let prunable_vec_bytes = prunable_count
            .saturating_mul(size_of::<(SortVal, usize, usize, GranuleStats)>())
            .saturating_add(prunable_best_heap_bytes)
            .saturating_add(prunable_stats_heap_bytes);
        let sort_scratch_bytes =
            (prunable_count / 2).saturating_mul(size_of::<(SortVal, usize, usize, GranuleStats)>());
        if self
            .sched_res
            .sync_exact(
                self.caller_live_bytes
                    .saturating_add(unprunable_vec_bytes)
                    .saturating_add(prunable_vec_bytes)
                    .saturating_add(sort_scratch_bytes),
            )
            .is_err()
        {
            let _ = self.sched_res.sync_exact(self.caller_live_bytes);
            return None;
        }
        let mut unprunable_indices = Vec::with_capacity(unprunable_count);
        let mut prunable_granules = Vec::with_capacity(prunable_count);
        for (m_idx, maybe_slice) in preloaded.iter().enumerate() {
            let Some(slice) = maybe_slice else {
                unprunable_indices.push((m_idx, None));
                continue;
            };
            for (g_idx, granule) in slice.iter().enumerate() {
                if let Some(best) =
                    granule_best_possible_value(granule, self.primary_dt, self.primary_opts)
                {
                    prunable_granules.push((best, m_idx, g_idx, granule.clone()));
                } else {
                    unprunable_indices.push((m_idx, Some(granule.row_range)));
                }
            }
        }
        prunable_granules.sort_by(|a, b| {
            a.0.cmp_with(&b.0, self.primary_opts)
                .then_with(|| (a.1, a.2).cmp(&(b.1, b.2)))
        });
        let transient_live_bytes = unprunable_indices
            .capacity()
            .saturating_mul(size_of::<(usize, Option<(u64, u64)>)>())
            .saturating_add(prunable_granules.capacity().saturating_mul(size_of::<(
                SortVal,
                usize,
                usize,
                GranuleStats,
            )>()))
            .saturating_add(prunable_best_heap_bytes)
            .saturating_add(prunable_stats_heap_bytes);
        Some(ClassifiedZonedGranules {
            unprunable_indices,
            prunable_granules,
            transient_live_bytes,
            prunable_stats_heap_bytes,
        })
    }

    /// Borrows exact granule bounds directly from any unsliced morsel carrying
    /// a cached [`PartSortEvidence::prepared_index`] for `leading_field_id`,
    /// returning `(preloaded_per_morsel, morsel_indices_needing_live_open)`
    /// with zero heap allocation for cached slices.
    ///
    /// Morsels whose cached `prepared_index` explicitly marks the column's
    /// statistics as inexact are left as `None` and NOT re-opened from storage
    /// so conservative inexactness is preserved without extra I/O. A column
    /// whose granules could not be cached is unknown rather than inexact, so
    /// its morsel is read live under the query's own reservation.
    fn extract_prepared_index_granules<'a>(
        &self,
        raw_morsels: &'a [TopKMorsel],
    ) -> (Vec<Option<&'a [GranuleStats]>>, Vec<usize>) {
        let mut preloaded: Vec<Option<&'a [GranuleStats]>> = vec![None; raw_morsels.len()];
        let mut remaining = Vec::new();
        for (idx, m) in raw_morsels.iter().enumerate() {
            if m.file.range.is_some() || m.file.extensions.get::<VortexAccessPlan>().is_some() {
                continue;
            }
            if let Some(fid) = self.leading_field_id
                && let Some(ev) = m.file.extensions.get::<PartSortEvidence>()
                && let Some(pidx) = ev.prepared_index.as_ref()
                && let Some(col) = pidx.columns.iter().find(|c| c.col_id == fid)
                && (col.granules.is_resident() || !col.file_stats.exact)
            {
                if !col.granules.is_empty()
                    && col.file_stats.exact
                    && col.granules.iter().all(|g| g.exact)
                {
                    preloaded[idx] = Some(&col.granules);
                }
                continue;
            }
            remaining.push(idx);
        }
        (preloaded, remaining)
    }

    /// Pre-admits and concurrently opens headers for all unsliced raw morsels
    /// in `indices`, returning `(opened_headers, total_spans, total_nzones)`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    async fn open_unsliced_headers(
        &mut self,
        raw_morsels: &[TopKMorsel],
        indices: &[usize],
    ) -> DataFusionResult<Option<(Vec<(usize, OpenedZonedColumnHeader)>, usize, usize)>> {
        let mut unsliced_count = 0_usize;
        let mut unsliced_owned_bytes = 0_usize;
        for &idx in indices {
            let m = &raw_morsels[idx];
            if m.file.range.is_none() && m.file.extensions.get::<VortexAccessPlan>().is_none() {
                unsliced_count = unsliced_count.saturating_add(1);
                unsliced_owned_bytes =
                    unsliced_owned_bytes.saturating_add(partitioned_file_owned_bytes(&m.file));
            }
        }
        if unsliced_count == 0 {
            return Ok(None);
        }

        let unsliced_vec_bytes = unsliced_count
            .saturating_mul(size_of::<(usize, PartitionedFile)>())
            .saturating_add(unsliced_owned_bytes);
        let opened_headers_vec_bytes =
            unsliced_count.saturating_mul(size_of::<(usize, Option<OpenedZonedColumnHeader>)>());
        if self
            .sched_res
            .sync_exact(
                self.caller_live_bytes
                    .saturating_add(unsliced_vec_bytes)
                    .saturating_add(opened_headers_vec_bytes),
            )
            .is_err()
        {
            return Ok(None);
        }

        let mut unsliced_files: Vec<(usize, PartitionedFile)> = Vec::with_capacity(unsliced_count);
        for &idx in indices {
            let m = &raw_morsels[idx];
            if m.file.range.is_none() && m.file.extensions.get::<VortexAccessPlan>().is_none() {
                unsliced_files.push((idx, m.file.clone()));
            }
        }

        let session = self.session;
        let object_store = self.object_store;
        let leading_col_name = self.leading_col_name;
        let cancel = self.cancel;
        let opened_results: Vec<(usize, DataFusionResult<Option<OpenedZonedColumnHeader>>)> =
            futures_util::stream::iter(unsliced_files)
                .map(|(idx, file)| async move {
                    let res = open_primary_col_zoned_header(
                        session,
                        object_store,
                        &file,
                        leading_col_name,
                        cancel,
                    )
                    .await;
                    (idx, res)
                })
                .buffer_unordered(ZONED_BOUND_READ_CONCURRENCY)
                .collect()
                .await;

        let mut opened_headers: Vec<(usize, OpenedZonedColumnHeader)> =
            Vec::with_capacity(unsliced_count);
        let mut total_nzones = 0_usize;
        let mut total_spans = 0_usize;
        for (idx, res) in opened_results {
            if let Some(header) = res? {
                if let Some(slot_map) = self.opened_files.as_deref_mut()
                    && let Some(slot) = slot_map.get_mut(raw_morsels[idx].file_idx as usize)
                {
                    *slot = Some(Arc::clone(&header.file));
                }
                total_spans = total_spans.saturating_add(header.span_count);
                total_nzones = total_nzones.saturating_add(header.total_nzones);
                opened_headers.push((idx, header));
            }
        }
        if total_nzones <= 1 {
            drop(opened_headers);
            let _ = self.sched_res.sync_exact(self.caller_live_bytes);
            return Ok(None);
        }
        Ok(Some((opened_headers, total_spans, total_nzones)))
    }

    /// Pre-admits span materialization and stats decode buffers, then decodes
    /// `Zoned` granule statistics concurrently across all opened files.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    async fn decode_morsel_granules(
        &mut self,
        raw_morsels: &[TopKMorsel],
        opened_headers: Vec<(usize, OpenedZonedColumnHeader)>,
        total_spans: usize,
        total_nzones: usize,
    ) -> DataFusionResult<Option<(Vec<Option<Vec<GranuleStats>>>, usize)>> {
        let per_zone_decode_est_bytes = zoned_per_zone_decode_est_bytes(self.primary_dt);
        let headers_live_bytes = opened_headers
            .capacity()
            .saturating_mul(size_of::<(usize, OpenedZonedColumnHeader)>());
        let opened_plans_live_bytes = opened_headers
            .len()
            .saturating_mul(size_of::<(usize, OpenedZonedColumnPlan)>())
            .saturating_add(total_spans.saturating_mul(size_of::<ZonedLayoutSpan>()));
        let per_morsel_slot_bytes = raw_morsels
            .len()
            .saturating_mul(size_of::<Option<Vec<GranuleStats>>>());
        let stats_decode_est_bytes = total_nzones.saturating_mul(per_zone_decode_est_bytes);
        if self
            .sched_res
            .sync_exact(
                self.caller_live_bytes
                    .saturating_add(headers_live_bytes)
                    .saturating_add(opened_plans_live_bytes)
                    .saturating_add(per_morsel_slot_bytes)
                    .saturating_add(stats_decode_est_bytes),
            )
            .is_err()
        {
            drop(opened_headers);
            let _ = self.sched_res.sync_exact(self.caller_live_bytes);
            return Ok(None);
        }

        let mut opened_plans: Vec<(usize, OpenedZonedColumnPlan)> =
            Vec::with_capacity(opened_headers.len());
        for (idx, header) in opened_headers {
            if let Some(plan) = materialize_zoned_column_plan(header) {
                opened_plans.push((idx, plan));
            }
        }

        let session = self.session;
        let cancel = self.cancel;
        let decoded_results: Vec<(usize, DataFusionResult<Option<Vec<GranuleStats>>>)> =
            futures_util::stream::iter(opened_plans)
                .map(|(idx, plan)| async move {
                    let res = read_zoned_plan_granules(session, &plan, cancel).await;
                    (idx, res)
                })
                .buffer_unordered(ZONED_BOUND_READ_CONCURRENCY)
                .collect()
                .await;

        let mut per_morsel_granules: Vec<Option<Vec<GranuleStats>>> = vec![None; raw_morsels.len()];
        let mut granules_live_bytes = per_morsel_granules
            .capacity()
            .saturating_mul(size_of::<Option<Vec<GranuleStats>>>());
        let mut total_granules_decoded = 0_usize;
        for (idx, res) in decoded_results {
            if let Some(granules) = res? {
                granules_live_bytes = granules_live_bytes.saturating_add(
                    granules
                        .capacity()
                        .saturating_mul(size_of::<GranuleStats>()),
                );
                for g in &granules {
                    granules_live_bytes =
                        granules_live_bytes.saturating_add(granule_stats_heap_bytes(g));
                }
                total_granules_decoded = total_granules_decoded.saturating_add(granules.len());
                per_morsel_granules[idx] = Some(granules);
            }
        }
        if total_granules_decoded == 0 {
            drop(per_morsel_granules);
            let _ = self.sched_res.sync_exact(self.caller_live_bytes);
            return Ok(None);
        }
        Ok(Some((per_morsel_granules, granules_live_bytes)))
    }

    /// Classifies decoded granules into unprunable vs. prunable sets under
    /// pre-admitted memory and sorts prunable granules by `best_possible`.
    fn classify_and_sort_granules(
        &mut self,
        per_morsel_granules: Vec<Option<Vec<GranuleStats>>>,
        granules_live_bytes: usize,
    ) -> Option<ClassifiedZonedGranules> {
        let (prunable_count, unprunable_count, prunable_best_heap_bytes, prunable_stats_heap_bytes) =
            measure_granule_classifications(
                &per_morsel_granules,
                self.primary_dt,
                self.primary_opts,
            );
        if prunable_count <= 1 {
            drop(per_morsel_granules);
            let _ = self.sched_res.sync_exact(self.caller_live_bytes);
            return None;
        }

        let unprunable_vec_bytes =
            unprunable_count.saturating_mul(size_of::<(usize, Option<(u64, u64)>)>());
        let prunable_vec_bytes = prunable_count
            .saturating_mul(size_of::<(SortVal, usize, usize, GranuleStats)>())
            .saturating_add(prunable_best_heap_bytes);
        let sort_scratch_bytes =
            (prunable_count / 2).saturating_mul(size_of::<(SortVal, usize, usize, GranuleStats)>());
        if self
            .sched_res
            .sync_exact(
                self.caller_live_bytes
                    .saturating_add(granules_live_bytes)
                    .saturating_add(unprunable_vec_bytes)
                    .saturating_add(prunable_vec_bytes)
                    .saturating_add(sort_scratch_bytes),
            )
            .is_err()
        {
            drop(per_morsel_granules);
            let _ = self.sched_res.sync_exact(self.caller_live_bytes);
            return None;
        }

        let mut unprunable_indices = Vec::with_capacity(unprunable_count);
        let mut prunable_granules = Vec::with_capacity(prunable_count);
        for (m_idx, maybe_granules) in per_morsel_granules.into_iter().enumerate() {
            let Some(granules) = maybe_granules else {
                unprunable_indices.push((m_idx, None));
                continue;
            };
            for (g_idx, granule) in granules.into_iter().enumerate() {
                if let Some(best) =
                    granule_best_possible_value(&granule, self.primary_dt, self.primary_opts)
                {
                    prunable_granules.push((best, m_idx, g_idx, granule));
                } else {
                    unprunable_indices.push((m_idx, Some(granule.row_range)));
                }
            }
        }
        prunable_granules.sort_by(|a, b| {
            a.0.cmp_with(&b.0, self.primary_opts)
                .then_with(|| (a.1, a.2).cmp(&(b.1, b.2)))
        });
        let transient_live_bytes = unprunable_indices
            .capacity()
            .saturating_mul(size_of::<(usize, Option<(u64, u64)>)>())
            .saturating_add(prunable_granules.capacity().saturating_mul(size_of::<(
                SortVal,
                usize,
                usize,
                GranuleStats,
            )>()))
            .saturating_add(prunable_best_heap_bytes)
            .saturating_add(prunable_stats_heap_bytes);

        Some(ClassifiedZonedGranules {
            unprunable_indices,
            prunable_granules,
            transient_live_bytes,
            prunable_stats_heap_bytes,
        })
    }

    /// Applies the unfiltered pre-scan cutoff and zero-selectivity fallback
    /// gate, returning the number of pre-pruned granules or `None` to fall back.
    fn apply_cutoff_and_selectivity_gate(
        &mut self,
        classified: &mut ClassifiedZonedGranules,
    ) -> Option<usize> {
        let mut pre_pruned_granules = 0_usize;
        if !self.has_predicate {
            let Ok(cutoff) = compute_unfiltered_prescan_cutoff(
                &classified.prunable_granules,
                self.primary_dt,
                self.primary_opts,
                self.heap_limit,
                self.caller_live_bytes
                    .saturating_add(classified.transient_live_bytes),
                self.sched_res,
            ) else {
                let _ = self.sched_res.sync_exact(self.caller_live_bytes);
                return None;
            };
            if let Some(ref cutoff_val) = cutoff {
                let keep_len = classified.prunable_granules.partition_point(|(best, ..)| {
                    best.cmp_with(cutoff_val, self.primary_opts) != Ordering::Greater
                });
                pre_pruned_granules = classified.prunable_granules.len().saturating_sub(keep_len);
                classified.prunable_granules.truncate(keep_len);
            }
        }

        if pre_pruned_granules == 0
            && classified.unprunable_indices.is_empty()
            && let (Some(first), Some(last)) = (
                classified.prunable_granules.first(),
                classified.prunable_granules.last(),
            )
            && first.0.cmp_with(&last.0, self.primary_opts) == Ordering::Equal
        {
            let _ = self.sched_res.sync_exact(self.caller_live_bytes);
            return None;
        }
        Some(pre_pruned_granules)
    }

    /// Pre-admits and constructs coalesced unprunable and rank-ordered per-file
    /// wave [`TopKMorsel`]s, returning `Ok(None)` when admission is refused.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` triggers while
    /// morsels are constructed.
    fn build_wave_morsels(
        &mut self,
        raw_morsels: &[TopKMorsel],
        classified: ClassifiedZonedGranules,
        pre_pruned_granules: usize,
    ) -> DataFusionResult<Option<(Vec<TopKMorsel>, usize, usize)>> {
        let raw_file_count = raw_morsels.len();
        let batch_slices = if self.granule_morsels {
            Vec::new()
        } else {
            compute_zoned_wave_slices(
                &classified.prunable_granules,
                raw_file_count,
                self.has_predicate,
                pre_pruned_granules,
            )
        };
        let prunable_morsels = if self.granule_morsels {
            classified.prunable_granules.len()
        } else if batch_slices.len() > 1 {
            batch_slices
                .len()
                .saturating_mul(raw_file_count.saturating_mul(2))
                .saturating_add(1)
                .min(classified.prunable_granules.len())
        } else {
            batch_slices
                .len()
                .saturating_mul(raw_file_count)
                .min(classified.prunable_granules.len())
        };
        let max_morsels_bound = classified
            .unprunable_indices
            .len()
            .min(raw_file_count)
            .saturating_add(classified.prunable_granules.len());
        let max_single_file_owned = raw_morsels
            .iter()
            .map(|m| partitioned_file_owned_bytes(&m.file))
            .max()
            .unwrap_or(0);
        let total_granules_remaining = classified
            .unprunable_indices
            .len()
            .saturating_add(classified.prunable_granules.len());
        let est_morsel_count = classified
            .unprunable_indices
            .len()
            .min(raw_file_count)
            .saturating_add(prunable_morsels)
            .min(max_morsels_bound);
        let est_ranges_bytes = total_granules_remaining.saturating_mul(
            size_of::<(u64, u64)>().saturating_add(size_of::<std::ops::Range<u64>>()),
        );
        let est_batch_scratch_bytes = raw_file_count
            .saturating_mul(size_of::<Option<usize>>().saturating_add(size_of::<Vec<usize>>()))
            .saturating_add(total_granules_remaining.saturating_mul(size_of::<usize>()));
        let est_expanded_bytes = est_morsel_count
            .saturating_mul(size_of::<TopKMorsel>().saturating_add(max_single_file_owned))
            .saturating_add(est_ranges_bytes)
            .saturating_add(classified.prunable_stats_heap_bytes);

        if self
            .sched_res
            .sync_exact(
                self.caller_live_bytes
                    .saturating_add(classified.transient_live_bytes)
                    .saturating_add(est_batch_scratch_bytes)
                    .saturating_add(est_expanded_bytes),
            )
            .is_err()
        {
            drop(classified);
            let _ = self.sched_res.sync_exact(self.caller_live_bytes);
            return Ok(None);
        }

        let mut expanded = Vec::with_capacity(est_morsel_count);
        let mut expanded_owned_bytes = append_unprunable_zoned_morsels(
            raw_morsels,
            classified.unprunable_indices,
            &mut expanded,
        );
        let prunable_owned_bytes = if self.granule_morsels {
            append_prunable_granule_morsels(
                raw_morsels,
                &classified.prunable_granules,
                &mut expanded,
                self.cancel,
            )?
        } else {
            append_prunable_wave_morsels(
                raw_morsels,
                &classified.prunable_granules,
                &batch_slices,
                self.primary_dt,
                self.primary_opts,
                &mut expanded,
            )
        };
        expanded_owned_bytes = expanded_owned_bytes.saturating_add(prunable_owned_bytes);
        Ok(Some((expanded, expanded_owned_bytes, pre_pruned_granules)))
    }
}

/// Runs [`ZonedMorselExpander`] over `raw_morsels` under `caller_live_bytes`,
/// recording any pre-pruned granules into `granules_pruned_metric`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on IO failure or cancellation.
async fn try_expand_zoned_morsels(
    spec: &TopKScanSpec,
    raw_morsels: &[TopKMorsel],
    object_store: &Arc<dyn datafusion::object_store::ObjectStore>,
    caller_live_bytes: usize,
    sched_res: &mut FusedReservation,
    opened_files: &mut [Option<Arc<vortex::file::VortexFile>>],
    obs: (
        Option<&datafusion::physical_plan::metrics::Count>,
        &CancellationToken,
    ),
) -> DataFusionResult<Option<(Vec<TopKMorsel>, usize)>> {
    let (granules_pruned_metric, worker_cancel) = obs;
    let primary_dt = &spec.narrow_types[spec.sort_narrow_indices[0]];
    let primary_opts = spec.sort_options[0];
    let mut expander = ZonedMorselExpander {
        session: spec.phase1_source.vortex_session(),
        object_store,
        leading_field_id: spec.leading_field_id,
        leading_col_name: &spec.leading_col_name,
        primary_dt,
        primary_opts,
        heap_limit: spec.heap_limit(),
        has_predicate: spec.phase1_source.predicate().is_some(),
        caller_live_bytes,
        sched_res,
        opened_files: Some(opened_files),
        cancel: worker_cancel,
        granule_morsels: false,
    };
    let Some((zoned_morsels, zoned_owned_bytes, pre_pruned_granules)) =
        expander.expand(raw_morsels).await?
    else {
        return Ok(None);
    };
    if pre_pruned_granules > 0
        && let Some(counter) = granules_pruned_metric
    {
        counter.add(pre_pruned_granules);
    }
    Ok(Some((zoned_morsels, zoned_owned_bytes)))
}

/// Computes per-zone temporary decode overhead bytes charged before decoding
/// `Zoned` stats arrays for `primary_dt`.
fn zoned_per_zone_decode_est_bytes(primary_dt: &DataType) -> usize {
    const PER_ZONE_DECODE_VEC_BYTES: usize = size_of::<GranuleStats>()
        + size_of::<Option<StatScalar>>() * 2
        + size_of::<bool>() * 2
        + size_of::<Option<u64>>() * 2;
    let per_zone_payload_est = if matches!(
        primary_dt,
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    ) {
        384_usize
    } else {
        128_usize
    };
    PER_ZONE_DECODE_VEC_BYTES.saturating_add(per_zone_payload_est)
}

/// Counts prunable vs. unprunable granules and their owned heap byte sizes
/// prior to pre-admitting classification vectors.
fn measure_granule_classifications<S: AsRef<[GranuleStats]>>(
    per_morsel_granules: &[Option<S>],
    primary_dt: &DataType,
    primary_opts: SortOptions,
) -> (usize, usize, usize, usize) {
    let mut prunable_count = 0_usize;
    let mut unprunable_count = 0_usize;
    let mut prunable_best_heap_bytes = 0_usize;
    let mut prunable_stats_heap_bytes = 0_usize;
    for maybe_granules in per_morsel_granules {
        let Some(granules) = maybe_granules else {
            unprunable_count = unprunable_count.saturating_add(1);
            continue;
        };
        for g in granules.as_ref() {
            if let Some(best) = granule_best_possible_value(g, primary_dt, primary_opts) {
                prunable_count = prunable_count.saturating_add(1);
                prunable_best_heap_bytes =
                    prunable_best_heap_bytes.saturating_add(best.heap_bytes());
                prunable_stats_heap_bytes =
                    prunable_stats_heap_bytes.saturating_add(granule_stats_heap_bytes(g));
            } else {
                unprunable_count = unprunable_count.saturating_add(1);
            }
        }
    }
    (
        prunable_count,
        unprunable_count,
        prunable_best_heap_bytes,
        prunable_stats_heap_bytes,
    )
}

/// Computes `(start, end)` wave slice boundaries over `prunable_granules`.
fn compute_zoned_wave_slices(
    prunable_granules: &[(SortVal, usize, usize, GranuleStats)],
    raw_file_count: usize,
    has_predicate: bool,
    pre_pruned_granules: usize,
) -> Vec<(usize, usize)> {
    let mut batch_slices: Vec<(usize, usize)> = Vec::new();
    if prunable_granules.is_empty() {
        return batch_slices;
    }
    if !has_predicate && pre_pruned_granules > 0 {
        batch_slices.push((0, prunable_granules.len()));
        return batch_slices;
    }
    let mut seen_files = vec![false; raw_file_count];
    let mut distinct_files = 0_usize;
    for &(_, m_idx, _, _) in prunable_granules {
        if !seen_files[m_idx] {
            seen_files[m_idx] = true;
            distinct_files = distinct_files.saturating_add(1);
        }
    }
    let mut batch_granules = distinct_files
        .saturating_mul(MIN_GRANULES_PER_FILE_WAVE)
        .max(MIN_GRANULES_PER_FILE_WAVE);
    let mut offset = 0_usize;
    while offset < prunable_granules.len() {
        let end = offset
            .saturating_add(batch_granules)
            .min(prunable_granules.len());
        batch_slices.push((offset, end));
        offset = end;
        batch_granules = batch_granules.saturating_mul(ZONED_BATCH_GROWTH_FACTOR);
    }
    batch_slices
}

/// Per-file accumulator for unprunable granules.
enum UnprunableFileAccum {
    /// Entire file is unprunable (no `VortexAccessPlan` override).
    WholeFile,
    /// Subset of unprunable granule row ranges within the file.
    Ranges(Vec<(u64, u64)>),
}

/// Coalesces unprunable granules per file into `expanded`, returning owned bytes added.
fn append_unprunable_zoned_morsels(
    raw_morsels: &[TopKMorsel],
    unprunable_indices: Vec<(usize, Option<(u64, u64)>)>,
    expanded: &mut Vec<TopKMorsel>,
) -> usize {
    if unprunable_indices.is_empty() {
        return 0;
    }

    let mut per_file: Vec<Option<UnprunableFileAccum>> =
        (0..raw_morsels.len()).map(|_| None).collect();
    let mut file_order: Vec<usize> = Vec::new();
    for (m_idx, row_range) in unprunable_indices {
        if per_file[m_idx].is_none() {
            file_order.push(m_idx);
        }
        match (&mut per_file[m_idx], row_range) {
            (slot, None) => *slot = Some(UnprunableFileAccum::WholeFile),
            (Some(UnprunableFileAccum::WholeFile), Some(_)) => {}
            (Some(UnprunableFileAccum::Ranges(v)), Some(r)) => v.push(r),
            (slot @ None, Some(r)) => *slot = Some(UnprunableFileAccum::Ranges(vec![r])),
        }
    }
    let mut owned_bytes = 0_usize;
    for m_idx in file_order {
        let base = &raw_morsels[m_idx];
        let mut file = base.file.clone();
        let granule_count = match per_file[m_idx].take() {
            Some(UnprunableFileAccum::WholeFile) | None => 1,
            Some(UnprunableFileAccum::Ranges(raw_ranges)) => {
                let count = raw_ranges.len();
                let merged = coalesce_row_ranges(raw_ranges);
                if merged.is_empty() {
                    continue;
                }
                attach_row_ranges_plan(&mut file, merged);
                count
            }
        };
        owned_bytes = owned_bytes.saturating_add(partitioned_file_owned_bytes(&file));
        expanded.push(TopKMorsel {
            group_idx: base.group_idx,
            file,
            file_idx: base.file_idx,
            granule_stats: None,
            ordered_prunable: false,
            granule_count,
        });
    }
    owned_bytes
}

/// Emits one morsel per prunable granule in `best_possible` order, each
/// carrying that granule's own statistics and row range, returning owned
/// bytes added. `cancel` is polled every `CANCEL_POLL_ROW_MASK + 1` granules.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
fn append_prunable_granule_morsels(
    raw_morsels: &[TopKMorsel],
    prunable_granules: &[(SortVal, usize, usize, GranuleStats)],
    expanded: &mut Vec<TopKMorsel>,
    cancel: &CancellationToken,
) -> DataFusionResult<usize> {
    let mut owned_bytes = 0_usize;
    for (idx, (_, m_idx, _, granule)) in prunable_granules.iter().enumerate() {
        if idx & CANCEL_POLL_ROW_MASK == 0 {
            check_cancelled(Some(cancel))?;
        }
        let (start, end) = granule.row_range;
        if start >= end {
            continue;
        }
        let base = &raw_morsels[*m_idx];
        let mut file = base.file.clone();
        file.extensions
            .insert(VortexAccessPlan::default().with_row_range(start..end));
        owned_bytes = owned_bytes
            .saturating_add(partitioned_file_owned_bytes(&file))
            .saturating_add(granule_stats_heap_bytes(granule));
        expanded.push(TopKMorsel {
            group_idx: base.group_idx,
            file,
            file_idx: base.file_idx,
            granule_stats: Some(granule.clone()),
            ordered_prunable: true,
            granule_count: 1,
        });
    }
    Ok(owned_bytes)
}

/// Splits per-file granule indices within one multi-wave slice when a skewed
/// file hoards more than `per_file_cap` granules, keeping Wave 0's leading
/// startup morsel to 1 granule when skewed so the startup bound establishes
/// without scanning an entire skewed file bucket serially.
fn split_wave_file_bucket(
    m_idx: usize,
    local_indices: Vec<usize>,
    per_file_cap: Option<usize>,
    split_startup_single: bool,
    out: &mut Vec<(usize, usize, Vec<usize>)>,
) {
    let Some(cap) = per_file_cap.filter(|&cap| local_indices.len() > cap) else {
        out.push((m_idx, local_indices[0], local_indices));
        return;
    };
    let rest = if split_startup_single && local_indices.len() > 1 {
        out.push((m_idx, local_indices[0], vec![local_indices[0]]));
        &local_indices[1..]
    } else {
        &local_indices[..]
    };
    for chunk in rest.chunks(cap) {
        out.push((m_idx, chunk[0], chunk.to_vec()));
    }
}

/// Emits rank-ordered per-file wave morsels preserving global monotonicity of
/// `best_possible`, returning owned bytes added.
fn append_prunable_wave_morsels(
    raw_morsels: &[TopKMorsel],
    prunable_granules: &[(SortVal, usize, usize, GranuleStats)],
    batch_slices: &[(usize, usize)],
    primary_dt: &DataType,
    primary_opts: SortOptions,
    expanded: &mut Vec<TopKMorsel>,
) -> usize {
    let raw_file_count = raw_morsels.len();
    let multi_wave = batch_slices.len() > 1;
    let mut owned_bytes = 0_usize;
    for &(batch_start, batch_end) in batch_slices {
        let wave = &prunable_granules[batch_start..batch_end];
        let mut file_slot: Vec<Option<usize>> = vec![None; raw_file_count];
        let mut raw_buckets: Vec<(usize, Vec<usize>)> = Vec::new();
        for (local_idx, &(_, m_idx, _, _)) in wave.iter().enumerate() {
            if let Some(bucket_idx) = file_slot[m_idx] {
                raw_buckets[bucket_idx].1.push(local_idx);
            } else {
                let bucket_idx = raw_buckets.len();
                file_slot[m_idx] = Some(bucket_idx);
                raw_buckets.push((m_idx, vec![local_idx]));
            }
        }
        let per_file_cap = multi_wave.then(|| {
            wave.len()
                .div_ceil(raw_file_count.max(1))
                .max(MIN_GRANULES_PER_FILE_WAVE)
        });
        let mut file_buckets: Vec<(usize, usize, Vec<usize>)> =
            Vec::with_capacity(raw_buckets.len());
        for (m_idx, local_indices) in raw_buckets {
            let split_startup_single = batch_start == 0 && local_indices[0] == 0;
            split_wave_file_bucket(
                m_idx,
                local_indices,
                per_file_cap,
                split_startup_single,
                &mut file_buckets,
            );
        }
        file_buckets.sort_by(|a, b| {
            wave[a.1]
                .0
                .cmp_with(&wave[b.1].0, primary_opts)
                .then_with(|| a.0.cmp(&b.0))
                .then_with(|| a.1.cmp(&b.1))
        });

        for (m_idx, _first_idx, local_indices) in file_buckets {
            let base = &raw_morsels[m_idx];
            let mut raw_ranges: Vec<(u64, u64)> = Vec::with_capacity(local_indices.len());
            let mut stat_refs: Vec<&GranuleStats> = Vec::with_capacity(local_indices.len());
            for &li in &local_indices {
                let g = &wave[li].3;
                raw_ranges.push(g.row_range);
                stat_refs.push(g);
            }
            let merged_ranges = coalesce_row_ranges(raw_ranges);
            if merged_ranges.is_empty() {
                continue;
            }
            let merged_stats = merge_batch_granule_stats(&stat_refs, primary_dt);
            let ordered_prunable = merged_stats.is_some();
            let stats_bytes = merged_stats.as_ref().map_or(0, granule_stats_heap_bytes);
            let mut file = base.file.clone();
            attach_row_ranges_plan(&mut file, merged_ranges);
            owned_bytes = owned_bytes
                .saturating_add(partitioned_file_owned_bytes(&file))
                .saturating_add(stats_bytes);
            expanded.push(TopKMorsel {
                group_idx: base.group_idx,
                file,
                file_idx: base.file_idx,
                granule_stats: merged_stats,
                ordered_prunable,
                granule_count: local_indices.len(),
            });
        }
    }
    owned_bytes
}

/// Acquires the granule statistics of the leading sort column, and of no other
/// column, for every unsliced file in `raw_morsels` that carries prepared
/// facts, at most `concurrency` files at a time.
///
/// A file whose statistics cannot be acquired keeps empty granules and
/// declines the granule walk.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when `cancel` fires.
async fn acquire_leading_granules(
    spec: &TopKScanSpec,
    raw_morsels: &[TopKMorsel],
    object_store: &Arc<dyn object_store::ObjectStore>,
    concurrency: usize,
    cancel: &CancellationToken,
) -> DataFusionResult<()> {
    use futures_util::{StreamExt as _, TryStreamExt as _};

    let Some(leading_field_id) = spec.leading_field_id else {
        return Ok(());
    };
    let mut demands = Vec::new();
    for morsel in raw_morsels {
        if morsel.file.range.is_none()
            && morsel.file.extensions.get::<VortexAccessPlan>().is_none()
            && let Some(evidence) = morsel.file.extensions.get::<PartSortEvidence>()
            && let Some(index) = evidence.prepared_index.as_deref()
            && let Some(field) = index
                .columns
                .iter()
                .position(|col| col.col_id == leading_field_id)
        {
            demands.push(crate::vortex_scan::acquire_column_granules(
                spec.phase1_source.vortex_session(),
                object_store,
                &morsel.file,
                (index, field),
                Some(cancel),
            ));
        }
    }
    futures_util::stream::iter(demands)
        .buffer_unordered(concurrency.max(1))
        .try_collect::<()>()
        .await
}
