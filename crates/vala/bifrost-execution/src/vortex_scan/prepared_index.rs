/// Extracts a [`StatScalar`] bound from a Vortex [`vortex::array::scalar::Scalar`].
///
/// Dispatches on [`vortex::array::dtype::DType`] first so non-matching probes
/// never construct `VortexError` backtraces.
fn stat_scalar_from_vortex(scalar: &vortex::array::scalar::Scalar) -> Option<StatScalar> {
    use vortex::array::dtype::{DType, PType};

    if scalar.is_null() {
        return None;
    }
    match scalar.dtype() {
        DType::Primitive(ptype, _) => {
            let prim = scalar.as_primitive_opt()?;
            match ptype {
                PType::I8 | PType::I16 | PType::I32 | PType::I64 => {
                    prim.as_::<i64>().map(StatScalar::I64)
                }
                PType::U8 | PType::U16 | PType::U32 | PType::U64 => {
                    prim.as_::<u64>().map(StatScalar::U64)
                }
                PType::F16 | PType::F32 | PType::F64 => prim.as_::<f64>().map(StatScalar::F64),
            }
        }
        DType::Bool(_) => scalar
            .as_bool_opt()
            .and_then(|b| b.value())
            .map(StatScalar::Bool),
        DType::Utf8(_) => scalar
            .as_utf8_opt()
            .and_then(|u| u.value())
            .map(|s| StatScalar::Bytes(s.as_bytes().to_vec())),
        DType::Binary(_) => scalar
            .as_binary_opt()
            .and_then(|b| b.value())
            .map(|b| StatScalar::Bytes(b.to_vec())),
        _ => None,
    }
}

/// Extracts an exact signed 128-bit integer sum from a Vortex scalar
/// (supporting signed/unsigned integer primitives, `Decimal` `i128` values,
/// and 16-byte little-endian binary payloads).
///
/// Dispatches on [`vortex::array::dtype::DType`] and
/// [`vortex::array::dtype::PType`] first so non-matching probes never panic on
/// exact-type assertions or construct `VortexError` backtraces.
fn extract_i128_from_scalar(scalar: &vortex::array::scalar::Scalar) -> Option<i128> {
    use vortex::array::dtype::{DType, PType};

    if scalar.is_null() {
        return None;
    }
    match scalar.dtype() {
        DType::Primitive(ptype, _) => {
            let prim = scalar.as_primitive_opt()?;
            match ptype {
                PType::I8 => prim.typed_value::<i8>().map(i128::from),
                PType::I16 => prim.typed_value::<i16>().map(i128::from),
                PType::I32 => prim.typed_value::<i32>().map(i128::from),
                PType::I64 => prim.typed_value::<i64>().map(i128::from),
                PType::U8 => prim.typed_value::<u8>().map(i128::from),
                PType::U16 => prim.typed_value::<u16>().map(i128::from),
                PType::U32 => prim.typed_value::<u32>().map(i128::from),
                PType::U64 => prim.typed_value::<u64>().map(i128::from),
                PType::F16 | PType::F32 | PType::F64 => None,
            }
        }
        DType::Decimal(_, _) => {
            let dec = scalar.as_decimal_opt()?;
            let val = dec.decimal_value()?;
            match val {
                vortex::array::scalar::DecimalValue::I8(v) => Some(i128::from(v)),
                vortex::array::scalar::DecimalValue::I16(v) => Some(i128::from(v)),
                vortex::array::scalar::DecimalValue::I32(v) => Some(i128::from(v)),
                vortex::array::scalar::DecimalValue::I64(v) => Some(i128::from(v)),
                vortex::array::scalar::DecimalValue::I128(v) => Some(v),
                vortex::array::scalar::DecimalValue::I256(_) => None,
            }
        }
        DType::Binary(_) => {
            let bin = scalar.as_binary_opt().and_then(|b| b.value())?;
            let arr = <[u8; 16]>::try_from(bin.as_slice()).ok()?;
            Some(i128::from_le_bytes(arr))
        }
        _ => None,
    }
}

/// Resolves the stable Iceberg `PARQUET:field_id` column id for column `idx`
/// when `sealed_schema` supplies it, falling back to `idx`.
fn resolve_prepared_col_id(sealed_schema: Option<&arrow::datatypes::Schema>, idx: usize) -> u32 {
    sealed_schema
        .and_then(|schema| schema.fields().get(idx))
        .and_then(|field| {
            field
                .metadata()
                .get(crate::tables::fields::PARQUET_FIELD_ID)
        })
        .and_then(|raw| raw.parse::<u32>().ok())
        .unwrap_or_else(|| u32::try_from(idx).unwrap_or(u32::MAX))
}

/// Returns whether column `idx` is a floating-point column according to
/// `sealed_schema` or the Vortex footer `dtype_fallback`.
fn prepared_field_is_float(
    sealed_schema: Option<&arrow::datatypes::Schema>,
    idx: usize,
    dtype_fallback: Option<&vortex::array::dtype::DType>,
) -> bool {
    if let Some(f) = sealed_schema.and_then(|s| s.fields().get(idx)) {
        return matches!(
            f.data_type(),
            DataType::Float16 | DataType::Float32 | DataType::Float64
        );
    }
    matches!(
        dtype_fallback,
        Some(vortex::array::dtype::DType::Primitive(
            vortex::array::dtype::PType::F16
                | vortex::array::dtype::PType::F32
                | vortex::array::dtype::PType::F64,
            _
        ))
    )
}

/// Extracts `(truncated, unknown)` flags from a `BoundedMinV2` /
/// `BoundedMaxV2` aggregate partial struct when present, since Vortex wraps
/// the evaluated aggregate scalar in `Precision::Exact` while keeping
/// truncation metadata on `stat.partial()`.
fn partial_truncation_flags(
    stat: &vortex::layout::layouts::file_stats::AggregateStat,
) -> (bool, bool) {
    let Some(partial) = stat.partial() else {
        return (false, false);
    };
    if partial.is_null() || !matches!(partial.dtype(), vortex::array::dtype::DType::Struct(..)) {
        return (false, false);
    }
    let Some(st) = partial.as_struct_opt().filter(|s| !s.is_null()) else {
        return (false, false);
    };
    let truncated = st
        .field("truncated")
        .filter(|f| matches!(f.dtype(), vortex::array::dtype::DType::Bool(_)))
        .and_then(|f| f.as_bool_opt().and_then(|b| b.value()))
        .unwrap_or(false);
    let unknown = st
        .field("unknown")
        .filter(|f| matches!(f.dtype(), vortex::array::dtype::DType::Bool(_)))
        .and_then(|f| f.as_bool_opt().and_then(|b| b.value()))
        .unwrap_or(false);
    (truncated, unknown)
}

/// Accumulates file-level [`GranuleStats`] across footer aggregate statistics
/// for a single column.
struct ColumnAggregateAccumulator {
    /// Minimum bound observed for the column.
    min: Option<StatScalar>,
    /// Maximum bound observed for the column.
    max: Option<StatScalar>,
    /// Null row count observed for the column.
    null_count: Option<u64>,
    /// NaN count observed for floating-point columns.
    nan_count: Option<u64>,
    /// Exact integer sum when available without overflow.
    sum_i128: Option<i128>,
    /// Whether the column's sum overflowed `i128`.
    sum_overflow: bool,
    /// Whether every required file-level statistic is exact.
    exact: bool,
    /// Precedence of the currently recorded sum statistic (`sum_i128 > sum_v2 > sum`).
    sum_priority: u8,
}

