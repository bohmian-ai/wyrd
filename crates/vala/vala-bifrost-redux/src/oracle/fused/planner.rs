//! Top-down physical plan matcher for `oracle/fused/`.
//!
//! [`fuse_vortex_plans`] fuses eligible zero-group-key scalar
//! `COUNT`/`SUM`/`AVG`/`MIN`/`MAX` aggregates over Vortex scans into
//! [`FusedScalarAggregateExec`] (across `Single`, `Partial`, and `Final`
//! modes), then delegates unreplaced shapes (grouped, dictionary, distinct,
//! Top-K, and unordered limit) to `oracle::vortex_engine::planner::fuse_vortex_plans`
//! until Journeys 3.3–3.6 retire them.

use std::any::Any;
use std::sync::Arc;

use arrow::datatypes::{DataType, FieldRef, SchemaRef};
use datafusion::common::tree_node::{Transformed, TreeNode as _, TreeNodeRecursion};
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::datasource::source::DataSourceExec;
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_expr::expressions::{CastExpr, Column, Literal};
use datafusion::physical_expr_common::physical_expr::is_volatile;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode};
use datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec;
use datafusion::physical_plan::execution_plan::{ChildrenPropertiesMode, ReplaceChildrenOptions};
use datafusion::physical_plan::projection::ProjectionExec;
use datafusion::physical_plan::repartition::RepartitionExec;
use vortex_datafusion::VortexSource;

use super::aggregate_exec::FusedScalarAggregateExec;
use super::dictionary::countwalk::DictGroupAggKind;
use super::grouped_exec::{FusedDictGroupExec, FusedDictGroupSpec};
use super::keys::is_supported_group_key_type;
use super::spec::{AggregateOutputMode, FusedScalarSpec, ScalarAggKind};

/// Rewrites eligible Vortex-backed physical subtrees in `plan`.
///
/// Zero-group-key scalar `COUNT`/`SUM`/`AVG`/`MIN`/`MAX` subtrees are fused
/// into [`FusedScalarAggregateExec`]. Any remaining unreplaced shapes (grouped,
/// dictionary, `COUNT(DISTINCT)`, Top-K, unordered limit) are delegated to
/// `oracle::vortex_engine::planner::fuse_vortex_plans`.
#[must_use]
pub(crate) fn fuse_vortex_plans(plan: Arc<dyn ExecutionPlan>) -> Arc<dyn ExecutionPlan> {
    let scalar_fused = rewrite_scalar_plans(plan, false);
    crate::oracle::vortex_engine::planner::fuse_vortex_plans(scalar_fused)
}

/// Rewrites eligible Vortex-backed physical subtrees on a distributed Oracle
/// worker, preserving the pre-order node count of each replaced subtree so
/// `datafusion-distributed` stage metric folding aligns with the leader's
/// serialized stage plan.
#[must_use]
pub(crate) fn fuse_worker_vortex_plans(plan: Arc<dyn ExecutionPlan>) -> Arc<dyn ExecutionPlan> {
    rewrite_scalar_plans(plan, true)
}

/// Recursively walks `node` top-down, replacing every eligible zero-group-key
/// scalar `AggregateExec` subtree with [`FusedScalarAggregateExec`] and every
/// eligible single-column string / dictionary-derived grouped `AggregateExec`
/// subtree with [`FusedDictGroupExec`].
fn rewrite_scalar_plans(
    node: Arc<dyn ExecutionPlan>,
    preserve_metric_topology: bool,
) -> Arc<dyn ExecutionPlan> {
    if let Some(agg) = node.downcast_ref::<AggregateExec>() {
        if let Some(fused) = try_fuse_scalar_aggregate(agg, preserve_metric_topology) {
            return fused;
        }
        if let Some(fused) = try_fuse_dict_group_aggregate(agg, preserve_metric_topology) {
            return fused;
        }
    }
    let children = node.children();
    if children.is_empty() {
        return node;
    }
    let mut changed = false;
    let mut new_children = Vec::with_capacity(children.len());
    for child in children {
        let rewritten = rewrite_scalar_plans(Arc::clone(child), preserve_metric_topology);
        if !Arc::ptr_eq(&rewritten, child) {
            changed = true;
        }
        new_children.push(rewritten);
    }
    if changed {
        node.clone()
            .replace_children(
                new_children,
                ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute),
            )
            .unwrap_or(node)
    } else {
        node
    }
}

