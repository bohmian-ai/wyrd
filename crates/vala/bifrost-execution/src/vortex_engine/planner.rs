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
use datafusion::config::ConfigOptions;
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::datasource::source::{DataSource as _, DataSourceExec};
use datafusion::logical_expr::Operator;
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_expr::aggregate::AggregateFunctionExpr;
use datafusion::physical_expr::expressions::{
    BinaryExpr, CaseExpr, CastExpr, Column, Literal, NotExpr,
};
use datafusion::physical_expr_common::physical_expr::is_volatile;
use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode};
use datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec;
use datafusion::physical_plan::execution_plan::{ChildrenPropertiesMode, ReplaceChildrenOptions};
use datafusion::physical_plan::filter::FilterExec;
use datafusion::physical_plan::filter_pushdown::PushedDown;
use datafusion::physical_plan::limit::{GlobalLimitExec, LocalLimitExec};
use datafusion::physical_plan::projection::ProjectionExec;
use datafusion::physical_plan::repartition::RepartitionExec;
use datafusion::physical_plan::sorts::sort::SortExec;
use datafusion::physical_plan::{Distribution, ExecutionPlan, Partitioning};
use datafusion::scalar::ScalarValue;
use vortex_datafusion::VortexSource;

use super::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
use super::dict_eval::ComputedColSpec;
use super::having::extract_having_predicates;
use super::key_layout::{
    CaseDictSelect, CaseIntPred, CompositeDictKeySchema, IntCmpOp, KeyLayout, is_str_or_bin_type,
};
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

/// Attempts to fuse a single physical plan root (`SortExec`, `FilterExec`, or
/// `AggregateExec`) for shapes not yet retired to `oracle/fused/`.
///
/// Ordered row Top-K (`VortexTopKScanExec`), `COUNT(DISTINCT)` with riders,
/// restricted two-pass grouped Top-K, and raw-key count-only LIMIT are owned
/// exclusively by `oracle/fused/` (REQ-008: no selectable duplicates).
fn try_fuse_node(
    node: &Arc<dyn ExecutionPlan>,
    parent_requires_hash: bool,
) -> Option<Arc<dyn ExecutionPlan>> {
    // Retain the physical limit so a stalled or declined pilot can fall back to
    // complete grouping without changing output cardinality.
    if !parent_requires_hash && let Some(fused) = try_fuse_limit(node, None) {
        return Some(fused);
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
            && let Some(fused) = try_fuse_aggregate(agg, Some(spec), None, agg_needs_hash, None)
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
                    Some(filter.predicate()),
                    inner_needs_hash,
                    None,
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
    }

    // 2. Standalone pushable HAVING FilterExec directly above AggregateExec.
    if let Some(filter) = node.downcast_ref::<FilterExec>()
        && filter.projection().is_none()
    {
        let (inner_node, inner_had_coalesce) = peel_optional_coalesce(filter.input());
        let inner_needs_hash = parent_requires_hash && !inner_had_coalesce;
        if let Some(agg) = inner_node.downcast_ref::<AggregateExec>()
            && let Some(fused) =
                try_fuse_aggregate(agg, None, Some(filter.predicate()), inner_needs_hash, None)
        {
            return if inner_had_coalesce {
                Some(Arc::new(CoalescePartitionsExec::new(fused)))
            } else {
                Some(fused)
            };
        }
    }

    // 3. Standalone AggregateExec (Final, Single, or follower Partial) without
    //    `fetch`.
    if let Some(agg) = node.downcast_ref::<AggregateExec>()
        && agg.fetch().is_none()
    {
        return try_fuse_aggregate(agg, None, None, parent_requires_hash, None);
    }

    None
}

/// Follows only a bounded, unordered path to a final aggregate. Keep every
/// wrapper, including partition coalescing and the fallback LIMIT. A filter,
/// ordering, OFFSET or computed projection is a semantic boundary.
fn try_fuse_limit(
    node: &Arc<dyn ExecutionPlan>,
    bound: Option<usize>,
) -> Option<Arc<dyn ExecutionPlan>> {
    let (child, fetch) = if let Some(limit) = node.downcast_ref::<GlobalLimitExec>() {
        if limit.skip() != 0 {
            return None;
        }
        (limit.input(), Some(limit.fetch()?))
    } else if let Some(limit) = node.downcast_ref::<LocalLimitExec>() {
        (limit.input(), Some(limit.fetch()))
    } else if let Some(coalesce) = node.downcast_ref::<CoalescePartitionsExec>() {
        (coalesce.input(), coalesce.fetch())
    } else if let Some(projection) = node.downcast_ref::<ProjectionExec>() {
        if projection
            .expr()
            .iter()
            .any(|p| !(p.expr.as_ref() as &dyn Any).is::<Column>())
        {
            return None;
        }
        (projection.input(), None)
    } else {
        let limit = bound?;
        let agg = node.downcast_ref::<AggregateExec>()?;
        return try_fuse_aggregate(agg, None, None, false, Some(limit));
    };
    let limit = bound.into_iter().chain(fetch).min()?;
    let rewritten = try_fuse_limit(child, Some(limit))?;
    node.clone()
        .replace_children(
            vec![rewritten],
            ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute),
        )
        .ok()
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
    Some(TopKSpec {
        limit,
        sort_cols: sort_cols.into(),
    })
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

/// Matches `DataSourceExec(VortexSource)` with optional non-volatile `ProjectionExec`
/// layers and computes scan-level statistics for `VortexAggregateExec`.
fn match_vortex_leaf(plan: &Arc<dyn ExecutionPlan>) -> Option<MatchedLeaf> {
    match_vortex_leaf_with(
        plan,
        LeafMatchOptions {
            push_filters: false,
            compute_stats: true,
        },
    )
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
        | AggKind::MaxBytes { proj_col, .. } => *proj_col = resolved,
    }
}

/// Per-key plan entry distinguishing kept `GROUP BY` keys from redundant
/// dependent integer-offset keys (`col ± const`) trimmed from the physical
/// aggregate and reconstructed in a post-aggregate `ProjectionExec`.
enum KeyPlan {
    /// Key retained in the physical [`VortexAggregateExec`] at `kept_pos`.
    Kept {
        /// Zero-based position inside the trimmed `GROUP BY` key list.
        kept_pos: usize,
    },
    /// Dependent integer-offset key trimmed from `GROUP BY` and reconstructed
    /// from its kept base key in a post-aggregate `ProjectionExec`.
    Trimmed {
        /// Raw scan column index of the base integer column.
        base_scan_idx: usize,
        /// Original `GROUP BY` position of the kept base column.
        base_orig_idx: usize,
        /// Original expression composed onto `leaf.raw_schema`.
        composed: Arc<dyn PhysicalExpr>,
    },
}

/// Outcome of trimming redundant dependent integer-offset `GROUP BY` keys.
struct KeyTrimPlan {
    /// Per-original-key disposition (`Kept` or `Trimmed`).
    key_plans: Vec<KeyPlan>,
    /// Original indices of grouping keys retained for aggregation.
    kept_orig_indices: Vec<usize>,
    /// Map from original key index to its compacted position in `kept_orig_indices`.
    orig_to_kept: Vec<Option<usize>>,
}

