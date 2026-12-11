//! Top-down physical plan matcher for `oracle/fused/`.
//!
//! [`fuse_vortex_plans`] fuses eligible Vortex-backed physical subtrees into
//! `oracle/fused/` operators across Journeys 3.2–3.6:
//! - Journey 3.2: zero-group-key scalar `COUNT`/`SUM`/`AVG`/`MIN`/`MAX` into
//!   [`FusedScalarAggregateExec`].
//! - Journey 3.3: single-column string / dictionary-derived grouped aggregates
//!   into [`FusedDictGroupExec`].
//! - Journey 3.4: exact `COUNT(DISTINCT)` with ordinary aggregate riders into
//!   [`FusedDistinctRidersExec`] (both single-stage `is_distinct()` and
//!   DataFusion's 2-stage `SingleDistinctToGroupBy` lowering).
//! - Journey 3.5: restricted two-pass grouped Top-K (`ORDER BY COUNT(*) DESC
//!   [, scalar ASC|DESC] LIMIT K [OFFSET O]`) into [`FusedTwoPassTopKExec`],
//!   or [`TwoPassDeclinedMarkerExec`] when declined under work diagnostics.
//! - Journey 3.6: ordered row Top-K with late payload gather into
//!   [`VortexTopKScanExec`] and unordered grouped `LIMIT K` into
//!   [`FusedUnorderedLimitExec`].
//!
//! Any remaining unreplaced shapes delegate to
//! `oracle::vortex_engine::planner::fuse_vortex_plans`.

use std::any::Any;
use std::sync::Arc;

use arrow::datatypes::{DataType, FieldRef, SchemaRef};
use datafusion::common::tree_node::{Transformed, TreeNode as _, TreeNodeRecursion};
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::logical_expr::Operator;
use datafusion::physical_expr::expressions::{BinaryExpr, CastExpr, Column, Literal};
use datafusion::physical_expr::{LexOrdering, PhysicalExpr, PhysicalSortExpr, ScalarFunctionExpr};
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode};
use datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec;
use datafusion::physical_plan::execution_plan::{ChildrenPropertiesMode, ReplaceChildrenOptions};
use datafusion::physical_plan::filter::FilterExec;
use datafusion::physical_plan::limit::{GlobalLimitExec, LocalLimitExec};
use datafusion::physical_plan::projection::ProjectionExec;
use datafusion::physical_plan::sorts::sort::SortExec;
use datafusion::physical_plan::sorts::sort_preserving_merge::SortPreservingMergeExec;
use datafusion::scalar::ScalarValue;
use datafusion_distributed::{DistributedExec, NetworkBoundaryExt as _};

use super::admission::{
    DomainCoverage, ExpressionFallibility, HavingClause, PrimaryOrderKind, ScalarKeyMembership,
    SecondaryScalarOrder, TwoPassAdmissionSpec, TwoPassEligibilityInput,
};
use super::aggregate_exec::FusedScalarAggregateExec;
use super::dictionary::countwalk::{
    DictGroupAggKind, DictHavingCountFloor, DictTopKSpec, LengthMetric,
};
use super::distinct::{DistinctColSpec, DistinctValKind, FusedDistinctSpec, RiderColSpec};
use super::distinct_exec::{FusedDistinctRidersExec, FusedDistinctRidersSpec};
use super::grouped_exec::{FusedDictGroupExec, FusedDictGroupSpec};
use super::keys::is_supported_group_key_type;
use super::merge::{DistinctTopKOrderBy, DistinctTopKSpec, RiderKind};
use super::spec::{AggregateOutputMode, FusedScalarSpec, ScalarAggKind};
use super::top_k_scan::VortexTopKScanExec;
use super::two_pass_exec::{
    FusedTwoPassTopKExec, FusedTwoPassTopKSpec, TwoPassDeclinedMarkerExec, TwoPassOutputCol,
    is_supported_two_pass_key_type,
};
use super::unordered_limit_exec::{FusedUnorderedLimitExec, FusedUnorderedLimitSpec};
use super::work_diagnostics_enabled;
use crate::oracle::vortex_engine::key_layout::is_str_or_bin_type;
use crate::oracle::vortex_engine::planner::{
    LeafCol, LeafMatchOptions, MatchedLeaf, compose_expr_onto_raw, intern_col, is_count_star_aggr,
    is_minmax_numeric_type, is_numeric_agg_input, match_vortex_leaf_with, peel_exchange,
    unwrap_lossless_numeric_expr,
};

/// Rewrites eligible Vortex-backed physical subtrees in `plan` into
/// `oracle/fused/` operators across Journeys 3.2–3.6, delegating any remaining
/// unreplaced shapes to `oracle::vortex_engine::planner::fuse_vortex_plans`.
#[must_use]
pub(crate) fn fuse_vortex_plans(plan: Arc<dyn ExecutionPlan>) -> Arc<dyn ExecutionPlan> {
    let fused = rewrite_fused_plans(plan, false);
    if fused.downcast_ref::<DistributedExec>().is_some() || passes_through_network_boundary(&fused)
    {
        return fused;
    }
    crate::oracle::vortex_engine::planner::fuse_vortex_plans(fused)
}

/// Rewrites eligible Vortex-backed physical subtrees on a distributed Oracle
/// worker, preserving the pre-order node count of each replaced subtree so
/// `datafusion-distributed` stage metric folding aligns with the leader's
/// serialized stage plan.
#[must_use]
pub(crate) fn fuse_worker_vortex_plans(plan: Arc<dyn ExecutionPlan>) -> Arc<dyn ExecutionPlan> {
    rewrite_fused_plans(plan, true)
}