/// Peels pass-through `CoalescePartitionsExec` and `RepartitionExec` exchange
/// nodes between `Final`/`Partial` aggregate stages or above a Vortex leaf.
fn peel_exchange(mut plan: &Arc<dyn ExecutionPlan>) -> &Arc<dyn ExecutionPlan> {
    loop {
        if let Some(c) = plan.downcast_ref::<CoalescePartitionsExec>() {
            plan = c.input();
        } else if let Some(r) = plan.downcast_ref::<RepartitionExec>() {
            plan = r.input();
        } else {
            return plan;
        }
    }
}

/// Returns `true` when `agg` carries clauses unsupported by
/// [`FusedScalarAggregateExec`] (`FILTER`, `LIMIT`/`fetch`, `GROUPING SETS`,
/// `DISTINCT`, or `ORDER BY` inside aggregates).
fn has_unsupported_scalar_clauses(agg: &AggregateExec) -> bool {
    if agg.fetch().is_some()
        || !agg.group_expr().is_empty()
        || agg.filter_expr().iter().any(Option::is_some)
        || agg
            .aggr_expr()
            .iter()
            .any(|a| a.is_distinct() || !a.order_bys().is_empty())
    {
        return true;
    }
    false
}

/// One output column of a matched Vortex leaf (either a direct raw scan column
/// or a non-volatile expression composed onto the raw scan schema).
#[derive(Clone)]
enum LeafCol {
    /// Direct raw scan column index in `raw_schema`.
    Scan(usize),
    /// Non-volatile expression referencing raw scan columns.
    Expr(Arc<dyn PhysicalExpr>),
}

/// Matched `DataSourceExec(VortexSource)` leaf with optional `ProjectionExec`
/// chain composed onto the raw scan schema.
struct MatchedLeaf {
    file_scan_config: FileScanConfig,
    vortex_source: Arc<VortexSource>,
    raw_schema: SchemaRef,
    cols: Vec<LeafCol>,
}

/// Composes `expr` (expressed over `leaf.input_schema`) down onto
/// `leaf.raw_schema`, rejecting volatile expressions.
fn compose_expr_onto_raw(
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

/// Matches a `DataSourceExec(VortexSource)` leaf beneath optional
/// `ProjectionExec` and exchange layers.
fn match_vortex_leaf(plan: &Arc<dyn ExecutionPlan>) -> Option<MatchedLeaf> {
    let plan = peel_exchange(plan);
    if let Some(proj) = plan.downcast_ref::<ProjectionExec>() {
        let inner = match_vortex_leaf(proj.input())?;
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
            cols,
        });
    }
    let ds = plan.downcast_ref::<DataSourceExec>()?;
    let fsc = ds.data_source().downcast_ref::<FileScanConfig>()?;
    let vs = fsc.file_source().downcast_ref::<VortexSource>()?;
    let schema = ds.schema();
    let cols = (0..schema.fields().len()).map(LeafCol::Scan).collect();
    Some(MatchedLeaf {
        file_scan_config: fsc.clone(),
        vortex_source: Arc::new(vs.clone()),
        raw_schema: schema,
        cols,
    })
}