impl ColumnAggregateAccumulator {
    /// Starts an empty exact accumulator for one column's footer aggregates.
    fn new() -> Self {
        Self {
            min: None,
            max: None,
            null_count: None,
            nan_count: None,
            sum_i128: None,
            sum_overflow: false,
            exact: true,
            sum_priority: 0,
        }
    }

    /// Applies one `min` or `max` footer aggregate stat into `slot`.
    fn apply_bound_stat(
        slot: &mut Option<StatScalar>,
        exact: &mut bool,
        stat: &vortex::layout::layouts::file_stats::AggregateStat,
    ) {
        let (truncated, unknown) = partial_truncation_flags(stat);
        if unknown {
            *exact = false;
            return;
        }
        if truncated {
            *exact = false;
        }
        match stat.value() {
            vortex::array::stats::Precision::Exact(s) => {
                if slot.is_none() {
                    *slot = stat_scalar_from_vortex(s);
                }
            }
            vortex::array::stats::Precision::Inexact(s) => {
                if slot.is_none() {
                    *slot = stat_scalar_from_vortex(s);
                    *exact = false;
                }
            }
            vortex::array::stats::Precision::Absent => {}
        }
    }

    /// Applies one `null_count` or `nan_count` footer aggregate stat into `slot`.
    fn apply_count_stat(
        slot: &mut Option<u64>,
        exact: &mut bool,
        stat: &vortex::layout::layouts::file_stats::AggregateStat,
    ) {
        match stat.value() {
            vortex::array::stats::Precision::Exact(s) => {
                if let Some(nc) = s.as_primitive_opt().and_then(|p| p.as_::<u64>()) {
                    *slot = Some(nc);
                }
            }
            vortex::array::stats::Precision::Inexact(s) => {
                *exact = false;
                if slot.is_none()
                    && let Some(nc) = s.as_primitive_opt().and_then(|p| p.as_::<u64>())
                {
                    *slot = Some(nc);
                }
            }
            vortex::array::stats::Precision::Absent => {}
        }
    }

    /// Applies one `sum_i128`, `sum_v2`, or `sum` footer aggregate stat,
    /// respecting priority precedence and overflow semantics.
    fn apply_sum_stat(
        &mut self,
        stat: &vortex::layout::layouts::file_stats::AggregateStat,
        priority: u8,
        row_count: u64,
    ) {
        if priority < self.sum_priority {
            return;
        }
        if let Some(partial) = stat.partial()
            && !partial.is_null()
            && matches!(partial.dtype(), vortex::array::dtype::DType::Struct(..))
            && let Some(struct_scalar) = partial.as_struct_opt().filter(|s| !s.is_null())
        {
            let overflow_flag = struct_scalar
                .field_by_idx(1)
                .filter(|f| matches!(f.dtype(), vortex::array::dtype::DType::Bool(_)))
                .and_then(|f| f.as_bool_opt().and_then(|b| b.value()))
                .unwrap_or(false);
            let is_empty = struct_scalar
                .field_by_idx(2)
                .filter(|f| matches!(f.dtype(), vortex::array::dtype::DType::Bool(_)))
                .and_then(|f| f.as_bool_opt().and_then(|b| b.value()))
                .unwrap_or(false);
            if overflow_flag {
                self.sum_priority = priority;
                self.sum_overflow = true;
                self.sum_i128 = None;
                self.exact = false;
                return;
            }
            if is_empty {
                self.sum_priority = priority;
                self.sum_overflow = false;
                self.sum_i128 = None;
                return;
            }
            if let Some(sum_field) = struct_scalar.field_by_idx(0)
                && let Some(v) = extract_i128_from_scalar(&sum_field)
            {
                self.sum_priority = priority;
                self.sum_overflow = false;
                self.sum_i128 = Some(v);
                return;
            }
        }
        if let vortex::array::stats::Precision::Exact(s) = stat.value() {
            if let Some(v) = extract_i128_from_scalar(s) {
                self.sum_priority = priority;
                self.sum_overflow = false;
                self.sum_i128 = Some(v);
            } else if s.is_null() && row_count > self.null_count.unwrap_or(0) {
                self.sum_priority = priority;
                self.sum_overflow = true;
                self.sum_i128 = None;
                self.exact = false;
            }
        }
    }

    /// Incorporates one footer [`vortex::layout::layouts::file_stats::AggregateStat`].
    fn apply_stat(
        &mut self,
        stat: &vortex::layout::layouts::file_stats::AggregateStat,
        row_count: u64,
    ) {
        let id = stat.aggregate_fn().id();
        match id.as_ref() {
            "vortex.min" | "vortex.bounded_min" | "vortex.bounded_min_v2" => {
                Self::apply_bound_stat(&mut self.min, &mut self.exact, stat);
            }
            "vortex.max" | "vortex.bounded_max" | "vortex.bounded_max_v2" => {
                Self::apply_bound_stat(&mut self.max, &mut self.exact, stat);
            }
            "vortex.null_count" => {
                Self::apply_count_stat(&mut self.null_count, &mut self.exact, stat);
            }
            "vortex.nan_count" => {
                Self::apply_count_stat(&mut self.nan_count, &mut self.exact, stat);
            }
            "vortex.sum_i128" => self.apply_sum_stat(stat, 3, row_count),
            "vortex.sum_v2" => self.apply_sum_stat(stat, 2, row_count),
            "vortex.sum" => self.apply_sum_stat(stat, 1, row_count),
            _ => {}
        }
    }

    /// Finalizes accumulated footer aggregates into a file-level [`GranuleStats`].
    fn finish(mut self, row_count: u64, is_float: bool) -> GranuleStats {
        if self.null_count.is_none() || (self.nan_count.is_none() && is_float) {
            self.exact = false;
        }
        if !is_float && self.nan_count.is_none() {
            self.nan_count = Some(0);
        }
        let non_null = self
            .null_count
            .map(|nc| u32::try_from(row_count.saturating_sub(nc)).unwrap_or(u32::MAX));
        GranuleStats {
            row_range: (0, row_count),
            min: self.min,
            max: self.max,
            non_null,
            null_count: self
                .null_count
                .map(|nc| u32::try_from(nc).unwrap_or(u32::MAX)),
            nan_count: self
                .nan_count
                .map(|nc| u32::try_from(nc).unwrap_or(u32::MAX)),
            sum_i128: self.sum_i128,
            sum_overflow: self.sum_overflow,
            dict_code_range: None,
            exact: self.exact,
        }
    }
}

/// Returns an unknown/inexact file-level [`GranuleStats`] placeholder for a
/// top-level field that lacks footer aggregate statistics.
fn unknown_file_stats(row_count: u64) -> GranuleStats {
    GranuleStats {
        row_range: (0, row_count),
        min: None,
        max: None,
        non_null: None,
        null_count: None,
        nan_count: None,
        sum_i128: None,
        sum_overflow: false,
        dict_code_range: None,
        exact: false,
    }
}

/// Accumulates one top-level field's [`GranuleStats`] by physical
/// [`vortex::dtype::FieldPath`] lookup in `file_stats`, returning an unknown
/// placeholder when `file_stats` is absent or omits `path` (for example, a
/// non-nullable struct field in Vortex's nested post-order layout).
fn resolve_top_level_file_stats(
    file_stats: Option<&vortex::file::FileStatistics>,
    path: &vortex::dtype::FieldPath,
    sealed_schema: Option<&arrow::datatypes::Schema>,
    idx: usize,
    row_count: u64,
) -> GranuleStats {
    let Some((agg_stats, dtype)) = file_stats.and_then(|fs| fs.get_by_path(path)) else {
        return unknown_file_stats(row_count);
    };
    let mut acc = ColumnAggregateAccumulator::new();
    for stat in agg_stats.iter() {
        acc.apply_stat(stat, row_count);
    }
    let is_float = prepared_field_is_float(sealed_schema, idx, Some(dtype));
    acc.finish(row_count, is_float)
}

