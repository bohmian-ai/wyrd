//! Authenticated [`OracleTableProvider`], scan memoization, range-cache
//! admission heuristics, and projection closure rewriting.

use super::*;

/// Complete immutable inputs for constructing one authenticated table provider.
pub(crate) struct OracleTableInputs {
    /// Pinned Iceberg table for the sealed cut.
    pub(crate) table: iceberg::table::Table,
    /// Cached immutable snapshot file list and column bounds from
    /// `BifrostCatalog::materialize_cut`, when available.
    pub(crate) cached_snapshot: Option<Arc<crate::catalog::CachedPinnedSnapshot>>,
    /// The warehouse store every published footer and hot object is read through.
    pub(crate) objects: Arc<BifrostIcebergStorage>,
    /// Leader-local hot files absent from the pinned Iceberg snapshot.
    pub(crate) hot_files: Vec<HotFileSource>,
    /// Authenticated request context whose tenant every scanned footer must name.
    pub(crate) context: AuthorizedQueryContext,
    /// Canonical table name used in security diagnostics.
    pub(crate) table_name: String,
    /// Scribe live routes discovered for this table before planning.
    pub(crate) live: Option<super::super::live::LiveTableRoutes>,
}

/// Complete physical provider for one authenticated table visibility cut.
pub(crate) struct OracleTableProvider {
    /// Pinned Iceberg provider built from immutable table metadata.
    iceberg: IcebergStaticTableProvider,
    /// Cached immutable snapshot file list and bounds, allowing synchronous
    /// file pruning without invoking async `iceberg::scan::TableScan::plan_files`.
    cached_snapshot: Option<Arc<crate::catalog::CachedPinnedSnapshot>>,
    /// Pinned hot files absent from the selected Iceberg manifest.
    hot_files: Vec<HotFileSource>,
    /// The warehouse store every published footer and hot object is read through.
    objects: Arc<BifrostIcebergStorage>,
    /// Full physical schema, which is also the caller-visible schema.
    physical_schema: SchemaRef,
    /// The table's time axis, read from its own partition spec: the column
    /// whose bounds prune files and live routes and that a zero-column scan
    /// reads for row counts.
    time_axis: TimeAxis,
    /// Authenticated request context whose tenant every scanned footer must name.
    context: AuthorizedQueryContext,
    /// Canonical table name included in scrubbed security diagnostics.
    table: String,
    /// Scribe live routes discovered for this table.
    ///
    /// Discovery runs after the logical plan, so it can list with the query's
    /// own scope; the routes are set once, before the physical plan reads
    /// them in [`TableProvider::scan`].
    live: std::sync::OnceLock<super::super::live::LiveTableRoutes>,
    /// Multi-file HLL-10 (`wyrd.ndv.v1`) demand derived from the optimized
    /// logical plan before physical planning. Defaults to
    /// [`OwnedHllUnionDemand::AllProjected`] when unset (e.g. direct unit
    /// callers).
    hll_demand: std::sync::OnceLock<OwnedHllUnionDemand>,
    /// The files planned per distinct pushed-filter set for this query,
    /// capped at [`MAX_SCAN_MEMO_ENTRIES`].
    ///
    /// Sizing plans each scan's files before the physical plan does; a query
    /// that scans the same table multiple times with different filters (such as
    /// verification joins over `execution_events`) retains up to
    /// [`MAX_SCAN_MEMO_ENTRIES`] filter sets instead of thrashing a single
    /// slot, evicting the oldest entry when full and recomputing cleanly on a
    /// miss.
    pub(super) planned: std::sync::Mutex<Vec<(Vec<Expr>, Arc<PlannedFiles>)>>,
    /// Single-pass per-file pruning results produced by [`Self::scan_size`]
    /// and consumed by [`Self::persisted_input`], keyed by the pushed filters
    /// and capped at [`MAX_SCAN_MEMO_ENTRIES`].
    ///
    /// Only populated when `scope.filters` introduces no extra above-scan
    /// predicates beyond `pushed`, so a scope-narrowed scan never pollutes
    /// another scan sharing the same pushed filters.
    pub(super) pruned: std::sync::Mutex<Vec<(Vec<Expr>, PrePrunedPlan)>>,
    /// Set to `true` by [`Self::scan_size`] whenever any candidate file fell
    /// back because its footer or filter metadata segment was not yet cached.
    ///
    /// Used by the physical-plan cache to skip admitting cold, un-prepruned
    /// plans so the subsequent warm query can pre-prune from cached footers
    /// and cache the optimal plan instead.
    cold_sizing: AtomicBool,
}

/// Owned multi-file HLL-10 union demand derived from the query's optimized
/// [`datafusion::logical_expr::LogicalPlan`] before physical planning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::oracle) enum OwnedHllUnionDemand {
    /// Extrema-only / filter-sort / ungrouped scalar plan: zero HLL lookups.
    None,
    /// Only the named cardinality-key columns need HLL unions.
    Columns(Vec<String>),
    /// No logical plan was bound, so any projected field may be a key.
    AllProjected,
}

impl OwnedHllUnionDemand {
    /// Derives the multi-file HLL-10 demand `logical` places on the table scans
    /// `is_scan` accepts.
    ///
    /// Only the columns whose distinct count bounds a cardinality are demanded:
    /// `GROUP BY` and `DISTINCT` keys, `DISTINCT` aggregate arguments, equi-join
    /// keys, window `PARTITION BY` keys, and hash-repartition keys. Each key is
    /// traced through aliases and projections to the scan producing it, so a
    /// payload column is never demanded, even one that shares a key's name in
    /// another table.
    pub(in crate::oracle) fn from_logical_plan(
        logical: &datafusion::logical_expr::LogicalPlan,
        is_scan: impl Fn(&datafusion::logical_expr::TableScan) -> bool,
    ) -> Self {
        use datafusion::common::tree_node::TreeNodeRecursion;
        use datafusion::logical_expr::{Distinct, LogicalPlan, Partitioning};

        let mut names: Vec<String> = Vec::new();
        let mut demand = |input: &LogicalPlan, key: &Expr| {
            for column in key.column_refs() {
                trace_to_scan(input, column, &mut |scan, name| {
                    if is_scan(scan) && !names.iter().any(|known| known == name) {
                        names.push(name.to_owned());
                    }
                });
            }
        };
        let _ = logical.apply_with_subqueries(|node| {
            match node {
                LogicalPlan::Aggregate(aggregate) => {
                    for key in aggregate
                        .group_expr
                        .iter()
                        .chain(aggregate.aggr_expr.iter().flat_map(distinct_arguments))
                    {
                        demand(&aggregate.input, key);
                    }
                }
                LogicalPlan::Distinct(Distinct::All(input)) => {
                    for column in input.schema().columns() {
                        demand(input, &Expr::Column(column));
                    }
                }
                LogicalPlan::Distinct(Distinct::On(distinct)) => {
                    for key in &distinct.on_expr {
                        demand(&distinct.input, key);
                    }
                }
                LogicalPlan::Join(join) => {
                    for (left, right) in &join.on {
                        demand(&join.left, left);
                        demand(&join.right, right);
                    }
                }
                LogicalPlan::Window(window) => {
                    for expr in &window.window_expr {
                        let mut expr = expr;
                        while let Expr::Alias(alias) = expr {
                            expr = &alias.expr;
                        }
                        if let Expr::WindowFunction(function) = expr {
                            for key in &function.params.partition_by {
                                demand(&window.input, key);
                            }
                        }
                    }
                }
                LogicalPlan::Repartition(repartition) => {
                    if let Partitioning::Hash(keys, _) | Partitioning::DistributeBy(keys) =
                        &repartition.partitioning_scheme
                    {
                        for key in keys {
                            demand(&repartition.input, key);
                        }
                    }
                }
                _ => {}
            }
            Ok(TreeNodeRecursion::Continue)
        });
        if names.is_empty() {
            Self::None
        } else {
            Self::Columns(names)
        }
    }
}

/// Arguments of every `DISTINCT` aggregate function inside `expr`.
fn distinct_arguments(expr: &Expr) -> Vec<&Expr> {
    use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};
    let mut arguments = Vec::new();
    let _ = expr.apply(|node| {
        if let Expr::AggregateFunction(aggregate) = node
            && aggregate.params.distinct
        {
            arguments.extend(&aggregate.params.args);
        }
        Ok(TreeNodeRecursion::Continue)
    });
    arguments
}

/// Reports to `found` every table scan and scanned field that `column` of
/// `plan`'s output is computed from.
///
/// Values an aggregate or window function computes have no scanned field whose
/// distinct count describes them, so the trace ends there.
fn trace_to_scan(
    plan: &datafusion::logical_expr::LogicalPlan,
    column: &datafusion::common::Column,
    found: &mut dyn FnMut(&datafusion::logical_expr::TableScan, &str),
) {
    use datafusion::logical_expr::LogicalPlan;
    use datafusion::logical_expr::utils::grouping_set_to_exprlist;

    let Some(index) = plan.schema().maybe_index_of_column(column) else {
        return;
    };
    let mut trace_expr = |input: &LogicalPlan, expr: Option<&Expr>| {
        for column in expr.into_iter().flat_map(Expr::column_refs) {
            trace_to_scan(input, column, found);
        }
    };
    match plan {
        LogicalPlan::TableScan(scan) => {
            found(scan, scan.projected_schema.field(index).name());
        }
        LogicalPlan::Projection(projection) => {
            trace_expr(&projection.input, projection.expr.get(index));
        }
        LogicalPlan::Aggregate(aggregate) => {
            if let Ok(keys) = grouping_set_to_exprlist(&aggregate.group_expr) {
                trace_expr(&aggregate.input, keys.get(index).copied());
            }
        }
        // These rename their inputs' fields but keep their positions.
        LogicalPlan::SubqueryAlias(_) | LogicalPlan::Union(_) => {
            for input in plan.inputs() {
                let column =
                    datafusion::common::Column::from(input.schema().qualified_field(index));
                trace_to_scan(input, &column, found);
            }
        }
        // Every other node passes its inputs' fields through by name.
        _ => {
            for input in plan.inputs() {
                trace_to_scan(input, column, found);
            }
        }
    }
}

