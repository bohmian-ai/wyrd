//! [`FusedDictGroupExec`]: single-column string / dictionary-derived grouped
//! aggregate operator over prepared Vortex code tiles.
//!
//! Executes across bounded parallel `MorselScheduler` + `tokio::task::JoinSet`
//! workers (`W = target_partitions.max(1)`), where each worker owns its own
//! [`DictGroupAccumulator`], [`RetainedDictState`] (`(cnt, touched)` retained
//! across consecutive spans sharing the same dictionary identity), reusable
//! `<= 1,024`-code [`CodeTileScratch`], and query-owned [`FusedReservation`].
//! Large cross-worker merges run in parallel via radix partitioning on cached
//! 64-bit hashes without re-hashing strings, and an optional `top_k_bound`
//! selects winning groups before materializing output Arrow strings.
//!
//! When [`super::work_diagnostics_enabled`] is `false`, zero work-diagnostic
//! counter state is allocated or registered on the operator's `MetricsSet`.

use std::collections::HashMap;
use std::fmt::{self, Debug, Formatter};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use arrow::datatypes::{DataType, FieldRef, SchemaRef};
use arrow::record_batch::RecordBatch;
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::datasource::listing::{FileRange, PartitionedFile};
use datafusion::datasource::physical_plan::{FileGroup, FileScanConfig};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::TaskContext;
use datafusion::execution::memory_pool::MemoryLimit;
use datafusion::physical_expr::{EquivalenceProperties, PhysicalExpr};
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::metrics::{
    BaselineMetrics, ExecutionPlanMetricsSet, MetricBuilder, MetricsSet,
};
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
    SendableRecordBatchStream,
};
use futures_util::{Stream, StreamExt as _};
use object_store::ObjectStore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use vortex::array::VortexSessionExecute as _;
use vortex::encodings::fastlanes::PrimitiveTileScratch;
use vortex_datafusion::{VortexAccessPlan, VortexScanBatch, VortexSource};

use super::dictionary::countwalk::{
    DictGroupAccumulator, DictGroupAggKind, DictHavingCountFloor, DictIdentity, DictTopKSpec,
    DictValuesSlice, EmitBatchOpts, MergeSlotRemapScratch,
};
use super::dictionary::{
    CodeTileScratch, DictFlushCtx, DictScanBatchCtx, DictWorkDiagnosticCounts, RetainedDictState,
    consume_dict_scan_batch,
};
use super::memory::{
    CancelOnDropGuard, FusedReservation, RetainedBatchStream, RetainedBatches,
    abort_and_drain_join_set,
};
use super::scan::MIN_SCRATCH_RESERVATION_BYTES;
use super::spec::AggregateOutputMode;
use super::{
    CODE_DOMAIN_ROWS_METRIC, DEFERRED_MATERIALIZATIONS_METRIC, FULL_STRING_FALLBACK_ROWS_METRIC,
    work_diagnostics_enabled,
};
use crate::oracle::profile::{
    BYTES_READ_METRIC, FILES_OPENED_METRIC, GENERIC_DECODE_SPANS_METRIC, SCANS_BUILT_METRIC,
    SEGMENTS_SCANNED_METRIC,
};
use crate::oracle::vortex_engine::morsel::{
    Morsel, MorselScheduler, RunningClaim, file_scanned_bytes,
};
use crate::oracle::vortex_scan::prepared_lanes::df_vortex_err;

/// Minimum total cross-worker group count required to trigger parallel
/// radix-partitioned merging by cached 64-bit hash.
const PARALLEL_MERGE_THRESHOLD: usize = 16_384;

/// Test-only counters tracking Top-K partition count, candidate pruning,
/// boundary tie decodes, and compressed restart block spans.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct TopKRenderMetrics {
    /// Number of radix partitions executed.
    pub(crate) radix_partitions: AtomicUsize,
    /// Candidates skipped by the shared global count floor.
    pub(crate) globally_eliminated_candidates: AtomicUsize,
    /// Eliminated candidates that triggered payload rendering (expected `0`).
    pub(crate) eliminated_output_renderings: AtomicUsize,
    /// Surviving output rows whose string payload was materialized.
    pub(crate) output_payload_renderings: AtomicUsize,
    /// Boundary-tied candidates decoded solely for lexical tie comparison.
    pub(crate) tie_comparison_decodes: AtomicUsize,
    /// Maximum entries decoded from any front-coded restart block.
    pub(crate) max_compressed_restart_entries: AtomicUsize,
}

/// Execution-local test instrumentation attached to [`FusedDictGroupExec`] to
/// prove deterministic worker overlap, exact bounded worker spawning, and
/// in-flight cancellation settlement without global mutable state.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct DictExecTestHooks {
    /// Optional barrier awaited by spawned workers after reserving scratch so
    /// tests can deterministically prove true concurrent overlap or trigger
    /// in-flight cancellation while sibling workers hold admitted memory.
    pub(crate) worker_barrier: Option<Arc<tokio::sync::Barrier>>,
    /// Exact number of workers spawned for this execution.
    pub(crate) spawned_workers: Arc<AtomicUsize>,
    /// Exact number of workers that actively processed at least one scan batch.
    pub(crate) active_workers: Arc<AtomicUsize>,
    /// Optional cancellation token injected directly into the execution for
    /// in-flight cancellation settlement tests.
    pub(crate) cancel_override: Option<CancellationToken>,
    /// Execution-local late Top-K candidate reduction and string rendering
    /// counters.
    pub(crate) compact_render_metrics: Arc<TopKRenderMetrics>,
}

/// Immutable physical specification of one [`FusedDictGroupExec`].
#[derive(Clone)]
pub(crate) struct FusedDictGroupSpec {
    /// Underlying DataFusion file scan configuration.
    pub(crate) file_scan_config: FileScanConfig,
    /// Underlying Vortex file source carrying session, caches, and predicate.
    pub(crate) vortex_source: Arc<VortexSource>,
    /// Column index into the raw `DataSourceExec` output schema for the grouped
    /// source string/binary column.
    pub(crate) source_scan_col: usize,
    /// Arrow field metadata for [`Self::source_scan_col`].
    pub(crate) source_field: FieldRef,
    /// Optional single-column `GROUP BY` transform rewritten to reference
    /// `Column(0)` of a 1-column schema containing [`Self::source_field`].
    /// `None` means direct grouping by `source_scan_col`.
    pub(crate) key_expr: Option<Arc<dyn PhysicalExpr>>,
    /// Exact Arrow output [`DataType`] of the group key column.
    pub(crate) key_output_type: DataType,
    /// Ordered grouped aggregates matching [`Self::output_schema`] columns `1..`.
    pub(crate) aggs: Vec<DictGroupAggKind>,
    /// Output emission mode (`Single`, `Partial`, or `Final`).
    pub(crate) output_mode: AggregateOutputMode,
    /// Exact Arrow output schema emitted by this operator.
    pub(crate) output_schema: SchemaRef,
    /// Whether `vortex_source` carries a pushed-down filter predicate.
    pub(crate) has_filter: bool,
}

/// Fused dictionary-domain grouped aggregate physical operator over
/// [`VortexSource`].
///
/// Drives bounded parallel `MorselScheduler` + `JoinSet` workers with
/// worker-retained Pass-1 prepared `<= 1,024`-code front-light counting,
/// Pass-2 live-code countwalk transforms (`LOWER`, `UPPER`, `CAST`, etc.),
/// deferred `MIN`/`MAX` over sorted [`crate::storage::file_cache::FlatDict`]s,
/// cached-hash cross-worker merging (radix-parallelized when large), and
/// optional pre-materialization count Top-K selection.
pub(crate) struct FusedDictGroupExec {
    /// Immutable physical specification for this grouped aggregate.
    spec: Arc<FusedDictGroupSpec>,
    /// Optional typed count-descending Top-K contract pushed from an enclosing
    /// `SortExec(ORDER BY count DESC, fetch = limit + offset)`. Applied ONLY
    /// when `output_mode != Partial`.
    top_k: Option<DictTopKSpec>,
    /// Optional `HAVING COUNT(*) >= min_count` lower bound pushed from an
    /// enclosing `FilterExec`. Applied ONLY when `output_mode != Partial` so
    /// pruned groups never materialize output keys or deferred extrema.
    having_count_floor: Option<DictHavingCountFloor>,
    /// DataFusion physical plan properties.
    properties: Arc<PlanProperties>,
    /// Per-execution metrics registry.
    metrics: ExecutionPlanMetricsSet,
    /// Optional unexecuted original child subtree retained ONLY when fused on a
    /// distributed Oracle worker so `datafusion-distributed` pre-order stage
    /// metric folding matches the serialized stage plan node count.
    metric_topology_child: Option<Arc<dyn ExecutionPlan>>,
    /// Optional execution-local test hooks for concurrency and cancellation proofs.
    #[cfg(test)]
    test_hooks: Option<DictExecTestHooks>,
}

impl FusedDictGroupExec {
    /// Constructs a new [`FusedDictGroupExec`] from `spec`.
    #[must_use]
    pub(crate) fn from_spec(spec: FusedDictGroupSpec) -> Self {
        let partition_count = match spec.output_mode {
            AggregateOutputMode::Partial => spec.file_scan_config.file_groups.len().max(1),
            AggregateOutputMode::Single | AggregateOutputMode::Final => 1,
        };
        let properties = Arc::new(PlanProperties::new(
            EquivalenceProperties::new(Arc::clone(&spec.output_schema)),
            Partitioning::UnknownPartitioning(partition_count),
            EmissionType::Final,
            Boundedness::Bounded,
        ));
        Self {
            spec: Arc::new(spec),
            top_k: None,
            having_count_floor: None,
            properties,
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: None,
            #[cfg(test)]
            test_hooks: None,
        }
    }