/// Builds file-level [`PreparedFileIndex`] entries in top-level physical field
/// order using [`vortex::file::FileStatistics::get_by_path`] and optional
/// Iceberg `PARQUET:field_id` metadata from `sealed_schema` for stable
/// `col_id` mapping.
///
/// Preserves unknown slots for top-level fields omitted from Vortex's nested
/// post-order statistics layout so sibling nested sub-field statistics can
/// never alias a subsequent top-level column.
fn build_prepared_file_index_with_schema(
    footer: &vortex::file::Footer,
    sealed_schema: Option<&arrow::datatypes::Schema>,
) -> PreparedFileIndex {
    let row_count = footer.row_count();
    let file_stats = footer.statistics();
    let mut columns = Vec::new();
    if let vortex::array::dtype::DType::Struct(struct_fields, _) = footer.dtype() {
        columns.reserve(struct_fields.nfields());
        for (idx, field_name) in struct_fields.names().iter().enumerate() {
            let path = vortex::dtype::FieldPath::from_name(field_name.clone());
            let stats =
                resolve_top_level_file_stats(file_stats, &path, sealed_schema, idx, row_count);
            columns.push(PreparedColumnStats {
                col_id: resolve_prepared_col_id(sealed_schema, idx),
                file_stats: stats,
                granules: Vec::new(),
            });
        }
    } else {
        let path = vortex::dtype::FieldPath::root();
        let stats = resolve_top_level_file_stats(file_stats, &path, sealed_schema, 0, row_count);
        columns.push(PreparedColumnStats {
            col_id: resolve_prepared_col_id(sealed_schema, 0),
            file_stats: stats,
            granules: Vec::new(),
        });
    }
    PreparedFileIndex {
        row_count,
        granule_rows: 8_192,
        columns,
    }
}

/// Reads the per-granule stats `StructArray` from a `Zoned` layout's auxiliary
/// child layout (slot 1).
async fn read_zoned_stats_struct(
    file: &VortexFile,
    zoned_layout: &vortex::layout::LayoutRef,
    session: &VortexSession,
) -> Option<(usize, vortex::array::arrays::StructArray)> {
    use vortex::array::VortexSessionExecute as _;
    use vortex::layout::LayoutReaderContext;
    use vortex::layout::layouts::zoned::Zoned;
    use vortex::mask::Mask;

    let zoned = zoned_layout.as_opt::<Zoned>()?;
    let zone_len = zoned.zone_len();
    let nzones = zoned.nzones();
    if zone_len == 0 || nzones == 0 {
        return None;
    }
    let stats_layout = zoned_layout.slot(1).ok().flatten()?;
    let reader = stats_layout
        .new_reader(
            Arc::from("prepared_zones"),
            file.segment_source(),
            session,
            &LayoutReaderContext::default(),
        )
        .ok()?;
    let expr = vortex::expr::root().bind(stats_layout.dtype()).ok()?;
    let arr = reader
        .projection_evaluation(
            &(0..nzones as u64),
            &expr,
            vortex::array::MaskFuture::ready(Mask::new_true(nzones)),
        )
        .ok()?
        .await
        .ok()?;
    let mut exec = session.create_execution_ctx();
    let struct_arr = arr
        .execute::<vortex::array::arrays::StructArray>(&mut exec)
        .ok()?;
    Some((zone_len, struct_arr))
}

/// Row range and codes layout for one `Dict` slice within a column layout.
struct DictSliceSpan {
    /// Inclusive starting row index of this dictionary slice.
    row_start: u64,
    /// Exclusive ending row index of this dictionary slice.
    row_end: u64,
    /// Codes child layout paired with this dictionary slice.
    codes_layout: vortex::layout::LayoutRef,
}

/// Recursively collects every [`DictSliceSpan`] in layout row order.
fn collect_dict_slices(
    layout: &vortex::layout::LayoutRef,
    row_cursor: u64,
    out: &mut Vec<DictSliceSpan>,
) {
    use vortex::layout::layouts::chunked::Chunked;
    use vortex::layout::layouts::dict::{Dict, IndexedDict};
    use vortex::layout::layouts::zoned::Zoned;

    let len = layout.row_count();
    if len == 0 {
        return;
    }
    if layout.nchildren() == 0 {
        return;
    }
    if layout.is::<Dict>() || layout.is::<IndexedDict>() {
        if let Ok(Some(codes)) = layout.slot(1) {
            out.push(DictSliceSpan {
                row_start: row_cursor,
                row_end: row_cursor.saturating_add(len),
                codes_layout: codes,
            });
        }
        return;
    }
    if layout.is::<Chunked>() {
        let mut cur = row_cursor;
        for slot in 0..layout.nslots() {
            if let Ok(Some(child)) = layout.slot(slot) {
                let child_len = child.row_count();
                collect_dict_slices(&child, cur, out);
                cur = cur.saturating_add(child_len);
            }
        }
        return;
    }
    if layout.is::<Zoned>() {
        if let Ok(Some(data_child)) = layout.slot(0) {
            collect_dict_slices(&data_child, row_cursor, out);
        }
        return;
    }
    for slot in 0..layout.nslots() {
        if let Ok(Some(child)) = layout.slot(slot)
            && child.row_count() == len
        {
            collect_dict_slices(&child, row_cursor, out);
            break;
        }
    }
}

/// Per-granule dictionary code range ownership state.
///
/// A parent granule carries an exact `[min_code, max_code]` bound only when
/// one complete matching dictionary slice interval covers its exact
/// `[g_start, g_end)` row range. Overlaps spanning multiple independent
/// dictionaries (such as a mid-granule byte-cap rollover) or wider
/// unaligned code zones stay [`Self::Unavailable`].
#[derive(Clone, Copy)]
enum GranuleDictRangeState {
    /// No dictionary slice has overlapped this granule yet.
    Empty,
    /// Exactly one dictionary slice interval matched this granule's exact
    /// row range with `[min_code, max_code]`.
    Exact(u32, u32),
    /// Multiple slices, partial coverage, or an unaligned wider code zone
    /// overlapped this granule; code range must remain unavailable (`None`).
    Unavailable,
}

impl GranuleDictRangeState {
    /// Records an exact `[min_c, max_c]` range match on this granule,
    /// downgrading to [`Self::Unavailable`] if another slice already claimed it.
    fn record_exact(&mut self, min_c: u32, max_c: u32) {
        *self = match *self {
            Self::Empty => Self::Exact(min_c, max_c),
            Self::Exact(_, _) | Self::Unavailable => Self::Unavailable,
        };
    }
}

