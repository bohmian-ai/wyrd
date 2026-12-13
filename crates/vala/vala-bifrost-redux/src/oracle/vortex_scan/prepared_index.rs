/// Extracts a [`StatScalar`] bound from a Vortex [`vortex::array::scalar::Scalar`].
fn stat_scalar_from_vortex(scalar: &vortex::array::scalar::Scalar) -> Option<StatScalar> {
    if scalar.is_null() {
        return None;
    }
    if let Some(prim) = scalar.as_primitive_opt() {
        use vortex::dtype::PType;
        return match prim.ptype() {
            PType::I8 | PType::I16 | PType::I32 | PType::I64 => {
                prim.as_::<i64>().map(StatScalar::I64)
            }
            PType::U8 | PType::U16 | PType::U32 | PType::U64 => {
                prim.as_::<u64>().map(StatScalar::U64)
            }
            PType::F16 | PType::F32 | PType::F64 => prim.as_::<f64>().map(StatScalar::F64),
        };
    }
    if let Some(b) = scalar.as_bool_opt().and_then(|b| b.value()) {
        return Some(StatScalar::Bool(b));
    }
    if let Some(s) = scalar.as_utf8_opt().and_then(|u| u.value()) {
        return Some(StatScalar::Bytes(s.as_bytes().to_vec()));
    }
    if let Some(b) = scalar.as_binary_opt().and_then(|b| b.value()) {
        return Some(StatScalar::Bytes(b.to_vec()));
    }
    None
}

/// Extracts an exact signed 128-bit integer sum from a Vortex scalar
/// (supporting `i64`/`u64` primitives, `Decimal` `i128` values, and 16-byte
/// little-endian binary payloads).
fn extract_i128_from_scalar(scalar: &vortex::array::scalar::Scalar) -> Option<i128> {
    if scalar.is_null() {
        return None;
    }
    if let Some(prim) = scalar.as_primitive_opt() {
        if let Some(v) = prim.typed_value::<i64>() {
            return Some(i128::from(v));
        }
        if let Some(v) = prim.typed_value::<u64>() {
            return Some(i128::from(v));
        }
        if let Some(v) = prim.as_::<i64>() {
            return Some(i128::from(v));
        }
        if let Some(v) = prim.as_::<u64>() {
            return Some(i128::from(v));
        }
    }
    if let Some(dec) = scalar.as_decimal_opt()
        && let Some(val) = dec.decimal_value()
    {
        return match val {
            vortex::array::scalar::DecimalValue::I8(v) => Some(i128::from(v)),
            vortex::array::scalar::DecimalValue::I16(v) => Some(i128::from(v)),
            vortex::array::scalar::DecimalValue::I32(v) => Some(i128::from(v)),
            vortex::array::scalar::DecimalValue::I64(v) => Some(i128::from(v)),
            vortex::array::scalar::DecimalValue::I128(v) => Some(v),
            vortex::array::scalar::DecimalValue::I256(_) => None,
        };
    }
    if let Some(bin) = scalar.as_binary_opt().and_then(|b| b.value())
        && bin.len() == 16
        && let Ok(arr) = <[u8; 16]>::try_from(bin.as_slice())
    {
        return Some(i128::from_le_bytes(arr));
    }
    None
}

