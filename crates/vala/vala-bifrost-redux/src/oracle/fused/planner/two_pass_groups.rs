// Two-pass computed group expression matching, proof-based infallibility and
// interval checks, and functional dependence elimination for [`FusedTwoPassTopKExec`].

use arrow::array::RecordBatch;
use arrow::datatypes::TimeUnit;
use datafusion::logical_expr::ColumnarValue;
use datafusion::physical_expr::projection::ProjectionExpr;
use datafusion::physical_expr::utils::collect_columns;

use super::two_pass_exec::{TwoPassComputedGroupCol, TwoPassComputedKernel};
use crate::oracle::vortex_engine::planner::scan_col_exact_i64_bounds;

/// Maximum safe timestamp magnitude in seconds (`~±126,000` years) kept well
/// inside `chrono::NaiveDateTime` limits so timestamp UDFs never overflow.
const SAFE_TS_MAX_SECONDS: i128 = 4_000_000_000_000;

/// Parsed raw/computed definition for one `GROUP BY` expression in
/// [`FusedTwoPassTopKExec`].
struct ParsedTwoPassGroup {
    raw_col: usize,
    out_dt: DataType,
    computed: Option<TwoPassComputedGroupCol>,
    null_propagating: bool,
}

/// Output column reconstruction plan when functional dependence trims
/// redundant deterministic `f(col)` grouping expressions from Pass-2 storage.
struct ReducedTwoPassPlan {
    reduced_schema: SchemaRef,
    reduced_col_map: Vec<TwoPassOutputCol>,
    reduced_ordering: Option<LexOrdering>,
    reconstruct_exprs: Option<Vec<ProjectionExpr>>,
}

/// Matches all aggregates and `GROUP BY` expressions (raw columns and proven
/// infallible deterministic single-column expressions) onto raw scan columns of
/// `leaf`.
fn parse_two_pass_aggrs_and_groups(
    bottom_agg: &AggregateExec,
    primary_aggr_idx: usize,
    leaf: &MatchedLeaf,
) -> Option<(Vec<RiderColSpec>, Vec<TwoPassOutputCol>, Vec<ParsedTwoPassGroup>)> {
    if !bottom_agg
        .aggr_expr()
        .get(primary_aggr_idx)
        .is_some_and(is_count_star_aggr)
    {
        return None;
    }

    let mut riders: Vec<RiderColSpec> = Vec::new();
    let mut aggr_col_map: Vec<TwoPassOutputCol> = Vec::with_capacity(bottom_agg.aggr_expr().len());
    for (aggr_idx, aggr_expr) in bottom_agg.aggr_expr().iter().enumerate() {
        if aggr_idx == primary_aggr_idx || is_count_star_aggr(aggr_expr) {
            aggr_col_map.push(TwoPassOutputCol::CountStar);
        } else {
            let rider = match_two_pass_rider_aggr(aggr_expr, leaf)?;
            let r_idx = riders.len();
            riders.push(rider);
            aggr_col_map.push(TwoPassOutputCol::Rider(r_idx));
        }
    }

    let mut parsed_groups = Vec::with_capacity(bottom_agg.group_expr().expr().len());
    for (g_expr, _) in bottom_agg.group_expr().expr() {
        parsed_groups.push(parse_one_two_pass_group_expr(g_expr, leaf)?);
    }
    Some((riders, aggr_col_map, parsed_groups))
}

/// Parses one `GROUP BY` expression into raw `Column` or proven-infallible
/// single-column computed group metadata.
fn parse_one_two_pass_group_expr(
    g_expr: &Arc<dyn PhysicalExpr>,
    leaf: &MatchedLeaf,
) -> Option<ParsedTwoPassGroup> {
    let composed = compose_expr_onto_raw(g_expr, leaf)?;
    let out_dt = composed.data_type(&leaf.raw_schema).ok()?;
    if !is_supported_two_pass_key_type(&out_dt) {
        return None;
    }
    if let Some(col) = (composed.as_ref() as &dyn Any).downcast_ref::<Column>() {
        return Some(ParsedTwoPassGroup {
            raw_col: col.index(),
            out_dt,
            computed: None,
            null_propagating: true,
        });
    }
    let cols = collect_columns(&composed);
    let mut iter = cols.into_iter();
    let first = iter.next()?;
    let raw_col = first.index();
    if iter.any(|c| c.index() != raw_col) {
        return None;
    }
    if !is_proven_infallible_two_pass_expr(&composed, raw_col, leaf) {
        return None;
    }
    let raw_field = leaf.raw_schema.field(raw_col).clone();
    let input_schema = Arc::new(arrow::datatypes::Schema::new(vec![raw_field.clone()]));
    let rewritten = rewrite_column_expr(&composed, raw_field.name(), 0)?;
    let null_propagating = !probe_null_maps_to_non_null_one_col(&rewritten, &input_schema);
    let native_kernel = detect_two_pass_native_kernel(&rewritten, &input_schema);
    Some(ParsedTwoPassGroup {
        raw_col,
        out_dt: out_dt.clone(),
        computed: Some(TwoPassComputedGroupCol {
            expr: rewritten,
            input_schema,
            output_dt: out_dt,
            native_kernel,
        }),
        null_propagating,
    })
}