/// Computes the `(min_code, max_code)` bounds across `[local_start..local_end)`
/// of a canonical primitive codes array, skipping nulls in `mask`.
fn primitive_code_min_max(
    prim: &vortex::array::arrays::PrimitiveArray,
    mask: &vortex::mask::Mask,
    all_valid: bool,
    local_start: usize,
    local_end: usize,
) -> Option<(u32, u32)> {
    use vortex::array::dtype::PType;

    let mut min_c = u32::MAX;
    let mut max_c = u32::MIN;
    let mut any = false;
    for i in local_start..local_end.min(prim.len()) {
        if !all_valid && !mask.value(i) {
            continue;
        }
        let code_opt = match prim.ptype() {
            PType::U32 => prim.as_slice::<u32>().get(i).copied(),
            PType::U16 => prim.as_slice::<u16>().get(i).map(|&v| u32::from(v)),
            PType::U8 => prim.as_slice::<u8>().get(i).map(|&v| u32::from(v)),
            PType::U64 => prim
                .as_slice::<u64>()
                .get(i)
                .and_then(|&v| u32::try_from(v).ok()),
            _ => None,
        };
        if let Some(code) = code_opt {
            min_c = min_c.min(code);
            max_c = max_c.max(code);
            any = true;
        }
    }
    any.then_some((min_c, max_c))
}

/// Maps dictionary slice code ranges onto parent row granules while enforcing
/// strict single-slice granule alignment.
struct DictCodeRangeMapper {
    /// Per-parent-granule ownership states.
    states: Vec<GranuleDictRangeState>,
    /// Parent granule row span.
    zone_len: usize,
    /// Total rows in the column layout.
    total_rows: u64,
}

impl DictCodeRangeMapper {
    /// Initializes an empty mapper over `nzones` parent granules.
    fn new(nzones: usize, zone_len: usize, total_rows: u64) -> Self {
        Self {
            states: vec![GranuleDictRangeState::Empty; nzones],
            zone_len,
            total_rows,
        }
    }

    /// Returns the `[start, end)` parent row range of granule `g`.
    fn granule_bounds(&self, g: usize) -> (u64, u64) {
        let zone_len_u64 = self.zone_len as u64;
        let g_start = (g as u64).saturating_mul(zone_len_u64);
        let g_end = g_start.saturating_add(zone_len_u64).min(self.total_rows);
        (g_start, g_end)
    }

    /// Returns the inclusive `(first_g, last_g)` granule indices overlapped by
    /// `[row_start, row_end)`.
    fn granule_span(&self, row_start: u64, row_end: u64) -> (usize, usize) {
        let nzones = self.states.len();
        let zone_len_u64 = self.zone_len as u64;
        let first_g = usize::try_from(row_start / zone_len_u64).unwrap_or(nzones);
        let last_g = usize::try_from((row_end - 1) / zone_len_u64)
            .unwrap_or(nzones)
            .min(nzones.saturating_sub(1));
        (first_g, last_g)
    }

    /// Marks partially overlapped parent granules [`GranuleDictRangeState::Unavailable`]
    /// and returns whether at least one parent granule is completely covered by
    /// `slice`.
    fn mark_partial_overlaps(&mut self, slice: &DictSliceSpan) -> bool {
        let (first_g, last_g) = self.granule_span(slice.row_start, slice.row_end);
        let mut any_full_granule = false;
        for g in first_g..=last_g.min(self.states.len().saturating_sub(1)) {
            let (g_start, g_end) = self.granule_bounds(g);
            if slice.row_start > g_start || slice.row_end < g_end {
                self.states[g] = GranuleDictRangeState::Unavailable;
            } else {
                any_full_granule = true;
            }
        }
        any_full_granule
    }

    /// Applies zoned min/max code statistics for `slice`, returning `true` when
    /// `slice.codes_layout` was a `Zoned` layout with usable min/max columns.
    async fn apply_zoned_codes(
        &mut self,
        file: &VortexFile,
        slice: &DictSliceSpan,
        session: &VortexSession,
        exec: &mut vortex::array::ExecutionCtx,
    ) -> bool {
        use vortex::array::arrays::struct_::StructArrayExt as _;
        use vortex::layout::layouts::zoned::Zoned;

        if !slice.codes_layout.is::<Zoned>() {
            return false;
        }
        let Some((code_zone_len, stats)) =
            read_zoned_stats_struct(file, &slice.codes_layout, session).await
        else {
            return false;
        };
        if code_zone_len == 0 {
            return false;
        }
        let fields = stats.names();
        let min_col = fields
            .iter()
            .position(|n| n.as_ref() == "min" || n.as_ref().starts_with("vortex.min"));
        let max_col = fields
            .iter()
            .position(|n| n.as_ref() == "max" || n.as_ref().starts_with("vortex.max"));
        let (Some(min_idx), Some(max_idx)) = (min_col, max_col) else {
            return false;
        };
        let min_vals = extract_u32_column(stats.unmasked_field(min_idx), exec);
        let max_vals = extract_u32_column(stats.unmasked_field(max_idx), exec);
        for z in 0..stats.len() {
            let c_start = slice
                .row_start
                .saturating_add((z as u64).saturating_mul(code_zone_len as u64));
            let c_end = c_start
                .saturating_add(code_zone_len as u64)
                .min(slice.row_end);
            if c_end <= c_start {
                continue;
            }
            let (c_first_g, c_last_g) = self.granule_span(c_start, c_end);
            let bounds_opt = min_vals
                .get(z)
                .copied()
                .flatten()
                .zip(max_vals.get(z).copied().flatten());
            for g in c_first_g..=c_last_g.min(self.states.len().saturating_sub(1)) {
                let (g_start, g_end) = self.granule_bounds(g);
                if c_start == g_start
                    && c_end == g_end
                    && let Some((min_c, max_c)) = bounds_opt
                {
                    self.states[g].record_exact(min_c, max_c);
                } else {
                    self.states[g] = GranuleDictRangeState::Unavailable;
                }
            }
        }
        true
    }

    /// Evaluates a small (`<= zone_len`) un-zoned `Flat` dictionary codes slice
    /// directly for completely covered parent granules, leaving large un-zoned
    /// slices marked [`GranuleDictRangeState::Unavailable`].
    async fn apply_flat_codes(
        &mut self,
        file: &VortexFile,
        slice: &DictSliceSpan,
        session: &VortexSession,
        exec: &mut vortex::array::ExecutionCtx,
    ) {
        use vortex::array::arrays::PrimitiveArray;
        use vortex::layout::LayoutReaderContext;
        use vortex::mask::Mask;

        let codes_len = usize::try_from(slice.codes_layout.row_count()).unwrap_or(0);
        if codes_len == 0 {
            return;
        }
        let (first_g, last_g) = self.granule_span(slice.row_start, slice.row_end);
        if codes_len > self.zone_len {
            for state in self
                .states
                .iter_mut()
                .take(last_g.saturating_add(1))
                .skip(first_g)
            {
                *state = GranuleDictRangeState::Unavailable;
            }
            return;
        }
        let Ok(reader) = slice.codes_layout.new_reader(
            Arc::from("prepared_dict_codes"),
            file.segment_source(),
            session,
            &LayoutReaderContext::default(),
        ) else {
            return;
        };
        let Ok(expr) = vortex::expr::root().bind(slice.codes_layout.dtype()) else {
            return;
        };
        let Ok(eval_fut) = reader.projection_evaluation(
            &(0..codes_len as u64),
            &expr,
            vortex::array::MaskFuture::ready(Mask::new_true(codes_len)),
        ) else {
            return;
        };
        let Ok(codes_arr) = eval_fut.await else {
            return;
        };
        let Ok(prim) = codes_arr.execute::<PrimitiveArray>(exec) else {
            return;
        };
        let Ok(mask) = prim
            .validity()
            .and_then(|v| v.execute_mask(prim.len(), exec))
        else {
            return;
        };
        let all_valid = matches!(mask, Mask::AllTrue(_));
        for g in first_g..=last_g.min(self.states.len().saturating_sub(1)) {
            if matches!(self.states[g], GranuleDictRangeState::Unavailable) {
                continue;
            }
            let (g_start, g_end) = self.granule_bounds(g);
            if slice.row_start > g_start || slice.row_end < g_end {
                self.states[g] = GranuleDictRangeState::Unavailable;
                continue;
            }
            let local_start = usize::try_from(g_start - slice.row_start).unwrap_or(0);
            let local_end = usize::try_from(g_end - slice.row_start).unwrap_or(prim.len());
            if let Some((min_c, max_c)) =
                primitive_code_min_max(&prim, &mask, all_valid, local_start, local_end)
            {
                self.states[g].record_exact(min_c, max_c);
            }
        }
    }

