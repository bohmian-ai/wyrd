//! Generic top-down physical plan matcher for [`VortexAggregateExec`].
//!
//! [`fuse_vortex_plans`] walks a DataFusion physical plan top-down and fuses
//! eligible Vortex-backed aggregation subtrees into [`VortexAggregateExec`]:
//!
//! - **Local coordinator (`Final`):**
//!   - 1-phase (`Single` / `SinglePartitioned`) or 2-phase (`Final` / `FinalPartitioned`
//!     over `Partial`) `AggregateExec`, including mixed `aggr.is_distinct() == true`
//!     with `SUM`/`COUNT`/`AVG`.
//!   - 2-level nested `AggregateExec` emitted by DataFusion's `SingleDistinctToGroupBy`
//!     optimizer rule.
//!   - Optional `ProjectionExec` for column selection/reordering (`dict_eval` arrives in Wave B).
//!   - Optional `SortExec(fetch = Some(K))` directly above the aggregate (strictly
//!     never crossing `FilterExec` / `HAVING`).
//!   - Optional unordered `GlobalLimitExec(skip = 0, fetch = Some(K))` /
//!     `LocalLimitExec(fetch = K)` directly above the aggregate (non-`Empty` key).
//! - **Distributed follower (`Partial`):**
//!   - Standalone `AggregateExec(Partial)` over optional `ProjectionExec` over
//!     `DataSourceExec(VortexSource)`, emitting DataFusion's exact intermediate
//!     accumulator state schema with zero wire/proto changes.

use std::any::Any;
use std::sync::Arc;

use arrow::datatypes::{DataType, FieldRef, SchemaRef};
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::datasource::source::DataSourceExec;
use datafusion::physical_expr::expressions::{CastExpr, Column, Literal};
use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode};
use datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec;
use datafusion::physical_plan::execution_plan::{ChildrenPropertiesMode, ReplaceChildrenOptions};
use datafusion::physical_plan::limit::{GlobalLimitExec, LocalLimitExec};
use datafusion::physical_plan::projection::ProjectionExec;
use datafusion::physical_plan::repartition::RepartitionExec;
use datafusion::physical_plan::sorts::sort::SortExec;
use datafusion::physical_plan::{Distribution, ExecutionPlan, Partitioning};
use vortex_datafusion::VortexSource;

use super::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
use super::count_distinct::DistinctValKind;
use super::key_layout::{KeyLayout, is_str_or_bin_type};
use super::top_k::{TopKSortCol, TopKSpec};
use super::{VortexAggregateExec, VortexAggregateSpec};

/// Rewrites eligible Vortex-backed aggregation subtrees in `plan` into
/// [`VortexAggregateExec`] (both local `Final` and distributed follower `Partial`).
///
/// Tracks whether an ancestor requires DataFusion's `HashPartitioned` distribution
/// (e.g., `HashJoinExec`) so `VortexAggregateExec` (which uses its own radix hash
/// and reports `UnknownPartitioning`) never breaks an upstream hash-partitioning
/// invariant.
#[must_use]
pub(crate) fn fuse_vortex_plans(plan: Arc<dyn ExecutionPlan>) -> Arc<dyn ExecutionPlan> {
    rewrite_plan(plan, false)
}