/// Maximum number of distinct filter-set entries retained in each per-query
/// scan memo (`planned` and `pruned`) on [`OracleTableProvider`].
///
/// Bounding the memo keeps retained file descriptors and footer `Arc`
/// references bounded even for queries with many distinct scans; evicted
/// entries recompute cleanly on a miss.
pub(super) const MAX_SCAN_MEMO_ENTRIES: usize = 8;

/// Inserts or updates `(key, value)` in a bounded per-query memo, evicting the
/// oldest entry when inserting a new key would exceed [`MAX_SCAN_MEMO_ENTRIES`].
pub(super) fn insert_bounded_memo<K: PartialEq, V>(memo: &mut Vec<(K, V)>, key: K, value: V) {
    if let Some((_, existing)) = memo.iter_mut().find(|(k, _)| *k == key) {
        *existing = value;
        return;
    }
    if memo.len() >= MAX_SCAN_MEMO_ENTRIES {
        memo.remove(0);
    }
    memo.push((key, value));
}

/// Computes the per-partition Vortex `scan_concurrency` for `files` under
/// `effective_partitions` DataFusion partitions and `repartition_file_min_size`.
///
/// [`hot_file_scan`] runs `FileScanConfig::repartitioned`, which splits files
/// by byte range across all `effective_partitions` whenever the total file
/// bytes meet `repartition_file_min_size`. Setting `scan_concurrency > 1` on
/// top of full DataFusion partitioning over-subscribes CPU cores (for example,
/// 16 partitions × 2 pipelines = 32 pipelines on 16 vCPUs). Intra-file
/// concurrency is therefore enabled only when DataFusion will genuinely execute
/// fewer partitions than `effective_partitions`.
#[must_use]
pub(in crate::oracle) fn vortex_scan_concurrency(
    files: &[HotFileSource],
    effective_partitions: usize,
    repartition_file_min_size: usize,
) -> usize {
    if files.is_empty() || effective_partitions <= 1 {
        return 1;
    }
    let total_bytes = files
        .iter()
        .map(|file| u64::try_from(file.size_bytes).unwrap_or(0))
        .fold(0_u64, u64::saturating_add);
    let min_split_bytes = u64::try_from(repartition_file_min_size).unwrap_or(u64::MAX);
    let planned_partitions = if total_bytes >= min_split_bytes {
        effective_partitions
    } else {
        files.len().min(effective_partitions).max(1)
    };
    if planned_partitions >= effective_partitions {
        1
    } else {
        (effective_partitions / planned_partitions).clamp(1, 4)
    }
}

/// Returns whether a scan whose projected compressed segment bytes total
/// `compressed_scan_bytes` should admit newly read segments into a
/// `RangeCache` with ceiling `cache_limit_bytes`.
///
/// When a scan carries pushed filter predicates whose referenced filter
/// columns total `Some(filter_column_compressed_bytes)`, admission also
/// succeeds when `filter_column_compressed_bytes <= cache_limit_bytes`, even
/// if the full projected column set exceeds `cache_limit_bytes`. Unfiltered
/// scans pass `None` and continue to require
/// `compressed_scan_bytes <= cache_limit_bytes`.
#[must_use]
pub(super) const fn should_admit_range_cache_writes(
    compressed_scan_bytes: u64,
    filter_column_compressed_bytes: Option<u64>,
    cache_limit_bytes: u64,
) -> bool {
    if compressed_scan_bytes <= cache_limit_bytes {
        return true;
    }
    match filter_column_compressed_bytes {
        Some(filter_bytes) => filter_bytes <= cache_limit_bytes,
        None => false,
    }
}

/// Computes projected compressed segment bytes across `files` using each
/// file's cached [`crate::vortex::evidence::VortexFileSizingSummary`] when
/// available, falling back to full on-disk `size_bytes` when a file's footer
/// summary is unavailable or field-ID resolution is uncertain.
///
/// When `required_schema` carries Iceberg `PARQUET:field_id` metadata on every
/// field, projected field IDs are collected once into a borrowed membership
/// set and resolved against each cached file's sealed `storage_schema` so
/// renamed columns still map to their original footer summary names. When
/// `required_schema` carries no field IDs, column names are matched directly
/// via `Schema::fields().find(...)` without allocating errors. Partial field-ID
/// coverage or unmapped summary columns conservatively fall back to full
/// on-disk `size_bytes`.
///
/// Used by [`OracleTableProvider::persisted_input`] on `PrePrunedPlan` memo
/// misses (for example when an above-scan filter prevents memoizing
/// `PrePrunedPlan`) so `RangeCache` write admission still compares projected
/// column working-set bytes against `cache.limit_bytes()` instead of summing
/// all on-disk columns.
#[must_use]
pub(super) fn projected_compressed_bytes(
    files: &[HotFileSource],
    footers: &[Option<Arc<crate::storage::dictionary::cache::CachedOpenedVortexFile>>],
    required_schema: &Schema,
) -> u64 {
    use crate::tables::fields::PARQUET_FIELD_ID;

    /// Strategy for mapping `required_schema` columns to each file's original
    /// footer summary column names.
    enum ProjectionMatch<'a> {
        /// No columns are projected (e.g. `SELECT COUNT(*)`).
        Empty,
        /// Every projected field carries `PARQUET:field_id`.
        ByFieldId(std::collections::HashSet<&'a str>),
        /// No projected field carries `PARQUET:field_id`; match by exact name.
        ByName,
        /// Mixed field-ID presence makes rename-safe resolution uncertain.
        Uncertain,
    }

    let strategy = if required_schema.fields().is_empty() {
        ProjectionMatch::Empty
    } else {
        let mut ids = std::collections::HashSet::with_capacity(required_schema.fields().len());
        let mut missing_id = false;
        for field in required_schema.fields() {
            if let Some(id) = field.metadata().get(PARQUET_FIELD_ID) {
                ids.insert(id.as_str());
            } else {
                missing_id = true;
            }
        }
        if ids.is_empty() {
            ProjectionMatch::ByName
        } else if missing_id {
            ProjectionMatch::Uncertain
        } else {
            ProjectionMatch::ByFieldId(ids)
        }
    };

    files
        .iter()
        .enumerate()
        .map(|(idx, file)| {
            let on_disk = u64::try_from(file.size_bytes).unwrap_or(u64::MAX);
            let Some(cached) = footers.get(idx).and_then(Option::as_ref) else {
                return on_disk;
            };
            match &strategy {
                ProjectionMatch::Empty => {
                    cached
                        .sizing_summary()
                        .compressed_bytes(false, on_disk, |_| false)
                }
                ProjectionMatch::ByName => {
                    cached
                        .sizing_summary()
                        .compressed_bytes(false, on_disk, |name| {
                            required_schema.fields().find(name).is_some()
                        })
                }
                ProjectionMatch::Uncertain => on_disk,
                ProjectionMatch::ByFieldId(required_ids) => {
                    let storage_schema = cached.storage_schema();
                    let storage_has_all_ids = !storage_schema.fields().is_empty()
                        && storage_schema
                            .fields()
                            .iter()
                            .all(|field| field.metadata().contains_key(PARQUET_FIELD_ID));
                    if !storage_has_all_ids {
                        return on_disk;
                    }
                    let uncertain = std::cell::Cell::new(false);
                    let bytes = cached
                        .sizing_summary()
                        .compressed_bytes(false, on_disk, |name| {
                            let Some((_, field)) = storage_schema.fields().find(name) else {
                                uncertain.set(true);
                                return false;
                            };
                            let Some(id) = field.metadata().get(PARQUET_FIELD_ID) else {
                                uncertain.set(true);
                                return false;
                            };
                            required_ids.contains(id.as_str())
                        });
                    if uncertain.get() { on_disk } else { bytes }
                }
            }
        })
        .fold(0_u64, u64::saturating_add)
}

/// Extracts a minimal Arrow [`Schema`] containing the distinct fields
/// referenced by `filters`, resolving each referenced column name against
/// `required_schema` first and falling back to `physical_schema`.
///
/// Returns `None` when `filters` is empty, references no columns (for example
/// a constant predicate), or references a column absent from both schemas.
#[must_use]
pub(super) fn filter_referenced_schema(
    filters: &[Expr],
    required_schema: &Schema,
    physical_schema: &Schema,
) -> Option<Schema> {
    if filters.is_empty() {
        return None;
    }
    let mut seen = std::collections::HashSet::new();
    let mut fields = Vec::new();
    for expr in filters {
        for col in expr.column_refs() {
            if !seen.insert(col.name.as_str()) {
                continue;
            }
            let field = required_schema
                .fields()
                .find(col.name.as_str())
                .or_else(|| physical_schema.fields().find(col.name.as_str()))
                .map(|(_, f)| Arc::clone(f))?;
            fields.push(field);
        }
    }
    if fields.is_empty() {
        None
    } else {
        Some(Schema::new(fields))
    }
}

/// Computes compressed segment bytes for the filter-referenced columns across
/// `files` when `filters` references at least one known column.
///
/// Aligns `files` (which may be a pruned subsequence of `planned_kept`) with
/// `planned_footers` so every surviving file uses its own cached footer.
#[must_use]
pub(super) fn filter_column_compressed_bytes(
    files: &[HotFileSource],
    planned_kept: &[HotFileSource],
    planned_footers: &[Option<Arc<crate::storage::dictionary::cache::CachedOpenedVortexFile>>],
    filters: &[Expr],
    required_schema: &Schema,
    physical_schema: &Schema,
) -> Option<u64> {
    let filter_schema = filter_referenced_schema(filters, required_schema, physical_schema)?;
    Some(projected_compressed_bytes(
        files,
        &aligned_footers(files, planned_kept, planned_footers),
        &filter_schema,
    ))
}