    /// Consumes the mapper and produces per-granule `Option<(min_code, max_code)>`.
    fn into_ranges(self) -> Vec<Option<(u32, u32)>> {
        self.states
            .into_iter()
            .map(|s| match s {
                GranuleDictRangeState::Exact(lo, hi) => Some((lo, hi)),
                GranuleDictRangeState::Empty | GranuleDictRangeState::Unavailable => None,
            })
            .collect()
    }
}

/// Maps per-granule `[min_code, max_code]` bounds onto parent `[start, end)`
/// row granules by walking `col_layout` with exact parent-row coordinates so
/// flat/fallback slices leave `None` and later dictionary slices attach strictly
/// to the parent granules they cover.
async fn map_dict_code_ranges_by_parent_rows(
    file: &VortexFile,
    col_layout: &vortex::layout::LayoutRef,
    zone_len: usize,
    nzones: usize,
    session: &VortexSession,
) -> Vec<Option<(u32, u32)>> {
    use vortex::array::VortexSessionExecute as _;

    if zone_len == 0 || nzones == 0 {
        return Vec::new();
    }
    let mut slices = Vec::new();
    collect_dict_slices(col_layout, 0, &mut slices);
    if slices.is_empty() {
        return Vec::new();
    }
    let mut mapper = DictCodeRangeMapper::new(nzones, zone_len, col_layout.row_count());
    let mut exec = session.create_execution_ctx();
    for slice in &slices {
        if slice.row_end <= slice.row_start {
            continue;
        }
        if !mapper.mark_partial_overlaps(slice) {
            continue;
        }
        if mapper
            .apply_zoned_codes(file, slice, session, &mut exec)
            .await
        {
            continue;
        }
        mapper
            .apply_flat_codes(file, slice, session, &mut exec)
            .await;
    }
    mapper.into_ranges()
}

/// Bounded concurrency for fetching per-column zoned statistics during
/// [`build_prepared_file_index_from_file`].
const PREPARED_INDEX_COLUMN_CONCURRENCY: usize = 8;

/// Decoded per-zone integer sum state extracted once per stats column.
#[derive(Clone, Copy)]
enum ZoneSum {
    /// Exact non-overflowing `i128` sum.
    Value(i128),
    /// Sum overflowed `i128` (granule sum unavailable, `exact = false`).
    Overflow,
    /// All-null or absent sum (not an overflow).
    Empty,
    /// Null scalar in a non-struct sum column (overflow iff `zone_rows > null_count`).
    Null,
}

/// Maps every valid element of `slice` through fallible conversion `f`,
/// returning `None` for masked-out or out-of-range entries.
fn try_map_valid_slice<T: Copy, R>(
    slice: &[T],
    mask: &vortex::mask::Mask,
    all_valid: bool,
    f: impl Fn(T) -> Option<R>,
) -> Vec<Option<R>> {
    slice
        .iter()
        .enumerate()
        .map(|(i, &v)| {
            if all_valid || mask.value(i) {
                f(v)
            } else {
                None
            }
        })
        .collect()
}

/// Canonicalizes a Vortex stats column into `Vec<Option<u32>>` in a single
/// vector execution pass instead of per-zone scalar dispatches.
fn extract_u32_column(
    arr: &vortex::array::ArrayRef,
    exec: &mut vortex::array::ExecutionCtx,
) -> Vec<Option<u32>> {
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::dtype::PType;
    use vortex::mask::Mask;

    let len = arr.len();
    let Ok(prim) = arr.clone().execute::<PrimitiveArray>(exec) else {
        return vec![None; len];
    };
    let Ok(mask) = prim.validity().and_then(|v| v.execute_mask(len, exec)) else {
        return vec![None; len];
    };
    let all_valid = matches!(mask, Mask::AllTrue(_));
    match prim.ptype() {
        PType::U32 => map_valid_slice(prim.as_slice::<u32>(), &mask, all_valid, |v| v),
        PType::U16 => map_valid_slice(prim.as_slice::<u16>(), &mask, all_valid, u32::from),
        PType::U8 => map_valid_slice(prim.as_slice::<u8>(), &mask, all_valid, u32::from),
        PType::U64 => try_map_valid_slice(prim.as_slice::<u64>(), &mask, all_valid, |v| {
            u32::try_from(v).ok()
        }),
        PType::I8 => try_map_valid_slice(prim.as_slice::<i8>(), &mask, all_valid, |v| {
            u32::try_from(v).ok()
        }),
        PType::I16 => try_map_valid_slice(prim.as_slice::<i16>(), &mask, all_valid, |v| {
            u32::try_from(v).ok()
        }),
        PType::I32 => try_map_valid_slice(prim.as_slice::<i32>(), &mask, all_valid, |v| {
            u32::try_from(v).ok()
        }),
        PType::I64 => try_map_valid_slice(prim.as_slice::<i64>(), &mask, all_valid, |v| {
            u32::try_from(v).ok()
        }),
        _ => vec![None; len],
    }
}

/// Canonicalizes a Vortex stats column into `Vec<Option<u64>>` in a single
/// vector execution pass.
fn extract_u64_column(
    arr: &vortex::array::ArrayRef,
    exec: &mut vortex::array::ExecutionCtx,
) -> Vec<Option<u64>> {
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::dtype::PType;
    use vortex::mask::Mask;

    let len = arr.len();
    let Ok(prim) = arr.clone().execute::<PrimitiveArray>(exec) else {
        return vec![None; len];
    };
    let Ok(mask) = prim.validity().and_then(|v| v.execute_mask(len, exec)) else {
        return vec![None; len];
    };
    let all_valid = matches!(mask, Mask::AllTrue(_));
    match prim.ptype() {
        PType::U64 => map_valid_slice(prim.as_slice::<u64>(), &mask, all_valid, |v| v),
        PType::U32 => map_valid_slice(prim.as_slice::<u32>(), &mask, all_valid, u64::from),
        PType::U16 => map_valid_slice(prim.as_slice::<u16>(), &mask, all_valid, u64::from),
        PType::U8 => map_valid_slice(prim.as_slice::<u8>(), &mask, all_valid, u64::from),
        PType::I8 => try_map_valid_slice(prim.as_slice::<i8>(), &mask, all_valid, |v| {
            u64::try_from(v).ok()
        }),
        PType::I16 => try_map_valid_slice(prim.as_slice::<i16>(), &mask, all_valid, |v| {
            u64::try_from(v).ok()
        }),
        PType::I32 => try_map_valid_slice(prim.as_slice::<i32>(), &mask, all_valid, |v| {
            u64::try_from(v).ok()
        }),
        PType::I64 => try_map_valid_slice(prim.as_slice::<i64>(), &mask, all_valid, |v| {
            u64::try_from(v).ok()
        }),
        _ => vec![None; len],
    }
}