impl KeyTrimPlan {
    /// Plans which `GROUP BY` keys stay in the aggregate and which dependent
    /// integer-offset keys (`col ± const`) can be reconstructed post-aggregate.
    fn build(
        composed_keys: &[(Arc<dyn PhysicalExpr>, &str)],
        raw_schema: &SchemaRef,
        output_mode: AggregateOutputMode,
        top_k: Option<&TopKSpec>,
    ) -> Self {
        let orig_key_count = composed_keys.len();
        let mut base_scan_to_orig: Vec<(usize, usize)> = Vec::new();
        if output_mode == AggregateOutputMode::Final {
            for (orig_idx, (composed, _)) in composed_keys.iter().enumerate() {
                if let Some(col) = (composed.as_ref() as &dyn Any).downcast_ref::<Column>()
                    && is_integer_type(raw_schema.field(col.index()).data_type())
                    && !base_scan_to_orig.iter().any(|(s, _)| *s == col.index())
                {
                    base_scan_to_orig.push((col.index(), orig_idx));
                }
            }
        }
        let mut key_plans: Vec<KeyPlan> = Vec::with_capacity(orig_key_count);
        let mut kept_orig_indices: Vec<usize> = Vec::with_capacity(orig_key_count);
        let mut orig_to_kept: Vec<Option<usize>> = vec![None; orig_key_count];
        for (orig_idx, (composed, _)) in composed_keys.iter().enumerate() {
            let is_sorted_key =
                top_k.is_some_and(|spec| spec.sort_cols.iter().any(|sc| sc.output_col == orig_idx));
            if output_mode == AggregateOutputMode::Final
                && !is_sorted_key
                && let Some(base_scan_idx) =
                    match_dependent_integer_offset_key(composed, raw_schema)
                && let Some(&(_, base_orig_idx)) =
                    base_scan_to_orig.iter().find(|(s, _)| *s == base_scan_idx)
                && base_orig_idx != orig_idx
            {
                key_plans.push(KeyPlan::Trimmed {
                    base_scan_idx,
                    base_orig_idx,
                    composed: Arc::clone(composed),
                });
            } else {
                let kept_pos = kept_orig_indices.len();
                kept_orig_indices.push(orig_idx);
                orig_to_kept[orig_idx] = Some(kept_pos);
                key_plans.push(KeyPlan::Kept { kept_pos });
            }
        }
        Self {
            key_plans,
            kept_orig_indices,
            orig_to_kept,
        }
    }

    /// Returns `true` when at least one dependent key was trimmed.
    fn has_trimmed_keys(&self) -> bool {
        self.kept_orig_indices.len() < self.key_plans.len()
    }

    /// Builds the aggregate's output schema before any post-aggregate
    /// reconstruction projection.
    fn aggregate_output_schema(
        &self,
        outer_schema: &SchemaRef,
        agg_out_col_count: usize,
    ) -> SchemaRef {
        if !self.has_trimmed_keys() {
            return Arc::clone(outer_schema);
        }
        let orig_key_count = self.key_plans.len();
        let mut fields: Vec<FieldRef> =
            Vec::with_capacity(self.kept_orig_indices.len() + agg_out_col_count);
        for &orig_idx in &self.kept_orig_indices {
            fields.push(Arc::clone(&outer_schema.fields()[orig_idx]));
        }
        for agg_field in &outer_schema.fields()[orig_key_count..] {
            fields.push(Arc::clone(agg_field));
        }
        Arc::new(Schema::new(fields))
    }

    /// Remaps `top_k` sort column indices from `outer_schema` to the trimmed
    /// aggregate output schema when keys were removed.
    fn remap_top_k(&self, top_k: Option<TopKSpec>) -> Option<TopKSpec> {
        if !self.has_trimmed_keys() {
            return top_k;
        }
        let orig_key_count = self.key_plans.len();
        let kept_len = self.kept_orig_indices.len();
        top_k.and_then(|mut spec| {
            for sc in Arc::make_mut(&mut spec.sort_cols) {
                if sc.output_col < orig_key_count {
                    sc.output_col = self.orig_to_kept[sc.output_col]?;
                } else {
                    sc.output_col = kept_len + (sc.output_col - orig_key_count);
                }
            }
            Some(spec)
        })
    }

    /// Wraps `agg_exec` in a post-aggregate `ProjectionExec` reconstructing
    /// trimmed dependent integer-offset keys so the output schema matches
    /// `outer_schema` bit-for-bit.
    fn wrap_reconstruction_projection(
        self,
        agg_exec: Arc<dyn ExecutionPlan>,
        outer_schema: &SchemaRef,
        agg_output_schema: &SchemaRef,
        agg_out_col_count: usize,
    ) -> Option<Arc<dyn ExecutionPlan>> {
        if !self.has_trimmed_keys() {
            return Some(agg_exec);
        }
        let orig_key_count = self.key_plans.len();
        let kept_len = self.kept_orig_indices.len();
        let mut proj_exprs: Vec<(Arc<dyn PhysicalExpr>, String)> =
            Vec::with_capacity(outer_schema.fields().len());
        for (orig_idx, plan) in self.key_plans.into_iter().enumerate() {
            let out_name = outer_schema.field(orig_idx).name().clone();
            match plan {
                KeyPlan::Kept { kept_pos } => {
                    let col_name = agg_output_schema.field(kept_pos).name();
                    proj_exprs.push((Arc::new(Column::new(col_name, kept_pos)), out_name));
                }
                KeyPlan::Trimmed {
                    base_scan_idx,
                    base_orig_idx,
                    composed,
                } => {
                    let base_kept_pos = self.orig_to_kept[base_orig_idx]?;
                    let base_col =
                        Column::new(agg_output_schema.field(base_kept_pos).name(), base_kept_pos);
                    let rewritten =
                        rewrite_dependent_offset_expr(&composed, base_scan_idx, &base_col)?;
                    proj_exprs.push((rewritten, out_name));
                }
            }
        }
        for j in 0..agg_out_col_count {
            let src_idx = kept_len + j;
            let out_name = outer_schema.field(orig_key_count + j).name().clone();
            let src_name = agg_output_schema.field(src_idx).name();
            proj_exprs.push((Arc::new(Column::new(src_name, src_idx)), out_name));
        }

        let proj = ProjectionExec::try_new(proj_exprs, agg_exec).ok()?;
        let proj_schema = proj.schema();
        if proj_schema.fields().len() != outer_schema.fields().len()
            || !proj_schema
                .fields()
                .iter()
                .zip(outer_schema.fields())
                .all(|(got, exp)| got.data_type() == exp.data_type())
        {
            return None;
        }
        Some(Arc::new(proj))
    }
}