/// Attempts to fuse a zero-group-key scalar `AggregateExec` (`Single`,
/// `Partial`, or `Final` over `Partial`) into [`FusedScalarAggregateExec`].
fn try_fuse_scalar_aggregate(
    outer: &AggregateExec,
    preserve_metric_topology: bool,
) -> Option<Arc<dyn ExecutionPlan>> {
    if has_unsupported_scalar_clauses(outer) {
        return None;
    }

    let (output_mode, bottom_agg) = match outer.mode() {
        AggregateMode::Final | AggregateMode::FinalPartitioned => {
            let child = peel_exchange(outer.input());
            let partial = child.downcast_ref::<AggregateExec>()?;
            if *partial.mode() != AggregateMode::Partial || has_unsupported_scalar_clauses(partial)
            {
                return None;
            }
            (AggregateOutputMode::Final, partial)
        }
        AggregateMode::Single | AggregateMode::SinglePartitioned => {
            (AggregateOutputMode::Single, outer)
        }
        AggregateMode::Partial => (AggregateOutputMode::Partial, outer),
        AggregateMode::PartialReduce => return None,
    };

    if bottom_agg.aggr_expr().is_empty() {
        return None;
    }

    let leaf = match_vortex_leaf(bottom_agg.input())?;

    let mut needed_scan_cols: Vec<usize> = Vec::new();
    let mut aggs: Vec<ScalarAggKind> = Vec::with_capacity(bottom_agg.aggr_expr().len());
    for aggr_expr in bottom_agg.aggr_expr() {
        let kind = match_scalar_aggr(aggr_expr, &leaf, &mut needed_scan_cols)?;
        aggs.push(kind);
    }

    // Verify exact output schema column count (and exact DataTypes in Partial mode).
    let expected_cols: usize = aggs.iter().map(|a| a.output_col_count(output_mode)).sum();
    let out_schema = outer.schema();
    if expected_cols != out_schema.fields().len() {
        return None;
    }
    if output_mode.is_partial() {
        let mut expected_types = Vec::with_capacity(expected_cols);
        for agg in &aggs {
            expected_types.extend(agg.partial_state_types());
        }
        if !expected_types
            .iter()
            .zip(out_schema.fields())
            .all(|(exp, actual)| exp == actual.data_type())
        {
            return None;
        }
    }

    let col_to_aggs = FusedScalarSpec::build_col_to_aggs(needed_scan_cols.len(), &aggs);
    let has_filter = leaf.vortex_source.predicate().is_some();

    let exec = FusedScalarAggregateExec::from_spec(FusedScalarSpec {
        file_scan_config: leaf.file_scan_config,
        vortex_source: leaf.vortex_source,
        needed_scan_cols,
        col_to_aggs,
        aggs,
        output_mode,
        output_schema: out_schema,
        has_filter,
    });
    let exec = if preserve_metric_topology {
        exec.with_metric_topology_child(Arc::clone(outer.input()))
    } else {
        exec
    };
    Some(Arc::new(exec))
}

/// Returns `true` when `agg` carries clauses unsupported by
/// [`FusedDictGroupExec`] (`FILTER`, `LIMIT`/`fetch`, `GROUPING SETS`,
/// `DISTINCT`, or `ORDER BY` inside aggregates).
fn has_unsupported_dict_group_clauses(agg: &AggregateExec) -> bool {
    if agg.fetch().is_some()
        || agg.group_expr().expr().len() != 1
        || agg.group_expr().groups().len() > 1
        || agg.filter_expr().iter().any(Option::is_some)
        || agg
            .aggr_expr()
            .iter()
            .any(|a| a.is_distinct() || !a.order_bys().is_empty())
    {
        return true;
    }
    false
}