/// Canonicalizes a Vortex boolean stats column into `Vec<bool>` (`false` for
/// nulls) in a single vector execution pass.
fn extract_bool_column(
    arr: &vortex::array::ArrayRef,
    exec: &mut vortex::array::ExecutionCtx,
) -> Vec<bool> {
    use vortex::array::arrays::BoolArray;
    use vortex::array::arrays::bool::BoolArrayExt as _;
    use vortex::mask::Mask;

    let len = arr.len();
    let Ok(bool_arr) = arr.clone().execute::<BoolArray>(exec) else {
        return vec![false; len];
    };
    let Ok(mask) = bool_arr.validity().and_then(|v| v.execute_mask(len, exec)) else {
        return vec![false; len];
    };
    let all_valid = matches!(mask, Mask::AllTrue(_));
    let bits = bool_arr.to_bit_buffer();
    (0..len)
        .map(|i| (all_valid || mask.value(i)) && bits.value(i))
        .collect()
}

/// Maps every valid element of `slice` through `f`, returning `None` for
/// entries masked out by `mask`.
fn map_valid_slice<T: Copy, R>(
    slice: &[T],
    mask: &vortex::mask::Mask,
    all_valid: bool,
    f: impl Fn(T) -> R,
) -> Vec<Option<R>> {
    slice
        .iter()
        .enumerate()
        .map(|(i, &v)| (all_valid || mask.value(i)).then(|| f(v)))
        .collect()
}

/// Canonicalizes a primitive `min`/`max` stats column into
/// `Vec<Option<StatScalar>>`.
fn extract_primitive_stat_scalars(
    arr: &vortex::array::ArrayRef,
    exec: &mut vortex::array::ExecutionCtx,
) -> Vec<Option<StatScalar>> {
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::dtype::PType;
    use vortex::mask::Mask;

    let len = arr.len();
    let Ok(prim) = arr.clone().execute::<PrimitiveArray>(exec) else {
        return vec![None; len];
    };
    let Ok(mask) = prim.validity().and_then(|v| v.execute_mask(len, exec)) else {
        return vec![None; len];
    };
    let all_valid = matches!(mask, Mask::AllTrue(_));
    match prim.ptype() {
        PType::I8 => map_valid_slice(prim.as_slice::<i8>(), &mask, all_valid, |v| {
            StatScalar::I64(i64::from(v))
        }),
        PType::I16 => map_valid_slice(prim.as_slice::<i16>(), &mask, all_valid, |v| {
            StatScalar::I64(i64::from(v))
        }),
        PType::I32 => map_valid_slice(prim.as_slice::<i32>(), &mask, all_valid, |v| {
            StatScalar::I64(i64::from(v))
        }),
        PType::I64 => map_valid_slice(prim.as_slice::<i64>(), &mask, all_valid, StatScalar::I64),
        PType::U8 => map_valid_slice(prim.as_slice::<u8>(), &mask, all_valid, |v| {
            StatScalar::I64(i64::from(v))
        }),
        PType::U16 => map_valid_slice(prim.as_slice::<u16>(), &mask, all_valid, |v| {
            StatScalar::I64(i64::from(v))
        }),
        PType::U32 => map_valid_slice(prim.as_slice::<u32>(), &mask, all_valid, |v| {
            StatScalar::I64(i64::from(v))
        }),
        PType::U64 => map_valid_slice(prim.as_slice::<u64>(), &mask, all_valid, |v| {
            i64::try_from(v).map_or(StatScalar::U64(v), StatScalar::I64)
        }),
        PType::F16 => map_valid_slice(
            prim.as_slice::<vortex::array::dtype::half::f16>(),
            &mask,
            all_valid,
            |v| StatScalar::F64(f64::from(v)),
        ),
        PType::F32 => map_valid_slice(prim.as_slice::<f32>(), &mask, all_valid, |v| {
            StatScalar::F64(f64::from(v))
        }),
        PType::F64 => map_valid_slice(prim.as_slice::<f64>(), &mask, all_valid, StatScalar::F64),
    }
}

