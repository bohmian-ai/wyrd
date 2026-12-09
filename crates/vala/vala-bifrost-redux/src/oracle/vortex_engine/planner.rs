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
//!   - Optional `ProjectionExec` for column selection, reordering, and
//!     dictionary-lifted computed expressions via [`super::dict_eval`].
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

use arrow::datatypes::{DataType, FieldRef, Schema, SchemaRef};
use datafusion::common::stats::{Precision, Statistics};
use datafusion::common::tree_node::{Transformed, TreeNode as _, TreeNodeRecursion};
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::datasource::source::DataSourceExec;
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_expr::expressions::{CastExpr, Column, Literal};
use datafusion::physical_expr_common::physical_expr::is_volatile;
use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode};
use datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec;
use datafusion::physical_plan::execution_plan::{ChildrenPropertiesMode, ReplaceChildrenOptions};
use datafusion::physical_plan::filter::FilterExec;
use datafusion::physical_plan::limit::{GlobalLimitExec, LocalLimitExec};
use datafusion::physical_plan::projection::ProjectionExec;
use datafusion::physical_plan::repartition::RepartitionExec;
use datafusion::physical_plan::sorts::sort::SortExec;
use datafusion::physical_plan::sorts::sort_preserving_merge::SortPreservingMergeExec;
use datafusion::physical_plan::{Distribution, ExecutionPlan, Partitioning};
use datafusion::scalar::ScalarValue;
use vortex_datafusion::VortexSource;

use super::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
use super::count_distinct::DistinctValKind;
use super::dict_eval::ComputedColSpec;
use super::having::extract_having_predicates;
use super::key_layout::{KeyLayout, is_str_or_bin_type};
use super::top_k::{TopKSortCol, TopKSpec};
use super::{VortexAggregateExec, VortexAggregateSpec, VortexTopKScanExec};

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