/// Extracts the single raw scan column referenced by `expr` (if it references
/// exactly one column) and rewrites `expr` to reference `Column(0)` of a
/// 1-column schema. Returns `(scan_col_idx, rewritten_opt)` where
/// `rewritten_opt` is `None` when `expr` is directly `Column(scan_col_idx)`.
fn extract_single_source_col_expr(
    expr: &Arc<dyn PhysicalExpr>,
    raw_schema: &SchemaRef,
) -> Option<(usize, Option<Arc<dyn PhysicalExpr>>)> {
    let mut single_col: Option<usize> = None;
    let mut multiple_cols = false;
    expr.apply(|node| {
        if let Some(col) = (node.as_ref() as &dyn Any).downcast_ref::<Column>() {
            match single_col {
                None => single_col = Some(col.index()),
                Some(prev) if prev == col.index() => {}
                Some(_) => {
                    multiple_cols = true;
                    return Ok(TreeNodeRecursion::Stop);
                }
            }
        }
        Ok(TreeNodeRecursion::Continue)
    })
    .ok()?;
    if multiple_cols {
        return None;
    }
    let scan_idx = single_col?;
    if (expr.as_ref() as &dyn Any)
        .downcast_ref::<Column>()
        .is_some()
    {
        return Some((scan_idx, None));
    }
    let col_name = raw_schema.field(scan_idx).name().clone();
    let rewritten = Arc::clone(expr)
        .transform_down(|node| {
            if (node.as_ref() as &dyn Any)
                .downcast_ref::<Column>()
                .is_some()
            {
                let replacement: Arc<dyn PhysicalExpr> = Arc::new(Column::new(&col_name, 0));
                return Ok(Transformed::new(replacement, true, TreeNodeRecursion::Jump));
            }
            Ok(Transformed::no(node))
        })
        .ok()?
        .data;
    Some((scan_idx, Some(rewritten)))
}

/// Attempts to fuse a single-column string / dictionary-derived grouped
/// `AggregateExec` (`Single`, `Partial`, or `Final` over `Partial`) into
/// [`FusedDictGroupExec`].
fn try_fuse_dict_group_aggregate(
    outer: &AggregateExec,
    preserve_metric_topology: bool,
) -> Option<Arc<dyn ExecutionPlan>> {
    if has_unsupported_dict_group_clauses(outer) {
        return None;
    }

    let (output_mode, bottom_agg) = match outer.mode() {
        AggregateMode::Final | AggregateMode::FinalPartitioned => {
            let child = peel_exchange(outer.input());
            let partial = child.downcast_ref::<AggregateExec>()?;
            if *partial.mode() != AggregateMode::Partial
                || has_unsupported_dict_group_clauses(partial)
            {
                return None;
            }
            (AggregateOutputMode::Final, partial)
        }
        AggregateMode::Single | AggregateMode::SinglePartitioned => {
            (AggregateOutputMode::Single, outer)
        }
        AggregateMode::Partial => (AggregateOutputMode::Partial, outer),
        AggregateMode::PartialReduce => return None,
    };

    let leaf = match_vortex_leaf(bottom_agg.input())?;

    let (group_expr, _) = bottom_agg.group_expr().expr().first()?;
    let composed_key = compose_expr_onto_raw(group_expr, &leaf)?;
    let (source_scan_col, key_expr) =
        extract_single_source_col_expr(&composed_key, &leaf.raw_schema)?;
    let source_field = Arc::new(leaf.raw_schema.field(source_scan_col).clone());
    if !is_str_or_bin_type(source_field.data_type()) {
        return None;
    }

    let out_schema = outer.schema();
    let key_output_type = out_schema.fields().first()?.data_type().clone();
    if !is_supported_group_key_type(&key_output_type) {
        return None;
    }

    let mut aggs = Vec::with_capacity(bottom_agg.aggr_expr().len());
    for aggr_expr in bottom_agg.aggr_expr() {
        let kind = match_dict_group_aggr(aggr_expr, &leaf, source_scan_col)?;
        aggs.push(kind);
    }

    // Verify exact output schema column count and types.
    if 1 + aggs.len() != out_schema.fields().len() {
        return None;
    }
    for (agg, actual_field) in aggs.iter().zip(out_schema.fields().iter().skip(1)) {
        if agg.output_type() != *actual_field.data_type() {
            return None;
        }
    }

    let has_filter = leaf.vortex_source.predicate().is_some();
    let exec = FusedDictGroupExec::from_spec(FusedDictGroupSpec {
        file_scan_config: leaf.file_scan_config,
        vortex_source: leaf.vortex_source,
        source_scan_col,
        source_field,
        key_expr,
        key_output_type,
        aggs,
        output_mode,
        output_schema: out_schema,
        has_filter,
    });
    let exec = if preserve_metric_topology {
        exec.with_metric_topology_child(Arc::clone(outer.input()))
    } else {
        exec
    };
    Some(Arc::new(exec))
}