/// Returns each of `files`' cached footer in `files` order, where `files` is
/// `planned_kept` itself or an order-preserving subsequence of it (a pruned
/// plan's survivors) and `planned_footers` is aligned with `planned_kept`.
///
/// Borrows `planned_footers` when `files` is exactly `planned_kept`; otherwise
/// matches each file by location, `None` for one with no planned footer, so a
/// footer never describes a different file.
fn aligned_footers<'a>(
    files: &[HotFileSource],
    planned_kept: &[HotFileSource],
    planned_footers: &'a FileFooters,
) -> std::borrow::Cow<'a, FileFooters> {
    if files.len() == planned_kept.len()
        && files
            .iter()
            .zip(planned_kept)
            .all(|(file, kept)| file.location == kept.location)
    {
        return std::borrow::Cow::Borrowed(planned_footers);
    }
    let mut aligned = Vec::with_capacity(files.len());
    let mut cursor = 0usize;
    for file in files {
        let mut found = None;
        while cursor < planned_kept.len() {
            let candidate_idx = cursor;
            cursor += 1;
            if planned_kept[candidate_idx].location == file.location {
                found = planned_footers.get(candidate_idx).cloned().flatten();
                break;
            }
        }
        aligned.push(found);
    }
    std::borrow::Cow::Owned(aligned)
}

/// Returns whether `RangeCache` writes should be admitted for a scan over
/// `files` with optional memoized `compressed_bytes` from [`OracleTableProvider::scan_size`],
/// optional `filter_column_compressed_bytes` for pushed filter predicates, and
/// `cache_limit_bytes` as the admission ceiling.
///
/// On a memo miss (`compressed_bytes == None`), conservatively sums each
/// file's full on-disk `size_bytes` (an upper bound on projected compressed
/// segment bytes) so an unsized large scan never thrashes the cache.
#[must_use]
pub(super) fn should_admit_cache_writes_for_scan(
    files: &[HotFileSource],
    compressed_bytes: Option<u64>,
    filter_column_compressed_bytes: Option<u64>,
    cache_limit_bytes: u64,
) -> bool {
    let estimated_compressed = compressed_bytes.unwrap_or_else(|| {
        files
            .iter()
            .map(|file| u64::try_from(file.size_bytes).unwrap_or(u64::MAX))
            .fold(0_u64, u64::saturating_add)
    });
    should_admit_range_cache_writes(
        estimated_compressed,
        filter_column_compressed_bytes,
        cache_limit_bytes,
    )
}

/// Strips table qualifiers from pushed filter expressions so memo keys match
/// between logical-plan sizing (`OracleScans::collect`, which sees qualified
/// columns) and physical planning (`TableProvider::scan`, which receives
/// unqualified columns).
pub(super) fn normalize_filter_key(filters: &[Expr]) -> Vec<Expr> {
    filters
        .iter()
        .map(|expr| datafusion::logical_expr::expr_rewriter::unnormalize_col(expr.clone()))
        .collect()
}

/// Returns whether `scope_filters` carries the exact same deduplicated set of
/// normalized conjunction-split predicates as `pushed` (i.e. no extra
/// above-scan predicates contributed to file elimination).
///
/// `OracleScans::collect` concatenates `TableScan.filters` with the `Filter`
/// directly above it, so any `TableProviderFilterPushDown::Inexact` predicate
/// appears twice in `scope_filters` and once in `pushed`. Deduplicating both
/// sides ensures repeated inexact predicates still match while any distinct
/// above-scan predicate still returns `false`.
pub(super) fn scope_filters_match_pushed(pushed: &[Expr], scope_filters: &[Expr]) -> bool {
    let normalize_conjuncts = |exprs: &[Expr]| -> Vec<Expr> {
        let mut out = Vec::new();
        for expr in exprs
            .iter()
            .flat_map(datafusion::logical_expr::utils::split_conjunction)
            .map(|expr| datafusion::logical_expr::expr_rewriter::unnormalize_col(expr.clone()))
        {
            if !out.contains(&expr) {
                out.push(expr);
            }
        }
        out
    };
    let pushed_set = normalize_conjuncts(pushed);
    let scope_set = normalize_conjuncts(scope_filters);
    pushed_set.len() == scope_set.len() && scope_set.iter().all(|expr| pushed_set.contains(expr))
}

/// Per-file pruning result from single-pass [`OracleTableProvider::scan_size`],
/// carried straight into [`OracleTableProvider::persisted_input`] so 0-row
/// files are dropped before `DataSourceExec` and `max_partitions` collapses to
/// surviving splits while preserving truthful pruning metrics and per-scan
/// `RangeCache` admission accounting.
#[derive(Clone)]
pub(super) struct PrePrunedPlan {
    /// Files with at least one possibly matching row (or unread footer).
    pub(super) surviving_files: Vec<HotFileSource>,
    /// Conservative surviving physical row ranges aligned with `surviving_files`
    /// (`None` when the full file survived or sizing fell back).
    pub(super) surviving_row_ranges: Vec<Option<Vec<std::ops::Range<u64>>>>,
    /// Kept split count across `surviving_files`, capping `max_partitions`.
    kept_splits: usize,
    /// Files ruled out by file-level bounds or zone-map statistics during sizing.
    pruned_by_statistics: usize,
    /// Files ruled out by Bloom filters alone during sizing.
    pruned_by_bloom: usize,
    /// Intra-file rows excluded by `surviving_row_ranges` before `VortexOpener`
    /// runs, attributed to `page_index_rows_pruned`.
    pruned_page_index_rows: usize,
    /// Persisted projected compressed segment bytes across `surviving_files`,
    /// used by [`OracleTableProvider::persisted_input`] to decide `RangeCache`
    /// write admission for this scan independently of other scans.
    pub(super) compressed_bytes: u64,
}

/// One scan's files as planned for its pushed filters, shared by sizing and
/// the physical scan.
///
/// Each kept file's statistics are built and its footer looked up once per
/// query here rather than once per caller.
pub(in crate::oracle) struct PlannedFiles {
    /// The files whose declared bounds leave them possibly matching the
    /// pushed filters; a footer is read only for these.
    pub(super) kept: Vec<HotFileSource>,
    /// Files dropped by declared time-column bounds before footer loading.
    pre_dropped_bounds: usize,
    /// Each kept file opened and validated via the cross-query cache in `kept`
    /// order, `None` for one that could not be opened or validated.
    pub(super) footers: Vec<Option<Arc<crate::storage::dictionary::cache::CachedOpenedVortexFile>>>,
}

impl fmt::Debug for OracleTableProvider {
    /// Redacts audit and storage internals while retaining structural diagnostics.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OracleTableProvider")
            .field("table", &self.table)
            .field("hot_file_count", &self.hot_files.len())
            .finish_non_exhaustive()
    }
}

impl OracleTableProvider {
    /// Narrows already-validated in-memory batches to the scan's closure schema.
    ///
    /// Test fixtures use it to stand in for a live leaf. Live rows arrive at
    /// the complete physical schema.
    /// Shallow-projecting them by name before the memory source keeps every
    /// union leaf on one schema, which is what lets the serialized plan's
    /// `Column` indices be closure indices everywhere. An empty batch vector
    /// still yields a source declaring the closure, so an empty branch is
    /// schema-identical to a populated one.
    ///
    /// Rebuilding each batch against the pinned schema also normalizes field
    /// metadata, not only order. A catalog-derived closure carries Iceberg's
    /// `PARQUET:field_id` on every field while rows projected out of a Scribe
    /// memtable do not, and the attempt encoder compares a fragment's declared
    /// schema against each batch exactly — so a leaf that declared the closure
    /// but emitted metadata-free batches would fail the fragment on its first
    /// row rather than serve it.
    ///
    /// # Errors
    ///
    /// Returns a `DataFusion` error when a batch is missing a closure column,
    /// a cast fails, or Arrow rejects the projected batch.
    #[cfg(test)]
    pub(in crate::oracle) fn projected_memory_source(
        batches: &[RecordBatch],
        schema: &SchemaRef,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        let projected = batches
            .iter()
            .map(|batch| project_batch(batch, Arc::clone(schema)))
            .collect::<DataFusionResult<Vec<_>>>()?;
        Ok(
            datafusion::datasource::memory::MemorySourceConfig::try_new_exec(
                std::slice::from_ref(&projected),
                Arc::clone(schema),
                None,
            )?,
        )
    }

    /// Builds one provider from an already pinned sealed cut and its discovered live routes.
    ///
    /// # Errors
    ///
    /// Returns a `DataFusion` error when Iceberg cannot construct its static
    /// provider.
    pub(crate) async fn try_new(inputs: OracleTableInputs) -> DataFusionResult<Self> {
        let OracleTableInputs {
            table,
            cached_snapshot,
            objects,
            hot_files,
            context,
            table_name,
            live,
        } = inputs;
        let time_axis = TimeAxis::of_iceberg(table.metadata()).ok_or_else(|| {
            DataFusionError::Internal(format!(
                "table {table_name} has no time partition field in its partition spec"
            ))
        })?;
        let iceberg = IcebergStaticTableProvider::try_new_from_table(table)
            .await
            .map_err(|error| DataFusionError::External(Box::new(error)))?;
        let physical_schema = crate::schema::promote_utf8_to_view(&iceberg.schema());
        Ok(Self {
            iceberg,
            cached_snapshot,
            time_axis,
            hot_files,
            objects,
            physical_schema,
            context,
            table: table_name,
            live: live.map(std::sync::OnceLock::from).unwrap_or_default(),
            hll_demand: std::sync::OnceLock::new(),
            planned: std::sync::Mutex::new(Vec::new()),
            pruned: std::sync::Mutex::new(Vec::new()),
            cold_sizing: AtomicBool::new(false),
        })
    }
}