/// Returns `true` when `expr` is deterministic, pure, and statically proven
/// never to error on any valid or NULL value of `raw_col`.
fn is_proven_infallible_two_pass_expr(
    expr: &Arc<dyn PhysicalExpr>,
    raw_col: usize,
    leaf: &MatchedLeaf,
) -> bool {
    let any = expr.as_ref() as &dyn Any;
    if let Some(col) = any.downcast_ref::<Column>() {
        return col.index() == raw_col;
    }
    if let Some(lit) = any.downcast_ref::<Literal>() {
        return !lit.value().data_type().is_nested();
    }
    if let Some(cast) = any.downcast_ref::<CastExpr>() {
        let Ok(src_dt) = cast.expr().data_type(&leaf.raw_schema) else {
            return false;
        };
        return is_proven_infallible_two_pass_expr(cast.expr(), raw_col, leaf)
            && is_lossless_two_pass_cast(&src_dt, cast.cast_type(), cast.expr(), raw_col, leaf);
    }
    if let Some(bin) = any.downcast_ref::<BinaryExpr>() {
        return matches!(bin.op(), Operator::Plus | Operator::Minus | Operator::Multiply)
            && is_proven_infallible_two_pass_expr(bin.left(), raw_col, leaf)
            && is_proven_infallible_two_pass_expr(bin.right(), raw_col, leaf)
            && expr_fits_output_integer_bounds(expr, raw_col, leaf);
    }
    if let Some(sfn) = any.downcast_ref::<ScalarFunctionExpr>() {
        return match sfn.name() {
            "to_timestamp_seconds" if sfn.args().len() == 1 => {
                is_proven_infallible_two_pass_expr(&sfn.args()[0], raw_col, leaf)
                    && expr_i64_within_ts_bounds(
                        &sfn.args()[0],
                        raw_col,
                        leaf,
                        TimeUnit::Second,
                    )
            }
            "date_part" | "extract" if sfn.args().len() == 2 => {
                extract_utf8_lit(&sfn.args()[0]).is_some_and(is_supported_date_part)
                    && is_proven_infallible_ts_source(&sfn.args()[1], raw_col, leaf)
            }
            "date_trunc" if sfn.args().len() == 2 => {
                extract_utf8_lit(&sfn.args()[0]).is_some_and(is_supported_date_trunc)
                    && is_proven_infallible_ts_source(&sfn.args()[1], raw_col, leaf)
            }
            _ => false,
        };
    }
    false
}

/// Checks whether a timestamp argument to `date_part` / `date_trunc` is
/// guaranteed to remain in valid chrono range across the entire scan.
fn is_proven_infallible_ts_source(
    expr: &Arc<dyn PhysicalExpr>,
    raw_col: usize,
    leaf: &MatchedLeaf,
) -> bool {
    let any = expr.as_ref() as &dyn Any;
    if let Some(sfn) = any.downcast_ref::<ScalarFunctionExpr>()
        && sfn.name() == "to_timestamp_seconds"
        && sfn.args().len() == 1
    {
        return is_proven_infallible_two_pass_expr(&sfn.args()[0], raw_col, leaf)
            && expr_i64_within_ts_bounds(&sfn.args()[0], raw_col, leaf, TimeUnit::Second);
    }
    if let Some(cast) = any.downcast_ref::<CastExpr>()
        && matches!(
            cast.cast_type(),
            DataType::Timestamp(TimeUnit::Second, None)
        )
    {
        return is_proven_infallible_two_pass_expr(cast.expr(), raw_col, leaf)
            && expr_i64_within_ts_bounds(cast.expr(), raw_col, leaf, TimeUnit::Second);
    }
    if let Some(col) = any.downcast_ref::<Column>()
        && col.index() == raw_col
    {
        return match leaf.raw_schema.field(raw_col).data_type() {
            DataType::Date32 => true,
            DataType::Timestamp(unit, None) => {
                expr_i64_within_ts_bounds(expr, raw_col, leaf, *unit)
            }
            _ => false,
        };
    }
    false
}

/// Checks whether an integer expression's exact `[min, max]` interval stays
/// strictly within safe `chrono` limits for `unit`.
fn expr_i64_within_ts_bounds(
    expr: &Arc<dyn PhysicalExpr>,
    raw_col: usize,
    leaf: &MatchedLeaf,
    unit: TimeUnit,
) -> bool {
    let Some((lo, hi)) = eval_exact_i128_interval(expr, raw_col, leaf) else {
        return false;
    };
    let limit = match unit {
        TimeUnit::Second => SAFE_TS_MAX_SECONDS,
        TimeUnit::Millisecond => SAFE_TS_MAX_SECONDS * 1_000,
        TimeUnit::Microsecond => SAFE_TS_MAX_SECONDS * 1_000_000,
        TimeUnit::Nanosecond => 8_000_000_000_000_000_000_i128,
    };
    lo >= -limit && hi <= limit
}