/// Canonicalizes a Vortex `min`/`max` stats column into
/// `Vec<Option<StatScalar>>` in a single vector execution pass, preserving
/// exact [`stat_scalar_from_vortex`] type mapping.
fn extract_stat_scalar_column(
    arr: &vortex::array::ArrayRef,
    exec: &mut vortex::array::ExecutionCtx,
) -> Vec<Option<StatScalar>> {
    use vortex::array::arrays::bool::BoolArrayExt as _;
    use vortex::array::arrays::{BoolArray, VarBinViewArray};
    use vortex::array::dtype::DType;
    use vortex::mask::Mask;

    let len = arr.len();
    match arr.dtype() {
        DType::Primitive(_, _) => extract_primitive_stat_scalars(arr, exec),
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

/// Canonicalizes a primitive integer stats column into `Vec<Option<i128>>`.
fn extract_primitive_i128_column(
    arr: &vortex::array::ArrayRef,
    exec: &mut vortex::array::ExecutionCtx,
) -> Vec<Option<i128>> {
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::dtype::PType;
    use vortex::mask::Mask;

    let len = arr.len();
    let Ok(prim) = arr.clone().execute::<PrimitiveArray>(exec) else {
        return vec![None; len];
    };
    let Ok(mask) = prim.validity().and_then(|v| v.execute_mask(len, exec)) else {
        return vec![None; len];
    };
    let all_valid = matches!(mask, Mask::AllTrue(_));
    match prim.ptype() {
        PType::I8 => map_valid_slice(prim.as_slice::<i8>(), &mask, all_valid, i128::from),
        PType::I16 => map_valid_slice(prim.as_slice::<i16>(), &mask, all_valid, i128::from),
        PType::I32 => map_valid_slice(prim.as_slice::<i32>(), &mask, all_valid, i128::from),
        PType::I64 => map_valid_slice(prim.as_slice::<i64>(), &mask, all_valid, i128::from),
        PType::U8 => map_valid_slice(prim.as_slice::<u8>(), &mask, all_valid, i128::from),
        PType::U16 => map_valid_slice(prim.as_slice::<u16>(), &mask, all_valid, i128::from),
        PType::U32 => map_valid_slice(prim.as_slice::<u32>(), &mask, all_valid, i128::from),
        PType::U64 => map_valid_slice(prim.as_slice::<u64>(), &mask, all_valid, i128::from),
        PType::F16 | PType::F32 | PType::F64 => vec![None; len],
    }
}

/// Canonicalizes a decimal stats column into `Vec<Option<i128>>`.
fn extract_decimal_i128_column(
    arr: &vortex::array::ArrayRef,
    exec: &mut vortex::array::ExecutionCtx,
) -> Vec<Option<i128>> {
    use vortex::array::arrays::DecimalArray;
    use vortex::array::dtype::DecimalType;
    use vortex::mask::Mask;

    let len = arr.len();
    let Ok(dec) = arr.clone().execute::<DecimalArray>(exec) else {
        return vec![None; len];
    };
    let Ok(mask) = dec.validity().and_then(|v| v.execute_mask(len, exec)) else {
        return vec![None; len];
    };
    let all_valid = matches!(mask, Mask::AllTrue(_));
    match dec.values_type() {
        DecimalType::I8 => {
            map_valid_slice(dec.buffer::<i8>().as_slice(), &mask, all_valid, i128::from)
        }
        DecimalType::I16 => {
            map_valid_slice(dec.buffer::<i16>().as_slice(), &mask, all_valid, i128::from)
        }
        DecimalType::I32 => {
            map_valid_slice(dec.buffer::<i32>().as_slice(), &mask, all_valid, i128::from)
        }
        DecimalType::I64 => {
            map_valid_slice(dec.buffer::<i64>().as_slice(), &mask, all_valid, i128::from)
        }
        DecimalType::I128 => {
            map_valid_slice(dec.buffer::<i128>().as_slice(), &mask, all_valid, |v| v)
        }
        DecimalType::I256 => vec![None; len],
    }
}

/// Canonicalizes a Vortex integer/decimal/16-byte-binary sum value column into
/// `Vec<Option<i128>>` in a single vector execution pass.
fn extract_i128_column(
    arr: &vortex::array::ArrayRef,
    exec: &mut vortex::array::ExecutionCtx,
) -> Vec<Option<i128>> {
    use vortex::array::arrays::VarBinViewArray;
    use vortex::array::dtype::DType;
    use vortex::mask::Mask;

    let len = arr.len();
    match arr.dtype() {
        DType::Primitive(_, _) => extract_primitive_i128_column(arr, exec),
        DType::Decimal(_, _) => extract_decimal_i128_column(arr, exec),
        DType::Binary(_) => {
            let Ok(vbv) = arr.clone().execute::<VarBinViewArray>(exec) else {
                return vec![None; len];
            };
            let Ok(mask) = vbv.validity().and_then(|v| v.execute_mask(len, exec)) else {
                return vec![None; len];
            };
            let all_valid = matches!(mask, Mask::AllTrue(_));
            (0..len)
                .map(|i| {
                    if !all_valid && !mask.value(i) {
                        return None;
                    }
                    let bytes = vbv.bytes_at(i);
                    let arr16 = <[u8; 16]>::try_from(bytes.as_slice()).ok()?;
                    Some(i128::from_le_bytes(arr16))
                })
                .collect()
        }
        _ => vec![None; len],
    }
}

/// Canonicalizes a Vortex `vortex.sum_i128` / `vortex.sum_v2` stats column
/// (either a partial struct `(sum, overflow, is_empty)` or a direct scalar
/// column) into `Vec<ZoneSum>` in a single vector execution pass.
fn extract_sum_column(
    arr: &vortex::array::ArrayRef,
    exec: &mut vortex::array::ExecutionCtx,
) -> Vec<ZoneSum> {
    use vortex::array::arrays::StructArray;
    use vortex::array::arrays::struct_::StructArrayExt as _;
    use vortex::array::dtype::DType;
    use vortex::mask::Mask;

    let len = arr.len();
    if matches!(arr.dtype(), DType::Struct(..)) {
        let Ok(st) = arr.clone().execute::<StructArray>(exec) else {
            return vec![ZoneSum::Empty; len];
        };
        let Ok(mask) = st.validity().and_then(|v| v.execute_mask(len, exec)) else {
            return vec![ZoneSum::Empty; len];
        };
        let all_valid = matches!(mask, Mask::AllTrue(_));
        let nfields = st.names().len();
        let vals = if nfields > 0 {
            extract_i128_column(st.unmasked_field(0), exec)
        } else {
            vec![None; len]
        };
        let overflows = if nfields > 1 {
            extract_bool_column(st.unmasked_field(1), exec)
        } else {
            vec![false; len]
        };
        let empties = if nfields > 2 {
            extract_bool_column(st.unmasked_field(2), exec)
        } else {
            vec![false; len]
        };
        return (0..len)
            .map(|z| {
                if !all_valid && !mask.value(z) {
                    ZoneSum::Null
                } else if overflows.get(z).copied().unwrap_or(false) {
                    ZoneSum::Overflow
                } else if empties.get(z).copied().unwrap_or(false) {
                    ZoneSum::Empty
                } else if let Some(v) = vals.get(z).copied().flatten() {
                    ZoneSum::Value(v)
                } else {
                    ZoneSum::Empty
                }
            })
            .collect();
    }

    let Ok(mask) = arr.validity().and_then(|v| v.execute_mask(len, exec)) else {
        return vec![ZoneSum::Empty; len];
    };
    let all_valid = matches!(mask, Mask::AllTrue(_));
    let vals = extract_i128_column(arr, exec);
    (0..len)
        .map(|z| {
            if !all_valid && !mask.value(z) {
                ZoneSum::Null
            } else if let Some(v) = vals.get(z).copied().flatten() {
                ZoneSum::Value(v)
            } else {
                ZoneSum::Empty
            }
        })
        .collect()
}

/// Builds an empty fallback granule vector for a column lacking zoned stats.
fn fallback_unstats_granules(
    row_count: u64,
    dict_code_range: Option<(u32, u32)>,
) -> Vec<GranuleStats> {
    if row_count == 0 {
        return Vec::new();
    }
    vec![GranuleStats {
        row_range: (0, row_count),
        min: None,
        max: None,
        non_null: None,
        null_count: None,
        nan_count: None,
        sum_i128: None,
        sum_overflow: false,
        dict_code_range,
        exact: false,
    }]
}

/// Decoded per-zone auxiliary columns extracted from a `Zoned` stats struct.
struct ExtractedZonedStats {
    /// Minimum bound per zone.
    mins: Option<Vec<Option<StatScalar>>>,
    /// Maximum bound per zone.
    maxs: Option<Vec<Option<StatScalar>>>,
    /// Truncated-min markers per zone.
    min_truncs: Option<Vec<bool>>,
    /// Truncated-max markers per zone.
    max_truncs: Option<Vec<bool>>,
    /// Null counts per zone.
    nulls: Option<Vec<Option<u64>>>,
    /// NaN counts per zone.
    nans: Option<Vec<Option<u64>>>,
    /// Integer sums per zone.
    sums: Option<Vec<ZoneSum>>,
}

impl ExtractedZonedStats {
    /// Canonicalizes every recognized auxiliary column in `stats` once.
    fn from_struct(
        stats: &vortex::array::arrays::StructArray,
        exec: &mut vortex::array::ExecutionCtx,
    ) -> Self {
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
        let min_trunc_idx = find_col(&["min_is_truncated"]);
        let max_trunc_idx = find_col(&["max_is_truncated"]);
        let null_idx = find_col(&["null_count", "vortex.null_count"]);
        let nan_idx = find_col(&["nan_count", "vortex.nan_count"]);
        let sum_col = find_col(&["vortex.sum_i128"]).or_else(|| find_col(&["vortex.sum_v2"]));

        Self {
            mins: min_idx.map(|i| extract_stat_scalar_column(stats.unmasked_field(i), exec)),
            maxs: max_idx.map(|i| extract_stat_scalar_column(stats.unmasked_field(i), exec)),
            min_truncs: min_trunc_idx.map(|i| extract_bool_column(stats.unmasked_field(i), exec)),
            max_truncs: max_trunc_idx.map(|i| extract_bool_column(stats.unmasked_field(i), exec)),
            nulls: null_idx.map(|i| extract_u64_column(stats.unmasked_field(i), exec)),
            nans: nan_idx.map(|i| extract_u64_column(stats.unmasked_field(i), exec)),
            sums: sum_col.map(|i| extract_sum_column(stats.unmasked_field(i), exec)),
        }
    }

    /// Assembles per-zone [`GranuleStats`] entries aligned with `dict_ranges`.
    fn into_granules(
        self,
        nzones: usize,
        zone_len: usize,
        row_count: u64,
        is_float_col: bool,
        dict_ranges: &[Option<(u32, u32)>],
    ) -> Vec<GranuleStats> {
        let mut granules = Vec::with_capacity(nzones);
        let mut mins_iter = self.mins.map(IntoIterator::into_iter);
        let mut maxs_iter = self.maxs.map(IntoIterator::into_iter);
        for z in 0..nzones {
            let start = (z as u64).saturating_mul(zone_len as u64);
            let end = start.saturating_add(zone_len as u64).min(row_count);
            let zone_rows = end.saturating_sub(start);

            let mut exact = true;
            let min = mins_iter.as_mut().and_then(Iterator::next).flatten();
            let max = maxs_iter.as_mut().and_then(Iterator::next).flatten();
            if self
                .min_truncs
                .as_ref()
                .and_then(|v| v.get(z).copied())
                .unwrap_or(false)
                || self
                    .max_truncs
                    .as_ref()
                    .and_then(|v| v.get(z).copied())
                    .unwrap_or(false)
            {
                exact = false;
            }
            let null_count = self
                .nulls
                .as_ref()
                .and_then(|v| v.get(z).copied().flatten());
            if null_count.is_none() {
                exact = false;
            }
            let mut nan_count = self.nans.as_ref().and_then(|v| v.get(z).copied().flatten());
            if nan_count.is_none() {
                if is_float_col {
                    exact = false;
                } else {
                    nan_count = Some(0);
                }
            }

            let mut sum_i128 = None;
            let mut sum_overflow = false;
            if let Some(zone_sum) = self.sums.as_ref().and_then(|v| v.get(z).copied()) {
                match zone_sum {
                    ZoneSum::Value(v) => sum_i128 = Some(v),
                    ZoneSum::Overflow => {
                        sum_overflow = true;
                        exact = false;
                    }
                    ZoneSum::Null => {
                        if zone_rows > null_count.unwrap_or(0) {
                            sum_overflow = true;
                            exact = false;
                        }
                    }
                    ZoneSum::Empty => {}
                }
            }

            let dict_code_range = dict_ranges.get(z).copied().flatten();
            let non_null = null_count
                .map(|nc| u32::try_from(zone_rows.saturating_sub(nc)).unwrap_or(u32::MAX));
            granules.push(GranuleStats {
                row_range: (start, end),
                min,
                max,
                non_null,
                null_count: null_count.map(|nc| u32::try_from(nc).unwrap_or(u32::MAX)),
                nan_count: nan_count.map(|nc| u32::try_from(nc).unwrap_or(u32::MAX)),
                sum_i128,
                sum_overflow,
                dict_code_range,
                exact,
            });
        }
        granules
    }
}

/// Fetches zoned auxiliary statistics and dictionary code ranges for one
/// column layout, returning `(granule_rows, granules)`.
async fn build_column_granules(
    file: &VortexFile,
    col_layout: Option<vortex::layout::LayoutRef>,
    row_count: u64,
    session: &VortexSession,
) -> (Option<u32>, Vec<GranuleStats>) {
    use vortex::array::VortexSessionExecute as _;
    use vortex::layout::layouts::zoned::Zoned;

    let Some(col_layout) = col_layout else {
        return (None, fallback_unstats_granules(row_count, None));
    };
    let is_float_col = matches!(
        col_layout.dtype(),
        vortex::array::dtype::DType::Primitive(
            vortex::array::dtype::PType::F16
                | vortex::array::dtype::PType::F32
                | vortex::array::dtype::PType::F64,
            _
        )
    );
    // Locate the top-level `Zoned` layout for this column, unwrapping any
    // stack of transparent single-data-child wrappers (`WyrdNdv`,
    // `WyrdBloom`, `WyrdAutoBloom`).
    let mut cur = col_layout.clone();
    let zoned_layout = loop {
        if cur.is::<Zoned>() {
            break Some(cur);
        }
        let next = (0..cur.nslots())
            .filter_map(|s| cur.slot(s).ok().flatten())
            .find(|c| c.row_count() == cur.row_count());
        let Some(child) = next else {
            break None;
        };
        if child.is::<vortex::layout::layouts::dict::Dict>()
            || child.is::<vortex::layout::layouts::dict::IndexedDict>()
        {
            break None;
        }
        cur = child;
    };
    let Some(zoned_layout) = zoned_layout else {
        let dict_range = if row_count > 0 {
            let dict_ranges = map_dict_code_ranges_by_parent_rows(
                file,
                &col_layout,
                usize::try_from(row_count).unwrap_or(8_192),
                1,
                session,
            )
            .await;
            dict_ranges.first().copied().flatten()
        } else {
            None
        };
        return (None, fallback_unstats_granules(row_count, dict_range));
    };
    let Some((zone_len, stats)) = read_zoned_stats_struct(file, &zoned_layout, session).await
    else {
        return (None, fallback_unstats_granules(row_count, None));
    };
    let granule_rows = Some(u32::try_from(zone_len).unwrap_or(8_192));
    let nzones = stats.len();
    let dict_ranges =
        map_dict_code_ranges_by_parent_rows(file, &zoned_layout, zone_len, nzones, session).await;
    let mut exec = session.create_execution_ctx();
    let extracted = ExtractedZonedStats::from_struct(&stats, &mut exec);
    let granules = extracted.into_granules(nzones, zone_len, row_count, is_float_col, &dict_ranges);
    (granule_rows, granules)
}

/// Builds a [`PreparedFileIndex`] from an opened [`VortexFile`], populating
/// both footer totals and real per-granule (`8,192`-parent-row) auxiliary
/// statistics (including partial final granules, `null_count`, `nan_count`,
/// `sum_i128`/`sum_overflow`, parent-row-mapped `dict_code_range`, unknown/inexact
/// markers, and stable Iceberg field IDs).
///
/// Fetches per-column zoned statistics with bounded concurrency
/// ([`PREPARED_INDEX_COLUMN_CONCURRENCY`]) and canonicalizes each stats column
/// once per column to avoid per-zone scalar dispatch overhead.
pub(crate) async fn build_prepared_file_index_from_file(
    file: &VortexFile,
    sealed_schema: Option<&arrow::datatypes::Schema>,
    session: &VortexSession,
) -> PreparedFileIndex {
    let mut index = build_prepared_file_index_with_schema(file.footer(), sealed_schema);
    let row_count = file.row_count();
    let root_layout = file.footer().layout();
    let col_count = index.columns.len();

    if col_count == 0 {
        return index;
    }
    let root_col_layout = |col_idx: usize| -> Option<vortex::layout::LayoutRef> {
        if root_layout.is::<vortex::layout::layouts::struct_::Struct>() {
            root_layout.slot(col_idx + 1).ok().flatten()
        } else {
            (0..root_layout.nslots())
                .filter_map(|s| root_layout.slot(s).ok().flatten())
                .nth(col_idx)
        }
    };
    if col_count == 1 {
        let col_layout = root_col_layout(0);
        let (granule_rows, granules) =
            build_column_granules(file, col_layout, row_count, session).await;
        if let Some(gr) = granule_rows {
            index.granule_rows = gr;
        }
        index.columns[0].granules = granules;
        return index;
    }

    let mut col_results: Vec<(usize, Option<u32>, Vec<GranuleStats>)> =
        futures_util::stream::iter(0..col_count)
            .map(|col_idx| {
                let col_layout = root_col_layout(col_idx);
                async move {
                    let (granule_rows, granules) =
                        build_column_granules(file, col_layout, row_count, session).await;
                    (col_idx, granule_rows, granules)
                }
            })
            .buffer_unordered(PREPARED_INDEX_COLUMN_CONCURRENCY)
            .collect()
            .await;

    col_results.sort_unstable_by_key(|(col_idx, _, _)| *col_idx);
    for (col_idx, granule_rows, granules) in col_results {
        if let Some(gr) = granule_rows {
            index.granule_rows = gr;
        }
        index.columns[col_idx].granules = granules;
    }

    index
}