impl OracleTableProvider {
    /// Loads each of `files`' Vortex footer and metadata segments into the
    /// node's footer cache, where the scan's opener finds them, as
    /// `DataFusion`'s `ListingTable` loads Parquet footers per file per scan
    /// when it infers statistics; a file already cached costs one lookup.
    ///
    /// Fetches run `meta_fetch_concurrency` at a time, as `DataFusion`'s do.
    /// A failed fetch is left to the scan, which reports it with its
    /// stale-object marker; a node without a cache does nothing.
    ///
    /// Returns each file opened on its footer in `files` order, its segments
    /// read through the node's byte cache, `None` for one that was not read;
    /// every file is `None` on a node without a cache.
    async fn cache_footers(
        &self,
        files: &[HotFileSource],
        options: &ConfigOptions,
    ) -> Vec<Option<Arc<crate::storage::dictionary::cache::CachedOpenedVortexFile>>> {
        let Some(cache) = self.objects.storage().metadata_cache() else {
            return vec![None; files.len()];
        };
        let store = self.objects.storage().objects();
        let tenant = self.context.data_tenant_id;
        let metadata_resources = self.objects.storage().metadata_resources();
        // Fast path: when every file is already warm in OpenedVortexFileCache,
        // return synchronously without allocating per-file futures or a
        // buffered stream.
        let mut results = Vec::with_capacity(files.len());
        let mut misses = Vec::new();
        for (idx, file) in files.iter().enumerate() {
            let Ok(path) = self.objects.relativize_str(&file.location) else {
                results.push(None);
                continue;
            };
            let size = u64::try_from(file.size_bytes).unwrap_or(u64::MAX);
            if let Some(hit) =
                super::super::vortex_scan::try_get_cached_vortex_file(cache, path, tenant, size)
            {
                results.push(Some(hit));
            } else {
                results.push(None);
                misses.push((idx, path.to_owned(), size));
            }
        }
        if misses.is_empty() {
            return results;
        }
        let fetches: Vec<_> = misses
            .into_iter()
            .map(|(idx, path, size)| async move {
                let opened = super::super::vortex_scan::open_cached_vortex_file(
                    store,
                    cache,
                    super::super::vortex_scan::VortexSegmentCaches {
                        ranges: self.objects.storage().data_cache(),
                        immutable_file_cache: self.objects.storage().immutable_file_cache(),
                    },
                    metadata_resources,
                    tenant,
                    path,
                    size,
                )
                .await
                .ok();
                (idx, opened)
            })
            .collect();
        let fetched: Vec<_> = futures_util::stream::iter(fetches)
            .buffered(options.execution.meta_fetch_concurrency.get())
            .collect()
            .await;
        for (idx, opened) in fetched {
            results[idx] = opened;
        }
        results
    }

    /// Test convenience wrapper around [`Self::planned_files_with_key`] that
    /// normalizes `filters` on the fly with no pre-compiled sizer.
    ///
    /// # Errors
    ///
    /// Propagates any error from [`Self::planned_files_with_key`].
    #[cfg(test)]
    pub(super) async fn planned_files(
        &self,
        state: &dyn Session,
        filters: &[Expr],
    ) -> DataFusionResult<Arc<PlannedFiles>> {
        let filter_key = normalize_filter_key(filters);
        self.planned_files_with_key(state, filters, &filter_key, None)
            .await
    }

    /// Plans the files one scan under the pushed `filters` reads, reusing
    /// the previous plan when it was made with the same pre-normalized
    /// `filter_key`.
    ///
    /// Lists the pinned snapshot's published files Iceberg keeps under
    /// `filters` and appends the hot files, keeps those [`Self::keep`] cannot
    /// rule out under `filters`, and loads the kept files' footers through
    /// [`Self::cache_footers`]. Accepts an optional pre-compiled
    /// `precomputed_sizer` (when the caller already built a
    /// [`crate::scan_sizing::ScanSizer`] for the exact `filters`) so hot
    /// filtered queries avoid duplicate filter normalization and
    /// `PruningPredicate` compilation. Sizing and the physical scan both call
    /// this, so one query lists, prunes, and looks its footers up once.
    ///
    /// # Errors
    ///
    /// Returns a `DataFusion` error when Iceberg cannot list the snapshot's
    /// files or a listed file is refused (see [`published_files`]).
    async fn planned_files_with_key(
        &self,
        state: &dyn Session,
        filters: &[Expr],
        filter_key: &[Expr],
        precomputed_sizer: Option<&crate::scan_sizing::ScanSizer<'_>>,
    ) -> DataFusionResult<Arc<PlannedFiles>> {
        if let Ok(planned) = self.planned.lock()
            && let Some((_, files)) = planned
                .iter()
                .find(|(planned_filters, _)| planned_filters.as_slice() == filter_key)
        {
            return Ok(Arc::clone(files));
        }
        let mut files = if let Some(snapshot) = &self.cached_snapshot {
            cached_published_files(snapshot, &self.physical_schema, filters, precomputed_sizer)?
        } else {
            let published = self.iceberg.scan(state, None, filters, None).await?;
            let published = published
                .downcast_ref::<IcebergTableScan>()
                .ok_or_else(|| {
                    DataFusionError::Plan("Oracle requires the pinned IcebergTableScan".to_owned())
                })?;
            published_files(
                published,
                state.config().target_partitions(),
                self.time_axis.column(),
            )
            .await?
        };
        files.extend(self.hot_files.iter().cloned());
        let has_bounded_time = !filters.is_empty()
            && files.iter().any(|file| {
                matches!(
                    file.event_time,
                    crate::catalog::event_time::EventTimeStatistics::Bounded { .. }
                )
            });
        let (kept, pre_dropped_bounds) = if has_bounded_time {
            let total = files.len();
            let keep = if let Some(sizer) = precomputed_sizer {
                self.keep(&files, sizer)
            } else {
                let pushed = crate::scan_sizing::ScanScope {
                    columns: Vec::new(),
                    filters: filters.to_vec(),
                };
                self.keep(
                    &files,
                    &crate::scan_sizing::ScanSizer::new(&pushed, &self.physical_schema),
                )
            };
            let kept: Vec<HotFileSource> = files
                .into_iter()
                .zip(keep)
                .filter(|(_, keep)| *keep)
                .map(|(file, _)| file)
                .collect();
            let dropped = total.saturating_sub(kept.len());
            (kept, dropped)
        } else {
            (files, 0)
        };
        let footers = self.cache_footers(&kept, state.config().options()).await;
        let planned = Arc::new(PlannedFiles {
            kept,
            pre_dropped_bounds,
            footers,
        });
        if let Ok(mut memo) = self.planned.lock() {
            insert_bounded_memo(&mut memo, filter_key.to_vec(), Arc::clone(&planned));
        }
        Ok(planned)
    }

    /// Returns the canonical name of the table this provider reads.
    pub(in crate::oracle) fn table(&self) -> &str {
        &self.table
    }

    /// Sets the live routes discovery found for this table; a second call
    /// keeps the first routes.
    pub(in crate::oracle) fn set_live(&self, routes: super::super::live::LiveTableRoutes) {
        let _ = self.live.set(routes);
    }

    /// Binds the query's logical-plan-derived HLL-10 demand once before
    /// physical planning so extrema-only plans issue zero HLL segment lookups.
    pub(in crate::oracle) fn set_hll_demand(&self, demand: OwnedHllUnionDemand) {
        let _ = self.hll_demand.set(demand);
    }

    /// Returns `true` when sizing or statistics for this scan had to proceed
    /// without evidence they asked for: an unread footer, or metadata that was
    /// refused or could not be read.
    ///
    /// Evidence acquired during this request does not count, since the plan
    /// built from it is the plan a warm request would build.
    pub(in crate::oracle) fn had_cold_sizing(&self) -> bool {
        self.cold_sizing.load(Ordering::Acquire)
    }

    /// Estimates what one scan of this table reads, before its physical plan
    /// exists: the bytes, and the row groups of its Parquet files.
    ///
    /// The files are those [`Self::planned_files_with_key`] keeps under `pushed`, the
    /// same files [`Self::persisted_input`] scans, less those [`Self::keep`]
    /// rules out under the scope's filters, which may add conjuncts evaluated
    /// above the scan. Each remaining file is sized by
    /// [`crate::scan_sizing::ScanSizer::file_size`] from the footer planning
    /// already loaded, and the live routes count the bytes Scribe reported
    /// for the same scope; live data has no row groups.
    ///
    /// # Errors
    ///
    /// Returns a `DataFusion` error when Iceberg cannot list the snapshot's
    /// files or a listed file is refused (see [`published_files`]).
    pub(in crate::oracle) async fn scan_size(
        &self,
        state: &dyn Session,
        pushed: &[Expr],
        scope: &crate::scan_sizing::ScanScope,
    ) -> DataFusionResult<crate::scan_sizing::ScanSize> {
        let sizer = crate::scan_sizing::ScanSizer::new(scope, &self.physical_schema);
        let filter_key = normalize_filter_key(pushed);
        let matches_pushed = scope_filters_match_pushed(pushed, &scope.filters);
        let planned = self
            .planned_files_with_key(state, pushed, &filter_key, matches_pushed.then_some(&sizer))
            .await?;
        let scope_keep = self.keep(&planned.kept, &sizer);
        let mut scope_dropped_bounds = 0_usize;
        let mut candidates = Vec::with_capacity(planned.kept.len());
        for ((file, footer), keep) in planned.kept.iter().zip(&planned.footers).zip(scope_keep) {
            if keep {
                candidates.push((file, footer));
            } else {
                scope_dropped_bounds += 1;
            }
        }
        let results = self.size_candidates(state, &sizer, &candidates).await;
        let dropped_bounds = planned
            .pre_dropped_bounds
            .saturating_add(scope_dropped_bounds);
        let persisted = self.fold_sized_candidates(
            results,
            dropped_bounds,
            matches_pushed.then_some(filter_key),
        );
        let live = self.live.get().map_or(0, |live| {
            live.routes
                .iter()
                .map(|route| route.bytes)
                .fold(0_u64, u64::saturating_add)
        });
        Ok(persisted.plus(crate::scan_sizing::ScanSize {
            bytes: live,
            row_groups: 0,
        }))
    }