/// Returns `true` when casting `src_dt -> dst_dt` is strictly lossless and
/// cannot overflow on any value in the scan.
fn is_lossless_two_pass_cast(
    src_dt: &DataType,
    dst_dt: &DataType,
    inner: &Arc<dyn PhysicalExpr>,
    raw_col: usize,
    leaf: &MatchedLeaf,
) -> bool {
    if src_dt == dst_dt {
        return true;
    }
    if matches!(dst_dt, DataType::Timestamp(TimeUnit::Second, None)) {
        return expr_i64_within_ts_bounds(inner, raw_col, leaf, TimeUnit::Second);
    }
    matches!(
        (src_dt, dst_dt),
        (
            DataType::Int8,
            DataType::Int16 | DataType::Int32 | DataType::Int64
        ) | (DataType::Int16, DataType::Int32 | DataType::Int64)
            | (DataType::Int32, DataType::Int64)
            | (
                DataType::UInt8,
                DataType::UInt16
                    | DataType::UInt32
                    | DataType::UInt64
                    | DataType::Int16
                    | DataType::Int32
                    | DataType::Int64
            )
            | (
                DataType::UInt16,
                DataType::UInt32 | DataType::UInt64 | DataType::Int32 | DataType::Int64
            )
            | (DataType::UInt32, DataType::UInt64 | DataType::Int64)
            | (DataType::Date32, DataType::Date64)
    )
}

/// Proves via exact interval arithmetic that an integer `+`/`-`/`*` expression
/// cannot overflow its output Arrow type.
fn expr_fits_output_integer_bounds(
    expr: &Arc<dyn PhysicalExpr>,
    raw_col: usize,
    leaf: &MatchedLeaf,
) -> bool {
    let Ok(out_dt) = expr.data_type(&leaf.raw_schema) else {
        return false;
    };
    let Some((dt_min, dt_max)) = int_type_i128_bounds(&out_dt) else {
        return false;
    };
    let Some((lo, hi)) = eval_exact_i128_interval(expr, raw_col, leaf) else {
        return false;
    };
    lo >= dt_min && hi <= dt_max
}

/// Computes exact `[min, max]` `i128` interval for supported integer/literal/cast
/// arithmetic trees using scan statistics or narrow fixed integer ranges.
fn eval_exact_i128_interval(
    expr: &Arc<dyn PhysicalExpr>,
    raw_col: usize,
    leaf: &MatchedLeaf,
) -> Option<(i128, i128)> {
    let any = expr.as_ref() as &dyn Any;
    if let Some(col) = any.downcast_ref::<Column>() {
        if col.index() != raw_col {
            return None;
        }
        if let Some((min_v, max_v)) = scan_col_exact_i64_bounds(
            &leaf.file_scan_config,
            &leaf.raw_schema,
            leaf.scan_stats.as_deref(),
            raw_col,
        ) {
            return Some((i128::from(min_v), i128::from(max_v)));
        }
        let dt = leaf.raw_schema.field(raw_col).data_type();
        return match dt {
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::Date32 => int_type_i128_bounds(dt),
            _ => None,
        };
    }
    if let Some(lit) = any.downcast_ref::<Literal>() {
        return scalar_value_as_i128(lit.value()).map(|v| (v, v));
    }
    if let Some(cast) = any.downcast_ref::<CastExpr>() {
        let src_dt = cast.expr().data_type(&leaf.raw_schema).ok()?;
        let (lo, hi) = eval_exact_i128_interval(cast.expr(), raw_col, leaf)?;
        if is_lossless_two_pass_cast(&src_dt, cast.cast_type(), cast.expr(), raw_col, leaf) {
            return Some((lo, hi));
        }
        let (dst_min, dst_max) = int_type_i128_bounds(cast.cast_type())?;
        return (lo >= dst_min && hi <= dst_max).then_some((lo, hi));
    }
    if let Some(bin) = any.downcast_ref::<BinaryExpr>() {
        let (l_min, l_max) = eval_exact_i128_interval(bin.left(), raw_col, leaf)?;
        let (r_min, r_max) = eval_exact_i128_interval(bin.right(), raw_col, leaf)?;
        return match bin.op() {
            Operator::Plus => Some((l_min.checked_add(r_min)?, l_max.checked_add(r_max)?)),
            Operator::Minus => Some((l_min.checked_sub(r_max)?, l_max.checked_sub(r_min)?)),
            Operator::Multiply => {
                let corners = [
                    l_min.checked_mul(r_min)?,
                    l_min.checked_mul(r_max)?,
                    l_max.checked_mul(r_min)?,
                    l_max.checked_mul(r_max)?,
                ];
                Some((
                    *corners.iter().min()?,
                    *corners.iter().max()?,
                ))
            }
            _ => None,
        };
    }
    None
}