/// Resolves the aggregate output mode, bottom `AggregateExec`, and matched
/// Vortex scan leaf when `outer` is eligible for fusion.
fn resolve_aggregate_leaf<'a>(
    outer: &'a AggregateExec,
    top_k: Option<&TopKSpec>,
    having_expr: Option<&Arc<dyn PhysicalExpr>>,
    parent_requires_hash: bool,
    unordered_limit: Option<usize>,
) -> Option<(AggregateOutputMode, &'a AggregateExec, MatchedLeaf)> {
    if has_unsupported_agg_clauses(outer, false) {
        return None;
    }
    // Preserve DataFusion Hash partitioning contract when an upstream operator
    // (such as HashJoinExec) relies on HashPartitioned output from this aggregate.
    if parent_requires_hash && matches!(outer.properties().partitioning, Partitioning::Hash(_, _)) {
        return None;
    }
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
            // Distributed follower Partial mode: no TopK or HAVING pushdown.
            if top_k.is_some() || having_expr.is_some() || unordered_limit.is_some() {
                return None;
            }
            (AggregateOutputMode::Partial, outer)
        }
        AggregateMode::PartialReduce => return None,
    };
    // Zero-group-key scalar aggregates and all COUNT(DISTINCT) aggregates are
    // owned exclusively by `oracle/fused/` (no selectable duplicates per REQ-008).
    if bottom_agg.group_expr().expr().is_empty()
        || bottom_agg.aggr_expr().iter().any(|a| a.is_distinct())
    {
        return None;
    }
    let leaf = match_vortex_leaf(bottom_agg.input())?;
    Some((output_mode, bottom_agg, leaf))
}

/// Interned kept group-by column references alongside any matched native
/// `CASE` dictionary selection for each kept key position.
type InternedGroupKeys = (Vec<(ColRef, FieldRef)>, Vec<Option<CaseDictSelect>>);

/// Interns the kept `GROUP BY` expressions into `builder`, intercepting native
/// `CASE` dictionary selections whenever the key set is composite-dict eligible.
fn intern_kept_group_keys(
    group_exprs: &[(Arc<dyn PhysicalExpr>, String)],
    composed_keys: &[(Arc<dyn PhysicalExpr>, &str)],
    kept_orig_indices: &[usize],
    leaf: &MatchedLeaf,
    builder: &mut ColBuilder,
) -> Option<InternedGroupKeys> {
    let kept_fields_for_composite: Option<Vec<(usize, FieldRef)>> = kept_orig_indices
        .iter()
        .map(|&orig_idx| {
            let (composed, _) = &composed_keys[orig_idx];
            let f = composed.return_field(&leaf.raw_schema).ok()?;
            Some((0usize, f))
        })
        .collect();
    let composite_eligible = kept_fields_for_composite
        .as_deref()
        .is_some_and(|cols| CompositeDictKeySchema::try_new(cols, &[]).is_some());

    let mut pending_keys: Vec<(ColRef, FieldRef)> = Vec::with_capacity(kept_orig_indices.len());
    let mut case_selects: Vec<Option<CaseDictSelect>> = Vec::with_capacity(kept_orig_indices.len());
    for &orig_idx in kept_orig_indices {
        let (expr, name) = &group_exprs[orig_idx];
        let (composed, _) = &composed_keys[orig_idx];
        if composite_eligible
            && let Some((col_ref, field, case_sel)) =
                try_match_case_dict_key(composed, &leaf.raw_schema, builder, Some(name))
        {
            pending_keys.push((col_ref, field));
            case_selects.push(Some(case_sel));
            continue;
        }
        let (col_ref, field) = builder.intern_expr(expr, leaf, Some(name.as_str()))?;
        pending_keys.push((col_ref, field));
        case_selects.push(None);
    }
    Some((pending_keys, case_selects))
}

/// Validates that the planned key and aggregate columns match `outer.schema()`
/// column count and partial-mode data types, returning `agg_out_col_count`.
fn validate_aggregate_output_schema(
    outer: &AggregateExec,
    output_mode: AggregateOutputMode,
    orig_key_count: usize,
    key_cols: &[(usize, FieldRef)],
    aggs: &[AggKind],
) -> Option<usize> {
    let agg_out_col_count: usize = aggs.iter().map(|a| a.output_col_count(output_mode)).sum();
    let expected_cols = orig_key_count + agg_out_col_count;
    if expected_cols != outer.schema().fields().len() {
        return None;
    }
    if output_mode == AggregateOutputMode::Partial {
        let mut expected_types: Vec<DataType> = Vec::with_capacity(expected_cols);
        for (_, f) in key_cols {
            expected_types.push(f.data_type().clone());
        }
        for agg in aggs {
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
    Some(agg_out_col_count)
}

/// Resolves pending aggregates' projected column indices and optional exact
/// `i64` column bounds from `leaf`.
fn resolve_pending_aggs(
    pending_aggs: Vec<(AggKind, Option<ColRef>)>,
    leaf: &MatchedLeaf,
    builder: &ColBuilder,
) -> (Vec<AggKind>, Vec<Option<(i64, i64)>>) {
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
        resolve_agg_col_ref(&mut kind, col_ref, builder);
        aggs.push(kind);
        agg_bounds.push(bounds);
    }
    (aggs, agg_bounds)
}

/// Matches a 1-phase or 2-phase non-distinct `AggregateExec` (or standalone
/// follower `Partial`) over a Vortex leaf.
fn try_fuse_aggregate(
    outer: &AggregateExec,
    top_k: Option<TopKSpec>,
    having_expr: Option<&Arc<dyn PhysicalExpr>>,
    parent_requires_hash: bool,
    unordered_limit: Option<usize>,
) -> Option<Arc<dyn ExecutionPlan>> {
    let (output_mode, bottom_agg, leaf) = resolve_aggregate_leaf(
        outer,
        top_k.as_ref(),
        having_expr,
        parent_requires_hash,
        unordered_limit,
    )?;

    let group_exprs = bottom_agg.group_expr().expr();
    let orig_key_count = group_exprs.len();
    let mut composed_keys: Vec<(Arc<dyn PhysicalExpr>, &str)> = Vec::with_capacity(orig_key_count);
    for (expr, name) in group_exprs {
        composed_keys.push((compose_expr_onto_raw(expr, &leaf)?, name.as_str()));
    }

    let trim_plan = KeyTrimPlan::build(
        &composed_keys,
        &leaf.raw_schema,
        output_mode,
        top_k.as_ref(),
    );
    let mut builder = ColBuilder::new();
    let (pending_keys, case_selects) = intern_kept_group_keys(
        group_exprs,
        &composed_keys,
        &trim_plan.kept_orig_indices,
        &leaf,
        &mut builder,
    )?;

    let mut pending_aggs: Vec<(AggKind, Option<ColRef>)> =
        Vec::with_capacity(bottom_agg.aggr_expr().len());
    for aggr_expr in bottom_agg.aggr_expr() {
        pending_aggs.push(match_aggr_expr(
            aggr_expr,
            &leaf,
            &mut builder,
            output_mode,
        )?);
    }

    let key_cols: Vec<(usize, FieldRef)> = pending_keys
        .into_iter()
        .map(|(cr, f)| (builder.resolve(cr), f))
        .collect();
    let (aggs, agg_bounds) = resolve_pending_aggs(pending_aggs, &leaf, &builder);

    let agg_out_col_count =
        validate_aggregate_output_schema(outer, output_mode, orig_key_count, &key_cols, &aggs)?;
    let having = match having_expr {
        Some(pred) => extract_having_predicates(pred, orig_key_count, &aggs)?,
        None => Vec::new(),
    };
    let mut layout = KeyLayout::choose_with_case(&key_cols, &case_selects);
    if unordered_limit.is_some()
        && (matches!(layout, KeyLayout::Empty | KeyLayout::RowBytes(_))
            || trim_plan.has_trimmed_keys()
            || !builder.computed_cols.is_empty()
            || (bottom_agg.aggr_expr().len() == 1
                && is_count_star_aggr(&bottom_agg.aggr_expr()[0])))
    {
        return None;
    }

    let effective_top_k = sanitize_top_k(&layout, trim_plan.remap_top_k(top_k));
    let output_partitions = match layout {
        KeyLayout::Empty => 1,
        _ => outer.properties().partitioning.partition_count().max(1),
    };
    let outer_schema = outer.schema();
    let agg_output_schema = trim_plan.aggregate_output_schema(&outer_schema, agg_out_col_count);
    let scatter_spec = ScatterSpec::build_with_inline(&aggs, &agg_bounds, &key_cols, &mut layout);
    let agg_exec: Arc<dyn ExecutionPlan> =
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
            unordered_limit,
            output_partitions,
            output_schema: Arc::clone(&agg_output_schema),
        }));

    trim_plan.wrap_reconstruction_projection(
        agg_exec,
        &outer_schema,
        &agg_output_schema,
        agg_out_col_count,
    )
}

