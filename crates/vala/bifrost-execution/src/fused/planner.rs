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
//! Grouped aggregates no fused operator takes go to
//! [`crate::aggregate_exec::planner::fuse_vortex_plans`].

use std::any::Any;
use std::sync::Arc;

use arrow::datatypes::{DataType, FieldRef, SchemaRef};
use datafusion::common::tree_node::{Transformed, TreeNode as _, TreeNodeRecursion};
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::logical_expr::Operator;
use datafusion::physical_expr::expressions::{
    BinaryExpr, CastExpr, Column, DynamicFilterPhysicalExpr, Literal,
};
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
use super::distinct_exec::spec::{
    DistinctColSpec, DistinctValKind, FusedDistinctSpec, RiderColSpec,
};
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
pub(crate) mod leaf;
use self::leaf::{
    LeafCol, LeafMatchOptions, MatchedLeaf, compose_expr_onto_raw, intern_col, is_count_star_aggr,
    is_minmax_numeric_type, is_numeric_agg_input, match_vortex_leaf_with, peel_exchange,
    unwrap_lossless_numeric_expr,
};
use crate::vortex_scan::vector::arrow::is_str_or_bin_type;

/// Rewrites eligible Vortex-backed physical subtrees in `plan` into
/// fused operators, passing grouped aggregates none of them takes to
/// [`crate::aggregate_exec::planner::fuse_vortex_plans`].
#[must_use]
pub fn fuse_vortex_plans(plan: Arc<dyn ExecutionPlan>) -> Arc<dyn ExecutionPlan> {
    let fused = rewrite_fused_plans(plan, false);
    if fused.downcast_ref::<DistributedExec>().is_some() || passes_through_network_boundary(&fused)
    {
        return fused;
    }
    crate::aggregate_exec::planner::fuse_vortex_plans(fused)
}