    /// Configures an optional typed count-descending Top-K contract so [`Self`]
    /// selects the winning `<= limit` groups in exact `(count DESC, key_tie_break)`
    /// order before materializing output Arrow strings.
    ///
    /// Ignored when `output_mode == AggregateOutputMode::Partial`.
    #[must_use]
    pub(crate) fn with_top_k(mut self, top_k: Option<DictTopKSpec>) -> Self {
        self.top_k = top_k;
        self
    }

    /// Configures an optional `HAVING COUNT(*) >= min_count` lower bound so
    /// [`Self`] filters out non-qualifying groups after final merging and
    /// before materializing output keys or deferred `MIN`/`MAX` extrema.
    ///
    /// Ignored when `output_mode == AggregateOutputMode::Partial`.
    #[must_use]
    pub(crate) fn with_having_count_floor(
        mut self,
        having_count_floor: Option<DictHavingCountFloor>,
    ) -> Self {
        self.having_count_floor = having_count_floor;
        self
    }

    /// Returns the configured optional count-descending Top-K contract.
    #[inline]
    #[must_use]
    pub(crate) const fn top_k(&self) -> Option<DictTopKSpec> {
        self.top_k
    }

    /// Returns the configured optional `HAVING COUNT(*) >= min_count` floor.
    #[inline]
    #[must_use]
    pub(crate) const fn having_count_floor(&self) -> Option<DictHavingCountFloor> {
        self.having_count_floor
    }

    /// Returns a reference to the immutable specification of this operator.
    #[inline]
    #[must_use]
    pub(crate) const fn spec(&self) -> &Arc<FusedDictGroupSpec> {
        &self.spec
    }

    /// Clones this operator with a new [`DictTopKSpec`] while reusing the
    /// underlying [`Arc<FusedDictGroupSpec>`] and plan properties.
    #[must_use]
    pub(crate) fn with_top_k_cloned(&self, top_k: Option<DictTopKSpec>) -> Self {
        Self {
            spec: Arc::clone(&self.spec),
            top_k,
            having_count_floor: self.having_count_floor,
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: self.metric_topology_child.clone(),
            #[cfg(test)]
            test_hooks: self.test_hooks.clone(),
        }
    }

    /// Attaches execution-local test hooks for deterministic worker-overlap and
    /// cancellation-settlement proofs.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_test_hooks(mut self, hooks: DictExecTestHooks) -> Self {
        self.test_hooks = Some(hooks);
        self
    }

    /// Retains the original unexecuted child subtree solely to preserve the
    /// pre-order node count for `datafusion-distributed` stage metric folding.
    #[must_use]
    pub(crate) fn with_metric_topology_child(mut self, child: Arc<dyn ExecutionPlan>) -> Self {
        self.metric_topology_child = Some(child);
        self
    }

    /// Returns the underlying [`FileScanConfig`] for
    /// [`crate::oracle::exec::OracleQueryScanStats`].
    #[inline]
    #[must_use]
    pub(crate) fn file_scan_config(&self) -> &FileScanConfig {
        &self.spec.file_scan_config
    }

    /// Returns the underlying [`VortexSource`] for physical-plan cache
    /// inspection, attempt-context binding, and in-memory rebinding.
    #[inline]
    #[must_use]
    pub(crate) fn vortex_source(&self) -> &VortexSource {
        self.spec.vortex_source.as_ref()
    }

    /// Rebinds this operator for a fresh query execution with a newly bound
    /// tenant [`VortexSource`] and an empty metrics registry.
    #[must_use]
    pub(crate) fn rebind_vortex_source(&self, bound: Arc<VortexSource>) -> Arc<Self> {
        let mut spec = (*self.spec).clone();
        spec.file_scan_config.file_source =
            Arc::clone(&bound) as Arc<dyn datafusion::datasource::physical_plan::FileSource>;
        spec.vortex_source = bound;
        let exec = Self {
            spec: Arc::new(spec),
            top_k: None,
            having_count_floor: None,
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: self.metric_topology_child.clone(),
            #[cfg(test)]
            test_hooks: self.test_hooks.clone(),
        };
        Arc::new(
            exec.with_top_k(self.top_k())
                .with_having_count_floor(self.having_count_floor()),
        )
    }
}

impl Debug for FusedDictGroupExec {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("FusedDictGroupExec")
            .field("mode", &self.spec.output_mode)
            .field("source_col", &self.spec.source_field.name())
            .field("has_key_expr", &self.spec.key_expr.is_some())
            .field("aggs", &self.spec.aggs.len())
            .field("has_filter", &self.spec.has_filter)
            .field("top_k", &self.top_k)
            .field("having_count_floor", &self.having_count_floor)
            .finish_non_exhaustive()
    }
}

impl DisplayAs for FusedDictGroupExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "FusedDictGroupExec: mode={:?}, col={}, key_expr={}, aggs={}, filter={}",
            self.spec.output_mode,
            self.spec.source_field.name(),
            self.spec.key_expr.is_some(),
            self.spec.aggs.len(),
            self.spec.has_filter,
        )?;
        if let Some(top_k) = self.top_k {
            write!(f, ", top_k_limit={}", top_k.limit)?;
        }
        if let Some(floor) = self.having_count_floor {
            write!(f, ", having_min_count={}", floor.min_count)?;
        }
        Ok(())
    }
}

impl ExecutionPlan for FusedDictGroupExec {
    fn name(&self) -> &'static str {
        "FusedDictGroupExec"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn apply_expressions(
        &self,
        f: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> DataFusionResult<TreeNodeRecursion>,
    ) -> DataFusionResult<TreeNodeRecursion> {
        if let Some(expr) = &self.spec.key_expr {
            return f(expr);
        }
        Ok(TreeNodeRecursion::Continue)
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        self.metric_topology_child.as_ref().into_iter().collect()
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        let metric_topology_child = match (self.metric_topology_child.is_some(), children.len()) {
            (false, 0) => None,
            (true, 1) => Some(children.into_iter().next().expect("length checked to be 1")),
            (expected_child, actual) => {
                let expected = usize::from(expected_child);
                return Err(DataFusionError::Internal(format!(
                    "FusedDictGroupExec expected {expected} children, got {actual}"
                )));
            }
        };
        Ok(Arc::new(Self {
            spec: Arc::clone(&self.spec),
            top_k: self.top_k,
            having_count_floor: self.having_count_floor,
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child,
            #[cfg(test)]
            test_hooks: self.test_hooks.clone(),
        }))
    }

    fn reset_state(self: Arc<Self>) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self {
            spec: Arc::clone(&self.spec),
            top_k: self.top_k,
            having_count_floor: self.having_count_floor,
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: self.metric_topology_child.clone(),
            #[cfg(test)]
            test_hooks: self.test_hooks.clone(),
        }))
    }

    fn metrics(&self) -> Option<MetricsSet> {
        Some(self.metrics.clone_inner())
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> DataFusionResult<SendableRecordBatchStream> {
        let partition_count = self.properties.partitioning.partition_count();
        if partition >= partition_count {
            return Err(DataFusionError::Internal(format!(
                "FusedDictGroupExec partition {partition} out of bounds for {partition_count} partitions"
            )));
        }

        let spec = Arc::clone(&self.spec);
        let top_k = self.top_k;
        let having_count_floor = self.having_count_floor;
        #[cfg(test)]
        let test_hooks = self.test_hooks.clone();
        let schema = Arc::clone(&spec.output_schema);
        let baseline = BaselineMetrics::new(&self.metrics, partition);
        let partition_filter =
            (spec.output_mode == AggregateOutputMode::Partial).then_some(partition);

        // Allocate REQ-011 work-diagnostic counters ONLY when explicitly opted
        // in via `WYRD_ORACLE_WORK_DIAGNOSTICS=1` (or scoped test capture).
        let diag_enabled = work_diagnostics_enabled();
        let work_diag = diag_enabled.then(|| DictWorkDiagnosticCounts {
            code_domain_rows: MetricBuilder::new(&self.metrics)
                .counter(CODE_DOMAIN_ROWS_METRIC, partition),
            deferred_materializations: MetricBuilder::new(&self.metrics)
                .counter(DEFERRED_MATERIALIZATIONS_METRIC, partition),
            full_string_fallback_rows: MetricBuilder::new(&self.metrics)
                .counter(FULL_STRING_FALLBACK_ROWS_METRIC, partition),
        });
        if diag_enabled {
            let _ =
                MetricBuilder::new(&self.metrics).counter(GENERIC_DECODE_SPANS_METRIC, partition);
        }
        let substrate = DictGroupSubstrateMetrics {
            files_opened: MetricBuilder::new(&self.metrics).counter(FILES_OPENED_METRIC, partition),
            scans_built: MetricBuilder::new(&self.metrics).counter(SCANS_BUILT_METRIC, partition),
            segments_scanned: MetricBuilder::new(&self.metrics)
                .counter(SEGMENTS_SCANNED_METRIC, partition),
            bytes_read: MetricBuilder::new(&self.metrics).counter(BYTES_READ_METRIC, partition),
            input_rows: MetricBuilder::new(&self.metrics).counter("input_rows", partition),
        };

        let fut = async move {
            let _timer = baseline.elapsed_compute().timer();
            let retained = execute_dict_group_scan(DictGroupScanCtx {
                spec,
                context,
                partition_filter,
                top_k,
                having_count_floor,
                work_diag,
                substrate,
                #[cfg(test)]
                test_hooks,
            })
            .await?;
            let total_rows = retained.total_rows();
            baseline.record_output(total_rows);
            Ok(retained)
        };

        Ok(Box::pin(RetainedBatchStream::new(schema, fut)))
    }
}

/// Process-wide monotonic counter of physical Vortex scans built by
/// [`FusedDictGroupExec`] workers across passes.
static GROUPED_EXEC_SCANS_BUILT: AtomicU64 = AtomicU64::new(0);

/// Returns the cumulative number of physical Vortex scans built by
/// [`FusedDictGroupExec`] workers.
#[cfg(test)]
#[must_use]
pub(crate) fn grouped_exec_scans_built_count() -> u64 {
    GROUPED_EXEC_SCANS_BUILT.load(Ordering::Relaxed)
}

