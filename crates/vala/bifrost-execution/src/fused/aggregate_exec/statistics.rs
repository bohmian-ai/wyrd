/// Eligible exact `Zoned` / file-stats summary strategy for a scalar aggregate.
enum ZonedScalarPlan {
    /// Unfiltered scalar aggregates (`COUNT(*)`, `COUNT(col)`, `SUM(int_col)`,
    /// `AVG(int_col)`, `MIN(col)`, `MAX(col)`) answered directly from exact
    /// Vortex file or per-zone `Zoned` statistics.
    Unfiltered {
        /// File-schema column name aligned with [`FusedScalarSpec::needed_scan_cols`].
        col_names: Vec<String>,
    },
    /// Single-column integer `SELECT COUNT(*) ... WHERE col <> 0` answered
    /// per-zone from `Zoned` `min`/`max`/`null_count`, decoding only mixed zones.
    CountNotEqZero {
        /// File-schema column name referenced by `col <> 0`.
        col_name: String,
    },
    /// Single-column UTF-8 equality `SELECT COUNT(*) ... WHERE col = literal`
    /// pruned directly from cached file-level `min`/`max`/`null_count` stats
    /// when disjoint without opening a Vortex scan stream.
    CountEqBytes {
        /// Top-level physical column name referenced by `col = literal`.
        col_name: String,
        /// Target UTF-8 literal bytes.
        literal: Vec<u8>,
    },
}

/// Returns `true` when `dt` is a fixed-width integer Arrow type.
#[inline]
const fn is_int_data_type(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
    )
}

/// Returns `true` when `dt` is a signed/unsigned integer, date, timestamp, or
/// floating-point type supported by [`ScalarAggKind::Min`] / [`ScalarAggKind::Max`].
#[inline]
const fn is_orderable_numeric_type(dt: &DataType) -> bool {
    is_int_data_type(dt)
        || matches!(
            dt,
            DataType::Date32
                | DataType::Date64
                | DataType::Timestamp(_, _)
                | DataType::Float32
                | DataType::Float64
        )
}

/// Returns `true` when `expr` is an integer literal equal to zero.
fn is_zero_int_literal(expr: &Arc<dyn PhysicalExpr>) -> bool {
    let Some(lit) = (expr.as_ref() as &dyn Any).downcast_ref::<Literal>() else {
        return false;
    };
    matches!(
        lit.value(),
        ScalarValue::Int8(Some(0))
            | ScalarValue::Int16(Some(0))
            | ScalarValue::Int32(Some(0))
            | ScalarValue::Int64(Some(0))
            | ScalarValue::UInt8(Some(0))
            | ScalarValue::UInt16(Some(0))
            | ScalarValue::UInt32(Some(0))
            | ScalarValue::UInt64(Some(0))
    )
}

/// Extracts the column name when `expr` is a direct [`Column`] or an
/// integer-to-integer [`CastExpr`] wrapping a [`Column`].
fn extract_int_col_name(expr: &Arc<dyn PhysicalExpr>) -> Option<String> {
    if let Some(col) = (expr.as_ref() as &dyn Any).downcast_ref::<Column>() {
        return Some(col.name().to_owned());
    }
    if let Some(cast) = (expr.as_ref() as &dyn Any).downcast_ref::<CastExpr>()
        && is_int_data_type(cast.cast_type())
    {
        return extract_int_col_name(cast.expr());
    }
    None
}

/// Extracts non-null UTF-8 literal bytes from `expr`.
fn extract_utf8_literal_bytes(expr: &Arc<dyn PhysicalExpr>) -> Option<Vec<u8>> {
    let lit = (expr.as_ref() as &dyn Any).downcast_ref::<Literal>()?;
    match lit.value() {
        ScalarValue::Utf8(Some(s))
        | ScalarValue::LargeUtf8(Some(s))
        | ScalarValue::Utf8View(Some(s)) => Some(s.as_bytes().to_vec()),
        _ => None,
    }
}

/// Matches a single-column UTF-8 equality `col = 'lit'` (or `'lit' = col`)
/// predicate and returns `(col_name, literal_bytes)`.
fn match_col_eq_utf8(pred: &Arc<dyn PhysicalExpr>) -> Option<(String, Vec<u8>)> {
    let bin = (pred.as_ref() as &dyn Any).downcast_ref::<BinaryExpr>()?;
    if *bin.op() != Operator::Eq {
        return None;
    }
    if let Some(lit) = extract_utf8_literal_bytes(bin.right())
        && let Some(col) = (bin.left().as_ref() as &dyn Any).downcast_ref::<Column>()
    {
        return Some((col.name().to_owned(), lit));
    }
    if let Some(lit) = extract_utf8_literal_bytes(bin.left())
        && let Some(col) = (bin.right().as_ref() as &dyn Any).downcast_ref::<Column>()
    {
        return Some((col.name().to_owned(), lit));
    }
    None
}