    /// Sizes every surviving candidate file, running synchronous footer summary
    /// sizing inline and concurrent split-pruning sizing for files that require
    /// split-level evaluation.
    async fn size_candidates<'a>(
        &self,
        state: &dyn Session,
        sizer: &crate::scan_sizing::ScanSizer<'_>,
        candidates: &[(
            &'a HotFileSource,
            &Option<Arc<crate::storage::dictionary::cache::CachedOpenedVortexFile>>,
        )],
    ) -> Vec<(&'a HotFileSource, crate::scan_sizing::VortexFileSizing)> {
        let vortex_filter = if !candidates.is_empty() && sizer.has_pruning() {
            sizer.vortex_filter_with_converter(
                super::super::vortex_scan::oracle_expression_converter().as_ref(),
            )
        } else {
            None
        };
        let filter_columns = if vortex_filter.is_some() {
            sizer.filter_columns()
        } else {
            Vec::new()
        };
        let mut results: Vec<(&'a HotFileSource, crate::scan_sizing::VortexFileSizing)> =
            Vec::with_capacity(candidates.len());
        let mut async_candidates: Vec<(
            usize,
            &'a HotFileSource,
            &Arc<crate::storage::dictionary::cache::CachedOpenedVortexFile>,
        )> = Vec::new();
        for (file, footer) in candidates {
            let on_disk = u64::try_from(file.size_bytes).unwrap_or(u64::MAX);
            match (footer.as_ref(), vortex_filter.as_ref()) {
                (Some(cached), Some(_))
                    if cached.sizing_summary().needs_split_pruning(&filter_columns) =>
                {
                    let slot = results.len();
                    results.push((*file, crate::scan_sizing::VortexFileSizing::default()));
                    async_candidates.push((slot, *file, cached));
                }
                (Some(cached), filter) => {
                    let sizing = sizer.size_vortex_file_with_summary_sync(
                        Some(cached.file()),
                        Some(cached.sizing_summary()),
                        filter,
                        on_disk,
                    );
                    results.push((*file, sizing));
                }
                (None, _) => {
                    let sizing =
                        sizer.size_vortex_file_with_summary_sync(None, None, None, on_disk);
                    results.push((*file, sizing));
                }
            }
        }
        if let Some(filter) = vortex_filter.as_ref()
            && !async_candidates.is_empty()
        {
            self.finish_async_candidate_sizing(
                state,
                sizer,
                filter,
                async_candidates,
                &mut results,
            )
            .await;
        }
        results
    }

    /// Store and node caches for acquiring this tenant's optional file metadata,
    /// or `None` on a node without the caches that would keep it.
    fn field_metadata_access(&self) -> Option<super::super::vortex_scan::FieldMetadataAccess<'_>> {
        let storage = self.objects.storage();
        Some(super::super::vortex_scan::FieldMetadataAccess {
            store: storage.objects(),
            ranges: storage.data_cache()?,
            file_cache: storage.immutable_file_cache()?,
            tenant: self.context.data_tenant_id,
        })
    }

    /// Evaluates split-level pruning sizing for candidates whose cached summary
    /// requires async split inspection, writing each outcome into `results`.
    ///
    /// A file whose predicate evidence is not resident acquires it here, at
    /// most `meta_fetch_concurrency` files at a time, so sizing completes on
    /// the first request and the scan finds the same segments cached.
    async fn finish_async_candidate_sizing<'a>(
        &self,
        state: &dyn Session,
        sizer: &crate::scan_sizing::ScanSizer<'_>,
        filter: &vortex::expr::Expression,
        async_candidates: Vec<(
            usize,
            &'a HotFileSource,
            &Arc<crate::storage::dictionary::cache::CachedOpenedVortexFile>,
        )>,
        results: &mut [(&'a HotFileSource, crate::scan_sizing::VortexFileSizing)],
    ) {
        let access = self.field_metadata_access();
        let cold = |cached: &crate::storage::dictionary::cache::CachedOpenedVortexFile| {
            access
                .as_ref()
                .map(|access| super::super::vortex_scan::cold_sizing_evidence(access, cached))
        };
        let cold = &cold;
        if let [(slot, file, cached)] = async_candidates.as_slice() {
            let on_disk = u64::try_from(file.size_bytes).unwrap_or(u64::MAX);
            results[*slot].1 = sizer
                .size_vortex_file_with_summary(
                    cached.file(),
                    || cold(cached),
                    cached.sizing_summary(),
                    filter,
                    on_disk,
                )
                .await;
            return;
        }
        let futs: Vec<_> = async_candidates
            .into_iter()
            .map(|(slot, file, cached)| {
                let on_disk = u64::try_from(file.size_bytes).unwrap_or(u64::MAX);
                async move {
                    let sizing = sizer
                        .size_vortex_file_with_summary(
                            cached.file(),
                            || cold(cached),
                            cached.sizing_summary(),
                            filter,
                            on_disk,
                        )
                        .await;
                    (slot, sizing)
                }
            })
            .collect();
        let concurrency = state
            .config()
            .options()
            .execution
            .meta_fetch_concurrency
            .get();
        let async_results: Vec<_> = futures_util::stream::iter(futs)
            .buffered(concurrency)
            .collect()
            .await;
        for (slot, sizing) in async_results {
            results[slot].1 = sizing;
        }
    }

    /// Folds per-file sizing results into total persisted bytes/splits, records
    /// cold-sizing fallback status, and caches a [`PrePrunedPlan`] when
    /// `memo_key` is supplied.
    fn fold_sized_candidates(
        &self,
        results: Vec<(&HotFileSource, crate::scan_sizing::VortexFileSizing)>,
        dropped_bounds: usize,
        memo_key: Option<Vec<Expr>>,
    ) -> crate::scan_sizing::ScanSize {
        let mut persisted = crate::scan_sizing::ScanSize::default();
        let mut persisted_compressed = 0_u64;
        let mut surviving_files = Vec::with_capacity(results.len());
        let mut surviving_row_ranges = Vec::with_capacity(results.len());
        let mut kept_splits = 0_usize;
        let mut pruned_by_statistics = dropped_bounds;
        let mut pruned_by_bloom = 0_usize;
        let mut pruned_page_index_rows = 0_usize;
        let mut had_cold_fallback = false;
        for (file, sizing) in results {
            had_cold_fallback |= sizing.fell_back;
            persisted = persisted.plus(sizing.size);
            persisted_compressed = persisted_compressed.saturating_add(sizing.compressed_bytes);
            if sizing.keep {
                surviving_files.push(file.clone());
                surviving_row_ranges.push(sizing.kept_row_ranges);
                pruned_page_index_rows = pruned_page_index_rows.saturating_add(
                    usize::try_from(sizing.kept_row_ranges_pruned_rows).unwrap_or(usize::MAX),
                );
                let file_splits = usize::try_from(sizing.size.row_groups)
                    .unwrap_or(usize::MAX)
                    .max(1);
                kept_splits = kept_splits.saturating_add(file_splits);
            } else {
                match sizing.pruned_by {
                    Some(crate::scan_sizing::FilePrunedBy::Bloom) => {
                        pruned_by_bloom += 1;
                    }
                    Some(crate::scan_sizing::FilePrunedBy::Statistics) | None => {
                        pruned_by_statistics += 1;
                    }
                }
            }
        }
        if had_cold_fallback {
            self.cold_sizing.store(true, Ordering::Release);
        }
        if let Some(filter_key) = memo_key {
            let plan = PrePrunedPlan {
                surviving_files,
                surviving_row_ranges,
                kept_splits,
                pruned_by_statistics,
                pruned_by_bloom,
                pruned_page_index_rows,
                compressed_bytes: persisted_compressed,
            };
            if let Ok(mut guard) = self.pruned.lock() {
                insert_bounded_memo(&mut guard, filter_key, plan);
            }
        }
        persisted
    }

    /// Returns, in `files` order, whether each file's declared bounds leave
    /// it possibly matching `sizer`'s filters, by
    /// [`crate::scan_sizing::ScanSizer::keep`].
    ///
    /// These are the bounds the scan's file pruner excludes a file by before
    /// its footer is opened, so a footer is fetched only for a file the scan
    /// may read.
    fn keep(
        &self,
        files: &[HotFileSource],
        sizer: &crate::scan_sizing::ScanSizer<'_>,
    ) -> Vec<bool> {
        let time_column = self.time_axis.column();
        if !sizer.prunes_column(time_column)
            || !files.iter().any(|file| {
                matches!(
                    file.event_time,
                    crate::catalog::event_time::EventTimeStatistics::Bounded { .. }
                )
            })
        {
            return vec![true; files.len()];
        }
        let unknown = Arc::new(Statistics::new_unknown(&self.physical_schema));
        let statistics: Vec<_> = files
            .iter()
            .map(|file| {
                file.statistics(&self.physical_schema, Some(time_column))
                    .map_or_else(|| Arc::clone(&unknown), Arc::new)
            })
            .collect();
        sizer.keep(&statistics, files.len())
    }

    /// Looks up the memoized [`PrePrunedPlan`] for `filter_key`, returning
    /// `(plan, true)` on a memo hit or `(fallback, false)` derived from
    /// `planned` when sizing did not memoize one.
    fn resolve_pre_pruned(
        &self,
        filter_key: &[Expr],
        planned: &PlannedFiles,
    ) -> (PrePrunedPlan, bool) {
        let pre_pruned = self.pruned.lock().ok().and_then(|guard| {
            guard
                .iter()
                .find(|(pruned_filters, _)| pruned_filters.as_slice() == filter_key)
                .map(|(_, plan)| plan.clone())
        });
        match pre_pruned {
            Some(plan) => (plan, true),
            None => (
                PrePrunedPlan {
                    surviving_files: planned.kept.clone(),
                    surviving_row_ranges: Vec::new(),
                    kept_splits: 0,
                    pruned_by_statistics: planned.pre_dropped_bounds,
                    pruned_by_bloom: 0,
                    pruned_page_index_rows: 0,
                    compressed_bytes: 0,
                },
                false,
            ),
        }
    }

    /// Builds this cut's persisted leaf: one Vortex scan over
    /// the published Iceberg objects and the unpublished hot files, as a
    /// listing table plans one `DataSourceExec` over all of its files.
    ///
    /// The scan carries no predicate of its own; `DataFusion`'s filter
    /// pushdown places the query's predicate in it.
    ///
    /// # Errors
    ///
    /// Returns a `DataFusion` error when Iceberg cannot list the snapshot's
    /// files, a listed file is refused (see [`published_files`]), or the scan
    /// cannot be built.
    async fn persisted_input(
        &self,
        state: &dyn Session,
        required_schema: &SchemaRef,
        filters: &[Expr],
        has_live_routes: bool,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        let options = state.config().options();
        let filter_key = normalize_filter_key(filters);
        let planned = self
            .planned_files_with_key(state, filters, &filter_key, None)
            .await?;
        let objects = HotObjects::Warehouse(Arc::clone(&self.objects));
        let (resolved, pre_pruned_hit) = self.resolve_pre_pruned(&filter_key, &planned);
        let files = resolved.surviving_files;
        let row_ranges = resolved.surviving_row_ranges;
        let max_partitions = pre_pruned_hit.then(|| resolved.kept_splits.max(1));
        let pruned_stats = resolved.pruned_by_statistics;
        let pruned_bloom = resolved.pruned_by_bloom;
        let pruned_page_rows = resolved.pruned_page_index_rows;
        let compressed_bytes = pre_pruned_hit.then_some(resolved.compressed_bytes);
        let cache_writes = self.admit_cache_writes_for_persisted(
            &files,
            &planned,
            required_schema,
            filters,
            compressed_bytes,
        );
        let allow_exact = matches!(objects, HotObjects::Warehouse(_))
            && self.hot_files.is_empty()
            && !has_live_routes
            && filters.is_empty()
            && pruned_stats == 0
            && pruned_bloom == 0
            && self
                .cached_snapshot
                .as_ref()
                .is_none_or(|snapshot| !snapshot.has_deletes);
        let (exact_statistics, persisted_top_q16) = if allow_exact {
            self.resolve_exact_persisted_statistics(&files, &planned, required_schema)
                .await?
        } else {
            (None, Vec::new())
        };
        let effective_partitions = max_partitions
            .map_or(options.execution.target_partitions, |cap| {
                cap.min(options.execution.target_partitions)
            })
            .max(1);
        let scan_concurrency = vortex_scan_concurrency(
            &files,
            effective_partitions,
            options.optimizer.repartition_file_min_size,
        );
        let source = super::super::vortex_scan::vortex_source_with_options(
            &objects,
            self.context.data_tenant_id,
            required_schema,
            cache_writes,
            Some(scan_concurrency),
        );
        if !persisted_top_q16.is_empty() {
            super::super::vortex_scan::set_source_column_top_q16(
                source.as_ref(),
                persisted_top_q16,
            );
        }
        record_pre_pruned_metrics(
            source.as_ref(),
            pruned_stats,
            pruned_bloom,
            pruned_page_rows,
        );
        let footers = aligned_footers(&files, &planned.kept, &planned.footers);
        hot_file_scan_with_statistics(
            source,
            files,
            &objects,
            required_schema,
            Some(self.time_axis.column()),
            options,
            bifrost_execution::hot_files::HotFileScanHints {
                max_partitions,
                exact_statistics,
                cached_snapshot: self.cached_snapshot.as_deref(),
                tenant: Some(self.context.data_tenant_id),
                footers: &footers,
                row_ranges: &row_ranges,
            },
        )
    }

    /// Evaluates verified persisted statistics and heavy-hitter `top_q16`
    /// shares using this provider's logical-plan-derived HLL-10 demand,
    /// acquiring NDV registers for the demanded columns only.
    ///
    /// Registers that are refused or cannot be read leave the statistics
    /// without them and mark this scan's sizing cold.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::External`] when a file's persisted statistics
    /// are malformed or a demanded register payload is corrupt.
    pub(in crate::oracle) async fn resolve_exact_persisted_statistics(
        &self,
        files: &[HotFileSource],
        planned: &PlannedFiles,
        required_schema: &SchemaRef,
    ) -> DataFusionResult<(Option<Statistics>, Vec<(String, u16)>)> {
        let owned_demand = self
            .hll_demand
            .get()
            .cloned()
            .unwrap_or(OwnedHllUnionDemand::AllProjected);
        let col_refs: Vec<&str> = match &owned_demand {
            OwnedHllUnionDemand::Columns(names) => names.iter().map(String::as_str).collect(),
            OwnedHllUnionDemand::None | OwnedHllUnionDemand::AllProjected => Vec::new(),
        };
        let demand = match &owned_demand {
            OwnedHllUnionDemand::None => crate::vortex::evidence::HllUnionDemand::None,
            OwnedHllUnionDemand::Columns(_) => {
                crate::vortex::evidence::HllUnionDemand::Columns(&col_refs)
            }
            OwnedHllUnionDemand::AllProjected => {
                crate::vortex::evidence::HllUnionDemand::AllProjected
            }
        };
        // Only a union across files reads registers; one file's distinct count
        // is already in its footer metadata.
        let acquiring: Vec<_> = match self.field_metadata_access() {
            Some(access)
                if files.len() > 1 && !matches!(owned_demand, OwnedHllUnionDemand::None) =>
            {
                planned
                    .footers
                    .iter()
                    .flatten()
                    .map(|cached| {
                        super::super::vortex_scan::AcquiringVortexFile::new(&access, cached)
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
        let statistics = exact_persisted_statistics_and_top_q16(
            files,
            planned,
            &acquiring,
            required_schema,
            demand,
        )
        .await
        .map_err(|err| DataFusionError::External(Box::new(err)))?;
        if acquiring
            .iter()
            .any(super::super::vortex_scan::AcquiringVortexFile::incomplete)
        {
            self.cold_sizing.store(true, Ordering::Release);
        }
        match statistics {
            Some((stats, top_q16)) => Ok((Some(stats), top_q16)),
            None => Ok((None, Vec::new())),
        }
    }

    /// Evaluates whether a persisted scan should admit segment cache writes
    /// given the surviving files' compressed footprint and filter column cost.
    fn admit_cache_writes_for_persisted(
        &self,
        files: &[HotFileSource],
        planned: &PlannedFiles,
        required_schema: &SchemaRef,
        filters: &[Expr],
        compressed_bytes: Option<u64>,
    ) -> bool {
        self.objects.storage().data_cache().is_none_or(|cache| {
            let compressed_bytes = compressed_bytes.or_else(|| {
                Some(projected_compressed_bytes(
                    files,
                    &planned.footers,
                    required_schema,
                ))
            });
            let filter_bytes = if should_admit_cache_writes_for_scan(
                files,
                compressed_bytes,
                None,
                cache.limit_bytes(),
            ) {
                None
            } else {
                filter_column_compressed_bytes(
                    files,
                    &planned.kept,
                    &planned.footers,
                    filters,
                    required_schema,
                    &self.physical_schema,
                )
            };
            should_admit_cache_writes_for_scan(
                files,
                compressed_bytes,
                filter_bytes,
                cache.limit_bytes(),
            )
        })
    }
}

/// Aggregates verified persisted Vortex statistics and `top_q16` skew shares
/// when every surviving persisted file has a tenant-proved cached footer,
/// unioning compatible per-field HLL-10 (`wyrd.ndv.v1`) register segments only
/// for columns matched by `demand` on multi-file scans.
///
/// `acquiring` holds the same files in footer order when registers may be
/// acquired, and is empty when only resident ones may be used.
///
/// # Errors
///
/// Returns the format error raised by a corrupt or unreadable register segment.
async fn exact_persisted_statistics_and_top_q16(
    files: &[HotFileSource],
    planned: &PlannedFiles,
    acquiring: &[super::super::vortex_scan::AcquiringVortexFile],
    required_schema: &SchemaRef,
    demand: crate::vortex::evidence::HllUnionDemand<'_>,
) -> Result<Option<(Statistics, Vec<(String, u16)>)>, bifrost_storage::vortex::VortexFormatError> {
    if files.len() != planned.footers.len() || !planned.footers.iter().all(Option::is_some) {
        return Ok(None);
    }
    let validated: Vec<_> = planned
        .footers
        .iter()
        .flatten()
        .enumerate()
        .map(|(idx, cached)| {
            let file = acquiring.get(idx).map_or_else(
                || cached.file(),
                super::super::vortex_scan::AcquiringVortexFile::file,
            );
            (file, cached.storage_schema().as_ref())
        })
        .collect();
    crate::vortex::evidence::exact_vortex_statistics_and_top_q16_from_files_with_demand(
        required_schema,
        &validated,
        demand,
    )
    .await
}

/// Records truthful pre-scan statistics, bloom, and page-index row pruning
/// counts on `source` for files and row ranges eliminated before
/// `DataSourceExec` construction.
pub(in crate::oracle) fn record_pre_pruned_metrics(
    source: &dyn FileSource,
    pruned_stats: usize,
    pruned_bloom: usize,
    pruned_page_rows: usize,
) {
    if pruned_stats > 0 || pruned_bloom > 0 {
        let stats_pm = datafusion::physical_plan::metrics::PruningMetrics::new();
        if pruned_stats > 0 {
            stats_pm.add_pruned(pruned_stats);
        }
        if pruned_bloom > 0 {
            stats_pm.add_matched(pruned_bloom);
        }
        MetricBuilder::new(source.metrics()).build(MetricValue::PruningMetrics {
            name: "row_groups_pruned_statistics".into(),
            pruning_metrics: stats_pm,
        });
    }
    if pruned_bloom > 0 {
        let bloom_pm = datafusion::physical_plan::metrics::PruningMetrics::new();
        bloom_pm.add_pruned(pruned_bloom);
        MetricBuilder::new(source.metrics()).build(MetricValue::PruningMetrics {
            name: "row_groups_pruned_bloom_filter".into(),
            pruning_metrics: bloom_pm,
        });
    }
    if pruned_page_rows > 0 {
        let page_pm = datafusion::physical_plan::metrics::PruningMetrics::new();
        page_pm.add_pruned(pruned_page_rows);
        MetricBuilder::new(source.metrics()).build(MetricValue::PruningMetrics {
            name: "page_index_rows_pruned".into(),
            pruning_metrics: page_pm,
        });
    }
}

#[async_trait]
impl TableProvider for OracleTableProvider {
    /// Returns the table's complete physical schema, which is also the
    /// caller-visible schema.
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.physical_schema)
    }

    /// Oracle tables are durable base tables.
    fn table_type(&self) -> TableType {
        TableType::Base
    }

    /// Reports pushdown exactly as the pinned Iceberg provider does, so the
    /// filters Iceberg can plan with reach its manifest pruning.
    ///
    /// # Errors
    ///
    /// Returns the Iceberg provider's error.
    fn supports_filters_pushdown(
        &self,
        filters: &[&Expr],
    ) -> DataFusionResult<Vec<TableProviderFilterPushDown>> {
        self.iceberg.supports_filters_pushdown(filters)
    }

    /// Builds the exact `Iceberg + hot + live` disjoint source.
    ///
    /// Planning reads Iceberg manifests to list the snapshot's files and loads
    /// the kept published files' footers into the node's footer cache; row
    /// bytes are first read only when `DataFusion` executes the already
    /// audited plan.
    ///
    /// # Errors
    ///
    /// Returns a `DataFusion` planning error when a source or projection cannot
    /// be represented with the pinned physical schema.
    async fn scan(
        &self,
        state: &dyn Session,
        projection: Option<&[usize]>,
        filters: &[Expr],
        _limit: Option<usize>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        // One closure, derived once, governs every leaf below and every
        // operator above. Nothing downstream recomputes a column set or order.
        let scan_projection = OracleScanProjection::try_new(
            &self.physical_schema,
            self.time_axis.column(),
            projection,
        )?;
        let required_schema = Arc::clone(&scan_projection.required_schema);
        let has_live_routes = self.live.get().is_some_and(|live| !live.routes.is_empty());
        let mut inputs = vec![
            self.persisted_input(state, &required_schema, filters, has_live_routes)
                .await?,
        ];
        // One live leaf over the discovered routes. It captures routes and the
        // closure only; fragments open at execution, after admission and the
        // audited read decision.
        if let Some(live) = self.live.get()
            && !live.routes.is_empty()
        {
            inputs.push(Arc::new(super::super::live::LiveScribeExec::new(
                live.clone(),
                self.time_axis.clone(),
                super::super::assignment_schema_fingerprint(&self.physical_schema),
                scan_projection.required_columns.clone(),
                Arc::clone(&required_schema),
                state.config().target_partitions(),
            )));
        }
        let union = UnionExec::try_new(inputs)?;
        // Resolved by name against the union's actual output, which is the
        // closure — never against the full-schema ordinals the caller
        // supplied.
        project_plan_by_name(union, &scan_projection.output_names)
    }
}

/// Resolves `DataFusion`'s requested scan output to public column names.
///
/// A repeated requested ordinal stays repeated: the caller's output shape is
/// the caller's business, and only the leaf closure derived from these names is
/// deduplicated. A `None` projection means every table column; it never means
/// zero columns.
///
/// # Errors
///
/// Returns a `DataFusion` plan error when a requested ordinal falls outside the
/// table schema, which is a planner contract failure rather than a column the
/// scan may quietly drop.
pub(super) fn scan_output_names(
    schema: &Schema,
    projection: Option<&[usize]>,
) -> DataFusionResult<Vec<String>> {
    let Some(projection) = projection else {
        return Ok(schema
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .collect());
    };
    projection
        .iter()
        .map(|index| {
            schema
                .fields()
                .get(*index)
                .map(|field| field.name().clone())
                .ok_or_else(|| {
                    DataFusionError::Plan("table projection ordinal is out of range".to_owned())
                })
        })
        .collect()
}

/// Computes the canonical `required_columns` closure: the requested scan output
/// names, stably deduplicated.
///
/// A closure is never empty. A request that reads no column, such as
/// `COUNT(*)`, still needs every leaf to report row counts, so it reads the
/// table's always-present non-null time column instead of producing
/// zero-column batches across Iceberg, Parquet, IPC, and distributed frames.
pub(super) fn required_columns_closure(output_names: &[String], time_column: &str) -> Vec<String> {
    let mut required = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for name in output_names.iter().cloned() {
        if seen.insert(name.clone()) {
            required.push(name);
        }
    }
    if required.is_empty() {
        required.push(time_column.to_owned());
    }
    required
}

/// Selects `names` out of one complete physical schema, by name, in order.
///
/// Returns the narrowed schema — complete `Field` values and the complete
/// schema's own metadata preserved — together with each name's index in the
/// complete schema. The leader's scan planning and every follower resolver
/// derive their leaf schema through this one function, so a signed closure
/// means exactly one Arrow schema everywhere it is validated.
///
/// # Errors
///
/// Returns a `DataFusion` plan error when `schema` contains duplicate field
/// names, which makes name-based selection ambiguous, or when a requested name
/// is absent from it. Neither is silently repaired: a follower that quietly
/// deduplicated or reordered a signed assignment would read something other
/// than what the leader signed.
pub(in crate::oracle) fn select_schema_by_name(
    schema: &Schema,
    names: &[String],
) -> DataFusionResult<(SchemaRef, Vec<usize>)> {
    let mut indices = Vec::with_capacity(names.len());
    let mut fields = Vec::with_capacity(names.len());
    for name in names {
        let matches = schema
            .fields()
            .iter()
            .enumerate()
            .filter(|(_, field)| field.name() == name)
            .collect::<Vec<_>>();
        let [(index, field)] = matches.as_slice() else {
            return Err(DataFusionError::Plan(if matches.is_empty() {
                format!("physical schema is missing required column `{name}`")
            } else {
                format!("physical schema names column `{name}` more than once")
            }));
        };
        indices.push(*index);
        fields.push(Arc::clone(field));
    }
    Ok((
        Arc::new(Schema::new_with_metadata(
            arrow::datatypes::Fields::from(fields),
            schema.metadata().clone(),
        )),
        indices,
    ))
}

/// One leader-owned physical projection closure shared by every scan leaf.
///
/// [`OracleTableProvider::scan`] builds this once from the complete physical
/// schema and the caller's request, then hands the same value to every union
/// leaf, the remote placeholders, the provider-local filter, and the final
/// output projection. No leaf recomputes its own column
/// set or order: a follower revalidates the signed closure against the schema
/// its own catalog resolves, so two components deriving the same set in a
/// different order would refuse each other's assignments.
#[derive(Debug)]
pub(super) struct OracleScanProjection {
    /// Column names this scan outputs, in requested order, with a repeated
    /// requested ordinal preserved.
    output_names: Vec<String>,
    /// Stable-deduplicated, never-empty leaf closure of the outputs.
    required_columns: Vec<String>,
    /// Complete-schema fields selected by `required_columns`, in that order.
    required_schema: SchemaRef,
}

impl OracleScanProjection {
    /// Derives the closure for one scan request.
    ///
    /// # Errors
    ///
    /// Returns a `DataFusion` plan error when a requested ordinal is out of
    /// range, when the complete physical schema is ambiguous, or when a closure
    /// name is absent from it.
    fn try_new(
        physical_schema: &Schema,
        time_column: &str,
        projection: Option<&[usize]>,
    ) -> DataFusionResult<Self> {
        let output_names = scan_output_names(physical_schema, projection)?;
        let required_columns = required_columns_closure(&output_names, time_column);
        let (required_schema, _) = select_schema_by_name(physical_schema, &required_columns)?;
        Ok(Self {
            output_names,
            required_columns,
            required_schema,
        })
    }
}

/// Returns `plan`, or a name-resolved projection of it, exposing exactly
/// `names` in that order.
///
/// Used at every boundary where a dependency may return the right columns in
/// its own order: the closure is authoritative, so the plan is adapted to it
/// rather than the closure being rewritten to match a source. A plan that
/// already matches is returned untouched, which keeps an unprojected scan free
/// of a no-op operator.
///
/// # Errors
///
/// Returns a `DataFusion` plan error when a name does not resolve against the
/// plan's own output schema, or when `DataFusion` rejects the projection.
pub(in crate::oracle) fn project_plan_by_name(
    plan: Arc<dyn ExecutionPlan>,
    names: &[String],
) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
    let schema = plan.schema();
    if schema.fields().len() == names.len()
        && schema
            .fields()
            .iter()
            .zip(names)
            .all(|(field, name)| field.name() == name)
    {
        return Ok(plan);
    }
    let expressions = names
        .iter()
        .map(|name| {
            let column = Column::new_with_schema(name, &schema)?;
            Ok((
                Arc::new(column) as Arc<dyn datafusion::physical_expr::PhysicalExpr>,
                name.clone(),
            ))
        })
        .collect::<DataFusionResult<Vec<_>>>()?;
    Ok(Arc::new(ProjectionExec::try_new(expressions, plan)?))
}

/// Projects and casts a hot/memtable batch into the target closure schema.
pub(in crate::oracle) fn project_batch(
    batch: &RecordBatch,
    schema: SchemaRef,
) -> DataFusionResult<RecordBatch> {
    let source = batch.schema_ref().fields();
    let columns = schema
        .fields()
        .iter()
        .enumerate()
        .map(|(position, field)| {
            // Hot batches normally arrive already projected in the target
            // order, so the same position is checked before a name scan.
            let index = match source.get(position) {
                Some(candidate) if candidate.name() == field.name() => position,
                _ => batch.schema_ref().index_of(field.name()).map_err(|_| {
                    DataFusionError::Execution(format!(
                        "hot file is missing required field `{}`",
                        field.name()
                    ))
                })?,
            };
            let column = batch.column(index);
            if column.data_type() == field.data_type() {
                Ok(Arc::clone(column))
            } else {
                cast(column, field.data_type()).map_err(DataFusionError::from)
            }
        })
        .collect::<DataFusionResult<Vec<_>>>()?;
    RecordBatch::try_new_with_options(
        schema,
        columns,
        &arrow::record_batch::RecordBatchOptions::new().with_row_count(Some(batch.num_rows())),
    )
    .map_err(DataFusionError::from)
}

#[cfg(test)]
pub(in crate::oracle) mod p0_stats_propagation_tests {
    use super::*;
    use std::sync::OnceLock;

    use arrow::array::Int64Array;
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::common::HashMap as DfHashMap;
    use datafusion::execution::cache::cache_manager::FileMetadata;
    use object_store::ObjectMeta;
    use object_store::path::Path as ObjectPath;
    use vortex::buffer::ByteBuffer;
    use vortex::file::OpenOptionsSessionExt as _;
    use vortex::io::runtime::BlockingRuntime as _;
    use vortex::layout::segments::{SegmentFuture, SegmentId, SegmentSource};

    struct FailingSegmentSource;

    impl SegmentSource for FailingSegmentSource {
        fn request(&self, id: SegmentId) -> SegmentFuture {
            Box::pin(async move {
                Err(vortex::error::vortex_err!(
                    "injected storage read failure for segment {id}"
                ))
            })
        }
    }

    #[derive(Debug)]
    struct DummyFileMetadata;

    impl FileMetadata for DummyFileMetadata {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn memory_size(&self) -> usize {
            0
        }
        fn extra_info(&self) -> DfHashMap<String, String> {
            DfHashMap::new()
        }
    }

    pub(in crate::oracle) fn build_two_file_hll_fixture(
        schema: &SchemaRef,
    ) -> (Vec<HotFileSource>, PlannedFiles) {
        let tenant = wyrd_spec::DataTenantId::new_v7();
        let rt = vortex::io::runtime::current::CurrentThreadRuntime::new();
        let session = bifrost_storage::vortex::bifrost_session(rt.handle());
        let write_bytes = |path: &str, start: i64| -> Vec<u8> {
            let batch = RecordBatch::try_new(
                Arc::clone(schema),
                vec![Arc::new(Int64Array::from_iter_values(start..start + 4_096))],
            )
            .expect("batch");
            let mut writer = bifrost_storage::vortex::BifrostVortexWriter::try_new(
                Vec::new(),
                schema,
                path,
                &[],
            )
            .expect("writer");
            writer.write(&batch).expect("write");
            writer.finish(tenant, None).expect("finish").2
        };
        let owner_cache = datafusion::execution::runtime_env::RuntimeEnv::default()
            .cache_manager
            .get_file_metadata_cache();
        let make_cached = |path: &str, bytes: &[u8], failing: bool| {
            let mem = session
                .open_options()
                .include_metadata()
                .open_buffer(ByteBuffer::copy_from(bytes))
                .expect("open");
            let vfile = if failing {
                mem.with_segment_source(Arc::new(FailingSegmentSource))
            } else {
                mem
            };
            let sizing_summary =
                bifrost_storage::vortex::evidence::VortexFileSizingSummary::from_footer(
                    vfile.footer(),
                );
            Arc::new(crate::storage::dictionary::cache::CachedOpenedVortexFile {
                file: Arc::new(vfile),
                file_metadata: Arc::new(DummyFileMetadata),
                storage_schema: Arc::clone(schema),
                sizing_summary,
                dict_slice_coords: Arc::from([]),
                object_meta: ObjectMeta {
                    location: ObjectPath::from(path),
                    last_modified: chrono::Utc::now(),
                    size: bytes.len() as u64,
                    e_tag: None,
                    version: None,
                },
                store: None,
                owner: Arc::downgrade(&owner_cache),
                charged_bytes: 0,
                prepared_index: Arc::new(OnceLock::new()),
                reservation: None,
            })
        };
        let bytes_a = write_bytes("p0_prov/a.vortex", 0);
        let bytes_b = write_bytes("p0_prov/b.vortex", 4_096);
        let files = vec![
            HotFileSource {
                location: "p0_prov/a.vortex".to_owned(),
                size_bytes: bytes_a.len(),
                row_count: Some(4_096),
                event_time: crate::catalog::event_time::EventTimeStatistics::Bounded {
                    min_micros: 0,
                    max_micros: 1_000,
                },
            },
            HotFileSource {
                location: "p0_prov/b.vortex".to_owned(),
                size_bytes: bytes_b.len(),
                row_count: Some(4_096),
                event_time: crate::catalog::event_time::EventTimeStatistics::Bounded {
                    min_micros: 0,
                    max_micros: 1_000,
                },
            },
        ];
        let planned = PlannedFiles {
            kept: files.clone(),
            pre_dropped_bounds: 0,
            footers: vec![
                Some(make_cached("p0_prov/a.vortex", &bytes_a, true)),
                Some(make_cached("p0_prov/b.vortex", &bytes_b, false)),
            ],
        };
        (files, planned)
    }

    /// Demand follows each cardinality key to the table and field it is scanned
    /// from, and names nothing a query merely projects, filters, or aggregates.
    ///
    /// Both tables hold `k`, `v`, and `w`, so a demand carried by bare column
    /// name would leak from one table to the other.
    ///
    /// # Panics
    ///
    /// Panics if a query demands anything but its own keys.
    #[tokio::test]
    async fn hll_demand_names_only_the_scanned_keys_of_each_table() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, false),
            Field::new("v", DataType::Int64, false),
            Field::new("w", DataType::Int64, false),
        ]));
        let ctx = datafusion::prelude::SessionContext::new();
        for table in ["a", "b"] {
            let empty = vec![vec![RecordBatch::new_empty(Arc::clone(&schema))]];
            let table_provider =
                datafusion::datasource::MemTable::try_new(Arc::clone(&schema), empty)
                    .expect("mem table");
            ctx.register_table(table, Arc::new(table_provider))
                .expect("register");
        }
        // Query, then the keys it demands of `a` and of `b`.
        let cases: [(&str, &[&str], &[&str]); 11] = [
            ("SELECT k, v FROM a WHERE w > 1 ORDER BY v", &[], &[]),
            ("SELECT k, MAX(v), SUM(w) FROM a GROUP BY k", &["k"], &[]),
            ("SELECT COUNT(DISTINCT v), MAX(w) FROM a", &["v"], &[]),
            ("SELECT DISTINCT v FROM a WHERE k > 1", &["v"], &[]),
            (
                "SELECT a.k, a.v, b.k, b.w FROM a JOIN b ON a.k = b.v",
                &["k"],
                &["v"],
            ),
            (
                "SELECT x.v, y.w FROM a x JOIN a y ON x.k = y.v",
                &["k", "v"],
                &[],
            ),
            (
                "SELECT v, w, ROW_NUMBER() OVER (PARTITION BY k ORDER BY w) FROM a",
                &["k"],
                &[],
            ),
            (
                "SELECT d, COUNT(*) FROM (SELECT v AS d, k FROM a) GROUP BY d",
                &["v"],
                &[],
            ),
            (
                "SELECT n, COUNT(*) FROM (SELECT k, SUM(v) AS n FROM a GROUP BY k) GROUP BY n",
                &["k"],
                &[],
            ),
            (
                "SELECT u, MAX(p) FROM (SELECT k AS u, v AS p FROM a UNION ALL SELECT w, k FROM b) GROUP BY u",
                &["k"],
                &["w"],
            ),
            (
                "SELECT v FROM a WHERE k IN (SELECT w FROM b WHERE v > 1)",
                &["k"],
                &["w"],
            ),
        ];
        for (sql, of_a, of_b) in cases {
            let plan = ctx
                .sql(sql)
                .await
                .expect("plan")
                .into_optimized_plan()
                .expect("optimize");
            for (table, expected) in [("a", of_a), ("b", of_b)] {
                let demand = OwnedHllUnionDemand::from_logical_plan(&plan, |scan| {
                    scan.table_name.table() == table
                });
                let mut names = match demand {
                    OwnedHllUnionDemand::None => Vec::new(),
                    OwnedHllUnionDemand::Columns(names) => names,
                    OwnedHllUnionDemand::AllProjected => panic!("{sql}: demands everything"),
                };
                names.sort();
                assert_eq!(names, expected, "{sql}: keys of {table}");
            }
        }
    }

    /// A failing register read surfaces from a grouped demand, while an
    /// extrema demand never issues it.
    ///
    /// # Panics
    ///
    /// Panics if extrema touch the failing source, or a grouped demand hides
    /// its error.
    #[tokio::test]
    async fn exact_persisted_statistics_propagates_genuine_hll_read_error() {
        let schema = Arc::new(Schema::new(vec![Field::new("k", DataType::Int64, false)]));
        let (files, planned) = build_two_file_hll_fixture(&schema);
        // 1. Extrema-only logical plan (`SELECT MIN(k), MAX(k) FROM t`) derives
        //    `OwnedHllUnionDemand::None` and reads ZERO HLL segments even when
        //    the underlying segment source fails every request, while preserving
        //    exact multi-file min/max and row count.
        let ctx = datafusion::prelude::SessionContext::new();
        let mem_table = datafusion::datasource::MemTable::try_new(
            Arc::clone(&schema),
            vec![vec![RecordBatch::new_empty(Arc::clone(&schema))]],
        )
        .expect("mem table");
        ctx.register_table("t", Arc::new(mem_table))
            .expect("register");
        let extrema_lp = ctx
            .state()
            .create_logical_plan("SELECT MIN(k), MAX(k) FROM t")
            .await
            .expect("extrema plan");
        assert_eq!(
            OwnedHllUnionDemand::from_logical_plan(&extrema_lp, |_| true),
            OwnedHllUnionDemand::None
        );
        let (extrema_stats, _) = exact_persisted_statistics_and_top_q16(
            &files,
            &planned,
            &[],
            &schema,
            crate::vortex::evidence::HllUnionDemand::None,
        )
        .await
        .expect("extrema-only demand must not read HLL segments")
        .expect("exact footer stats");
        assert_eq!(
            extrema_stats.num_rows,
            datafusion::common::stats::Precision::Exact(8_192)
        );
        assert_eq!(
            extrema_stats.column_statistics[0].min_value,
            datafusion::common::stats::Precision::Exact(datafusion::scalar::ScalarValue::Int64(
                Some(0)
            ))
        );
        assert_eq!(
            extrema_stats.column_statistics[0].max_value,
            datafusion::common::stats::Precision::Exact(datafusion::scalar::ScalarValue::Int64(
                Some(8_191)
            ))
        );

        // 2. Grouped logical plan (`SELECT k, COUNT(*) FROM t GROUP BY k`)
        //    demands HLL for `k`, so genuine HLL read failure propagates.
        let grouped_lp = ctx
            .state()
            .create_logical_plan("SELECT k, COUNT(*) FROM t GROUP BY k")
            .await
            .expect("grouped plan");
        assert_eq!(
            OwnedHllUnionDemand::from_logical_plan(&grouped_lp, |_| true),
            OwnedHllUnionDemand::Columns(vec!["k".to_owned()])
        );
        let err = exact_persisted_statistics_and_top_q16(
            &files,
            &planned,
            &[],
            &schema,
            crate::vortex::evidence::HllUnionDemand::Columns(&["k"]),
        )
        .await
        .expect_err("genuine HLL segment error must propagate out of provider helper");
        let df_err = DataFusionError::External(Box::new(err));
        assert!(
            df_err.to_string().contains("injected storage read failure"),
            "unexpected error: {df_err}"
        );
    }
}