/// Builds file-level [`PreparedFileIndex`] entries using optional Iceberg
/// `PARQUET:field_id` metadata from `sealed_schema` for stable `col_id` mapping.
fn build_prepared_file_index_with_schema(
    footer: &vortex::file::Footer,
    sealed_schema: Option<&arrow::datatypes::Schema>,
) -> PreparedFileIndex {
    let row_count = footer.row_count();
    let mut columns = Vec::new();
    let resolve_col_id = |idx: usize| -> u32 {
        sealed_schema
            .and_then(|schema| schema.fields().get(idx))
            .and_then(|field| {
                field
                    .metadata()
                    .get(crate::tables::fields::PARQUET_FIELD_ID)
            })
            .and_then(|raw| raw.parse::<u32>().ok())
            .unwrap_or_else(|| u32::try_from(idx).unwrap_or(u32::MAX))
    };
    let field_is_float =
        |idx: usize, dtype_fallback: Option<&vortex::array::dtype::DType>| -> bool {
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
        };
    if let Some(file_stats) = footer.statistics() {
        let struct_dtypes = match footer.dtype() {
            vortex::array::dtype::DType::Struct(st, _) => Some(st),
            _ => None,
        };
        columns.reserve(file_stats.aggregates().len());
        for (idx, agg_stats) in file_stats.aggregates().iter().enumerate() {
            let mut min = None;
            let mut max = None;
            let mut null_count: Option<u64> = None;
            let mut nan_count: Option<u64> = None;
            let mut sum_i128 = None;
            let mut sum_overflow = false;
            let mut exact = true;
            let mut sum_priority = 0_u8;

            // Extracts `(truncated, unknown)` flags from a `BoundedMinV2` /
            // `BoundedMaxV2` aggregate partial struct when present, since
            // Vortex wraps the evaluated aggregate scalar in `Precision::Exact`
            // while keeping truncation metadata on `stat.partial()`.
            let partial_truncation_flags =
                |stat: &vortex::layout::layouts::file_stats::AggregateStat| -> (bool, bool) {
                    let Some(partial) = stat.partial() else {
                        return (false, false);
                    };
                    if partial.is_null() {
                        return (false, false);
                    }
                    let Some(st) = partial.as_struct_opt().filter(|s| !s.is_null()) else {
                        return (false, false);
                    };
                    let truncated = st
                        .field("truncated")
                        .and_then(|f| f.as_bool_opt().and_then(|b| b.value()))
                        .unwrap_or(false);
                    let unknown = st
                        .field("unknown")
                        .and_then(|f| f.as_bool_opt().and_then(|b| b.value()))
                        .unwrap_or(false);
                    (truncated, unknown)
                };

            for stat in agg_stats.iter() {
                let id = stat.aggregate_fn().id();
                match id.as_ref() {
                    "vortex.min" | "vortex.bounded_min" | "vortex.bounded_min_v2" => {
                        let (truncated, unknown) = partial_truncation_flags(stat);
                        if unknown {
                            exact = false;
                            continue;
                        }
                        if truncated {
                            exact = false;
                        }
                        match stat.value() {
                            vortex::array::stats::Precision::Exact(s) => {
                                if min.is_none() {
                                    min = stat_scalar_from_vortex(s);
                                }
                            }
                            vortex::array::stats::Precision::Inexact(s) => {
                                if min.is_none() {
                                    min = stat_scalar_from_vortex(s);
                                    exact = false;
                                }
                            }
                            vortex::array::stats::Precision::Absent => {}
                        }
                    }
                    "vortex.max" | "vortex.bounded_max" | "vortex.bounded_max_v2" => {
                        let (truncated, unknown) = partial_truncation_flags(stat);
                        if unknown {
                            exact = false;
                            continue;
                        }
                        if truncated {
                            exact = false;
                        }
                        match stat.value() {
                            vortex::array::stats::Precision::Exact(s) => {
                                if max.is_none() {
                                    max = stat_scalar_from_vortex(s);
                                }
                            }
                            vortex::array::stats::Precision::Inexact(s) => {
                                if max.is_none() {
                                    max = stat_scalar_from_vortex(s);
                                    exact = false;
                                }
                            }
                            vortex::array::stats::Precision::Absent => {}
                        }
                    }
                    "vortex.null_count" => match stat.value() {
                        vortex::array::stats::Precision::Exact(s) => {
                            if let Some(nc) = s.as_primitive_opt().and_then(|p| p.as_::<u64>()) {
                                null_count = Some(nc);
                            }
                        }
                        vortex::array::stats::Precision::Inexact(s) => {
                            exact = false;
                            if null_count.is_none()
                                && let Some(nc) = s.as_primitive_opt().and_then(|p| p.as_::<u64>())
                            {
                                null_count = Some(nc);
                            }
                        }
                        vortex::array::stats::Precision::Absent => {}
                    },
                    "vortex.nan_count" => match stat.value() {
                        vortex::array::stats::Precision::Exact(s) => {
                            if let Some(nc) = s.as_primitive_opt().and_then(|p| p.as_::<u64>()) {
                                nan_count = Some(nc);
                            }
                        }
                        vortex::array::stats::Precision::Inexact(s) => {
                            exact = false;
                            if nan_count.is_none()
                                && let Some(nc) = s.as_primitive_opt().and_then(|p| p.as_::<u64>())
                            {
                                nan_count = Some(nc);
                            }
                        }
                        vortex::array::stats::Precision::Absent => {}
                    },
                    "vortex.sum_i128" | "vortex.sum_v2" | "vortex.sum" => {
                        let priority = match id.as_ref() {
                            "vortex.sum_i128" => 3,
                            "vortex.sum_v2" => 2,
                            _ => 1,
                        };
                        if priority < sum_priority {
                            continue;
                        }
                        if let Some(partial) = stat.partial()
                            && !partial.is_null()
                            && let Some(struct_scalar) =
                                partial.as_struct_opt().filter(|s| !s.is_null())
                        {
                            let overflow_flag = struct_scalar
                                .field_by_idx(1)
                                .and_then(|f| f.as_bool_opt().and_then(|b| b.value()))
                                .unwrap_or(false);
                            let is_empty = struct_scalar
                                .field_by_idx(2)
                                .and_then(|f| f.as_bool_opt().and_then(|b| b.value()))
                                .unwrap_or(false);
                            if overflow_flag {
                                sum_priority = priority;
                                sum_overflow = true;
                                sum_i128 = None;
                                exact = false;
                                continue;
                            }
                            if is_empty {
                                sum_priority = priority;
                                sum_overflow = false;
                                sum_i128 = None;
                                continue;
                            }
                            if let Some(sum_field) = struct_scalar.field_by_idx(0)
                                && let Some(v) = extract_i128_from_scalar(&sum_field)
                            {
                                sum_priority = priority;
                                sum_overflow = false;
                                sum_i128 = Some(v);
                                continue;
                            }
                        }
                        if let vortex::array::stats::Precision::Exact(s) = stat.value() {
                            if let Some(v) = extract_i128_from_scalar(s) {
                                sum_priority = priority;
                                sum_overflow = false;
                                sum_i128 = Some(v);
                            } else if s.is_null() && row_count > null_count.unwrap_or(0) {
                                sum_priority = priority;
                                sum_overflow = true;
                                sum_i128 = None;
                                exact = false;
                            }
                        }
                    }
                    _ => {}
                }
            }

            let dtype_fb = struct_dtypes.and_then(|st| st.field_by_index(idx));
            if null_count.is_none()
                || (nan_count.is_none() && field_is_float(idx, dtype_fb.as_ref()))
            {
                exact = false;
            }
            if !field_is_float(idx, dtype_fb.as_ref()) && nan_count.is_none() {
                nan_count = Some(0);
            }
            let non_null = null_count
                .map(|nc| u32::try_from(row_count.saturating_sub(nc)).unwrap_or(u32::MAX));
            columns.push(PreparedColumnStats {
                col_id: resolve_col_id(idx),
                file_stats: GranuleStats {
                    row_range: (0, row_count),
                    min,
                    max,
                    non_null,
                    null_count: null_count.map(|nc| u32::try_from(nc).unwrap_or(u32::MAX)),
                    nan_count: nan_count.map(|nc| u32::try_from(nc).unwrap_or(u32::MAX)),
                    sum_i128,
                    sum_overflow,
                    dict_code_range: None,
                    exact,
                },
                granules: Vec::new(),
            });
        }
    } else {
        let col_count = match footer.dtype() {
            vortex::array::dtype::DType::Struct(st, _) => st.nfields(),
            _ => 1,
        };
        columns.reserve(col_count);
        for idx in 0..col_count {
            columns.push(PreparedColumnStats {
                col_id: resolve_col_id(idx),
                file_stats: GranuleStats {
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
                },
                granules: Vec::new(),
            });
        }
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
    let children = zoned_layout.children().ok()?;
    let stats_layout = children.get(1)?;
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
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::arrays::struct_::StructArrayExt as _;
    use vortex::layout::LayoutReaderContext;
    use vortex::layout::layouts::chunked::Chunked;
    use vortex::layout::layouts::dict::Dict;
    use vortex::layout::layouts::zoned::Zoned;
    use vortex::mask::Mask;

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
        let len = layout.row_count();
        if len == 0 {
            return;
        }
        if layout.is::<Dict>() {
            if let Ok(children) = layout.children()
                && let Some(codes) = children.get(1)
            {
                out.push(DictSliceSpan {
                    row_start: row_cursor,
                    row_end: row_cursor.saturating_add(len),
                    codes_layout: codes.clone(),
                });
            }
            return;
        }
        if layout.is::<Chunked>() {
            if let Ok(children) = layout.children() {
                let mut cur = row_cursor;
                for child in children {
                    let child_len = child.row_count();
                    collect_dict_slices(&child, cur, out);
                    cur = cur.saturating_add(child_len);
                }
            }
            return;
        }
        if layout.is::<Zoned>() {
            if let Ok(children) = layout.children()
                && let Some(data_child) = children.first()
            {
                collect_dict_slices(data_child, row_cursor, out);
            }
            return;
        }
        if let Ok(children) = layout.children() {
            for child in children {
                if child.row_count() == len {
                    collect_dict_slices(&child, row_cursor, out);
                    break;
                }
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

    let mut states = vec![GranuleDictRangeState::Empty; nzones];
    if zone_len == 0 || nzones == 0 {
        return vec![None; nzones];
    }
    let total_rows = col_layout.row_count();
    let mut slices = Vec::new();
    collect_dict_slices(col_layout, 0, &mut slices);
    if slices.is_empty() {
        return vec![None; nzones];
    }
    let zone_len_u64 = zone_len as u64;
    let granule_bounds = |g: usize| -> (u64, u64) {
        let g_start = (g as u64).saturating_mul(zone_len_u64);
        let g_end = g_start.saturating_add(zone_len_u64).min(total_rows);
        (g_start, g_end)
    };
    let mut exec = session.create_execution_ctx();

    for slice in slices {
        if slice.row_end <= slice.row_start {
            continue;
        }
        let first_g = usize::try_from(slice.row_start / zone_len_u64).unwrap_or(nzones);
        let last_g = usize::try_from((slice.row_end - 1) / zone_len_u64)
            .unwrap_or(nzones)
            .min(nzones.saturating_sub(1));

        // Any parent granule only partially covered by this dictionary slice
        // (e.g. a mid-granule byte-cap rollover) cannot safely carry a single
        // dictionary's code range.
        let mut any_full_granule = false;
        for (g, state) in states
            .iter_mut()
            .enumerate()
            .take(last_g.saturating_add(1))
            .skip(first_g)
        {
            let (g_start, g_end) = granule_bounds(g);
            if slice.row_start > g_start || slice.row_end < g_end {
                *state = GranuleDictRangeState::Unavailable;
            } else {
                any_full_granule = true;
            }
        }
        if !any_full_granule {
            continue;
        }

        if slice.codes_layout.is::<Zoned>()
            && let Some((code_zone_len, stats)) =
                read_zoned_stats_struct(file, &slice.codes_layout, session).await
            && code_zone_len > 0
        {
            let fields = stats.names();
            let min_col = fields
                .iter()
                .position(|n| n.as_ref() == "min" || n.as_ref().starts_with("vortex.min"));
            let max_col = fields
                .iter()
                .position(|n| n.as_ref() == "max" || n.as_ref().starts_with("vortex.max"));
            if let (Some(min_idx), Some(max_idx)) = (min_col, max_col) {
                let min_vals = extract_u32_column(stats.unmasked_field(min_idx), &mut exec);
                let max_vals = extract_u32_column(stats.unmasked_field(max_idx), &mut exec);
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
                    let c_first_g = usize::try_from(c_start / zone_len_u64).unwrap_or(nzones);
                    let c_last_g = usize::try_from((c_end - 1) / zone_len_u64)
                        .unwrap_or(nzones)
                        .min(nzones.saturating_sub(1));
                    let bounds_opt = min_vals
                        .get(z)
                        .copied()
                        .flatten()
                        .zip(max_vals.get(z).copied().flatten());
                    for (g, state) in states
                        .iter_mut()
                        .enumerate()
                        .take(c_last_g.saturating_add(1))
                        .skip(c_first_g)
                    {
                        let (g_start, g_end) = granule_bounds(g);
                        if c_start == g_start
                            && c_end == g_end
                            && let Some((min_c, max_c)) = bounds_opt
                        {
                            *state = match *state {
                                GranuleDictRangeState::Empty => {
                                    GranuleDictRangeState::Exact(min_c, max_c)
                                }
                                GranuleDictRangeState::Exact(_, _)
                                | GranuleDictRangeState::Unavailable => {
                                    GranuleDictRangeState::Unavailable
                                }
                            };
                        } else {
                            *state = GranuleDictRangeState::Unavailable;
                        }
                    }
                }
                continue;
            }
        }

        // Fallback when `codes_layout` is a direct un-zoned `Flat` codes slice
        // (a small `<= zone_len` tail dictionary slice): evaluate codes directly
        // strictly for parent granules completely covered by this single slice.
        // Large un-zoned `codes_layout`s (e.g. multi-million-row `Chunked(Flat)`)
        // must never be decoded during index preparation; leave them `Unavailable`.
        let codes_len = usize::try_from(slice.codes_layout.row_count()).unwrap_or(0);
        if codes_len == 0 {
            continue;
        }
        if codes_len > zone_len {
            for state in states
                .iter_mut()
                .take(last_g.saturating_add(1))
                .skip(first_g)
            {
                *state = GranuleDictRangeState::Unavailable;
            }
            continue;
        }
        let Ok(reader) = slice.codes_layout.new_reader(
            Arc::from("prepared_dict_codes"),
            file.segment_source(),
            session,
            &LayoutReaderContext::default(),
        ) else {
            continue;
        };
        let Ok(expr) = vortex::expr::root().bind(slice.codes_layout.dtype()) else {
            continue;
        };
        let Ok(eval_fut) = reader.projection_evaluation(
            &(0..codes_len as u64),
            &expr,
            vortex::array::MaskFuture::ready(Mask::new_true(codes_len)),
        ) else {
            continue;
        };
        let Ok(codes_arr) = eval_fut.await else {
            continue;
        };
        let Ok(prim) = codes_arr.execute::<PrimitiveArray>(&mut exec) else {
            continue;
        };
        let Ok(mask) = prim
            .validity()
            .and_then(|v| v.execute_mask(prim.len(), &mut exec))
        else {
            continue;
        };
        let all_valid = matches!(mask, Mask::AllTrue(_));
        for (g, state) in states
            .iter_mut()
            .enumerate()
            .take(last_g.saturating_add(1))
            .skip(first_g)
        {
            if matches!(*state, GranuleDictRangeState::Unavailable) {
                continue;
            }
            let (g_start, g_end) = granule_bounds(g);
            if slice.row_start > g_start || slice.row_end < g_end {
                *state = GranuleDictRangeState::Unavailable;
                continue;
            }
            let local_start = usize::try_from(g_start - slice.row_start).unwrap_or(0);
            let local_end = usize::try_from(g_end - slice.row_start).unwrap_or(prim.len());
            let mut min_c = u32::MAX;
            let mut max_c = u32::MIN;
            let mut any = false;
            for i in local_start..local_end.min(prim.len()) {
                if !all_valid && !mask.value(i) {
                    continue;
                }
                let code_opt = match prim.ptype() {
                    vortex::array::dtype::PType::U32 => prim.as_slice::<u32>().get(i).copied(),
                    vortex::array::dtype::PType::U16 => {
                        prim.as_slice::<u16>().get(i).map(|&v| u32::from(v))
                    }
                    vortex::array::dtype::PType::U8 => {
                        prim.as_slice::<u8>().get(i).map(|&v| u32::from(v))
                    }
                    vortex::array::dtype::PType::U64 => prim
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
            if any {
                *state = match *state {
                    GranuleDictRangeState::Empty => GranuleDictRangeState::Exact(min_c, max_c),
                    GranuleDictRangeState::Exact(_, _) | GranuleDictRangeState::Unavailable => {
                        GranuleDictRangeState::Unavailable
                    }
                };
            }
        }
    }
    states
        .into_iter()
        .map(|s| match s {
            GranuleDictRangeState::Exact(lo, hi) => Some((lo, hi)),
            GranuleDictRangeState::Empty | GranuleDictRangeState::Unavailable => None,
        })
        .collect()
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
    let mut out = Vec::with_capacity(len);
    match prim.ptype() {
        PType::U32 => {
            for (i, &v) in prim.as_slice::<u32>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(v));
            }
        }
        PType::U16 => {
            for (i, &v) in prim.as_slice::<u16>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(u32::from(v)));
            }
        }
        PType::U8 => {
            for (i, &v) in prim.as_slice::<u8>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(u32::from(v)));
            }
        }
        PType::U64 => {
            for (i, &v) in prim.as_slice::<u64>().iter().enumerate() {
                out.push(if all_valid || mask.value(i) {
                    u32::try_from(v).ok()
                } else {
                    None
                });
            }
        }
        PType::I8 => {
            for (i, &v) in prim.as_slice::<i8>().iter().enumerate() {
                out.push(if all_valid || mask.value(i) {
                    u32::try_from(v).ok()
                } else {
                    None
                });
            }
        }
        PType::I16 => {
            for (i, &v) in prim.as_slice::<i16>().iter().enumerate() {
                out.push(if all_valid || mask.value(i) {
                    u32::try_from(v).ok()
                } else {
                    None
                });
            }
        }
        PType::I32 => {
            for (i, &v) in prim.as_slice::<i32>().iter().enumerate() {
                out.push(if all_valid || mask.value(i) {
                    u32::try_from(v).ok()
                } else {
                    None
                });
            }
        }
        PType::I64 => {
            for (i, &v) in prim.as_slice::<i64>().iter().enumerate() {
                out.push(if all_valid || mask.value(i) {
                    u32::try_from(v).ok()
                } else {
                    None
                });
            }
        }
        _ => out.resize(len, None),
    }
    out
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
    let mut out = Vec::with_capacity(len);
    match prim.ptype() {
        PType::U64 => {
            for (i, &v) in prim.as_slice::<u64>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(v));
            }
        }
        PType::U32 => {
            for (i, &v) in prim.as_slice::<u32>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(u64::from(v)));
            }
        }
        PType::U16 => {
            for (i, &v) in prim.as_slice::<u16>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(u64::from(v)));
            }
        }
        PType::U8 => {
            for (i, &v) in prim.as_slice::<u8>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(u64::from(v)));
            }
        }
        PType::I8 => {
            for (i, &v) in prim.as_slice::<i8>().iter().enumerate() {
                out.push(if all_valid || mask.value(i) {
                    u64::try_from(v).ok()
                } else {
                    None
                });
            }
        }
        PType::I16 => {
            for (i, &v) in prim.as_slice::<i16>().iter().enumerate() {
                out.push(if all_valid || mask.value(i) {
                    u64::try_from(v).ok()
                } else {
                    None
                });
            }
        }
        PType::I32 => {
            for (i, &v) in prim.as_slice::<i32>().iter().enumerate() {
                out.push(if all_valid || mask.value(i) {
                    u64::try_from(v).ok()
                } else {
                    None
                });
            }
        }
        PType::I64 => {
            for (i, &v) in prim.as_slice::<i64>().iter().enumerate() {
                out.push(if all_valid || mask.value(i) {
                    u64::try_from(v).ok()
                } else {
                    None
                });
            }
        }
        _ => out.resize(len, None),
    }
    out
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