/// Returns `[min, max]` `i128` range for signed/unsigned/date integer types.
const fn int_type_i128_bounds(dt: &DataType) -> Option<(i128, i128)> {
    match dt {
        DataType::Int8 => Some((i8::MIN as i128, i8::MAX as i128)),
        DataType::Int16 => Some((i16::MIN as i128, i16::MAX as i128)),
        DataType::Int32 | DataType::Date32 => Some((i32::MIN as i128, i32::MAX as i128)),
        DataType::Int64 | DataType::Date64 | DataType::Timestamp(_, _) => {
            Some((i64::MIN as i128, i64::MAX as i128))
        }
        DataType::UInt8 => Some((0, u8::MAX as i128)),
        DataType::UInt16 => Some((0, u16::MAX as i128)),
        DataType::UInt32 => Some((0, u32::MAX as i128)),
        DataType::UInt64 => Some((0, u64::MAX as i128)),
        _ => None,
    }
}

/// Converts integer or timestamp `ScalarValue`s to exact `i128`.
const fn scalar_value_as_i128(sv: &ScalarValue) -> Option<i128> {
    match sv {
        ScalarValue::Int8(Some(v)) => Some(*v as i128),
        ScalarValue::Int16(Some(v)) => Some(*v as i128),
        ScalarValue::Int32(Some(v)) | ScalarValue::Date32(Some(v)) => Some(*v as i128),
        ScalarValue::Int64(Some(v))
        | ScalarValue::Date64(Some(v))
        | ScalarValue::TimestampSecond(Some(v), _)
        | ScalarValue::TimestampMillisecond(Some(v), _)
        | ScalarValue::TimestampMicrosecond(Some(v), _)
        | ScalarValue::TimestampNanosecond(Some(v), _) => Some(*v as i128),
        ScalarValue::UInt8(Some(v)) => Some(*v as i128),
        ScalarValue::UInt16(Some(v)) => Some(*v as i128),
        ScalarValue::UInt32(Some(v)) => Some(*v as i128),
        ScalarValue::UInt64(Some(v)) => Some(*v as i128),
        _ => None,
    }
}

/// Extracts UTF-8 literal string slice from `expr`.
fn extract_utf8_lit(expr: &Arc<dyn PhysicalExpr>) -> Option<&str> {
    let lit = (expr.as_ref() as &dyn Any).downcast_ref::<Literal>()?;
    match lit.value() {
        ScalarValue::Utf8(Some(s))
        | ScalarValue::Utf8View(Some(s))
        | ScalarValue::LargeUtf8(Some(s)) => Some(s.as_str()),
        _ => None,
    }
}

fn is_supported_date_part(part: &str) -> bool {
    matches!(
        part.to_ascii_lowercase().as_str(),
        "second"
            | "minute"
            | "hour"
            | "day"
            | "month"
            | "year"
            | "dow"
            | "doy"
            | "week"
            | "quarter"
            | "epoch"
    )
}

fn is_supported_date_trunc(part: &str) -> bool {
    matches!(
        part.to_ascii_lowercase().as_str(),
        "second" | "minute" | "hour" | "day" | "week" | "month" | "quarter" | "year"
    )
}

/// Rewrites every `Column` leaf in `expr` to `Column::new(col_name, col_idx)`.
fn rewrite_column_expr(
    expr: &Arc<dyn PhysicalExpr>,
    col_name: &str,
    col_idx: usize,
) -> Option<Arc<dyn PhysicalExpr>> {
    Arc::clone(expr)
        .transform_down(|node| {
            if (node.as_ref() as &dyn Any).is::<Column>() {
                Ok(Transformed::yes(
                    Arc::new(Column::new(col_name, col_idx)) as Arc<dyn PhysicalExpr>
                ))
            } else {
                Ok(Transformed::no(node))
            }
        })
        .ok()
        .map(|t| t.data)
}

/// Returns `true` when evaluating a 1-row `NULL` batch produces a non-null result.
fn probe_null_maps_to_non_null_one_col(
    expr: &Arc<dyn PhysicalExpr>,
    input_schema: &SchemaRef,
) -> bool {
    let null_col = arrow::array::new_null_array(input_schema.field(0).data_type(), 1);
    let Ok(batch) = RecordBatch::try_new(Arc::clone(input_schema), vec![null_col]) else {
        return true;
    };
    match expr.evaluate(&batch) {
        Ok(ColumnarValue::Scalar(s)) => !s.is_null(),
        Ok(ColumnarValue::Array(a)) => !a.is_null(0),
        Err(_) => true,
    }
}