/// Substrate diagnostic counter handles emitted by [`FusedDictGroupExec`].
#[derive(Clone)]
struct DictGroupSubstrateMetrics {
    /// Storage files opened across workers.
    files_opened: datafusion::physical_plan::metrics::Count,
    /// Physical scans built across workers.
    scans_built: datafusion::physical_plan::metrics::Count,
    /// Column segments scanned across workers.
    segments_scanned: datafusion::physical_plan::metrics::Count,
    /// Scheduled storage bytes scanned across workers.
    bytes_read: datafusion::physical_plan::metrics::Count,
    /// Input rows scanned across workers.
    input_rows: datafusion::physical_plan::metrics::Count,
}

/// Worker-local scan counters updated once per physical file open by
/// [`SharedFileScanPool::get_or_open`].
#[derive(Default)]
struct WorkerScanCounts {
    /// Physical files opened by this worker.
    files_opened: usize,
    /// Physical Vortex scans built by this worker.
    scans_built: usize,
    /// Scheduled storage bytes attributed to this worker's opened files.
    bytes_read: usize,
}

/// Returns the exact hashbrown backing-table byte footprint for `entries`
/// `(K, V)` items (`((entries * 8) / 7).next_power_of_two() * (size_of::<(K, V)>() + 1)`).
#[inline]
#[must_use]
fn hashbrown_table_bytes<K, V>(entries: usize) -> usize {
    if entries == 0 {
        return 0;
    }
    let buckets = entries
        .saturating_mul(8)
        .div_ceil(7)
        .next_power_of_two()
        .max(4);
    buckets.saturating_mul(size_of::<(K, V)>().saturating_add(1))
}

/// Returns `true` if and only if `expr` is **proven** independent of file
/// column `(target_idx, target_name)` under `file_schema` using a strict
/// allowlist of known DataFusion [`PhysicalExpr`] nodes.
///
/// Any unknown or opaque expression (including `DynamicFilterPhysicalExpr`,
/// `UnknownColumn`, or custom user expressions) and any out-of-bounds or
/// mismatched column reference returns `false` so callers fall back safely.
fn expr_proven_independent_of_col(
    expr: &Arc<dyn PhysicalExpr>,
    target_idx: usize,
    target_name: &str,
    file_schema: &arrow::datatypes::Schema,
) -> bool {
    use datafusion::physical_expr::ScalarFunctionExpr;
    use datafusion::physical_expr::expressions::{
        BinaryExpr, CaseExpr, CastExpr, Column, InListExpr, IsNotNullExpr, IsNullExpr, LikeExpr,
        Literal, NegativeExpr, NotExpr, TryCastExpr,
    };

    let any = expr.as_ref() as &dyn std::any::Any;
    if let Some(col) = any.downcast_ref::<Column>() {
        let idx = col.index();
        return idx < file_schema.fields().len()
            && idx != target_idx
            && col.name() != target_name
            && file_schema.field(idx).name() == col.name();
    }
    if any.downcast_ref::<Literal>().is_some() {
        return true;
    }
    if let Some(bin) = any.downcast_ref::<BinaryExpr>() {
        return expr_proven_independent_of_col(bin.left(), target_idx, target_name, file_schema)
            && expr_proven_independent_of_col(bin.right(), target_idx, target_name, file_schema);
    }
    if let Some(not) = any.downcast_ref::<NotExpr>() {
        return expr_proven_independent_of_col(not.arg(), target_idx, target_name, file_schema);
    }
    if let Some(is_null) = any.downcast_ref::<IsNullExpr>() {
        return expr_proven_independent_of_col(is_null.arg(), target_idx, target_name, file_schema);
    }
    if let Some(is_not_null) = any.downcast_ref::<IsNotNullExpr>() {
        return expr_proven_independent_of_col(
            is_not_null.arg(),
            target_idx,
            target_name,
            file_schema,
        );
    }
    if let Some(neg) = any.downcast_ref::<NegativeExpr>() {
        return expr_proven_independent_of_col(neg.arg(), target_idx, target_name, file_schema);
    }
    if let Some(cast) = any.downcast_ref::<CastExpr>() {
        return expr_proven_independent_of_col(cast.expr(), target_idx, target_name, file_schema);
    }
    if let Some(try_cast) = any.downcast_ref::<TryCastExpr>() {
        return expr_proven_independent_of_col(
            try_cast.expr(),
            target_idx,
            target_name,
            file_schema,
        );
    }
    if let Some(like) = any.downcast_ref::<LikeExpr>() {
        return expr_proven_independent_of_col(like.expr(), target_idx, target_name, file_schema)
            && expr_proven_independent_of_col(
                like.pattern(),
                target_idx,
                target_name,
                file_schema,
            );
    }
    if let Some(in_list) = any.downcast_ref::<InListExpr>() {
        return expr_proven_independent_of_col(
            in_list.expr(),
            target_idx,
            target_name,
            file_schema,
        ) && in_list.list().iter().all(|item| {
            expr_proven_independent_of_col(item, target_idx, target_name, file_schema)
        });
    }
    if let Some(case) = any.downcast_ref::<CaseExpr>() {
        if let Some(base) = case.expr()
            && !expr_proven_independent_of_col(base, target_idx, target_name, file_schema)
        {
            return false;
        }
        for (when, then) in case.when_then_expr() {
            if !expr_proven_independent_of_col(when, target_idx, target_name, file_schema)
                || !expr_proven_independent_of_col(then, target_idx, target_name, file_schema)
            {
                return false;
            }
        }
        if let Some(else_expr) = case.else_expr()
            && !expr_proven_independent_of_col(else_expr, target_idx, target_name, file_schema)
        {
            return false;
        }
        return true;
    }
    if let Some(sfn) = any.downcast_ref::<ScalarFunctionExpr>() {
        return sfn
            .args()
            .iter()
            .all(|arg| expr_proven_independent_of_col(arg, target_idx, target_name, file_schema));
    }
    // Unknown / opaque expression: refuse fingerprint-only optimization.
    false
}

/// Proven compact front-coded binding mode for single-column grouped execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CompactFrontCodedBinding {
    /// Column is untouched by pushed predicates and stays raw front-coded.
    HashOnly(u32),
    /// Pushed predicates touch the column strictly via emptiness/nullability.
    EmptinessOnly(u32),
}

/// Resolves and validates the file-schema column index of `spec.source_scan_col`
/// for compact front-coded decoding, ensuring no other projected expression reads it.
fn resolve_compact_front_coded_col(
    spec: &FusedDictGroupSpec,
) -> Option<(usize, &arrow::datatypes::Field)> {
    use datafusion::physical_expr::expressions::Column;

    if !spec.file_scan_config.table_partition_cols().is_empty() {
        return None;
    }
    let file_schema = spec.file_scan_config.file_schema();
    let num_file_cols = file_schema.fields().len();
    let proj = spec.file_scan_config.file_source().projection();

    let table_col_idx = match proj {
        None => spec.source_scan_col,
        Some(proj_exprs) => {
            let pexpr = proj_exprs.as_ref().get(spec.source_scan_col)?;
            let col = (pexpr.expr.as_ref() as &dyn std::any::Any).downcast_ref::<Column>()?;
            let idx = col.index();
            if idx >= num_file_cols || file_schema.field(idx).name() != col.name() {
                return None;
            }
            idx
        }
    };
    let field = file_schema.fields().get(table_col_idx)?;
    if !matches!(
        field.data_type(),
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    ) || spec.source_field.data_type() != field.data_type()
    {
        return None;
    }
    if let Some(proj_exprs) = proj {
        for (pos, pexpr) in proj_exprs.as_ref().iter().enumerate() {
            if pos != spec.source_scan_col
                && !expr_proven_independent_of_col(
                    &pexpr.expr,
                    table_col_idx,
                    field.name(),
                    file_schema,
                )
            {
                return None;
            }
        }
    }
    Some((table_col_idx, field))
}

/// Proves whether `spec`'s single string/binary source column can avoid full
/// front-coded `FlatDict` expansion, returning either `HashOnly` or
/// `EmptinessOnly` binding mode for `VortexAttemptContext`.
#[must_use]
pub(crate) fn prove_compact_front_coded_binding(
    spec: &FusedDictGroupSpec,
    allow_derived_and_same_col_aggs: bool,
) -> Option<CompactFrontCodedBinding> {
    if !allow_derived_and_same_col_aggs {
        let plain_counts = spec.key_expr.is_none()
            && spec.aggs.iter().all(|agg| {
                matches!(
                    agg,
                    DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol
                )
            });
        if !plain_counts {
            return None;
        }
    }
    let (table_col_idx, field) = resolve_compact_front_coded_col(spec)?;
    let file_schema = spec.file_scan_config.file_schema();
    let vortex_pred = spec.vortex_source.predicate();
    let source_filter = spec.file_scan_config.file_source().filter();
    if spec.has_filter && vortex_pred.is_none() && source_filter.is_none() {
        return None;
    }
    let converter = crate::oracle::vortex_scan::oracle_expression_converter();
    let mut needs_emptiness = false;
    for pred in vortex_pred.into_iter().chain(source_filter.as_ref()) {
        if !matches!(converter.try_convert(pred, file_schema), Ok(Some(_))) {
            return None;
        }
        if !expr_proven_independent_of_col(pred, table_col_idx, field.name(), file_schema) {
            if allow_derived_and_same_col_aggs
                && crate::oracle::vortex_engine::dict_eval::expr_uses_col_only_for_emptiness_or_nullability(
                    pred,
                    table_col_idx,
                    field.name(),
                )
            {
                needs_emptiness = true;
            } else {
                return None;
            }
        }
    }
    let col_id = field
        .metadata()
        .get(crate::tables::fields::PARQUET_FIELD_ID)
        .and_then(|raw| raw.parse::<u32>().ok())
        .unwrap_or_else(|| u32::try_from(table_col_idx).unwrap_or(u32::MAX));
    Some(if needs_emptiness {
        CompactFrontCodedBinding::EmptinessOnly(col_id)
    } else {
        CompactFrontCodedBinding::HashOnly(col_id)
    })
}

