//! Shared Vortex leaf-matching, projection composition, and exact-statistics
//! helpers reused by `fused/planner` and `aggregate_exec/planner`.

use std::any::Any;
use std::sync::Arc;

use arrow::datatypes::{DataType, SchemaRef};
use datafusion::common::stats::{Precision, Statistics};
use datafusion::common::tree_node::{Transformed, TreeNode as _, TreeNodeRecursion};
use datafusion::config::ConfigOptions;
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::datasource::source::{DataSource as _, DataSourceExec};
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_expr::aggregate::AggregateFunctionExpr;
use datafusion::physical_expr::expressions::{CastExpr, Column, Literal};
use datafusion::physical_expr_common::physical_expr::is_volatile;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec;
use datafusion::physical_plan::filter::FilterExec;
use datafusion::physical_plan::filter_pushdown::PushedDown;
use datafusion::physical_plan::projection::ProjectionExec;
use datafusion::physical_plan::repartition::RepartitionExec;
use datafusion::scalar::ScalarValue;
use vortex_datafusion::VortexSource;

/// Peels fetch-free `CoalescePartitionsExec` and `RepartitionExec` exchange wrappers
/// between `Partial` and `Final` aggregate stages or above a Vortex leaf.
#[must_use]
pub(crate) fn peel_exchange(mut plan: &Arc<dyn ExecutionPlan>) -> &Arc<dyn ExecutionPlan> {
    loop {
        if let Some(c) = plan.downcast_ref::<CoalescePartitionsExec>()
            && c.fetch().is_none()
        {
            plan = c.input();
        } else if let Some(r) = plan.downcast_ref::<RepartitionExec>() {
            plan = r.input();
        } else {
            return plan;
        }
    }
}

/// One output column of a matched Vortex leaf (either a raw scan column or a
/// non-volatile expression already composed onto the raw scan schema).
#[derive(Clone)]
pub(crate) enum LeafCol {
    /// Direct raw scan column index in `raw_schema`.
    Scan(usize),
    /// Non-volatile expression referencing raw scan columns `0..raw_schema.fields().len()`.
    Expr(Arc<dyn PhysicalExpr>),
}

/// Matched leaf Vortex scan and optional non-volatile `ProjectionExec` /
/// pushable `FilterExec` chain.
pub(crate) struct MatchedLeaf {
    /// Underlying DataFusion file scan configuration for the Vortex leaf.
    pub(crate) file_scan_config: FileScanConfig,
    /// Cloned `VortexSource` carrying any pushed-down predicates.
    pub(crate) vortex_source: Arc<VortexSource>,
    /// Raw Arrow schema emitted by `DataSourceExec(VortexSource)`.
    pub(crate) raw_schema: SchemaRef,
    /// Optional projected scan-level statistics from `StatisticsContext::compute`.
    pub(crate) scan_stats: Option<Arc<Statistics>>,
    /// Per-column mapping from aggregate input column index to `LeafCol`.
    pub(crate) cols: Vec<LeafCol>,
    /// Schema seen by the aggregate (after optional `ProjectionExec` / `FilterExec`).
    pub(crate) input_schema: SchemaRef,
}

/// Options controlling optional passes during [`match_vortex_leaf_with`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct LeafMatchOptions {
    /// When `true`, attempts to push intermediate `FilterExec` predicates into
    /// the underlying `VortexSource` via `FileScanConfig::try_pushdown_filters`.
    pub(crate) push_filters: bool,
    /// When `true`, computes scan-level [`Statistics`] on the matched
    /// `DataSourceExec`.
    pub(crate) compute_stats: bool,
}