/// Detects fast integer timestamp kernel over a rewritten 1-column expression.
fn detect_two_pass_native_kernel(
    expr: &Arc<dyn PhysicalExpr>,
    input_schema: &SchemaRef,
) -> Option<TwoPassComputedKernel> {
    let sfn = (expr.as_ref() as &dyn Any).downcast_ref::<ScalarFunctionExpr>()?;
    if sfn.args().len() != 2 {
        return None;
    }
    let part = extract_utf8_lit(&sfn.args()[0])?.to_ascii_lowercase();
    if !is_ts_seconds_expr_col0(&sfn.args()[1], input_schema) {
        return None;
    }
    match sfn.name() {
        "date_part" | "extract" => match part.as_str() {
            "second" => Some(TwoPassComputedKernel::TimestampSecondsPart {
                unit_sec: 1,
                modulus: 60,
            }),
            "minute" => Some(TwoPassComputedKernel::TimestampSecondsPart {
                unit_sec: 60,
                modulus: 60,
            }),
            "hour" => Some(TwoPassComputedKernel::TimestampSecondsPart {
                unit_sec: 3600,
                modulus: 24,
            }),
            _ => None,
        },
        "date_trunc" => match part.as_str() {
            "second" => Some(TwoPassComputedKernel::TimestampSecondsTrunc { step_sec: 1 }),
            "minute" => Some(TwoPassComputedKernel::TimestampSecondsTrunc { step_sec: 60 }),
            "hour" => Some(TwoPassComputedKernel::TimestampSecondsTrunc { step_sec: 3600 }),
            "day" => Some(TwoPassComputedKernel::TimestampSecondsTrunc { step_sec: 86_400 }),
            _ => None,
        },
        _ => None,
    }
}

/// Returns `true` when `expr` produces UTC epoch seconds from `Column(0)`.
fn is_ts_seconds_expr_col0(expr: &Arc<dyn PhysicalExpr>, input_schema: &SchemaRef) -> bool {
    let any = expr.as_ref() as &dyn Any;
    if let Some(col) = any.downcast_ref::<Column>() {
        return col.index() == 0
            && matches!(
                input_schema.field(0).data_type(),
                DataType::Timestamp(TimeUnit::Second, None)
            );
    }
    if let Some(sfn) = any.downcast_ref::<ScalarFunctionExpr>()
        && sfn.name() == "to_timestamp_seconds"
        && sfn.args().len() == 1
    {
        return (sfn.args()[0].as_ref() as &dyn Any)
            .downcast_ref::<Column>()
            .is_some_and(|c| {
                c.index() == 0
                    && matches!(
                        input_schema.field(0).data_type(),
                        DataType::Int32 | DataType::Int64 | DataType::Timestamp(TimeUnit::Second, None)
                    )
            });
    }
    if let Some(cast) = any.downcast_ref::<CastExpr>()
        && matches!(cast.cast_type(), DataType::Timestamp(TimeUnit::Second, None))
    {
        return (cast.expr().as_ref() as &dyn Any)
            .downcast_ref::<Column>()
            .is_some_and(|c| c.index() == 0);
    }
    false
}

/// Eliminates functionally dependent computed group expressions `f(col)` when
/// raw `Column(col)` is already in the `GROUP BY` key and not sorted on directly.
///
/// Returns `(kept_groups, reduced_plan_spec, remapped_pinned_scalar_pos)`.
fn eliminate_two_pass_functional_deps(
    parsed_groups: Vec<ParsedTwoPassGroup>,
    aggr_col_map: &[TwoPassOutputCol],
    riders: &[RiderColSpec],
    (between_proj, outer_proj_map): (Option<&[usize]>, Option<&[usize]>),
    sort_exprs: &LexOrdering,
    out_schema: &SchemaRef,
    pinned_scalar_pos: Option<usize>,
) -> Option<(Vec<ParsedTwoPassGroup>, ReducedTwoPassPlan, Option<usize>)> {
    let orig_len = parsed_groups.len();
    let agg_col_count = orig_len + aggr_col_map.len();
    let after_between: Vec<usize> = match between_proj {
        Some(m) => m.to_vec(),
        None => (0..agg_col_count).collect(),
    };
    let final_agg_indices: Vec<usize> = match outer_proj_map {
        Some(m) => compose_col_maps(m, Some(&after_between))?,
        None => after_between,
    };
    if final_agg_indices.len() != out_schema.fields().len() {
        return None;
    }

    let mut sort_used = vec![false; orig_len];
    for se in sort_exprs {
        if let Some(col_idx) = map_two_pass_sort_col_slice(se, between_proj)
            && col_idx < orig_len
        {
            sort_used[col_idx] = true;
        }
    }

    // Identify kept vs eliminated group positions.
    let mut base_for_orig: Vec<Option<usize>> = vec![None; orig_len];
    for (orig_idx, g) in parsed_groups.iter().enumerate() {
        if !sort_used[orig_idx]
            && g.computed.is_some()
            && g.null_propagating
            && let Some(base_idx) = parsed_groups
                .iter()
                .position(|b| b.computed.is_none() && b.raw_col == g.raw_col)
        {
            base_for_orig[orig_idx] = Some(base_idx);
        }
    }

    let any_eliminated = base_for_orig.iter().any(Option::is_some);
    if !any_eliminated {
        let (output_col_map, output_ordering) = build_two_pass_output_mapping(
            orig_len,
            aggr_col_map,
            riders,
            (between_proj, outer_proj_map),
            sort_exprs,
            out_schema,
        )?;
        let reduced = ReducedTwoPassPlan {
            reduced_schema: Arc::clone(out_schema),
            reduced_col_map: output_col_map,
            reduced_ordering: output_ordering,
            reconstruct_exprs: None,
        };
        return Some((parsed_groups, reduced, pinned_scalar_pos));
    }

    let mut eliminated_comps: Vec<Option<(usize, TwoPassComputedGroupCol)>> =
        vec![None; orig_len];
    for (orig_idx, base_opt) in base_for_orig.iter().enumerate() {
        if let Some(base_idx) = *base_opt {
            let comp = parsed_groups[orig_idx].computed.clone()?;
            eliminated_comps[orig_idx] = Some((base_idx, comp));
        }
    }

    let mut orig_to_reduced: Vec<Option<usize>> = vec![None; orig_len];
    let mut kept_groups = Vec::with_capacity(orig_len);
    for (orig_idx, g) in parsed_groups.into_iter().enumerate() {
        if base_for_orig[orig_idx].is_none() {
            orig_to_reduced[orig_idx] = Some(kept_groups.len());
            kept_groups.push(g);
        }
    }
    if kept_groups.len() < 2 {
        return None;
    }
    let remapped_pinned = match pinned_scalar_pos {
        Some(p) => Some(orig_to_reduced.get(p).copied().flatten()?),
        None => None,
    };

    let proj_ctx = FdProjectionCtx {
        aggr_col_map,
        riders,
        final_agg_indices: &final_agg_indices,
        between_proj,
        sort_exprs,
        out_schema,
    };
    let reduced = build_reduced_two_pass_projection(
        &kept_groups,
        &orig_to_reduced,
        &eliminated_comps,
        &proj_ctx,
    )?;
    Some((kept_groups, reduced, remapped_pinned))
}