/// Canonicalizes a Vortex `min`/`max` stats column into
/// `Vec<Option<StatScalar>>` in a single vector execution pass, preserving
/// exact [`stat_scalar_from_vortex`] type mapping.
fn extract_stat_scalar_column(
    arr: &vortex::array::ArrayRef,
    exec: &mut vortex::array::ExecutionCtx,
) -> Vec<Option<StatScalar>> {
    use vortex::array::arrays::bool::BoolArrayExt as _;
    use vortex::array::arrays::{BoolArray, PrimitiveArray, VarBinViewArray};
    use vortex::array::dtype::{DType, PType};
    use vortex::mask::Mask;

    let len = arr.len();
    match arr.dtype() {
        DType::Primitive(_, _) => {
            let Ok(prim) = arr.clone().execute::<PrimitiveArray>(exec) else {
                return vec![None; len];
            };
            let Ok(mask) = prim.validity().and_then(|v| v.execute_mask(len, exec)) else {
                return vec![None; len];
            };
            let all_valid = matches!(mask, Mask::AllTrue(_));
            let mut out = Vec::with_capacity(len);
            match prim.ptype() {
                PType::I8 => {
                    for (i, &v) in prim.as_slice::<i8>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::I64(i64::from(v))),
                        );
                    }
                }
                PType::I16 => {
                    for (i, &v) in prim.as_slice::<i16>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::I64(i64::from(v))),
                        );
                    }
                }
                PType::I32 => {
                    for (i, &v) in prim.as_slice::<i32>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::I64(i64::from(v))),
                        );
                    }
                }
                PType::I64 => {
                    for (i, &v) in prim.as_slice::<i64>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(StatScalar::I64(v)));
                    }
                }
                PType::U8 => {
                    for (i, &v) in prim.as_slice::<u8>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::I64(i64::from(v))),
                        );
                    }
                }
                PType::U16 => {
                    for (i, &v) in prim.as_slice::<u16>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::I64(i64::from(v))),
                        );
                    }
                }
                PType::U32 => {
                    for (i, &v) in prim.as_slice::<u32>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::I64(i64::from(v))),
                        );
                    }
                }
                PType::U64 => {
                    for (i, &v) in prim.as_slice::<u64>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then(|| {
                                i64::try_from(v).map_or(StatScalar::U64(v), StatScalar::I64)
                            }),
                        );
                    }
                }
                PType::F16 => {
                    for (i, &v) in prim
                        .as_slice::<vortex::array::dtype::half::f16>()
                        .iter()
                        .enumerate()
                    {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::F64(f64::from(v))),
                        );
                    }
                }
                PType::F32 => {
                    for (i, &v) in prim.as_slice::<f32>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::F64(f64::from(v))),
                        );
                    }
                }
                PType::F64 => {
                    for (i, &v) in prim.as_slice::<f64>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(StatScalar::F64(v)));
                    }
                }
            }
            out
        }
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