/// Binds any proven compact front-coded mode on `spec.vortex_source` for
/// `FrontLight` (`allow_derived_and_same_col_aggs = false`) or `CountWalk`
/// (`true`), returning `(guard, allow_fingerprint_only)`.
#[must_use]
pub(crate) fn bind_compact_front_coded_guard(
    spec: &FusedDictGroupSpec,
    allow_derived_and_same_col_aggs: bool,
) -> (Option<crate::oracle::vortex_scan::HashOnlyColsGuard>, bool) {
    match prove_compact_front_coded_binding(spec, allow_derived_and_same_col_aggs) {
        Some(CompactFrontCodedBinding::HashOnly(col_id)) => (
            Some(crate::oracle::vortex_scan::scoped_bind_hash_only_cols(
                &spec.vortex_source,
                [col_id],
            )),
            true,
        ),
        Some(CompactFrontCodedBinding::EmptinessOnly(col_id)) => (
            Some(
                crate::oracle::vortex_scan::scoped_bind_hash_only_emptiness_cols(
                    &spec.vortex_source,
                    [col_id],
                ),
            ),
            true,
        ),
        None => (None, false),
    }
}

/// Returns the stable column ID (`PARQUET:field_id` or fallback file-schema
/// column index) of `spec.source_scan_col` when it is **proven** eligible for
/// front-coded fingerprint-only dictionary decoding on the compact Top-K path.
#[cfg(test)]
#[must_use]
pub(crate) fn prove_compact_hash_only_col_id(spec: &FusedDictGroupSpec) -> Option<u32> {
    match prove_compact_front_coded_binding(spec, false) {
        Some(CompactFrontCodedBinding::HashOnly(col_id)) => Some(col_id),
        _ => None,
    }
}

/// Maximum rows per coalesced intra-file `RowRange` morsel claim (`32,768`
/// rows, leaving remaining granules stealable by idle workers).
const GROUPED_CLAIM_MAX_ROWS: u64 = 32_768;

/// Maximum bytes per coalesced intra-file `ByteRange` morsel claim (`8 MiB`).
const GROUPED_CLAIM_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// Minimum known rows in a file before intra-file row-range parallelism splits
/// whole files across multiple workers (`4 * 8,192` zone granules).
const MIN_PARALLEL_INTRA_FILE_ROWS: u64 = 32_768;

/// Cooperative state of a shared scan stream so polling never holds any lock
/// across an `.await` boundary.
enum SharedStreamState {
    /// Stream is idle and ready for the next polling worker.
    Idle(BoxedScanBatchStream),
    /// One worker currently owns the stream while awaiting `Stream::next`.
    Polling,
    /// Stream reached EOF, errored, or was aborted on cancellation.
    Exhausted,
}

/// Shared scan stream synchronized without holding any lock across `.await`.
struct SharedScanStream {
    state: std::sync::Mutex<SharedStreamState>,
    ready: tokio::sync::Notify,
}

impl SharedScanStream {
    /// Wraps `stream` in a cooperative lock-free-across-await shared slot.
    fn new(stream: BoxedScanBatchStream) -> Self {
        Self {
            state: std::sync::Mutex::new(SharedStreamState::Idle(stream)),
            ready: tokio::sync::Notify::new(),
        }
    }
}

/// Drop guard resetting [`SharedStreamState::Polling`] to [`SharedStreamState::Exhausted`]
/// if a polling task is cancelled or dropped mid-await.
struct SharedStreamPollGuard<'a> {
    shared: &'a SharedScanStream,
    armed: bool,
}

impl Drop for SharedStreamPollGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            if let Ok(mut guard) = self.shared.state.lock() {
                *guard = SharedStreamState::Exhausted;
            }
            self.shared.ready.notify_waiters();
        }
    }
}