/// Converts one DataFusion [`AggregateFunctionExpr`] into a
/// [`DictGroupAggKind`] referencing `source_scan_col` (or `COUNT(*)`).
fn match_dict_group_aggr(
    aggr: &Arc<datafusion::physical_expr::aggregate::AggregateFunctionExpr>,
    leaf: &MatchedLeaf,
    source_scan_col: usize,
) -> Option<DictGroupAggKind> {
    let name = aggr.fun().name();
    let args = aggr.expressions();
    match name {
        "count" => {
            if args.is_empty() {
                return Some(DictGroupAggKind::CountStar);
            }
            if args.len() == 1 {
                if let Some(lit) = (args[0].as_ref() as &dyn Any).downcast_ref::<Literal>() {
                    return (!lit.value().is_null()).then_some(DictGroupAggKind::CountStar);
                }
                let composed = compose_expr_onto_raw(&args[0], leaf)?;
                let col = (composed.as_ref() as &dyn Any).downcast_ref::<Column>()?;
                if col.index() == source_scan_col {
                    return Some(DictGroupAggKind::CountSameCol);
                }
            }
            None
        }
        "min" | "max" => {
            if args.len() != 1 {
                return None;
            }
            let composed = compose_expr_onto_raw(&args[0], leaf)?;
            let col = (composed.as_ref() as &dyn Any).downcast_ref::<Column>()?;
            if col.index() != source_scan_col {
                return None;
            }
            let dt = leaf.raw_schema.field(source_scan_col).data_type().clone();
            if !is_str_or_bin_type(&dt) {
                return None;
            }
            Some(if name == "min" {
                DictGroupAggKind::MinSameCol { data_type: dt }
            } else {
                DictGroupAggKind::MaxSameCol { data_type: dt }
            })
        }
        _ => None,
    }
}

/// Resolves `expr` (after optional lossless widening cast unwrap) to a direct
/// raw scan column index in `needed_scan_cols` and its [`FieldRef`].
fn resolve_direct_scan_col(
    expr: &Arc<dyn PhysicalExpr>,
    leaf: &MatchedLeaf,
    unwrap_for_output: Option<&DataType>,
    needed_scan_cols: &mut Vec<usize>,
) -> Option<(usize, FieldRef)> {
    let composed = compose_expr_onto_raw(expr, leaf)?;
    let target = match unwrap_for_output {
        Some(out_dt) => unwrap_lossless_numeric_expr(&composed, &leaf.raw_schema, out_dt),
        None => composed,
    };
    let col = (target.as_ref() as &dyn Any).downcast_ref::<Column>()?;
    let scan_idx = col.index();
    let field = Arc::new(leaf.raw_schema.field(scan_idx).clone());
    let pos = intern_col(needed_scan_cols, scan_idx);
    Some((pos, field))
}