/// Attempts to fuse a single physical plan root (`ProjectionExec`,
/// `SortPreservingMergeExec`, `SortExec`, `GlobalLimitExec`, `LocalLimitExec`,
/// `CoalescePartitionsExec(fetch=K)`, or `AggregateExec`).
fn try_fuse_node(
    node: &Arc<dyn ExecutionPlan>,
    parent_requires_hash: bool,
) -> Option<Arc<dyn ExecutionPlan>> {
    // 0a. ProjectionExec(simple Column projections) directly above
    //     SortPreservingMergeExec(fetch = Some(K)) or SortExec(fetch = Some(K))
    //     over optional CoalescePartitionsExec over DataSourceExec(VortexSource):
    //     for wide projections (`output_col_count > sort_col_count + 1`), fold
    //     the output projection into VortexTopKScanExec so Phase 2 ONLY
    //     materializes the projected output columns. Narrow projections stay on
    //     DataFusion's vectorized `SortExec(fetch = K)`.
    if !parent_requires_hash
        && let Some(proj) = node.downcast_ref::<ProjectionExec>()
        && let Some(out_col_indices) = extract_simple_column_projection(proj)
        && let Some(top_k_scan) =
            try_fuse_top_k_scan(proj.input(), Some((proj.schema(), out_col_indices)))
    {
        return Some(top_k_scan);
    }

    // 0b. SortPreservingMergeExec(fetch = Some(K)) over SortExec(fetch = Some(K2))
    //     over optional CoalescePartitionsExec over DataSourceExec(VortexSource):
    //     replace the multi-partition Top-K sort + merge directly with one
    //     2-phase late-materialization VortexTopKScanExec.
    if !parent_requires_hash
        && node.downcast_ref::<SortPreservingMergeExec>().is_some()
        && let Some(top_k_scan) = try_fuse_top_k_scan(node, None)
    {
        return Some(top_k_scan);
    }

    // 1. SortExec(fetch = Some(K)) over optional CoalescePartitionsExec / ProjectionExec
    //    and optional pushable HAVING FilterExec directly above AggregateExec.
    if let Some(sort) = node.downcast_ref::<SortExec>()
        && let Some(limit) = sort.fetch()
    {
        let (peeled, wrappers) = peel_pass_through_wrappers(sort.input());
        let had_coalesce = wrappers
            .iter()
            .any(|w| matches!(w, PassThroughWrapper::Coalesce));
        let agg_needs_hash = parent_requires_hash && !had_coalesce && sort.preserve_partitioning();
        if let Some(agg) = peeled.downcast_ref::<AggregateExec>()
            && let Some(spec) = extract_top_k_spec_through_wrappers(sort, limit, &wrappers)
            && let Some(fused) = try_fuse_aggregate(agg, Some(spec), None, None, agg_needs_hash)
        {
            let child = rewrap_pass_through(fused, &wrappers)?;
            let new_sort = SortExec::new(sort.expr().clone(), child)
                .with_fetch(Some(limit))
                .with_preserve_partitioning(sort.preserve_partitioning());
            return Some(Arc::new(new_sort));
        }
        // SortExec(fetch = K) over pushable HAVING FilterExec directly above AggregateExec.
        if let Some(filter) = peeled.downcast_ref::<FilterExec>()
            && filter.projection().is_none()
        {
            let (inner_node, inner_had_coalesce) = peel_optional_coalesce(filter.input());
            let inner_needs_hash = agg_needs_hash && !inner_had_coalesce;
            if let Some(agg) = inner_node.downcast_ref::<AggregateExec>()
                && let Some(spec) = extract_top_k_spec_through_wrappers(sort, limit, &wrappers)
                && let Some(fused) = try_fuse_aggregate(
                    agg,
                    Some(spec),
                    None,
                    Some(filter.predicate()),
                    inner_needs_hash,
                )
            {
                let mut child = fused;
                if inner_had_coalesce {
                    child = Arc::new(CoalescePartitionsExec::new(child));
                }
                let child = rewrap_pass_through(child, &wrappers)?;
                let new_sort = SortExec::new(sort.expr().clone(), child)
                    .with_fetch(Some(limit))
                    .with_preserve_partitioning(sort.preserve_partitioning());
                return Some(Arc::new(new_sort));
            }
        }
        // SortExec(fetch = K) over optional CoalescePartitionsExec over DataSourceExec(VortexSource):
        // fuse into 2-phase late-materialization VortexTopKScanExec.
        if !parent_requires_hash && let Some(top_k_scan) = try_fuse_top_k_scan(node, None) {
            return Some(top_k_scan);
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
            && let Some(fused) = try_fuse_aggregate(agg, None, Some(eff_limit), None, false)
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
            && let Some(fused) =
                try_fuse_aggregate(agg, None, Some(eff_limit), None, agg_needs_hash)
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
            && let Some(fused) = try_fuse_aggregate(agg, None, Some(eff_limit), None, false)
        {
            let child = rewrap_limit_wrappers(fused, &wrappers)?;
            return Some(Arc::new(
                CoalescePartitionsExec::new(child).with_fetch(Some(limit)),
            ));
        }
    }

    // 3c. Standalone pushable HAVING FilterExec directly above AggregateExec.
    if let Some(filter) = node.downcast_ref::<FilterExec>()
        && filter.projection().is_none()
    {
        let (inner_node, inner_had_coalesce) = peel_optional_coalesce(filter.input());
        let inner_needs_hash = parent_requires_hash && !inner_had_coalesce;
        if let Some(agg) = inner_node.downcast_ref::<AggregateExec>()
            && let Some(fused) =
                try_fuse_aggregate(agg, None, None, Some(filter.predicate()), inner_needs_hash)
        {
            return if inner_had_coalesce {
                Some(Arc::new(CoalescePartitionsExec::new(fused)))
            } else {
                Some(fused)
            };
        }
    }

    // 4. Standalone AggregateExec (Final, Single, 2-level SingleDistinctToGroupBy, or follower Partial).
    //    If DataFusion's LimitPushdown pushed `fetch = Some(K)` directly onto `AggregateExec`,
    //    honor it as an unordered `LIMIT K` semi-join + `LocalLimitExec(K)` cap.
    if let Some(agg) = node.downcast_ref::<AggregateExec>() {
        return try_fuse_aggregate(agg, None, agg.fetch(), None, parent_requires_hash);
    }

    None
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

/// Attempts to fuse `SortPreservingMergeExec(fetch=K) -> [ProjectionExec] -> SortExec`
/// or `SortExec(fetch=K)` over optional `CoalescePartitionsExec` over
/// `DataSourceExec(VortexSource)` into [`VortexTopKScanExec`], optionally
/// folding an outer simple-column `ProjectionExec` into Phase 2.
///
/// Only fuses wide projections (`output_col_count > sort_col_count + 1`) where
/// skipping non-sort payload columns in Phase 1 outweighs `row_index()` + Phase 2
/// overhead; narrow projections stay on DataFusion's vectorized `SortExec(fetch=K)`.
fn try_fuse_top_k_scan(
    node: &Arc<dyn ExecutionPlan>,
    output_projection: Option<(SchemaRef, Vec<usize>)>,
) -> Option<Arc<dyn ExecutionPlan>> {
    let (sort_exprs, limit, scan_input, scan_schema, composed_projection) = if let Some(spm) =
        node.downcast_ref::<SortPreservingMergeExec>()
    {
        let spm_limit = spm.fetch()?;
        let (spm_child, inner_proj_map) =
            if let Some(inner_proj) = spm.input().downcast_ref::<ProjectionExec>() {
                let map = extract_simple_column_projection(inner_proj)?;
                (inner_proj.input(), Some(map))
            } else {
                (spm.input(), None)
            };
        let sort = spm_child.downcast_ref::<SortExec>()?;
        if sort.fetch().is_some_and(|l| l < spm_limit) || spm.expr().len() != sort.expr().len() {
            return None;
        }
        for (spm_se, sort_se) in spm.expr().iter().zip(sort.expr().iter()) {
            if spm_se.options != sort_se.options {
                return None;
            }
            let spm_col = (spm_se.expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
            let sort_col = (sort_se.expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
            let mapped_idx = match &inner_proj_map {
                Some(map) => *map.get(spm_col.index())?,
                None => spm_col.index(),
            };
            if mapped_idx != sort_col.index() {
                return None;
            }
        }
        let composed = match (output_projection, inner_proj_map) {
            (Some((out_schema, outer_map)), Some(inner_map)) => {
                let mut composed_indices = Vec::with_capacity(outer_map.len());
                for idx in outer_map {
                    composed_indices.push(*inner_map.get(idx)?);
                }
                Some((out_schema, composed_indices))
            }
            (Some((out_schema, outer_map)), None) => Some((out_schema, outer_map)),
            (None, Some(inner_map)) => Some((spm.schema(), inner_map)),
            (None, None) => None,
        };
        (
            sort.expr().clone(),
            spm_limit,
            sort.input(),
            sort.schema(),
            composed,
        )
    } else {
        let sort = node.downcast_ref::<SortExec>()?;
        let limit = sort.fetch()?;
        (
            sort.expr().clone(),
            limit,
            sort.input(),
            sort.schema(),
            output_projection,
        )
    };

    // Two-phase late materialization only wins when the output carries wide
    // non-sort payload columns (`output_col_count > sort_col_count + 1`);
    // narrow 1- or 2-column queries stay on DataFusion's vectorized `SortExec(fetch=K)`.
    let output_col_count = composed_projection
        .as_ref()
        .map_or_else(|| scan_schema.fields().len(), |(s, _)| s.fields().len());
    if output_col_count <= sort_exprs.len() + 1 {
        return None;
    }

    let (scan_node, _) = peel_optional_coalesce(scan_input);
    let ds = scan_node.downcast_ref::<DataSourceExec>()?;
    let fsc = ds.data_source().downcast_ref::<FileScanConfig>()?;
    let vs = fsc.file_source().downcast_ref::<VortexSource>()?;
    let top_k_scan = VortexTopKScanExec::try_new(
        sort_exprs,
        limit,
        fsc.clone(),
        vs.clone(),
        scan_schema,
        composed_projection,
    )?;
    Some(Arc::new(top_k_scan))
}

/// Pass-through wrappers allowed between `SortExec(fetch=K)` and `AggregateExec`
/// (strictly never crossing `FilterExec` or `HAVING`).
enum PassThroughWrapper<'a> {
    Coalesce,
    Projection(&'a ProjectionExec),
}

/// Peels an optional fetch-free `CoalescePartitionsExec` directly below a `FilterExec`.
fn peel_optional_coalesce(plan: &Arc<dyn ExecutionPlan>) -> (&Arc<dyn ExecutionPlan>, bool) {
    if let Some(c) = plan.downcast_ref::<CoalescePartitionsExec>()
        && c.fetch().is_none()
    {
        (c.input(), true)
    } else {
        (plan, false)
    }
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

/// One output column of a matched Vortex leaf (either a raw scan column or a
/// non-volatile expression already composed onto the raw scan schema).
#[derive(Clone)]
enum LeafCol {
    /// Direct raw scan column index in `raw_schema`.
    Scan(usize),
    /// Non-volatile expression referencing raw scan columns `0..raw_schema.fields().len()`.
    Expr(Arc<dyn PhysicalExpr>),
}

/// Matched leaf Vortex scan and optional non-volatile `ProjectionExec` chain.
struct MatchedLeaf {
    file_scan_config: FileScanConfig,
    vortex_source: Arc<VortexSource>,
    /// Raw Arrow schema emitted by `DataSourceExec(VortexSource)`.
    raw_schema: SchemaRef,
    /// Optional projected scan-level statistics from `StatisticsContext::compute`.
    scan_stats: Option<Arc<Statistics>>,
    /// Per-column mapping from aggregate input column index to `LeafCol`.
    cols: Vec<LeafCol>,
    /// Schema seen by the aggregate (after optional `ProjectionExec`).
    input_schema: SchemaRef,
}

/// Composes `expr` (expressed over `leaf.input_schema`) down onto `leaf.raw_schema`
/// by substituting every `Column(i)` with `leaf.cols[i]`, rejecting volatile expressions.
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

/// Matches `DataSourceExec(VortexSource)` with optional non-volatile `ProjectionExec`
/// layers (supporting both pure `Column` refs and computed expressions like
/// `REGEXP_REPLACE`, `octet_length`, `date_part(to_timestamp_seconds(...))`, etc.).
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
            scan_stats: inner.scan_stats,
            cols,
            input_schema: proj.schema(),
        });
    }
    let ds = plan.downcast_ref::<DataSourceExec>()?;
    let fsc = ds.data_source().downcast_ref::<FileScanConfig>()?;
    let vs = fsc.file_source().downcast_ref::<VortexSource>()?;
    let schema = ds.schema();
    let scan_stats = datafusion::physical_plan::StatisticsContext::default()
        .compute(
            plan.as_ref(),
            &datafusion::physical_plan::StatisticsArgs::default(),
        )
        .ok();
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

/// Two-phase column reference resolved to final `DecodedSegment::columns` indices
/// once all raw scan columns have been interned.
#[derive(Debug, Clone, Copy)]
enum ColRef {
    /// Raw scan column at index `p` inside `needed_scan_cols`.
    Scan(usize),
    /// Computed column at index `c` inside `computed_cols` (final index = `needed_scan_cols.len() + c`).
    Computed(usize),
}

/// Extracts an exact `i64` bound from a DataFusion integer [`ScalarValue`].
#[inline]
fn scalar_as_exact_i64(sv: &ScalarValue) -> Option<i64> {
    match sv {
        ScalarValue::Int8(Some(v)) => Some(i64::from(*v)),
        ScalarValue::Int16(Some(v)) => Some(i64::from(*v)),
        ScalarValue::Int32(Some(v)) => Some(i64::from(*v)),
        ScalarValue::Int64(Some(v)) => Some(*v),
        ScalarValue::UInt8(Some(v)) => Some(i64::from(*v)),
        ScalarValue::UInt16(Some(v)) => Some(i64::from(*v)),
        ScalarValue::UInt32(Some(v)) => Some(i64::from(*v)),
        _ => None,
    }
}

/// Resolves `scan_col_idx` (an index into the projected `DataSourceExec`
/// `raw_schema`) to its exact physical column index in `config.file_schema()`,
/// returning `None` if `scan_col_idx` comes from a pushed non-column
/// expression, a partition column, or has a mismatched [`DataType`].
fn resolve_file_schema_col_idx(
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

/// Planner accumulator collecting unique raw scan columns and deduplicated
/// [`ComputedColSpec`]s before resolving final [`ColRef`]s.
struct ColBuilder {
    needed_scan_cols: Vec<usize>,
    computed_cols: Vec<ComputedColSpec>,
    computed_keys: Vec<(String, Vec<usize>, DataType)>,
}

impl ColBuilder {
    /// Creates an empty [`ColBuilder`].
    fn new() -> Self {
        Self {
            needed_scan_cols: Vec::new(),
            computed_cols: Vec::new(),
            computed_keys: Vec::new(),
        }
    }

    /// Interns a non-volatile `expr` (expressed over `leaf.input_schema`) as either
    /// a raw scan column or a deduplicated [`ComputedColSpec`].
    fn intern_expr(
        &mut self,
        expr: &Arc<dyn PhysicalExpr>,
        leaf: &MatchedLeaf,
        out_name: Option<&str>,
    ) -> Option<(ColRef, FieldRef)> {
        let composed = compose_expr_onto_raw(expr, leaf)?;
        if let Some(col) = (composed.as_ref() as &dyn Any).downcast_ref::<Column>() {
            let scan_idx = col.index();
            let proj_col = intern_col(&mut self.needed_scan_cols, scan_idx);
            let mut field = leaf.raw_schema.field(scan_idx).clone();
            if field.is_nullable()
                && scan_col_has_exact_zero_nulls(
                    &leaf.file_scan_config,
                    &leaf.raw_schema,
                    leaf.scan_stats.as_deref(),
                    scan_idx,
                )
            {
                field = field.with_nullable(false);
            }
            if let Some(n) = out_name
                && !n.is_empty()
            {
                field = field.with_name(n);
            }
            return Some((ColRef::Scan(proj_col), Arc::new(field)));
        }

        // Collect all unique raw scan columns referenced by `composed` and rewrite
        // `Column` indices to `0..input_proj_cols.len()`.
        let mut input_scan_cols: Vec<usize> = Vec::new();
        let mut input_proj_cols: Vec<usize> = Vec::new();
        let rewritten = composed
            .transform_down(|node| {
                if let Some(col) = (node.as_ref() as &dyn Any).downcast_ref::<Column>() {
                    let scan_idx = col.index();
                    let local_idx =
                        if let Some(pos) = input_scan_cols.iter().position(|&c| c == scan_idx) {
                            pos
                        } else {
                            let pos = input_scan_cols.len();
                            input_scan_cols.push(scan_idx);
                            input_proj_cols.push(intern_col(&mut self.needed_scan_cols, scan_idx));
                            pos
                        };
                    let f = leaf.raw_schema.field(scan_idx);
                    return Ok(Transformed::yes(
                        Arc::new(Column::new(f.name(), local_idx)) as Arc<dyn PhysicalExpr>
                    ));
                }
                Ok(Transformed::no(node))
            })
            .ok()?
            .data;

        let input_fields: Vec<FieldRef> = input_scan_cols
            .iter()
            .map(|&s| Arc::new(leaf.raw_schema.field(s).clone()))
            .collect();
        let input_schema = Arc::new(Schema::new(input_fields));
        let mut out_field = rewritten.return_field(&input_schema).ok()?.as_ref().clone();
        if let Some(n) = out_name
            && !n.is_empty()
        {
            out_field = out_field.with_name(n);
        }
        let out_field_ref: FieldRef = Arc::new(out_field);

        let dedup_key = (
            format!("{rewritten:?}"),
            input_proj_cols.clone(),
            out_field_ref.data_type().clone(),
        );
        let comp_idx = if let Some(pos) = self.computed_keys.iter().position(|k| *k == dedup_key) {
            pos
        } else {
            let pos = self.computed_cols.len();
            self.computed_keys.push(dedup_key);
            self.computed_cols.push(ComputedColSpec::new(
                rewritten,
                input_proj_cols,
                input_schema,
                Arc::clone(&out_field_ref),
            ));
            pos
        };
        Some((ColRef::Computed(comp_idx), out_field_ref))
    }

    /// Resolves a [`ColRef`] to its final index inside `DecodedSegment::columns`.
    #[inline]
    fn resolve(&self, col_ref: ColRef) -> usize {
        match col_ref {
            ColRef::Scan(p) => p,
            ColRef::Computed(c) => self.needed_scan_cols.len() + c,
        }
    }
}

/// Resolves all [`ColRef`] placeholders inside an [`AggKind`] after all scan
/// columns have been interned.
fn resolve_agg_col_ref(agg: &mut AggKind, col_ref: Option<ColRef>, builder: &ColBuilder) {
    let Some(cr) = col_ref else {
        return;
    };
    let resolved = builder.resolve(cr);
    match agg {
        AggKind::CountStar => {}
        AggKind::Count { proj_col, .. }
        | AggKind::Sum { proj_col, .. }
        | AggKind::Avg { proj_col, .. }
        | AggKind::Min { proj_col, .. }
        | AggKind::Max { proj_col, .. }
        | AggKind::MinBytes { proj_col, .. }
        | AggKind::MaxBytes { proj_col, .. }
        | AggKind::CountDistinct { proj_col, .. } => *proj_col = resolved,
    }
}

/// Matches a 1-phase or 2-phase `AggregateExec` (or 2-level `SingleDistinctToGroupBy`
/// or standalone follower `Partial`) over a Vortex leaf.
fn try_fuse_aggregate(
    outer: &AggregateExec,
    top_k: Option<TopKSpec>,
    unordered_limit: Option<usize>,
    having_expr: Option<&Arc<dyn PhysicalExpr>>,
    parent_requires_hash: bool,
) -> Option<Arc<dyn ExecutionPlan>> {
    let allow_outer_fetch = top_k.is_none() && having_expr.is_none();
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
            try_fuse_single_distinct_to_group_by(outer, top_k.clone(), merged_limit, having_expr)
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
            // Distributed follower Partial mode: no TopK, HAVING, or unordered_limit pushdown.
            if top_k.is_some() || merged_limit.is_some() || having_expr.is_some() {
                return None;
            }
            (AggregateOutputMode::Partial, outer)
        }
        AggregateMode::PartialReduce => return None,
    };

    // Zero-group-key non-distinct scalar aggregates are owned exclusively by
    // `oracle::fused::FusedScalarAggregateExec` (no selectable duplicate).
    if bottom_agg.group_expr().expr().is_empty()
        && !bottom_agg.aggr_expr().iter().any(|a| a.is_distinct())
    {
        return None;
    }

    let leaf = match_vortex_leaf(bottom_agg.input())?;

    // Extract GROUP BY columns (pure Column refs or non-volatile computed expressions).
    let mut builder = ColBuilder::new();
    let mut pending_keys: Vec<(ColRef, FieldRef)> =
        Vec::with_capacity(bottom_agg.group_expr().expr().len());
    for (expr, name) in bottom_agg.group_expr().expr() {
        let (col_ref, field) = builder.intern_expr(expr, &leaf, Some(name.as_str()))?;
        pending_keys.push((col_ref, field));
    }

    // Extract aggregate functions from bottom_agg (which sees leaf.input_schema).
    let mut pending_aggs: Vec<(AggKind, Option<ColRef>)> =
        Vec::with_capacity(bottom_agg.aggr_expr().len());
    for aggr_expr in bottom_agg.aggr_expr() {
        let matched = match_aggr_expr(aggr_expr, &leaf, &mut builder, output_mode)?;
        pending_aggs.push(matched);
    }

    // Resolve all ColRefs now that `builder.needed_scan_cols` is finalized.
    let key_cols: Vec<(usize, FieldRef)> = pending_keys
        .into_iter()
        .map(|(cr, f)| (builder.resolve(cr), f))
        .collect();
    let mut aggs = Vec::with_capacity(pending_aggs.len());
    let mut agg_bounds = Vec::with_capacity(pending_aggs.len());
    for (mut kind, col_ref) in pending_aggs {
        let bounds = match col_ref {
            Some(ColRef::Scan(p)) => scan_col_exact_i64_bounds(
                &leaf.file_scan_config,
                &leaf.raw_schema,
                leaf.scan_stats.as_deref(),
                builder.needed_scan_cols[p],
            ),
            _ => None,
        };
        resolve_agg_col_ref(&mut kind, col_ref, &builder);
        aggs.push(kind);
        agg_bounds.push(bounds);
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

    let having = match having_expr {
        Some(pred) => extract_having_predicates(pred, key_cols.len(), &aggs)?,
        None => Vec::new(),
    };
    let mut layout = KeyLayout::choose(&key_cols);
    let effective_top_k = sanitize_top_k(&layout, top_k);
    let has_distinct = aggs.iter().any(AggKind::is_count_distinct);
    let effective_limit = match merged_limit {
        Some(k)
            if !matches!(layout, KeyLayout::Empty | KeyLayout::RowBytes(_))
                && !has_distinct
                && having.is_empty() =>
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

    let scatter_spec = if effective_limit.is_none() {
        ScatterSpec::build_with_inline(&aggs, &agg_bounds, &key_cols, &mut layout)
    } else {
        ScatterSpec::build(&aggs)
    };
    let exec: Arc<dyn ExecutionPlan> =
        Arc::new(VortexAggregateExec::from_spec(VortexAggregateSpec {
            file_scan_config: leaf.file_scan_config,
            vortex_source: leaf.vortex_source,
            needed_scan_cols: builder.needed_scan_cols,
            computed_cols: builder.computed_cols,
            layout,
            aggs,
            scatter_spec,
            output_mode,
            having,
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
    having_expr: Option<&Arc<dyn PhysicalExpr>>,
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
    let mut builder = ColBuilder::new();

    // Map outer group keys through inner_bottom.group_expr().
    let mut pending_keys: Vec<(ColRef, FieldRef)> = Vec::with_capacity(outer_group_len);
    for (i, (expr, name)) in inner_bottom.group_expr().expr()[..outer_group_len]
        .iter()
        .enumerate()
    {
        let out_name = &outer_bottom.group_expr().expr()[i].1;
        let effective_name = if out_name.is_empty() {
            name.as_str()
        } else {
            out_name.as_str()
        };
        let (col_ref, field) = builder.intern_expr(expr, &leaf, Some(effective_name))?;
        pending_keys.push((col_ref, field));
    }

    // Map the distinct column (last inner group key).
    let (distinct_expr, _) = &inner_bottom.group_expr().expr()[outer_group_len];
    let (distinct_col_ref, distinct_field) = builder.intern_expr(distinct_expr, &leaf, None)?;
    let distinct_type = distinct_field.data_type().clone();
    DistinctValKind::from_data_type(&distinct_type)?;

    // Match each outer aggregate: either `count(inner_group[outer_group_len])` -> CountDistinct,
    // or a side aggregate referencing one of `inner_bottom.aggr_expr()`.
    let mut pending_aggs: Vec<(AggKind, Option<ColRef>)> =
        Vec::with_capacity(outer_bottom.aggr_expr().len());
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
            pending_aggs.push((
                AggKind::CountDistinct {
                    proj_col: 0,
                    input_type: distinct_type.clone(),
                },
                Some(distinct_col_ref),
            ));
        } else if col.index() >= inner_group_len {
            let inner_agg_idx = col.index() - inner_group_len;
            let inner_aggr = inner_bottom.aggr_expr().get(inner_agg_idx)?;
            let (kind, col_ref) =
                match_aggr_expr(inner_aggr, &leaf, &mut builder, AggregateOutputMode::Final)?;
            match (outer_aggr.fun().name(), &kind) {
                ("sum", AggKind::Sum { .. } | AggKind::CountStar | AggKind::Count { .. })
                | ("min", AggKind::Min { .. } | AggKind::MinBytes { .. })
                | ("max", AggKind::Max { .. } | AggKind::MaxBytes { .. }) => {
                    pending_aggs.push((kind, col_ref));
                }
                _ => return None,
            }
        } else {
            return None;
        }
    }
    if !saw_distinct {
        return None;
    }
    let key_cols: Vec<(usize, FieldRef)> = pending_keys
        .into_iter()
        .map(|(cr, f)| (builder.resolve(cr), f))
        .collect();
    let mut aggs = Vec::with_capacity(pending_aggs.len());
    let mut agg_bounds = Vec::with_capacity(pending_aggs.len());
    for (mut kind, col_ref) in pending_aggs {
        let bounds = match col_ref {
            Some(ColRef::Scan(p)) => scan_col_exact_i64_bounds(
                &leaf.file_scan_config,
                &leaf.raw_schema,
                leaf.scan_stats.as_deref(),
                builder.needed_scan_cols[p],
            ),
            _ => None,
        };
        resolve_agg_col_ref(&mut kind, col_ref, &builder);
        aggs.push(kind);
        agg_bounds.push(bounds);
    }
    let having = match having_expr {
        Some(pred) => extract_having_predicates(pred, key_cols.len(), &aggs)?,
        None => Vec::new(),
    };
    let mut layout = KeyLayout::choose(&key_cols);
    let effective_top_k = sanitize_top_k(&layout, top_k);
    let _ = unordered_limit;

    let output_partitions = match layout {
        KeyLayout::Empty => 1,
        _ => outer.properties().partitioning.partition_count().max(1),
    };

    let scatter_spec = ScatterSpec::build_with_inline(&aggs, &agg_bounds, &key_cols, &mut layout);
    Some(Arc::new(VortexAggregateExec::from_spec(
        VortexAggregateSpec {
            file_scan_config: leaf.file_scan_config,
            vortex_source: leaf.vortex_source,
            needed_scan_cols: builder.needed_scan_cols,
            computed_cols: builder.computed_cols,
            layout,
            aggs,
            scatter_spec,
            output_mode: AggregateOutputMode::Final,
            having,
            top_k: effective_top_k,
            unordered_limit: None,
            output_partitions,
            output_schema: outer.schema(),
        },
    )))
}

/// Converts one DataFusion [`AggregateFunctionExpr`] into an orthogonal [`AggKind`]
/// and optional [`ColRef`] (supporting both direct columns and non-volatile computed inputs).
fn match_aggr_expr(
    aggr: &Arc<datafusion::physical_expr::aggregate::AggregateFunctionExpr>,
    leaf: &MatchedLeaf,
    builder: &mut ColBuilder,
    mode: AggregateOutputMode,
) -> Option<(AggKind, Option<ColRef>)> {
    if !aggr.order_bys().is_empty() {
        return None;
    }
    let name = aggr.fun().name();
    let args = aggr.expressions();

    if aggr.is_distinct() {
        if mode == AggregateOutputMode::Partial || name != "count" || args.len() != 1 {
            return None;
        }
        let (col_ref, field) = builder.intern_expr(&args[0], leaf, None)?;
        let dt = field.data_type().clone();
        DistinctValKind::from_data_type(&dt)?;
        return Some((
            AggKind::CountDistinct {
                proj_col: 0,
                input_type: dt,
            },
            Some(col_ref),
        ));
    }

    match name {
        "count" => {
            if args.is_empty() {
                return Some((AggKind::CountStar, None));
            }
            if args.len() == 1 {
                if let Some(lit) = (args[0].as_ref() as &dyn Any).downcast_ref::<Literal>() {
                    return if lit.value().is_null() {
                        None
                    } else {
                        Some((AggKind::CountStar, None))
                    };
                }
                let (col_ref, field) = builder.intern_expr(&args[0], leaf, None)?;
                if !field.is_nullable() {
                    return Some((AggKind::CountStar, None));
                }
                return Some((
                    AggKind::Count {
                        proj_col: 0,
                        input_type: field.data_type().clone(),
                    },
                    Some(col_ref),
                ));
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
            let inner_expr =
                unwrap_lossless_numeric_expr(&args[0], &leaf.input_schema, &output_type);
            let (col_ref, field) = builder.intern_expr(&inner_expr, leaf, None)?;
            let input_type = field.data_type().clone();
            if !is_numeric_agg_input(&input_type) {
                return None;
            }
            Some((
                AggKind::Sum {
                    proj_col: 0,
                    input_type,
                    output_type,
                    input_nullable: field.is_nullable(),
                },
                Some(col_ref),
            ))
        }
        "avg" => {
            if args.len() != 1 || *aggr.field().data_type() != DataType::Float64 {
                return None;
            }
            let inner_expr =
                unwrap_lossless_numeric_expr(&args[0], &leaf.input_schema, &DataType::Float64);
            let (col_ref, field) = builder.intern_expr(&inner_expr, leaf, None)?;
            let input_type = field.data_type().clone();
            if !is_numeric_agg_input(&input_type) {
                return None;
            }
            Some((
                AggKind::Avg {
                    proj_col: 0,
                    input_type,
                    input_nullable: field.is_nullable(),
                },
                Some(col_ref),
            ))
        }
        "min" | "max" => {
            if args.len() != 1 {
                return None;
            }
            let (col_ref, field) = builder.intern_expr(&args[0], leaf, None)?;
            let dt = field.data_type().clone();
            if is_str_or_bin_type(&dt) {
                let kind = if name == "min" {
                    AggKind::MinBytes {
                        proj_col: 0,
                        data_type: dt,
                    }
                } else {
                    AggKind::MaxBytes {
                        proj_col: 0,
                        data_type: dt,
                    }
                };
                Some((kind, Some(col_ref)))
            } else if is_minmax_numeric_type(&dt) {
                let kind = if name == "min" {
                    AggKind::Min {
                        proj_col: 0,
                        data_type: dt,
                        input_nullable: field.is_nullable(),
                    }
                } else {
                    AggKind::Max {
                        proj_col: 0,
                        data_type: dt,
                        input_nullable: field.is_nullable(),
                    }
                };
                Some((kind, Some(col_ref)))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Unwraps a strictly lossless same-family widening [`CastExpr`] around any
/// non-volatile expression so `SUM`/`AVG` preserve native narrow scatter widths
/// (`Int16 -> ScatterColKind::I16`, etc.) without unwrapping lossy casts.
fn unwrap_lossless_numeric_expr(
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