/// Composes `expr` (expressed over `leaf.input_schema`) down onto `leaf.raw_schema`
/// by substituting every `Column(i)` with `leaf.cols[i]`, rejecting volatile expressions.
pub(crate) fn compose_expr_onto_raw(
    expr: &Arc<dyn PhysicalExpr>,
    leaf: &MatchedLeaf,
) -> Option<Arc<dyn PhysicalExpr>> {
    if is_volatile(expr) {
        return None;
    }
    Arc::clone(expr)
        .transform_down(|node| {
            if let Some(col) = (node.as_ref() as &dyn Any).downcast_ref::<Column>() {
                let leaf_col = leaf.cols.get(col.index()).ok_or_else(|| {
                    datafusion::error::DataFusionError::Plan("column out of bounds".to_owned())
                })?;
                let replacement: Arc<dyn PhysicalExpr> = match leaf_col {
                    LeafCol::Scan(scan_idx) => {
                        let f = leaf.raw_schema.field(*scan_idx);
                        Arc::new(Column::new(f.name(), *scan_idx))
                    }
                    LeafCol::Expr(inner) => Arc::clone(inner),
                };
                return Ok(Transformed::new(replacement, true, TreeNodeRecursion::Jump));
            }
            Ok(Transformed::no(node))
        })
        .ok()
        .map(|t| t.data)
}

/// Matches `DataSourceExec(VortexSource)` beneath optional exchange wrappers,
/// non-volatile `ProjectionExec` layers, and (when `opts.push_filters` is set)
/// pushable `FilterExec` layers.
pub(crate) fn match_vortex_leaf_with(
    plan: &Arc<dyn ExecutionPlan>,
    opts: LeafMatchOptions,
) -> Option<MatchedLeaf> {
    let plan = peel_exchange(plan);
    if let Some(proj) = plan.downcast_ref::<ProjectionExec>() {
        let inner = match_vortex_leaf_with(proj.input(), opts)?;
        let mut cols = Vec::with_capacity(proj.expr().len());
        for pexpr in proj.expr() {
            let composed = compose_expr_onto_raw(&pexpr.expr, &inner)?;
            if let Some(col) = (composed.as_ref() as &dyn Any).downcast_ref::<Column>() {
                cols.push(LeafCol::Scan(col.index()));
            } else {
                cols.push(LeafCol::Expr(composed));
            }
        }
        return Some(MatchedLeaf {
            file_scan_config: inner.file_scan_config,
            vortex_source: inner.vortex_source,
            raw_schema: inner.raw_schema,
            scan_stats: inner.scan_stats,
            cols,
            input_schema: proj.schema(),
        });
    }
    if opts.push_filters
        && let Some(filter) = plan.downcast_ref::<FilterExec>()
    {
        let inner = match_vortex_leaf_with(filter.input(), opts)?;
        let composed_pred = compose_expr_onto_raw(filter.predicate(), &inner)?;
        let prop = inner
            .file_scan_config
            .try_pushdown_filters(vec![composed_pred], &ConfigOptions::default())
            .ok()?;
        if !prop.filters.iter().all(|p| matches!(p, PushedDown::Yes)) {
            return None;
        }
        let updated_ds = prop.updated_node?;
        let updated_fsc = updated_ds.downcast_ref::<FileScanConfig>()?.clone();
        let updated_vs = Arc::new(
            updated_fsc
                .file_source()
                .downcast_ref::<VortexSource>()?
                .clone(),
        );
        let cols = if let Some(proj_indices) = filter.projection() {
            let mut out = Vec::with_capacity(proj_indices.len());
            for &idx in proj_indices.iter() {
                out.push(inner.cols.get(idx)?.clone());
            }
            out
        } else {
            inner.cols
        };
        return Some(MatchedLeaf {
            file_scan_config: updated_fsc,
            vortex_source: updated_vs,
            raw_schema: inner.raw_schema,
            scan_stats: inner.scan_stats,
            cols,
            input_schema: filter.schema(),
        });
    }
    let ds = plan.downcast_ref::<DataSourceExec>()?;
    let fsc = ds.data_source().downcast_ref::<FileScanConfig>()?;
    let vs = fsc.file_source().downcast_ref::<VortexSource>()?;
    let schema = ds.schema();
    let scan_stats = if opts.compute_stats {
        datafusion::physical_plan::StatisticsContext::default()
            .compute(
                plan.as_ref(),
                &datafusion::physical_plan::StatisticsArgs::default(),
            )
            .ok()
    } else {
        None
    };
    let cols = (0..schema.fields().len()).map(LeafCol::Scan).collect();
    Some(MatchedLeaf {
        file_scan_config: fsc.clone(),
        vortex_source: Arc::new(vs.clone()),
        raw_schema: Arc::clone(&schema),
        scan_stats,
        cols,
        input_schema: schema,
    })
}