/// Converts one DataFusion [`AggregateFunctionExpr`] into a [`ScalarAggKind`].
fn match_scalar_aggr(
    aggr: &Arc<datafusion::physical_expr::aggregate::AggregateFunctionExpr>,
    leaf: &MatchedLeaf,
    needed_scan_cols: &mut Vec<usize>,
) -> Option<ScalarAggKind> {
    let name = aggr.fun().name();
    let args = aggr.expressions();

    match name {
        "count" => {
            if args.is_empty() {
                return Some(ScalarAggKind::CountStar);
            }
            if args.len() == 1 {
                if let Some(lit) = (args[0].as_ref() as &dyn Any).downcast_ref::<Literal>() {
                    return (!lit.value().is_null()).then_some(ScalarAggKind::CountStar);
                }
                let (col_idx, field) =
                    resolve_direct_scan_col(&args[0], leaf, None, needed_scan_cols)?;
                return Some(ScalarAggKind::Count {
                    col_idx,
                    input_type: field.data_type().clone(),
                });
            }
            None
        }
        "sum" => {
            if args.len() != 1 {
                return None;
            }
            let output_type = aggr.field().data_type().clone();
            if !matches!(
                output_type,
                DataType::Int64 | DataType::UInt64 | DataType::Float64
            ) {
                return None;
            }
            let (col_idx, field) =
                resolve_direct_scan_col(&args[0], leaf, Some(&output_type), needed_scan_cols)?;
            let input_type = field.data_type().clone();
            if !is_numeric_agg_input(&input_type) {
                return None;
            }
            Some(ScalarAggKind::Sum {
                col_idx,
                input_type,
                output_type,
                input_nullable: field.is_nullable(),
            })
        }
        "avg" => {
            if args.len() != 1 || *aggr.field().data_type() != DataType::Float64 {
                return None;
            }
            let (col_idx, field) = resolve_direct_scan_col(
                &args[0],
                leaf,
                Some(&DataType::Float64),
                needed_scan_cols,
            )?;
            let input_type = field.data_type().clone();
            if !is_numeric_agg_input(&input_type) {
                return None;
            }
            Some(ScalarAggKind::Avg {
                col_idx,
                input_type,
                input_nullable: field.is_nullable(),
            })
        }
        "min" | "max" => {
            if args.len() != 1 {
                return None;
            }
            let (col_idx, field) = resolve_direct_scan_col(&args[0], leaf, None, needed_scan_cols)?;
            let dt = field.data_type().clone();
            if is_str_or_bin_type(&dt) {
                Some(if name == "min" {
                    ScalarAggKind::MinBytes {
                        col_idx,
                        data_type: dt,
                    }
                } else {
                    ScalarAggKind::MaxBytes {
                        col_idx,
                        data_type: dt,
                    }
                })
            } else if is_minmax_numeric_type(&dt) {
                Some(if name == "min" {
                    ScalarAggKind::Min {
                        col_idx,
                        data_type: dt,
                        input_nullable: field.is_nullable(),
                    }
                } else {
                    ScalarAggKind::Max {
                        col_idx,
                        data_type: dt,
                        input_nullable: field.is_nullable(),
                    }
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Unwraps a strictly lossless same-family widening [`CastExpr`] so `SUM`/`AVG`
/// scan the native narrow integer column directly without forcing a DataFusion
/// cast projection.
fn unwrap_lossless_numeric_expr(
    expr: &Arc<dyn PhysicalExpr>,
    schema: &SchemaRef,
    agg_output_type: &DataType,
) -> Arc<dyn PhysicalExpr> {
    if let Some(cast) = (expr.as_ref() as &dyn Any).downcast_ref::<CastExpr>()
        && let Ok(src_dt) = cast.expr().data_type(schema)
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

/// Interns `scan_col` into `needed`, returning its deduplicated position.
#[inline]
fn intern_col(needed: &mut Vec<usize>, scan_col: usize) -> usize {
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
const fn is_numeric_agg_input(dt: &DataType) -> bool {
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

/// Returns `true` when `dt` is a supported numeric, date, or timestamp type
/// for `MIN`/`MAX`.
#[inline]
const fn is_minmax_numeric_type(dt: &DataType) -> bool {
    is_numeric_agg_input(dt)
        || matches!(
            dt,
            DataType::Date32 | DataType::Date64 | DataType::Timestamp(_, _)
        )
}

/// Returns `true` when `dt` is a supported UTF-8 or binary type for `MIN`/`MAX`.
#[inline]
const fn is_str_or_bin_type(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Utf8
            | DataType::Utf8View
            | DataType::LargeUtf8
            | DataType::Binary
            | DataType::BinaryView
            | DataType::LargeBinary
    )
}