/// Shared projection inputs for reduced two-pass schema reconstruction.
struct FdProjectionCtx<'a> {
    aggr_col_map: &'a [TwoPassOutputCol],
    riders: &'a [RiderColSpec],
    final_agg_indices: &'a [usize],
    between_proj: Option<&'a [usize]>,
    sort_exprs: &'a LexOrdering,
    out_schema: &'a SchemaRef,
}

/// Builds the reduced `FusedTwoPassTopKSpec` output schema/mapping and outer
/// `ProjectionExec` expression list restoring eliminated `f(col)` outputs.
fn build_reduced_two_pass_projection(
    kept_groups: &[ParsedTwoPassGroup],
    orig_to_reduced: &[Option<usize>],
    eliminated_comps: &[Option<(usize, TwoPassComputedGroupCol)>],
    ctx: &FdProjectionCtx<'_>,
) -> Option<ReducedTwoPassPlan> {
    let orig_len = orig_to_reduced.len();
    let mut reduced_col_map = Vec::with_capacity(ctx.final_agg_indices.len());
    let mut reduced_fields = Vec::with_capacity(ctx.final_agg_indices.len());
    let mut out_to_reduced_col: Vec<Option<usize>> = vec![None; ctx.final_agg_indices.len()];
    let mut kept_group_out_idx: Vec<Option<usize>> = vec![None; kept_groups.len()];

    for (out_idx, &agg_idx) in ctx.final_agg_indices.iter().enumerate() {
        let out_field = ctx.out_schema.field(out_idx);
        if agg_idx < orig_len {
            if let Some(reduced_g) = orig_to_reduced[agg_idx] {
                let r_out = reduced_col_map.len();
                out_to_reduced_col[out_idx] = Some(r_out);
                kept_group_out_idx[reduced_g] = Some(r_out);
                reduced_col_map.push(TwoPassOutputCol::GroupCol(reduced_g));
                reduced_fields.push(out_field.clone());
            }
        } else {
            let &mapped = ctx.aggr_col_map.get(agg_idx - orig_len)?;
            let expected_dt = match mapped {
                TwoPassOutputCol::CountStar => DataType::Int64,
                TwoPassOutputCol::Rider(r_idx) => {
                    two_pass_rider_output_type(&ctx.riders[r_idx].kind)
                }
                TwoPassOutputCol::GroupCol(_) => return None,
            };
            if *out_field.data_type() != expected_dt {
                return None;
            }
            out_to_reduced_col[out_idx] = Some(reduced_col_map.len());
            reduced_col_map.push(mapped);
            reduced_fields.push(out_field.clone());
        }
    }

    for (out_idx, &agg_idx) in ctx.final_agg_indices.iter().enumerate() {
        if agg_idx < orig_len
            && let Some((base_orig, ref comp)) = eliminated_comps[agg_idx]
        {
            let base_reduced = orig_to_reduced[base_orig]?;
            if kept_group_out_idx[base_reduced].is_none() {
                kept_group_out_idx[base_reduced] = Some(reduced_col_map.len());
                reduced_col_map.push(TwoPassOutputCol::GroupCol(base_reduced));
                let raw_field = comp.input_schema.field(0);
                reduced_fields.push(arrow::datatypes::Field::new(
                    format!("__fd_base_{out_idx}"),
                    kept_groups[base_reduced].out_dt.clone(),
                    raw_field.is_nullable(),
                ));
            }
        }
    }

    let reduced_schema: SchemaRef = Arc::new(arrow::datatypes::Schema::new(reduced_fields));
    let reconstruct_exprs = build_fd_reconstruct_exprs(
        ctx.final_agg_indices,
        ctx.out_schema,
        &reduced_schema,
        &out_to_reduced_col,
        orig_to_reduced,
        eliminated_comps,
        &kept_group_out_idx,
    )?;
    let remapped_sort = remap_fd_sort_exprs(
        ctx.sort_exprs,
        ctx.between_proj,
        ctx.final_agg_indices,
        &out_to_reduced_col,
        &reduced_schema,
    );
    Some(ReducedTwoPassPlan {
        reduced_schema,
        reduced_col_map,
        reduced_ordering: LexOrdering::new(remapped_sort),
        reconstruct_exprs: Some(reconstruct_exprs),
    })
}