/// Resolves `scan_col_idx` (an index into the projected `DataSourceExec`
/// `raw_schema`) to its exact physical column index in `config.file_schema()`,
/// returning `None` if `scan_col_idx` comes from a pushed non-column
/// expression, a partition column, or has a mismatched [`DataType`].
pub(crate) fn resolve_file_schema_col_idx(
    config: &FileScanConfig,
    raw_schema: &SchemaRef,
    scan_col_idx: usize,
) -> Option<usize> {
    let file_schema = config.file_schema();
    let raw_field = raw_schema.fields().get(scan_col_idx)?;
    let file_col_idx = match config.file_source().projection() {
        None => scan_col_idx,
        Some(proj) => {
            let pexpr = proj.as_ref().get(scan_col_idx)?;
            let col = (pexpr.expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
            col.index()
        }
    };
    let file_field = file_schema.fields().get(file_col_idx)?;
    (file_field.data_type() == raw_field.data_type()).then_some(file_col_idx)
}

/// Returns `true` iff `scan_col_idx` is statically proven to contain zero
/// `NULL`s, either via projected scan-level `Precision::Exact(0)` statistics
/// (e.g. verified Vortex footer stats on `FileScanConfig`) or via every
/// `PartitionedFile` in non-empty `config.file_groups` carrying
/// `Precision::Exact(0)` for the matching `file_schema` column.
pub(crate) fn scan_col_has_exact_zero_nulls(
    config: &FileScanConfig,
    raw_schema: &SchemaRef,
    scan_stats: Option<&Statistics>,
    scan_col_idx: usize,
) -> bool {
    if let Some(stats) = scan_stats
        && stats.column_statistics.len() == raw_schema.fields().len()
        && stats.column_statistics[scan_col_idx].null_count == Precision::Exact(0)
    {
        return true;
    }
    let Some(file_col_idx) = resolve_file_schema_col_idx(config, raw_schema, scan_col_idx) else {
        return false;
    };
    let expected_cols = config.file_schema().fields().len();
    let mut saw_file = false;
    for group in &config.file_groups {
        for file in group.files() {
            saw_file = true;
            let exact_zero = file.statistics.as_ref().is_some_and(|stats| {
                stats.column_statistics.len() == expected_cols
                    && stats.column_statistics[file_col_idx].null_count == Precision::Exact(0)
            });
            if !exact_zero {
                return false;
            }
        }
    }
    saw_file
}

/// Returns exact `(min, max)` `i64` bounds for `scan_col_idx` when statically
/// proven by projected scan-level `Precision::Exact` statistics or by every
/// `PartitionedFile` in non-empty `config.file_groups` carrying
/// `Precision::Exact` min/max values for the matching `file_schema` column.
pub(crate) fn scan_col_exact_i64_bounds(
    config: &FileScanConfig,
    raw_schema: &SchemaRef,
    scan_stats: Option<&Statistics>,
    scan_col_idx: usize,
) -> Option<(i64, i64)> {
    if let Some(stats) = scan_stats
        && stats.column_statistics.len() == raw_schema.fields().len()
        && let (Precision::Exact(min_sv), Precision::Exact(max_sv)) = (
            &stats.column_statistics[scan_col_idx].min_value,
            &stats.column_statistics[scan_col_idx].max_value,
        )
        && let (Some(min_v), Some(max_v)) =
            (scalar_as_exact_i64(min_sv), scalar_as_exact_i64(max_sv))
        && min_v <= max_v
    {
        return Some((min_v, max_v));
    }
    let file_col_idx = resolve_file_schema_col_idx(config, raw_schema, scan_col_idx)?;
    let expected_cols = config.file_schema().fields().len();
    let mut overall_min = i64::MAX;
    let mut overall_max = i64::MIN;
    let mut saw_file = false;
    for group in &config.file_groups {
        for file in group.files() {
            saw_file = true;
            let stats = file.statistics.as_ref()?;
            if stats.column_statistics.len() != expected_cols {
                return None;
            }
            let cs = &stats.column_statistics[file_col_idx];
            let (Precision::Exact(min_sv), Precision::Exact(max_sv)) =
                (&cs.min_value, &cs.max_value)
            else {
                return None;
            };
            let min_v = scalar_as_exact_i64(min_sv)?;
            let max_v = scalar_as_exact_i64(max_sv)?;
            if min_v > max_v {
                return None;
            }
            overall_min = overall_min.min(min_v);
            overall_max = overall_max.max(max_v);
        }
    }
    saw_file.then_some((overall_min, overall_max))
}

/// Extracts an exact `i64` from an integer `ScalarValue`, returning `None` for
/// nulls, non-integers, or unsigned `u64` values exceeding `i64::MAX`.
fn scalar_as_exact_i64(sv: &ScalarValue) -> Option<i64> {
    match sv {
        ScalarValue::Int8(Some(v)) => Some(i64::from(*v)),
        ScalarValue::Int16(Some(v)) => Some(i64::from(*v)),
        ScalarValue::Int32(Some(v)) | ScalarValue::Date32(Some(v)) => Some(i64::from(*v)),
        ScalarValue::Int64(Some(v)) | ScalarValue::Date64(Some(v)) => Some(*v),
        ScalarValue::UInt8(Some(v)) => Some(i64::from(*v)),
        ScalarValue::UInt16(Some(v)) => Some(i64::from(*v)),
        ScalarValue::UInt32(Some(v)) => Some(i64::from(*v)),
        ScalarValue::UInt64(Some(v)) => i64::try_from(*v).ok(),
        _ => None,
    }
}

/// Returns `true` when `aggr` is `COUNT(*)` (or `COUNT(<non-null literal>)`).
#[must_use]
pub(crate) fn is_count_star_aggr(aggr: &Arc<AggregateFunctionExpr>) -> bool {
    if aggr.fun().name() != "count" {
        return false;
    }
    let args = aggr.expressions();
    if args.is_empty() {
        return true;
    }
    args.len() == 1
        && (args[0].as_ref() as &dyn Any)
            .downcast_ref::<Literal>()
            .is_some_and(|lit| !lit.value().is_null())
}

/// Unwraps a strictly lossless same-family widening [`CastExpr`] around any
/// non-volatile expression so `SUM`/`AVG` preserve native narrow scatter widths
/// (`Int16 -> ScatterColKind::I16`, etc.) without unwrapping lossy casts.
pub(crate) fn unwrap_lossless_numeric_expr(
    expr: &Arc<dyn PhysicalExpr>,
    input_schema: &SchemaRef,
    agg_output_type: &DataType,
) -> Arc<dyn PhysicalExpr> {
    if let Some(cast) = (expr.as_ref() as &dyn Any).downcast_ref::<CastExpr>()
        && let Ok(src_dt) = cast.expr().data_type(input_schema)
    {
        let lossless = match cast.cast_type() {
            DataType::Int64 => matches!(
                src_dt,
                DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64
            ),
            DataType::UInt64 => matches!(
                src_dt,
                DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64
            ),
            DataType::Float64 => {
                *agg_output_type == DataType::Float64 && is_numeric_agg_input(&src_dt)
            }
            _ => false,
        };
        if lossless {
            return Arc::clone(cast.expr());
        }
    }
    Arc::clone(expr)
}

/// Interns `scan_col` into `needed`, returning its projected column index.
#[inline]
pub(crate) fn intern_col(needed: &mut Vec<usize>, scan_col: usize) -> usize {
    if let Some(pos) = needed.iter().position(|&c| c == scan_col) {
        pos
    } else {
        let pos = needed.len();
        needed.push(scan_col);
        pos
    }
}

/// Returns `true` when `dt` is a supported numeric input for `SUM`/`AVG`.
#[inline]
#[must_use]
pub(crate) const fn is_numeric_agg_input(dt: &DataType) -> bool {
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
            | DataType::Float32
            | DataType::Float64
    )
}

/// Returns `true` when `dt` is a supported numeric/date/timestamp type for `MIN`/`MAX`.
#[inline]
#[must_use]
pub(crate) const fn is_minmax_numeric_type(dt: &DataType) -> bool {
    is_numeric_agg_input(dt)
        || matches!(
            dt,
            DataType::Date32 | DataType::Date64 | DataType::Timestamp(_, _)
        )
}