/// Matches a single-column integer `col <> 0` (or `0 <> col`) predicate and
/// returns the column name.
fn match_col_not_eq_zero(pred: &Arc<dyn PhysicalExpr>) -> Option<String> {
    let bin = (pred.as_ref() as &dyn Any).downcast_ref::<BinaryExpr>()?;
    if *bin.op() != Operator::NotEq {
        return None;
    }
    if is_zero_int_literal(bin.right()) {
        return extract_int_col_name(bin.left());
    }
    if is_zero_int_literal(bin.left()) {
        return extract_int_col_name(bin.right());
    }
    None
}

/// Classifies `spec` into a [`ZonedScalarPlan`] when exact file/`Zoned`
/// statistics can answer whole files or zones without decoding data rows.
fn classify_zoned_scalar_plan(spec: &FusedScalarSpec) -> Option<ZonedScalarPlan> {
    if spec.aggs.is_empty() {
        return None;
    }
    let file_schema = spec.file_scan_config.file_schema();
    if !spec.has_filter && spec.vortex_source.predicate().is_none() {
        let all_supported = spec.aggs.iter().all(|agg| match agg {
            ScalarAggKind::CountStar
            | ScalarAggKind::Count { .. }
            | ScalarAggKind::MinBytes { .. }
            | ScalarAggKind::MaxBytes { .. } => true,
            ScalarAggKind::Sum {
                input_type,
                output_type,
                ..
            } => {
                is_int_data_type(input_type)
                    && matches!(output_type, DataType::Int64 | DataType::UInt64)
            }
            ScalarAggKind::Avg { input_type, .. } => is_int_data_type(input_type),
            ScalarAggKind::Min { data_type, .. } | ScalarAggKind::Max { data_type, .. } => {
                is_orderable_numeric_type(data_type)
            }
        });
        if !all_supported {
            return None;
        }
        let proj_schema = spec.file_scan_config.projected_schema().ok()?;
        let mut col_names = Vec::with_capacity(spec.needed_scan_cols.len());
        for &raw_idx in &spec.needed_scan_cols {
            let field = proj_schema.fields().get(raw_idx)?;
            if file_schema.index_of(field.name()).is_err() {
                return None;
            }
            col_names.push(field.name().clone());
        }
        return Some(ZonedScalarPlan::Unfiltered { col_names });
    }

    if spec
        .aggs
        .iter()
        .all(|a| matches!(a, ScalarAggKind::CountStar))
        && let Some(pred) = spec.vortex_source.predicate()
    {
        if let Some(col_name) = match_col_not_eq_zero(pred)
            && let Ok(file_idx) = file_schema.index_of(&col_name)
            && is_int_data_type(file_schema.field(file_idx).data_type())
        {
            return Some(ZonedScalarPlan::CountNotEqZero { col_name });
        }
        if let Some((col_name, literal)) = match_col_eq_utf8(pred)
            && let Ok(file_col_idx) = file_schema.index_of(&col_name)
            && matches!(
                file_schema.field(file_col_idx).data_type(),
                DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
            )
        {
            return Some(ZonedScalarPlan::CountEqBytes { col_name, literal });
        }
    }

    None
}