/// Canonicalizes a Vortex integer/decimal/16-byte-binary sum value column into
/// `Vec<Option<i128>>` in a single vector execution pass.
fn extract_i128_column(
    arr: &vortex::array::ArrayRef,
    exec: &mut vortex::array::ExecutionCtx,
) -> Vec<Option<i128>> {
    use vortex::array::arrays::{DecimalArray, PrimitiveArray, VarBinViewArray};
    use vortex::array::dtype::{DType, DecimalType, PType};
    use vortex::mask::Mask;

    let len = arr.len();
    match arr.dtype() {
        DType::Primitive(_, _) => {
            let Ok(prim) = arr.clone().execute::<PrimitiveArray>(exec) else {
                return vec![None; len];
            };
            let Ok(mask) = prim.validity().and_then(|v| v.execute_mask(len, exec)) else {
                return vec![None; len];
            };
            let all_valid = matches!(mask, Mask::AllTrue(_));
            let mut out = Vec::with_capacity(len);
            match prim.ptype() {
                PType::I8 => {
                    for (i, &v) in prim.as_slice::<i8>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                PType::I16 => {
                    for (i, &v) in prim.as_slice::<i16>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                PType::I32 => {
                    for (i, &v) in prim.as_slice::<i32>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                PType::I64 => {
                    for (i, &v) in prim.as_slice::<i64>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                PType::U8 => {
                    for (i, &v) in prim.as_slice::<u8>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                PType::U16 => {
                    for (i, &v) in prim.as_slice::<u16>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                PType::U32 => {
                    for (i, &v) in prim.as_slice::<u32>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                PType::U64 => {
                    for (i, &v) in prim.as_slice::<u64>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                PType::F16 | PType::F32 | PType::F64 => out.resize(len, None),
            }
            out
        }
        DType::Decimal(_, _) => {
            let Ok(dec) = arr.clone().execute::<DecimalArray>(exec) else {
                return vec![None; len];
            };
            let Ok(mask) = dec.validity().and_then(|v| v.execute_mask(len, exec)) else {
                return vec![None; len];
            };
            let all_valid = matches!(mask, Mask::AllTrue(_));
            let mut out = Vec::with_capacity(len);
            match dec.values_type() {
                DecimalType::I8 => {
                    let buf = dec.buffer::<i8>();
                    for (i, &v) in buf.as_slice().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                DecimalType::I16 => {
                    let buf = dec.buffer::<i16>();
                    for (i, &v) in buf.as_slice().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                DecimalType::I32 => {
                    let buf = dec.buffer::<i32>();
                    for (i, &v) in buf.as_slice().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                DecimalType::I64 => {
                    let buf = dec.buffer::<i64>();
                    for (i, &v) in buf.as_slice().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                DecimalType::I128 => {
                    let buf = dec.buffer::<i128>();
                    for (i, &v) in buf.as_slice().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(v));
                    }
                }
                DecimalType::I256 => out.resize(len, None),
            }
            out
        }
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

/// Builds a [`PreparedFileIndex`] from an opened [`VortexFile`], populating
/// both footer totals and real per-granule (`8,192`-parent-row) auxiliary
/// statistics (including partial final granules, `null_count`, `nan_count`,
/// `sum_i128`/`sum_overflow`, parent-row-mapped `dict_code_range`, unknown/inexact
/// legacy markers, and stable Iceberg field IDs).
///
/// Fetches per-column zoned statistics with bounded concurrency
/// ([`PREPARED_INDEX_COLUMN_CONCURRENCY`]) and canonicalizes each stats column
/// once per column to avoid per-zone scalar dispatch overhead.
pub(crate) async fn build_prepared_file_index_from_file(
    file: &VortexFile,
    sealed_schema: Option<&arrow::datatypes::Schema>,
    session: &VortexSession,
) -> PreparedFileIndex {
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::struct_::StructArrayExt as _;
    use vortex::layout::layouts::zoned::Zoned;

    let mut index = build_prepared_file_index_with_schema(file.footer(), sealed_schema);
    let row_count = file.row_count();
    let root_children = file.footer().layout().children().unwrap_or_default();
    let col_count = index.columns.len();

    let mut col_results: Vec<(usize, Option<u32>, Vec<GranuleStats>)> =
        futures_util::stream::iter(0..col_count)
            .map(|col_idx| {
                let col_layout = root_children.get(col_idx).cloned();
                async move {
                    let Some(col_layout) = col_layout else {
                        let granules = if row_count > 0 {
                            vec![GranuleStats {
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
                            }]
                        } else {
                            Vec::new()
                        };
                        return (col_idx, None, granules);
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
                    // Locate the top-level `Zoned` layout for this column
                    // (skipping Bloom wrappers when present).
                    let zoned_layout = if col_layout.is::<Zoned>() {
                        Some(col_layout.clone())
                    } else {
                        col_layout
                            .children()
                            .ok()
                            .and_then(|ch| ch.into_iter().find(|c| c.is::<Zoned>()))
                    };
                    let Some(zoned_layout) = zoned_layout else {
                        let granules = if row_count > 0 {
                            let dict_ranges = map_dict_code_ranges_by_parent_rows(
                                file,
                                &col_layout,
                                usize::try_from(row_count).unwrap_or(8_192),
                                1,
                                session,
                            )
                            .await;
                            vec![GranuleStats {
                                row_range: (0, row_count),
                                min: None,
                                max: None,
                                non_null: None,
                                null_count: None,
                                nan_count: None,
                                sum_i128: None,
                                sum_overflow: false,
                                dict_code_range: dict_ranges.first().copied().flatten(),
                                exact: false,
                            }]
                        } else {
                            Vec::new()
                        };
                        return (col_idx, None, granules);
                    };
                    let Some((zone_len, stats)) =
                        read_zoned_stats_struct(file, &zoned_layout, session).await
                    else {
                        let granules = if row_count > 0 {
                            vec![GranuleStats {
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
                            }]
                        } else {
                            Vec::new()
                        };
                        return (col_idx, None, granules);
                    };
                    let granule_rows = Some(u32::try_from(zone_len).unwrap_or(8_192));
                    let nzones = stats.len();
                    let dict_ranges = map_dict_code_ranges_by_parent_rows(
                        file,
                        &zoned_layout,
                        zone_len,
                        nzones,
                        session,
                    )
                    .await;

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
                    let sum_col =
                        find_col(&["vortex.sum_i128"]).or_else(|| find_col(&["vortex.sum_v2"]));

                    let mut exec = session.create_execution_ctx();
                    let mins = min_idx
                        .map(|i| extract_stat_scalar_column(stats.unmasked_field(i), &mut exec));
                    let maxs = max_idx
                        .map(|i| extract_stat_scalar_column(stats.unmasked_field(i), &mut exec));
                    let min_truncs = min_trunc_idx
                        .map(|i| extract_bool_column(stats.unmasked_field(i), &mut exec));
                    let max_truncs = max_trunc_idx
                        .map(|i| extract_bool_column(stats.unmasked_field(i), &mut exec));
                    let nulls =
                        null_idx.map(|i| extract_u64_column(stats.unmasked_field(i), &mut exec));
                    let nans =
                        nan_idx.map(|i| extract_u64_column(stats.unmasked_field(i), &mut exec));
                    let sums =
                        sum_col.map(|i| extract_sum_column(stats.unmasked_field(i), &mut exec));

                    let mut granules = Vec::with_capacity(nzones);
                    let mut mins_iter = mins.map(IntoIterator::into_iter);
                    let mut maxs_iter = maxs.map(IntoIterator::into_iter);
                    for z in 0..nzones {
                        let start = (z as u64).saturating_mul(zone_len as u64);
                        let end = start.saturating_add(zone_len as u64).min(row_count);
                        let zone_rows = end.saturating_sub(start);

                        let mut exact = true;
                        let min = mins_iter.as_mut().and_then(Iterator::next).flatten();
                        let max = maxs_iter.as_mut().and_then(Iterator::next).flatten();
                        if min_truncs
                            .as_ref()
                            .and_then(|v| v.get(z).copied())
                            .unwrap_or(false)
                        {
                            exact = false;
                        }
                        if max_truncs
                            .as_ref()
                            .and_then(|v| v.get(z).copied())
                            .unwrap_or(false)
                        {
                            exact = false;
                        }
                        let null_count = nulls.as_ref().and_then(|v| v.get(z).copied().flatten());
                        if null_count.is_none() {
                            exact = false;
                        }
                        let mut nan_count = nans.as_ref().and_then(|v| v.get(z).copied().flatten());
                        if nan_count.is_none() {
                            if is_float_col {
                                exact = false;
                            } else {
                                nan_count = Some(0);
                            }
                        }

                        let mut sum_i128 = None;
                        let mut sum_overflow = false;
                        if let Some(zone_sum) = sums.as_ref().and_then(|v| v.get(z).copied()) {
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
                        let non_null = null_count.map(|nc| {
                            u32::try_from(zone_rows.saturating_sub(nc)).unwrap_or(u32::MAX)
                        });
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