/// Acquires exclusive ownership of the underlying stream without holding any
/// lock across `.await`, returning `None` once the stream is exhausted.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or internal lock poisoning.
async fn acquire_shared_stream(
    shared: &SharedScanStream,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<Option<BoxedScanBatchStream>> {
    loop {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let notified = shared.ready.notified();
        tokio::pin!(notified);
        {
            let mut guard = shared.state.lock().map_err(|_| {
                DataFusionError::Internal("shared scan stream lock poisoned".to_owned())
            })?;
            match std::mem::replace(&mut *guard, SharedStreamState::Polling) {
                SharedStreamState::Idle(stream) => return Ok(Some(stream)),
                SharedStreamState::Exhausted => {
                    *guard = SharedStreamState::Exhausted;
                    return Ok(None);
                }
                SharedStreamState::Polling => {
                    notified.as_mut().enable();
                }
            }
        }
        match cancel {
            Some(token) => tokio::select! {
                biased;
                () = token.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                () = notified => {}
            },
            None => notified.await,
        }
    }
}

/// Pulls the next [`VortexScanBatch`] from `shared` while honoring cooperative
/// cancellation and never holding any lock across `.await`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or propagates any
/// stream error.
async fn next_shared_scan_batch(
    shared: &SharedScanStream,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<Option<VortexScanBatch>> {
    let Some(mut stream) = acquire_shared_stream(shared, cancel).await? else {
        return Ok(None);
    };
    let mut poll_guard = SharedStreamPollGuard {
        shared,
        armed: true,
    };
    let next_item = match cancel {
        Some(token) => tokio::select! {
            biased;
            () = token.cancelled() => {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            item = stream.next() => item,
        },
        None => stream.next().await,
    };
    {
        let mut guard = shared.state.lock().map_err(|_| {
            DataFusionError::Internal("shared scan stream lock poisoned".to_owned())
        })?;
        match &next_item {
            Some(Ok(_)) => *guard = SharedStreamState::Idle(stream),
            None | Some(Err(_)) => *guard = SharedStreamState::Exhausted,
        }
    }
    poll_guard.armed = false;
    match &next_item {
        Some(Ok(_)) => shared.ready.notify_one(),
        None | Some(Err(_)) => shared.ready.notify_waiters(),
    }
    next_item.transpose()
}

/// Boxed asynchronous stream of [`VortexScanBatch`] items shared across all
/// workers claiming intra-file morsels of the same physical file.
type BoxedScanBatchStream = Pin<Box<dyn Stream<Item = DataFusionResult<VortexScanBatch>> + Send>>;

/// Single-flight per-span scan slot opening ONE coalesced Vortex scan per
/// contiguous file span per pass and distributing batches across all workers
/// claiming intra-file morsels within that span.
struct SharedFileScanSlot {
    /// Original `file_group` index for metrics attribution.
    group_idx: usize,
    /// Exact byte-range start covered by this slot (`0` for whole-file slots).
    span_start: i64,
    /// Exact byte-range exclusive end covered by this slot (`file_size` for
    /// whole-file slots).
    span_end: i64,
    /// Physical file size in bytes (matching `MorselScheduler` coalescing key).
    file_size: u64,
    /// Partition values (matching `MorselScheduler` coalescing key).
    partition_values: Vec<datafusion::scalar::ScalarValue>,
    /// Coalesced [`PartitionedFile`] covering `[span_start..span_end)`.
    coalesced_file: PartitionedFile,
    /// Lazily opened single-flight scan stream guarded without holding any
    /// lock across `.await`, allowing multiple workers to pull batches safely.
    stream: tokio::sync::OnceCell<SharedScanStream>,
}

/// Per-pass registry of [`SharedFileScanSlot`]s keyed by physical file
/// `location` matching [`MorselScheduler::try_new_per_file_reserved`]'s exact
/// cross-group contiguous-range coalescing semantics:
///
/// - Contiguous or overlapping byte [`FileRange`]s for the same physical file
///   (even across different `FileGroup`s) coalesce into ONE slot.
/// - Disconnected byte [`FileRange`]s for the same physical file remain
///   SEPARATE slots so gaps are never scanned.
/// - Files carrying an explicit [`VortexAccessPlan`] bypass range coalescing.
struct SharedFileScanPool {
    /// Per-location list of disjoint coalesced [`SharedFileScanSlot`]s.
    slots_by_location: HashMap<String, Vec<SharedFileScanSlot>>,
}

impl SharedFileScanPool {
    /// Creates an empty [`SharedFileScanPool`] with zero allocations for
    /// single-worker whole-file scans that have no ranges to coalesce.
    #[must_use]
    fn empty() -> Self {
        Self {
            slots_by_location: HashMap::new(),
        }
    }

    /// Returns `true` when `file_scan_config` contains any byte-range splits
    /// or duplicate file paths that benefit from shared-slot coalescing.
    #[must_use]
    fn needs_pooling(file_scan_config: &FileScanConfig) -> bool {
        let mut total_files = 0_usize;
        for fg in &file_scan_config.file_groups {
            for file in fg.files() {
                if file.extensions.get::<VortexAccessPlan>().is_some() {
                    continue;
                }
                if file.range.is_some() {
                    return true;
                }
                total_files = total_files.saturating_add(1);
            }
        }
        if total_files <= 1 {
            return false;
        }
        // Check for duplicate locations across whole-file entries without
        // allocating when the file count is small.
        if total_files <= 16 {
            let mut idx_a = 0_usize;
            for fg_a in &file_scan_config.file_groups {
                for file_a in fg_a.files() {
                    if file_a.extensions.get::<VortexAccessPlan>().is_some() {
                        continue;
                    }
                    let loc_a = file_a.object_meta.location.as_ref();
                    let mut idx_b = 0_usize;
                    for fg_b in &file_scan_config.file_groups {
                        for file_b in fg_b.files() {
                            if file_b.extensions.get::<VortexAccessPlan>().is_some() {
                                continue;
                            }
                            if idx_b > idx_a && file_b.object_meta.location.as_ref() == loc_a {
                                return true;
                            }
                            idx_b = idx_b.saturating_add(1);
                        }
                    }
                    idx_a = idx_a.saturating_add(1);
                }
            }
            return false;
        }
        true
    }

    /// Counts eligible (non-`VortexAccessPlan`) files and estimates their
    /// cloned location + partition payload bytes with zero heap allocations.
    fn count_eligible_payload(file_scan_config: &FileScanConfig) -> (usize, usize) {
        let mut eligible_count = 0_usize;
        let mut owned_payload_bytes = 0_usize;
        for fg in &file_scan_config.file_groups {
            for file in fg.files() {
                if file.extensions.get::<VortexAccessPlan>().is_none() {
                    eligible_count = eligible_count.saturating_add(1);
                    let path_len = file.object_meta.location.as_ref().len();
                    let part_bytes: usize = file
                        .partition_values
                        .iter()
                        .map(datafusion::scalar::ScalarValue::size)
                        .fold(0_usize, usize::saturating_add);
                    owned_payload_bytes = owned_payload_bytes
                        .saturating_add(path_len.saturating_mul(2))
                        .saturating_add(part_bytes.saturating_mul(2));
                }
            }
        }
        (eligible_count, owned_payload_bytes)
    }

    /// Collects and coalesces contiguous or overlapping byte ranges across all
    /// unconsumed `entries` matching `file`'s location, size, and partition
    /// values.
    fn collect_coalesced_ranges(
        entries: &[(usize, &PartitionedFile)],
        indices: Option<&[usize]>,
        idx: usize,
        file: &PartitionedFile,
        consumed: &mut [bool],
    ) -> Vec<(i64, i64)> {
        let file_size = file.object_meta.size;
        let size_i64 = i64::try_from(file_size).unwrap_or(i64::MAX);
        let mut ranges: Vec<(i64, i64)> = Vec::new();
        let mut has_whole = false;
        if let Some(indices) = indices {
            for &entry_idx in indices {
                if consumed[entry_idx] {
                    continue;
                }
                let candidate = entries[entry_idx].1;
                if candidate.object_meta.size == file_size
                    && candidate.partition_values == file.partition_values
                {
                    consumed[entry_idx] = true;
                    match &candidate.range {
                        Some(r) => {
                            let s = r.start.max(0);
                            let e = r.end.min(size_i64);
                            if e > s {
                                ranges.push((s, e));
                            }
                        }
                        None => has_whole = true,
                    }
                }
            }
        } else {
            consumed[idx] = true;
            match &file.range {
                Some(r) => {
                    let s = r.start.max(0);
                    let e = r.end.min(size_i64);
                    if e > s {
                        ranges.push((s, e));
                    }
                }
                None => has_whole = true,
            }
        }

        if has_whole {
            return vec![(0, size_i64)];
        }
        ranges.sort_unstable();
        let mut acc: Vec<(i64, i64)> = Vec::with_capacity(ranges.len());
        for (s, e) in ranges {
            if let Some(last) = acc.last_mut()
                && s <= last.1
            {
                last.1 = last.1.max(e);
            } else {
                acc.push((s, e));
            }
        }
        acc
    }

    /// Builds a per-pass [`SharedFileScanPool`] from `file_scan_config` and
    /// pre-admits its slot storage against `reservation`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `reservation` rejects
    /// the pool's slot metadata footprint.
    fn try_new_reserved(
        file_scan_config: &FileScanConfig,
        reservation: &mut FusedReservation,
    ) -> DataFusionResult<Self> {
        // Zero-allocation pre-counting pass to pre-admit entries, coalescing
        // workspace, and cloned path/partition payload bytes BEFORE allocating.
        let (eligible_count, owned_payload_bytes) = Self::count_eligible_payload(file_scan_config);
        let base_reserved = reservation.reserved();
        let workspace_bytes = eligible_count
            .saturating_mul(size_of::<(usize, &PartitionedFile)>())
            .saturating_add(hashbrown_table_bytes::<&str, Vec<usize>>(eligible_count))
            .saturating_add(eligible_count.saturating_mul(size_of::<usize>()))
            .saturating_add(eligible_count)
            .saturating_add(eligible_count.saturating_mul(size_of::<(i64, i64)>()));
        let retained_bytes =
            hashbrown_table_bytes::<String, Vec<SharedFileScanSlot>>(eligible_count)
                .saturating_add(eligible_count.saturating_mul(size_of::<SharedFileScanSlot>()))
                .saturating_add(owned_payload_bytes);
        reservation.sync_exact(
            base_reserved
                .saturating_add(retained_bytes)
                .saturating_add(workspace_bytes),
        )?;

        let mut entries: Vec<(usize, &PartitionedFile)> = Vec::with_capacity(eligible_count);
        for (group_idx, fg) in file_scan_config.file_groups.iter().enumerate() {
            for file in fg.files() {
                if file.extensions.get::<VortexAccessPlan>().is_none() {
                    entries.push((group_idx, file));
                }
            }
        }

        let mut by_location: HashMap<&str, Vec<usize>> = HashMap::with_capacity(eligible_count);
        for (idx, (_, file)) in entries.iter().enumerate() {
            let loc_entries = by_location
                .entry(file.object_meta.location.as_ref())
                .or_default();
            loc_entries.try_reserve_exact(1).map_err(|err| {
                DataFusionError::ResourcesExhausted(format!(
                    "failed to reserve exact location index entry: {err}"
                ))
            })?;
            loc_entries.push(idx);
        }

        let mut slots_by_location: HashMap<String, Vec<SharedFileScanSlot>> =
            HashMap::with_capacity(by_location.len());
        let mut consumed = vec![false; entries.len()];

        for (idx, &(group_idx, file)) in entries.iter().enumerate() {
            if consumed[idx] {
                continue;
            }
            let loc = file.object_meta.location.as_ref();
            let file_size = file.object_meta.size;
            let size_i64 = i64::try_from(file_size).unwrap_or(i64::MAX);
            let merged = Self::collect_coalesced_ranges(
                &entries,
                by_location.get(loc).map(Vec::as_slice),
                idx,
                file,
                &mut consumed,
            );

            let loc_slots = slots_by_location.entry(loc.to_owned()).or_default();
            loc_slots.try_reserve_exact(merged.len()).map_err(|err| {
                DataFusionError::ResourcesExhausted(format!(
                    "failed to reserve exact scan slot vector: {err}"
                ))
            })?;
            for (s, e) in merged {
                let mut coalesced = file.clone();
                coalesced.range = if s == 0 && e >= size_i64 {
                    None
                } else {
                    Some(FileRange { start: s, end: e })
                };
                loc_slots.push(SharedFileScanSlot {
                    group_idx,
                    span_start: s,
                    span_end: e,
                    file_size,
                    partition_values: file.partition_values.clone(),
                    coalesced_file: coalesced,
                    stream: tokio::sync::OnceCell::new(),
                });
            }
        }
        drop(consumed);
        drop(by_location);
        drop(entries);
        let actual_slot_bytes: usize = slots_by_location
            .values()
            .map(|v| v.capacity().saturating_mul(size_of::<SharedFileScanSlot>()))
            .sum();
        let actual_retained =
            hashbrown_table_bytes::<String, Vec<SharedFileScanSlot>>(slots_by_location.capacity())
                .saturating_add(actual_slot_bytes)
                .saturating_add(owned_payload_bytes);
        let _ = reservation.sync_exact(base_reserved.saturating_add(actual_retained));
        Ok(Self { slots_by_location })
    }

    /// Returns the total number of distinct coalesced scan slots held by this
    /// pool (used in unit tests to verify cross-group coalescing and
    /// disconnected-range preservation).
    #[cfg(test)]
    #[must_use]
    fn slot_count(&self) -> usize {
        self.slots_by_location.values().map(Vec::len).sum()
    }

    /// Returns the shared scan stream for the coalesced slot containing
    /// `morsel`'s exact byte range, opening that slot's Vortex scan at most
    /// once across all workers and crediting `counts` only to the single worker
    /// that opens it.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates
    /// any Vortex open error.
    async fn get_or_open<'a>(
        &'a self,
        morsel: &Morsel,
        vortex_source: &VortexSource,
        object_store: &Arc<dyn ObjectStore>,
        file_scan_config: &FileScanConfig,
        cancel: Option<&CancellationToken>,
        counts: &mut WorkerScanCounts,
    ) -> DataFusionResult<Option<&'a SharedScanStream>> {
        if morsel.file.extensions.get::<VortexAccessPlan>().is_some() {
            return Ok(None);
        }
        let loc = morsel.file.object_meta.location.as_ref();
        let Some(slots) = self.slots_by_location.get(loc) else {
            return Ok(None);
        };
        let file_size = morsel.file.object_meta.size;
        let size_i64 = i64::try_from(file_size).unwrap_or(i64::MAX);
        let (m_start, m_end) = match &morsel.file.range {
            Some(r) => (r.start.max(0), r.end.min(size_i64)),
            None => (0, size_i64),
        };
        let Some(slot) = slots.iter().find(|s| {
            s.file_size == file_size
                && s.partition_values == morsel.file.partition_values
                && s.span_start <= m_start
                && m_end <= s.span_end
        }) else {
            return Ok(None);
        };
        let mut opened_here = false;
        let shared_stream = slot
            .stream
            .get_or_try_init(|| async {
                let open_fut = vortex_source.open_scan_batches(
                    Arc::clone(object_store),
                    file_scan_config,
                    slot.group_idx,
                    slot.coalesced_file.clone(),
                )?;
                let batch_stream = match cancel {
                    Some(token) => tokio::select! {
                        biased;
                        () = token.cancelled() => {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        res = open_fut => res?,
                    },
                    None => open_fut.await?,
                };
                opened_here = true;
                Ok::<_, DataFusionError>(SharedScanStream::new(batch_stream))
            })
            .await?;
        if opened_here {
            counts.files_opened = counts.files_opened.saturating_add(1);
            counts.scans_built = counts.scans_built.saturating_add(1);
            counts.bytes_read = counts
                .bytes_read
                .saturating_add(file_scanned_bytes(&slot.coalesced_file));
        }
        Ok(Some(shared_stream))
    }
}

/// Resolves known row count for `file` from
/// [`crate::oracle::vortex_engine::morsel::planned_file_rows`], else (only for
/// an unplanned whole file) already-cached opened Vortex file metadata,
/// without IO.
fn resolve_known_file_rows(
    file: &PartitionedFile,
    vortex_source: &VortexSource,
    object_store: &Arc<dyn ObjectStore>,
) -> Option<u64> {
    if let Some(rows) = crate::oracle::vortex_engine::morsel::planned_file_rows(file) {
        return Some(rows);
    }
    let planned = file
        .extensions
        .get::<VortexAccessPlan>()
        .is_some_and(|p| p.selection().is_some());
    if planned || file.range.is_some() {
        return None;
    }
    crate::oracle::vortex_scan::lookup_cached_opened_vortex_file(
        vortex_source.vortex_session(),
        object_store,
        file,
    )
    .map(|cached| cached.file().row_count())
}

/// Returns `true` when `filtered_config` benefits from independent intra-file
/// row-range parallel scans instead of coalesced [`SharedFileScanPool`] streams.
fn is_parallel_row_range_eligible(
    filtered_config: &FileScanConfig,
    vortex_source: &VortexSource,
    object_store: &Arc<dyn ObjectStore>,
    target_partitions: usize,
) -> bool {
    if target_partitions <= 1 {
        return false;
    }
    let mut total_files = 0_usize;
    let mut total_bytes = 0_u64;
    let mut max_file_rows = 0_u64;
    let mut any_rows_known = false;
    for fg in &filtered_config.file_groups {
        for file in fg.files() {
            if file.range.is_some() {
                return false;
            }
            if let Some(plan) = file.extensions.get::<VortexAccessPlan>()
                && plan.selection().is_some()
                && plan.row_ranges().is_none()
            {
                return false;
            }
            total_files = total_files.saturating_add(1);
            total_bytes = total_bytes.saturating_add(file.object_meta.size);
            if let Some(rows) = resolve_known_file_rows(file, vortex_source, object_store) {
                any_rows_known = true;
                max_file_rows = max_file_rows.max(rows);
            }
        }
    }
    if total_files == 0 || total_files >= target_partitions {
        return false;
    }
    max_file_rows >= MIN_PARALLEL_INTRA_FILE_ROWS
        || (total_files == 1 && !any_rows_known && total_bytes >= 1024 * 1024)
}

/// Computes an adaptive worker budget bounded by `target_partitions`, input
/// work volume, and available memory-pool headroom.
fn choose_adaptive_scan_workers(
    filtered_config: &FileScanConfig,
    vortex_source: &VortexSource,
    object_store: &Arc<dyn ObjectStore>,
    target_partitions: usize,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    per_worker_min_bytes: usize,
    parallel_row_range: bool,
) -> usize {
    let target = target_partitions.max(1);
    let mut total_files = 0_usize;
    let mut total_bytes = 0_u64;
    let mut total_known_rows = 0_u64;
    let mut any_rows_known = false;
    let mut any_byte_split = false;
    for fg in &filtered_config.file_groups {
        for file in fg.files() {
            total_files = total_files.saturating_add(1);
            total_bytes = total_bytes.saturating_add(file.object_meta.size);
            if file.range.is_some() {
                any_byte_split = true;
            }
            if let Some(rows) = resolve_known_file_rows(file, vortex_source, object_store) {
                any_rows_known = true;
                total_known_rows = total_known_rows.saturating_add(rows);
            }
        }
    }
    let work_cap = if parallel_row_range {
        let work_units = if any_rows_known {
            (total_known_rows / 16_384).max(total_files as u64)
        } else {
            (total_bytes / (256 * 1024)).max(total_files as u64)
        };
        usize::try_from(work_units.max(1)).unwrap_or(usize::MAX)
    } else if any_rows_known && total_known_rows <= 16_384 && !any_byte_split {
        total_files.max(1)
    } else {
        target
    };
    let mem_cap = match pool.memory_limit() {
        MemoryLimit::Finite(limit) => {
            let avail = limit.saturating_sub(pool.reserved());
            (avail / per_worker_min_bytes.max(1)).max(1)
        }
        MemoryLimit::Infinite | MemoryLimit::Unknown => target,
    };
    target.min(work_cap).min(mem_cap).max(1)
}

/// Initial worker seed assignment for either independent parallel row-range
/// execution (`Claim`) or per-file / pooled morsel execution (`Morsel`).
enum GroupedWorkerSeed {
    Claim(RunningClaim),
    Morsel(Box<Morsel>),
}

/// Prepared scan scheduler, optional shared pool, and worker seed assignments.
struct PreparedGroupedScan {
    scheduler: Arc<MorselScheduler>,
    scan_pool: Arc<SharedFileScanPool>,
    seeds: Vec<(usize, GroupedWorkerSeed)>,
    parallel_row_range: bool,
    reservation: FusedReservation,
}

impl PreparedGroupedScan {
    /// Reserves scheduler/pool metadata and pre-claims worker seeds.
    ///
    /// # Errors
    ///
    /// Propagates [`DataFusionError::ResourcesExhausted`] if `pool` refuses
    /// scheduler or scan-pool pre-admission.
    fn try_new(
        filtered_config: &FileScanConfig,
        vortex_source: &VortexSource,
        object_store: &Arc<dyn ObjectStore>,
        target_partitions: usize,
        pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
        per_worker_min_bytes: usize,
        res_label: &str,
    ) -> DataFusionResult<Option<Self>> {
        let parallel_row_range = is_parallel_row_range_eligible(
            filtered_config,
            vortex_source,
            object_store,
            target_partitions,
        );
        let worker_budget = choose_adaptive_scan_workers(
            filtered_config,
            vortex_source,
            object_store,
            target_partitions,
            pool,
            per_worker_min_bytes,
            parallel_row_range,
        );
        let mut reservation = FusedReservation::new(res_label, pool);
        let seed_bytes = worker_budget.saturating_mul(size_of::<(usize, GroupedWorkerSeed)>());
        let (scheduler, scan_pool, seeds) = if parallel_row_range {
            let sched = Arc::new(MorselScheduler::try_new_row_partitioned_reserved(
                filtered_config,
                worker_budget,
                seed_bytes,
                &mut reservation,
                |file| resolve_known_file_rows(file, vortex_source, object_store),
            )?);
            let s_pool = Arc::new(SharedFileScanPool::empty());
            let seeds: Vec<(usize, GroupedWorkerSeed)> = (0..worker_budget)
                .filter_map(|w| {
                    MorselScheduler::claim_for_worker(&sched, w)
                        .map(|c| (w, GroupedWorkerSeed::Claim(c)))
                })
                .collect();
            (sched, s_pool, seeds)
        } else {
            let sched = Arc::new(MorselScheduler::try_new_per_file_reserved(
                filtered_config,
                worker_budget,
                seed_bytes,
                &mut reservation,
            )?);
            let s_pool = Arc::new(
                if worker_budget <= 1 && !SharedFileScanPool::needs_pooling(filtered_config) {
                    SharedFileScanPool::empty()
                } else {
                    SharedFileScanPool::try_new_reserved(filtered_config, &mut reservation)?
                },
            );
            let seeds: Vec<(usize, GroupedWorkerSeed)> = (0..worker_budget)
                .filter_map(|w| {
                    sched
                        .next_for_worker(w)
                        .map(|m| (w, GroupedWorkerSeed::Morsel(Box::new(m))))
                })
                .collect();
            (sched, s_pool, seeds)
        };
        if seeds.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self {
            scheduler,
            scan_pool,
            seeds,
            parallel_row_range,
            reservation,
        }))
    }
}