/// Extracts an integer value as `i128` from a non-null Vortex [`Scalar`]
/// (unwrapping temporal/extension storage scalars when present).
///
/// Dispatches on [`DType`] first so non-matching probes never construct
/// `VortexError` backtraces.
fn scalar_to_i128(scalar: &Scalar) -> Option<i128> {
    if scalar.is_null() {
        return None;
    }
    let unwrapped = matches!(scalar.dtype(), DType::Extension(_))
        .then(|| scalar.as_extension_opt().map(|ext| ext.to_storage_scalar()))
        .flatten();
    let scalar = unwrapped.as_ref().unwrap_or(scalar);
    match scalar.dtype() {
        DType::Decimal(_, _) => {
            let dec = scalar.as_decimal_opt()?;
            match dec.decimal_value()? {
                DecimalValue::I8(v) => Some(i128::from(v)),
                DecimalValue::I16(v) => Some(i128::from(v)),
                DecimalValue::I32(v) => Some(i128::from(v)),
                DecimalValue::I64(v) => Some(i128::from(v)),
                DecimalValue::I128(v) => Some(v),
                DecimalValue::I256(_) => None,
            }
        }
        DType::Primitive(_, _) => {
            let prim = scalar.as_primitive_opt()?;
            match prim.ptype() {
                PType::I8 => prim.as_::<i8>().map(i128::from),
                PType::I16 => prim.as_::<i16>().map(i128::from),
                PType::I32 => prim.as_::<i32>().map(i128::from),
                PType::I64 => prim.as_::<i64>().map(i128::from),
                PType::U8 => prim.as_::<u8>().map(i128::from),
                PType::U16 => prim.as_::<u16>().map(i128::from),
                PType::U32 => prim.as_::<u32>().map(i128::from),
                PType::U64 => prim.as_::<u64>().map(i128::from),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Extracts a `u64` count from a non-null Vortex [`Scalar`].
fn scalar_to_u64(scalar: &Scalar) -> Option<u64> {
    u64::try_from(scalar_to_i128(scalar)?).ok()
}

/// Extracts an `f64` value from a non-null floating-point Vortex [`Scalar`].
fn scalar_to_f64(scalar: &Scalar) -> Option<f64> {
    if scalar.is_null() || !matches!(scalar.dtype(), DType::Primitive(_, _)) {
        return None;
    }
    let prim = scalar.as_primitive_opt()?;
    match prim.ptype() {
        PType::F32 => prim.as_::<f32>().map(f64::from),
        PType::F64 => prim.as_::<f64>(),
        _ => None,
    }
}

/// Returns the byte length of a non-null UTF-8 or binary Vortex [`Scalar`]
/// without allocating, so callers can pre-admit before copying into `Vec<u8>`.
fn scalar_bytes_len(scalar: &Scalar) -> Option<usize> {
    if scalar.is_null() {
        return None;
    }
    match scalar.dtype() {
        DType::Utf8(_) => scalar
            .as_utf8_opt()
            .and_then(|u| u.value())
            .map(|u| u.len()),
        DType::Binary(_) => scalar
            .as_binary_opt()
            .and_then(|b| b.value())
            .map(vortex::buffer::Buffer::len),
        _ => None,
    }
}

/// Extracts UTF-8 or binary bytes from a non-null Vortex [`Scalar`].
fn scalar_to_bytes(scalar: &Scalar) -> Option<Vec<u8>> {
    if scalar.is_null() {
        return None;
    }
    match scalar.dtype() {
        DType::Utf8(_) => scalar
            .as_utf8_opt()
            .and_then(|u| u.value())
            .map(|u| u.as_bytes().to_vec()),
        DType::Binary(_) => scalar
            .as_binary_opt()
            .and_then(|b| b.value())
            .map(|b| b.as_slice().to_vec()),
        _ => None,
    }
}

/// Reads an exact file-level statistic for `col_stats`, returning `None` if
/// absent or inexact.
fn exact_file_stat(
    col_stats: &vortex::layout::layouts::file_stats::AggregateStats,
    stat: Stat,
) -> Option<Scalar> {
    let agg_fn = stat.aggregate_fn()?;
    match col_stats.get(&agg_fn) {
        VortexPrecision::Exact(s) => Some(s),
        VortexPrecision::Inexact(_) | VortexPrecision::Absent => None,
    }
}

/// Estimates conservative heap bytes needed for `coalesce_full_file_ranges`
/// temporary tables, coalesced output `PartitionedFile` clones, and
/// `fallback_by_group` vectors so the `Zoned` summary fast path pre-admits on
/// the query `MemoryPool` BEFORE allocating any of them.
fn estimate_zoned_summary_sched_bytes(file_groups: &[FileGroup]) -> usize {
    let mut total_files = 0_usize;
    let mut owned_bytes = 0_usize;
    for fg in file_groups {
        for f in fg.files() {
            total_files = total_files.saturating_add(1);
            owned_bytes = owned_bytes
                .saturating_add(f.object_meta.location.as_ref().len())
                .saturating_add(
                    f.partition_values
                        .len()
                        .saturating_mul(size_of::<ScalarValue>().saturating_add(32)),
                );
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
    let fallback_outer_bytes = file_groups
        .len()
        .saturating_mul(size_of::<Vec<PartitionedFile>>());
    let fallback_inner_bytes = total_files
        .saturating_mul(2)
        .saturating_mul(size_of::<PartitionedFile>());
    entries_bytes
        .saturating_add(by_path_bytes)
        .saturating_add(actions_bytes)
        .saturating_add(out_bytes)
        .saturating_add(fallback_outer_bytes)
        .saturating_add(fallback_inner_bytes)
}

/// Estimates retained heap bytes for `partial_narrowed_files`: its backing
/// `Vec` capacity plus each owned [`PartitionedFile`]'s path, tags, partition
/// values, and optional ordering metadata.
fn estimate_owned_narrowed_files_bytes(
    files: &[(usize, PartitionedFile)],
    capacity: usize,
) -> usize {
    let owned_bytes: usize = files.iter().fold(0_usize, |acc, (_, f)| {
        acc.saturating_add(f.object_meta.location.as_ref().len())
            .saturating_add(f.object_meta.e_tag.as_ref().map_or(0, String::len))
            .saturating_add(f.object_meta.version.as_ref().map_or(0, String::len))
            .saturating_add(
                f.partition_values
                    .len()
                    .saturating_mul(size_of::<ScalarValue>().saturating_add(32)),
            )
            .saturating_add(f.ordering.as_ref().map_or(0, |o| {
                o.len()
                    .saturating_mul(size_of::<datafusion::physical_expr::PhysicalSortExpr>())
            }))
    });
    capacity
        .saturating_mul(size_of::<(usize, PartitionedFile)>())
        .saturating_add(owned_bytes)
}