/// Recursive top-down rewrite tracking whether an ancestor requires DataFusion
/// `HashPartitioned` output from this subtree.
fn rewrite_plan(
    node: Arc<dyn ExecutionPlan>,
    parent_requires_hash: bool,
) -> Arc<dyn ExecutionPlan> {
    if let Some(rewritten) = try_fuse_node(&node, parent_requires_hash) {
        return rewritten;
    }
    let children = node.children();
    if children.is_empty() {
        return node;
    }
    let reqs = node.input_distribution_requirements();
    let resets_partitioning = node.downcast_ref::<RepartitionExec>().is_some()
        || node.downcast_ref::<CoalescePartitionsExec>().is_some();
    let mut changed = false;
    let mut new_children = Vec::with_capacity(children.len());
    for (i, child) in children.into_iter().enumerate() {
        let req_hash = reqs
            .child_distribution(i)
            .is_some_and(|d| matches!(d, Distribution::KeyPartitioned(_)));
        let child_requires_hash = req_hash || (parent_requires_hash && !resets_partitioning);
        let rewritten = rewrite_plan(Arc::clone(child), child_requires_hash);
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

/// Attempts to fuse a single physical plan root (`SortExec`, `GlobalLimitExec`,
/// `LocalLimitExec`, `CoalescePartitionsExec(fetch=K)`, or `AggregateExec`).
fn try_fuse_node(
    node: &Arc<dyn ExecutionPlan>,
    parent_requires_hash: bool,
) -> Option<Arc<dyn ExecutionPlan>> {
    // 1. SortExec(fetch = Some(K)) over optional CoalescePartitionsExec / ProjectionExec
    //    directly above AggregateExec (strictly never crossing FilterExec / HAVING).
    if let Some(sort) = node.downcast_ref::<SortExec>()
        && let Some(limit) = sort.fetch()
    {
        let (agg_node, wrappers) = peel_pass_through_wrappers(sort.input());
        let had_coalesce = wrappers
            .iter()
            .any(|w| matches!(w, PassThroughWrapper::Coalesce));
        let agg_needs_hash = parent_requires_hash && !had_coalesce && sort.preserve_partitioning();
        if let Some(agg) = agg_node.downcast_ref::<AggregateExec>()
            && let Some(spec) = extract_top_k_spec_through_wrappers(sort, limit, &wrappers)
            && let Some(fused) = try_fuse_aggregate(agg, Some(spec), None, agg_needs_hash)
        {
            let child = rewrap_pass_through(fused, &wrappers)?;
            let new_sort = SortExec::new(sort.expr().clone(), child)
                .with_fetch(Some(limit))
                .with_preserve_partitioning(sort.preserve_partitioning());
            return Some(Arc::new(new_sort));
        }
    }

    // 2. Unordered GlobalLimitExec(skip = 0, fetch = Some(K)) over optional
    //    CoalescePartitionsExec / LocalLimitExec / ProjectionExec above AggregateExec.
    if let Some(glim) = node.downcast_ref::<GlobalLimitExec>()
        && glim.skip() == 0
        && let Some(limit) = glim.fetch()
    {
        let (agg_node, wrappers, eff_limit) = peel_limit_wrappers(glim.input(), limit);
        if let Some(agg) = agg_node.downcast_ref::<AggregateExec>()
            && let Some(fused) = try_fuse_aggregate(agg, None, Some(eff_limit), false)
        {
            let child = rewrap_limit_wrappers(fused, &wrappers)?;
            return Some(Arc::new(GlobalLimitExec::new(child, 0, Some(limit))));
        }
    }

    // 3. Unordered LocalLimitExec(fetch = K) over optional Coalesce/Projection above AggregateExec.
    if let Some(llim) = node.downcast_ref::<LocalLimitExec>() {
        let limit = llim.fetch();
        let (agg_node, wrappers, eff_limit) = peel_limit_wrappers(llim.input(), limit);
        let had_coalesce = wrappers
            .iter()
            .any(|w| matches!(w, LimitWrapper::Coalesce(_)));
        let agg_needs_hash = parent_requires_hash && !had_coalesce;
        if let Some(agg) = agg_node.downcast_ref::<AggregateExec>()
            && let Some(fused) = try_fuse_aggregate(agg, None, Some(eff_limit), agg_needs_hash)
        {
            let child = rewrap_limit_wrappers(fused, &wrappers)?;
            return Some(Arc::new(LocalLimitExec::new(child, limit)));
        }
    }

    // 3b. CoalescePartitionsExec(fetch = Some(K)) folded from GlobalLimitExec by LimitPushdown
    //     (may sit above LocalLimitExec(fetch=K) and/or ProjectionExec above AggregateExec).
    if let Some(coalesce) = node.downcast_ref::<CoalescePartitionsExec>()
        && let Some(limit) = coalesce.fetch()
    {
        let (agg_node, wrappers, eff_limit) = peel_limit_wrappers(coalesce.input(), limit);
        if let Some(agg) = agg_node.downcast_ref::<AggregateExec>()
            && let Some(fused) = try_fuse_aggregate(agg, None, Some(eff_limit), false)
        {
            let child = rewrap_limit_wrappers(fused, &wrappers)?;
            return Some(Arc::new(
                CoalescePartitionsExec::new(child).with_fetch(Some(limit)),
            ));
        }
    }

    // 4. Standalone AggregateExec (Final, Single, 2-level SingleDistinctToGroupBy, or follower Partial).
    //    If DataFusion's LimitPushdown pushed `fetch = Some(K)` directly onto `AggregateExec`,
    //    honor it as an unordered `LIMIT K` semi-join + `LocalLimitExec(K)` cap.
    if let Some(agg) = node.downcast_ref::<AggregateExec>() {
        return try_fuse_aggregate(agg, None, agg.fetch(), parent_requires_hash);
    }

    None
}

/// Pass-through wrappers allowed between `SortExec(fetch=K)` and `AggregateExec`
/// (strictly never crossing `FilterExec` or `HAVING`).
enum PassThroughWrapper<'a> {
    Coalesce,
    Projection(&'a ProjectionExec),
}

/// Peels fetch-free `CoalescePartitionsExec` and pass-through `ProjectionExec`
/// layers below `SortExec(fetch=K)` (outermost first).
fn peel_pass_through_wrappers(
    mut plan: &Arc<dyn ExecutionPlan>,
) -> (&Arc<dyn ExecutionPlan>, Vec<PassThroughWrapper<'_>>) {
    let mut wrappers = Vec::new();
    loop {
        if let Some(c) = plan.downcast_ref::<CoalescePartitionsExec>()
            && c.fetch().is_none()
        {
            wrappers.push(PassThroughWrapper::Coalesce);
            plan = c.input();
        } else if let Some(p) = plan.downcast_ref::<ProjectionExec>() {
            wrappers.push(PassThroughWrapper::Projection(p));
            plan = p.input();
        } else {
            return (plan, wrappers);
        }
    }
}

/// Re-wraps `child` with the peeled `SortExec` pass-through wrappers in reverse order.
fn rewrap_pass_through(
    mut child: Arc<dyn ExecutionPlan>,
    wrappers: &[PassThroughWrapper<'_>],
) -> Option<Arc<dyn ExecutionPlan>> {
    for w in wrappers.iter().rev() {
        child = match w {
            PassThroughWrapper::Coalesce => Arc::new(CoalescePartitionsExec::new(child)),
            PassThroughWrapper::Projection(p) => {
                Arc::new(ProjectionExec::try_new(p.expr().to_vec(), child).ok()?)
            }
        };
    }
    Some(child)
}

/// Wrappers allowed between an unordered `LIMIT K` operator and `AggregateExec`.
enum LimitWrapper<'a> {
    Coalesce(Option<usize>),
    LocalLimit(usize),
    Projection(&'a ProjectionExec),
}

/// Peels `CoalescePartitionsExec`, `LocalLimitExec`, and `ProjectionExec` below
/// an unordered `LIMIT` operator (never crossing `SortExec` or `FilterExec`),
/// tracking the tightest `fetch` bound.
fn peel_limit_wrappers(
    mut plan: &Arc<dyn ExecutionPlan>,
    mut limit: usize,
) -> (&Arc<dyn ExecutionPlan>, Vec<LimitWrapper<'_>>, usize) {
    let mut wrappers = Vec::new();
    loop {
        if let Some(c) = plan.downcast_ref::<CoalescePartitionsExec>() {
            if let Some(f) = c.fetch() {
                limit = limit.min(f);
            }
            wrappers.push(LimitWrapper::Coalesce(c.fetch()));
            plan = c.input();
        } else if let Some(l) = plan.downcast_ref::<LocalLimitExec>() {
            limit = limit.min(l.fetch());
            wrappers.push(LimitWrapper::LocalLimit(l.fetch()));
            plan = l.input();
        } else if let Some(p) = plan.downcast_ref::<ProjectionExec>() {
            wrappers.push(LimitWrapper::Projection(p));
            plan = p.input();
        } else {
            return (plan, wrappers, limit);
        }
    }
}

/// Re-wraps `child` with the peeled unordered-limit wrappers in reverse order.
fn rewrap_limit_wrappers(
    mut child: Arc<dyn ExecutionPlan>,
    wrappers: &[LimitWrapper<'_>],
) -> Option<Arc<dyn ExecutionPlan>> {
    for w in wrappers.iter().rev() {
        child = match w {
            LimitWrapper::Coalesce(f) => {
                Arc::new(CoalescePartitionsExec::new(child).with_fetch(*f))
            }
            LimitWrapper::LocalLimit(k) => Arc::new(LocalLimitExec::new(child, *k)),
            LimitWrapper::Projection(p) => {
                Arc::new(ProjectionExec::try_new(p.expr().to_vec(), child).ok()?)
            }
        };
    }
    Some(child)
}

/// Peels fetch-free `CoalescePartitionsExec` and `RepartitionExec` exchange wrappers
/// between `Partial` and `Final` aggregate stages.
fn peel_exchange(mut plan: &Arc<dyn ExecutionPlan>) -> &Arc<dyn ExecutionPlan> {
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

/// Extracts a [`TopKSpec`] from a `SortExec(fetch = Some(limit))`, tracing each
/// sort column back through any peeled pass-through `ProjectionExec` layers to
/// the underlying `AggregateExec` output column index.
fn extract_top_k_spec_through_wrappers(
    sort: &SortExec,
    limit: usize,
    wrappers: &[PassThroughWrapper<'_>],
) -> Option<TopKSpec> {
    let mut sort_cols = Vec::with_capacity(sort.expr().len());
    for lex in sort.expr() {
        let mut expr = Arc::clone(&lex.expr);
        for w in wrappers {
            if let PassThroughWrapper::Projection(p) = w {
                let col = (expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
                expr = Arc::clone(&p.expr().get(col.index())?.expr);
            }
        }
        if (expr.as_ref() as &dyn Any)
            .downcast_ref::<Literal>()
            .is_some()
        {
            continue;
        }
        let col = (expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
        sort_cols.push(TopKSortCol {
            output_col: col.index(),
            descending: lex.options.descending,
            nulls_first: lex.options.nulls_first,
        });
    }
    if sort_cols.is_empty() {
        return None;
    }
    Some(TopKSpec { limit, sort_cols })
}

/// Returns `true` when `agg` has any unsupported clause (`GROUPING SETS`/multiple
/// grouping sets, built-in `fetch` when `!allow_fetch`, or `FILTER (WHERE ...)`).
fn has_unsupported_agg_clauses(agg: &AggregateExec, allow_fetch: bool) -> bool {
    agg.group_expr().groups().len() > 1
        || (!allow_fetch && agg.fetch().is_some())
        || agg.filter_expr().iter().any(Option::is_some)
}

/// Filters `top_k` so `RowBytes` never pushes down a sort referencing a key column
/// (multi-column `RowBytes` keys cannot extract individual column sort values).
fn sanitize_top_k(layout: &KeyLayout, top_k: Option<TopKSpec>) -> Option<TopKSpec> {
    let spec = top_k?;
    if matches!(layout, KeyLayout::RowBytes(_))
        && spec
            .sort_cols
            .iter()
            .any(|sc| sc.output_col < layout.num_key_cols())
    {
        return None;
    }
    Some(spec)
}

/// Matched leaf Vortex scan and optional pure-column `ProjectionExec` mapping.
struct MatchedLeaf {
    file_scan_config: FileScanConfig,
    vortex_source: Arc<VortexSource>,
    /// Maps input column index seen by the aggregate -> column index in the raw scan output.
    col_map: Vec<usize>,
    /// Schema seen by the aggregate (after optional `ProjectionExec`).
    input_schema: SchemaRef,
}

/// Matches `DataSourceExec(VortexSource)` with an optional pure-column `ProjectionExec`.
fn match_vortex_leaf(plan: &Arc<dyn ExecutionPlan>) -> Option<MatchedLeaf> {
    let plan = peel_exchange(plan);
    if let Some(proj) = plan.downcast_ref::<ProjectionExec>() {
        let mut col_map = Vec::with_capacity(proj.expr().len());
        for pexpr in proj.expr() {
            let col = (pexpr.expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
            col_map.push(col.index());
        }
        let inner = match_vortex_leaf(proj.input())?;
        let mapped: Vec<usize> = col_map.into_iter().map(|i| inner.col_map[i]).collect();
        return Some(MatchedLeaf {
            file_scan_config: inner.file_scan_config,
            vortex_source: inner.vortex_source,
            col_map: mapped,
            input_schema: proj.schema(),
        });
    }
    let ds = plan.downcast_ref::<DataSourceExec>()?;
    let fsc = ds.data_source().downcast_ref::<FileScanConfig>()?;
    let vs = fsc.file_source().downcast_ref::<VortexSource>()?;
    let schema = ds.schema();
    let col_map = (0..schema.fields().len()).collect();
    Some(MatchedLeaf {
        file_scan_config: fsc.clone(),
        vortex_source: Arc::new(vs.clone()),
        col_map,
        input_schema: schema,
    })
}

/// Matches a 1-phase or 2-phase `AggregateExec` (or 2-level `SingleDistinctToGroupBy`
/// or standalone follower `Partial`) over a Vortex leaf.
fn try_fuse_aggregate(
    outer: &AggregateExec,
    top_k: Option<TopKSpec>,
    unordered_limit: Option<usize>,
    parent_requires_hash: bool,
) -> Option<Arc<dyn ExecutionPlan>> {
    let allow_outer_fetch = top_k.is_none();
    if has_unsupported_agg_clauses(outer, allow_outer_fetch) {
        return None;
    }
    let outer_fetch = outer.fetch();
    let merged_limit = match (unordered_limit, outer_fetch) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    // Preserve DataFusion Hash partitioning contract when an upstream operator
    // (such as HashJoinExec) relies on HashPartitioned output from this aggregate.
    if parent_requires_hash && matches!(outer.properties().partitioning, Partitioning::Hash(_, _)) {
        return None;
    }

    // Check for 2-level nested `SingleDistinctToGroupBy` first.
    if outer_fetch.is_none()
        && matches!(
            outer.mode(),
            AggregateMode::Final
                | AggregateMode::FinalPartitioned
                | AggregateMode::Single
                | AggregateMode::SinglePartitioned
        )
        && let Some(fused) =
            try_fuse_single_distinct_to_group_by(outer, top_k.clone(), merged_limit)
    {
        return Some(fused);
    }

    // Determine output mode and locate the bottom AggregateExec (Partial or Single).
    let (output_mode, bottom_agg) = match outer.mode() {
        AggregateMode::Final | AggregateMode::FinalPartitioned => {
            let child = peel_exchange(outer.input());
            let partial = child.downcast_ref::<AggregateExec>()?;
            if *partial.mode() != AggregateMode::Partial
                || has_unsupported_agg_clauses(partial, false)
            {
                return None;
            }
            (AggregateOutputMode::Final, partial)
        }
        AggregateMode::Single | AggregateMode::SinglePartitioned => {
            (AggregateOutputMode::Final, outer)
        }
        AggregateMode::Partial => {
            // Distributed follower Partial mode: no TopK or unordered_limit pushdown.
            if top_k.is_some() || merged_limit.is_some() {
                return None;
            }
            (AggregateOutputMode::Partial, outer)
        }
        AggregateMode::PartialReduce => return None,
    };

    let leaf = match_vortex_leaf(bottom_agg.input())?;

    // Extract GROUP BY columns (pure Column refs in Wave A; dict_eval arrives in Wave B).
    let mut needed_scan_cols: Vec<usize> = Vec::new();
    let mut key_cols: Vec<(usize, FieldRef)> =
        Vec::with_capacity(bottom_agg.group_expr().expr().len());
    for (expr, name) in bottom_agg.group_expr().expr() {
        let col = (expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
        let scan_col = leaf.col_map[col.index()];
        let proj_col = intern_col(&mut needed_scan_cols, scan_col);
        let field = Arc::new(
            leaf.input_schema
                .field(col.index())
                .as_ref()
                .clone()
                .with_name(name.clone()),
        );
        key_cols.push((proj_col, field));
    }

    // Extract aggregate functions from bottom_agg (which sees raw input columns).
    let mut aggs = Vec::with_capacity(bottom_agg.aggr_expr().len());
    for aggr_expr in bottom_agg.aggr_expr() {
        let kind = match_aggr_expr(
            aggr_expr,
            &leaf.col_map,
            &leaf.input_schema,
            &mut needed_scan_cols,
            output_mode,
        )?;
        aggs.push(kind);
    }

    // Verify exact output schema column count (and exact DataTypes in Partial mode).
    let expected_cols = key_cols.len()
        + aggs
            .iter()
            .map(|a| a.output_col_count(output_mode))
            .sum::<usize>();
    if expected_cols != outer.schema().fields().len() {
        return None;
    }
    if output_mode == AggregateOutputMode::Partial {
        let mut expected_types: Vec<DataType> = Vec::with_capacity(expected_cols);
        for (_, f) in &key_cols {
            expected_types.push(f.data_type().clone());
        }
        for agg in &aggs {
            expected_types.extend(agg.partial_state_types());
        }
        let schema = outer.schema();
        if !expected_types
            .iter()
            .zip(schema.fields())
            .all(|(exp, actual)| exp == actual.data_type())
        {
            return None;
        }
    }

    let layout = KeyLayout::choose(&key_cols);
    let effective_top_k = sanitize_top_k(&layout, top_k);
    let has_distinct = aggs.iter().any(AggKind::is_count_distinct);
    let effective_limit = match merged_limit {
        Some(k)
            if !matches!(layout, KeyLayout::Empty | KeyLayout::RowBytes(_)) && !has_distinct =>
        {
            Some(k)
        }
        _ => None,
    };
    // If `outer` itself carried `fetch = Some(k)`, we must preserve that row cap.
    if outer_fetch.is_some() && effective_limit.is_none() {
        return None;
    }

    let output_partitions = match layout {
        KeyLayout::Empty => 1,
        _ if effective_limit.is_some() => 1,
        _ => outer.properties().partitioning.partition_count().max(1),
    };

    let scatter_spec = ScatterSpec::build(&aggs);
    let exec: Arc<dyn ExecutionPlan> =
        Arc::new(VortexAggregateExec::from_spec(VortexAggregateSpec {
            file_scan_config: leaf.file_scan_config,
            vortex_source: leaf.vortex_source,
            needed_scan_cols,
            layout,
            aggs,
            scatter_spec,
            output_mode,
            top_k: effective_top_k,
            unordered_limit: effective_limit,
            output_partitions,
            output_schema: outer.schema(),
        }));
    if let Some(k) = outer_fetch {
        Some(Arc::new(LocalLimitExec::new(exec, k)))
    } else {
        Some(exec)
    }
}

/// Matches DataFusion's 2-level `SingleDistinctToGroupBy` plan shape:
/// `OuterAgg(Final/Single, GROUP BY g..., COUNT(d))` over
/// `InnerAgg(Final/Single/Partial, GROUP BY g..., d, aggs=[])` over `VortexSource`.
fn try_fuse_single_distinct_to_group_by(
    outer: &AggregateExec,
    top_k: Option<TopKSpec>,
    unordered_limit: Option<usize>,
) -> Option<Arc<dyn ExecutionPlan>> {
    // Locate the bottom of the outer aggregate stage.
    let outer_bottom = match outer.mode() {
        AggregateMode::Final | AggregateMode::FinalPartitioned => {
            let child = peel_exchange(outer.input());
            let partial = child.downcast_ref::<AggregateExec>()?;
            if *partial.mode() != AggregateMode::Partial
                || has_unsupported_agg_clauses(partial, false)
            {
                return None;
            }
            partial
        }
        AggregateMode::Single | AggregateMode::SinglePartitioned => outer,
        _ => return None,
    };

    // Directly below `outer_bottom` must be the inner grouping AggregateExec.
    let inner_top = peel_exchange(outer_bottom.input()).downcast_ref::<AggregateExec>()?;
    if has_unsupported_agg_clauses(inner_top, false) {
        return None;
    }
    let inner_bottom = match inner_top.mode() {
        AggregateMode::Final | AggregateMode::FinalPartitioned => {
            let c = peel_exchange(inner_top.input());
            let p = c.downcast_ref::<AggregateExec>()?;
            if *p.mode() != AggregateMode::Partial || has_unsupported_agg_clauses(p, false) {
                return None;
            }
            p
        }
        AggregateMode::Single | AggregateMode::SinglePartitioned => inner_top,
        _ => return None,
    };

    let outer_group_len = outer_bottom.group_expr().expr().len();
    let inner_group_len = inner_bottom.group_expr().expr().len();
    if inner_group_len != outer_group_len + 1 || outer_bottom.aggr_expr().is_empty() {
        return None;
    }

    // Verify outer group columns reference inner group columns `0..outer_group_len` in order.
    for (i, (expr, _)) in outer_bottom.group_expr().expr().iter().enumerate() {
        let c = (expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
        if c.index() != i {
            return None;
        }
    }

    let leaf = match_vortex_leaf(inner_bottom.input())?;
    let mut needed_scan_cols: Vec<usize> = Vec::new();

    // Map outer group keys through inner_bottom.group_expr().
    let mut key_cols: Vec<(usize, FieldRef)> = Vec::with_capacity(outer_group_len);
    for (i, (expr, name)) in inner_bottom.group_expr().expr()[..outer_group_len]
        .iter()
        .enumerate()
    {
        let col = (expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
        let scan_col = leaf.col_map[col.index()];
        let proj_col = intern_col(&mut needed_scan_cols, scan_col);
        let out_name = outer_bottom.group_expr().expr()[i].1.clone();
        let field = Arc::new(
            leaf.input_schema
                .field(col.index())
                .as_ref()
                .clone()
                .with_name(if out_name.is_empty() {
                    name.clone()
                } else {
                    out_name
                }),
        );
        key_cols.push((proj_col, field));
    }

    // Map the distinct column (last inner group key).
    let (distinct_expr, _) = &inner_bottom.group_expr().expr()[outer_group_len];
    let distinct_col = (distinct_expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
    let distinct_scan_col = leaf.col_map[distinct_col.index()];
    let distinct_type = leaf
        .input_schema
        .field(distinct_col.index())
        .data_type()
        .clone();
    DistinctValKind::from_data_type(&distinct_type)?;
    let distinct_proj_col = intern_col(&mut needed_scan_cols, distinct_scan_col);

    // Match each outer aggregate: either `count(inner_group[outer_group_len])` -> CountDistinct,
    // or a side aggregate referencing one of `inner_bottom.aggr_expr()`.
    let mut aggs = Vec::with_capacity(outer_bottom.aggr_expr().len());
    let mut saw_distinct = false;
    for outer_aggr in outer_bottom.aggr_expr() {
        if outer_aggr.is_distinct() || !outer_aggr.order_bys().is_empty() {
            return None;
        }
        let exprs = outer_aggr.expressions();
        let arg = exprs.first()?;
        let col = (arg.as_ref() as &dyn Any).downcast_ref::<Column>()?;
        if outer_aggr.fun().name() == "count" && col.index() == outer_group_len {
            saw_distinct = true;
            aggs.push(AggKind::CountDistinct {
                proj_col: distinct_proj_col,
                input_type: distinct_type.clone(),
            });
        } else if col.index() >= inner_group_len {
            let inner_agg_idx = col.index() - inner_group_len;
            let inner_aggr = inner_bottom.aggr_expr().get(inner_agg_idx)?;
            let kind = match_aggr_expr(
                inner_aggr,
                &leaf.col_map,
                &leaf.input_schema,
                &mut needed_scan_cols,
                AggregateOutputMode::Final,
            )?;
            match (outer_aggr.fun().name(), &kind) {
                ("sum", AggKind::Sum { .. } | AggKind::CountStar | AggKind::Count { .. })
                | ("min", AggKind::Min { .. } | AggKind::MinBytes { .. })
                | ("max", AggKind::Max { .. } | AggKind::MaxBytes { .. }) => aggs.push(kind),
                _ => return None,
            }
        } else {
            return None;
        }
    }
    if !saw_distinct {
        return None;
    }
    let layout = KeyLayout::choose(&key_cols);
    let effective_top_k = sanitize_top_k(&layout, top_k);
    let _ = unordered_limit;

    let output_partitions = match layout {
        KeyLayout::Empty => 1,
        _ => outer.properties().partitioning.partition_count().max(1),
    };

    let scatter_spec = ScatterSpec::build(&aggs);
    Some(Arc::new(VortexAggregateExec::from_spec(
        VortexAggregateSpec {
            file_scan_config: leaf.file_scan_config,
            vortex_source: leaf.vortex_source,
            needed_scan_cols,
            layout,
            aggs,
            scatter_spec,
            output_mode: AggregateOutputMode::Final,
            top_k: effective_top_k,
            unordered_limit: None,
            output_partitions,
            output_schema: outer.schema(),
        },
    )))
}

/// Converts one DataFusion [`AggregateFunctionExpr`] into an orthogonal [`AggKind`].
fn match_aggr_expr(
    aggr: &Arc<datafusion::physical_expr::aggregate::AggregateFunctionExpr>,
    col_map: &[usize],
    input_schema: &SchemaRef,
    needed_scan_cols: &mut Vec<usize>,
    mode: AggregateOutputMode,
) -> Option<AggKind> {
    if !aggr.order_bys().is_empty() {
        return None;
    }
    let name = aggr.fun().name();
    let args = aggr.expressions();

    if aggr.is_distinct() {
        if mode == AggregateOutputMode::Partial || name != "count" || args.len() != 1 {
            return None;
        }
        let col = (args[0].as_ref() as &dyn Any).downcast_ref::<Column>()?;
        let dt = input_schema.field(col.index()).data_type().clone();
        DistinctValKind::from_data_type(&dt)?;
        let proj_col = intern_col(needed_scan_cols, col_map[col.index()]);
        return Some(AggKind::CountDistinct {
            proj_col,
            input_type: dt,
        });
    }

    match name {
        "count" => {
            if args.is_empty() {
                return Some(AggKind::CountStar);
            }
            if args.len() == 1 {
                if let Some(lit) = (args[0].as_ref() as &dyn Any).downcast_ref::<Literal>() {
                    return if lit.value().is_null() {
                        None
                    } else {
                        Some(AggKind::CountStar)
                    };
                }
                if let Some(col) = (args[0].as_ref() as &dyn Any).downcast_ref::<Column>() {
                    let field = input_schema.field(col.index());
                    if !field.is_nullable() {
                        return Some(AggKind::CountStar);
                    }
                    let proj_col = intern_col(needed_scan_cols, col_map[col.index()]);
                    return Some(AggKind::Count {
                        proj_col,
                        input_type: field.data_type().clone(),
                    });
                }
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
            let col = unwrap_lossless_numeric_col(&args[0], input_schema, &output_type)?;
            let input_type = input_schema.field(col.index()).data_type().clone();
            if !is_numeric_agg_input(&input_type) {
                return None;
            }
            let proj_col = intern_col(needed_scan_cols, col_map[col.index()]);
            Some(AggKind::Sum {
                proj_col,
                input_type,
                output_type,
            })
        }
        "avg" => {
            if args.len() != 1 || *aggr.field().data_type() != DataType::Float64 {
                return None;
            }
            let col = unwrap_lossless_numeric_col(&args[0], input_schema, &DataType::Float64)?;
            let input_type = input_schema.field(col.index()).data_type().clone();
            if !is_numeric_agg_input(&input_type) {
                return None;
            }
            let proj_col = intern_col(needed_scan_cols, col_map[col.index()]);
            Some(AggKind::Avg {
                proj_col,
                input_type,
            })
        }
        "min" | "max" => {
            if args.len() != 1 {
                return None;
            }
            let col = (args[0].as_ref() as &dyn Any).downcast_ref::<Column>()?;
            let dt = input_schema.field(col.index()).data_type().clone();
            let proj_col = intern_col(needed_scan_cols, col_map[col.index()]);
            if is_str_or_bin_type(&dt) {
                if name == "min" {
                    Some(AggKind::MinBytes {
                        proj_col,
                        data_type: dt,
                    })
                } else {
                    Some(AggKind::MaxBytes {
                        proj_col,
                        data_type: dt,
                    })
                }
            } else if is_minmax_numeric_type(&dt) {
                if name == "min" {
                    Some(AggKind::Min {
                        proj_col,
                        data_type: dt,
                    })
                } else {
                    Some(AggKind::Max {
                        proj_col,
                        data_type: dt,
                    })
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Unwraps a direct [`Column`] or a strictly lossless same-family widening
/// [`CastExpr`] around a [`Column`]:
/// - `Int8 | Int16 | Int32 | Int64 -> Int64`
/// - `UInt8 | UInt16 | UInt32 | UInt64 -> UInt64`
/// - `Int* | UInt* | Float32 | Float64 -> Float64` ONLY when `agg_output_type == Float64`.
fn unwrap_lossless_numeric_col<'a>(
    expr: &'a Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    input_schema: &SchemaRef,
    agg_output_type: &DataType,
) -> Option<&'a Column> {
    if let Some(col) = (expr.as_ref() as &dyn Any).downcast_ref::<Column>() {
        return Some(col);
    }
    let cast = (expr.as_ref() as &dyn Any).downcast_ref::<CastExpr>()?;
    let col = (cast.expr().as_ref() as &dyn Any).downcast_ref::<Column>()?;
    let src_dt = input_schema.field(col.index()).data_type();
    let lossless = match cast.cast_type() {
        DataType::Int64 => matches!(
            src_dt,
            DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64
        ),
        DataType::UInt64 => matches!(
            src_dt,
            DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64
        ),
        DataType::Float64 => *agg_output_type == DataType::Float64 && is_numeric_agg_input(src_dt),
        _ => false,
    };
    lossless.then_some(col)
}

/// Interns `scan_col` into `needed`, returning its projected column index.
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

/// Returns `true` when `dt` is a supported numeric/date/timestamp type for `MIN`/`MAX`.
#[inline]
const fn is_minmax_numeric_type(dt: &DataType) -> bool {
    is_numeric_agg_input(dt)
        || matches!(
            dt,
            DataType::Date32 | DataType::Date64 | DataType::Timestamp(_, _)
        )
}