/// Computes prorated scanned bytes for a `RowRange` morsel, or full byte-range
/// size for `ByteRange` / `WholeFile` morsels.
fn morsel_prorated_bytes(
    range_rows: Option<u64>,
    total_rows: Option<u64>,
    file_size: u64,
    fallback_bytes: usize,
    rebound: bool,
) -> usize {
    if let (Some(rows), Some(total)) = (range_rows, total_rows)
        && total > 0
    {
        let scaled = (u128::from(file_size).saturating_mul(u128::from(rows))) / u128::from(total);
        return usize::try_from(scaled).unwrap_or(usize::MAX);
    }
    if rebound { 0 } else { fallback_bytes }
}

/// Polls one batch from a [`crate::oracle::vortex_scan::LiveScanBatchStream`]
/// while honoring optional cooperative `cancel`.
async fn next_live_scan_batch(
    batch_stream: &mut crate::oracle::vortex_scan::LiveScanBatchStream,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<Option<VortexScanBatch>> {
    let next_item = match cancel {
        Some(token) => tokio::select! {
            biased;
            () = token.cancelled() => {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            item = batch_stream.next() => item,
        },
        None => batch_stream.next().await,
    };
    next_item.transpose()
}

/// Per-worker scan cursor managing dynamic [`RunningClaim`] stealing,
/// [`crate::oracle::vortex_scan::LiveScanRangeOpener`] file-handle retention,
/// and [`SharedFileScanPool`] dispatch.
struct GroupedMorselCursor {
    worker_idx: usize,
    scheduler: Arc<MorselScheduler>,
    scan_pool: Arc<SharedFileScanPool>,
    parallel_row_range: bool,
    /// Seeded parallel claim not yet started; [`Self::next_morsel`] starts it
    /// exactly like a later [`MorselScheduler::claim_for_worker`] acquisition.
    seed_claim: Option<RunningClaim>,
    active_claim: Option<RunningClaim>,
    pending_morsel: Option<Morsel>,
    range_opener: crate::oracle::vortex_scan::LiveScanRangeOpener,
    /// Sequence number of the scheduled claim the current morsel belongs to:
    /// advanced per [`RunningClaim`] under parallel row ranges, else per
    /// morsel (each morsel is its own claim).
    claim_seq: u64,
    /// Rows the current scheduled claim spans, known when it starts (`0` when
    /// its geometry carries no row count), so a dictionary's first span
    /// routes on the whole claim rather than the rows delivered so far.
    claim_rows: u64,
}

impl GroupedMorselCursor {
    /// Creates a new per-worker scan cursor initialized from `seed`.
    fn new(
        worker_idx: usize,
        seed: GroupedWorkerSeed,
        scheduler: Arc<MorselScheduler>,
        scan_pool: Arc<SharedFileScanPool>,
        parallel_row_range: bool,
    ) -> Self {
        let (seed_claim, pending_morsel) = match seed {
            GroupedWorkerSeed::Claim(c) => (Some(c), None),
            GroupedWorkerSeed::Morsel(m) => (None, Some(*m)),
        };
        Self {
            worker_idx,
            scheduler,
            scan_pool,
            parallel_row_range,
            seed_claim,
            active_claim: None,
            pending_morsel,
            range_opener: crate::oracle::vortex_scan::LiveScanRangeOpener::new(),
            claim_seq: 0,
            claim_rows: 0,
        }
    }

    /// Claims the next [`Morsel`] for this worker, preserving bounded granules
    /// and dynamic running-claim tail stealing, and advances
    /// [`Self::claim_seq`] and [`Self::claim_rows`] whenever the morsel starts
    /// a new scheduled claim. The seeded claim starts through the same path
    /// as every later acquisition, so its first bounded morsel already carries
    /// the whole claim's scheduled rows.
    fn next_morsel(&mut self) -> Option<Morsel> {
        if self.parallel_row_range {
            let mut started = false;
            loop {
                if let Some(ref claim) = self.active_claim
                    && let Some(m) =
                        claim.next_bounded_morsel(GROUPED_CLAIM_MAX_ROWS, GROUPED_CLAIM_MAX_BYTES)
                {
                    if started {
                        self.claim_rows =
                            claim.scheduled_rows().unwrap_or_else(|| m.scheduled_rows());
                    }
                    return Some(m);
                }
                self.active_claim = self.seed_claim.take().or_else(|| {
                    MorselScheduler::claim_for_worker(&self.scheduler, self.worker_idx)
                });
                self.active_claim.as_ref()?;
                self.claim_seq = self.claim_seq.wrapping_add(1);
                started = true;
            }
        }
        self.claim_seq = self.claim_seq.wrapping_add(1);
        let m = self
            .pending_morsel
            .take()
            .or_else(|| self.scheduler.next_for_worker(self.worker_idx))?;
        self.claim_rows = m.scheduled_rows();
        Some(m)
    }

    /// Scans all remaining morsels for this worker, invoking `on_batch` on every
    /// yielded [`VortexScanBatch`] with the `(`[`Self::claim_seq`]`,
    /// `[`Self::claim_rows`]`)` of the scheduled claim it belongs to.
    ///
    /// Every morsel taken from the scheduler is consumed: claimed units are
    /// never returned for another worker, so an error leaves them unscanned
    /// and the caller must discard this worker's partial state and retry the
    /// query as a fresh execution. Normal completion and cancellation release
    /// the retained file handle explicitly; an open, scan, or `on_batch`
    /// error returns first and the handle is released when this cursor (and
    /// its active claim) drops with the worker.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, open, scan, or `on_batch` errors.
    async fn drain_all(
        &mut self,
        vortex_source: &VortexSource,
        object_store: &Arc<dyn ObjectStore>,
        file_scan_config: &FileScanConfig,
        cancel: Option<&CancellationToken>,
        scan_counts: &mut WorkerScanCounts,
        mut on_batch: impl FnMut(VortexScanBatch, (u64, u64)) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        while let Some(morsel) = self.next_morsel() {
            let claim = (self.claim_seq, self.claim_rows);
            let mut on_claim_batch = |batch| on_batch(batch, claim);
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                self.range_opener.release();
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            if let Some(shared_stream) = self
                .scan_pool
                .get_or_open(
                    &morsel,
                    vortex_source,
                    object_store,
                    file_scan_config,
                    cancel,
                    scan_counts,
                )
                .await?
            {
                while let Some(batch) = next_shared_scan_batch(shared_stream, cancel).await? {
                    on_claim_batch(batch)?;
                }
                continue;
            }
            let units = morsel.units;
            let batches = if self.parallel_row_range {
                self.drain_parallel_row_morsel(
                    morsel,
                    (vortex_source, object_store, file_scan_config),
                    cancel,
                    scan_counts,
                    &mut on_claim_batch,
                )
                .await?
            } else {
                let mut stream = open_unshared_morsel_stream(
                    morsel,
                    vortex_source,
                    object_store,
                    file_scan_config,
                    cancel,
                    scan_counts,
                )
                .await?;
                let mut cnt = 0_usize;
                while let Some(batch) = next_unshared_scan_batch(&mut stream, cancel).await? {
                    cnt = cnt.saturating_add(1);
                    on_claim_batch(batch)?;
                }
                cnt
            };
            if batches == 0 {
                if let Some(ref claim) = self.active_claim {
                    claim.record_skipped(units);
                } else {
                    self.scheduler
                        .record_skipped_for_worker(self.worker_idx, units);
                }
            }
        }
        self.range_opener.release();
        Ok(())
    }

    /// Scans one parallel row-range [`Morsel`] via [`LiveScanRangeOpener`] and
    /// returns the count of yielded batches.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, file open, scan, or `on_batch` errors.
    async fn drain_parallel_row_morsel(
        &mut self,
        morsel: Morsel,
        (vortex_source, object_store, file_scan_config): (
            &VortexSource,
            &Arc<dyn ObjectStore>,
            &FileScanConfig,
        ),
        cancel: Option<&CancellationToken>,
        scan_counts: &mut WorkerScanCounts,
        on_batch: &mut impl FnMut(VortexScanBatch) -> DataFusionResult<()>,
    ) -> DataFusionResult<usize> {
        let range_rows = (morsel.file.range.is_none())
            .then(|| {
                morsel
                    .file
                    .extensions
                    .get::<VortexAccessPlan>()
                    .and_then(VortexAccessPlan::row_range)
                    .map(|r| r.end.saturating_sub(r.start))
            })
            .flatten();
        let total_rows = range_rows.and_then(|_| {
            morsel
                .file
                .statistics
                .as_ref()
                .and_then(|s| s.num_rows.get_value().copied())
                .map(|r| u64::try_from(r).unwrap_or(u64::MAX))
                .or_else(|| {
                    crate::oracle::vortex_scan::lookup_cached_opened_vortex_file(
                        vortex_source.vortex_session(),
                        object_store,
                        &morsel.file,
                    )
                    .map(|cached| cached.file().row_count())
                })
        });
        let file_size = morsel.file.object_meta.size;
        let fallback_bytes = file_scanned_bytes(&morsel.file);
        let open_fut = self.range_opener.open_range(
            vortex_source,
            object_store,
            file_scan_config,
            morsel.group_idx,
            morsel.file,
        );
        let (mut stream, rebound) = match cancel {
            Some(token) => tokio::select! {
                biased;
                () = token.cancelled() => {
                    self.range_opener.release();
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                res = open_fut => res?,
            },
            None => open_fut.await?,
        };
        if !rebound {
            scan_counts.files_opened = scan_counts.files_opened.saturating_add(1);
        }
        scan_counts.scans_built = scan_counts.scans_built.saturating_add(1);
        scan_counts.bytes_read = scan_counts.bytes_read.saturating_add(morsel_prorated_bytes(
            range_rows,
            total_rows,
            file_size,
            fallback_bytes,
            rebound,
        ));
        let mut batches = 0_usize;
        while let Some(batch) = next_live_scan_batch(&mut stream, cancel).await? {
            batches = batches.saturating_add(1);
            on_batch(batch)?;
        }
        Ok(batches)
    }
}

/// Shared immutable context passed to each spawned [`run_morsel_worker`] task.
struct MorselWorkerShared {
    /// Work-stealing contiguous morsel scheduler.
    scheduler: Arc<MorselScheduler>,
    /// Per-pass shared file-scan pool opening one Vortex scan per physical file.
    scan_pool: Arc<SharedFileScanPool>,
    /// Whether workers claim independent row-range segments via `LiveScanRangeOpener`.
    parallel_row_range: bool,
    /// Immutable grouped-scan specification.
    spec: Arc<FusedDictGroupSpec>,
    /// Object store backing the Vortex files.
    object_store: Arc<dyn ObjectStore>,
    /// Optional cooperative cancellation token.
    cancel: Option<CancellationToken>,
    /// Optional REQ-011 work-diagnostic counters.
    work_diag: Option<DictWorkDiagnosticCounts>,
    /// Substrate diagnostic counter handles.
    substrate: DictGroupSubstrateMetrics,
    /// Query memory pool for worker-local [`FusedReservation`].
    pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    /// Optional execution-local barrier for overlap and cancellation tests.
    #[cfg(test)]
    worker_barrier: Option<Arc<tokio::sync::Barrier>>,
    /// Optional execution-local counter incremented once per worker that
    /// processes at least one scan batch.
    #[cfg(test)]
    active_workers: Option<Arc<AtomicUsize>>,
}

/// Waits on a test-only synchronization `barrier` while honoring optional
/// cooperative `cancel`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` fires before the barrier
/// releases.
#[cfg(test)]
async fn wait_worker_barrier(
    barrier: &tokio::sync::Barrier,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    if let Some(token) = cancel {
        tokio::select! {
            biased;
            () = token.cancelled() => {
                Err(DataFusionError::Execution("query cancelled".to_owned()))
            }
            _ = barrier.wait() => Ok(()),
        }
    } else {
        let _ = barrier.wait().await;
        Ok(())
    }
}

/// Opens a direct (unshared) Vortex scan stream for `morsel`, recording open
/// counters and honoring optional cooperative `cancel`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or propagates any
/// Vortex open error.
async fn open_unshared_morsel_stream(
    morsel: Morsel,
    vortex_source: &VortexSource,
    object_store: &Arc<dyn ObjectStore>,
    file_scan_config: &FileScanConfig,
    cancel: Option<&CancellationToken>,
    scan_counts: &mut WorkerScanCounts,
) -> DataFusionResult<BoxedScanBatchStream> {
    scan_counts.files_opened = scan_counts.files_opened.saturating_add(1);
    scan_counts.scans_built = scan_counts.scans_built.saturating_add(1);
    scan_counts.bytes_read = scan_counts
        .bytes_read
        .saturating_add(file_scanned_bytes(&morsel.file));
    let open_fut = vortex_source.open_scan_batches(
        Arc::clone(object_store),
        file_scan_config,
        morsel.group_idx,
        morsel.file,
    )?;
    match cancel {
        Some(token) => tokio::select! {
            biased;
            () = token.cancelled() => {
                Err(DataFusionError::Execution("query cancelled".to_owned()))
            }
            res = open_fut => res,
        },
        None => open_fut.await,
    }
}

/// Polls the next [`VortexScanBatch`] from an unshared `batch_stream` while
/// honoring optional cooperative `cancel`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or propagates any
/// stream error.
async fn next_unshared_scan_batch(
    batch_stream: &mut BoxedScanBatchStream,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<Option<VortexScanBatch>> {
    let next_item = match cancel {
        Some(token) => tokio::select! {
            biased;
            () = token.cancelled() => {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            item = batch_stream.next() => item,
        },
        None => batch_stream.next().await,
    };
    next_item.transpose()
}

/// Per-worker mutable state owned by [`run_morsel_worker`].
struct DictMorselWorkerState<'a> {
    /// Shared immutable worker configuration and metrics handles.
    shared: &'a MorselWorkerShared,
    /// Worker-local dictionary group accumulator.
    acc: DictGroupAccumulator,
    /// Worker-local governed memory reservation.
    reservation: FusedReservation,
    /// Reusable dictionary-code decode tile scratch.
    scratch: CodeTileScratch,
    /// Retained dictionary count buffer across consecutive spans and morsels.
    dict_state: RetainedDictState,
    /// Reusable Vortex execution context for this worker.
    ctx: vortex::array::ExecutionCtx,
    /// Per-worker file/scan/byte open counters.
    scan_counts: WorkerScanCounts,
    /// Number of scan batches consumed by this worker.
    segments_scanned: usize,
    /// Number of input rows consumed by this worker.
    input_rows: usize,
}

impl DictMorselWorkerState<'_> {
    /// Consumes one scan `batch` into `self.acc` and records per-batch segment
    /// and row metrics.
    ///
    /// # Errors
    ///
    /// Propagates any decode, expression, cancellation, or memory-pool error.
    /// Consumes one scan `batch` into `self.acc` and records per-batch segment
    /// and row metrics.
    ///
    /// # Errors
    ///
    /// Propagates decode, expression, cancellation, or memory-pool error.
    fn consume_batch(&mut self, batch: VortexScanBatch) -> DataFusionResult<()> {
        let batch_rows = match &batch {
            VortexScanBatch::Vortex(arr) => arr.len(),
            VortexScanBatch::Arrow(rb) => rb.num_rows(),
        };
        self.segments_scanned = self.segments_scanned.saturating_add(1);
        self.input_rows = self.input_rows.saturating_add(batch_rows);
        let mut scan_ctx = DictScanBatchCtx {
            source_scan_col: self.shared.spec.source_scan_col,
            source_field: &self.shared.spec.source_field,
            key_expr: self.shared.spec.key_expr.as_ref(),
            acc: &mut self.acc,
            scratch: &mut self.scratch,
            dict_state: &mut self.dict_state,
            ctx: &mut self.ctx,
            cancel: self.shared.cancel.as_ref(),
            work_diag: self.shared.work_diag.as_ref(),
            reservation: &mut self.reservation,
        };
        consume_dict_scan_batch(batch, &mut scan_ctx)
    }
}

/// Runs one pinned work-stealing morsel worker starting with its pre-claimed
/// `seed`, draining contiguous morsels from `shared.scheduler` into a
/// worker-local [`DictGroupAccumulator`] with [`RetainedDictState`] retained
/// across consecutive spans and morsels sharing the same dictionary identity.
///
/// The seed and every later claim are consumed by this worker. On error the
/// accumulator, retained dictionary state, and reservation are dropped with
/// the future (returning their memory to the pool), claimed rows are not
/// rescheduled, and the query must be retried as a fresh execution.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool rejects
/// scratch, counter, or accumulator growth; [`DataFusionError::Execution`] if
/// `shared.cancel` fires; or propagates any Vortex scan, decode, or expression
/// error.
async fn run_morsel_worker(
    worker_idx: usize,
    seed: GroupedWorkerSeed,
    shared: Arc<MorselWorkerShared>,
) -> DataFusionResult<(DictGroupAccumulator, FusedReservation)> {
    #[cfg(test)]
    let _worker_guard = shared.scheduler.enter_worker();
    let acc = DictGroupAccumulator::new(&shared.spec.aggs);
    let mut reservation =
        FusedReservation::new(format!("FusedDictGroupExec[w:{worker_idx}]"), &shared.pool);
    let required_scratch =
        size_of::<PrimitiveTileScratch<u32>>().max(MIN_SCRATCH_RESERVATION_BYTES);
    reservation.sync_exact(required_scratch.saturating_add(acc.allocated_bytes()))?;

    #[cfg(test)]
    if let Some(barrier) = &shared.worker_barrier {
        wait_worker_barrier(barrier, shared.cancel.as_ref()).await?;
    }

    let vx_session = shared.spec.vortex_source.vortex_session().clone();
    let mut worker = DictMorselWorkerState {
        shared: &shared,
        acc,
        reservation,
        scratch: CodeTileScratch::default(),
        dict_state: RetainedDictState::new(),
        ctx: vx_session.create_execution_ctx(),
        scan_counts: WorkerScanCounts::default(),
        segments_scanned: 0,
        input_rows: 0,
    };

    let mut cursor = GroupedMorselCursor::new(
        worker_idx,
        seed,
        Arc::clone(&shared.scheduler),
        Arc::clone(&shared.scan_pool),
        shared.parallel_row_range,
    );
    let mut scan_counts = WorkerScanCounts::default();
    cursor
        .drain_all(
            &shared.spec.vortex_source,
            &shared.object_store,
            &shared.spec.file_scan_config,
            shared.cancel.as_ref(),
            &mut scan_counts,
            |batch, _| worker.consume_batch(batch),
        )
        .await?;
    worker.scan_counts = scan_counts;

    if worker.segments_scanned > 0 {
        #[cfg(test)]
        if let Some(active) = &shared.active_workers {
            active.fetch_add(1, Ordering::Relaxed);
        }
    }

    // Flush the final retained dictionary counts into this worker's accumulator
    // before releasing scratch and returning.
    shared
        .substrate
        .files_opened
        .add(worker.scan_counts.files_opened);
    shared
        .substrate
        .scans_built
        .add(worker.scan_counts.scans_built);
    GROUPED_EXEC_SCANS_BUILT.fetch_add(
        u64::try_from(worker.scan_counts.scans_built).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
    shared
        .substrate
        .segments_scanned
        .add(worker.segments_scanned);
    shared
        .substrate
        .bytes_read
        .add(worker.scan_counts.bytes_read);
    shared.substrate.input_rows.add(worker.input_rows);
    worker.dict_state.flush(
        &mut worker.acc,
        &worker.scratch,
        &DictFlushCtx {
            source_field: &shared.spec.source_field,
            key_expr: shared.spec.key_expr.as_ref(),
            work_diag: shared.work_diag.as_ref(),
            cancel: shared.cancel.as_ref(),
        },
        &mut worker.reservation,
    )?;
    worker.dict_state.unbind();
    drop(worker.dict_state);
    drop(worker.scratch);
    worker
        .reservation
        .sync_exact(worker.acc.allocated_bytes())?;
    Ok((worker.acc, worker.reservation))
}

/// Builds a [`FileScanConfig`] restricted to `partition_filter`'s file group
/// (preserving original `group_idx` positions via empty placeholder groups so
/// `VortexSource::open_scan_batches` metrics stay aligned).
fn filter_scan_config_for_partition(
    base: &FileScanConfig,
    partition_filter: Option<usize>,
) -> FileScanConfig {
    let Some(target_group) = partition_filter else {
        return base.clone();
    };
    let mut cfg = base.clone();
    cfg.file_groups = base
        .file_groups
        .iter()
        .enumerate()
        .map(|(idx, fg)| {
            if idx == target_group {
                fg.clone()
            } else {
                FileGroup::default()
            }
        })
        .collect();
    cfg
}

/// Diagnostic counters collected during [`merge_partials_parallel_radix`]
/// in tests to prove bounded destination table reuse, recursive subdivision,
/// and memory-bounded merge concurrency.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct RadixMergeStats {
    /// Number of times a merge worker grew its reusable destination table.
    pub(crate) dest_table_grows: AtomicUsize,
    /// Total leaf partitions (and sub-partitions) merged into reused tables.
    pub(crate) leaf_merges: AtomicUsize,
    /// Number of recursive 2-way in-place hash-bit subdivisions performed.
    pub(crate) subdivisions: AtomicUsize,
    /// Maximum recursion depth reached during subdivision.
    pub(crate) max_depth: AtomicUsize,
    /// Number of merge worker tasks spawned.
    pub(crate) merge_workers_spawned: AtomicUsize,
}

include!("grouped_exec/merge.rs");

include!("grouped_exec/front_light.rs");

include!("grouped_exec/countwalk_scratch.rs");

include!("grouped_exec/countwalk.rs");

include!("grouped_exec/countwalk_merge.rs");

include!("grouped_exec/scan.rs");

#[cfg(test)]
mod tests;