/// Recursively walks `node` top-down, replacing every eligible Vortex-backed
/// subtree with its `oracle/fused/` operator.
fn rewrite_fused_plans(
    node: Arc<dyn ExecutionPlan>,
    preserve_metric_topology: bool,
) -> Arc<dyn ExecutionPlan> {
    // Never descend into a distributed remote stage (`NetworkBoundary`). Remote
    // stages are serialized over `vortex_stage_codec` and fused on workers via
    // `fuse_worker_vortex_plans`.
    if node.is_network_boundary() {
        return node;
    }

    // Journey 3.6a: ordered row Top-K with late payload gather (supported on
    // both local plans and distributed workers via `metric_topology_child`).
    if let Some(rewritten) = try_fuse_ordered_top_k_scan(&node, preserve_metric_topology) {
        return rewritten;
    }

    if !preserve_metric_topology {
        // Journey 3.5: restricted two-pass grouped Top-K (or explicit decline marker).
        if let Some(rewritten) = try_fuse_two_pass_top_k(&node) {
            return rewritten;
        }
        // Journey 3.6b: unordered grouped LIMIT K completion.
        if let Some(rewritten) = try_fuse_unordered_grouped_limit(&node) {
            return rewritten;
        }
        // Journey 3.3 Top-K pushdown: `SortExec(ORDER BY count DESC, fetch=N)`
        // over a fused dictionary-group aggregate materializes only `<= N`
        // winning output strings while keeping the outer `SortExec` intact.
        if let Some(rewritten) = try_push_dict_group_top_k(&node) {
            return rewritten;
        }
        // Journey 3.3 HAVING count-floor pushdown: `FilterExec(COUNT(*) > N)`
        // over a completed dictionary-group aggregate prunes non-qualifying
        // groups before materializing keys or deferred extrema while keeping
        // the outer `FilterExec` intact.
        if let Some(rewritten) = try_push_dict_group_having(&node) {
            return rewritten;
        }
        // Journey 3.4 Top-K pushdown: `SortExec(ORDER BY distinct_or_rider, fetch=N)`
        // over a fused distinct+riders aggregate prunes each completed hash
        // partition into a bounded Top-K heap and emits only `<= N` winning rows.
        if let Some(rewritten) = try_push_distinct_top_k(&node) {
            return rewritten;
        }
    }

    if let Some(agg) = node.downcast_ref::<AggregateExec>() {
        // Journey 3.2: zero-group-key scalar aggregates.
        if let Some(fused) = try_fuse_scalar_aggregate(agg, preserve_metric_topology) {
            return fused;
        }
        // Journey 3.3: single-column string / dictionary-derived grouped aggregates.
        if let Some(fused) = try_fuse_dict_group_aggregate(agg, preserve_metric_topology) {
            return fused;
        }
        // Journey 3.4: exact COUNT(DISTINCT) with ordinary aggregate riders.
        if let Some(fused) = try_fuse_distinct_riders_aggregate(agg, preserve_metric_topology) {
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
        let rewritten = rewrite_fused_plans(Arc::clone(child), preserve_metric_topology);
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

/// Matches a `DataSourceExec(VortexSource)` leaf beneath optional
/// `ProjectionExec`, pushable `FilterExec`, and exchange layers.
fn match_vortex_leaf(plan: &Arc<dyn ExecutionPlan>) -> Option<MatchedLeaf> {
    match_vortex_leaf_with(
        plan,
        LeafMatchOptions {
            push_filters: true,
            compute_stats: false,
        },
    )
}

/// Extracts simple column-index projections from `proj` when every projected
/// expression is a direct [`Column`] reference.
fn extract_simple_column_projection(proj: &ProjectionExec) -> Option<Vec<usize>> {
    let mut indices = Vec::with_capacity(proj.expr().len());
    for proj_expr in proj.expr() {
        let col = (proj_expr.expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
        indices.push(col.index());
    }
    (!indices.is_empty()).then_some(indices)
}

/// Composes an outer simple column map `outer_map` through an optional inner
/// map `inner_map`.
fn compose_col_maps(outer_map: &[usize], inner_map: Option<&[usize]>) -> Option<Vec<usize>> {
    match inner_map {
        Some(inner) => {
            let mut out = Vec::with_capacity(outer_map.len());
            for &idx in outer_map {
                out.push(*inner.get(idx)?);
            }
            Some(out)
        }
        None => Some(outer_map.to_vec()),
    }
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
    if leaf.file_scan_config.limit.is_some() {
        return None;
    }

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

    // Verify exact output schema column count and types across Single, Final,
    // and Partial modes (`AvgLengthSameCol` emits `[UInt64, Float64]` in Partial).
    let expected_agg_cols: usize = aggs.iter().map(|a| a.output_col_count(output_mode)).sum();
    if 1 + expected_agg_cols != out_schema.fields().len() {
        return None;
    }
    let mut field_idx = 1_usize;
    for agg in &aggs {
        for exp_dt in agg.output_types(output_mode) {
            if out_schema.field(field_idx).data_type() != &exp_dt {
                return None;
            }
            field_idx += 1;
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

/// Pushes a bounded `ORDER BY count DESC [key ASC/DESC] LIMIT N` bound into a
/// local [`FusedDictGroupExec`] when `node` is a `SortExec(fetch=Some(N))`
/// sitting over an eligible completed (`Single` or `Final`, never `Partial`)
/// dictionary-group `AggregateExec` — peeling optional pass-through exchanges
/// and an optional pure `Column`/`Literal` `ProjectionExec` (such as Q34
/// `SELECT 1, "URL", COUNT(*) AS c`) while remapping sort columns back to the
/// aggregate output schema and preserving the outer `ProjectionExec` and
/// `SortExec` so `OFFSET`, tie-ordering, and schema contracts remain unchanged.
fn try_push_dict_group_top_k(node: &Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>> {
    let sort = node.downcast_ref::<SortExec>()?;
    let limit = sort.fetch()?;
    if limit == 0 {
        return None;
    }

    let sort_exprs = sort.expr();
    if sort_exprs.is_empty() || sort_exprs.len() > 2 {
        return None;
    }

    // Peel optional exchange and optional pure `Column`/`Literal`
    // `ProjectionExec` between `SortExec` and `AggregateExec`. Restricting to
    // pure `Column`/`Literal` projections guarantees pruning losing groups
    // before the projection cannot skip fallible or volatile expressions.
    let after_sort_exchange = peel_exchange(sort.input());
    let (between_proj, agg_candidate) =
        if let Some(proj) = after_sort_exchange.downcast_ref::<ProjectionExec>() {
            let is_pure_col_or_lit = proj.expr().iter().all(|pe| {
                let expr_any = pe.expr.as_ref() as &dyn Any;
                expr_any.downcast_ref::<Column>().is_some()
                    || expr_any.downcast_ref::<Literal>().is_some()
            });
            if !is_pure_col_or_lit {
                return None;
            }
            (
                Some(Arc::clone(after_sort_exchange)),
                peel_exchange(proj.input()),
            )
        } else {
            (None, after_sort_exchange)
        };

    // Map a `SortExec` column index back to `AggregateExec`'s output column
    // index (`0` = single group key, `1..` = aggregate slots).
    let map_sort_col_to_agg = |sort_col_idx: usize| -> Option<usize> {
        match &between_proj {
            Some(proj_plan) => {
                let proj = proj_plan.downcast_ref::<ProjectionExec>()?;
                let proj_expr = proj.expr().get(sort_col_idx)?;
                (proj_expr.expr.as_ref() as &dyn Any)
                    .downcast_ref::<Column>()
                    .map(Column::index)
            }
            None => Some(sort_col_idx),
        }
    };

    // Primary sort key must be a descending count aggregate column (`agg_col >= 1`).
    let primary = sort_exprs.first();
    if !primary.options.descending {
        return None;
    }
    let primary_sort_col = (primary.expr.as_ref() as &dyn Any)
        .downcast_ref::<Column>()?
        .index();
    let primary_agg_col = map_sort_col_to_agg(primary_sort_col)?;
    if primary_agg_col == 0 {
        return None;
    }
    let count_agg_idx = primary_agg_col - 1;

    // Optional secondary sort key must be the single group key (`agg_col == 0`).
    let key_tie_break = if let Some(sec) = sort_exprs.get(1) {
        let sec_sort_col = (sec.expr.as_ref() as &dyn Any)
            .downcast_ref::<Column>()?
            .index();
        let sec_agg_col = map_sort_col_to_agg(sec_sort_col)?;
        if sec_agg_col != 0 {
            return None;
        }
        Some((sec.options.descending, sec.options.nulls_first))
    } else {
        None
    };

    let agg = agg_candidate.downcast_ref::<AggregateExec>()?;
    let fused = try_fuse_dict_group_aggregate(agg, false)?;
    let dict_exec = fused.downcast_ref::<FusedDictGroupExec>()?;
    if !matches!(
        dict_exec.spec().output_mode,
        AggregateOutputMode::Single | AggregateOutputMode::Final
    ) {
        return None;
    }
    let agg_kind = dict_exec.spec().aggs.get(count_agg_idx)?;
    if !matches!(
        agg_kind,
        DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol
    ) {
        return None;
    }

    let bounded: Arc<dyn ExecutionPlan> =
        Arc::new(dict_exec.with_top_k_cloned(Some(DictTopKSpec {
            limit,
            count_agg_idx,
            key_tie_break,
        })));
    let new_sort_child = if let Some(proj_plan) = between_proj {
        proj_plan
            .replace_children(
                vec![bounded],
                ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute),
            )
            .ok()?
    } else {
        bounded
    };
    node.clone()
        .replace_children(
            vec![new_sort_child],
            ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute),
        )
        .ok()
}

/// Converts an integer literal [`ScalarValue`] from a `COUNT` comparison
/// (`strict_gt = true` for `count > lit` / `lit < count`, `false` for
/// `count >= lit` / `lit <= count`) into an inclusive positive `min_count`
/// floor, returning `None` for non-positive, non-integer, or overflowing
/// literals.
fn scalar_to_having_min_count(val: &ScalarValue, strict_gt: bool) -> Option<u64> {
    let signed: Option<i64> = match val {
        ScalarValue::Int8(Some(v)) => Some(i64::from(*v)),
        ScalarValue::Int16(Some(v)) => Some(i64::from(*v)),
        ScalarValue::Int32(Some(v)) => Some(i64::from(*v)),
        ScalarValue::Int64(Some(v)) => Some(*v),
        _ => None,
    };
    if let Some(v) = signed {
        if strict_gt {
            if v < 0 {
                return None;
            }
            return u64::try_from(v).ok()?.checked_add(1);
        }
        if v <= 0 {
            return None;
        }
        return u64::try_from(v).ok();
    }
    let unsigned: Option<u64> = match val {
        ScalarValue::UInt8(Some(v)) => Some(u64::from(*v)),
        ScalarValue::UInt16(Some(v)) => Some(u64::from(*v)),
        ScalarValue::UInt32(Some(v)) => Some(u64::from(*v)),
        ScalarValue::UInt64(Some(v)) => Some(*v),
        _ => None,
    };
    let u = unsigned?;
    if strict_gt {
        u.checked_add(1)
    } else if u == 0 {
        None
    } else {
        Some(u)
    }
}

/// Walks top-level `AND` conjuncts of `expr` and extracts the strongest
/// inclusive `COUNT` lower bound (`DictHavingCountFloor`) referencing a
/// `CountStar` / `CountSameCol` aggregate in `aggs`.
fn extract_having_count_floor(
    expr: &Arc<dyn PhysicalExpr>,
    aggs: &[DictGroupAggKind],
) -> Option<DictHavingCountFloor> {
    let bin = (expr.as_ref() as &dyn Any).downcast_ref::<BinaryExpr>()?;
    if *bin.op() == Operator::And {
        let lhs = extract_having_count_floor(bin.left(), aggs);
        let rhs = extract_having_count_floor(bin.right(), aggs);
        return match (lhs, rhs) {
            (Some(a), Some(b)) => Some(if a.min_count >= b.min_count { a } else { b }),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
    }

    let left_any = bin.left().as_ref() as &dyn Any;
    let right_any = bin.right().as_ref() as &dyn Any;

    let (col_idx, lit_val, strict_gt) = match (
        left_any.downcast_ref::<Column>(),
        bin.op(),
        right_any.downcast_ref::<Literal>(),
    ) {
        (Some(col), Operator::Gt, Some(lit)) => (col.index(), lit.value(), true),
        (Some(col), Operator::GtEq, Some(lit)) => (col.index(), lit.value(), false),
        _ => match (
            left_any.downcast_ref::<Literal>(),
            bin.op(),
            right_any.downcast_ref::<Column>(),
        ) {
            (Some(lit), Operator::Lt, Some(col)) => (col.index(), lit.value(), true),
            (Some(lit), Operator::LtEq, Some(col)) => (col.index(), lit.value(), false),
            _ => return None,
        },
    };

    if col_idx == 0 {
        return None;
    }
    let count_agg_idx = col_idx - 1;
    let agg_kind = aggs.get(count_agg_idx)?;
    if !matches!(
        agg_kind,
        DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol
    ) {
        return None;
    }
    let min_count = scalar_to_having_min_count(lit_val, strict_gt)?;
    Some(DictHavingCountFloor {
        count_agg_idx,
        min_count,
    })
}

/// Pushes a `HAVING COUNT(*) > N` / `>= N` lower bound from a `FilterExec`
/// into a local completed (`Single` or `Final`, never `Partial`)
/// [`FusedDictGroupExec`] sitting directly beneath it (peeling optional
/// pass-through exchanges), while keeping the outer `FilterExec` intact so any
/// additional conjuncts and boundary semantics remain exact.
fn try_push_dict_group_having(node: &Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>> {
    let filter = node.downcast_ref::<FilterExec>()?;
    let agg_candidate = peel_exchange(filter.input());
    let agg = agg_candidate.downcast_ref::<AggregateExec>()?;
    let fused = try_fuse_dict_group_aggregate(agg, false)?;
    let dict_exec = fused.downcast_ref::<FusedDictGroupExec>()?;
    if !matches!(
        dict_exec.spec().output_mode,
        AggregateOutputMode::Single | AggregateOutputMode::Final
    ) {
        return None;
    }
    let floor = extract_having_count_floor(filter.predicate(), &dict_exec.spec().aggs)?;
    let bounded: Arc<dyn ExecutionPlan> = Arc::new(
        FusedDictGroupExec::from_spec((**dict_exec.spec()).clone())
            .with_top_k(dict_exec.top_k())
            .with_having_count_floor(Some(floor)),
    );
    node.clone()
        .replace_children(
            vec![bounded],
            ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute),
        )
        .ok()
}

/// Pushes `SortExec(ORDER BY distinct_count_or_rider [DESC|ASC], fetch = N)`
/// into an eligible [`FusedDistinctRidersExec`] (`Single` or `Final` mode only,
/// never `Partial`) so each completed hash partition reduces immediately into a
/// bounded Top-K heap and only `<= N` winning rows are materialized.
///
/// Traverses optional exchange nodes and an optional pure `Column`/`Literal`
/// `ProjectionExec` between `SortExec` and `AggregateExec`, keeping the outer
/// `ProjectionExec` and `SortExec` intact so `OFFSET`, tie-ordering, and schema
/// contracts remain unchanged.
fn try_push_distinct_top_k(node: &Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>> {
    let sort = node.downcast_ref::<SortExec>()?;
    let limit = sort.fetch()?;
    if limit == 0 {
        return None;
    }

    let sort_exprs = sort.expr();
    if sort_exprs.is_empty() || sort_exprs.len() > 2 {
        return None;
    }

    let after_sort_exchange = peel_exchange(sort.input());
    let (between_proj, agg_candidate) =
        if let Some(proj) = after_sort_exchange.downcast_ref::<ProjectionExec>() {
            let is_pure_col_or_lit = proj.expr().iter().all(|pe| {
                let expr_any = pe.expr.as_ref() as &dyn Any;
                expr_any.downcast_ref::<Column>().is_some()
                    || expr_any.downcast_ref::<Literal>().is_some()
            });
            if !is_pure_col_or_lit {
                return None;
            }
            (
                Some(Arc::clone(after_sort_exchange)),
                peel_exchange(proj.input()),
            )
        } else {
            (None, after_sort_exchange)
        };

    let map_sort_col_to_agg = |sort_col_idx: usize| -> Option<usize> {
        match &between_proj {
            Some(proj_plan) => {
                let proj = proj_plan.downcast_ref::<ProjectionExec>()?;
                let proj_expr = proj.expr().get(sort_col_idx)?;
                (proj_expr.expr.as_ref() as &dyn Any)
                    .downcast_ref::<Column>()
                    .map(Column::index)
            }
            None => Some(sort_col_idx),
        }
    };

    let agg = agg_candidate.downcast_ref::<AggregateExec>()?;
    let fused = try_fuse_distinct_riders_aggregate(agg, false)?;
    let distinct_exec = fused.downcast_ref::<FusedDistinctRidersExec>()?;
    let spec = distinct_exec.spec();
    if !matches!(
        spec.distinct_spec.output_mode,
        AggregateOutputMode::Single | AggregateOutputMode::Final
    ) {
        return None;
    }
    spec.distinct_spec.group_col.as_ref()?;

    let primary = sort_exprs.first();
    let primary_sort_col = (primary.expr.as_ref() as &dyn Any)
        .downcast_ref::<Column>()?
        .index();
    let primary_agg_col = map_sort_col_to_agg(primary_sort_col)?;
    let primary_raw_col = *spec.output_col_remap.get(primary_agg_col)?;
    if primary_raw_col == 0 {
        return None;
    }
    let num_distincts = spec.distinct_spec.distincts.len();
    let order_by = if primary_raw_col <= num_distincts {
        DistinctTopKOrderBy::DistinctCount(primary_raw_col - 1)
    } else {
        let rider_idx = primary_raw_col - 1 - num_distincts;
        if rider_idx >= spec.distinct_spec.riders.len() {
            return None;
        }
        DistinctTopKOrderBy::Rider(rider_idx)
    };

    let key_tie_break = if let Some(sec) = sort_exprs.get(1) {
        let sec_sort_col = (sec.expr.as_ref() as &dyn Any)
            .downcast_ref::<Column>()?
            .index();
        let sec_agg_col = map_sort_col_to_agg(sec_sort_col)?;
        let sec_raw_col = *spec.output_col_remap.get(sec_agg_col)?;
        if sec_raw_col != 0 {
            return None;
        }
        Some((sec.options.descending, sec.options.nulls_first))
    } else {
        None
    };

    let bounded: Arc<dyn ExecutionPlan> =
        Arc::new(distinct_exec.with_top_k_cloned(Some(DistinctTopKSpec {
            limit,
            offset: 0,
            order_by,
            descending: primary.options.descending,
            nulls_first: primary.options.nulls_first,
            key_tie_break,
        })));
    let new_sort_child = if let Some(proj_plan) = between_proj {
        proj_plan
            .replace_children(
                vec![bounded],
                ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute),
            )
            .ok()?
    } else {
        bounded
    };
    node.clone()
        .replace_children(
            vec![new_sort_child],
            ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute),
        )
        .ok()
}

// ---------------------------------------------------------------------------
// Journey 3.4: Exact COUNT(DISTINCT) with ordinary aggregate riders
// ---------------------------------------------------------------------------

/// Returns `true` when `agg` carries clauses unsupported by
/// [`FusedDistinctRidersExec`] (`FILTER`, `LIMIT`/`fetch`, `GROUPING SETS`,
/// `> 1` group column, or `ORDER BY` inside aggregates).
fn has_unsupported_distinct_clauses(agg: &AggregateExec) -> bool {
    agg.fetch().is_some()
        || agg.group_expr().expr().len() > 1
        || agg.group_expr().groups().len() > 1
        || agg.filter_expr().iter().any(Option::is_some)
        || agg.aggr_expr().iter().any(|a| !a.order_bys().is_empty())
}

/// Returns `true` when `dt` is a supported group key type for
/// [`FusedDistinctRidersExec`].
fn is_supported_distinct_group_key_type(dt: &DataType) -> bool {
    let logical = match dt {
        DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
        other => other,
    };
    matches!(
        logical,
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt64
    )
}

/// Matches a single non-distinct aggregate expression into a [`RiderColSpec`].
fn match_distinct_rider_aggr(
    aggr: &Arc<datafusion::physical_expr::aggregate::AggregateFunctionExpr>,
    leaf: &MatchedLeaf,
) -> Option<RiderColSpec> {
    if aggr.is_distinct() || !aggr.order_bys().is_empty() {
        return None;
    }
    let name = aggr.fun().name();
    let args = aggr.expressions();
    match name {
        "count" => {
            if is_count_star_aggr(aggr) {
                return Some(RiderColSpec {
                    col_idx: None,
                    kind: RiderKind::CountStar,
                });
            }
            if args.len() == 1 {
                let composed = compose_expr_onto_raw(&args[0], leaf)?;
                let col = (composed.as_ref() as &dyn Any).downcast_ref::<Column>()?;
                let dt = leaf.raw_schema.field(col.index()).data_type().clone();
                return Some(RiderColSpec {
                    col_idx: Some(col.index()),
                    kind: RiderKind::Count { input_type: dt },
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
            let composed = compose_expr_onto_raw(&args[0], leaf)?;
            let unwrapped = unwrap_lossless_numeric_expr(&composed, &leaf.raw_schema, &output_type);
            let col = (unwrapped.as_ref() as &dyn Any).downcast_ref::<Column>()?;
            let input_type = leaf.raw_schema.field(col.index()).data_type().clone();
            if !is_numeric_agg_input(&input_type) {
                return None;
            }
            Some(RiderColSpec {
                col_idx: Some(col.index()),
                kind: RiderKind::Sum {
                    input_type,
                    output_type,
                },
            })
        }
        "avg" => {
            if args.len() != 1 || *aggr.field().data_type() != DataType::Float64 {
                return None;
            }
            let composed = compose_expr_onto_raw(&args[0], leaf)?;
            let unwrapped =
                unwrap_lossless_numeric_expr(&composed, &leaf.raw_schema, &DataType::Float64);
            let col = (unwrapped.as_ref() as &dyn Any).downcast_ref::<Column>()?;
            let input_type = leaf.raw_schema.field(col.index()).data_type().clone();
            if !is_numeric_agg_input(&input_type) {
                return None;
            }
            Some(RiderColSpec {
                col_idx: Some(col.index()),
                kind: RiderKind::Avg { input_type },
            })
        }
        "min" | "max" => {
            if args.len() != 1 {
                return None;
            }
            let composed = compose_expr_onto_raw(&args[0], leaf)?;
            let col = (composed.as_ref() as &dyn Any).downcast_ref::<Column>()?;
            let dt = leaf.raw_schema.field(col.index()).data_type().clone();
            if !is_minmax_numeric_type(&dt) {
                return None;
            }
            let kind = if name == "min" {
                RiderKind::Min { data_type: dt }
            } else {
                RiderKind::Max { data_type: dt }
            };
            Some(RiderColSpec {
                col_idx: Some(col.index()),
                kind,
            })
        }
        _ => None,
    }
}

/// Builds and validates [`FusedDistinctRidersExec`] from matched distincts,
/// riders, and their original aggregate output positions.
#[expect(
    clippy::too_many_arguments,
    reason = "internal planner helper constructing FusedDistinctRidersExec from matched components"
)]
fn build_fused_distinct_exec(
    leaf: MatchedLeaf,
    group_col: Option<(usize, DataType)>,
    distincts: Vec<DistinctColSpec>,
    riders: Vec<RiderColSpec>,
    rider_empty_is_null: Vec<bool>,
    aggr_slots: &[(bool, usize)],
    output_mode: AggregateOutputMode,
    out_schema: SchemaRef,
    metric_topology_child: Option<Arc<dyn ExecutionPlan>>,
) -> Option<Arc<dyn ExecutionPlan>> {
    if distincts.is_empty() {
        return None;
    }

    // Compute exact column offsets inside `emit_merged_batch` output:
    // `[group_key?, distinct_0..D, rider_0..R (Avg emits 2 cols in Partial)]`.
    let group_offset = usize::from(group_col.is_some());
    let num_distincts = distincts.len();
    let mut rider_col_starts = Vec::with_capacity(riders.len());
    let mut cursor = group_offset + num_distincts;
    for r in &riders {
        rider_col_starts.push(cursor);
        let width = match (&r.kind, output_mode.is_partial()) {
            (RiderKind::Avg { .. }, true) => 2,
            _ => 1,
        };
        cursor += width;
    }

    let mut output_col_remap = Vec::with_capacity(cursor);
    let mut expected_types = Vec::with_capacity(cursor);
    if let Some((_, ref gdt)) = group_col {
        let logical = match gdt {
            DataType::Dictionary(_, val_dt) => val_dt.as_ref().clone(),
            other => other.clone(),
        };
        output_col_remap.push(0);
        expected_types.push(logical);
    }
    for &(is_distinct, idx) in aggr_slots {
        if is_distinct {
            output_col_remap.push(group_offset + idx);
            if output_mode.is_partial() {
                let item_dt = match &distincts[idx].data_type {
                    DataType::Dictionary(_, val_dt) => val_dt.as_ref().clone(),
                    other => other.clone(),
                };
                expected_types.push(DataType::List(Arc::new(arrow::datatypes::Field::new(
                    "item", item_dt, true,
                ))));
            } else {
                expected_types.push(DataType::Int64);
            }
        } else {
            let start = rider_col_starts[idx];
            match &riders[idx].kind {
                RiderKind::CountStar | RiderKind::Count { .. } => {
                    output_col_remap.push(start);
                    expected_types.push(DataType::Int64);
                }
                RiderKind::Sum { output_type, .. } => {
                    output_col_remap.push(start);
                    expected_types.push(output_type.clone());
                }
                RiderKind::Avg { .. } => {
                    if output_mode.is_partial() {
                        output_col_remap.push(start);
                        output_col_remap.push(start + 1);
                        expected_types.push(DataType::UInt64);
                        expected_types.push(DataType::Float64);
                    } else {
                        output_col_remap.push(start);
                        expected_types.push(DataType::Float64);
                    }
                }
                RiderKind::Min { data_type } | RiderKind::Max { data_type } => {
                    output_col_remap.push(start);
                    expected_types.push(data_type.clone());
                }
            }
        }
    }

    if expected_types.len() != out_schema.fields().len() {
        return None;
    }
    for (exp, actual) in expected_types.iter().zip(out_schema.fields()) {
        if exp != actual.data_type() {
            // In Partial mode, DataFusion's List field name/nullability may differ
            // slightly from `Field::new("item", ..)`; check inner item DataType.
            let list_match = match (exp, actual.data_type()) {
                (DataType::List(e_f), DataType::List(a_f)) => e_f.data_type() == a_f.data_type(),
                _ => false,
            };
            if !list_match {
                return None;
            }
        }
    }

    let has_filter = leaf.vortex_source.predicate().is_some();
    let exec = FusedDistinctRidersExec::from_spec(FusedDistinctRidersSpec {
        file_scan_config: leaf.file_scan_config,
        vortex_source: leaf.vortex_source,
        raw_schema: leaf.raw_schema,
        distinct_spec: FusedDistinctSpec {
            group_col,
            distincts,
            riders,
            output_mode,
        },
        output_col_remap,
        rider_empty_is_null,
        output_schema: out_schema,
        has_filter,
    });
    let exec = match metric_topology_child {
        Some(child) => exec.with_metric_topology_child(child),
        None => exec,
    };
    Some(Arc::new(exec))
}

/// Attempts to fuse an exact `COUNT(DISTINCT)` + ordinary rider `AggregateExec`
/// (both single-stage `is_distinct()` and 2-stage `SingleDistinctToGroupBy`
/// lowering, in `Single`, `Partial`, and `Final` modes) into
/// [`FusedDistinctRidersExec`].
fn try_fuse_distinct_riders_aggregate(
    outer: &AggregateExec,
    preserve_metric_topology: bool,
) -> Option<Arc<dyn ExecutionPlan>> {
    if has_unsupported_distinct_clauses(outer) {
        return None;
    }

    // 1. Try 2-level `SingleDistinctToGroupBy` lowering first (only when not Partial).
    if !matches!(
        outer.mode(),
        AggregateMode::Partial | AggregateMode::PartialReduce
    ) && let Some(fused) = try_fuse_single_distinct_to_group_by(outer, preserve_metric_topology)
    {
        return Some(fused);
    }

    // 2. Single-level `AggregateExec` carrying `aggr.is_distinct() == true`.
    let (output_mode, bottom_agg) = match outer.mode() {
        AggregateMode::Final | AggregateMode::FinalPartitioned => {
            let child = peel_exchange(outer.input());
            let partial = child.downcast_ref::<AggregateExec>()?;
            if *partial.mode() != AggregateMode::Partial
                || has_unsupported_distinct_clauses(partial)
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

    if !bottom_agg.aggr_expr().iter().any(|a| a.is_distinct()) {
        return None;
    }

    let leaf = match_vortex_leaf(bottom_agg.input())?;

    let group_col = if let Some((g_expr, _)) = bottom_agg.group_expr().expr().first() {
        let composed = compose_expr_onto_raw(g_expr, &leaf)?;
        let col = (composed.as_ref() as &dyn Any).downcast_ref::<Column>()?;
        let dt = leaf.raw_schema.field(col.index()).data_type().clone();
        if !is_supported_distinct_group_key_type(&dt) {
            return None;
        }
        Some((col.index(), dt))
    } else {
        None
    };

    let mut distincts = Vec::new();
    let mut riders = Vec::new();
    let mut aggr_slots = Vec::with_capacity(bottom_agg.aggr_expr().len());

    for aggr_expr in bottom_agg.aggr_expr() {
        if aggr_expr.is_distinct() {
            // Only `COUNT(DISTINCT col)` is supported; decline `SUM(DISTINCT v)` etc.
            if aggr_expr.fun().name() != "count" || aggr_expr.expressions().len() != 1 {
                return None;
            }
            let composed = compose_expr_onto_raw(&aggr_expr.expressions()[0], &leaf)?;
            let col = (composed.as_ref() as &dyn Any).downcast_ref::<Column>()?;
            let dt = leaf.raw_schema.field(col.index()).data_type().clone();
            let val_kind = DistinctValKind::from_data_type(&dt)?;
            let d_idx = distincts.len();
            distincts.push(DistinctColSpec {
                col_idx: col.index(),
                data_type: dt,
                val_kind,
            });
            aggr_slots.push((true, d_idx));
        } else {
            let rider = match_distinct_rider_aggr(aggr_expr, &leaf)?;
            let r_idx = riders.len();
            riders.push(rider);
            aggr_slots.push((false, r_idx));
        }
    }

    let rider_empty_is_null = vec![false; riders.len()];
    let topology_child = preserve_metric_topology.then(|| Arc::clone(outer.input()));
    build_fused_distinct_exec(
        leaf,
        group_col,
        distincts,
        riders,
        rider_empty_is_null,
        &aggr_slots,
        output_mode,
        outer.schema(),
        topology_child,
    )
}

/// Matches DataFusion's 2-level `SingleDistinctToGroupBy` plan shape:
/// `OuterAgg(Final/Single, GROUP BY g?, COUNT(d), riders...)` over
/// `InnerAgg(Final/Single, GROUP BY g?, d, inner_riders...)` over `VortexSource`.
fn try_fuse_single_distinct_to_group_by(
    outer: &AggregateExec,
    preserve_metric_topology: bool,
) -> Option<Arc<dyn ExecutionPlan>> {
    let (output_mode, outer_bottom) = match outer.mode() {
        AggregateMode::Final | AggregateMode::FinalPartitioned => {
            let child = peel_exchange(outer.input());
            let partial = child.downcast_ref::<AggregateExec>()?;
            if *partial.mode() != AggregateMode::Partial
                || has_unsupported_distinct_clauses(partial)
            {
                return None;
            }
            (AggregateOutputMode::Final, partial)
        }
        AggregateMode::Single | AggregateMode::SinglePartitioned => {
            (AggregateOutputMode::Single, outer)
        }
        _ => return None,
    };

    let outer_child = peel_exchange(outer_bottom.input());
    let inner_node = if let Some(proj) = outer_child.downcast_ref::<ProjectionExec>()
        && let Some(indices) = extract_simple_column_projection(proj)
        && indices.len() == proj.input().schema().fields().len()
        && indices.iter().enumerate().all(|(i, &idx)| i == idx)
    {
        peel_exchange(proj.input())
    } else {
        outer_child
    };
    let inner_top = inner_node.downcast_ref::<AggregateExec>()?;
    if inner_top.fetch().is_some()
        || inner_top.group_expr().groups().len() > 1
        || inner_top.filter_expr().iter().any(Option::is_some)
        || inner_top
            .aggr_expr()
            .iter()
            .any(|a| a.is_distinct() || !a.order_bys().is_empty())
    {
        return None;
    }
    let inner_bottom = match inner_top.mode() {
        AggregateMode::Final | AggregateMode::FinalPartitioned => {
            let c = peel_exchange(inner_top.input());
            let p = c.downcast_ref::<AggregateExec>()?;
            if *p.mode() != AggregateMode::Partial
                || p.fetch().is_some()
                || p.group_expr().groups().len() > 1
                || p.filter_expr().iter().any(Option::is_some)
            {
                return None;
            }
            p
        }
        AggregateMode::Single | AggregateMode::SinglePartitioned => inner_top,
        _ => return None,
    };

    let outer_group_len = outer_bottom.group_expr().expr().len();
    let inner_group_len = inner_bottom.group_expr().expr().len();
    if outer_group_len > 1
        || inner_group_len != outer_group_len + 1
        || outer_bottom.aggr_expr().is_empty()
    {
        return None;
    }

    // Verify outer group column (if present) references inner group column 0.
    for (i, (expr, _)) in outer_bottom.group_expr().expr().iter().enumerate() {
        let c = (expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
        if c.index() != i {
            return None;
        }
    }

    let leaf = match_vortex_leaf(inner_bottom.input())?;

    let group_col = if outer_group_len == 1 {
        let (g_expr, _) = &inner_bottom.group_expr().expr()[0];
        let composed = compose_expr_onto_raw(g_expr, &leaf)?;
        let col = (composed.as_ref() as &dyn Any).downcast_ref::<Column>()?;
        let dt = leaf.raw_schema.field(col.index()).data_type().clone();
        if !is_supported_distinct_group_key_type(&dt) {
            return None;
        }
        Some((col.index(), dt))
    } else {
        None
    };

    // Map distinct column (last inner group key).
    let (distinct_expr, _) = &inner_bottom.group_expr().expr()[outer_group_len];
    let composed_distinct = compose_expr_onto_raw(distinct_expr, &leaf)?;
    let distinct_col = (composed_distinct.as_ref() as &dyn Any).downcast_ref::<Column>()?;
    let distinct_dt = leaf
        .raw_schema
        .field(distinct_col.index())
        .data_type()
        .clone();
    let distinct_val_kind = DistinctValKind::from_data_type(&distinct_dt)?;

    let mut distincts = Vec::new();
    let mut riders = Vec::new();
    let mut rider_empty_is_null = Vec::new();
    let mut aggr_slots = Vec::with_capacity(outer_bottom.aggr_expr().len());

    for outer_aggr in outer_bottom.aggr_expr() {
        if outer_aggr.is_distinct() || !outer_aggr.order_bys().is_empty() {
            return None;
        }
        let exprs = outer_aggr.expressions();
        let arg = exprs.first()?;
        let col = (arg.as_ref() as &dyn Any).downcast_ref::<Column>()?;
        if outer_aggr.fun().name() == "count" && col.index() == outer_group_len {
            let d_idx = distincts.len();
            distincts.push(DistinctColSpec {
                col_idx: distinct_col.index(),
                data_type: distinct_dt.clone(),
                val_kind: distinct_val_kind,
            });
            aggr_slots.push((true, d_idx));
        } else if col.index() >= inner_group_len {
            let inner_agg_idx = col.index() - inner_group_len;
            let inner_aggr = inner_bottom.aggr_expr().get(inner_agg_idx)?;
            let rider = match_distinct_rider_aggr(inner_aggr, &leaf)?;
            match (outer_aggr.fun().name(), &rider.kind) {
                ("sum", RiderKind::CountStar | RiderKind::Count { .. }) => {
                    // Outer SQL SUM(inner_count) returns NULL on empty global
                    // input (unlike direct COUNT(*)/COUNT(col) which returns 0).
                    let r_idx = riders.len();
                    riders.push(rider);
                    rider_empty_is_null.push(true);
                    aggr_slots.push((false, r_idx));
                }
                ("sum", RiderKind::Sum { .. })
                | ("min", RiderKind::Min { .. })
                | ("max", RiderKind::Max { .. }) => {
                    let r_idx = riders.len();
                    riders.push(rider);
                    rider_empty_is_null.push(false);
                    aggr_slots.push((false, r_idx));
                }
                _ => return None,
            }
        } else {
            return None;
        }
    }

    let topology_child = preserve_metric_topology.then(|| Arc::clone(outer.input()));
    build_fused_distinct_exec(
        leaf,
        group_col,
        distincts,
        riders,
        rider_empty_is_null,
        &aggr_slots,
        output_mode,
        outer.schema(),
        topology_child,
    )
}

// ---------------------------------------------------------------------------
// Journey 3.5: Restricted two-pass grouped Top-K
// ---------------------------------------------------------------------------

/// Decomposed Top-K root (`GlobalLimitExec`, `ProjectionExec`,
/// `SortPreservingMergeExec`, or `SortExec`).
struct MatchedTopKSortRoot<'a> {
    /// SQL `OFFSET`.
    skip: usize,
    /// SQL `LIMIT`.
    fetch: usize,
    /// Sort expressions on `sort_input`'s schema.
    sort_exprs: LexOrdering,
    /// Plan directly below `SortExec`.
    sort_input: &'a Arc<dyn ExecutionPlan>,
    /// Optional composed simple-column projection above `SortExec`.
    outer_proj_map: Option<Vec<usize>>,
    /// Exact output schema of the matched root node.
    out_schema: SchemaRef,
    /// Whether matching peeked across a `NetworkBoundary` into a remote stage
    /// (read-only inspection for leader-side two-pass decline markers).
    crossed_network_boundary: bool,
}

/// Extracts [`MatchedTopKSortRoot`] from a Top-K root (`GlobalLimitExec`,
/// `ProjectionExec`, `SortPreservingMergeExec`, or `SortExec`).
fn match_top_k_sort_root(node: &Arc<dyn ExecutionPlan>) -> Option<MatchedTopKSortRoot<'_>> {
    let out_schema = node.schema();
    let mut cur = node;
    let mut outer_proj: Option<Vec<usize>> = None;
    let mut global_limit: Option<(usize, usize)> = None;

    // Peel optional `ProjectionExec` and `GlobalLimitExec` in either order.
    for _ in 0..2 {
        if outer_proj.is_none()
            && let Some(proj) = cur.downcast_ref::<ProjectionExec>()
        {
            outer_proj = Some(extract_simple_column_projection(proj)?);
            cur = proj.input();
        } else if global_limit.is_none()
            && let Some(glim) = cur.downcast_ref::<GlobalLimitExec>()
        {
            let fetch = glim.fetch()?;
            global_limit = Some((glim.skip(), fetch));
            cur = glim.input();
        } else {
            break;
        }
    }

    // Match `SortPreservingMergeExec` -> `[NetworkBoundary]` -> `[SortPreservingMergeExec]`
    // -> `[ProjectionExec]` -> `SortExec` or direct `SortExec`.
    let (sort_exprs, sort_fetch, sort_input, inner_proj, crossed_network_boundary) =
        if let Some(spm) = cur.downcast_ref::<SortPreservingMergeExec>() {
            let (mut spm_input, crossed) = if spm.input().is_network_boundary() {
                let stage_plan = spm.input().children().into_iter().next()?;
                (stage_plan, true)
            } else {
                (spm.input(), false)
            };
            let mut inner_map: Option<Vec<usize>> = None;
            let mut inner_fetch: Option<usize> = spm.fetch();
            let fold_fetch = |acc: Option<usize>, next: Option<usize>| -> Option<usize> {
                match (acc, next) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                }
            };
            loop {
                if crossed
                    && let Some(inner_spm) = spm_input.downcast_ref::<SortPreservingMergeExec>()
                {
                    inner_fetch = fold_fetch(inner_fetch, inner_spm.fetch());
                    spm_input = inner_spm.input();
                } else if inner_map.is_none()
                    && let Some(p) = spm_input.downcast_ref::<ProjectionExec>()
                {
                    inner_map = Some(extract_simple_column_projection(p)?);
                    spm_input = p.input();
                } else if let Some(glim) = spm_input.downcast_ref::<GlobalLimitExec>() {
                    if glim.skip() != 0 {
                        return None;
                    }
                    inner_fetch = fold_fetch(inner_fetch, glim.fetch());
                    spm_input = glim.input();
                } else if let Some(llim) = spm_input.downcast_ref::<LocalLimitExec>() {
                    inner_fetch = fold_fetch(inner_fetch, Some(llim.fetch()));
                    spm_input = llim.input();
                } else {
                    break;
                }
            }
            let spm_child = spm_input;
            let sort = spm_child.downcast_ref::<SortExec>()?;
            if spm.expr().len() != sort.expr().len() {
                return None;
            }
            for (spm_se, sort_se) in spm.expr().iter().zip(sort.expr().iter()) {
                if spm_se.options != sort_se.options {
                    return None;
                }
                let spm_col = (spm_se.expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
                let sort_col = (sort_se.expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
                let mapped = match &inner_map {
                    Some(m) => *m.get(spm_col.index())?,
                    None => spm_col.index(),
                };
                if mapped != sort_col.index() {
                    return None;
                }
            }
            let effective_fetch = fold_fetch(inner_fetch, sort.fetch());
            (
                sort.expr().clone(),
                effective_fetch,
                sort.input(),
                inner_map,
                crossed,
            )
        } else {
            let sort = cur.downcast_ref::<SortExec>()?;
            (sort.expr().clone(), sort.fetch(), sort.input(), None, false)
        };

    let (skip, fetch) = match (global_limit, sort_fetch) {
        (Some((g_skip, g_fetch)), Some(s_fetch)) => {
            if s_fetch < g_skip.saturating_add(g_fetch) {
                return None;
            }
            (g_skip, g_fetch)
        }
        (Some((g_skip, g_fetch)), None) => (g_skip, g_fetch),
        (None, Some(s_fetch)) => (0, s_fetch),
        (None, None) => return None,
    };

    let combined_proj = match (outer_proj, inner_proj) {
        (Some(o), Some(i)) => compose_col_maps(&o, Some(&i)),
        (Some(o), None) => Some(o),
        (None, Some(i)) => Some(i),
        (None, None) => None,
    };

    Some(MatchedTopKSortRoot {
        skip,
        fetch,
        sort_exprs,
        sort_input,
        outer_proj_map: combined_proj,
        out_schema,
        crossed_network_boundary,
    })
}

/// Returns `true` when `plan` passes through a `datafusion-distributed`
/// `NetworkBoundary` (split-worker distributed stage boundary).
fn passes_through_network_boundary(plan: &Arc<dyn ExecutionPlan>) -> bool {
    if plan.is_network_boundary() {
        return true;
    }
    plan.children()
        .into_iter()
        .any(passes_through_network_boundary)
}

/// Attempts to fuse an eligible multi-column grouped Top-K subtree into
/// [`FusedTwoPassTopKExec`], or wraps a declined grouped Top-K subtree in
/// [`TwoPassDeclinedMarkerExec`] when work diagnostics are enabled.
fn try_fuse_two_pass_top_k(node: &Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>> {
    // Only consider Top-K roots (`GlobalLimitExec`, `ProjectionExec`,
    // `SortPreservingMergeExec`, `SortExec`) — never wrap non-Top-K nodes.
    let MatchedTopKSortRoot {
        skip,
        fetch,
        sort_exprs,
        sort_input,
        outer_proj_map,
        out_schema,
        mut crossed_network_boundary,
    } = match_top_k_sort_root(node)?;

    // Peel optional CoalescePartitionsExec / NetworkBoundary (read-only) /
    // ProjectionExec / FilterExec (HAVING) between SortExec and AggregateExec.
    let mut cur = peel_exchange(sort_input);
    if cur.is_network_boundary() {
        cur = peel_exchange(cur.children().into_iter().next()?);
        crossed_network_boundary = true;
    }
    let mut between_proj: Option<Vec<usize>> = None;
    if let Some(proj) = cur.downcast_ref::<ProjectionExec>() {
        between_proj = Some(extract_simple_column_projection(proj)?);
        cur = peel_exchange(proj.input());
    }
    let has_having = if let Some(filter) = cur.downcast_ref::<FilterExec>() {
        cur = peel_exchange(filter.input());
        true
    } else {
        false
    };
    let outer_agg = cur.downcast_ref::<AggregateExec>()?;

    // Only grouped multi-column aggregates (`group_len >= 2`) belong to
    // Journey 3.5 two-pass grouped Top-K.
    let group_len = outer_agg.group_expr().expr().len();
    if group_len < 2 {
        return None;
    }

    // Helper closure for returning a declined marker when work diagnostics are
    // enabled, or falling through untouched otherwise.
    let decline = || -> Option<Arc<dyn ExecutionPlan>> {
        if work_diagnostics_enabled() {
            Some(Arc::new(TwoPassDeclinedMarkerExec::new(Arc::clone(node))))
        } else {
            None
        }
    };

    // Resolve sort expressions back to `outer_agg` output column indices
    // (`0..group_len` = group keys, `group_len..` = aggregate outputs).
    let map_sort_col_to_agg = |se: &PhysicalSortExpr| -> Option<usize> {
        let col = (se.expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
        let idx = col.index();
        match &between_proj {
            Some(m) => m.get(idx).copied(),
            None => Some(idx),
        }
    };

    let primary_se = sort_exprs.first();
    let primary_agg_col = map_sort_col_to_agg(primary_se);
    let primary_count_star_aggr_idx = primary_agg_col.and_then(|col_idx| {
        if col_idx >= group_len && primary_se.options.descending {
            let aggr_idx = col_idx - group_len;
            let aggr = outer_agg.aggr_expr().get(aggr_idx)?;
            if !aggr.is_distinct() && aggr.order_bys().is_empty() && is_count_star_aggr(aggr) {
                return Some(aggr_idx);
            }
        }
        None
    });
    let primary_order = if primary_count_star_aggr_idx.is_some() {
        PrimaryOrderKind::CountStarDesc
    } else {
        PrimaryOrderKind::Other
    };

    // Identify secondary tie-break order and any pinned pass-1 scalar key position.
    let (pinned_scalar_pos, secondary_scalar_order) = match sort_exprs.len() {
        1 => (None, Some(SecondaryScalarOrder::Unspecified)),
        2 => {
            let sec_se = &sort_exprs[1];
            match map_sort_col_to_agg(sec_se) {
                Some(pos) if pos < group_len => {
                    let order = if sec_se.options.descending {
                        SecondaryScalarOrder::Desc {
                            nulls_first: sec_se.options.nulls_first,
                        }
                    } else {
                        SecondaryScalarOrder::Asc {
                            nulls_first: sec_se.options.nulls_first,
                        }
                    };
                    (Some(pos), Some(order))
                }
                _ => (None, None),
            }
        }
        _ => (None, None),
    };

    // Shared clause check: no GROUPING SETS, no FILTER, no DISTINCT, no
    // aggregate ORDER BY, and at least one aggregate expression.
    let has_supported_two_pass_clauses = |agg: &AggregateExec| -> bool {
        agg.group_expr().groups().len() <= 1
            && agg.filter_expr().iter().all(Option::is_none)
            && !agg.aggr_expr().is_empty()
            && agg
                .aggr_expr()
                .iter()
                .all(|a| !a.is_distinct() && a.order_bys().is_empty())
    };

    // Verify this aggregate sits over a Vortex leaf (or over a distributed
    // `NetworkBoundary` on the leader, where split-worker partial aggregation
    // lacks complete-domain coverage and must explicitly decline two-pass).
    let (output_mode, bottom_agg) = match outer_agg.mode() {
        AggregateMode::Final | AggregateMode::FinalPartitioned => {
            if crossed_network_boundary || passes_through_network_boundary(outer_agg.input()) {
                if has_supported_two_pass_clauses(outer_agg)
                    && primary_order == PrimaryOrderKind::CountStarDesc
                    && secondary_scalar_order.is_some()
                {
                    return decline();
                }
                return None;
            }
            let child = peel_exchange(outer_agg.input());
            let partial = child.downcast_ref::<AggregateExec>()?;
            if *partial.mode() != AggregateMode::Partial {
                return None;
            }
            (AggregateOutputMode::Final, partial)
        }
        AggregateMode::Single | AggregateMode::SinglePartitioned => {
            (AggregateOutputMode::Single, outer_agg)
        }
        AggregateMode::Partial => (AggregateOutputMode::Partial, outer_agg),
        AggregateMode::PartialReduce => return None,
    };

    let leaf = match_vortex_leaf(bottom_agg.input())?;

    if !has_supported_two_pass_clauses(bottom_agg)
        || bottom_agg.aggr_expr().len() != outer_agg.aggr_expr().len()
    {
        return decline();
    }

    let total_selected_files: usize = leaf
        .file_scan_config
        .file_groups
        .iter()
        .map(|g| g.files().len())
        .sum();
    let total_selected_partitions = leaf.file_scan_config.file_groups.len().max(1);

    let eligibility = TwoPassEligibilityInput {
        output_mode,
        domain_coverage: if output_mode.is_partial() {
            DomainCoverage::Incomplete
        } else {
            DomainCoverage::Complete
        },
        total_selected_files,
        total_selected_partitions,
        scalar_key_membership: ScalarKeyMembership::InFinalGroupKey,
        primary_order,
        secondary_scalar_order,
        having_clause: if has_having {
            HavingClause::Present
        } else {
            HavingClause::Absent
        },
        expression_fallibility: ExpressionFallibility::Infallible,
        limit: fetch,
        offset: skip,
    };

    let Ok(admission_spec) = TwoPassAdmissionSpec::try_new(eligibility) else {
        return decline();
    };

    let Some(primary_aggr_idx) = primary_count_star_aggr_idx else {
        return decline();
    };
    if !bottom_agg
        .aggr_expr()
        .get(primary_aggr_idx)
        .is_some_and(is_count_star_aggr)
    {
        return decline();
    }

    // Match the primary `COUNT(*)` plus 0 or more ordinary scalar rider
    // aggregates (`COUNT(col)`, `SUM(col)`, `AVG(col)`, `MIN(col)`, `MAX(col)`).
    let mut riders: Vec<RiderColSpec> = Vec::new();
    let mut aggr_col_map: Vec<TwoPassOutputCol> = Vec::with_capacity(bottom_agg.aggr_expr().len());
    for (aggr_idx, aggr_expr) in bottom_agg.aggr_expr().iter().enumerate() {
        if aggr_idx == primary_aggr_idx || is_count_star_aggr(aggr_expr) {
            aggr_col_map.push(TwoPassOutputCol::CountStar);
        } else {
            let Some(rider) = match_two_pass_rider_aggr(aggr_expr, &leaf) else {
                return decline();
            };
            let r_idx = riders.len();
            riders.push(rider);
            aggr_col_map.push(TwoPassOutputCol::Rider(r_idx));
        }
    }

    // Resolve all group columns directly to raw scan columns of supported types.
    let mut group_scan_cols = Vec::with_capacity(group_len);
    for (g_expr, _) in bottom_agg.group_expr().expr() {
        let Some(composed) = compose_expr_onto_raw(g_expr, &leaf) else {
            return decline();
        };
        let Some(col) = (composed.as_ref() as &dyn Any).downcast_ref::<Column>() else {
            return decline();
        };
        let dt = leaf.raw_schema.field(col.index()).data_type().clone();
        if !is_supported_two_pass_key_type(&dt) {
            return decline();
        }
        group_scan_cols.push((col.index(), dt));
    }

    // Profitability & scalar-key selection gate (`second_read_pays`): feed
    // scan statistics (row count, per-column NDV, null counts, byte widths),
    // retention bound (`LIMIT + OFFSET`), and filter presence into the cost
    // model. Declines all-fixed-width shapes (e.g., Q40/Q41), single-varlen
    // `FixedPlusStr` shapes (e.g., Q14/Q16), low-cardinality scalar keys, and
    // uncosted/unprofitable distributions cleanly back to parallel
    // `VortexAggregateExec`.
    let scan_stats = leaf.file_scan_config.statistics();
    let estimated_rows = scan_stats.num_rows.get_value().copied();
    let avg_row_bytes = estimated_rows.and_then(|rows| {
        scan_stats
            .total_byte_size
            .get_value()
            .copied()
            .filter(|_| rows > 0)
            .map(|bytes| (bytes / rows).max(1))
    });
    let num_raw_cols = leaf.raw_schema.fields().len().max(1);
    let cost_columns: Vec<super::admission::TwoPassColumnCostInput> = group_scan_cols
        .iter()
        .map(|(scan_idx, dt)| {
            let col_stats = scan_stats.column_statistics.get(*scan_idx);
            let distinct_count = col_stats.and_then(|c| c.distinct_count.get_value().copied());
            let null_count = col_stats.and_then(|c| c.null_count.get_value().copied());
            let default_width = super::admission::default_column_byte_width(dt);
            let avg_byte_width = match (avg_row_bytes, dt) {
                (
                    Some(row_bytes),
                    DataType::Utf8
                    | DataType::LargeUtf8
                    | DataType::Utf8View
                    | DataType::Binary
                    | DataType::LargeBinary
                    | DataType::BinaryView,
                ) => (row_bytes / num_raw_cols).clamp(8, 256),
                _ => default_width,
            };
            super::admission::TwoPassColumnCostInput {
                data_type: dt.clone(),
                distinct_count,
                null_count,
                avg_byte_width,
            }
        })
        .collect();
    let rider_col_count = riders.iter().filter(|r| r.col_idx.is_some()).count();
    let rider_work_weight: u128 = riders
        .iter()
        .filter_map(|r| r.col_idx)
        .map(|scan_idx| {
            let dt = leaf.raw_schema.field(scan_idx).data_type();
            u128::from(super::admission::default_column_byte_width(dt) as u64).saturating_add(8)
        })
        .sum();
    let cost_input = super::admission::TwoPassCostInput {
        columns: &cost_columns,
        pinned_scalar_pos,
        retention_bound: fetch.saturating_add(skip),
        estimated_rows,
        has_filter: leaf.vortex_source.predicate().is_some(),
        memory_budget_bytes: None,
        rider_col_count,
        rider_work_weight,
    };
    let Ok(scalar_group_pos) =
        super::admission::select_profitable_scalar_key_with_cost(&cost_input)
    else {
        return decline();
    };

    // Build output column mapping from `outer_agg` through `between_proj` and `outer_proj_map`.
    let agg_col_count = group_len + aggr_col_map.len();
    let after_between: Vec<usize> = match &between_proj {
        Some(m) => m.clone(),
        None => (0..agg_col_count).collect(),
    };
    let final_agg_indices: Vec<usize> = match &outer_proj_map {
        Some(m) => {
            let Some(composed) = compose_col_maps(m, Some(&after_between)) else {
                return decline();
            };
            composed
        }
        None => after_between,
    };
    if final_agg_indices.len() != out_schema.fields().len() {
        return decline();
    }
    let mut output_col_map = Vec::with_capacity(final_agg_indices.len());
    for (out_idx, &agg_idx) in final_agg_indices.iter().enumerate() {
        if agg_idx < group_len {
            output_col_map.push(TwoPassOutputCol::GroupCol(agg_idx));
        } else {
            let Some(&mapped) = aggr_col_map.get(agg_idx - group_len) else {
                return decline();
            };
            let actual_dt = out_schema.field(out_idx).data_type();
            match mapped {
                TwoPassOutputCol::CountStar => {
                    if *actual_dt != DataType::Int64 {
                        return decline();
                    }
                }
                TwoPassOutputCol::Rider(r_idx) => {
                    let expected_dt = two_pass_rider_output_type(&riders[r_idx].kind);
                    if *actual_dt != expected_dt {
                        return decline();
                    }
                }
                TwoPassOutputCol::GroupCol(_) => return decline(),
            }
            output_col_map.push(mapped);
        }
    }

    // Remap output ordering onto `out_schema` for leading sort columns present in output.
    let mut remapped_sort = Vec::with_capacity(sort_exprs.len());
    for se in &sort_exprs {
        if let Some(agg_col) = map_sort_col_to_agg(se)
            && let Some(out_pos) = final_agg_indices.iter().position(|&c| c == agg_col)
        {
            remapped_sort.push(PhysicalSortExpr::new(
                Arc::new(Column::new(out_schema.field(out_pos).name(), out_pos)),
                se.options,
            ));
        } else {
            break;
        }
    }
    let output_ordering = LexOrdering::new(remapped_sort);

    let has_filter = leaf.vortex_source.predicate().is_some();
    Some(Arc::new(FusedTwoPassTopKExec::from_spec(
        FusedTwoPassTopKSpec {
            file_scan_config: leaf.file_scan_config,
            vortex_source: leaf.vortex_source,
            raw_schema: leaf.raw_schema,
            group_scan_cols,
            scalar_group_pos,
            riders,
            admission_spec,
            output_col_map,
            output_schema: out_schema,
            output_ordering,
            has_filter,
        },
    )))
}

/// Matches a built-in ordinary scalar rider aggregate (`COUNT(col)`, `SUM(col)`,
/// `AVG(col)`, `MIN(col)`, `MAX(col)`) for [`FusedTwoPassTopKExec`], rejecting
/// custom UDAFs that merely share a built-in name and declining `Float32`
/// `MIN`/`MAX` so `f32::total_cmp` and NaN payload semantics are never altered
/// by widening to `f64`.
fn match_two_pass_rider_aggr(
    aggr: &Arc<datafusion::physical_expr::aggregate::AggregateFunctionExpr>,
    leaf: &MatchedLeaf,
) -> Option<RiderColSpec> {
    if aggr.is_distinct() || !aggr.order_bys().is_empty() {
        return None;
    }
    let _ = identify_builtin_scalar_aggr(aggr)?;
    let rider = match_distinct_rider_aggr(aggr, leaf)?;
    if matches!(
        rider.kind,
        RiderKind::Min {
            data_type: DataType::Float32
        } | RiderKind::Max {
            data_type: DataType::Float32
        }
    ) {
        return None;
    }
    Some(rider)
}

/// Returns the finalized Arrow output [`DataType`] of a two-pass rider
/// aggregate (`Single` / `Final` mode).
fn two_pass_rider_output_type(kind: &RiderKind) -> DataType {
    match kind {
        RiderKind::CountStar | RiderKind::Count { .. } => DataType::Int64,
        RiderKind::Sum { output_type, .. } => output_type.clone(),
        RiderKind::Avg { .. } => DataType::Float64,
        RiderKind::Min { data_type } | RiderKind::Max { data_type } => data_type.clone(),
    }
}

// ---------------------------------------------------------------------------
// Journey 3.6a: Ordered row Top-K with late payload gather
// ---------------------------------------------------------------------------

/// Attempts to fuse an ordered row Top-K subtree (`[GlobalLimitExec]`,
/// `[ProjectionExec]`, `SortPreservingMergeExec`, `SortExec`) over a Vortex
/// leaf into [`VortexTopKScanExec`].
fn try_fuse_ordered_top_k_scan(
    node: &Arc<dyn ExecutionPlan>,
    preserve_metric_topology: bool,
) -> Option<Arc<dyn ExecutionPlan>> {
    let MatchedTopKSortRoot {
        skip,
        fetch,
        sort_exprs,
        sort_input,
        outer_proj_map,
        out_schema,
        crossed_network_boundary,
    } = match_top_k_sort_root(node)?;
    if crossed_network_boundary {
        return None;
    }

    let leaf = match_vortex_leaf(sort_input)?;

    // Compose every sort expression onto `leaf.raw_schema` (must be a direct raw scan column).
    let mut raw_sort_exprs = Vec::with_capacity(sort_exprs.len());
    for se in &sort_exprs {
        let composed = compose_expr_onto_raw(&se.expr, &leaf)?;
        let col = (composed.as_ref() as &dyn Any).downcast_ref::<Column>()?;
        let raw_idx = col.index();
        let field = leaf.raw_schema.field(raw_idx);
        raw_sort_exprs.push(PhysicalSortExpr::new(
            Arc::new(Column::new(field.name(), raw_idx)),
            se.options,
        ));
    }
    let raw_lex_ordering = LexOrdering::new(raw_sort_exprs)?;

    // Resolve output columns through `outer_proj_map` and `leaf.cols` onto raw scan indices.
    let sort_out_indices: Vec<usize> = match outer_proj_map {
        Some(m) => m,
        None => (0..leaf.cols.len()).collect(),
    };
    let mut raw_out_indices = Vec::with_capacity(sort_out_indices.len());
    for idx in sort_out_indices {
        match leaf.cols.get(idx)? {
            LeafCol::Scan(raw_idx) => raw_out_indices.push(*raw_idx),
            LeafCol::Expr(_) => return None,
        }
    }

    // Require a supported leading sort key type and a demonstrated structural
    // work advantage for custom Top-K admission:
    // - wide output (`output_col_count > sort_col_count + 1`, e.g. Q23 `SELECT *`),
    // - at least one genuinely deferred payload column (neither a sort key nor
    //   already read by the pushed filter predicate), or
    // - a numeric/temporal leading sort key with proven exact sort-key bounds
    //   making the scan bound-prunable (ZoneWalk / exact per-granule or per-file
    //   min/max statistics).
    // Narrow queries without deferred payload or proven pruning bounds stay on
    // DataFusion's vectorized `SortExec(fetch=K)`.
    let leading_dt = leaf
        .raw_schema
        .field(
            (raw_lex_ordering[0].expr.as_ref() as &dyn Any)
                .downcast_ref::<Column>()?
                .index(),
        )
        .data_type();
    if !super::top_k_scan::is_supported_sort_type(leading_dt) {
        return None;
    }
    if raw_out_indices.len() <= raw_lex_ordering.len() + 1 {
        let pred_col_names: std::collections::HashSet<String> = leaf
            .vortex_source
            .predicate()
            .map(|pred| {
                datafusion::physical_expr::utils::collect_columns(pred)
                    .into_iter()
                    .map(|c| c.name().to_owned())
                    .collect()
            })
            .unwrap_or_default();
        let has_deferred_payload = raw_out_indices.iter().any(|&raw_idx| {
            let is_sort_col = raw_lex_ordering.iter().any(|se| {
                (se.expr.as_ref() as &dyn Any)
                    .downcast_ref::<Column>()
                    .is_some_and(|c| c.index() == raw_idx)
            });
            let is_pred_col = pred_col_names.contains(leaf.raw_schema.field(raw_idx).name());
            !is_sort_col && !is_pred_col
        });
        let has_numeric_advantage = has_narrow_numeric_top_k_advantage(
            &leaf.file_scan_config,
            &leaf.raw_schema,
            &raw_lex_ordering[0],
        );
        if !has_deferred_payload && !has_numeric_advantage {
            return None;
        }
    }

    let exec = VortexTopKScanExec::try_new(
        raw_lex_ordering,
        skip,
        fetch,
        leaf.file_scan_config,
        (*leaf.vortex_source).clone(),
        leaf.raw_schema,
        Some((out_schema, raw_out_indices)),
    )?;
    let exec = if preserve_metric_topology {
        let child = Arc::clone(node.children().first()?);
        let partitions = node.properties().output_partitioning().partition_count();
        exec.with_metric_topology_child(child)
            .with_output_partitions(partitions)
    } else {
        exec
    };
    Some(Arc::new(exec))
}

/// Returns `true` when `dt` is a fixed-width numeric or temporal leading sort
/// key eligible for ZoneWalk bound pruning and early-stop in
/// [`VortexTopKScanExec`].
#[inline]
const fn is_numeric_orderable_top_k_key(dt: &DataType) -> bool {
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
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _)
    )
}

/// Returns `true` when a narrow ordered Top-K scan with a numeric/temporal
/// leading sort key has proven exact sort-key bounds making the scan
/// bound-prunable in [`VortexTopKScanExec`] (either via Option-A ZoneWalk /
/// exact multi-granule `PreparedFileIndex` bounds on at least one unsliced
/// file, or exact per-file min/max statistics across multiple unsliced files).
fn has_narrow_numeric_top_k_advantage(
    file_scan_config: &FileScanConfig,
    raw_schema: &SchemaRef,
    leading_sort: &PhysicalSortExpr,
) -> bool {
    let Some(leading_col) = (leading_sort.expr.as_ref() as &dyn Any).downcast_ref::<Column>()
    else {
        return false;
    };
    let Some(leading_field) = raw_schema.fields().get(leading_col.index()) else {
        return false;
    };
    let leading_dt = leading_field.data_type();
    if !is_numeric_orderable_top_k_key(leading_dt) {
        return false;
    }

    let coalesced_files =
        super::top_k_scan::coalesce_full_file_ranges(&file_scan_config.file_groups);

    if let Some(leading_field_id) = leading_field
        .metadata()
        .get("PARQUET:field_id")
        .and_then(|raw| raw.parse::<u32>().ok())
    {
        let evidence_prunable = coalesced_files.iter().any(|(_, file)| {
            file.range.is_none()
                && file
                    .extensions
                    .get::<vortex_datafusion::VortexAccessPlan>()
                    .is_none()
                && file
                    .extensions
                    .get::<super::top_k_scan::PartSortEvidence>()
                    .is_some_and(|ev| {
                        let has_multi_granules = ev.prepared_index.as_ref().is_some_and(|idx| {
                            idx.columns
                                .iter()
                                .find(|c| c.col_id == leading_field_id)
                                .is_some_and(|col| col.granules.len() > 1)
                        });
                        if (coalesced_files.len() > 1 || has_multi_granules)
                            && matches!(
                                super::top_k_scan::evaluate_part_zone_walk(
                                    ev,
                                    leading_field_id,
                                    leading_dt,
                                    leading_sort.options,
                                ),
                                super::top_k_scan::ZoneWalkEligibility::Eligible { .. }
                            )
                        {
                            return true;
                        }
                        ev.prepared_index.as_ref().is_some_and(|idx| {
                            idx.columns
                                .iter()
                                .find(|c| c.col_id == leading_field_id)
                                .is_some_and(|col| {
                                    col.granules.len() > 1 && col.granules.iter().all(|g| g.exact)
                                })
                        })
                    })
        });
        if evidence_prunable {
            return true;
        }
    }

    // Check whether multiple unsliced files carry exact per-file leading-key
    // bounds (`min_value` for ASC, `max_value` for DESC, plus exact null count
    // when `NULLS FIRST` on a nullable column) so the scan is bound-prunable.
    let Ok(file_col_idx) = file_scan_config
        .file_schema()
        .index_of(leading_field.name())
    else {
        return false;
    };
    let exact_bounded_files = coalesced_files
        .iter()
        .filter(|(_, file)| {
            file.range.is_none()
                && file
                    .extensions
                    .get::<vortex_datafusion::VortexAccessPlan>()
                    .is_none()
                && file.statistics.as_ref().is_some_and(|stats| {
                    stats
                        .column_statistics
                        .get(file_col_idx)
                        .is_some_and(|col_stat| {
                            let bound_exact = if leading_sort.options.descending {
                                matches!(
                                    col_stat.max_value,
                                    datafusion::common::stats::Precision::Exact(_)
                                )
                            } else {
                                matches!(
                                    col_stat.min_value,
                                    datafusion::common::stats::Precision::Exact(_)
                                )
                            };
                            let null_ok = !leading_sort.options.nulls_first
                                || !leading_field.is_nullable()
                                || matches!(
                                    col_stat.null_count,
                                    datafusion::common::stats::Precision::Exact(_)
                                );
                            bound_exact && null_ok
                        })
                })
        })
        .count();
    exact_bounded_files > 1
}

// ---------------------------------------------------------------------------
// Journey 3.6b: Unordered grouped LIMIT K completion
// ---------------------------------------------------------------------------

/// Attempts to fuse an unordered grouped `LIMIT K` subtree
/// (`GlobalLimitExec(skip=0, fetch=Some(K))`, `LocalLimitExec(K)`,
/// `CoalescePartitionsExec(fetch=Some(K))`, or `AggregateExec(fetch=Some(K))`)
/// over a Vortex leaf into [`FusedUnorderedLimitExec`].
fn try_fuse_unordered_grouped_limit(
    node: &Arc<dyn ExecutionPlan>,
) -> Option<Arc<dyn ExecutionPlan>> {
    let out_schema = node.schema();
    let (limit, mut cur) = if let Some(glim) = node.downcast_ref::<GlobalLimitExec>() {
        if glim.skip() != 0 {
            return None;
        }
        (glim.fetch()?, glim.input())
    } else if let Some(llim) = node.downcast_ref::<LocalLimitExec>() {
        (llim.fetch(), llim.input())
    } else if let Some(coalesce) = node.downcast_ref::<CoalescePartitionsExec>() {
        (coalesce.fetch()?, coalesce.input())
    } else {
        let agg = node.downcast_ref::<AggregateExec>()?;
        (agg.fetch()?, node)
    };

    // Peel optional CoalescePartitionsExec / LocalLimitExec / ProjectionExec above AggregateExec.
    let mut proj_map: Option<Vec<usize>> = None;
    let mut effective_limit = limit;
    loop {
        if let Some(c) = cur.downcast_ref::<CoalescePartitionsExec>() {
            if let Some(f) = c.fetch() {
                effective_limit = effective_limit.min(f);
            }
            cur = c.input();
        } else if let Some(l) = cur.downcast_ref::<LocalLimitExec>() {
            effective_limit = effective_limit.min(l.fetch());
            cur = l.input();
        } else if let Some(p) = cur.downcast_ref::<ProjectionExec>() {
            let map = extract_simple_column_projection(p)?;
            proj_map = match proj_map {
                Some(outer) => compose_col_maps(&outer, Some(&map)),
                None => Some(map),
            };
            cur = p.input();
        } else {
            break;
        }
    }

    let outer_agg = cur.downcast_ref::<AggregateExec>()?;
    if let Some(agg_fetch) = outer_agg.fetch() {
        effective_limit = effective_limit.min(agg_fetch);
    }

    let bottom_agg = match outer_agg.mode() {
        AggregateMode::Final | AggregateMode::FinalPartitioned => {
            let child = peel_exchange(outer_agg.input());
            let partial = child.downcast_ref::<AggregateExec>()?;
            if *partial.mode() != AggregateMode::Partial {
                return None;
            }
            partial
        }
        AggregateMode::Single | AggregateMode::SinglePartitioned => outer_agg,
        AggregateMode::Partial | AggregateMode::PartialReduce => return None,
    };

    let group_len = bottom_agg.group_expr().expr().len();
    if group_len == 0
        || bottom_agg.group_expr().groups().len() > 1
        || bottom_agg.filter_expr().iter().any(Option::is_some)
        || bottom_agg.aggr_expr().len() != 1
        || bottom_agg.aggr_expr()[0].is_distinct()
        || !bottom_agg.aggr_expr()[0].order_bys().is_empty()
        || !is_count_star_aggr(&bottom_agg.aggr_expr()[0])
    {
        return None;
    }

    let leaf = match_vortex_leaf(bottom_agg.input())?;

    let mut group_scan_cols = Vec::with_capacity(group_len);
    for (g_expr, _) in bottom_agg.group_expr().expr() {
        let composed = compose_expr_onto_raw(g_expr, &leaf)?;
        let col = (composed.as_ref() as &dyn Any).downcast_ref::<Column>()?;
        let dt = leaf.raw_schema.field(col.index()).data_type().clone();
        if !is_supported_two_pass_key_type(&dt) {
            return None;
        }
        group_scan_cols.push((col.index(), dt));
    }

    let agg_indices: Vec<usize> = match proj_map {
        Some(m) => m,
        None => (0..=group_len).collect(),
    };
    if agg_indices.len() != out_schema.fields().len() {
        return None;
    }
    let mut output_col_map = Vec::with_capacity(agg_indices.len());
    for (out_idx, &agg_idx) in agg_indices.iter().enumerate() {
        match agg_idx.cmp(&group_len) {
            std::cmp::Ordering::Equal => {
                if *out_schema.field(out_idx).data_type() != DataType::Int64 {
                    return None;
                }
                output_col_map.push(TwoPassOutputCol::CountStar);
            }
            std::cmp::Ordering::Less => {
                output_col_map.push(TwoPassOutputCol::GroupCol(agg_idx));
            }
            std::cmp::Ordering::Greater => return None,
        }
    }

    let has_filter = leaf.vortex_source.predicate().is_some();
    Some(Arc::new(FusedUnorderedLimitExec::from_spec(
        FusedUnorderedLimitSpec {
            file_scan_config: leaf.file_scan_config,
            vortex_source: leaf.vortex_source,
            raw_schema: leaf.raw_schema,
            group_scan_cols,
            limit: effective_limit,
            output_col_map,
            output_schema: out_schema,
            has_filter,
        },
    )))
}

/// Extracts a [`LengthMetric`] when `expr` evaluates `character_length` /
/// `char_length` / `length` (on UTF-8) or `octet_length` / `byte_length` (on
/// UTF-8 or binary) directly over `source_scan_col`, peeling any lossless
/// numeric casts DataFusion inserts around the length result for `AVG`/`SUM`
/// and any lossless string/binary representation casts on `source_scan_col`.
fn extract_same_col_length_metric(
    expr: &Arc<dyn PhysicalExpr>,
    leaf: &MatchedLeaf,
    source_scan_col: usize,
) -> Option<LengthMetric> {
    let mut cur = compose_expr_onto_raw(expr, leaf)?;
    // Peel lossless widening/numeric casts inserted by DataFusion around
    // `character_length`/`octet_length` (e.g. `Int32 -> Float64` for `AVG`,
    // `Int32 -> Int64` for `SUM`). Never peel narrowing integer casts.
    while let Some(cast) = (cur.as_ref() as &dyn Any).downcast_ref::<CastExpr>() {
        let inner = cast.expr();
        let inner_dt = inner.data_type(&leaf.raw_schema).ok()?;
        let lossless = matches!(
            (&inner_dt, cast.cast_type()),
            (
                DataType::Int32,
                DataType::Int32 | DataType::Int64 | DataType::UInt64 | DataType::Float64,
            ) | (
                DataType::Int64,
                DataType::Int64 | DataType::UInt64 | DataType::Float64,
            ) | (
                DataType::UInt32,
                DataType::UInt32 | DataType::Int64 | DataType::UInt64 | DataType::Float64,
            ) | (DataType::UInt64, DataType::UInt64 | DataType::Float64)
        );
        if !lossless {
            break;
        }
        cur = Arc::clone(inner);
    }

    let sfn = (cur.as_ref() as &dyn Any).downcast_ref::<ScalarFunctionExpr>()?;
    if sfn.args().len() != 1 {
        return None;
    }

    // Peel optional guaranteed-lossless string/binary representation casts on
    // the length argument (never peeling narrowing casts such as
    // `LargeUtf8 -> Utf8`, `LargeBinary -> Binary`, `Utf8View -> Utf8`, or
    // `BinaryView -> Binary`, which can overflow 32-bit offsets).
    let mut arg = Arc::clone(&sfn.args()[0]);
    while let Some(cast) = (arg.as_ref() as &dyn Any).downcast_ref::<CastExpr>() {
        let inner = cast.expr();
        let inner_dt = inner.data_type(&leaf.raw_schema).ok()?;
        let lossless_str_or_bin = matches!(
            (&inner_dt, cast.cast_type()),
            (
                DataType::Utf8,
                DataType::Utf8 | DataType::Utf8View | DataType::LargeUtf8,
            ) | (DataType::Utf8View, DataType::Utf8View | DataType::LargeUtf8,)
                | (DataType::LargeUtf8, DataType::LargeUtf8)
                | (
                    DataType::Binary,
                    DataType::Binary | DataType::BinaryView | DataType::LargeBinary,
                )
                | (
                    DataType::BinaryView,
                    DataType::BinaryView | DataType::LargeBinary,
                )
                | (DataType::LargeBinary, DataType::LargeBinary)
        );
        if !lossless_str_or_bin {
            break;
        }
        arg = Arc::clone(inner);
    }

    let col = (arg.as_ref() as &dyn Any).downcast_ref::<Column>()?;
    if col.index() != source_scan_col {
        return None;
    }
    let src_dt = leaf.raw_schema.field(source_scan_col).data_type();
    // Verify concrete built-in DataFusion scalar UDF identity (never matching
    // by function name alone) so custom UDFs named `character_length` or
    // `octet_length` are declined.
    let udf_any = sfn.fun().inner().as_ref() as &dyn Any;
    if udf_any.is::<datafusion::functions::string::octet_length::OctetLengthFunc>()
        && is_str_or_bin_type(src_dt)
    {
        Some(LengthMetric::ByteLength)
    } else if udf_any.is::<datafusion::functions::unicode::character_length::CharacterLengthFunc>()
        && matches!(
            src_dt,
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
        )
    {
        Some(LengthMetric::CharLength)
    } else {
        None
    }
}

/// Converts one DataFusion [`AggregateFunctionExpr`] into a
/// [`DictGroupAggKind`] referencing `source_scan_col` (or `COUNT(*)`).
fn match_dict_group_aggr(
    aggr: &Arc<datafusion::physical_expr::aggregate::AggregateFunctionExpr>,
    leaf: &MatchedLeaf,
    source_scan_col: usize,
) -> Option<DictGroupAggKind> {
    let builtin = identify_builtin_scalar_aggr(aggr)?;
    let args = aggr.expressions();
    match builtin {
        BuiltinScalarAggr::Count => {
            if is_count_star_aggr(aggr) {
                return Some(DictGroupAggKind::CountStar);
            }
            if args.len() == 1 {
                let composed = compose_expr_onto_raw(&args[0], leaf)?;
                let col = (composed.as_ref() as &dyn Any).downcast_ref::<Column>()?;
                if col.index() == source_scan_col {
                    return Some(DictGroupAggKind::CountSameCol);
                }
            }
            None
        }
        BuiltinScalarAggr::Avg => {
            if args.len() != 1 || *aggr.field().data_type() != DataType::Float64 {
                return None;
            }
            let metric = extract_same_col_length_metric(&args[0], leaf, source_scan_col)?;
            Some(DictGroupAggKind::AvgLengthSameCol { metric })
        }
        BuiltinScalarAggr::Sum => {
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
            let metric = extract_same_col_length_metric(&args[0], leaf, source_scan_col)?;
            Some(DictGroupAggKind::SumLengthSameCol {
                metric,
                output_type,
            })
        }
        BuiltinScalarAggr::Min | BuiltinScalarAggr::Max => {
            if args.len() != 1 {
                return None;
            }
            let composed = compose_expr_onto_raw(&args[0], leaf)?;
            if let Some(col) = (composed.as_ref() as &dyn Any).downcast_ref::<Column>()
                && col.index() == source_scan_col
            {
                let dt = leaf.raw_schema.field(source_scan_col).data_type().clone();
                if !is_str_or_bin_type(&dt) {
                    return None;
                }
                return Some(if matches!(builtin, BuiltinScalarAggr::Min) {
                    DictGroupAggKind::MinSameCol { data_type: dt }
                } else {
                    DictGroupAggKind::MaxSameCol { data_type: dt }
                });
            }
            let output_type = aggr.field().data_type().clone();
            if !matches!(
                output_type,
                DataType::Int32
                    | DataType::Int64
                    | DataType::UInt32
                    | DataType::UInt64
                    | DataType::Float64
            ) {
                return None;
            }
            let metric = extract_same_col_length_metric(&args[0], leaf, source_scan_col)?;
            Some(if matches!(builtin, BuiltinScalarAggr::Min) {
                DictGroupAggKind::MinLengthSameCol {
                    metric,
                    output_type,
                }
            } else {
                DictGroupAggKind::MaxLengthSameCol {
                    metric,
                    output_type,
                }
            })
        }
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

/// Built-in DataFusion aggregate implementation identity matched by concrete
/// `AggregateUDFImpl` type (never by string name alone) so custom UDAFs that
/// merely share `count`/`sum`/`avg`/`min`/`max` are rejected.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BuiltinScalarAggr {
    /// Built-in `COUNT(*)` or `COUNT(col)`.
    Count,
    /// Built-in `SUM(col)`.
    Sum,
    /// Built-in `AVG(col)`.
    Avg,
    /// Built-in `MIN(col)`.
    Min,
    /// Built-in `MAX(col)`.
    Max,
}

/// Identifies the concrete built-in DataFusion aggregate implementation for
/// `aggr`, returning `None` for custom or unsupported UDAFs even when they
/// share a built-in function name.
fn identify_builtin_scalar_aggr(
    aggr: &Arc<datafusion::physical_expr::aggregate::AggregateFunctionExpr>,
) -> Option<BuiltinScalarAggr> {
    let any = aggr.fun().inner().as_ref() as &dyn Any;
    if any.is::<datafusion::functions_aggregate::count::Count>() {
        Some(BuiltinScalarAggr::Count)
    } else if any.is::<datafusion::functions_aggregate::sum::Sum>() {
        Some(BuiltinScalarAggr::Sum)
    } else if any.is::<datafusion::functions_aggregate::average::Avg>() {
        Some(BuiltinScalarAggr::Avg)
    } else if any.is::<datafusion::functions_aggregate::min_max::Min>() {
        Some(BuiltinScalarAggr::Min)
    } else if any.is::<datafusion::functions_aggregate::min_max::Max>() {
        Some(BuiltinScalarAggr::Max)
    } else {
        None
    }
}

/// Converts one DataFusion [`AggregateFunctionExpr`] into a [`ScalarAggKind`].
fn match_scalar_aggr(
    aggr: &Arc<datafusion::physical_expr::aggregate::AggregateFunctionExpr>,
    leaf: &MatchedLeaf,
    needed_scan_cols: &mut Vec<usize>,
) -> Option<ScalarAggKind> {
    let builtin = identify_builtin_scalar_aggr(aggr)?;
    let args = aggr.expressions();

    match builtin {
        BuiltinScalarAggr::Count => {
            if is_count_star_aggr(aggr) {
                return Some(ScalarAggKind::CountStar);
            }
            if args.len() == 1 {
                let (col_idx, field) =
                    resolve_direct_scan_col(&args[0], leaf, None, needed_scan_cols)?;
                return Some(ScalarAggKind::Count {
                    col_idx,
                    input_type: field.data_type().clone(),
                });
            }
            None
        }
        BuiltinScalarAggr::Sum => {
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
        BuiltinScalarAggr::Avg => {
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
        BuiltinScalarAggr::Min | BuiltinScalarAggr::Max => {
            if args.len() != 1 {
                return None;
            }
            let (col_idx, field) = resolve_direct_scan_col(&args[0], leaf, None, needed_scan_cols)?;
            let dt = field.data_type().clone();
            if is_str_or_bin_type(&dt) {
                Some(if builtin == BuiltinScalarAggr::Min {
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
                Some(if builtin == BuiltinScalarAggr::Min {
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
    }
}

#[cfg(test)]
mod tests {
    use vortex_datafusion::VortexSource;

    use super::*;
    use arrow::array::{Int64Array, RecordBatch, StringArray};
    use arrow::datatypes::{Field, Schema};
    use datafusion::datasource::MemTable;
    use datafusion::prelude::SessionContext;
    use datafusion_distributed::NetworkCoalesceExec;

    /// Proves Journey 3.5 `FIND-TASK-003-3`: a leader split-worker distributed
    /// grouped Top-K (`SortExec(LIMIT, COUNT(*) DESC) -> AggregateExec(Final)
    /// -> NetworkCoalesceExec`) is wrapped in `TwoPassDeclinedMarkerExec` ONLY
    /// when `work_diagnostics_enabled()` is `true`.
    #[tokio::test]
    async fn distributed_split_worker_two_pass_emits_declined_marker_only_when_diagnostics_enabled()
    {
        let schema = Arc::new(Schema::new(vec![
            Field::new("k1", DataType::Utf8, false),
            Field::new("k2", DataType::Utf8, false),
            Field::new("v", DataType::Int64, false),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec!["a", "a", "b"])),
                Arc::new(StringArray::from(vec!["x", "x", "y"])),
                Arc::new(Int64Array::from(vec![1, 2, 3])),
            ],
        )
        .expect("batch");
        let ctx = SessionContext::new();
        let mem = Arc::new(MemTable::try_new(schema, vec![vec![batch]]).expect("mem"));
        ctx.register_table("t", mem).expect("register");

        let baseline = ctx
            .sql("SELECT k1, k2, COUNT(*) AS c FROM t GROUP BY k1, k2 ORDER BY c DESC, k1 ASC LIMIT 2")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");

        // Replace the `Partial` aggregate below `AggregateExec(Final)` with a
        // `NetworkCoalesceExec` to mirror a real PeerCluster leader stage.
        let distributed_leader = baseline
            .transform_up(|node| {
                if let Some(agg) = node.downcast_ref::<AggregateExec>()
                    && matches!(
                        agg.mode(),
                        AggregateMode::Final | AggregateMode::FinalPartitioned
                    )
                {
                    let partial_stage = Arc::clone(peel_exchange(agg.input()));
                    let net: Arc<dyn ExecutionPlan> =
                        Arc::new(NetworkCoalesceExec::try_new(partial_stage, 2, 1).expect("net"));
                    let replaced = node
                        .clone()
                        .replace_children(
                            vec![net],
                            ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute),
                        )
                        .expect("replace child");
                    return Ok(Transformed::yes(replaced));
                }
                Ok(Transformed::no(node))
            })
            .expect("transform")
            .data;

        // With work diagnostics OFF, leader plan must NOT be wrapped.
        let fused_off = fuse_vortex_plans(Arc::clone(&distributed_leader));
        assert!(
            fused_off
                .downcast_ref::<TwoPassDeclinedMarkerExec>()
                .is_none(),
            "TwoPassDeclinedMarkerExec must not wrap when work diagnostics are disabled"
        );

        // With work diagnostics ON, leader plan MUST be wrapped.
        let _diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let fused_on = fuse_vortex_plans(distributed_leader);
        assert!(
            fused_on
                .downcast_ref::<TwoPassDeclinedMarkerExec>()
                .is_some(),
            "distributed split-worker grouped Top-K must emit TwoPassDeclinedMarkerExec when work diagnostics are enabled"
        );
    }

    /// Proves that `fuse_vortex_plans` keeps `DistributedExec` at the root,
    /// places `TwoPassDeclinedMarkerExec` only on Stage 0 (above any
    /// `NetworkBoundary`) when work diagnostics are enabled, and NEVER mutates
    /// any remote stage below a `NetworkBoundary`.
    #[tokio::test]
    async fn distributed_exec_keeps_root_and_never_mutates_remote_stages() {
        fn contains_declined_marker(plan: &Arc<dyn ExecutionPlan>) -> bool {
            if plan.downcast_ref::<TwoPassDeclinedMarkerExec>().is_some() {
                return true;
            }
            plan.children().into_iter().any(contains_declined_marker)
        }

        let schema = Arc::new(Schema::new(vec![
            Field::new("k1", DataType::Utf8, false),
            Field::new("k2", DataType::Utf8, false),
            Field::new("v", DataType::Int64, false),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec!["a", "a", "b"])),
                Arc::new(StringArray::from(vec!["x", "x", "y"])),
                Arc::new(Int64Array::from(vec![1, 2, 3])),
            ],
        )
        .expect("batch");
        let ctx = SessionContext::new();
        let mem = Arc::new(MemTable::try_new(schema, vec![vec![batch]]).expect("mem"));
        ctx.register_table("t", mem).expect("register");

        let baseline = ctx
            .sql("SELECT k1, k2, COUNT(*) AS c FROM t GROUP BY k1, k2 ORDER BY c DESC, k1 ASC LIMIT 2")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");

        // Build a 3-stage plan:
        //   DistributedExec
        //     -> SortPreservingMergeExec(fetch=2)
        //       -> NetworkCoalesceExec (stage boundary)
        //         -> SortExec(fetch=2) -> AggregateExec(Final) -> NetworkCoalesceExec -> Partial
        let remote_stage2 = baseline
            .transform_up(|node| {
                if let Some(agg) = node.downcast_ref::<AggregateExec>()
                    && matches!(
                        agg.mode(),
                        AggregateMode::Final | AggregateMode::FinalPartitioned
                    )
                {
                    let partial_stage = Arc::clone(peel_exchange(agg.input()));
                    let net: Arc<dyn ExecutionPlan> =
                        Arc::new(NetworkCoalesceExec::try_new(partial_stage, 2, 1).expect("net"));
                    let replaced = node
                        .clone()
                        .replace_children(
                            vec![net],
                            ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute),
                        )
                        .expect("replace child");
                    return Ok(Transformed::yes(replaced));
                }
                Ok(Transformed::no(node))
            })
            .expect("transform")
            .data;

        let sort_exprs = remote_stage2
            .downcast_ref::<SortExec>()
            .map(|s| s.expr().clone())
            .or_else(|| {
                remote_stage2
                    .downcast_ref::<SortPreservingMergeExec>()
                    .map(|s| s.expr().clone())
            })
            .expect("root sort");
        let net_stage0: Arc<dyn ExecutionPlan> =
            Arc::new(NetworkCoalesceExec::try_new(remote_stage2, 2, 1).expect("net0"));
        let spm_stage0: Arc<dyn ExecutionPlan> =
            Arc::new(SortPreservingMergeExec::new(sort_exprs, net_stage0).with_fetch(Some(2)));
        let dist_root: Arc<dyn ExecutionPlan> = Arc::new(DistributedExec::new(spm_stage0));

        // Diagnostics OFF: DistributedExec stays at root, no marker anywhere.
        let fused_off = fuse_vortex_plans(Arc::clone(&dist_root));
        assert!(fused_off.downcast_ref::<DistributedExec>().is_some());
        assert!(!contains_declined_marker(&fused_off));

        // Diagnostics ON: DistributedExec stays at root, Stage 0 child is wrapped
        // in TwoPassDeclinedMarkerExec, and remote stage below NetworkBoundary is untouched.
        let _diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let fused_on = fuse_vortex_plans(dist_root);
        let dist = fused_on
            .downcast_ref::<DistributedExec>()
            .expect("DistributedExec must remain at root");
        let stage0 = dist.children()[0];
        let marker = stage0
            .downcast_ref::<TwoPassDeclinedMarkerExec>()
            .expect("Stage 0 must be wrapped in TwoPassDeclinedMarkerExec");
        // Verify nothing inside or below the NetworkBoundary was wrapped.
        let spm = marker.children()[0];
        let net = spm.children()[0];
        assert!(net.is_network_boundary());
        assert!(
            !contains_declined_marker(net),
            "remote stages below NetworkBoundary must never contain TwoPassDeclinedMarkerExec"
        );
    }

    /// Proves narrow ordered Top-K admission requires proven exact sort-key
    /// bounds (not merely `total_files > 1`):
    /// - Multi-file Q24/Q26 WITHOUT exact sort-key bounds decline
    ///   [`VortexTopKScanExec`] and stay on DataFusion's `SortExec`.
    /// - Multi-file Q24/Q26 WITH exact per-file sort-key bounds admit
    ///   [`VortexTopKScanExec`] and match DataFusion baseline.
    /// - Multi-file Q25 (`ORDER BY search_phrase LIMIT 2`, leading key `Utf8`)
    ///   declines [`VortexTopKScanExec`] even when bounds exist.
    #[tokio::test]
    async fn narrow_numeric_top_k_requires_exact_sort_key_bounds() {
        use arrow::compute::concat_batches;
        use datafusion::common::ScalarValue;
        use datafusion::common::stats::{ColumnStatistics, Precision, Statistics};
        use datafusion::common::tree_node::{Transformed, TreeNode};
        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        use datafusion::datasource::memory::DataSourceExec;
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::physical_plan::collect;
        use datafusion::prelude::SessionConfig;
        use object_store::ObjectStore;
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use url::Url;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::io::object_store::ObjectStoreWrite;
        use vortex_datafusion::VortexFormat;

        fn contains_top_k(plan: &Arc<dyn ExecutionPlan>) -> bool {
            if plan.downcast_ref::<VortexTopKScanExec>().is_some() {
                return true;
            }
            plan.children().into_iter().any(contains_top_k)
        }

        fn attach_exact_event_time_bounds(
            plan: Arc<dyn ExecutionPlan>,
            bounds: &[(i64, i64)],
        ) -> Arc<dyn ExecutionPlan> {
            plan.transform_up(|node| {
                let Some(dse) = node.downcast_ref::<DataSourceExec>() else {
                    return Ok(Transformed::no(node));
                };
                let Some(fsc) = dse.data_source().downcast_ref::<FileScanConfig>() else {
                    return Ok(Transformed::no(node));
                };
                let mut next_cfg = fsc.clone();
                let mut file_i = 0_usize;
                next_cfg.file_groups = next_cfg
                    .file_groups
                    .into_iter()
                    .map(|group| {
                        let files = group
                            .into_inner()
                            .into_iter()
                            .map(|mut file| {
                                let (lo, hi) = bounds[file_i % bounds.len()];
                                file_i += 1;
                                let stats = Statistics {
                                    num_rows: Precision::Exact(3),
                                    total_byte_size: Precision::Absent,
                                    column_statistics: vec![
                                        ColumnStatistics {
                                            null_count: Precision::Exact(0),
                                            min_value: Precision::Exact(ScalarValue::Int64(Some(
                                                lo,
                                            ))),
                                            max_value: Precision::Exact(ScalarValue::Int64(Some(
                                                hi,
                                            ))),
                                            ..ColumnStatistics::new_unknown()
                                        },
                                        ColumnStatistics::new_unknown(),
                                    ],
                                };
                                file.statistics = Some(Arc::new(stats));
                                file
                            })
                            .collect();
                        datafusion::datasource::physical_plan::FileGroup::new(files)
                    })
                    .collect();
                Ok(Transformed::yes(Arc::new(DataSourceExec::new(Arc::new(
                    next_cfg,
                )))))
            })
            .expect("transform")
            .data
        }

        fn strip_file_statistics(plan: Arc<dyn ExecutionPlan>) -> Arc<dyn ExecutionPlan> {
            plan.transform_up(|node| {
                let Some(dse) = node.downcast_ref::<DataSourceExec>() else {
                    return Ok(Transformed::no(node));
                };
                let Some(fsc) = dse.data_source().downcast_ref::<FileScanConfig>() else {
                    return Ok(Transformed::no(node));
                };
                let mut next_cfg = fsc.clone();
                next_cfg.file_groups = next_cfg
                    .file_groups
                    .into_iter()
                    .map(|group| {
                        let files = group
                            .into_inner()
                            .into_iter()
                            .map(|mut file| {
                                file.statistics = None;
                                file
                            })
                            .collect();
                        datafusion::datasource::physical_plan::FileGroup::new(files)
                    })
                    .collect();
                Ok(Transformed::yes(Arc::new(DataSourceExec::new(Arc::new(
                    next_cfg,
                )))))
            })
            .expect("transform")
            .data
        }

        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, false),
        ]));
        let batch0 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![30, 10, 20])),
                Arc::new(StringArray::from(vec!["beta", "", "alpha"])),
            ],
        )
        .expect("batch0");
        let batch1 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![20, 5, 40])),
                Arc::new(StringArray::from(vec!["aardvark", "", "gamma"])),
            ],
        )
        .expect("batch1");

        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        for (idx, batch) in [&batch0, &batch1].into_iter().enumerate() {
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from(format!("data/part-{idx}.vortex"));
            let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
                .await
                .expect("open writer");
            session
                .write_options()
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown writer");
        }

        let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://topk-planner/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            runtime,
        );
        let format = Arc::new(VortexFormat::new(session));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url = ListingTableUrl::parse("memory://topk-planner/data/").expect("table url");
        let table_cfg = ListingTableConfig::new(table_url)
            .with_listing_options(opts)
            .with_schema(Arc::clone(&schema));
        let table = Arc::new(ListingTable::try_new(table_cfg).expect("listing table"));
        ctx.register_table("t", table).expect("register");

        // 1. Without exact sort-key bounds (even with `total_files > 1`),
        //    narrow Q24/Q26/Q25 all decline and stay on vectorized SortExec.
        for (label, sql) in [
            (
                "Q24_unbounded",
                "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY event_time LIMIT 2",
            ),
            (
                "Q26_unbounded",
                "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY event_time, search_phrase LIMIT 2",
            ),
            (
                "Q25_unbounded",
                "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY search_phrase LIMIT 2",
            ),
        ] {
            let plan = strip_file_statistics(
                ctx.sql(sql)
                    .await
                    .expect("sql")
                    .create_physical_plan()
                    .await
                    .expect("plan"),
            );
            let fused = fuse_vortex_plans(plan);
            assert!(
                !contains_top_k(&fused),
                "{label}: narrow Top-K without exact bounds must NOT admit VortexTopKScanExec"
            );
        }

        // 2. With exact sort-key bounds, Q24 and Q26 admit VortexTopKScanExec
        //    and match baseline; Q25 (narrow Utf8 leading key without deferred
        //    payload) declines and stays on vectorized SortExec.
        let file_bounds = [(10_i64, 30_i64), (5_i64, 40_i64)];
        for (label, sql, expect_admitted) in [
            (
                "Q24",
                "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY event_time LIMIT 2",
                true,
            ),
            (
                "Q26",
                "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY event_time, search_phrase LIMIT 2",
                true,
            ),
            (
                "Q25",
                "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY search_phrase LIMIT 2",
                false,
            ),
        ] {
            let baseline = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let plan_for_fuse = attach_exact_event_time_bounds(
                ctx.sql(sql)
                    .await
                    .expect("sql")
                    .create_physical_plan()
                    .await
                    .expect("plan"),
                &file_bounds,
            );
            let fused = fuse_vortex_plans(plan_for_fuse);
            assert_eq!(
                contains_top_k(&fused),
                expect_admitted,
                "{label}: unexpected VortexTopKScanExec admission for `{sql}`"
            );

            let out_schema = fused.schema();
            let base_batches = collect(baseline, ctx.task_ctx()).await.expect("baseline");
            let fused_batches = collect(fused, ctx.task_ctx()).await.expect("fused");
            let base_cat = concat_batches(&out_schema, &base_batches).expect("base concat");
            let fused_cat = concat_batches(&out_schema, &fused_batches).expect("fused concat");
            if label == "Q24" {
                let mut base_vals: Vec<&str> = base_cat
                    .column(0)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .expect("str")
                    .iter()
                    .flatten()
                    .collect();
                let mut fused_vals: Vec<&str> = fused_cat
                    .column(0)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .expect("str")
                    .iter()
                    .flatten()
                    .collect();
                base_vals.sort_unstable();
                fused_vals.sort_unstable();
                assert_eq!(fused_vals, base_vals, "{label}: result parity mismatch");
            } else {
                assert_eq!(
                    fused_cat, base_cat,
                    "{label}: exact ordered parity mismatch"
                );
            }
        }
    }

    /// Verifies `has_narrow_numeric_top_k_advantage` recognizes repartitioned
    /// multi-file Vortex scans whose contiguous `0..size` byte ranges coalesce
    /// back into unsliced files with exact leading sort-key bounds, while
    /// declining partial genuine byte-range subsets.
    #[test]
    fn narrow_numeric_top_k_advantage_recognizes_repartitioned_full_file_ranges() {
        use datafusion::common::stats::{ColumnStatistics, Precision, Statistics};
        use datafusion::datasource::listing::{FileRange, PartitionedFile};
        use datafusion::datasource::object_store::ObjectStoreUrl;
        use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder, FileSource};
        use datafusion::scalar::ScalarValue;

        let schema = Arc::new(Schema::new(vec![Field::new(
            "event_time",
            DataType::Int64,
            false,
        )]));
        let session = crate::oracle::vortex_scan::oracle_vortex_session();
        let source = VortexSource::new(Arc::clone(&schema).into(), session);

        let make_stats = |min_v: i64, max_v: i64| {
            Arc::new(Statistics {
                num_rows: Precision::Exact(100),
                total_byte_size: Precision::Absent,
                column_statistics: vec![ColumnStatistics {
                    null_count: Precision::Exact(0),
                    min_value: Precision::Exact(ScalarValue::Int64(Some(min_v))),
                    max_value: Precision::Exact(ScalarValue::Int64(Some(max_v))),
                    ..ColumnStatistics::new_unknown()
                }],
            })
        };

        let mut f0_a =
            PartitionedFile::new("part-0.vortex", 1000).with_statistics(make_stats(0, 99));
        f0_a.range = Some(FileRange { start: 0, end: 500 });
        let mut f0_b =
            PartitionedFile::new("part-0.vortex", 1000).with_statistics(make_stats(0, 99));
        f0_b.range = Some(FileRange {
            start: 500,
            end: 1000,
        });

        let mut f1_a =
            PartitionedFile::new("part-1.vortex", 1000).with_statistics(make_stats(100, 199));
        f1_a.range = Some(FileRange { start: 0, end: 500 });
        let mut f1_b =
            PartitionedFile::new("part-1.vortex", 1000).with_statistics(make_stats(100, 199));
        f1_b.range = Some(FileRange {
            start: 500,
            end: 1000,
        });

        let sort_expr = PhysicalSortExpr {
            expr: Arc::new(Column::new("event_time", 0)),
            options: arrow::compute::SortOptions {
                descending: false,
                nulls_first: false,
            },
        };

        // Full contiguous 0..1000 across 2 files -> coalesces to 2 unsliced bounded files -> true.
        let full_fsc = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://repart-planner").expect("url"),
            Arc::new(source.clone()) as Arc<dyn FileSource>,
        )
        .with_file_groups(vec![
            FileGroup::new(vec![f0_a.clone(), f1_a.clone()]),
            FileGroup::new(vec![f0_b, f1_b]),
        ])
        .build();
        assert!(
            has_narrow_numeric_top_k_advantage(&full_fsc, &schema, &sort_expr),
            "repartitioned contiguous 0..size multi-file scan must have narrow numeric Top-K advantage"
        );

        // Partial genuine subsets (0..500 only) -> must NOT coalesce -> false.
        let partial_fsc = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://repart-planner").expect("url"),
            Arc::new(source) as Arc<dyn FileSource>,
        )
        .with_file_groups(vec![FileGroup::new(vec![f0_a, f1_a])])
        .build();
        assert!(
            !has_narrow_numeric_top_k_advantage(&partial_fsc, &schema, &sort_expr),
            "partial byte-range subsets must NOT be treated as unsliced bounded files"
        );
    }

    /// Recursively collects all `.rs` files under `dir` in deterministic sorted order.
    fn collect_rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .expect("read oracle source directory")
            .map(|e| e.expect("dir entry").path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    /// Minimal Rust code token emitted by [`lex_rust_code_tokens`] (all
    /// comments, whitespace, and string/byte/char literals stripped with full
    /// multi-line lexical state).
    #[derive(Debug, PartialEq, Eq)]
    enum CodeToken<'a> {
        /// Identifier or keyword (e.g. `open_object_store`, `cfg`, `test`, `fn`).
        Ident(&'a str),
        /// Single punctuation byte (`{`, `}`, `.`, `(`, `)`, `#`, `[`, `]`, `;`, ...).
        Punct(u8),
    }

    /// Lexes `src` with persistent multi-line Rust lexical state (nested
    /// `/* ... */` block comments, `//` line comments, regular `"..."` /
    /// `b"..."` / `c"..."` strings, `r#"..."#` / `br#"..."#` / `cr#"..."#` raw
    /// strings, and char/byte literals `'a'` / `'\u{...}'` / `b'{'` without
    /// consuming lifetimes), returning `(1-based line, CodeToken)` pairs.
    fn lex_rust_code_tokens(src: &str) -> Vec<(usize, CodeToken<'_>)> {
        let bytes = src.as_bytes();
        let len = bytes.len();
        let mut tokens = Vec::new();
        let mut i = 0;
        let mut line = 1usize;

        while i < len {
            let b = bytes[i];

            // Whitespace.
            if b.is_ascii_whitespace() {
                if b == b'\n' {
                    line += 1;
                }
                i += 1;
                continue;
            }

            // `//` line comment.
            if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
                i += 2;
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }

            // Nested `/* ... */` block comment.
            if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                let mut depth = 1usize;
                i += 2;
                while i < len && depth > 0 {
                    if bytes[i] == b'\n' {
                        line += 1;
                        i += 1;
                    } else if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                continue;
            }

            // Raw string literals: `r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`.
            let raw_prefix_len = if b == b'r' {
                Some(1)
            } else if (b == b'b' || b == b'c') && i + 1 < len && bytes[i + 1] == b'r' {
                Some(2)
            } else {
                None
            };
            if let Some(plen) = raw_prefix_len {
                let mut j = i + plen;
                let mut hashes = 0usize;
                while j < len && bytes[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < len && bytes[j] == b'"' {
                    i = j + 1;
                    while i < len {
                        if bytes[i] == b'\n' {
                            line += 1;
                            i += 1;
                        } else if bytes[i] == b'"' {
                            i += 1;
                            let mut closing = 0usize;
                            while closing < hashes
                                && i + closing < len
                                && bytes[i + closing] == b'#'
                            {
                                closing += 1;
                            }
                            if closing == hashes {
                                i += closing;
                                break;
                            }
                        } else {
                            i += 1;
                        }
                    }
                    continue;
                }
            }

            // Regular / byte / C string literals: `"..."`, `b"..."`, `c"..."`.
            let str_start = if b == b'"' {
                Some(i + 1)
            } else if (b == b'b' || b == b'c') && i + 1 < len && bytes[i + 1] == b'"' {
                Some(i + 2)
            } else {
                None
            };
            if let Some(start) = str_start {
                i = start;
                while i < len {
                    if bytes[i] == b'\\' && i + 1 < len {
                        if bytes[i + 1] == b'\n' {
                            line += 1;
                        }
                        i += 2;
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        if bytes[i] == b'\n' {
                            line += 1;
                        }
                        i += 1;
                    }
                }
                continue;
            }

            // Char / byte literals: `'a'`, `'\n'`, `'\x7f'`, `'\u{1234}'`, `b'{'`,
            // while leaving lifetimes (`'a`, `'static`) untouched.
            let char_quote_pos = if b == b'\'' {
                Some(i)
            } else if b == b'b' && i + 1 < len && bytes[i + 1] == b'\'' {
                Some(i + 1)
            } else {
                None
            };
            if let Some(qpos) = char_quote_pos {
                let mut j = qpos + 1;
                let mut matched_end = None;
                if j < len && bytes[j] == b'\\' {
                    j += 1;
                    if j < len {
                        j += 1;
                        while j < len && bytes[j] != b'\'' && bytes[j] != b'\n' {
                            j += 1;
                        }
                        if j < len && bytes[j] == b'\'' {
                            matched_end = Some(j + 1);
                        }
                    }
                } else if j < len && bytes[j] != b'\n' && bytes[j] != b'\'' {
                    // Advance one UTF-8 scalar and check for immediate closing `'`.
                    let ch_len = src[j..].chars().next().map_or(1, char::len_utf8);
                    if j + ch_len < len && bytes[j + ch_len] == b'\'' {
                        matched_end = Some(j + ch_len + 1);
                    }
                }
                if let Some(end) = matched_end {
                    i = end;
                    continue;
                }
            }

            // Identifier / keyword.
            if b.is_ascii_alphabetic() || b == b'_' {
                let start = i;
                i += 1;
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                tokens.push((line, CodeToken::Ident(&src[start..i])));
                continue;
            }

            // Punctuation / other single byte.
            tokens.push((line, CodeToken::Punct(b)));
            i += 1;
        }

        tokens
    }

    /// Scans `src` (relative path `rel`) for production `. open_object_store (`
    /// method-call token sequences outside `#[cfg(test)]` blocks and outside
    /// `vortex_scan.rs::open_session_vortex_file`.
    ///
    /// Returns `(violations, saw_sanctioned_open)`.
    fn scan_open_object_store_calls(rel: &str, src: &str) -> (Vec<String>, bool) {
        let is_vortex_scan = rel == "vortex_scan.rs";
        let tokens = lex_rust_code_tokens(src);
        let lines: Vec<&str> = src.lines().collect();

        let mut violations = Vec::new();
        let mut saw_sanctioned_open = false;

        let mut brace_depth: usize = 0;
        let mut pending_cfg_test = false;
        let mut cfg_test_exit_depth: Option<usize> = None;
        let mut pending_sanctioned_fn = false;
        let mut sanctioned_fn_exit_depth: Option<usize> = None;

        for idx in 0..tokens.len() {
            let (line_no, ref tok) = tokens[idx];

            // Match `#[cfg(test)]` outside existing `#[cfg(test)]` blocks.
            if cfg_test_exit_depth.is_none()
                && idx + 5 < tokens.len()
                && tokens[idx].1 == CodeToken::Punct(b'#')
                && tokens[idx + 1].1 == CodeToken::Punct(b'[')
                && tokens[idx + 2].1 == CodeToken::Ident("cfg")
                && tokens[idx + 3].1 == CodeToken::Punct(b'(')
                && tokens[idx + 4].1 == CodeToken::Ident("test")
                && tokens[idx + 5].1 == CodeToken::Punct(b')')
            {
                pending_cfg_test = true;
            }

            // Match `fn open_session_vortex_file` in `vortex_scan.rs`.
            if cfg_test_exit_depth.is_none()
                && is_vortex_scan
                && idx + 1 < tokens.len()
                && tokens[idx].1 == CodeToken::Ident("fn")
                && tokens[idx + 1].1 == CodeToken::Ident("open_session_vortex_file")
            {
                pending_sanctioned_fn = true;
            }

            let in_cfg_test = cfg_test_exit_depth.is_some();
            let in_sanctioned_fn = sanctioned_fn_exit_depth.is_some();

            // Match `.` `open_object_store` `(` across arbitrary whitespace/newlines/comments.
            if !in_cfg_test
                && idx + 2 < tokens.len()
                && tokens[idx].1 == CodeToken::Punct(b'.')
                && tokens[idx + 1].1 == CodeToken::Ident("open_object_store")
                && tokens[idx + 2].1 == CodeToken::Punct(b'(')
            {
                if in_sanctioned_fn {
                    saw_sanctioned_open = true;
                } else {
                    let snippet = lines
                        .get(tokens[idx + 1].0.saturating_sub(1))
                        .map_or("", |l| l.trim());
                    violations.push(format!("{rel}:{}: {snippet}", tokens[idx + 1].0));
                }
            }

            match tok {
                CodeToken::Punct(b'{') => {
                    if pending_cfg_test && cfg_test_exit_depth.is_none() {
                        cfg_test_exit_depth = Some(brace_depth);
                        pending_cfg_test = false;
                    }
                    if pending_sanctioned_fn && sanctioned_fn_exit_depth.is_none() {
                        sanctioned_fn_exit_depth = Some(brace_depth);
                        pending_sanctioned_fn = false;
                    }
                    brace_depth += 1;
                }
                CodeToken::Punct(b'}') => {
                    brace_depth = brace_depth.saturating_sub(1);
                    if cfg_test_exit_depth == Some(brace_depth) {
                        cfg_test_exit_depth = None;
                    }
                    if sanctioned_fn_exit_depth == Some(brace_depth) {
                        sanctioned_fn_exit_depth = None;
                    }
                }
                CodeToken::Punct(b';') if brace_depth == 0 => {
                    pending_cfg_test = false;
                    pending_sanctioned_fn = false;
                }
                _ => {
                    let _ = line_no;
                }
            }
        }

        (violations, saw_sanctioned_open)
    }

    #[test]
    fn forbid_direct_open_object_store_bypasses_in_oracle() {
        // Self-test lexical edge cases: nested block comments, raw strings,
        // char literals, multiline/comment-split method calls, and #[cfg(test)].
        let synthetic = r##"
            /* outer /* inner #[cfg(test)] { .open_object_store( */
               still inside comment .open_object_store( {
            */
            const RAW: &str = r#"not code { #[cfg(test)] .open_object_store("#;
            const CH: char = '{';
            fn bad() {
                session
                    . /* split */ open_object_store
                    (store, path);
            }
            #[cfg(test)]
            mod tests {
                fn allowed_in_test() {
                    let _ = '}';
                    session.open_object_store(store, path);
                }
            }
        "##;
        let (syn_violations, syn_sanctioned) =
            scan_open_object_store_calls("synthetic.rs", synthetic);
        assert!(!syn_sanctioned);
        assert_eq!(
            syn_violations.len(),
            1,
            "expected exactly 1 multiline production bypass, got: {syn_violations:?}"
        );

        let oracle_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/oracle");
        let mut files = Vec::new();
        collect_rs_files(&oracle_root, &mut files);
        assert!(
            !files.is_empty(),
            "expected Rust source files under {}",
            oracle_root.display()
        );

        let mut violations = Vec::new();
        let mut saw_sanctioned_open = false;

        for path in files {
            let rel = path
                .strip_prefix(&oracle_root)
                .expect("relative path under src/oracle")
                .to_string_lossy()
                .replace('\\', "/");
            let content = std::fs::read_to_string(&path).expect("read oracle source file");
            let (file_violations, file_sanctioned) = scan_open_object_store_calls(&rel, &content);
            violations.extend(file_violations);
            saw_sanctioned_open |= file_sanctioned;
        }

        assert!(
            saw_sanctioned_open,
            "expected to observe sanctioned `.open_object_store(` inside vortex_scan.rs::open_session_vortex_file"
        );
        assert!(
            violations.is_empty(),
            "direct `.open_object_store(` calls in src/oracle/ production code bypass VortexStoreSession; \
             route through `vortex_scan::open_session_vortex_file` or `open_session_footer` instead:\n{}",
            violations.join("\n")
        );
    }

    /// Verifies that `extract_same_col_length_metric` requires concrete
    /// built-in DataFusion `CharacterLengthFunc` / `OctetLengthFunc` identity
    /// (declining custom UDFs that merely share the name `"character_length"`
    /// or `"octet_length"`) and declines narrowing string/binary casts such as
    /// `LargeUtf8 -> Utf8` while accepting guaranteed-lossless casts such as
    /// `Utf8 -> LargeUtf8`.
    #[test]
    fn length_metric_matcher_rejects_custom_udf_and_narrowing_string_casts() {
        use arrow::datatypes::{Field, Schema};
        use datafusion::common::config::ConfigOptions;
        use datafusion::datasource::object_store::ObjectStoreUrl;
        use datafusion::datasource::physical_plan::FileScanConfigBuilder;
        use datafusion::logical_expr::{
            ColumnarValue, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
        };
        use datafusion::physical_expr::expressions::CastExpr;
        use vortex::session::VortexSession;
        use vortex_datafusion::VortexSource;

        #[derive(Debug, PartialEq, Eq, Hash)]
        struct CustomNamedLenUdf {
            name: &'static str,
            sig: Signature,
        }

        impl ScalarUDFImpl for CustomNamedLenUdf {
            fn name(&self) -> &str {
                self.name
            }
            fn signature(&self) -> &Signature {
                &self.sig
            }
            fn return_type(&self, _arg_types: &[DataType]) -> datafusion::error::Result<DataType> {
                Ok(DataType::Int32)
            }
            fn invoke_with_args(
                &self,
                _args: ScalarFunctionArgs,
            ) -> datafusion::error::Result<ColumnarValue> {
                unreachable!("planner-only test")
            }
        }

        let raw_schema = Arc::new(Schema::new(vec![
            Field::new("s_utf8", DataType::Utf8, true),
            Field::new("s_large", DataType::LargeUtf8, true),
        ]));
        let vortex_source = Arc::new(VortexSource::new(
            Arc::clone(&raw_schema).into(),
            VortexSession::empty(),
        ));
        let file_scan_config = FileScanConfigBuilder::new(
            ObjectStoreUrl::local_filesystem(),
            Arc::clone(&vortex_source)
                as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .build();
        let leaf = MatchedLeaf {
            file_scan_config,
            vortex_source,
            raw_schema: Arc::clone(&raw_schema),
            scan_stats: None,
            cols: vec![LeafCol::Scan(0), LeafCol::Scan(1)],
            input_schema: Arc::clone(&raw_schema),
        };
        let cfg = Arc::new(ConfigOptions::default());
        let return_i32 = Arc::new(Field::new("len", DataType::Int32, true));

        // 1. Custom UDF named "character_length" MUST be declined.
        let custom_char = Arc::new(ScalarUDF::new_from_impl(CustomNamedLenUdf {
            name: "character_length",
            sig: Signature::exact(vec![DataType::Utf8], Volatility::Immutable),
        }));
        let custom_char_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
            "character_length",
            custom_char,
            vec![Arc::new(Column::new("s_utf8", 0))],
            Arc::clone(&return_i32),
            Arc::clone(&cfg),
        ));
        assert_eq!(
            extract_same_col_length_metric(&custom_char_expr, &leaf, 0),
            None,
            "custom UDF named character_length must be declined"
        );

        // 2. Custom UDF named "octet_length" MUST be declined.
        let custom_octet = Arc::new(ScalarUDF::new_from_impl(CustomNamedLenUdf {
            name: "octet_length",
            sig: Signature::exact(vec![DataType::Utf8], Volatility::Immutable),
        }));
        let custom_octet_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
            "octet_length",
            custom_octet,
            vec![Arc::new(Column::new("s_utf8", 0))],
            Arc::clone(&return_i32),
            Arc::clone(&cfg),
        ));
        assert_eq!(
            extract_same_col_length_metric(&custom_octet_expr, &leaf, 0),
            None,
            "custom UDF named octet_length must be declined"
        );

        // 3. Built-in CharacterLengthFunc with guaranteed-lossless Utf8 -> LargeUtf8 is accepted.
        let builtin_char = datafusion::functions::unicode::character_length();
        let widen_arg: Arc<dyn PhysicalExpr> = Arc::new(CastExpr::new(
            Arc::new(Column::new("s_utf8", 0)),
            DataType::LargeUtf8,
            None,
        ));
        let builtin_widen_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
            "character_length",
            Arc::clone(&builtin_char),
            vec![widen_arg],
            Arc::clone(&return_i32),
            Arc::clone(&cfg),
        ));
        assert_eq!(
            extract_same_col_length_metric(&builtin_widen_expr, &leaf, 0),
            Some(LengthMetric::CharLength),
            "built-in character_length with lossless Utf8 -> LargeUtf8 cast must be accepted"
        );

        // 4. Built-in CharacterLengthFunc with narrowing LargeUtf8 -> Utf8 MUST be declined.
        let narrow_arg: Arc<dyn PhysicalExpr> = Arc::new(CastExpr::new(
            Arc::new(Column::new("s_large", 1)),
            DataType::Utf8,
            None,
        ));
        let builtin_narrow_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
            "character_length",
            builtin_char,
            vec![narrow_arg],
            return_i32,
            cfg,
        ));
        assert_eq!(
            extract_same_col_length_metric(&builtin_narrow_expr, &leaf, 1),
            None,
            "narrowing LargeUtf8 -> Utf8 cast must not be peeled"
        );
    }

    /// Verifies that `HAVING COUNT(*) > N` / `>= N` (including reversed
    /// literal order and `AND` conjuncts) pushes [`DictHavingCountFloor`] into
    /// [`FusedDictGroupExec`] through `fuse_vortex_plans` while preserving the
    /// outer `FilterExec`, declines `OR` / negative / overflowing bounds, and
    /// matches vanilla DataFusion SQL parity end-to-end.
    #[tokio::test]
    async fn dict_group_having_count_floor_pushed_from_sql_filter_with_parity() {
        use std::collections::HashMap;

        use arrow::array::{Float64Array, Int64Array, StringViewArray};
        use arrow::datatypes::{Field, Schema};
        use arrow::record_batch::RecordBatch;
        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        use datafusion::datasource::memory::MemTable;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::physical_plan::{collect, displayable};
        use datafusion::prelude::{SessionConfig, SessionContext};
        use object_store::ObjectStoreExt as _;
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use vortex::VortexSessionDefault as _;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::session::VortexSession;
        use vortex_datafusion::VortexFormat;

        /// Recursively finds the first [`FusedDictGroupExec`] node in `plan`.
        fn find_dict_exec(plan: &Arc<dyn ExecutionPlan>) -> Option<&FusedDictGroupExec> {
            if let Some(d) = plan.downcast_ref::<FusedDictGroupExec>() {
                return Some(d);
            }
            for child in plan.children() {
                if let Some(found) = find_dict_exec(child) {
                    return Some(found);
                }
            }
            None
        }

        /// Returns `true` if `plan` contains any [`FilterExec`] node.
        fn has_filter_exec(plan: &Arc<dyn ExecutionPlan>) -> bool {
            if plan.downcast_ref::<FilterExec>().is_some() {
                return true;
            }
            plan.children().into_iter().any(has_filter_exec)
        }

        let store = Arc::new(InMemory::new());
        let vx_session = VortexSession::default();
        let schema = Arc::new(Schema::new(vec![Field::new(
            "referer",
            DataType::Utf8View,
            true,
        )]));

        // Build 3 hot hosts (count = 80 each) + 40 cold hosts (count = 3 each)
        // across 2 Vortex files.
        let mut all_batches: Vec<RecordBatch> = Vec::new();
        for file_idx in 0..2_usize {
            let mut vals: Vec<Option<String>> = Vec::new();
            for h in 0..3_usize {
                for rep in 0..40_usize {
                    if rep % 2 == 0 {
                        vals.push(Some(format!(
                            "http://www.hot{h}.example/a/{file_idx}_{rep}"
                        )));
                    } else {
                        vals.push(Some(format!(
                            "https://hot{h}.example/z/longer_path_{file_idx}_{rep}"
                        )));
                    }
                }
            }
            for c in 0..40_usize {
                vals.push(Some(format!("https://cold{c:02}.test/item/{file_idx}")));
                if file_idx == 0 {
                    vals.push(Some(format!("https://cold{c:02}.test/extra/{file_idx}")));
                }
            }
            vals.push(Some(String::new()));
            let arr = Arc::new(StringViewArray::from(vals));
            let rb = RecordBatch::try_new(Arc::clone(&schema), vec![arr]).expect("rb");
            all_batches.push(rb.clone());

            let vx_arr = vx_session
                .arrow()
                .from_arrow_record_batch(rb, &schema)
                .expect("from_arrow");
            let mut buf = Vec::new();
            vx_session
                .write_options()
                .write(&mut buf, vx_arr.to_array_stream())
                .await
                .expect("write vortex");
            let path = ObjPath::from(format!("hits/part_{file_idx}.vortex"));
            store.put(&path, buf.into()).await.expect("put");
        }

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let runtime = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("runtime");
        runtime.register_object_store(
            &url::Url::parse("memory://having/").expect("url"),
            Arc::clone(&store) as Arc<dyn object_store::ObjectStore>,
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            runtime,
        );

        let table_url = ListingTableUrl::parse("memory://having/hits/").expect("table url");
        let format = Arc::new(VortexFormat::new(vx_session));
        let listing = ListingTable::try_new(
            ListingTableConfig::new(table_url)
                .with_listing_options(ListingOptions::new(format).with_file_extension(".vortex"))
                .with_schema(Arc::clone(&schema)),
        )
        .expect("listing");
        ctx.register_table("vx_hits", Arc::new(listing))
            .expect("register vx_hits");
        ctx.register_table(
            "mem_hits",
            Arc::new(MemTable::try_new(Arc::clone(&schema), vec![all_batches]).expect("mem")),
        )
        .expect("register mem_hits");

        let sql_vx = "SELECT REGEXP_REPLACE(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS k, \
                             AVG(LENGTH(referer)) AS l, \
                             COUNT(*) AS c, \
                             MIN(referer) AS mn \
                      FROM vx_hits \
                      WHERE referer <> '' \
                      GROUP BY 1 \
                      HAVING COUNT(*) > 50 \
                      ORDER BY l DESC \
                      LIMIT 10";
        let sql_mem = sql_vx.replace("vx_hits", "mem_hits");

        let physical = ctx
            .sql(sql_vx)
            .await
            .expect("sql vx")
            .create_physical_plan()
            .await
            .expect("physical plan");
        let fused = fuse_vortex_plans(physical);
        let plan_text = format!("{}", displayable(fused.as_ref()).indent(true));
        let dict_exec = find_dict_exec(&fused)
            .unwrap_or_else(|| panic!("expected FusedDictGroupExec in plan:\n{plan_text}"));
        let floor = dict_exec.having_count_floor().unwrap_or_else(|| {
            panic!("expected having_count_floor on FusedDictGroupExec:\n{plan_text}")
        });
        assert_eq!(
            floor.min_count, 51,
            "COUNT(*) > 50 must encode min_count=51"
        );
        assert!(
            has_filter_exec(&fused),
            "outer FilterExec must remain intact:\n{plan_text}"
        );

        let fused_batches = collect(fused, ctx.task_ctx()).await.expect("collect fused");
        let ref_batches = ctx
            .sql(&sql_mem)
            .await
            .expect("sql mem")
            .collect()
            .await
            .expect("collect mem");

        let collect_map = |batches: &[RecordBatch]| -> HashMap<String, (f64, i64, String)> {
            let mut out = HashMap::new();
            for b in batches {
                let ks = b
                    .column(0)
                    .as_any()
                    .downcast_ref::<StringViewArray>()
                    .expect("k");
                let ls = b
                    .column(1)
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .expect("l");
                let cs = b
                    .column(2)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("c");
                let mns = b
                    .column(3)
                    .as_any()
                    .downcast_ref::<StringViewArray>()
                    .expect("mn");
                for r in 0..b.num_rows() {
                    out.insert(
                        ks.value(r).to_owned(),
                        (ls.value(r), cs.value(r), mns.value(r).to_owned()),
                    );
                }
            }
            out
        };

        let got = collect_map(&fused_batches);
        let exp = collect_map(&ref_batches);
        assert_eq!(got.len(), 3, "only the 3 hot hosts have count > 50");
        assert_eq!(got.len(), exp.len());
        for (k, (el, ec, emn)) in &exp {
            let (gl, gc, gmn) = got.get(k).expect("matching host");
            assert_eq!(gc, ec);
            assert_eq!(gmn, emn);
            assert!((gl - el).abs() < 1e-9);
        }

        // Unit checks on `extract_having_count_floor` for OR, negative, and reversed bounds.
        let aggs = vec![
            DictGroupAggKind::AvgLengthSameCol {
                metric: LengthMetric::CharLength,
            },
            DictGroupAggKind::CountStar,
        ];
        let reversed: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
            Arc::new(Literal::new(ScalarValue::Int64(Some(50)))),
            Operator::LtEq,
            Arc::new(Column::new("c", 2)),
        ));
        assert_eq!(
            extract_having_count_floor(&reversed, &aggs),
            Some(DictHavingCountFloor {
                count_agg_idx: 1,
                min_count: 50,
            })
        );
        let or_expr: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
            Arc::clone(&reversed),
            Operator::Or,
            Arc::new(BinaryExpr::new(
                Arc::new(Column::new("c", 2)),
                Operator::Gt,
                Arc::new(Literal::new(ScalarValue::Int64(Some(10)))),
            )),
        ));
        assert_eq!(extract_having_count_floor(&or_expr, &aggs), None);
        let neg_expr: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
            Arc::new(Column::new("c", 2)),
            Operator::Gt,
            Arc::new(Literal::new(ScalarValue::Int64(Some(-5)))),
        ));
        assert_eq!(extract_having_count_floor(&neg_expr, &aggs), None);
        assert_eq!(pool.reserved(), 0);
    }
}