/// Rewrites eligible Vortex-backed physical subtrees on a distributed Oracle
/// worker, preserving the pre-order node count of each replaced subtree so
/// `datafusion-distributed` stage metric folding aligns with the leader's
/// serialized stage plan.
#[must_use]
pub fn fuse_worker_vortex_plans(plan: Arc<dyn ExecutionPlan>) -> Arc<dyn ExecutionPlan> {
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
        // Journey 3.3 deep-offset Top-K pushdown: carry `OFFSET` into final
        // single-key `FrontLight` count-DESC rendering (without `HAVING` or a
        // secondary sort key) and consume offset once.
        if let Some(rewritten) = try_push_dict_group_top_k_with_offset(&node) {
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
            compute_stats: true,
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

/// Strips ONLY [`DynamicFilterPhysicalExpr`] conjuncts whose
/// [`PhysicalExpr::expression_id`] belongs to `owned_dyn_ids` (the dynamic
/// filters produced by the scalar `AggregateExec` being fused away), leaving
/// every real `WHERE` predicate and every unrelated dynamic filter (including
/// same-column or empty-children filters from other operators) intact.
fn strip_owned_dynamic_filters(
    source: Arc<vortex_datafusion::VortexSource>,
    owned_dyn_ids: &std::collections::HashSet<u64>,
) -> Arc<vortex_datafusion::VortexSource> {
    if owned_dyn_ids.is_empty() {
        return source;
    }
    let Some(pred) = source.predicate() else {
        return source;
    };
    let is_owned = |expr: &Arc<dyn PhysicalExpr>| -> bool {
        (expr.as_ref() as &dyn Any)
            .downcast_ref::<DynamicFilterPhysicalExpr>()
            .is_some()
            && expr
                .expression_id()
                .is_some_and(|id| owned_dyn_ids.contains(&id))
    };
    let conjuncts = datafusion::physical_expr::utils::split_conjunction(pred);
    if !conjuncts.iter().any(|expr| is_owned(expr)) {
        return source;
    }
    let kept: Vec<_> = conjuncts
        .into_iter()
        .filter(|expr| !is_owned(expr))
        .map(Arc::clone)
        .collect();
    let base = source.as_ref().clone().without_predicates();
    if kept.is_empty() {
        return Arc::new(base);
    }
    datafusion::datasource::physical_plan::FileSource::try_pushdown_filters(
        &base,
        kept,
        &datafusion::config::ConfigOptions::default(),
    )
    .ok()
    .and_then(|prop| prop.updated_node)
    .and_then(|node| {
        node.downcast_ref::<vortex_datafusion::VortexSource>()
            .cloned()
    })
    .map_or(source, Arc::new)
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
    // Strip ONLY orphaned DynamicFilterPhysicalExpr conjuncts whose
    // `expression_id()` matches a dynamic filter produced by the scalar
    // `AggregateExec`(s) being replaced, leaving real WHERE predicates and
    // unrelated dynamic filters (even on the same column) intact.
    let mut owned_dyn_ids = std::collections::HashSet::new();
    for expr in outer
        .dynamic_expressions_produced()
        .into_iter()
        .chain(bottom_agg.dynamic_expressions_produced())
    {
        if let Some(id) = expr.expression_id() {
            owned_dyn_ids.insert(id);
        }
    }
    let vortex_source = strip_owned_dynamic_filters(leaf.vortex_source, &owned_dyn_ids);
    let has_filter = vortex_source.predicate().is_some();

    let exec = FusedScalarAggregateExec::from_spec(FusedScalarSpec {
        file_scan_config: leaf.file_scan_config,
        vortex_source,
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

/// Peeled optional pure projection and underlying candidate node below a sort.
type PureProjUnderSort<'a> = (Option<Arc<dyn ExecutionPlan>>, &'a Arc<dyn ExecutionPlan>);

/// Returns `true` when `proj` contains only pure [`Column`] or [`Literal`]
/// expressions, guaranteeing skipped rows cannot elide fallible or volatile
/// computations.
fn is_pure_col_or_lit_proj(proj: &ProjectionExec) -> bool {
    proj.expr().iter().all(|pe| {
        let expr_any = pe.expr.as_ref() as &dyn Any;
        expr_any.downcast_ref::<Column>().is_some() || expr_any.downcast_ref::<Literal>().is_some()
    })
}

/// Peels an optional exchange and an optional pure `Column`/`Literal`
/// `ProjectionExec` below `sort.input()`, returning `(between_proj, agg_candidate)`.
///
/// Restricting to pure `Column`/`Literal` projections guarantees pruning losing
/// groups before the projection cannot skip fallible or volatile expressions.
fn peel_pure_proj_under_sort(sort: &SortExec) -> Option<PureProjUnderSort<'_>> {
    let after_sort_exchange = peel_exchange(sort.input());
    if let Some(proj) = after_sort_exchange.downcast_ref::<ProjectionExec>() {
        if !is_pure_col_or_lit_proj(proj) {
            return None;
        }
        Some((
            Some(Arc::clone(after_sort_exchange)),
            peel_exchange(proj.input()),
        ))
    } else {
        Some((None, after_sort_exchange))
    }
}

/// Wrapper node peeled between an outer `GlobalLimitExec` and `SortExec`.
enum LimitSortWrapper {
    /// Pure `Column`/`Literal` projection preserved above the rewritten sort.
    Projection(Arc<dyn ExecutionPlan>),
    /// Partition-local limit whose fetch is rewritten to the visible `fetch`.
    LocalLimit,
}

/// Checks that a peeled `SortPreservingMergeExec` carries `retention_limit`
/// and orders on the exact same single column and options as `sort` after
/// mapping through any intervening pure projections.
fn spm_matches_sort(
    spm: &SortPreservingMergeExec,
    sort: &SortExec,
    retention_limit: usize,
    wrappers_after_spm: &[LimitSortWrapper],
) -> bool {
    if spm.fetch() != Some(retention_limit) || spm.expr().len() != 1 || sort.expr().len() != 1 {
        return false;
    }
    let spm_primary = spm.expr().first();
    let sort_primary = sort.expr().first();
    if spm_primary.options != sort_primary.options {
        return false;
    }
    let Some(mut col_idx) = (spm_primary.expr.as_ref() as &dyn Any)
        .downcast_ref::<Column>()
        .map(Column::index)
    else {
        return false;
    };
    for wrapper in wrappers_after_spm {
        if let LimitSortWrapper::Projection(proj_plan) = wrapper {
            let Some(next_idx) = map_sort_col_through_proj(Some(proj_plan), col_idx) else {
                return false;
            };
            col_idx = next_idx;
        }
    }
    (sort_primary.expr.as_ref() as &dyn Any)
        .downcast_ref::<Column>()
        .is_some_and(|c| c.index() == col_idx)
}

/// Peeled wrapper chain between an outer `GlobalLimitExec` and its underlying
/// `SortExec`, plus the optional `SortPreservingMergeExec` info.
type PeeledLimitSort<'a> = (
    Vec<LimitSortWrapper>,
    Option<(&'a SortPreservingMergeExec, usize)>,
    &'a SortExec,
);

/// Peels pure `ProjectionExec`, matching `LocalLimitExec`, and an optional
/// `SortPreservingMergeExec` between `glim` and its underlying `SortExec`.
fn peel_limit_to_sort(
    glim: &GlobalLimitExec,
    retention_limit: usize,
) -> Option<PeeledLimitSort<'_>> {
    let mut wrappers = Vec::new();
    let mut spm_info: Option<(&SortPreservingMergeExec, usize)> = None;
    let mut cur = glim.input();
    loop {
        if let Some(proj) = cur.downcast_ref::<ProjectionExec>() {
            if !is_pure_col_or_lit_proj(proj) {
                return None;
            }
            wrappers.push(LimitSortWrapper::Projection(Arc::clone(cur)));
            cur = proj.input();
        } else if let Some(llim) = cur.downcast_ref::<LocalLimitExec>() {
            if llim.fetch() != retention_limit {
                return None;
            }
            wrappers.push(LimitSortWrapper::LocalLimit);
            cur = llim.input();
        } else if let Some(spm) = cur.downcast_ref::<SortPreservingMergeExec>() {
            if spm_info.is_some() || spm.fetch() != Some(retention_limit) {
                return None;
            }
            spm_info = Some((spm, wrappers.len()));
            cur = spm.input();
        } else {
            break;
        }
    }
    let sort = cur.downcast_ref::<SortExec>()?;
    if sort.fetch()? != retention_limit {
        return None;
    }
    match spm_info {
        Some((spm, spm_idx)) => {
            if !spm_matches_sort(spm, sort, retention_limit, &wrappers[spm_idx..]) {
                return None;
            }
        }
        None if cur.properties().output_partitioning().partition_count() != 1 => return None,
        None => {}
    }
    Some((wrappers, spm_info, sort))
}

/// Matched `(between_proj, fused_dict_exec, top_k)` for a `SortExec` sitting
/// over a completed count-descending [`FusedDictGroupExec`] aggregate.
type MatchedDictGroupTopK = (
    Option<Arc<dyn ExecutionPlan>>,
    Arc<dyn ExecutionPlan>,
    DictTopKSpec,
);

/// Matches `sort` over an eligible completed (`Single`/`Final`)
/// dictionary-group `AggregateExec` with descending count ordering and an
/// optional secondary group-key tie-break (when `allow_secondary_key` is true).
fn match_dict_group_top_k_sort(
    sort: &SortExec,
    limit: usize,
    allow_secondary_key: bool,
) -> Option<MatchedDictGroupTopK> {
    if limit == 0 {
        return None;
    }
    let sort_exprs = sort.expr();
    let max_keys = if allow_secondary_key { 2 } else { 1 };
    if sort_exprs.is_empty() || sort_exprs.len() > max_keys {
        return None;
    }

    let (between_proj, agg_candidate) = peel_pure_proj_under_sort(sort)?;

    // Primary sort key must be a descending count aggregate column (`agg_col >= 1`).
    let primary = sort_exprs.first();
    if !primary.options.descending {
        return None;
    }
    let primary_sort_col = (primary.expr.as_ref() as &dyn Any)
        .downcast_ref::<Column>()?
        .index();
    let primary_agg_col = map_sort_col_through_proj(between_proj.as_ref(), primary_sort_col)?;
    if primary_agg_col == 0 {
        return None;
    }
    let count_agg_idx = primary_agg_col - 1;

    // Optional secondary sort key must be the single group key (`agg_col == 0`).
    let key_tie_break = if let Some(sec) = sort_exprs.get(1) {
        let sec_sort_col = (sec.expr.as_ref() as &dyn Any)
            .downcast_ref::<Column>()?
            .index();
        let sec_agg_col = map_sort_col_through_proj(between_proj.as_ref(), sec_sort_col)?;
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

    Some((
        between_proj,
        fused,
        DictTopKSpec {
            limit,
            count_agg_idx,
            key_tie_break,
        },
    ))
}

/// Pushes a `GlobalLimitExec(skip > 0, fetch = Some(F))` offset into a local
/// single-key `FrontLight` count-DESC [`FusedDictGroupExec`] when no `HAVING`
/// filter or secondary sort key is present.
///
/// Retains `skip + fetch` candidates through full aggregation and cutoff tie
/// resolution, consumes `skip` once during final winner rendering so only the
/// surviving visible interval is decoded into Arrow, preserves pure projections,
/// drops any redundant `SortPreservingMergeExec` once the fused child emits one
/// partition, rewrites outer `SortExec`/`LocalLimitExec` fetch to `fetch`, and
/// rewrites the outer `GlobalLimitExec` to `skip = 0` so offset is never
/// applied twice.
fn try_push_dict_group_top_k_with_offset(
    node: &Arc<dyn ExecutionPlan>,
) -> Option<Arc<dyn ExecutionPlan>> {
    let glim = node.downcast_ref::<GlobalLimitExec>()?;
    let skip = glim.skip();
    let fetch = glim.fetch()?;
    if skip == 0 || fetch == 0 {
        return None;
    }
    let retention_limit = skip.checked_add(fetch)?;
    let (wrappers, _spm_info, sort) = peel_limit_to_sort(glim, retention_limit)?;
    let (between_proj, fused, top_k) = match_dict_group_top_k_sort(sort, retention_limit, false)?;
    let dict_exec = fused.downcast_ref::<FusedDictGroupExec>()?;
    if !super::grouped_exec::is_front_light_engine_eligible(dict_exec.spec(), Some(top_k), None) {
        return None;
    }

    let bounded: Arc<dyn ExecutionPlan> = Arc::new(
        dict_exec
            .with_top_k_cloned(Some(top_k))
            .with_top_k_offset(skip),
    );
    let new_sort: Arc<dyn ExecutionPlan> = Arc::new(
        SortExec::new(sort.expr().clone(), Arc::clone(&bounded))
            .with_fetch(Some(fetch))
            .with_preserve_partitioning(false),
    );
    let mut wrapped = rewrap_sort_and_optional_proj(&new_sort, between_proj, bounded)?;
    for wrapper in wrappers.into_iter().rev() {
        wrapped = match wrapper {
            LimitSortWrapper::Projection(proj) => proj
                .replace_children(
                    vec![wrapped],
                    ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute),
                )
                .ok()?,
            LimitSortWrapper::LocalLimit => Arc::new(LocalLimitExec::new(wrapped, fetch)),
        };
    }
    Some(Arc::new(GlobalLimitExec::new(wrapped, 0, Some(fetch))))
}

/// Maps a `SortExec` column index through an optional pure `ProjectionExec`
/// back to the underlying `AggregateExec` output column index.
fn map_sort_col_through_proj(
    between_proj: Option<&Arc<dyn ExecutionPlan>>,
    sort_col_idx: usize,
) -> Option<usize> {
    match between_proj {
        Some(proj_plan) => {
            let proj = proj_plan.downcast_ref::<ProjectionExec>()?;
            let proj_expr = proj.expr().get(sort_col_idx)?;
            (proj_expr.expr.as_ref() as &dyn Any)
                .downcast_ref::<Column>()
                .map(Column::index)
        }
        None => Some(sort_col_idx),
    }
}

/// Re-wraps a bounded fused child plan under an optional `ProjectionExec` and
/// the outer `SortExec` node while recomputing equivalence properties.
fn rewrap_sort_and_optional_proj(
    node: &Arc<dyn ExecutionPlan>,
    between_proj: Option<Arc<dyn ExecutionPlan>>,
    bounded: Arc<dyn ExecutionPlan>,
) -> Option<Arc<dyn ExecutionPlan>> {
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
    let (between_proj, fused, top_k) = match_dict_group_top_k_sort(sort, limit, true)?;
    let dict_exec = fused.downcast_ref::<FusedDictGroupExec>()?;
    let bounded: Arc<dyn ExecutionPlan> = Arc::new(dict_exec.with_top_k_cloned(Some(top_k)));
    rewrap_sort_and_optional_proj(node, between_proj, bounded)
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

    let (between_proj, agg_candidate) = peel_pure_proj_under_sort(sort)?;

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
    let width = spec.distinct_spec.group_width();
    if width == 0 {
        return None;
    }

    let primary = sort_exprs.first();
    let primary_sort_col = (primary.expr.as_ref() as &dyn Any)
        .downcast_ref::<Column>()?
        .index();
    let primary_agg_col = map_sort_col_through_proj(between_proj.as_ref(), primary_sort_col)?;
    let primary_raw_col = *spec.output_col_remap.get(primary_agg_col)?;
    let aggregate_idx = primary_raw_col.checked_sub(width)?;
    let num_distincts = spec.distinct_spec.distincts.len();
    let order_by = if aggregate_idx < num_distincts {
        DistinctTopKOrderBy::DistinctCount(aggregate_idx)
    } else {
        let rider_idx = aggregate_idx - num_distincts;
        if rider_idx >= spec.distinct_spec.riders.len() {
            return None;
        }
        DistinctTopKOrderBy::Rider(rider_idx)
    };

    let key_tie_break = if let Some(sec) = sort_exprs.get(1) {
        if width > 1 {
            return None;
        }
        let sec_sort_col = (sec.expr.as_ref() as &dyn Any)
            .downcast_ref::<Column>()?
            .index();
        let sec_agg_col = map_sort_col_through_proj(between_proj.as_ref(), sec_sort_col)?;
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
    rewrap_sort_and_optional_proj(node, between_proj, bounded)
}

// ---------------------------------------------------------------------------
// Journey 3.4: Exact COUNT(DISTINCT) with ordinary aggregate riders
// ---------------------------------------------------------------------------

/// Returns `true` when `agg` carries clauses unsupported by
/// [`FusedDistinctRidersExec`] (`FILTER`, `LIMIT`/`fetch`, `GROUPING SETS`,
/// `> 2` group columns, or `ORDER BY` inside aggregates).
fn has_unsupported_distinct_clauses(agg: &AggregateExec) -> bool {
    agg.fetch().is_some()
        || agg.group_expr().expr().len() > 2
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

/// Matches the first `width` grouping expressions of `agg` onto raw leaf
/// columns with supported distinct group key types (`width <= 2`).
fn match_distinct_group_cols(
    agg: &AggregateExec,
    width: usize,
    leaf: &MatchedLeaf,
) -> Option<Vec<(usize, DataType)>> {
    if width > 2 || width > agg.group_expr().expr().len() {
        return None;
    }
    let mut group_cols = Vec::with_capacity(width);
    for (g_expr, _) in agg.group_expr().expr().iter().take(width) {
        let composed = compose_expr_onto_raw(g_expr, leaf)?;
        let col = (composed.as_ref() as &dyn Any).downcast_ref::<Column>()?;
        let dt = leaf.raw_schema.field(col.index()).data_type().clone();
        if !is_supported_distinct_group_key_type(&dt) {
            return None;
        }
        group_cols.push((col.index(), dt));
    }
    Some(group_cols)
}

/// Computes the output column remap and expected Arrow types for
/// `emit_merged_batch` (`[group_key_0..G, distinct_0..D, rider_0..R]`, where
/// `Avg` emits 2 columns in `Partial` mode).
fn build_distinct_output_layout(
    distinct_spec: &FusedDistinctSpec,
    aggr_slots: &[(bool, usize)],
) -> (Vec<usize>, Vec<DataType>) {
    let group_offset = distinct_spec.group_cols.len();
    let num_distincts = distinct_spec.distincts.len();
    let is_partial = distinct_spec.output_mode.is_partial();
    let mut rider_col_starts = Vec::with_capacity(distinct_spec.riders.len());
    let mut cursor = group_offset + num_distincts;
    for r in &distinct_spec.riders {
        rider_col_starts.push(cursor);
        let width = match (&r.kind, is_partial) {
            (RiderKind::Avg { .. }, true) => 2,
            _ => 1,
        };
        cursor += width;
    }

    let mut output_col_remap = Vec::with_capacity(cursor);
    let mut expected_types = Vec::with_capacity(cursor);
    for (g_pos, (_, gdt)) in distinct_spec.group_cols.iter().enumerate() {
        let logical = match gdt {
            DataType::Dictionary(_, val_dt) => val_dt.as_ref().clone(),
            other => other.clone(),
        };
        output_col_remap.push(g_pos);
        expected_types.push(logical);
    }
    for &(is_distinct, idx) in aggr_slots {
        if is_distinct {
            output_col_remap.push(group_offset + idx);
            if is_partial {
                let item_dt = match &distinct_spec.distincts[idx].data_type {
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
            match &distinct_spec.riders[idx].kind {
                RiderKind::CountStar | RiderKind::Count { .. } => {
                    output_col_remap.push(start);
                    expected_types.push(DataType::Int64);
                }
                RiderKind::Sum { output_type, .. } => {
                    output_col_remap.push(start);
                    expected_types.push(output_type.clone());
                }
                RiderKind::Avg { .. } if is_partial => {
                    output_col_remap.push(start);
                    output_col_remap.push(start + 1);
                    expected_types.push(DataType::UInt64);
                    expected_types.push(DataType::Float64);
                }
                RiderKind::Avg { .. } => {
                    output_col_remap.push(start);
                    expected_types.push(DataType::Float64);
                }
                RiderKind::Min { data_type } | RiderKind::Max { data_type } => {
                    output_col_remap.push(start);
                    expected_types.push(data_type.clone());
                }
            }
        }
    }
    (output_col_remap, expected_types)
}

/// Validates that `expected_types` matches `out_schema`'s field data types,
/// permitting differing inner `List` field names/nullability in `Partial` mode.
fn validate_distinct_output_schema(expected_types: &[DataType], out_schema: &SchemaRef) -> bool {
    if expected_types.len() != out_schema.fields().len() {
        return false;
    }
    expected_types
        .iter()
        .zip(out_schema.fields())
        .all(|(exp, actual)| {
            if exp == actual.data_type() {
                return true;
            }
            match (exp, actual.data_type()) {
                (DataType::List(e_f), DataType::List(a_f)) => e_f.data_type() == a_f.data_type(),
                _ => false,
            }
        })
}

/// Builds and validates [`FusedDistinctRidersExec`] from matched distincts,
/// riders, and their original aggregate output positions.
fn build_fused_distinct_exec(
    leaf: MatchedLeaf,
    distinct_spec: FusedDistinctSpec,
    rider_empty_is_null: Vec<bool>,
    aggr_slots: &[(bool, usize)],
    out_schema: SchemaRef,
    metric_topology_child: Option<Arc<dyn ExecutionPlan>>,
) -> Option<Arc<dyn ExecutionPlan>> {
    if distinct_spec.distincts.is_empty() {
        return None;
    }
    let (output_col_remap, expected_types) =
        build_distinct_output_layout(&distinct_spec, aggr_slots);
    if !validate_distinct_output_schema(&expected_types, &out_schema) {
        return None;
    }

    let has_filter = leaf.vortex_source.predicate().is_some();
    let exec = FusedDistinctRidersExec::from_spec(FusedDistinctRidersSpec {
        file_scan_config: leaf.file_scan_config,
        vortex_source: leaf.vortex_source,
        raw_schema: leaf.raw_schema,
        distinct_spec,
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

    let group_cols =
        match_distinct_group_cols(bottom_agg, bottom_agg.group_expr().expr().len(), &leaf)?;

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
        FusedDistinctSpec {
            group_cols,
            distincts,
            riders,
            output_mode,
        },
        rider_empty_is_null,
        &aggr_slots,
        outer.schema(),
        topology_child,
    )
}

/// Resolves and validates the inner `AggregateExec` below `outer_bottom` in a
/// DataFusion `SingleDistinctToGroupBy` 2-level lowering.
fn match_inner_distinct_group_agg(outer_bottom: &AggregateExec) -> Option<&AggregateExec> {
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
    if outer_group_len > 2
        || inner_group_len != outer_group_len + 1
        || outer_bottom.aggr_expr().is_empty()
    {
        return None;
    }

    for (i, (expr, _)) in outer_bottom.group_expr().expr().iter().enumerate() {
        let c = (expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
        if c.index() != i {
            return None;
        }
    }
    Some(inner_bottom)
}

/// Matched distincts, riders, empty-null flags, and aggregate slot mapping for
/// a 2-level `SingleDistinctToGroupBy` plan.
type MatchedSingleDistinctAggrs = (
    Vec<DistinctColSpec>,
    Vec<RiderColSpec>,
    Vec<bool>,
    Vec<(bool, usize)>,
);

/// Matches all outer aggregate expressions in a `SingleDistinctToGroupBy` plan
/// against `inner_bottom`'s distinct column and inner rider aggregates.
fn match_single_distinct_outer_aggrs(
    outer_bottom: &AggregateExec,
    inner_bottom: &AggregateExec,
    outer_group_len: usize,
    leaf: &MatchedLeaf,
) -> Option<MatchedSingleDistinctAggrs> {
    let inner_group_len = inner_bottom.group_expr().expr().len();
    let (distinct_expr, _) = &inner_bottom.group_expr().expr()[outer_group_len];
    let composed_distinct = compose_expr_onto_raw(distinct_expr, leaf)?;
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
            let rider = match_distinct_rider_aggr(inner_aggr, leaf)?;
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
    Some((distincts, riders, rider_empty_is_null, aggr_slots))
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

    let inner_bottom = match_inner_distinct_group_agg(outer_bottom)?;
    let outer_group_len = outer_bottom.group_expr().expr().len();
    let leaf = match_vortex_leaf(inner_bottom.input())?;
    let group_cols = match_distinct_group_cols(inner_bottom, outer_group_len, &leaf)?;
    let (distincts, riders, rider_empty_is_null, aggr_slots) =
        match_single_distinct_outer_aggrs(outer_bottom, inner_bottom, outer_group_len, &leaf)?;

    let topology_child = preserve_metric_topology.then(|| Arc::clone(outer.input()));
    build_fused_distinct_exec(
        leaf,
        FusedDistinctSpec {
            group_cols,
            distincts,
            riders,
            output_mode,
        },
        rider_empty_is_null,
        &aggr_slots,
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

/// Combines two optional fetch limits by taking the tighter bound.
#[inline]
fn fold_opt_fetch(acc: Option<usize>, next: Option<usize>) -> Option<usize> {
    match (acc, next) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Matched sort chain extracted from either a `SortPreservingMergeExec`
/// subtree or a direct `SortExec`.
type MatchedSortChain<'a> = (
    LexOrdering,
    Option<usize>,
    &'a Arc<dyn ExecutionPlan>,
    Option<Vec<usize>>,
    bool,
);

/// Matches `SortPreservingMergeExec` -> `[NetworkBoundary]` ->
/// `[SortPreservingMergeExec]` -> `[ProjectionExec]` -> `SortExec`, verifying
/// that merge ordering matches the underlying `SortExec`.
fn match_sort_preserving_merge_chain(
    spm: &SortPreservingMergeExec,
) -> Option<MatchedSortChain<'_>> {
    let (mut spm_input, crossed) = if spm.input().is_network_boundary() {
        let stage_plan = spm.input().children().into_iter().next()?;
        (stage_plan, true)
    } else {
        (spm.input(), false)
    };
    let mut inner_map: Option<Vec<usize>> = None;
    let mut inner_fetch: Option<usize> = spm.fetch();
    loop {
        if crossed && let Some(inner_spm) = spm_input.downcast_ref::<SortPreservingMergeExec>() {
            inner_fetch = fold_opt_fetch(inner_fetch, inner_spm.fetch());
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
            inner_fetch = fold_opt_fetch(inner_fetch, glim.fetch());
            spm_input = glim.input();
        } else if let Some(llim) = spm_input.downcast_ref::<LocalLimitExec>() {
            inner_fetch = fold_opt_fetch(inner_fetch, Some(llim.fetch()));
            spm_input = llim.input();
        } else {
            break;
        }
    }
    let sort = spm_input.downcast_ref::<SortExec>()?;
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
    let effective_fetch = fold_opt_fetch(inner_fetch, sort.fetch());
    Some((
        sort.expr().clone(),
        effective_fetch,
        sort.input(),
        inner_map,
        crossed,
    ))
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

    let (sort_exprs, sort_fetch, sort_input, inner_proj, crossed_network_boundary) =
        if let Some(spm) = cur.downcast_ref::<SortPreservingMergeExec>() {
            match_sort_preserving_merge_chain(spm)?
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

/// Returns `true` when `agg` has no `GROUPING SETS`, `FILTER`, `DISTINCT`, or
/// aggregate `ORDER BY`, and carries at least one aggregate expression.
fn has_supported_two_pass_clauses(agg: &AggregateExec) -> bool {
    agg.group_expr().groups().len() <= 1
        && agg.filter_expr().iter().all(Option::is_none)
        && !agg.aggr_expr().is_empty()
        && agg
            .aggr_expr()
            .iter()
            .all(|a| !a.is_distinct() && a.order_bys().is_empty())
}

/// Maps a `SortExec` expression through an optional column slice projection
/// back to an `AggregateExec` output column index.
fn map_two_pass_sort_col_slice(
    se: &PhysicalSortExpr,
    between_proj: Option<&[usize]>,
) -> Option<usize> {
    let idx = (se.expr.as_ref() as &dyn Any)
        .downcast_ref::<Column>()?
        .index();
    match between_proj {
        Some(m) => m.get(idx).copied(),
        None => Some(idx),
    }
}

/// Maps a `SortExec` expression through an optional projection between
/// `AggregateExec` and `SortExec` back to an `AggregateExec` output column index.
fn map_two_pass_sort_col(
    se: &PhysicalSortExpr,
    between_proj: Option<&BetweenAggProj<'_>>,
) -> Option<usize> {
    let idx = (se.expr.as_ref() as &dyn Any)
        .downcast_ref::<Column>()?
        .index();
    match between_proj {
        Some(BetweenAggProj::Simple(m)) => m.get(idx).copied(),
        Some(BetweenAggProj::Computed(exprs)) => (exprs.get(idx)?.expr.as_ref() as &dyn Any)
            .downcast_ref::<Column>()
            .map(Column::index),
        None => Some(idx),
    }
}

/// Resolved primary and secondary sort-order metadata for two-pass grouped Top-K.
struct TwoPassSortOrders {
    /// Index of the primary `COUNT(*)` aggregate when ordering by `COUNT(*) DESC`.
    primary_count_star_aggr_idx: Option<usize>,
    /// Classified primary sort order kind.
    primary_order: PrimaryOrderKind,
    /// Optional pass-1 scalar key position pinned by a secondary tie-breaker.
    pinned_scalar_pos: Option<usize>,
    /// Classified secondary tie-break ordering.
    secondary_scalar_order: Option<SecondaryScalarOrder>,
}

/// Classifies primary and secondary sort expressions against `outer_agg`.
fn extract_two_pass_sort_orders(
    sort_exprs: &LexOrdering,
    outer_agg: &AggregateExec,
    group_len: usize,
    between_proj: Option<&BetweenAggProj<'_>>,
) -> TwoPassSortOrders {
    let primary_se = sort_exprs.first();
    let primary_count_star_aggr_idx =
        map_two_pass_sort_col(primary_se, between_proj).and_then(|col_idx| {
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
    let (pinned_scalar_pos, secondary_scalar_order) = match sort_exprs.len() {
        1 => (None, Some(SecondaryScalarOrder::Unspecified)),
        2 => {
            let sec_se = &sort_exprs[1];
            match map_two_pass_sort_col(sec_se, between_proj) {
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
    TwoPassSortOrders {
        primary_count_star_aggr_idx,
        primary_order,
        pinned_scalar_pos,
        secondary_scalar_order,
    }
}

/// Evaluates the two-pass profitability & scalar-key selection gate
/// (`second_read_pays`) from scan statistics, returning the winning pass-1
/// scalar key position when profitable.
fn select_two_pass_scalar_key(
    leaf: &MatchedLeaf,
    group_scan_cols: &[(usize, DataType)],
    group_is_computed: &[bool],
    riders: &[RiderColSpec],
    pinned_scalar_pos: Option<usize>,
    retention_bound: usize,
) -> Option<usize> {
    let fsc_stats = leaf.file_scan_config.statistics();
    let scan_stats = leaf.scan_stats.as_deref().unwrap_or(&fsc_stats);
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
    let col_stats_aligned = scan_stats.column_statistics.len() == leaf.raw_schema.fields().len();
    let cost_columns: Vec<super::admission::TwoPassColumnCostInput> = group_scan_cols
        .iter()
        .enumerate()
        .map(|(pos, (scan_idx, dt))| {
            let is_computed = group_is_computed.get(pos).copied().unwrap_or(false);
            let col_stats = col_stats_aligned
                .then(|| scan_stats.column_statistics.get(*scan_idx))
                .flatten();
            let distinct_count = (!is_computed)
                .then(|| col_stats.and_then(|c| c.distinct_count.get_value().copied()))
                .flatten();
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
                is_computed,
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
        retention_bound,
        estimated_rows,
        has_filter: leaf.vortex_source.predicate().is_some(),
        memory_budget_bytes: None,
        rider_col_count,
        rider_work_weight,
    };
    super::admission::select_profitable_scalar_key_with_cost(&cost_input).ok()
}

/// Composes projection maps above `outer_agg`, validates every output column's
/// type, and remaps the leading sort expressions onto `out_schema`.
fn build_two_pass_output_mapping(
    group_len: usize,
    aggr_col_map: &[TwoPassOutputCol],
    riders: &[RiderColSpec],
    (between_proj, outer_proj_map): (Option<&[usize]>, Option<&[usize]>),
    sort_exprs: &LexOrdering,
    out_schema: &SchemaRef,
) -> Option<(Vec<TwoPassOutputCol>, Option<LexOrdering>)> {
    let agg_col_count = group_len + aggr_col_map.len();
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
    let mut output_col_map = Vec::with_capacity(final_agg_indices.len());
    for (out_idx, &agg_idx) in final_agg_indices.iter().enumerate() {
        if agg_idx < group_len {
            output_col_map.push(TwoPassOutputCol::GroupCol(agg_idx));
        } else {
            let &mapped = aggr_col_map.get(agg_idx - group_len)?;
            let actual_dt = out_schema.field(out_idx).data_type();
            match mapped {
                TwoPassOutputCol::CountStar if *actual_dt != DataType::Int64 => return None,
                TwoPassOutputCol::Rider(r_idx)
                    if *actual_dt != two_pass_rider_output_type(&riders[r_idx].kind) =>
                {
                    return None;
                }
                TwoPassOutputCol::GroupCol(_) => return None,
                TwoPassOutputCol::CountStar | TwoPassOutputCol::Rider(_) => {}
            }
            output_col_map.push(mapped);
        }
    }

    let mut remapped_sort = Vec::with_capacity(sort_exprs.len());
    for se in sort_exprs {
        if let Some(agg_col) = map_two_pass_sort_col_slice(se, between_proj)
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
    Some((output_col_map, LexOrdering::new(remapped_sort)))
}

/// Wraps `node` in [`TwoPassDeclinedMarkerExec`] when work diagnostics are
/// enabled, or returns `None` otherwise.
fn decline_two_pass_top_k(node: &Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>> {
    if work_diagnostics_enabled() {
        Some(Arc::new(TwoPassDeclinedMarkerExec::new(Arc::clone(node))))
    } else {
        None
    }
}

/// Peels optional exchange, read-only `NetworkBoundary`, `ProjectionExec`, and
/// `FilterExec` (HAVING) between `sort_input` and `AggregateExec`, returning
/// `(outer_agg, between_proj, has_having, crossed_network_boundary)` when the
/// aggregate has at least two group columns.
fn peel_two_pass_agg_under_sort(
    sort_input: &Arc<dyn ExecutionPlan>,
    mut crossed_network_boundary: bool,
) -> Option<(&AggregateExec, Option<BetweenAggProj<'_>>, bool, bool)> {
    let mut cur = peel_exchange(sort_input);
    if cur.is_network_boundary() {
        cur = peel_exchange(cur.children().into_iter().next()?);
        crossed_network_boundary = true;
    }
    let mut between_proj: Option<BetweenAggProj<'_>> = None;
    if let Some(proj) = cur.downcast_ref::<ProjectionExec>() {
        between_proj = Some(match extract_simple_column_projection(proj) {
            Some(cols) => BetweenAggProj::Simple(cols),
            None => BetweenAggProj::Computed(proj.expr()),
        });
        cur = peel_exchange(proj.input());
    }
    let has_having = if let Some(filter) = cur.downcast_ref::<FilterExec>() {
        cur = peel_exchange(filter.input());
        true
    } else {
        false
    };
    let outer_agg = cur.downcast_ref::<AggregateExec>()?;
    if outer_agg.group_expr().expr().len() < 2 {
        return None;
    }
    Some((
        outer_agg,
        between_proj,
        has_having,
        crossed_network_boundary,
    ))
}

/// Validates structural eligibility for [`FusedTwoPassTopKExec`] and constructs
/// its [`TwoPassAdmissionSpec`].
fn admit_two_pass_eligibility(
    leaf: &MatchedLeaf,
    output_mode: AggregateOutputMode,
    orders: &TwoPassSortOrders,
    has_having: bool,
    (fetch, skip): (usize, usize),
) -> Option<TwoPassAdmissionSpec> {
    let total_selected_files: usize = leaf
        .file_scan_config
        .file_groups
        .iter()
        .map(|g| g.files().len())
        .sum();
    let eligibility = TwoPassEligibilityInput {
        output_mode,
        domain_coverage: if output_mode.is_partial() {
            DomainCoverage::Incomplete
        } else {
            DomainCoverage::Complete
        },
        total_selected_files,
        total_selected_partitions: leaf.file_scan_config.file_groups.len().max(1),
        scalar_key_membership: ScalarKeyMembership::InFinalGroupKey,
        primary_order: orders.primary_order,
        secondary_scalar_order: orders.secondary_scalar_order,
        having_clause: if has_having {
            HavingClause::Present
        } else {
            HavingClause::Absent
        },
        expression_fallibility: ExpressionFallibility::Infallible,
        limit: fetch,
        offset: skip,
    };
    TwoPassAdmissionSpec::try_new(eligibility).ok()
}

/// Attempts to fuse an eligible multi-column grouped Top-K subtree into
/// [`FusedTwoPassTopKExec`], or wraps a declined grouped Top-K subtree in
/// [`TwoPassDeclinedMarkerExec`] when work diagnostics are enabled.
fn try_fuse_two_pass_top_k(node: &Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>> {
    let MatchedTopKSortRoot {
        skip,
        fetch,
        sort_exprs,
        sort_input,
        outer_proj_map,
        out_schema,
        crossed_network_boundary,
    } = match_top_k_sort_root(node)?;

    let (outer_agg, between_proj, has_having, crossed_network_boundary) =
        peel_two_pass_agg_under_sort(sort_input, crossed_network_boundary)?;
    let group_len = outer_agg.group_expr().expr().len();
    let orders =
        extract_two_pass_sort_orders(&sort_exprs, outer_agg, group_len, between_proj.as_ref());
    let (output_mode, bottom_agg) = match outer_agg.mode() {
        AggregateMode::Final | AggregateMode::FinalPartitioned => {
            if crossed_network_boundary || passes_through_network_boundary(outer_agg.input()) {
                if has_supported_two_pass_clauses(outer_agg)
                    && orders.primary_order == PrimaryOrderKind::CountStarDesc
                    && orders.secondary_scalar_order.is_some()
                {
                    return decline_two_pass_top_k(node);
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
        return decline_two_pass_top_k(node);
    }

    let Some(admission_spec) =
        admit_two_pass_eligibility(&leaf, output_mode, &orders, has_having, (fetch, skip))
    else {
        return decline_two_pass_top_k(node);
    };
    let Some(primary_aggr_idx) = orders.primary_count_star_aggr_idx else {
        return decline_two_pass_top_k(node);
    };
    let Some((riders, aggr_col_map, parsed_groups)) =
        parse_two_pass_aggrs_and_groups(bottom_agg, primary_aggr_idx, &leaf)
    else {
        return decline_two_pass_top_k(node);
    };
    let build_out = TwoPassBuildOutput {
        between_proj: between_proj.as_ref(),
        outer_proj_map: outer_proj_map.as_deref(),
        outer_agg_schema: outer_agg.schema(),
        sort_exprs: &sort_exprs,
        out_schema: &out_schema,
        pinned_scalar_pos: orders.pinned_scalar_pos,
    };
    build_fused_two_pass_plan(
        leaf,
        parsed_groups,
        &aggr_col_map,
        riders,
        admission_spec,
        &build_out,
    )
    .or_else(|| decline_two_pass_top_k(node))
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
    //   min/max statistics), or
    // - a key-only order over one bare string/binary column (Q25), which emits
    //   straight from Phase 1 and ranks dictionary entries instead of rows.
    // Narrow queries without any of these proofs stay on DataFusion's
    // vectorized `SortExec(fetch=K)`.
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
        if !has_deferred_payload
            && !has_numeric_advantage
            && !is_key_only_string_top_k(&raw_out_indices, &raw_lex_ordering, &leaf.raw_schema)
        {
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

include!("planner/top_k_and_scalar.rs");
include!("planner/two_pass_groups.rs");

#[cfg(test)]
mod tests;