/// Optional projection standing between `AggregateExec` and `SortExec`.
enum BetweenAggProj<'a> {
    /// Pass-through column permutation/slice.
    Simple(Vec<usize>),
    /// Projection containing computed scalar expressions over aggregate outputs.
    Computed(&'a [ProjectionExpr]),
}

/// Output-projection and ordering inputs passed into [`build_fused_two_pass_plan`].
struct TwoPassBuildOutput<'a> {
    between_proj: Option<&'a BetweenAggProj<'a>>,
    outer_proj_map: Option<&'a [usize]>,
    outer_agg_schema: SchemaRef,
    sort_exprs: &'a LexOrdering,
    out_schema: &'a SchemaRef,
    pinned_scalar_pos: Option<usize>,
}

/// Validates computed expressions in a `ProjectionExec` between `AggregateExec`
/// and `SortExec` and returns the outer projection list matching `out_schema`.
fn validate_computed_between_proj(
    proj_exprs: &[ProjectionExpr],
    parsed_groups: &[ParsedTwoPassGroup],
    aggr_len: usize,
    leaf: &MatchedLeaf,
    output: &TwoPassBuildOutput<'_>,
) -> Option<Vec<ProjectionExpr>> {
    let selected: Vec<ProjectionExpr> = match output.outer_proj_map {
        Some(outer_map) => outer_map
            .iter()
            .map(|&idx| proj_exprs.get(idx).cloned())
            .collect::<Option<Vec<_>>>()?,
        None => proj_exprs.to_vec(),
    };
    if selected.len() != output.out_schema.fields().len() {
        return None;
    }
    let agg_col_count = parsed_groups.len() + aggr_len;
    for pe in &selected {
        if let Some(col) = (pe.expr.as_ref() as &dyn Any).downcast_ref::<Column>() {
            if col.index() >= agg_col_count {
                return None;
            }
            continue;
        }
        let cols = collect_columns(&pe.expr);
        let mut iter = cols.into_iter();
        let g_idx = iter.next()?.index();
        if iter.any(|c| c.index() != g_idx) || g_idx >= parsed_groups.len() {
            return None;
        }
        let grp = &parsed_groups[g_idx];
        if grp.computed.is_some() {
            return None;
        }
        let raw_field = leaf.raw_schema.field(grp.raw_col);
        let rewritten_raw = rewrite_column_expr(&pe.expr, raw_field.name(), grp.raw_col)?;
        if !is_proven_infallible_two_pass_expr(&rewritten_raw, grp.raw_col, leaf) {
            return None;
        }
    }
    Some(selected)
}

/// Remaps sort expressions onto `outer_agg_schema` when `between_proj` sits
/// between `AggregateExec` and `SortExec`.
fn remap_between_proj_sort_exprs(output: &TwoPassBuildOutput<'_>) -> Option<LexOrdering> {
    let mut agg_sort = Vec::with_capacity(output.sort_exprs.len());
    for se in output.sort_exprs {
        if let Some(agg_col) = map_two_pass_sort_col(se, output.between_proj) {
            let field = output.outer_agg_schema.fields().get(agg_col)?;
            agg_sort.push(PhysicalSortExpr::new(
                Arc::new(Column::new(field.name(), agg_col)),
                se.options,
            ));
        } else {
            break;
        }
    }
    LexOrdering::new(agg_sort)
}