/// Matches `MIN(expr)` or `MAX(expr)` for supported numeric or byte/string types.
fn match_min_max_aggr(
    name: &str,
    arg: &Arc<dyn PhysicalExpr>,
    leaf: &MatchedLeaf,
    builder: &mut ColBuilder,
) -> Option<(AggKind, Option<ColRef>)> {
    let (col_ref, field) = builder.intern_expr(arg, leaf, None)?;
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

/// Converts one DataFusion [`AggregateFunctionExpr`] into an orthogonal [`AggKind`]
/// and optional [`ColRef`] (supporting both direct columns and non-volatile computed inputs).
fn match_aggr_expr(
    aggr: &Arc<datafusion::physical_expr::aggregate::AggregateFunctionExpr>,
    leaf: &MatchedLeaf,
    builder: &mut ColBuilder,
    _mode: AggregateOutputMode,
) -> Option<(AggKind, Option<ColRef>)> {
    if !aggr.order_bys().is_empty() || aggr.is_distinct() {
        return None;
    }
    let name = aggr.fun().name();
    let args = aggr.expressions();

    match name {
        "count" => {
            if is_count_star_aggr(aggr) {
                return Some((AggKind::CountStar, None));
            }
            if args.len() == 1 {
                if (args[0].as_ref() as &dyn Any)
                    .downcast_ref::<Literal>()
                    .is_some()
                {
                    return None;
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
        "min" | "max" if args.len() == 1 => match_min_max_aggr(name, &args[0], leaf, builder),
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

/// Returns `true` when `dt` is a signed or unsigned Arrow integer type.
#[inline]
const fn is_integer_type(dt: &DataType) -> bool {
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

/// Returns `true` when casting from integer type `src` to integer type `dst`
/// is strictly lossless (every value of `src` maps injectively into `dst`).
#[inline]
const fn is_lossless_int_cast(src: &DataType, dst: &DataType) -> bool {
    matches!(
        (src, dst),
        (
            DataType::Int8,
            DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64
        ) | (
            DataType::Int16,
            DataType::Int16 | DataType::Int32 | DataType::Int64
        ) | (DataType::Int32, DataType::Int32 | DataType::Int64)
            | (DataType::Int64, DataType::Int64)
            | (
                DataType::UInt8,
                DataType::UInt8
                    | DataType::UInt16
                    | DataType::UInt32
                    | DataType::UInt64
                    | DataType::Int16
                    | DataType::Int32
                    | DataType::Int64
            )
            | (
                DataType::UInt16,
                DataType::UInt16
                    | DataType::UInt32
                    | DataType::UInt64
                    | DataType::Int32
                    | DataType::Int64
            )
            | (
                DataType::UInt32,
                DataType::UInt32 | DataType::UInt64 | DataType::Int64
            )
            | (DataType::UInt64, DataType::UInt64)
    )
}

/// Extracts the raw scan column index from an integer [`Column`] or a lossless
/// integer widening [`CastExpr`] wrapping an integer [`Column`].
fn extract_integer_col_ref(expr: &Arc<dyn PhysicalExpr>, raw_schema: &SchemaRef) -> Option<usize> {
    if let Some(col) = (expr.as_ref() as &dyn Any).downcast_ref::<Column>() {
        let dt = raw_schema.fields().get(col.index())?.data_type();
        return is_integer_type(dt).then_some(col.index());
    }
    if let Some(cast) = (expr.as_ref() as &dyn Any).downcast_ref::<CastExpr>()
        && let Some(col) = (cast.expr().as_ref() as &dyn Any).downcast_ref::<Column>()
    {
        let src_dt = raw_schema.fields().get(col.index())?.data_type();
        if is_lossless_int_cast(src_dt, cast.cast_type()) {
            return Some(col.index());
        }
    }
    None
}

/// Returns `true` when `expr` is a non-null integer [`Literal`].
fn is_non_null_integer_literal(expr: &Arc<dyn PhysicalExpr>) -> bool {
    (expr.as_ref() as &dyn Any)
        .downcast_ref::<Literal>()
        .is_some_and(|lit| !lit.value().is_null() && is_integer_type(&lit.value().data_type()))
}

/// Matches a dependent integer-offset grouping expression of the form
/// `col - const`, `col + const`, or `const + col` (with optional lossless
/// integer widening cast on `col`), returning the raw scan index of `col`.
///
/// Because `f(x) = x ± const` is a deterministic function of `x`, any such
/// grouping key is functionally redundant when `col` is already in `GROUP BY`
/// and can be reconstructed in a post-aggregate `ProjectionExec`.
fn match_dependent_integer_offset_key(
    composed: &Arc<dyn PhysicalExpr>,
    raw_schema: &SchemaRef,
) -> Option<usize> {
    let bin = (composed.as_ref() as &dyn Any).downcast_ref::<BinaryExpr>()?;
    let out_dt = composed.data_type(raw_schema).ok()?;
    if !is_integer_type(&out_dt) {
        return None;
    }
    match bin.op() {
        Operator::Plus => {
            if let Some(col_idx) = extract_integer_col_ref(bin.left(), raw_schema)
                && is_non_null_integer_literal(bin.right())
            {
                return Some(col_idx);
            }
            if is_non_null_integer_literal(bin.left())
                && let Some(col_idx) = extract_integer_col_ref(bin.right(), raw_schema)
            {
                return Some(col_idx);
            }
            None
        }
        Operator::Minus => {
            if let Some(col_idx) = extract_integer_col_ref(bin.left(), raw_schema)
                && is_non_null_integer_literal(bin.right())
            {
                return Some(col_idx);
            }
            None
        }
        _ => None,
    }
}

/// Rewrites `composed` (expressed over `raw_schema` and referencing only
/// `Column(base_scan_idx)`) so it references `base_kept_col` in the trimmed
/// post-aggregate output schema.
fn rewrite_dependent_offset_expr(
    composed: &Arc<dyn PhysicalExpr>,
    base_scan_idx: usize,
    base_kept_col: &Column,
) -> Option<Arc<dyn PhysicalExpr>> {
    let mut saw_other_col = false;
    let rewritten = Arc::clone(composed)
        .transform_down(|node| {
            if let Some(col) = (node.as_ref() as &dyn Any).downcast_ref::<Column>() {
                if col.index() == base_scan_idx {
                    return Ok(Transformed::yes(
                        Arc::new(base_kept_col.clone()) as Arc<dyn PhysicalExpr>
                    ));
                }
                saw_other_col = true;
            }
            Ok(Transformed::no(node))
        })
        .ok()?
        .data;
    (!saw_other_col).then_some(rewritten)
}

/// Returns `true` when casting from `src` to `dst` is a strictly non-narrowing
/// same-family string or binary cast (`src == dst` for string/binary types,
/// `Utf8 -> LargeUtf8 | Utf8View`, or `Binary -> LargeBinary | BinaryView`;
/// never fallible `Binary* -> Utf8*` or offset-narrowing `Large*`/`*View -> Utf8/Binary`).
#[inline]
const fn is_lossless_same_family_str_cast(src: &DataType, dst: &DataType) -> bool {
    matches!(
        (src, dst),
        (
            DataType::Utf8,
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View,
        ) | (DataType::LargeUtf8, DataType::LargeUtf8)
            | (DataType::Utf8View, DataType::Utf8View)
            | (
                DataType::Binary,
                DataType::Binary | DataType::LargeBinary | DataType::BinaryView,
            )
            | (DataType::LargeBinary, DataType::LargeBinary)
            | (DataType::BinaryView, DataType::BinaryView)
    )
}

/// Peels proven lossless UTF-8-to-UTF-8 or Binary-to-Binary [`CastExpr`]
/// wrappers (never peeling fallible `Binary* -> Utf8*` casts).
fn peel_same_family_str_cast<'a>(
    mut expr: &'a Arc<dyn PhysicalExpr>,
    raw_schema: &SchemaRef,
) -> &'a Arc<dyn PhysicalExpr> {
    while let Some(cast) = (expr.as_ref() as &dyn Any).downcast_ref::<CastExpr>() {
        if let Ok(src_dt) = cast.expr().data_type(raw_schema)
            && is_lossless_same_family_str_cast(&src_dt, cast.cast_type())
        {
            expr = cast.expr();
        } else {
            break;
        }
    }
    expr
}

/// Parsed `ELSE` constant literal for [`try_match_case_dict_key`].
enum CaseElseLiteral {
    /// Non-null constant string/binary bytes.
    Bytes(Vec<u8>),
    /// Explicit `ELSE NULL`.
    Null,
}

/// Extracts a constant string/binary literal or `NULL` literal from `expr`,
/// returning `None` if `expr` is not a supported literal.
fn extract_case_else_literal(
    expr: &Arc<dyn PhysicalExpr>,
    raw_schema: &SchemaRef,
) -> Option<CaseElseLiteral> {
    let inner = peel_same_family_str_cast(expr, raw_schema);
    let lit = (inner.as_ref() as &dyn Any).downcast_ref::<Literal>()?;
    match lit.value() {
        ScalarValue::Utf8(opt) | ScalarValue::LargeUtf8(opt) | ScalarValue::Utf8View(opt) => {
            Some(match opt {
                Some(s) => CaseElseLiteral::Bytes(s.as_bytes().to_vec()),
                None => CaseElseLiteral::Null,
            })
        }
        ScalarValue::Binary(opt) | ScalarValue::LargeBinary(opt) | ScalarValue::BinaryView(opt) => {
            Some(match opt {
                Some(b) => CaseElseLiteral::Bytes(b.clone()),
                None => CaseElseLiteral::Null,
            })
        }
        ScalarValue::Null => Some(CaseElseLiteral::Null),
        _ => None,
    }
}

/// Parses a boolean integer-predicate expression into a [`CaseIntPred`] whose
/// `proj_col` fields temporarily hold raw scan column indices.
fn parse_case_int_pred(
    expr: &Arc<dyn PhysicalExpr>,
    raw_schema: &SchemaRef,
) -> Option<CaseIntPred> {
    if let Some(not) = (expr.as_ref() as &dyn Any).downcast_ref::<NotExpr>() {
        let inner = parse_case_int_pred(not.arg(), raw_schema)?;
        return Some(CaseIntPred::Not(Box::new(inner)));
    }
    let bin = (expr.as_ref() as &dyn Any).downcast_ref::<BinaryExpr>()?;
    match bin.op() {
        Operator::And => {
            let lhs = parse_case_int_pred(bin.left(), raw_schema)?;
            let rhs = parse_case_int_pred(bin.right(), raw_schema)?;
            Some(CaseIntPred::And(Box::new(lhs), Box::new(rhs)))
        }
        Operator::Or => {
            let lhs = parse_case_int_pred(bin.left(), raw_schema)?;
            let rhs = parse_case_int_pred(bin.right(), raw_schema)?;
            Some(CaseIntPred::Or(Box::new(lhs), Box::new(rhs)))
        }
        Operator::Eq
        | Operator::NotEq
        | Operator::Lt
        | Operator::LtEq
        | Operator::Gt
        | Operator::GtEq => {
            let op = match bin.op() {
                Operator::Eq => IntCmpOp::Eq,
                Operator::NotEq => IntCmpOp::NotEq,
                Operator::Lt => IntCmpOp::Lt,
                Operator::LtEq => IntCmpOp::LtEq,
                Operator::Gt => IntCmpOp::Gt,
                Operator::GtEq => IntCmpOp::GtEq,
                _ => unreachable!(),
            };
            parse_int_col_cmp(bin.left(), bin.right(), op, raw_schema)
                .or_else(|| parse_int_col_cmp(bin.right(), bin.left(), op.flip(), raw_schema))
        }
        _ => None,
    }
}

/// Parses `<int_col> <op> <int_literal>` into a signed or unsigned comparison.
fn parse_int_col_cmp(
    col_expr: &Arc<dyn PhysicalExpr>,
    lit_expr: &Arc<dyn PhysicalExpr>,
    op: IntCmpOp,
    raw_schema: &SchemaRef,
) -> Option<CaseIntPred> {
    let scan_idx = extract_integer_col_ref(col_expr, raw_schema)?;
    let lit = (lit_expr.as_ref() as &dyn Any).downcast_ref::<Literal>()?;
    let col_dt = raw_schema.fields().get(scan_idx)?.data_type();
    if matches!(col_dt, DataType::UInt64) {
        let rhs = match lit.value() {
            ScalarValue::UInt64(Some(v)) => *v,
            ScalarValue::UInt32(Some(v)) => u64::from(*v),
            ScalarValue::UInt16(Some(v)) => u64::from(*v),
            ScalarValue::UInt8(Some(v)) => u64::from(*v),
            ScalarValue::Int64(Some(v)) if *v >= 0 => v.cast_unsigned(),
            ScalarValue::Int32(Some(v)) if *v >= 0 => u64::from(v.cast_unsigned()),
            ScalarValue::Int16(Some(v)) if *v >= 0 => u64::from(v.cast_unsigned()),
            ScalarValue::Int8(Some(v)) if *v >= 0 => u64::from(v.cast_unsigned()),
            _ => return None,
        };
        return Some(CaseIntPred::ColCmpU64 {
            proj_col: scan_idx,
            op,
            rhs,
        });
    }
    let rhs = scalar_as_exact_i64(lit.value())?;
    Some(CaseIntPred::ColCmpI64 {
        proj_col: scan_idx,
        op,
        rhs,
    })
}

/// Remaps raw scan column indices inside `pred` into `builder.needed_scan_cols`.
fn intern_case_pred_cols(pred: &mut CaseIntPred, builder: &mut ColBuilder) {
    match pred {
        CaseIntPred::ColCmpI64 { proj_col, .. } | CaseIntPred::ColCmpU64 { proj_col, .. } => {
            *proj_col = intern_col(&mut builder.needed_scan_cols, *proj_col);
        }
        CaseIntPred::And(a, b) | CaseIntPred::Or(a, b) => {
            intern_case_pred_cols(a, builder);
            intern_case_pred_cols(b, builder);
        }
        CaseIntPred::Not(inner) => intern_case_pred_cols(inner, builder),
    }
}

/// Matches an eligible searched `CASE WHEN <int_pred> THEN <str_col> ELSE <const> END`
/// key expression for native [`super::german_str::DictHandle`] selection without
/// string payload materialization.
fn try_match_case_dict_key(
    composed: &Arc<dyn PhysicalExpr>,
    raw_schema: &SchemaRef,
    builder: &mut ColBuilder,
    out_name: Option<&str>,
) -> Option<(ColRef, FieldRef, CaseDictSelect)> {
    let case_expr = (composed.as_ref() as &dyn Any).downcast_ref::<CaseExpr>()?;
    if case_expr.expr().is_some() || case_expr.when_then_expr().len() != 1 {
        return None;
    }
    let (when_expr, then_expr) = &case_expr.when_then_expr()[0];
    let then_inner = peel_same_family_str_cast(then_expr, raw_schema);
    let then_col = (then_inner.as_ref() as &dyn Any).downcast_ref::<Column>()?;
    let then_scan_idx = then_col.index();
    let then_dt = raw_schema.fields().get(then_scan_idx)?.data_type();
    if !is_str_or_bin_type(then_dt) {
        return None;
    }
    let else_bytes = match case_expr.else_expr() {
        None => None,
        Some(e) => match extract_case_else_literal(e, raw_schema)? {
            CaseElseLiteral::Bytes(b) => Some(b),
            CaseElseLiteral::Null => None,
        },
    };
    let mut pred = parse_case_int_pred(when_expr, raw_schema)?;
    let mut out_field = composed.return_field(raw_schema).ok()?.as_ref().clone();
    if !is_str_or_bin_type(out_field.data_type()) {
        return None;
    }
    if let Some(n) = out_name
        && !n.is_empty()
    {
        out_field = out_field.with_name(n);
    }
    // Commit scan column interning only after the full CASE shape is verified.
    intern_case_pred_cols(&mut pred, builder);
    let then_proj_col = intern_col(&mut builder.needed_scan_cols, then_scan_idx);
    Some((
        ColRef::Scan(then_proj_col),
        Arc::new(out_field),
        CaseDictSelect { pred, else_bytes },
    ))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use arrow::array::{Int32Array, RecordBatch};
    use arrow::compute::concat_batches;
    use arrow::datatypes::Field;
    use datafusion::physical_plan::{collect, displayable};

    /// Finds the first [`VortexAggregateExec`] anywhere in `plan`.
    pub(in crate::vortex_engine) fn find_vortex_agg(
        plan: &Arc<dyn ExecutionPlan>,
    ) -> Option<&VortexAggregateExec> {
        if let Some(agg) = plan.downcast_ref::<VortexAggregateExec>() {
            return Some(agg);
        }
        for child in plan.children() {
            if let Some(agg) = find_vortex_agg(child) {
                return Some(agg);
            }
        }
        None
    }

    /// Exercises the production rewrite and final aggregation over multiple files.
    /// Both locked key choices have the same complete sum.
    #[tokio::test]
    async fn byte_governed_morsel_limit_and_dict_eval_contract_unordered_limit_sum() {
        let batch = RecordBatch::try_from_iter([
            (
                "k",
                Arc::new(Int32Array::from(vec![1, 2])) as arrow::array::ArrayRef,
            ),
            (
                "v",
                Arc::new(Int32Array::from(vec![3, 3])) as arrow::array::ArrayRef,
            ),
        ])
        .expect("batch");
        let ctx = super::super::tests::setup_vortex_table(&[batch.clone(), batch], 2, None).await;
        let plan = ctx
            .sql("SELECT k, SUM(v) FROM t GROUP BY k LIMIT 1")
            .await
            .expect("sort-free aggregate")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = crate::fused::fuse_vortex_plans(plan);
        let agg = find_vortex_agg(&fused).expect("Vortex aggregate");
        assert_eq!(
            agg.spec.unordered_limit,
            Some(1),
            "{}",
            displayable(fused.as_ref()).indent(true)
        );
        let rows = collect(fused, ctx.task_ctx()).await.expect("execute");
        let result = concat_batches(&rows[0].schema(), &rows).expect("concatenate");
        assert_eq!(result.num_rows(), 1);
        assert_eq!(
            result
                .column(1)
                .as_any()
                .downcast_ref::<arrow::array::Int64Array>()
                .expect("sum")
                .value(0),
            6
        );
        assert!(ctx.runtime_env().memory_pool.reserved() > 0);
        drop(result);
        drop(rows);
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
    }

    /// A stalled pilot must still apply LIMIT after ordinary grouping. HAVING
    /// must see complete groups before any keys can be discarded.
    #[tokio::test]
    async fn unordered_limit_preserves_fallback_bound_and_having() {
        let batches = [1, 1, 2, 3].map(|key| {
            RecordBatch::try_from_iter([
                (
                    "k",
                    Arc::new(Int32Array::from(vec![key])) as arrow::array::ArrayRef,
                ),
                (
                    "v",
                    Arc::new(Int32Array::from(vec![3])) as arrow::array::ArrayRef,
                ),
            ])
            .expect("batch")
        });
        let ctx = super::super::tests::setup_vortex_table(&batches, 1, None).await;
        for (clause, limit, expected_rows) in [("", Some(2), 2), ("HAVING SUM(v) > 3", None, 1)] {
            let plan = ctx
                .sql(&format!(
                    "SELECT k, SUM(v) FROM t GROUP BY k {clause} LIMIT 2"
                ))
                .await
                .expect("SQL")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = crate::fused::fuse_vortex_plans(plan);
            let agg = find_vortex_agg(&fused).expect("aggregate");
            assert_eq!(
                agg.spec.unordered_limit,
                limit,
                "{}",
                displayable(fused.as_ref()).indent(true)
            );
            let rows = collect(fused, ctx.task_ctx()).await.expect("execute");
            let result = concat_batches(&rows[0].schema(), &rows).expect("concatenate");
            assert_eq!(result.num_rows(), expected_rows);
            let keys = result
                .column(0)
                .as_any()
                .downcast_ref::<Int32Array>()
                .expect("keys");
            let sums = result
                .column(1)
                .as_any()
                .downcast_ref::<arrow::array::Int64Array>()
                .expect("sum");
            for row in 0..expected_rows {
                assert_eq!(sums.value(row), if keys.value(row) == 1 { 6 } else { 3 });
                if limit.is_none() {
                    assert_eq!(keys.value(row), 1);
                }
            }
            drop(result);
            drop(rows);
            assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
        }
    }

    /// Proves Q35 redundant dependent integer-offset key trimming:
    /// Verifies that `sql` fuses into a 2-column trimmed `VortexAggregateExec`
    /// and matches DataFusion baseline bit-for-bit (or returns an error on both).
    ///
    /// # Panics
    ///
    /// Panics if planning fails, key trimming does not occur, or results diverge.
    async fn assert_trimmed_offset_sql_parity(
        ctx: &datafusion::prelude::SessionContext,
        sql: &str,
        require_projection: bool,
        allow_matching_error: bool,
    ) {
        let baseline = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(
            ctx.sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan"),
        );
        let plan_str = format!("{}", displayable(fused.as_ref()).indent(true));
        let vortex_agg = find_vortex_agg(&fused).expect("offset query must fuse");
        assert_eq!(
            vortex_agg.schema().fields().len(),
            2,
            "trimmed VortexAggregateExec must emit only [client_ip, COUNT(*)], plan:\n{plan_str}"
        );
        if require_projection {
            assert!(
                plan_str.contains("ProjectionExec"),
                "trimmed dependent keys must be reconstructed via ProjectionExec:\n{plan_str}"
            );
        }
        let out_schema = baseline.schema();
        assert_eq!(fused.schema().fields().len(), out_schema.fields().len());
        for (got, exp) in fused.schema().fields().iter().zip(out_schema.fields()) {
            assert_eq!(got.data_type(), exp.data_type());
        }
        let base_res = collect(Arc::clone(&baseline), ctx.task_ctx()).await;
        let fused_res = collect(Arc::clone(&fused), ctx.task_ctx()).await;
        match (base_res, fused_res) {
            (Ok(base_b), Ok(fused_b)) => {
                let base_cat = concat_batches(&out_schema, &base_b).expect("base concat");
                let fused_cat = concat_batches(&fused.schema(), &fused_b).expect("fused concat");
                assert_eq!(
                    fused_cat.columns(),
                    base_cat.columns(),
                    "fused output must match DataFusion baseline bit-for-bit for: {sql}"
                );
            }
            (Err(_), Err(_)) if allow_matching_error => {}
            (base_r, fused_r) => {
                panic!("outcome diverged for `{sql}`: baseline={base_r:?}, fused={fused_r:?}")
            }
        }
    }

    /// `GROUP BY ClientIP, ClientIP - 1, ClientIP - 2, ClientIP - 3` trims the
    /// physical [`VortexAggregateExec`] down to a 1-key group on `ClientIP`
    /// (`KeyLayout::FixedU32` with zero `computed_cols`), reconstructs the
    /// offset columns in a post-aggregate `ProjectionExec`, and matches
    /// DataFusion baseline bit-for-bit across `NULL`s, boundary integers
    /// (`i32::MIN`, `i32::MAX`), commutative `const + col`, and same-width
    /// overflow errors.
    #[tokio::test]
    async fn q35_redundant_integer_offset_keys_trim_to_single_key_and_match_baseline() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "client_ip",
            DataType::Int32,
            true,
        )]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int32Array::from(vec![
                Some(10),
                Some(10),
                Some(10),
                Some(i32::MIN),
                Some(i32::MIN),
                Some(i32::MAX),
                None,
                None,
                Some(0),
                Some(-5),
            ]))],
        )
        .expect("batch");
        let ctx = super::super::tests::setup_vortex_table(&[batch], 2, None).await;

        assert_trimmed_offset_sql_parity(
            &ctx,
            "SELECT client_ip, client_ip - 1, client_ip - 2, client_ip - 3, COUNT(*) AS c \
             FROM t \
             GROUP BY client_ip, client_ip - 1, client_ip - 2, client_ip - 3 \
             ORDER BY c DESC, client_ip ASC \
             LIMIT 10",
            true,
            false,
        )
        .await;
        assert_trimmed_offset_sql_parity(
            &ctx,
            "SELECT client_ip, client_ip + 5, 7 + client_ip, COUNT(*) AS c \
             FROM t \
             GROUP BY client_ip, client_ip + 5, 7 + client_ip \
             ORDER BY c DESC, client_ip ASC",
            false,
            false,
        )
        .await;
        assert_trimmed_offset_sql_parity(
            &ctx,
            "SELECT client_ip, client_ip - CAST(1 AS INT), COUNT(*) AS c \
             FROM t \
             GROUP BY client_ip, client_ip - CAST(1 AS INT) \
             ORDER BY client_ip ASC",
            false,
            true,
        )
        .await;
    }

    /// Casts schema column `name` at `index` to `to`.
    fn str_cast(name: &str, index: usize, to: DataType) -> Arc<dyn PhysicalExpr> {
        Arc::new(CastExpr::new(Arc::new(Column::new(name, index)), to, None))
    }

    /// Builds `CASE WHEN pred THEN then ELSE else_ END`.
    ///
    /// # Panics
    ///
    /// Panics if DataFusion rejects the CASE expression.
    fn case_then_else(
        pred: &Arc<dyn PhysicalExpr>,
        then: Arc<dyn PhysicalExpr>,
        else_: Arc<dyn PhysicalExpr>,
    ) -> Arc<dyn PhysicalExpr> {
        Arc::new(
            CaseExpr::try_new(None, vec![(Arc::clone(pred), then)], Some(else_))
                .expect("case expr"),
        )
    }

    /// Verifies that `peel_same_family_str_cast` and `try_match_case_dict_key`
    /// never peel fallible `Binary* -> Utf8*` casts or offset-narrowing casts
    /// (`LargeUtf8 -> Utf8`), while still peeling strictly non-narrowing
    /// `Utf8 -> Utf8View` casts.
    #[test]
    fn case_dict_key_rejects_fallible_binary_to_utf8_cast() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("flag", DataType::Int32, true),
            Field::new("bin_col", DataType::Binary, true),
            Field::new("utf8_col", DataType::Utf8, true),
            Field::new("large_utf8_col", DataType::LargeUtf8, true),
        ]));
        let pred: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
            Arc::new(Column::new("flag", 0)),
            Operator::Eq,
            Arc::new(Literal::new(ScalarValue::Int32(Some(0)))),
        ));
        let else_empty: Arc<dyn PhysicalExpr> =
            Arc::new(Literal::new(ScalarValue::Utf8View(Some(String::new()))));

        // Fallible Binary -> Utf8View cast MUST NOT be peeled or matched.
        let bin_cast = str_cast("bin_col", 1, DataType::Utf8View);
        let peeled_bin = peel_same_family_str_cast(&bin_cast, &schema);
        assert!(
            Arc::ptr_eq(peeled_bin, &bin_cast),
            "Binary -> Utf8View cast must not be peeled"
        );
        let case_bin = case_then_else(&pred, bin_cast, Arc::clone(&else_empty));
        let mut builder = ColBuilder::new();
        assert!(
            try_match_case_dict_key(&case_bin, &schema, &mut builder, Some("s")).is_none(),
            "CASE with Binary -> Utf8View cast must decline native DictHandle interception"
        );

        // Offset-narrowing LargeUtf8 -> Utf8 cast MUST NOT be peeled or matched.
        let narrowing_cast = str_cast("large_utf8_col", 3, DataType::Utf8);
        let peeled_narrow = peel_same_family_str_cast(&narrowing_cast, &schema);
        assert!(
            Arc::ptr_eq(peeled_narrow, &narrowing_cast),
            "LargeUtf8 -> Utf8 narrowing cast must not be peeled"
        );
        let else_utf8: Arc<dyn PhysicalExpr> =
            Arc::new(Literal::new(ScalarValue::Utf8(Some(String::new()))));
        let case_narrow = case_then_else(&pred, narrowing_cast, else_utf8);
        assert!(
            try_match_case_dict_key(&case_narrow, &schema, &mut builder, Some("s")).is_none(),
            "CASE with LargeUtf8 -> Utf8 cast must decline native DictHandle interception"
        );
        assert!(
            builder.needed_scan_cols.is_empty(),
            "declined matches must not intern scan columns"
        );

        // Lossless non-narrowing Utf8 -> Utf8View cast MUST be peeled and matched.
        let case_utf8 = case_then_else(
            &pred,
            str_cast("utf8_col", 2, DataType::Utf8View),
            else_empty,
        );
        assert!(
            try_match_case_dict_key(&case_utf8, &schema, &mut builder, Some("s")).is_some(),
            "CASE with lossless Utf8 -> Utf8View cast must match"
        );
    }

    /// Rows per Q39 group `g`. Groups below 1,000 rank strictly above the
    /// ten-group `OFFSET 1000` window `1000..1010`, which ranks strictly above
    /// the rest, so the window holds exactly those groups whatever ties break.
    fn q39_count(g: u32) -> u32 {
        match g {
            0..1_000 => g % 40 + 3,
            1_000..1_010 => 2,
            _ => 1,
        }
    }

    /// Expected `src` of group `g`: a NULL `search_engine_id` (every fourth
    /// group) or a nonzero one selects `''`; otherwise the referer, NULL on
    /// every third group.
    fn q39_src(g: u32) -> Option<String> {
        if g % 4 == 2 {
            (!g.is_multiple_of(3)).then(|| format!("https://r.example/{}", g % 5))
        } else {
            Some(String::new())
        }
    }

    /// Builds Q39-shaped rows: 1,500 groups keyed by a unique URL, group `g`
    /// repeated [`q39_count`] times, with NULL CASE conditions and NULL referers.
    ///
    /// # Panics
    ///
    /// Panics if a small id overflows `i16` or the batch is malformed.
    fn q39_offset_batch() -> RecordBatch {
        use arrow::array::{ArrayRef, Int16Array, StringArray};

        let rows: Vec<u32> = (0..1_500u32)
            .flat_map(|g| std::iter::repeat_n(g, q39_count(g) as usize))
            .collect();
        let small = |f: fn(u32) -> Option<u32>| -> ArrayRef {
            Arc::new(Int16Array::from_iter(
                rows.iter()
                    .map(|&g| f(g).map(|v| i16::try_from(v).expect("small"))),
            ))
        };
        RecordBatch::try_from_iter([
            ("trafic_source_id", small(|g| Some(g % 3))),
            (
                "search_engine_id",
                small(|g| (!g.is_multiple_of(4)).then_some(g % 2)),
            ),
            ("adv_engine_id", small(|_| Some(0))),
            (
                "referer",
                Arc::new(StringArray::from_iter(rows.iter().map(|g| {
                    (!g.is_multiple_of(3)).then(|| format!("https://r.example/{}", g % 5))
                }))),
            ),
            (
                "url",
                Arc::new(StringArray::from_iter_values(
                    rows.iter().map(|g| format!("https://u.example/{g}")),
                )),
            ),
        ])
        .expect("batch")
    }

    /// `LIMIT 10 OFFSET 1000` reaches the composite aggregate through the
    /// projection and sort as one `fetch + skip = 1010` selector, while the
    /// global limit above still skips exactly once. The window is exactly
    /// groups `1000..1010`, and every row matches its group's truth across a
    /// NULL CASE condition, a nonzero condition, a NULL referer, and a
    /// nonempty referer.
    ///
    /// # Panics
    ///
    /// Panics if planning, limit propagation, execution, or row truth diverges.
    #[tokio::test]
    async fn q39_limit_offset_pushes_fetch_plus_skip_and_skips_once() {
        use arrow::array::{Array as _, AsArray as _};
        use arrow::datatypes::Int64Type;

        let ctx = super::super::tests::setup_vortex_table(&[q39_offset_batch()], 4, None).await;
        let sql = "SELECT trafic_source_id, search_engine_id, adv_engine_id, \
                   CASE WHEN (search_engine_id = 0 AND adv_engine_id = 0) THEN referer ELSE '' END AS src, \
                   url AS dst, COUNT(*) AS page_views FROM t \
                   GROUP BY trafic_source_id, search_engine_id, adv_engine_id, src, dst \
                   ORDER BY page_views DESC LIMIT 10 OFFSET 1000";
        let plan = || async {
            ctx.sql(sql)
                .await
                .expect("SQL")
                .create_physical_plan()
                .await
        };
        let baseline = plan().await.expect("baseline plan");
        let fused = crate::fused::fuse_vortex_plans(plan().await.expect("plan"));
        let explain = displayable(fused.as_ref()).indent(true).to_string();
        let agg = find_vortex_agg(&fused).expect("aggregate");
        assert_eq!(
            agg.spec.top_k.as_ref().map(|t| t.limit),
            Some(1_010),
            "{explain}"
        );
        assert!(explain.contains("CompositeDict"), "{explain}");
        assert!(explain.contains("skip=1000, fetch=10"), "{explain}");
        let base = collect(baseline, ctx.task_ctx()).await.expect("baseline");
        let rows = collect(fused, ctx.task_ctx()).await.expect("fused");
        let result = concat_batches(&rows[0].schema(), &rows).expect("concatenate");
        let expected = concat_batches(&base[0].schema(), &base).expect("concatenate");
        assert_eq!(result.num_rows(), 10);
        let text = |i| arrow::compute::cast(result.column(i), &DataType::Utf8).expect("cast");
        let (src, dst) = (text(3), text(4));
        let (src, dst) = (src.as_string::<i32>(), dst.as_string::<i32>());
        let counts = result.column(5).as_primitive::<Int64Type>();
        let mut window = Vec::new();
        for row in 0..10 {
            let id = dst.value(row).rsplit('/').next().expect("id");
            let g: u32 = id.parse().expect("id");
            let actual = src.is_valid(row).then(|| src.value(row).to_owned());
            assert_eq!(actual, q39_src(g), "group {g}");
            assert_eq!(counts.value(row), i64::from(q39_count(g)), "group {g}");
            window.push((g, actual));
        }
        window.sort_unstable();
        assert!(window.iter().map(|w| w.0).eq(1_000..1_010), "{window:?}");
        for src in [None, Some(""), Some("https://r.example/1")] {
            let present = window.iter().any(|w| w.1.as_deref() == src);
            assert!(present, "{src:?} missing from {window:?}");
        }
        assert_eq!(counts, expected.column(5).as_primitive::<Int64Type>());
        drop((result, expected, rows, base));
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
    }
}