/// Assembles [`FusedTwoPassTopKExec`] and optional functional-dependence
/// outer [`ProjectionExec`] wrapper when profitable and valid.
fn build_fused_two_pass_plan(
    leaf: MatchedLeaf,
    parsed_groups: Vec<ParsedTwoPassGroup>,
    aggr_col_map: &[TwoPassOutputCol],
    riders: Vec<RiderColSpec>,
    admission_spec: TwoPassAdmissionSpec,
    output: &TwoPassBuildOutput<'_>,
) -> Option<Arc<dyn ExecutionPlan>> {
    let (between_cols, outer_map, target_sort, target_schema, outer_computed) =
        match output.between_proj {
            None => (
                None,
                output.outer_proj_map,
                output.sort_exprs.clone(),
                output.out_schema,
                None,
            ),
            Some(BetweenAggProj::Simple(cols)) => (
                Some(cols.as_slice()),
                output.outer_proj_map,
                output.sort_exprs.clone(),
                output.out_schema,
                None,
            ),
            Some(BetweenAggProj::Computed(proj_exprs)) => {
                let selected = validate_computed_between_proj(
                    proj_exprs,
                    &parsed_groups,
                    aggr_col_map.len(),
                    &leaf,
                    output,
                )?;
                let agg_sort = remap_between_proj_sort_exprs(output)?;
                (None, None, agg_sort, &output.outer_agg_schema, Some(selected))
            }
        };

    let (kept_groups, reduced_plan, remapped_pinned) = eliminate_two_pass_functional_deps(
        parsed_groups,
        aggr_col_map,
        &riders,
        (between_cols, outer_map),
        &target_sort,
        target_schema,
        output.pinned_scalar_pos,
    )?;
    let group_scan_cols: Vec<(usize, DataType)> = kept_groups
        .iter()
        .map(|g| (g.raw_col, g.out_dt.clone()))
        .collect();
    let group_is_computed: Vec<bool> = kept_groups.iter().map(|g| g.computed.is_some()).collect();
    let group_computed_cols: Vec<Option<TwoPassComputedGroupCol>> =
        kept_groups.into_iter().map(|g| g.computed).collect();
    let scalar_group_pos = select_two_pass_scalar_key(
        &leaf,
        &group_scan_cols,
        &group_is_computed,
        &riders,
        remapped_pinned,
        admission_spec.limit().saturating_add(admission_spec.offset()),
    )?;
    let has_filter = leaf.vortex_source.predicate().is_some();
    let mut exec: Arc<dyn ExecutionPlan> = Arc::new(FusedTwoPassTopKExec::from_spec(
        FusedTwoPassTopKSpec {
            file_scan_config: leaf.file_scan_config,
            vortex_source: leaf.vortex_source,
            raw_schema: leaf.raw_schema,
            group_scan_cols,
            group_computed_cols,
            scalar_group_pos,
            riders,
            admission_spec,
            output_col_map: reduced_plan.reduced_col_map,
            output_schema: reduced_plan.reduced_schema,
            output_ordering: reduced_plan.reduced_ordering,
            has_filter,
        },
    ));
    if let Some(proj_exprs) = reduced_plan.reconstruct_exprs {
        let proj_exec = ProjectionExec::try_new(proj_exprs, exec).ok()?;
        exec = Arc::new(proj_exec);
    }
    if let Some(computed_exprs) = outer_computed {
        let proj_exec = ProjectionExec::try_new(computed_exprs, exec).ok()?;
        exec = Arc::new(proj_exec);
    }
    if *exec.schema() != **output.out_schema {
        return None;
    }
    Some(exec)
}

/// Builds final outer `ProjectionExpr` items over `reduced_schema`.
fn build_fd_reconstruct_exprs(
    final_agg_indices: &[usize],
    out_schema: &SchemaRef,
    reduced_schema: &SchemaRef,
    out_to_reduced_col: &[Option<usize>],
    orig_to_reduced: &[Option<usize>],
    eliminated_comps: &[Option<(usize, TwoPassComputedGroupCol)>],
    kept_group_out_idx: &[Option<usize>],
) -> Option<Vec<ProjectionExpr>> {
    let mut exprs = Vec::with_capacity(final_agg_indices.len());
    for (out_idx, &agg_idx) in final_agg_indices.iter().enumerate() {
        let out_name = out_schema.field(out_idx).name().clone();
        if let Some(r_out) = out_to_reduced_col[out_idx] {
            let src_name = reduced_schema.field(r_out).name().clone();
            exprs.push(ProjectionExpr::new(
                Arc::new(Column::new(&src_name, r_out)),
                out_name,
            ));
        } else {
            let (base_orig, comp) = eliminated_comps.get(agg_idx)?.as_ref()?;
            let base_reduced = orig_to_reduced[*base_orig]?;
            let base_r_out = kept_group_out_idx[base_reduced]?;
            let base_name = reduced_schema.field(base_r_out).name();
            let expr = rewrite_column_expr(&comp.expr, base_name, base_r_out)?;
            exprs.push(ProjectionExpr::new(expr, out_name));
        }
    }
    Some(exprs)
}

/// Remaps sort expressions onto `reduced_schema` when preserved across trimming.
fn remap_fd_sort_exprs(
    sort_exprs: &LexOrdering,
    between_proj: Option<&[usize]>,
    final_agg_indices: &[usize],
    out_to_reduced_col: &[Option<usize>],
    reduced_schema: &SchemaRef,
) -> Vec<PhysicalSortExpr> {
    let mut remapped = Vec::with_capacity(sort_exprs.len());
    for se in sort_exprs {
        if let Some(agg_col) = map_two_pass_sort_col_slice(se, between_proj)
            && let Some(orig_out_pos) = final_agg_indices.iter().position(|&c| c == agg_col)
            && let Some(r_out) = out_to_reduced_col[orig_out_pos]
        {
            remapped.push(PhysicalSortExpr::new(
                Arc::new(Column::new(reduced_schema.field(r_out).name(), r_out)),
                se.options,
            ));
        } else {
            break;
        }
    }
    remapped
}
