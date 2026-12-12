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

#[cfg(test)]
use super::dictionary::countwalk::CompactTopKRenderMetrics;
use super::dictionary::countwalk::{
    CompactCandidateExtractCtx, CompactEmitOpts, CompactFingerprintCollector,
    CompactGlobalCountFloor, CompactHashBucketTable, CompactLateReduceCtx, CompactPartitionBlocks,
    CompactTopKCandidate, CompactWorkerRegistry, DerivedDictKeyCache, DictGroupAccumulator,
    DictGroupAggKind, DictHavingCountFloor, DictTopKSpec, EmitBatchOpts, MergeSlotRemapScratch,
    compact_candidates_allocated_bytes, merge_and_emit_compact_top_k,
    reduce_and_emit_compact_top_k_candidates,
};
use super::dictionary::front_light::CodeTileScratch;
use super::dictionary::{
    CompactDictScanBatchCtx, DictFlushCtx, DictScanBatchCtx, DictWorkDiagnosticCounts,
    RetainedDictState, consume_dict_scan_batch, consume_dict_scan_batch_compact,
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
use crate::oracle::vortex_engine::dict_eval::{NativeKernel, detect_native_kernel};
use crate::oracle::vortex_engine::morsel::{Morsel, MorselScheduler, file_scanned_bytes};

/// Minimum total cross-worker group count required to trigger parallel
/// radix-partitioned merging by cached 64-bit hash.
const PARALLEL_MERGE_THRESHOLD: usize = 16_384;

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
    pub(crate) compact_render_metrics: Arc<CompactTopKRenderMetrics>,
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

/// Returns the stable column ID (`PARQUET:field_id` or fallback file-schema
/// column index) of `spec.source_scan_col` when it is **proven** eligible for
/// front-coded fingerprint-only dictionary decoding on the compact Top-K path,
/// or `None` when any pushed/residual predicate, projection expression,
/// partition column, or unknown dependency could read the column's string
/// bytes.
#[must_use]
pub(crate) fn prove_compact_hash_only_col_id(spec: &FusedDictGroupSpec) -> Option<u32> {
    use datafusion::physical_expr::expressions::Column;

    if spec.key_expr.is_some() {
        return None;
    }
    if !spec.aggs.iter().all(|agg| {
        matches!(
            agg,
            DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol
        )
    }) {
        return None;
    }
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
    if table_col_idx >= num_file_cols {
        return None;
    }
    let field = file_schema.field(table_col_idx);
    if !matches!(
        field.data_type(),
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    ) {
        return None;
    }
    if spec.source_field.data_type() != field.data_type() {
        return None;
    }

    // Verify no other projected column expression reads or depends on this
    // column (or has unknown dependencies).
    if let Some(proj_exprs) = proj {
        for (pos, pexpr) in proj_exprs.as_ref().iter().enumerate() {
            if pos == spec.source_scan_col {
                continue;
            }
            if !expr_proven_independent_of_col(
                &pexpr.expr,
                table_col_idx,
                field.name(),
                file_schema,
            ) {
                return None;
            }
        }
    }

    // Verify every final pushed physical predicate is both:
    // 1. proven independent of `(table_col_idx, field.name())`, and
    // 2. natively convertible for Vortex pushdown (no residual Arrow filter
    //    that would force `VortexScanBatch::Arrow` conversion of the grouped
    //    column).
    let vortex_pred = spec.vortex_source.predicate();
    let source_filter = spec.file_scan_config.file_source().filter();
    if spec.has_filter && vortex_pred.is_none() && source_filter.is_none() {
        return None;
    }
    let converter = crate::oracle::vortex_scan::oracle_expression_converter();
    for pred in vortex_pred.into_iter().chain(source_filter.as_ref()) {
        if !expr_proven_independent_of_col(pred, table_col_idx, field.name(), file_schema) {
            return None;
        }
        if !matches!(converter.try_convert(pred, file_schema), Ok(Some(_))) {
            return None;
        }
    }

    let col_id = field
        .metadata()
        .get(crate::tables::fields::PARQUET_FIELD_ID)
        .and_then(|raw| raw.parse::<u32>().ok())
        .unwrap_or_else(|| u32::try_from(table_col_idx).unwrap_or(u32::MAX));
    Some(col_id)
}

/// Pulls the next [`VortexScanBatch`] from `stream_mutex` while honoring
/// cooperative cancellation on both lock acquisition and stream polling.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or propagates any
/// stream error.
async fn next_shared_scan_batch(
    stream_mutex: &tokio::sync::Mutex<BoxedScanBatchStream>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<Option<VortexScanBatch>> {
    let mut guard = match cancel {
        Some(token) => tokio::select! {
            biased;
            () = token.cancelled() => {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            g = stream_mutex.lock() => g,
        },
        None => stream_mutex.lock().await,
    };
    let next_item = match cancel {
        Some(token) => tokio::select! {
            biased;
            () = token.cancelled() => {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            item = guard.next() => item,
        },
        None => guard.next().await,
    };
    drop(guard);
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
    /// Lazily opened single-flight scan stream guarded by an async mutex so
    /// multiple workers pull distinct [`VortexScanBatch`]es concurrently
    /// without opening duplicate scans.
    stream: tokio::sync::OnceCell<tokio::sync::Mutex<BoxedScanBatchStream>>,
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

            let mut ranges: Vec<(i64, i64)> = Vec::new();
            let mut has_whole = false;
            if let Some(indices) = by_location.get(loc) {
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

            let merged: Vec<(i64, i64)> = if has_whole {
                vec![(0, size_i64)]
            } else {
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
            };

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

    /// Returns the shared async stream mutex for the coalesced slot containing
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
    ) -> DataFusionResult<Option<&'a tokio::sync::Mutex<BoxedScanBatchStream>>> {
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
        let stream_mutex = slot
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
                Ok::<_, DataFusionError>(tokio::sync::Mutex::new(batch_stream))
            })
            .await?;
        if opened_here {
            counts.files_opened = counts.files_opened.saturating_add(1);
            counts.scans_built = counts.scans_built.saturating_add(1);
            counts.bytes_read = counts
                .bytes_read
                .saturating_add(file_scanned_bytes(&slot.coalesced_file));
        }
        Ok(Some(stream_mutex))
    }
}

/// Shared immutable context passed to each spawned [`run_morsel_worker`] task.
struct MorselWorkerShared {
    /// Work-stealing contiguous morsel scheduler.
    scheduler: Arc<MorselScheduler>,
    /// Per-pass shared file-scan pool opening one Vortex scan per physical file.
    scan_pool: Arc<SharedFileScanPool>,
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
    /// Optional query-scoped native derived-key cache shared across workers so
    /// each dictionary's native `PrefixDelimExtract` host extraction is
    /// computed once per dictionary across all worker flushes.
    derived_key_cache: Option<Arc<DerivedDictKeyCache>>,
    /// Optional execution-local barrier for overlap and cancellation tests.
    #[cfg(test)]
    worker_barrier: Option<Arc<tokio::sync::Barrier>>,
    /// Optional execution-local counter incremented once per worker that
    /// processes at least one scan batch.
    #[cfg(test)]
    active_workers: Option<Arc<AtomicUsize>>,
}

/// Runs one pinned work-stealing morsel worker starting with its pre-claimed
/// `seed_morsel`, draining contiguous morsels from `shared.scheduler` into a
/// worker-local [`DictGroupAccumulator`] with [`RetainedDictState`] retained
/// across consecutive spans and morsels sharing the same dictionary identity.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool rejects
/// scratch, counter, or accumulator growth; [`DataFusionError::Execution`] if
/// `shared.cancel` fires; or propagates any Vortex scan, decode, or expression
/// error.
async fn run_morsel_worker(
    worker_idx: usize,
    seed_morsel: Morsel,
    shared: Arc<MorselWorkerShared>,
) -> DataFusionResult<(DictGroupAccumulator, FusedReservation)> {
    let mut acc = DictGroupAccumulator::new(&shared.spec.aggs);
    acc.set_derived_key_cache(shared.derived_key_cache.clone());
    let mut reservation =
        FusedReservation::new(format!("FusedDictGroupExec[w:{worker_idx}]"), &shared.pool);
    let required_scratch =
        size_of::<PrimitiveTileScratch<u32>>().max(MIN_SCRATCH_RESERVATION_BYTES);
    reservation.sync_exact(required_scratch.saturating_add(acc.allocated_bytes()))?;
    let mut scratch = CodeTileScratch::new_u32();
    let mut dict_state = RetainedDictState::new();

    #[cfg(test)]
    if let Some(barrier) = &shared.worker_barrier {
        match &shared.cancel {
            Some(token) => tokio::select! {
                biased;
                () = token.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                _ = barrier.wait() => {}
            },
            None => {
                let _ = barrier.wait().await;
            }
        }
    }

    let vx_session = shared.spec.vortex_source.vortex_session().clone();
    let mut ctx = vx_session.create_execution_ctx();

    let mut scan_counts = WorkerScanCounts::default();
    let mut w_segments_scanned = 0usize;
    let mut next_morsel: Option<Morsel> = Some(seed_morsel);
    while let Some(morsel) = next_morsel {
        if shared
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }

        if let Some(stream_mutex) = shared
            .scan_pool
            .get_or_open(
                &morsel,
                &shared.spec.vortex_source,
                &shared.object_store,
                &shared.spec.file_scan_config,
                shared.cancel.as_ref(),
                &mut scan_counts,
            )
            .await?
        {
            while let Some(batch) =
                next_shared_scan_batch(stream_mutex, shared.cancel.as_ref()).await?
            {
                w_segments_scanned = w_segments_scanned.saturating_add(1);
                let mut scan_ctx = DictScanBatchCtx {
                    source_scan_col: shared.spec.source_scan_col,
                    source_field: &shared.spec.source_field,
                    key_expr: shared.spec.key_expr.as_ref(),
                    acc: &mut acc,
                    scratch: &mut scratch,
                    dict_state: &mut dict_state,
                    ctx: &mut ctx,
                    cancel: shared.cancel.as_ref(),
                    work_diag: shared.work_diag.as_ref(),
                    reservation: &mut reservation,
                };
                consume_dict_scan_batch(batch, &mut scan_ctx)?;
            }
        } else {
            scan_counts.files_opened = scan_counts.files_opened.saturating_add(1);
            scan_counts.scans_built = scan_counts.scans_built.saturating_add(1);
            scan_counts.bytes_read = scan_counts
                .bytes_read
                .saturating_add(file_scanned_bytes(&morsel.file));
            let open_fut = shared.spec.vortex_source.open_scan_batches(
                Arc::clone(&shared.object_store),
                &shared.spec.file_scan_config,
                morsel.group_idx,
                morsel.file,
            )?;

            let mut batch_stream = match &shared.cancel {
                Some(token) => tokio::select! {
                    biased;
                    () = token.cancelled() => {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    res = open_fut => res?,
                },
                None => open_fut.await?,
            };

            loop {
                let next_item = match &shared.cancel {
                    Some(token) => tokio::select! {
                        biased;
                        () = token.cancelled() => {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        item = batch_stream.next() => item,
                    },
                    None => batch_stream.next().await,
                };
                let Some(item) = next_item else {
                    break;
                };
                let batch = item?;
                w_segments_scanned = w_segments_scanned.saturating_add(1);
                let mut scan_ctx = DictScanBatchCtx {
                    source_scan_col: shared.spec.source_scan_col,
                    source_field: &shared.spec.source_field,
                    key_expr: shared.spec.key_expr.as_ref(),
                    acc: &mut acc,
                    scratch: &mut scratch,
                    dict_state: &mut dict_state,
                    ctx: &mut ctx,
                    cancel: shared.cancel.as_ref(),
                    work_diag: shared.work_diag.as_ref(),
                    reservation: &mut reservation,
                };
                consume_dict_scan_batch(batch, &mut scan_ctx)?;
            }
        }

        next_morsel = shared.scheduler.next_for_worker(worker_idx);
    }

    if w_segments_scanned > 0 {
        #[cfg(test)]
        if let Some(active) = &shared.active_workers {
            active.fetch_add(1, Ordering::Relaxed);
        }
    }

    // Flush the final retained dictionary counts into this worker's accumulator
    // before releasing scratch and returning.
    shared.substrate.files_opened.add(scan_counts.files_opened);
    shared.substrate.scans_built.add(scan_counts.scans_built);
    GROUPED_EXEC_SCANS_BUILT.fetch_add(
        u64::try_from(scan_counts.scans_built).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
    shared.substrate.segments_scanned.add(w_segments_scanned);
    shared.substrate.bytes_read.add(scan_counts.bytes_read);
    dict_state.flush(
        &mut acc,
        &scratch,
        &DictFlushCtx {
            source_field: &shared.spec.source_field,
            key_expr: shared.spec.key_expr.as_ref(),
            work_diag: shared.work_diag.as_ref(),
            cancel: shared.cancel.as_ref(),
        },
        &mut reservation,
    )?;
    dict_state.unbind();
    drop(dict_state);
    drop(scratch);
    acc.clear_derived_key_cache();
    reservation.sync_exact(acc.allocated_bytes())?;
    Ok((acc, reservation))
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

/// Execution context for [`merge_partials_parallel_radix`].
struct RadixMergeCtx<'a> {
    /// Immutable grouped-scan specification.
    spec: &'a Arc<FusedDictGroupSpec>,
    /// Configured parallel worker budget (`target_partitions`).
    target_partitions: usize,
    /// Optional count-descending Top-K contract.
    top_k: Option<DictTopKSpec>,
    /// Optional `HAVING COUNT(*) >= min_count` lower bound.
    having_count_floor: Option<DictHavingCountFloor>,
    /// Optional REQ-011 work-diagnostic counters.
    work_diag: Option<&'a DictWorkDiagnosticCounts>,
    /// Optional cooperative cancellation token.
    cancel: Option<&'a CancellationToken>,
    /// Query memory pool governing scatter and merge reservations.
    pool: &'a Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    /// Optional barrier awaited by merge workers after admitting destination
    /// memory so tests can trigger in-flight radix merge cancellation.
    #[cfg(test)]
    merge_barrier: Option<Arc<tokio::sync::Barrier>>,
    /// Optional diagnostic counters proving destination table reuse and
    /// recursive subdivision in unit tests.
    #[cfg(test)]
    merge_stats: Option<Arc<RadixMergeStats>>,
}

/// Target destination byte budget per radix partition before increasing
/// partition fanout beyond `target_partitions` for full-output merges.
const TARGET_RADIX_PART_BYTES: usize = 16 * 1024 * 1024;

/// Tighter per-partition byte target when immediate per-partition Top-K
/// pruning is active, keeping simultaneous worker destination memory small
/// even when the underlying memory pool reports an unknown limit.
const TARGET_TOPK_RADIX_PART_BYTES: usize = 4 * 1024 * 1024;

/// Floor on per-partition byte target for initial radix fanout so small inputs
/// or tight pools do not over-fragment into thousands of empty partitions.
const MIN_RADIX_PART_BYTES: usize = 256 * 1024;

/// Minimum working-memory slice per merge worker before reducing merge
/// concurrency below `target_partitions` under a tight finite memory pool.
const MIN_MERGE_DEST_BYTES: usize = 64 * 1024;

/// Minimum entries in a radix leaf before stopping recursive in-place
/// subdivision (prevents degenerate 1-row batches while keeping leaf working
/// sets tiny).
const MIN_SUBDIV_ENTRIES: usize = 64;

/// Maximum radix partition fanout (bounding scatter bucket headers to `<= 96 KiB`).
const MAX_RADIX_PARTITIONS: usize = 4_096;

/// Starting bit position (`24`) for radix partitioning and recursive
/// subdivision on cached 64-bit hashes.
///
/// Strictly disjoint from `FlatTagTable`'s 7-bit SIMD H2 tag (`hash >> 57`,
/// bits `57..=63`) and from low bucket-index bits (`0..24`, up to 16M buckets),
/// preserving full 7-bit H2 SIMD filtering at every partition fanout
/// (`1..=4,096`).
const RADIX_HASH_BIT_OFFSET: u32 = 24;

/// Exclusive upper bit bound (`57`) for radix partitioning and recursive
/// subdivision, guaranteeing bits `57..=63` (`hash >> 57`) are never
/// constrained by partition index or subdivision depth.
const RADIX_HASH_BIT_END: u32 = 57;

/// Maximum number of disjoint hash bits available for initial radix
/// partitioning plus recursive subdivision (`57 - 24 = 33` bits).
const RADIX_HASH_MAX_BITS: u32 = RADIX_HASH_BIT_END - RADIX_HASH_BIT_OFFSET;

const _: () = {
    const FLAT_TAG_TABLE_H1_BIT_END: u32 = 16;
    const FLAT_TAG_TABLE_H2_BIT_START: u32 = 57;

    assert!(MAX_RADIX_PARTITIONS.is_power_of_two());
    assert!(RADIX_HASH_BIT_OFFSET >= FLAT_TAG_TABLE_H1_BIT_END);
    assert!(RADIX_HASH_BIT_END <= FLAT_TAG_TABLE_H2_BIT_START);
    assert!(RADIX_HASH_BIT_OFFSET + MAX_RADIX_PARTITIONS.trailing_zeros() <= RADIX_HASH_BIT_END);
    assert!(RADIX_HASH_BIT_OFFSET + RADIX_HASH_MAX_BITS == RADIX_HASH_BIT_END);
};

/// Maps a 64-bit cached key `hash` to its radix partition bucket in
/// `0..num_parts` (`num_parts` power-of-two `<= MAX_RADIX_PARTITIONS`) using
/// disjoint middle bits starting at [`RADIX_HASH_BIT_OFFSET`], never
/// constraining `FlatTagTable`'s H2 tag (`hash >> 57`).
#[inline]
#[must_use]
fn radix_partition_index(hash: u64, num_parts: usize) -> usize {
    if num_parts <= 1 {
        return 0;
    }
    let mask = u64::try_from(num_parts - 1).unwrap_or(0);
    usize::try_from((hash >> RADIX_HASH_BIT_OFFSET) & mask).unwrap_or(0)
}

/// Returns the 64-bit hash bit position for recursive subdivision step
/// `used_bits` (`0..RADIX_HASH_MAX_BITS`), strictly within
/// `RADIX_HASH_BIT_OFFSET..RADIX_HASH_BIT_END`.
#[inline]
#[must_use]
const fn radix_subdiv_bit_pos(used_bits: u32) -> u32 {
    RADIX_HASH_BIT_OFFSET + used_bits
}

/// Cooperative cancellation poll stride inside scatter loops (`4096 - 1`).
const SCATTER_CANCEL_POLL_MASK: usize = 4_095;

/// Partitions `selected` in-place into `[0..mid]` (`bit == 0`) and `[mid..]`
/// (`bit == 1`) on bit `bit_pos` of each entry's cached 64-bit hash with zero
/// heap allocations, polling `cancel` cooperatively every 4,096 steps.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
fn partition_selected_in_place(
    sources: &[DictGroupAccumulator],
    selected: &mut [(u32, u32)],
    bit_pos: u32,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<usize> {
    let mut lo = 0_usize;
    let mut hi = selected.len();
    let mut steps = 0_usize;
    while lo < hi {
        if (steps & SCATTER_CANCEL_POLL_MASK) == 0
            && cancel.is_some_and(CancellationToken::is_cancelled)
        {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        steps = steps.saturating_add(1);
        let (src_u32, grp_u32) = selected[lo];
        let hash = sources[src_u32 as usize].group_hash(grp_u32 as usize);
        if ((hash >> bit_pos) & 1) == 0 {
            lo += 1;
        } else {
            hi -= 1;
            selected.swap(lo, hi);
        }
    }
    Ok(lo)
}

/// Output produced by one bounded radix merge worker.
enum MergeWorkerOutput {
    /// Compacted `<= limit` Top-K winner accumulator + its reservation.
    TopK(Option<Box<(DictGroupAccumulator, FusedReservation)>>),
    /// Immediately emitted key-disjoint [`RecordBatch`]es for full-output mode
    /// paired with their query-owned [`FusedReservation`].
    Batches(Vec<RecordBatch>, FusedReservation),
}

/// Owned radix scatter bucket slot claimed exclusively by one merge worker.
type RadixBucketSlot = std::sync::Mutex<Option<Vec<(u32, u32)>>>;

/// Per-worker reusable merge state passed through [`merge_partition_bounded`].
struct MergeWorkerState<'a> {
    /// Immutable worker-local partial accumulators being merged.
    sources: &'a [DictGroupAccumulator],
    /// Immutable grouped-scan specification.
    spec: &'a FusedDictGroupSpec,
    /// Optional per-partition Top-K spec (`None` in full-output / `Partial` mode).
    per_part_top_k: Option<DictTopKSpec>,
    /// Optional per-partition `HAVING COUNT(*) >= min_count` lower bound
    /// (`None` in `Partial` mode).
    per_part_having_floor: Option<DictHavingCountFloor>,
    /// Optional REQ-011 work-diagnostic counters.
    work_diag: Option<&'a DictWorkDiagnosticCounts>,
    /// Optional cooperative cancellation token.
    cancel: Option<&'a CancellationToken>,
    /// Query memory pool.
    pool: &'a Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    /// Maximum working-memory slice for [`Self::dest_acc`] before recursively
    /// subdividing `selected` in-place on the next hash bit.
    worker_budget: usize,
    /// Single bounded destination accumulator reused across all radix
    /// partitions and sub-partitions claimed by this worker.
    dest_acc: DictGroupAccumulator,
    /// Flat generation-stamped dictionary-slot remap scratch reused across all
    /// partitions and sub-partitions claimed by this worker.
    slot_remap: MergeSlotRemapScratch,
    /// Query-owned reservation backing [`Self::dest_acc`] and [`Self::slot_remap`].
    dest_res: FusedReservation,
    /// Worker-local compacted Top-K accumulator (used only when
    /// `per_part_top_k.is_some()`).
    worker_winners: Option<(DictGroupAccumulator, FusedReservation)>,
    /// Immediately emitted key-disjoint output batches (used only when
    /// `per_part_top_k.is_none()`).
    local_batches: Vec<RecordBatch>,
    /// Query-owned reservation retaining [`Self::local_batches`] bytes until
    /// handed to the output stream and yielded/dropped.
    local_batches_res: FusedReservation,
    /// Total Arrow memory bytes currently charged on [`Self::local_batches_res`].
    local_batches_bytes: usize,
    /// Optional test statistics collector.
    #[cfg(test)]
    stats: Option<&'a RadixMergeStats>,
}

impl MergeWorkerState<'_> {
    /// Syncs [`Self::dest_res`] to the exact live bytes of [`Self::dest_acc`]
    /// plus [`Self::slot_remap`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
    /// rejects the reservation adjustment.
    fn sync_dest_res(&mut self) -> DataFusionResult<()> {
        self.dest_res.sync_exact(
            self.dest_acc
                .allocated_bytes()
                .saturating_add(self.slot_remap.allocated_bytes()),
        )
    }
}

/// Attempts to split `selected` in-place on the first disjoint hash bit in
/// `used_bits..RADIX_HASH_MAX_BITS` that produces two non-empty halves, then
/// recursively merges both halves via [`merge_partition_bounded`].
///
/// Returns `Ok(true)` if a split occurred and both halves completed, or
/// `Ok(false)` if no remaining hash bit could partition `selected`.
///
/// # Errors
///
/// Propagates cancellation, memory exhaustion, or merge/emission errors from
/// either recursive half.
fn try_subdivide_and_merge(
    selected: &mut [(u32, u32)],
    used_bits: u32,
    #[cfg(test)] depth: usize,
    state: &mut MergeWorkerState<'_>,
) -> DataFusionResult<bool> {
    if selected.len() <= MIN_SUBDIV_ENTRIES || used_bits >= RADIX_HASH_MAX_BITS {
        return Ok(false);
    }
    let mut cur_bits = used_bits;
    while cur_bits < RADIX_HASH_MAX_BITS {
        let bit_pos = radix_subdiv_bit_pos(cur_bits);
        cur_bits += 1;
        let mid = partition_selected_in_place(state.sources, selected, bit_pos, state.cancel)?;
        if mid > 0 && mid < selected.len() {
            #[cfg(test)]
            if let Some(stats) = state.stats {
                stats.subdivisions.fetch_add(1, Ordering::Relaxed);
                stats.max_depth.fetch_max(depth + 1, Ordering::Relaxed);
            }
            let (left, right) = selected.split_at_mut(mid);
            merge_partition_bounded(
                left,
                cur_bits,
                #[cfg(test)]
                (depth + 1),
                state,
            )?;
            merge_partition_bounded(
                right,
                cur_bits,
                #[cfg(test)]
                (depth + 1),
                state,
            )?;
            return Ok(true);
        }
    }
    Ok(false)
}

/// Merges `selected` into `state.dest_acc`, recursively subdividing `selected`
/// in-place on successive bits of each group's cached 64-bit hash whenever the
/// estimated destination size exceeds `state.worker_budget`.
///
/// After each key-disjoint leaf partition finishes merging, compacts Top-K
/// winners (or emits the finished [`RecordBatch`] in full-output mode) and
/// calls [`DictGroupAccumulator::clear_retain_capacity`] so `state.dest_acc` is
/// reused across every partition without reallocating.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation,
/// [`DataFusionError::ResourcesExhausted`] if the memory pool rejects
/// pre-admission, or propagates any merge/emission error.
fn merge_partition_bounded(
    selected: &mut [(u32, u32)],
    used_bits: u32,
    #[cfg(test)] depth: usize,
    state: &mut MergeWorkerState<'_>,
) -> DataFusionResult<()> {
    if selected.is_empty() {
        return Ok(());
    }
    if state.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    if state.slot_remap.is_empty() {
        let remap_bytes = MergeSlotRemapScratch::required_bytes(state.sources);
        if remap_bytes > 0 {
            state
                .dest_res
                .sync_exact(state.dest_acc.allocated_bytes().saturating_add(remap_bytes))?;
            state.slot_remap.prepare(state.sources);
            state.sync_dest_res()?;
        }
    }

    let (est_bytes, arena_hint) = state.dest_acc.estimate_reused_dest_bytes_cancellable(
        state.sources,
        selected,
        &mut state.slot_remap,
        state.cancel,
    )?;

    // Recursively subdivide in-place (zero heap allocations) whenever this
    // partition's component-wise estimated working set exceeds this worker's
    // bounded slice.
    if est_bytes > state.worker_budget
        && try_subdivide_and_merge(
            selected,
            used_bits,
            #[cfg(test)]
            depth,
            state,
        )?
    {
        return Ok(());
    }

    // Leaf merge into this worker's single reused bounded destination table.
    // `est_bytes` is already the exact component-wise peak against retained
    // capacities of `state.dest_acc`.
    if let Err(err) = state.dest_res.sync_exact(est_bytes) {
        // When an outer `MemoryPool` wrapper reports `MemoryLimit::Unknown`
        // (or sibling workers transiently hold memory), react to
        // `ResourcesExhausted` by releasing any oversized retained table and
        // recursively subdividing `selected` in-place on the next hash bit.
        if matches!(err, DataFusionError::ResourcesExhausted(_)) {
            let next_budget = (est_bytes / 2).max(1);
            if state.dest_acc.allocated_bytes() > next_budget {
                state.dest_acc = DictGroupAccumulator::new(&state.spec.aggs);
                state.sync_dest_res()?;
            }
            state.worker_budget = state.worker_budget.min(next_budget);
            if try_subdivide_and_merge(
                selected,
                used_bits,
                #[cfg(test)]
                depth,
                state,
            )? {
                return Ok(());
            }
        }
        return Err(err);
    }
    let is_derived_fp = state.dest_acc.is_derived_fp()
        || state
            .sources
            .iter()
            .any(DictGroupAccumulator::is_derived_fp);
    let grew = state
        .dest_acc
        .reserve_for_empty_merge(selected.len(), arena_hint, is_derived_fp);
    #[cfg(test)]
    if let Some(stats) = state.stats {
        stats.leaf_merges.fetch_add(1, Ordering::Relaxed);
        if grew {
            stats.dest_table_grows.fetch_add(1, Ordering::Relaxed);
        }
    }
    #[cfg(not(test))]
    let _ = grew;

    state
        .dest_acc
        .merge_selected_from_cancellable_with_scratch(
            state.sources,
            selected,
            &mut state.slot_remap,
            state.cancel,
        )?;
    state.sync_dest_res()?;

    if let Some(tk) = state.per_part_top_k {
        if !state.dest_acc.is_empty() {
            let mut compact_res =
                FusedReservation::new("FusedDictGroupExec[merge_winners]", state.pool);
            let compact = state.dest_acc.compact_to_top_k(
                tk,
                state.per_part_having_floor,
                Some(state.pool),
                &mut compact_res,
            )?;
            state.dest_acc.clear_retain_capacity();
            state.sync_dest_res()?;

            if !compact.is_empty() {
                match state.worker_winners.as_mut() {
                    None => {
                        // Hand off `compact` and its dedicated `compact_res`
                        // directly: zero uncharged gap and zero 2x double-charge.
                        state.worker_winners = Some((compact, compact_res));
                    }
                    Some((winners_acc, winners_res)) => {
                        let compact_bytes = compact.allocated_bytes();
                        let reg_growth = winners_acc
                            .registry_growth_bytes(compact.registry().dicts().len())
                            .saturating_add(compact.registry().varbinview_bytes());
                        let ext_hint = if winners_acc.has_extremum() {
                            compact_bytes
                        } else {
                            0
                        };
                        let merge_budget = winners_acc
                            .allocated_bytes()
                            .saturating_add(winners_acc.worst_case_growth_bytes_for_lengths(
                                compact.len(),
                                compact.keys().keys().iter().map(|k| k.out_of_line_bytes()),
                            ))
                            .saturating_add(reg_growth)
                            .saturating_add(ext_hint);
                        winners_res.sync_exact(merge_budget)?;
                        winners_acc.merge_from(compact)?;
                        drop(compact_res);
                        winners_res.sync_exact(winners_acc.allocated_bytes())?;
                        if winners_acc.len() > tk.limit.saturating_mul(2) {
                            let mut pruned_res = FusedReservation::new(
                                "FusedDictGroupExec[merge_winners]",
                                state.pool,
                            );
                            let pruned = winners_acc.compact_to_top_k(
                                tk,
                                state.per_part_having_floor,
                                Some(state.pool),
                                &mut pruned_res,
                            )?;
                            *winners_acc = pruned;
                            *winners_res = pruned_res;
                        }
                    }
                }
            }
        }
    } else {
        if !state.dest_acc.is_empty() {
            match state.dest_acc.emit_batch_with_reservation(
                &EmitBatchOpts {
                    output_schema: &state.spec.output_schema,
                    key_output_type: &state.spec.key_output_type,
                    output_mode: state.spec.output_mode,
                    top_k: None,
                    having_count_floor: state.per_part_having_floor,
                    work_diag: state.work_diag,
                },
                Some(state.pool),
                Some((&mut state.local_batches_res, state.local_batches_bytes)),
            ) {
                Ok(batch) => {
                    if batch.num_rows() > 0 {
                        state.local_batches_bytes = state
                            .local_batches_bytes
                            .saturating_add(batch.get_array_memory_size());
                        state.local_batches.push(batch);
                    }
                }
                Err(err) if matches!(err, DataFusionError::ResourcesExhausted(_)) => {
                    // Release this oversized destination table and subdivide
                    // `selected` so a smaller working table leaves room for
                    // emitted output batches under tight/opaque pools.
                    let next_budget = (est_bytes / 2).max(1);
                    state.dest_acc = DictGroupAccumulator::new(&state.spec.aggs);
                    state.sync_dest_res()?;
                    state.worker_budget = state.worker_budget.min(next_budget);
                    if try_subdivide_and_merge(
                        selected,
                        used_bits,
                        #[cfg(test)]
                        depth,
                        state,
                    )? {
                        return Ok(());
                    }
                    return Err(err);
                }
                Err(err) => return Err(err),
            }
        }
        state.dest_acc.clear_retain_capacity();
        state.sync_dest_res()?;
    }

    Ok(())
}

/// Merges `partials` in parallel across radix partitions keyed by disjoint
/// middle bits (`24..57`) of each group's cached 64-bit hash without
/// re-hashing strings or constraining `FlatTagTable`'s H2 tag (`hash >> 57`).
///
/// Each merge worker reuses **one** bounded destination table across all radix
/// partitions it claims (compacting Top-K winners or emitting finished
/// key-disjoint [`RecordBatch`]es and resetting via
/// [`DictGroupAccumulator::clear_retain_capacity`]). Whenever a partition
/// exceeds a worker's bounded working-memory slice, [`merge_partition_bounded`]
/// recursively subdivides it in-place on subsequent disjoint hash bits with
/// zero heap allocations, decoupling merge working-set cost from high thread
/// counts.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `ctx.pool` rejects
/// scatter, destination radix merge, or output batch pre-admission,
/// [`DataFusionError::Execution`] on cancellation or worker join failure, or
/// propagates any extremum/emission error.
///
/// # Panics
///
/// Panics if worker count or per-worker group count exceeds `u32::MAX`
/// (unreachable in memory).
async fn merge_partials_parallel_radix(
    partials: Vec<(DictGroupAccumulator, FusedReservation)>,
    ctx: RadixMergeCtx<'_>,
) -> DataFusionResult<RetainedBatches> {
    let spec = ctx.spec;
    let target_partitions = ctx.target_partitions;
    let top_k = ctx.top_k;
    let having_count_floor = ctx.having_count_floor;
    let work_diag = ctx.work_diag;
    let cancel = ctx.cancel;
    let pool = ctx.pool;
    #[cfg(test)]
    let merge_barrier = ctx.merge_barrier;
    #[cfg(test)]
    let merge_stats = ctx.merge_stats;

    let per_part_top_k: Option<DictTopKSpec> = if spec.output_mode == AggregateOutputMode::Partial {
        None
    } else {
        top_k.filter(|tk| {
            spec.aggs.get(tk.count_agg_idx).is_some_and(|a| {
                matches!(
                    a,
                    DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol
                )
            })
        })
    };
    let per_part_having_floor: Option<DictHavingCountFloor> =
        if spec.output_mode == AggregateOutputMode::Partial {
            None
        } else {
            having_count_floor.filter(|floor| {
                spec.aggs.get(floor.count_agg_idx).is_some_and(|a| {
                    matches!(
                        a,
                        DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol
                    )
                })
            })
        };
    if per_part_top_k.is_some_and(|tk| tk.limit == 0) {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }

    let base_parts = target_partitions.max(1).next_power_of_two();
    let est_total_bytes: usize = partials.iter().map(|(acc, _)| acc.allocated_bytes()).sum();
    let target_part_bytes = match (per_part_top_k.is_some(), pool.memory_limit()) {
        (true, MemoryLimit::Finite(limit)) => {
            let avail = limit.saturating_sub(pool.reserved());
            let slice = avail / target_partitions.max(1).saturating_mul(2);
            TARGET_TOPK_RADIX_PART_BYTES.min(slice.max(MIN_RADIX_PART_BYTES))
        }
        (true, _) => TARGET_TOPK_RADIX_PART_BYTES,
        (false, _) => TARGET_RADIX_PART_BYTES,
    };
    let byte_parts = est_total_bytes
        .div_ceil(target_part_bytes)
        .max(1)
        .next_power_of_two();
    let num_parts = base_parts.max(byte_parts).min(MAX_RADIX_PARTITIONS);
    let initial_used_bits = num_parts.trailing_zeros();

    // Count entries per radix partition first so scatter vectors are pre-admitted
    // and allocated with exact capacity (zero uncharged growth).
    let mut part_counts = vec![0_usize; num_parts];
    let mut total_entries = 0_usize;
    for (acc, _) in &partials {
        let acc_len = acc.len();
        total_entries = total_entries.saturating_add(acc_len);
        for idx in 0..acc_len {
            if (idx & SCATTER_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let hash = acc.group_hash(idx);
            let p = radix_partition_index(hash, num_parts);
            part_counts[p] = part_counts[p].saturating_add(1);
        }
    }

    let mut scatter_res = FusedReservation::new("FusedDictGroupExec[radix_scatter]", pool);
    let scatter_bytes = total_entries
        .saturating_mul(size_of::<(u32, u32)>())
        .saturating_add(num_parts.saturating_mul(size_of::<Vec<(u32, u32)>>()));
    scatter_res.sync_exact(scatter_bytes)?;

    let mut source_accs: Vec<DictGroupAccumulator> = Vec::with_capacity(partials.len());
    let mut source_reservations: Vec<FusedReservation> = Vec::with_capacity(partials.len());
    let mut buckets: Vec<Vec<(u32, u32)>> =
        part_counts.into_iter().map(Vec::with_capacity).collect();

    for (src_idx, (acc, res)) in partials.into_iter().enumerate() {
        let src_u32 = u32::try_from(src_idx).expect("worker index fits in u32");
        let acc_len = acc.len();
        for grp_idx in 0..acc_len {
            if (grp_idx & SCATTER_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let hash = acc.group_hash(grp_idx);
            let p = radix_partition_index(hash, num_parts);
            let grp_u32 = u32::try_from(grp_idx).expect("group index fits in u32");
            buckets[p].push((src_u32, grp_u32));
        }
        source_accs.push(acc);
        source_reservations.push(res);
    }

    let sources = Arc::new(source_accs);
    let non_empty_buckets: Vec<RadixBucketSlot> = buckets
        .into_iter()
        .filter(|b| !b.is_empty())
        .map(|b| std::sync::Mutex::new(Some(b)))
        .collect();
    let total_tasks = non_empty_buckets.len();
    if total_tasks == 0 {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }

    // Decouple merge concurrency and per-worker destination slice from raw
    // `target_partitions` when the query memory pool has a tight finite limit.
    let cap_dest_bytes = if per_part_top_k.is_some() {
        TARGET_TOPK_RADIX_PART_BYTES
    } else {
        TARGET_RADIX_PART_BYTES
    };
    let (merge_workers, worker_budget) = match pool.memory_limit() {
        MemoryLimit::Finite(limit) => {
            let avail = limit.saturating_sub(pool.reserved());
            let max_workers_by_mem = (avail / MIN_MERGE_DEST_BYTES).max(1);
            let workers = target_partitions
                .max(1)
                .min(total_tasks)
                .min(max_workers_by_mem);
            // Leave headroom for concurrent output batch retention (full-output
            // mode) or Top-K heap / winner compaction (`per_part_top_k` mode).
            let divisor = workers.saturating_mul(2).max(1);
            let budget = (avail / divisor).min(cap_dest_bytes);
            (workers, budget)
        }
        _ => (target_partitions.max(1).min(total_tasks), cap_dest_bytes),
    };
    #[cfg(test)]
    if let Some(ref stats) = merge_stats {
        stats
            .merge_workers_spawned
            .store(merge_workers, Ordering::Relaxed);
    }

    let merge_cancel = match cancel {
        Some(parent) => parent.child_token(),
        None => CancellationToken::new(),
    };
    let _merge_cancel_guard = CancelOnDropGuard(merge_cancel.clone());

    let shared_buckets = Arc::new(non_empty_buckets);
    let cursor = Arc::new(AtomicUsize::new(0));
    let mut join_set: JoinSet<DataFusionResult<MergeWorkerOutput>> = JoinSet::new();

    for worker_idx in 0..merge_workers {
        let sources_w = Arc::clone(&sources);
        let buckets_w = Arc::clone(&shared_buckets);
        let cursor_w = Arc::clone(&cursor);
        let spec_w = Arc::clone(spec);
        let work_diag_w = work_diag.cloned();
        let pool_w = Arc::clone(pool);
        let cancel_w = Some(merge_cancel.clone());
        #[cfg(test)]
        let merge_barrier_w = merge_barrier.clone();
        #[cfg(test)]
        let merge_stats_w = merge_stats.clone();

        join_set.spawn(async move {
            let mut state = MergeWorkerState {
                sources: &sources_w,
                spec: &spec_w,
                per_part_top_k,
                per_part_having_floor,
                work_diag: work_diag_w.as_ref(),
                cancel: cancel_w.as_ref(),
                pool: &pool_w,
                worker_budget,
                dest_acc: DictGroupAccumulator::new(&spec_w.aggs),
                slot_remap: MergeSlotRemapScratch::default(),
                dest_res: FusedReservation::new(
                    format!("FusedDictGroupExec[merge_dest:{worker_idx}]"),
                    &pool_w,
                ),
                worker_winners: None,
                local_batches: Vec::new(),
                local_batches_res: FusedReservation::new(
                    format!("FusedDictGroupExec[merge_out:{worker_idx}]"),
                    &pool_w,
                ),
                local_batches_bytes: 0,
                #[cfg(test)]
                stats: merge_stats_w.as_deref(),
            };
            #[cfg(test)]
            let mut barrier_hit = false;

            loop {
                if cancel_w
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let task_idx = cursor_w.fetch_add(1, Ordering::Relaxed);
                if task_idx >= buckets_w.len() {
                    break;
                }
                let mut selected = {
                    let mut guard = buckets_w[task_idx].lock().map_err(|_| {
                        DataFusionError::Internal("radix bucket mutex poisoned".to_owned())
                    })?;
                    guard.take().unwrap_or_default()
                };
                if selected.is_empty() {
                    continue;
                }

                #[cfg(test)]
                if let Some(ref barrier) = merge_barrier_w
                    && !barrier_hit
                {
                    barrier_hit = true;
                    let (est_bytes, _) =
                        DictGroupAccumulator::estimate_radix_dest_bytes_cancellable(
                            &sources_w,
                            &selected,
                            &spec_w.aggs,
                            cancel_w.as_ref(),
                        )?;
                    state.dest_res.sync_exact(est_bytes.min(worker_budget).max(1))?;
                    match &cancel_w {
                        Some(token) => tokio::select! {
                            biased;
                            () = token.cancelled() => {
                                return Err(DataFusionError::Execution("query cancelled".to_owned()));
                            }
                            _ = barrier.wait() => {}
                        },
                        None => {
                            let _ = barrier.wait().await;
                        }
                    }
                }

                merge_partition_bounded(
                    &mut selected,
                    initial_used_bits,
                    #[cfg(test)]
                    0,
                    &mut state,
                )?;
                drop(selected);
                tokio::task::yield_now().await;
            }

            // Release the reusable destination table, remap scratch, and
            // reservation BEFORE handing back compacted winners or emitted
            // batches.
            drop(state.dest_acc);
            drop(state.slot_remap);
            drop(state.dest_res);
            if per_part_top_k.is_some() {
                drop(state.local_batches_res);
                Ok(MergeWorkerOutput::TopK(state.worker_winners.map(Box::new)))
            } else {
                Ok(MergeWorkerOutput::Batches(
                    state.local_batches,
                    state.local_batches_res,
                ))
            }
        });
    }

    let mut merged_winners: Vec<DictGroupAccumulator> = Vec::new();
    let mut merged_reservations: Vec<FusedReservation> = Vec::new();
    let mut out_batches: Vec<RecordBatch> = Vec::new();
    let mut out_reservations: Vec<FusedReservation> = Vec::new();

    while let Some(joined) = tokio::select! {
        biased;
        () = merge_cancel.cancelled() => {
            abort_and_drain_join_set(&mut join_set).await;
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = join_set.join_next() => res,
    } {
        let output = match joined {
            Ok(Ok(output)) => output,
            Ok(Err(err)) => {
                merge_cancel.cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(err);
            }
            Err(join_err) => {
                merge_cancel.cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(DataFusionError::Execution(format!(
                    "merge worker join error: {join_err}"
                )));
            }
        };
        match output {
            MergeWorkerOutput::TopK(Some(boxed)) => {
                let (acc, res) = *boxed;
                if !acc.is_empty() {
                    merged_winners.push(acc);
                    merged_reservations.push(res);
                }
            }
            MergeWorkerOutput::TopK(None) => {}
            MergeWorkerOutput::Batches(mut batches, res) => {
                out_batches.append(&mut batches);
                if res.reserved() > 0 {
                    out_reservations.push(res);
                }
            }
        }
    }

    // Release scatter buckets, worker-local source accumulators, and their
    // reservations now that all radix partitions are merged.
    drop(shared_buckets);
    drop(scatter_res);
    drop(sources);
    drop(source_reservations);

    if let Some(top_k_spec) = per_part_top_k {
        let mut output_res = FusedReservation::new("FusedDictGroupExec[output]", pool);
        let batch = DictGroupAccumulator::emit_top_k_from_partitions(
            &merged_winners,
            &EmitBatchOpts {
                output_schema: &spec.output_schema,
                key_output_type: &spec.key_output_type,
                output_mode: AggregateOutputMode::Final,
                top_k: Some(top_k_spec),
                having_count_floor: per_part_having_floor,
                work_diag,
            },
            Some(pool),
            Some((&mut output_res, 0)),
        )?;
        drop(merged_winners);
        drop(merged_reservations);
        return Ok(RetainedBatches::single(batch, output_res));
    }

    drop(merged_reservations);
    if out_batches.is_empty() {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }
    Ok(RetainedBatches::from_parts(out_batches, out_reservations))
}

/// Returns `Some(tk)` when `spec` and `top_k` qualify for the compact
/// fingerprint-count Top-K fast path: single direct string/binary dictionary
/// `GROUP BY` (no `key_expr`) with `COUNT(*)` / `COUNT(col)` aggregates only
/// and a positive `ORDER BY count DESC LIMIT K` bound in `Single`/`Final` mode.
#[must_use]
fn is_compact_fingerprint_top_k_eligible(
    spec: &FusedDictGroupSpec,
    top_k: Option<DictTopKSpec>,
    having_count_floor: Option<DictHavingCountFloor>,
) -> Option<DictTopKSpec> {
    if spec.output_mode == AggregateOutputMode::Partial
        || spec.key_expr.is_some()
        || having_count_floor.is_some()
    {
        return None;
    }
    let tk = top_k?;
    if tk.limit == 0 || spec.aggs.is_empty() || tk.count_agg_idx >= spec.aggs.len() {
        return None;
    }
    if !spec.aggs.iter().all(|a| {
        matches!(
            a,
            DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol
        )
    }) {
        return None;
    }
    if !matches!(
        spec.key_output_type,
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    ) {
        return None;
    }
    Some(tk)
}

/// Derives the power-of-two owner radix partition count `P` for compact
/// fingerprint-count Top-K execution from CPU concurrency (`target_partitions`)
/// and `pool`'s configured memory limit.
#[must_use]
fn choose_compact_partition_count(
    worker_count: usize,
    target_partitions: usize,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> usize {
    let desired = target_partitions
        .max(1)
        .next_power_of_two()
        .saturating_mul(4);
    match pool.memory_limit() {
        MemoryLimit::Finite(limit) => {
            let header_budget = limit / 16;
            let per_part_headers = worker_count
                .max(1)
                .saturating_mul(size_of::<CompactPartitionBlocks>());
            let max_by_mem = header_budget
                .checked_div(per_part_headers)
                .map_or(desired, |v| v.max(1));
            let bounded = desired.min(max_by_mem);
            // Round down to the largest power of two <= bounded.
            let highest_bit = usize::BITS - 1 - bounded.leading_zeros();
            (1_usize << highest_bit).max(1)
        }
        _ => desired,
    }
}

/// Shared immutable context passed to each spawned [`run_compact_morsel_worker`].
struct CompactMorselWorkerShared {
    /// Work-stealing contiguous morsel scheduler.
    scheduler: Arc<MorselScheduler>,
    /// Per-pass shared file-scan pool opening one Vortex scan per physical file.
    scan_pool: Arc<SharedFileScanPool>,
    /// Immutable grouped-scan specification.
    spec: Arc<FusedDictGroupSpec>,
    /// Object store backing the Vortex files.
    object_store: Arc<dyn ObjectStore>,
    /// Number of owner radix partitions (`P`, power of two).
    num_parts: usize,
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

/// Runs one work-stealing morsel worker for the compact fingerprint-count Top-K
/// path, counting live dictionary codes per slice and scattering 24-byte
/// [`super::dictionary::countwalk::CompactHashRecord`]s directly into `shared.num_parts` radix partitions
/// without worker-local string interning.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool rejects
/// scratch, counter, or partition growth; [`DataFusionError::Execution`] if
/// `shared.cancel` fires; or propagates any Vortex scan or decode error.
async fn run_compact_morsel_worker(
    worker_idx: usize,
    seed_morsel: Morsel,
    shared: Arc<CompactMorselWorkerShared>,
) -> DataFusionResult<(FusedReservation, CompactFingerprintCollector)> {
    let mut collector = CompactFingerprintCollector::new(&shared.spec.aggs, shared.num_parts);
    let mut reservation = FusedReservation::new(
        format!("FusedDictGroupExec[compact_w:{worker_idx}]"),
        &shared.pool,
    );
    let required_scratch =
        size_of::<PrimitiveTileScratch<u32>>().max(MIN_SCRATCH_RESERVATION_BYTES);
    reservation.sync_exact(required_scratch.saturating_add(collector.allocated_bytes()))?;
    let mut scratch = CodeTileScratch::new_u32();
    let mut dict_state = RetainedDictState::new();

    #[cfg(test)]
    if let Some(barrier) = &shared.worker_barrier {
        match &shared.cancel {
            Some(token) => tokio::select! {
                biased;
                () = token.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                _ = barrier.wait() => {}
            },
            None => {
                let _ = barrier.wait().await;
            }
        }
    }

    let vx_session = shared.spec.vortex_source.vortex_session().clone();
    let mut ctx = vx_session.create_execution_ctx();

    let mut scan_counts = WorkerScanCounts::default();
    let mut w_segments_scanned = 0usize;
    let mut next_morsel: Option<Morsel> = Some(seed_morsel);
    while let Some(morsel) = next_morsel {
        if shared
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }

        if let Some(stream_mutex) = shared
            .scan_pool
            .get_or_open(
                &morsel,
                &shared.spec.vortex_source,
                &shared.object_store,
                &shared.spec.file_scan_config,
                shared.cancel.as_ref(),
                &mut scan_counts,
            )
            .await?
        {
            while let Some(batch) =
                next_shared_scan_batch(stream_mutex, shared.cancel.as_ref()).await?
            {
                w_segments_scanned = w_segments_scanned.saturating_add(1);
                let mut scan_ctx = CompactDictScanBatchCtx {
                    source_scan_col: shared.spec.source_scan_col,
                    source_field: &shared.spec.source_field,
                    collector: &mut collector,
                    scratch: &mut scratch,
                    dict_state: &mut dict_state,
                    ctx: &mut ctx,
                    cancel: shared.cancel.as_ref(),
                    work_diag: shared.work_diag.as_ref(),
                    reservation: &mut reservation,
                };
                consume_dict_scan_batch_compact(batch, &mut scan_ctx)?;
            }
        } else {
            scan_counts.files_opened = scan_counts.files_opened.saturating_add(1);
            scan_counts.scans_built = scan_counts.scans_built.saturating_add(1);
            scan_counts.bytes_read = scan_counts
                .bytes_read
                .saturating_add(file_scanned_bytes(&morsel.file));
            let open_fut = shared.spec.vortex_source.open_scan_batches(
                Arc::clone(&shared.object_store),
                &shared.spec.file_scan_config,
                morsel.group_idx,
                morsel.file,
            )?;

            let mut batch_stream = match &shared.cancel {
                Some(token) => tokio::select! {
                    biased;
                    () = token.cancelled() => {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    res = open_fut => res?,
                },
                None => open_fut.await?,
            };

            loop {
                let next_item = match &shared.cancel {
                    Some(token) => tokio::select! {
                        biased;
                        () = token.cancelled() => {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        item = batch_stream.next() => item,
                    },
                    None => batch_stream.next().await,
                };
                let Some(item) = next_item else {
                    break;
                };
                let batch = item?;
                w_segments_scanned = w_segments_scanned.saturating_add(1);
                let mut scan_ctx = CompactDictScanBatchCtx {
                    source_scan_col: shared.spec.source_scan_col,
                    source_field: &shared.spec.source_field,
                    collector: &mut collector,
                    scratch: &mut scratch,
                    dict_state: &mut dict_state,
                    ctx: &mut ctx,
                    cancel: shared.cancel.as_ref(),
                    work_diag: shared.work_diag.as_ref(),
                    reservation: &mut reservation,
                };
                consume_dict_scan_batch_compact(batch, &mut scan_ctx)?;
            }
        }

        next_morsel = shared.scheduler.next_for_worker(worker_idx);
    }

    if w_segments_scanned > 0 {
        #[cfg(test)]
        if let Some(active) = &shared.active_workers {
            active.fetch_add(1, Ordering::Relaxed);
        }
    }

    shared.substrate.files_opened.add(scan_counts.files_opened);
    shared.substrate.scans_built.add(scan_counts.scans_built);
    GROUPED_EXEC_SCANS_BUILT.fetch_add(
        u64::try_from(scan_counts.scans_built).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
    shared.substrate.segments_scanned.add(w_segments_scanned);
    shared.substrate.bytes_read.add(scan_counts.bytes_read);
    dict_state.flush_compact(
        &mut collector,
        &scratch,
        shared.cancel.as_ref(),
        &mut reservation,
    )?;
    dict_state.unbind();
    drop(dict_state);
    drop(scratch);
    collector.finalize_fallback_into_partitions(&mut reservation)?;
    reservation.sync_exact(collector.allocated_bytes())?;
    // Return `(reservation, collector)` so Rust's forward tuple drop order
    // releases `reservation` BEFORE `collector` drops and parks blocks in
    // `oracle_region_depot()` if a completed JoinSet result is discarded.
    Ok((reservation, collector))
}

/// Borrowed execution context for [`execute_compact_fingerprint_top_k`].
struct CompactTopKExecCtx<'a> {
    /// Immutable grouped-scan specification.
    spec: &'a Arc<FusedDictGroupSpec>,
    /// Partition-filtered file scan configuration.
    filtered_config: &'a FileScanConfig,
    /// Object store backing the Vortex files.
    object_store: &'a Arc<dyn ObjectStore>,
    /// Configured parallel worker budget (`target_partitions`).
    target_partitions: usize,
    /// Validated count-descending Top-K contract.
    top_k: DictTopKSpec,
    /// Optional REQ-011 work-diagnostic counters.
    work_diag: Option<&'a DictWorkDiagnosticCounts>,
    /// Substrate diagnostic counter handles.
    substrate: &'a DictGroupSubstrateMetrics,
    /// Parent execution cancellation token (child token is created locally so
    /// OOM fallback does not cancel the parent execution).
    exec_cancel: &'a CancellationToken,
    /// Query memory pool.
    pool: &'a Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    /// Optional execution-local test hooks.
    #[cfg(test)]
    test_hooks: Option<&'a DictExecTestHooks>,
}

/// Per-worker chunk list for one owner compact radix partition.
type CompactPartChunkList = Vec<(u32, CompactPartitionBlocks)>;

/// Owned compact radix partition slot claimed exclusively by one merge worker.
type CompactPartSlot = std::sync::Mutex<Option<CompactPartChunkList>>;

/// RAII guard over a claimed compact radix partition's worker chunks that
/// releases each chunk's bytes from its scan-worker [`FusedReservation`] BEFORE
/// dropping [`CompactPartitionBlocks`] (which parks blocks back in
/// [`crate::oracle::memory::oracle_region_depot`]) on every exit path (normal
/// completion, error, cancellation, or unwind).
struct CompactPartChunksGuard<'a> {
    /// Claimed per-worker block chains for one owner radix partition.
    chunks: CompactPartChunkList,
    /// Shared per-worker reservations covering live [`CompactPartitionBlocks`].
    worker_reservations: &'a [std::sync::Mutex<FusedReservation>],
}

impl Drop for CompactPartChunksGuard<'_> {
    /// Shrinks each worker's [`FusedReservation`] (even across mutex poisoning)
    /// by its partition block chain's exact byte footprint before dropping
    /// [`CompactPartitionBlocks`] so parked depot blocks are never
    /// double-counted against active query reservations.
    fn drop(&mut self) {
        for (w_idx, part_blocks) in self.chunks.drain(..) {
            let freed_bytes = part_blocks.allocated_bytes();
            let mut res = self.worker_reservations[w_idx as usize]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            res.shrink_up_to(freed_bytes);
            drop(res);
            drop(part_blocks);
        }
    }
}

/// RAII cleanup guard for unclaimed [`CompactPartSlot`]s in `shared_parts` so
/// early return, cancellation, or unwind shrinks each scan-worker
/// [`FusedReservation`] BEFORE dropping [`CompactPartitionBlocks`] (which parks
/// blocks back into [`crate::oracle::memory::oracle_region_depot`]).
struct CompactSharedPartsCleanupGuard {
    /// Shared owner radix partition slots that may still hold unclaimed chunks
    /// on early cancellation or merge error.
    shared_parts: Arc<Vec<CompactPartSlot>>,
    /// Shared per-worker reservations covering live [`CompactPartitionBlocks`].
    worker_reservations: Arc<Vec<std::sync::Mutex<FusedReservation>>>,
}

impl Drop for CompactSharedPartsCleanupGuard {
    /// Drains any unclaimed partition slots, shrinking each chunk's worker
    /// [`FusedReservation`] (even across mutex poisoning) before dropping
    /// [`CompactPartitionBlocks`] so blocks are never parked in
    /// [`crate::oracle::memory::oracle_region_depot`] while still charged.
    fn drop(&mut self) {
        for slot in self.shared_parts.iter() {
            let mut slot_guard = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(chunks) = slot_guard.take() {
                drop(slot_guard);
                for (w_idx, part_blocks) in chunks {
                    let freed_bytes = part_blocks.allocated_bytes();
                    let mut res = self.worker_reservations[w_idx as usize]
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    res.shrink_up_to(freed_bytes);
                    drop(res);
                    drop(part_blocks);
                }
            }
        }
    }
}

/// Executes the compact fingerprint-count Top-K fast path across parallel scan
/// workers and parallel owner radix partition resolvers.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if any compact buffer or
/// hash-bucket table exceeds `ctx.pool` (allowing the caller to fall back
/// cleanly to the bounded generic path), [`DataFusionError::Execution`] on
/// cancellation or worker join failure, or propagates any scan/decode error.
async fn execute_compact_fingerprint_top_k(
    ctx: CompactTopKExecCtx<'_>,
) -> DataFusionResult<RetainedBatches> {
    let spec = ctx.spec;
    let filtered_config = ctx.filtered_config;
    let object_store = ctx.object_store;
    let target_partitions = ctx.target_partitions;
    let top_k = ctx.top_k;
    let work_diag = ctx.work_diag;
    let substrate = ctx.substrate;
    let pool = ctx.pool;
    #[cfg(test)]
    let test_hooks = ctx.test_hooks;

    let compact_cancel = ctx.exec_cancel.child_token();
    let _compact_cancel_guard = CancelOnDropGuard(compact_cancel.clone());

    // Bind `hash_only_cols` strictly for the proven-eligible grouped column
    // (no pushed/residual predicate, projection, partition, or unknown
    // dependency on its bytes). The RAII guard clears `hash_only_cols` on
    // completion, error, OOM fallback, or cancellation.
    let _hash_only_guard = prove_compact_hash_only_col_id(spec).map(|col_id| {
        crate::oracle::vortex_scan::scoped_bind_hash_only_cols(&spec.vortex_source, [col_id])
    });

    let mut scheduler_reservation = FusedReservation::new("FusedDictGroupExec[scheduler]", pool);
    let seed_bytes = target_partitions.saturating_mul(size_of::<(usize, Morsel)>());
    let scheduler = Arc::new(MorselScheduler::try_new_per_file_reserved(
        filtered_config,
        target_partitions,
        seed_bytes,
        &mut scheduler_reservation,
    )?);
    let scan_pool = Arc::new(SharedFileScanPool::try_new_reserved(
        filtered_config,
        &mut scheduler_reservation,
    )?);

    let mut seeds: Vec<(usize, Morsel)> = Vec::with_capacity(target_partitions);
    for worker_idx in 0..target_partitions {
        if let Some(morsel) = scheduler.next_for_worker(worker_idx) {
            seeds.push((worker_idx, morsel));
        }
    }
    if seeds.is_empty() {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }

    #[cfg(test)]
    if let Some(hooks) = test_hooks {
        hooks.spawned_workers.store(seeds.len(), Ordering::Relaxed);
    }

    let worker_count = seeds.len();
    let num_parts = choose_compact_partition_count(worker_count, target_partitions, pool);
    #[cfg(test)]
    if let Some(hooks) = test_hooks {
        hooks
            .compact_render_metrics
            .radix_partitions
            .store(num_parts, Ordering::Relaxed);
    }

    let shared_worker = Arc::new(CompactMorselWorkerShared {
        scheduler: Arc::clone(&scheduler),
        scan_pool: Arc::clone(&scan_pool),
        spec: Arc::clone(spec),
        object_store: Arc::clone(object_store),
        num_parts,
        cancel: Some(compact_cancel.clone()),
        work_diag: work_diag.cloned(),
        substrate: substrate.clone(),
        pool: Arc::clone(pool),
        #[cfg(test)]
        worker_barrier: test_hooks.and_then(|h| h.worker_barrier.clone()),
        #[cfg(test)]
        active_workers: test_hooks.map(|h| Arc::clone(&h.active_workers)),
    });
    let mut scan_join: JoinSet<DataFusionResult<(FusedReservation, CompactFingerprintCollector)>> =
        JoinSet::new();
    for (worker_idx, seed_morsel) in seeds {
        scan_join.spawn(run_compact_morsel_worker(
            worker_idx,
            seed_morsel,
            Arc::clone(&shared_worker),
        ));
    }

    let mut worker_registries: Vec<CompactWorkerRegistry> = Vec::with_capacity(worker_count);
    // Declared before `worker_reservations` so on early scan error/cancellation/unwind,
    // Rust's reverse-declaration drop order releases `worker_reservations` BEFORE
    // `part_chunks` drops and parks `CompactPartitionBlocks` in `oracle_region_depot()`.
    let mut part_chunks: Vec<CompactPartChunkList> = (0..num_parts).map(|_| Vec::new()).collect();
    let mut worker_reservations: Vec<FusedReservation> = Vec::with_capacity(worker_count);
    let mut total_null_count = 0_u64;
    let mut has_null_group = false;

    while let Some(joined) = tokio::select! {
        biased;
        () = compact_cancel.cancelled() => {
            abort_and_drain_join_set(&mut scan_join).await;
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = scan_join.join_next() => res,
    } {
        let (res, collector) = match joined {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) => {
                compact_cancel.cancel();
                abort_and_drain_join_set(&mut scan_join).await;
                return Err(err);
            }
            Err(join_err) => {
                compact_cancel.cancel();
                abort_and_drain_join_set(&mut scan_join).await;
                return Err(DataFusionError::Execution(format!(
                    "compact morsel worker join error: {join_err}"
                )));
            }
        };
        if collector.is_empty() {
            continue;
        }
        let w_u32 = u32::try_from(worker_registries.len()).expect("worker index fits in u32");
        let (registry, parts, null_cnt, worker_has_null) = collector.into_parts();
        total_null_count = total_null_count.saturating_add(null_cnt);
        has_null_group |= worker_has_null;
        worker_registries.push(registry);
        worker_reservations.push(res);
        for (p_idx, recs) in parts.into_iter().enumerate() {
            if !recs.is_empty() {
                part_chunks[p_idx].push((w_u32, recs));
            }
        }
    }

    drop(shared_worker);
    drop(scan_pool);
    drop(scheduler);
    drop(scheduler_reservation);

    let non_empty_parts: Vec<CompactPartSlot> = part_chunks
        .into_iter()
        .filter(|chunks| !chunks.is_empty())
        .map(|chunks| std::sync::Mutex::new(Some(chunks)))
        .collect();

    if non_empty_parts.is_empty() {
        drop(worker_registries);
        drop(worker_reservations);
        let mut output_res = FusedReservation::new("FusedDictGroupExec[output]", pool);
        let batch = merge_and_emit_compact_top_k(
            Vec::new(),
            &CompactEmitOpts {
                total_null_count,
                has_null_group,
                aggs: &spec.aggs,
                top_k,
                output_schema: &spec.output_schema,
                key_output_type: &spec.key_output_type,
            },
            &mut output_res,
        )?;
        return Ok(RetainedBatches::single(batch, output_res));
    }

    let vx_session = spec.vortex_source.vortex_session().clone();
    let registries_arc = Arc::new(worker_registries);
    let worker_reservations_arc: Arc<Vec<std::sync::Mutex<FusedReservation>>> = Arc::new(
        worker_reservations
            .into_iter()
            .map(std::sync::Mutex::new)
            .collect(),
    );
    let shared_parts = Arc::new(non_empty_parts);
    let shared_parts_cleanup = CompactSharedPartsCleanupGuard {
        shared_parts: Arc::clone(&shared_parts),
        worker_reservations: Arc::clone(&worker_reservations_arc),
    };
    let cursor = Arc::new(AtomicUsize::new(0));
    let merge_workers = target_partitions.max(1).min(shared_parts.len());

    let mut floor_res = FusedReservation::new("FusedDictGroupExec[compact_global_floor]", pool);
    let global_floor = Arc::new(CompactGlobalCountFloor::try_new_reserved(
        top_k.limit,
        &mut floor_res,
    )?);
    if has_null_group || total_null_count > 0 {
        let null_sort_count = if matches!(
            spec.aggs.get(top_k.count_agg_idx),
            Some(DictGroupAggKind::CountStar)
        ) {
            total_null_count
        } else {
            0
        };
        global_floor.observe_count(null_sort_count);
    }

    let merge_cancel = compact_cancel.child_token();
    let _merge_cancel_guard = CancelOnDropGuard(merge_cancel.clone());
    let mut merge_join: JoinSet<DataFusionResult<(Vec<CompactTopKCandidate>, FusedReservation)>> =
        JoinSet::new();

    for merge_idx in 0..merge_workers {
        let worker_res_w = Arc::clone(&worker_reservations_arc);
        let parts_w = Arc::clone(&shared_parts);
        let registries_w = Arc::clone(&registries_arc);
        let cursor_w = Arc::clone(&cursor);
        let global_floor_w = Arc::clone(&global_floor);
        let pool_w = Arc::clone(pool);
        let cancel_w = merge_cancel.clone();
        let vx_session_w = vx_session.clone();
        #[cfg(test)]
        let render_metrics_w = test_hooks.map(|h| Arc::clone(&h.compact_render_metrics));

        merge_join.spawn(async move {
            let mut table = CompactHashBucketTable::new();
            let mut table_res = FusedReservation::new(
                format!("FusedDictGroupExec[compact_merge:{merge_idx}]"),
                &pool_w,
            );
            let mut local_candidates: Vec<CompactTopKCandidate> = Vec::new();
            let mut local_candidates_res = FusedReservation::new(
                format!("FusedDictGroupExec[compact_local_candidates:{merge_idx}]"),
                &pool_w,
            );
            let mut resolve_ctx = vx_session_w.create_execution_ctx();

            loop {
                if cancel_w.is_cancelled() {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let task_idx = cursor_w.fetch_add(1, Ordering::Relaxed);
                if task_idx >= parts_w.len() {
                    break;
                }
                let chunks = {
                    let mut guard = parts_w[task_idx].lock().map_err(|_| {
                        DataFusionError::Internal("compact partition mutex poisoned".to_owned())
                    })?;
                    guard.take().unwrap_or_default()
                };
                if chunks.is_empty() {
                    continue;
                }
                let chunks_guard = CompactPartChunksGuard {
                    chunks,
                    worker_reservations: &worker_res_w,
                };
                table.ingest_partition(&chunks_guard.chunks, &mut table_res, 0, Some(&cancel_w))?;
                let (mut part_cands, part_cands_res) =
                    table.extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                        part_chunks: &chunks_guard.chunks,
                        workers: &registries_w,
                        spec: top_k,
                        global_floor: Some(&global_floor_w),
                        cancel: Some(&cancel_w),
                        pool: &pool_w,
                        exec_ctx: Some(&mut resolve_ctx),
                        #[cfg(test)]
                        render_metrics: render_metrics_w.as_deref(),
                    })?;
                drop(chunks_guard);
                if part_cands.is_empty() {
                    drop(part_cands);
                    drop(part_cands_res);
                } else {
                    global_floor_w.observe_candidates(&part_cands);
                    let new_len = local_candidates.len().saturating_add(part_cands.len());
                    if new_len > local_candidates.capacity() {
                        let old_bytes = compact_candidates_allocated_bytes(&local_candidates);
                        let next_bytes = new_len.saturating_mul(size_of::<CompactTopKCandidate>());
                        local_candidates_res.sync_exact(old_bytes.saturating_add(next_bytes))?;
                        local_candidates
                            .try_reserve_exact(new_len - local_candidates.len())
                            .map_err(|e| {
                                DataFusionError::ResourcesExhausted(format!(
                                    "compact local candidate vector allocation failed: {e}"
                                ))
                            })?;
                    }
                    local_candidates.append(&mut part_cands);
                    drop(part_cands);
                    drop(part_cands_res);
                    local_candidates_res
                        .sync_exact(compact_candidates_allocated_bytes(&local_candidates))?;
                }
                if local_candidates.len() > top_k.limit.saturating_mul(4) {
                    let cur_floor = global_floor_w.floor();
                    if cur_floor > 0 {
                        let before_len = local_candidates.len();
                        local_candidates.retain(|c| c.count >= cur_floor);
                        #[cfg(test)]
                        if let Some(m) = render_metrics_w.as_deref() {
                            m.globally_eliminated_candidates.fetch_add(
                                before_len.saturating_sub(local_candidates.len()),
                                Ordering::Relaxed,
                            );
                        }
                        #[cfg(not(test))]
                        let _ = before_len;
                    }
                }
                tokio::task::yield_now().await;
            }
            drop(table);
            drop(table_res);
            Ok((local_candidates, local_candidates_res))
        });
    }

    let mut all_candidates: Vec<CompactTopKCandidate> = Vec::new();
    let mut all_candidates_res =
        FusedReservation::new("FusedDictGroupExec[compact_all_candidates]", pool);
    while let Some(joined) = tokio::select! {
        biased;
        () = merge_cancel.cancelled() => {
            abort_and_drain_join_set(&mut merge_join).await;
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = merge_join.join_next() => res,
    } {
        let (mut cands, cands_res) = match joined {
            Ok(Ok(c)) => c,
            Ok(Err(err)) => {
                merge_cancel.cancel();
                abort_and_drain_join_set(&mut merge_join).await;
                return Err(err);
            }
            Err(join_err) => {
                merge_cancel.cancel();
                abort_and_drain_join_set(&mut merge_join).await;
                return Err(DataFusionError::Execution(format!(
                    "compact merge worker join error: {join_err}"
                )));
            }
        };
        if cands.is_empty() {
            drop(cands);
            drop(cands_res);
        } else {
            let new_len = all_candidates.len().saturating_add(cands.len());
            if new_len > all_candidates.capacity() {
                let old_bytes = compact_candidates_allocated_bytes(&all_candidates);
                let next_bytes = new_len.saturating_mul(size_of::<CompactTopKCandidate>());
                all_candidates_res.sync_exact(old_bytes.saturating_add(next_bytes))?;
                all_candidates
                    .try_reserve_exact(new_len - all_candidates.len())
                    .map_err(|e| {
                        DataFusionError::ResourcesExhausted(format!(
                            "compact global candidate vector allocation failed: {e}"
                        ))
                    })?;
            }
            all_candidates.append(&mut cands);
            drop(cands);
            drop(cands_res);
            all_candidates_res.sync_exact(compact_candidates_allocated_bytes(&all_candidates))?;
        }
    }

    drop(shared_parts_cleanup);
    drop(shared_parts);
    drop(global_floor);
    drop(floor_res);

    let mut final_resolve_ctx = vx_session.create_execution_ctx();
    let emit_opts = CompactEmitOpts {
        total_null_count,
        has_null_group,
        aggs: &spec.aggs,
        top_k,
        output_schema: &spec.output_schema,
        key_output_type: &spec.key_output_type,
    };
    let mut output_res = FusedReservation::new("FusedDictGroupExec[output]", pool);
    let batch = reduce_and_emit_compact_top_k_candidates(
        all_candidates,
        all_candidates_res,
        CompactLateReduceCtx {
            workers: &registries_arc,
            opts: &emit_opts,
            exec_ctx: Some(&mut final_resolve_ctx),
            cancel: Some(&compact_cancel),
            pool,
            #[cfg(test)]
            render_metrics: test_hooks.map(|h| h.compact_render_metrics.as_ref()),
        },
        &mut output_res,
    )?;
    drop(registries_arc);
    drop(worker_reservations_arc);
    Ok(RetainedBatches::single(batch, output_res))
}

/// Owned execution inputs for [`execute_dict_group_scan`].
struct DictGroupScanCtx {
    /// Immutable grouped-scan specification.
    spec: Arc<FusedDictGroupSpec>,
    /// DataFusion task context supplying memory pool, object store, and config.
    context: Arc<TaskContext>,
    /// Optional single-partition index in `AggregateOutputMode::Partial`.
    partition_filter: Option<usize>,
    /// Optional count-descending Top-K contract.
    top_k: Option<DictTopKSpec>,
    /// Optional `HAVING COUNT(*) >= min_count` lower bound.
    having_count_floor: Option<DictHavingCountFloor>,
    /// Optional REQ-011 work-diagnostic counters.
    work_diag: Option<DictWorkDiagnosticCounts>,
    /// Substrate diagnostic counter handles.
    substrate: DictGroupSubstrateMetrics,
    /// Optional execution-local test hooks.
    #[cfg(test)]
    test_hooks: Option<DictExecTestHooks>,
}

/// Runs the dictionary-domain grouped scan across bounded parallel
/// `MorselScheduler` + `JoinSet` workers (`W = min(target_partitions, actual_morsels)`,
/// restricted to `partition_filter`'s file group in `Partial` mode) and emits
/// the result [`RecordBatch`]es.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on memory-pool refusal,
/// [`DataFusionError::Execution`] on cancellation or worker join failure, or
/// propagates any object-store, Vortex decoding, or emission error. All sibling
/// workers are aborted and drained before returning any error.
///
/// # Panics
///
/// Panics if the single-partial branch invariant (`partials.len() == 1`) is
/// violated (unreachable).
async fn execute_dict_group_scan(ctx: DictGroupScanCtx) -> DataFusionResult<RetainedBatches> {
    let DictGroupScanCtx {
        spec,
        context,
        partition_filter,
        top_k,
        having_count_floor,
        work_diag,
        substrate,
        #[cfg(test)]
        test_hooks,
    } = ctx;
    let pool = Arc::clone(context.memory_pool());
    #[cfg(test)]
    let cancel_override = test_hooks.as_ref().and_then(|h| h.cancel_override.clone());
    #[cfg(not(test))]
    let cancel_override: Option<CancellationToken> = None;

    let attempt_cancel = cancel_override.or_else(|| {
        crate::oracle::bindings::bindings_for_task(&context)
            .ok()
            .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()))
    });
    // Bind the query-scoped `attempt_cancel` (NEVER the per-partition
    // `CancelOnDropGuard`-backed `exec_cancel`) into the shared `vortex_source`
    // so one partition finishing in `AggregateOutputMode::Partial` cannot
    // cancel concurrent sibling partitions.
    crate::oracle::vortex_scan::bind_source_attempt_context(
        &spec.vortex_source,
        attempt_cancel.clone(),
        Some(Arc::clone(&pool)),
    );

    // Execution-local child cancellation token cancelled on sibling error or
    // early stream drop so CPU workers stop promptly and settle reservations.
    let exec_cancel = match &attempt_cancel {
        Some(parent) => parent.child_token(),
        None => CancellationToken::new(),
    };
    let _exec_cancel_guard = CancelOnDropGuard(exec_cancel.clone());

    if exec_cancel.is_cancelled() {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let filtered_config =
        filter_scan_config_for_partition(&spec.file_scan_config, partition_filter);
    let total_files: usize = filtered_config
        .file_groups
        .iter()
        .map(|fg| fg.files().len())
        .sum();
    if total_files == 0 {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }

    let object_store = context
        .runtime_env()
        .object_store(&spec.file_scan_config.object_store_url)?;

    let target_partitions = context.session_config().target_partitions().max(1);

    if spec.output_mode != AggregateOutputMode::Partial && top_k.is_some_and(|tk| tk.limit == 0) {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }

    if let Some(compact_top_k) =
        is_compact_fingerprint_top_k_eligible(&spec, top_k, having_count_floor)
    {
        match execute_compact_fingerprint_top_k(CompactTopKExecCtx {
            spec: &spec,
            filtered_config: &filtered_config,
            object_store: &object_store,
            target_partitions,
            top_k: compact_top_k,
            work_diag: work_diag.as_ref(),
            substrate: &substrate,
            exec_cancel: &exec_cancel,
            pool: &pool,
            #[cfg(test)]
            test_hooks: test_hooks.as_ref(),
        })
        .await
        {
            Ok(retained) => return Ok(retained),
            Err(DataFusionError::ResourcesExhausted(msg)) => {
                tracing::debug!(
                    reason = %msg,
                    "compact fingerprint-count Top-K path exhausted memory pool; falling back to bounded generic path"
                );
            }
            Err(err) => return Err(err),
        }
    }

    let mut scheduler_reservation = FusedReservation::new("FusedDictGroupExec[scheduler]", &pool);
    let seed_bytes = target_partitions.saturating_mul(size_of::<(usize, Morsel)>());
    let scheduler = Arc::new(MorselScheduler::try_new_per_file_reserved(
        &filtered_config,
        target_partitions,
        seed_bytes,
        &mut scheduler_reservation,
    )?);
    let scan_pool = Arc::new(SharedFileScanPool::try_new_reserved(
        &filtered_config,
        &mut scheduler_reservation,
    )?);

    // Pre-claim up to `target_partitions` seed morsels BEFORE spawning so we
    // spawn exactly `W = min(target_partitions.max(1), actual_morsels)` workers
    // with zero idle tasks and zero startup race between workers.
    let mut seeds: Vec<(usize, Morsel)> = Vec::with_capacity(target_partitions);
    for worker_idx in 0..target_partitions {
        if let Some(morsel) = scheduler.next_for_worker(worker_idx) {
            seeds.push((worker_idx, morsel));
        }
    }
    if seeds.is_empty() {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }

    #[cfg(test)]
    if let Some(ref hooks) = test_hooks {
        hooks.spawned_workers.store(seeds.len(), Ordering::Relaxed);
    }

    let derived_key_cache = spec.key_expr.as_ref().and_then(|expr| {
        let input_schema = Arc::new(arrow::datatypes::Schema::new(vec![Arc::clone(
            &spec.source_field,
        )]));
        matches!(
            detect_native_kernel(expr, &input_schema),
            Some(NativeKernel::PrefixDelimExtract(_))
        )
        .then(|| Arc::new(DerivedDictKeyCache::new(Arc::clone(&pool))))
    });

    let worker_count = seeds.len();
    let shared_worker = Arc::new(MorselWorkerShared {
        scheduler: Arc::clone(&scheduler),
        scan_pool: Arc::clone(&scan_pool),
        spec: Arc::clone(&spec),
        object_store: Arc::clone(&object_store),
        cancel: Some(exec_cancel.clone()),
        work_diag: work_diag.clone(),
        substrate,
        pool: Arc::clone(&pool),
        derived_key_cache,
        #[cfg(test)]
        worker_barrier: test_hooks.as_ref().and_then(|h| h.worker_barrier.clone()),
        #[cfg(test)]
        active_workers: test_hooks.as_ref().map(|h| Arc::clone(&h.active_workers)),
    });
    let mut join_set: JoinSet<DataFusionResult<(DictGroupAccumulator, FusedReservation)>> =
        JoinSet::new();
    for (worker_idx, seed_morsel) in seeds {
        join_set.spawn(run_morsel_worker(
            worker_idx,
            seed_morsel,
            Arc::clone(&shared_worker),
        ));
    }

    let mut partials: Vec<(DictGroupAccumulator, FusedReservation)> =
        Vec::with_capacity(worker_count);
    while let Some(joined) = tokio::select! {
        biased;
        () = exec_cancel.cancelled() => {
            abort_and_drain_join_set(&mut join_set).await;
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = join_set.join_next() => res,
    } {
        let (acc, res) = match joined {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) => {
                exec_cancel.cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(err);
            }
            Err(join_err) => {
                exec_cancel.cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(DataFusionError::Execution(format!(
                    "morsel worker join error: {join_err}"
                )));
            }
        };
        if !acc.is_empty() {
            partials.push((acc, res));
        }
    }

    drop(shared_worker);
    drop(scheduler);
    drop(scheduler_reservation);

    if partials.is_empty() {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }

    if partials.len() == 1 {
        let (acc, acc_res) = partials
            .into_iter()
            .next()
            .expect("single partial branch has one element");
        let mut output_res = FusedReservation::new("FusedDictGroupExec[output]", &pool);
        let batch = acc.emit_batch_with_reservation(
            &EmitBatchOpts {
                output_schema: &spec.output_schema,
                key_output_type: &spec.key_output_type,
                output_mode: spec.output_mode,
                top_k,
                having_count_floor,
                work_diag: work_diag.as_ref(),
            },
            Some(&pool),
            Some((&mut output_res, 0)),
        )?;
        drop(acc);
        drop(acc_res);
        return Ok(RetainedBatches::single(batch, output_res));
    }

    let total_groups: usize = partials.iter().map(|(a, _)| a.len()).sum();
    if total_groups >= PARALLEL_MERGE_THRESHOLD && target_partitions > 1 {
        return merge_partials_parallel_radix(
            partials,
            RadixMergeCtx {
                spec: &spec,
                target_partitions,
                top_k,
                having_count_floor,
                work_diag: work_diag.as_ref(),
                cancel: Some(&exec_cancel),
                pool: &pool,
                #[cfg(test)]
                merge_barrier: None,
                #[cfg(test)]
                merge_stats: None,
            },
        )
        .await;
    }

    // Sequential cached-hash merge into the largest partial accumulator to
    // minimize string arena copies.
    let largest_idx = partials
        .iter()
        .enumerate()
        .max_by_key(|(_, (a, _))| a.len())
        .map_or(0, |(idx, _)| idx);
    let (mut final_acc, mut final_reservation) = partials.swap_remove(largest_idx);

    for (partial, partial_reservation) in partials {
        let reg_growth = final_acc
            .registry_growth_bytes(partial.registry().dicts().len())
            .saturating_add(partial.registry().varbinview_bytes());
        let ext_hint = if final_acc.has_extremum() {
            partial.allocated_bytes()
        } else {
            0
        };
        let merge_budget = final_acc
            .allocated_bytes()
            .saturating_add(final_acc.worst_case_growth_bytes_for_lengths(
                partial.len(),
                partial.keys().keys().iter().map(|k| k.out_of_line_bytes()),
            ))
            .saturating_add(reg_growth)
            .saturating_add(ext_hint);
        final_reservation.sync_exact(merge_budget)?;
        final_acc.merge_from(partial)?;
        drop(partial_reservation);
        final_reservation.sync_exact(final_acc.allocated_bytes())?;
    }

    let mut output_res = FusedReservation::new("FusedDictGroupExec[output]", &pool);
    let batch = final_acc.emit_batch_with_reservation(
        &EmitBatchOpts {
            output_schema: &spec.output_schema,
            key_output_type: &spec.key_output_type,
            output_mode: spec.output_mode,
            top_k,
            having_count_floor,
            work_diag: work_diag.as_ref(),
        },
        Some(&pool),
        Some((&mut output_res, 0)),
    )?;
    drop(final_acc);
    drop(final_reservation);
    Ok(RetainedBatches::single(batch, output_res))
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use arrow::array::{Array as _, Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
    use arrow::record_batch::RecordBatch;
    use datafusion::datasource::listing::PartitionedFile;
    use datafusion::datasource::object_store::ObjectStoreUrl;
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use datafusion::error::DataFusionError;
    use datafusion::execution::TaskContext;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::limit::GlobalLimitExec;
    use datafusion::physical_plan::{ExecutionPlan, collect};
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::local::LocalFileSystem;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjectPath;
    use object_store::{ObjectStore, ObjectStoreExt as _};
    use tokio::sync::Barrier;
    use tokio_util::sync::CancellationToken;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;
    use vortex::session::VortexSession;
    use vortex_datafusion::VortexSource;

    use super::{
        DictExecTestHooks, FusedDictGroupExec, FusedDictGroupSpec, RadixMergeCtx,
        merge_partials_parallel_radix,
    };
    use crate::catalog::iceberg_storage::BifrostIcebergStorage;
    use crate::oracle::exec::HotObjects;
    use crate::oracle::fused::dictionary::countwalk::{
        CompactEmitOpts, CompactLateReduceCtx, CompactTopKCandidate, CompactWorkerRegistry,
        DictGroupAccumulator, DictGroupAggKind, DictRegistry, DictTopKSpec, DictValuesSlice,
        compact_candidates_allocated_bytes, reduce_and_emit_compact_top_k_candidates,
    };
    use crate::oracle::fused::memory::FusedReservation;
    use crate::oracle::fused::spec::AggregateOutputMode;
    use crate::storage::BifrostStorage;
    use crate::storage::file_cache::{FlatDict, RetainedFlatDict, UncachedFlatDictReservation};
    use crate::vortex::BifrostVortexWriter;

    /// Writes `num_files` dictionary-friendly Vortex files into an in-memory
    /// object store and returns `(store, file_groups, table_schema, session)`.
    async fn build_multi_file_vortex_fixture(
        num_files: usize,
        rows_per_file: usize,
        distinct_urls: usize,
    ) -> (
        Arc<dyn ObjectStore>,
        Vec<FileGroup>,
        SchemaRef,
        VortexSession,
    ) {
        let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let mut file_groups = Vec::with_capacity(num_files);

        for file_idx in 0..num_files {
            let mut vals: Vec<Option<String>> = Vec::with_capacity(rows_per_file);
            for r in 0..rows_per_file {
                if distinct_urls <= 100 && r % 50 == 0 {
                    vals.push(None);
                } else {
                    let key_id = if distinct_urls <= 100 && r % 5 == 0 {
                        r % 4
                    } else if distinct_urls <= 100 {
                        (file_idx * 7 + r) % distinct_urls
                    } else {
                        (file_idx * rows_per_file + r) % distinct_urls
                    };
                    vals.push(Some(format!(
                        "https://example.com/vortex/dict/group/long-payload-segment/{key_id:06}"
                    )));
                }
            }
            let arr = Arc::new(StringArray::from(vals));
            let rb = RecordBatch::try_new(Arc::clone(&schema), vec![arr]).expect("record batch");
            let vx_arr = session
                .arrow()
                .from_arrow_record_batch(rb, &schema)
                .expect("from arrow");
            let mut buf = Vec::new();
            session
                .write_options()
                .write(&mut buf, vx_arr.to_array_stream())
                .await
                .expect("write vortex");
            let path = format!("part-{file_idx}.vortex");
            let size = u64::try_from(buf.len()).expect("size fits u64");
            store
                .put(
                    &ObjectPath::from(path.as_str()),
                    bytes::Bytes::from(buf).into(),
                )
                .await
                .expect("put file");
            file_groups.push(FileGroup::new(vec![PartitionedFile::new(path, size)]));
        }

        (store, file_groups, schema, session)
    }

    /// Builds a [`FusedDictGroupSpec`] over `file_groups` for unit tests.
    fn make_spec(
        table_schema: &SchemaRef,
        file_groups: Vec<FileGroup>,
        session: &VortexSession,
        output_mode: AggregateOutputMode,
    ) -> FusedDictGroupSpec {
        let url = ObjectStoreUrl::parse("memory://test").expect("url");
        let source = Arc::new(VortexSource::new(
            datafusion_datasource::TableSchema::from(Arc::clone(table_schema)),
            session.clone(),
        ));
        let fsc = FileScanConfigBuilder::new(url, Arc::clone(&source) as Arc<_>)
            .with_file_groups(file_groups)
            .build();
        let out_schema = Arc::new(Schema::new(vec![
            Field::new("url", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));
        FusedDictGroupSpec {
            file_scan_config: fsc,
            vortex_source: source,
            source_scan_col: 0,
            source_field: Arc::clone(&table_schema.fields()[0]),
            key_expr: None,
            key_output_type: DataType::Utf8,
            aggs: vec![DictGroupAggKind::CountStar],
            output_mode,
            output_schema: out_schema,
            has_filter: false,
        }
    }

    /// Builds a [`FusedDictGroupExec`] with optional `top_k` for unit tests.
    fn make_exec(
        table_schema: &SchemaRef,
        file_groups: Vec<FileGroup>,
        session: &VortexSession,
        output_mode: AggregateOutputMode,
        top_k: Option<DictTopKSpec>,
    ) -> FusedDictGroupExec {
        FusedDictGroupExec::from_spec(make_spec(table_schema, file_groups, session, output_mode))
            .with_top_k(top_k)
    }

    /// Collects emitted `(key, count)` batches into an order-independent map.
    fn batches_to_map(batches: &[RecordBatch]) -> BTreeMap<Option<String>, i64> {
        let mut out = BTreeMap::new();
        for batch in batches {
            let keys = batch
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("keys");
            let counts = batch
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("counts");
            for r in 0..batch.num_rows() {
                let k = (!keys.is_null(r)).then(|| keys.value(r).to_owned());
                *out.entry(k).or_insert(0) += counts.value(r);
            }
        }
        out
    }

    /// Class B proof: live multi-worker execution across widths W = 1, 2, 4
    /// produces identical results, proves deterministic concurrent overlap via
    /// an execution-local barrier (`Barrier::new(2)`), and proves exact
    /// morsel-based worker bounding (`W = 1` on a single-morsel file even when
    /// `target_partitions = 4`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_morsel_workers_width_invariance_and_concurrency() {
        let (store, file_groups, schema, session) =
            build_multi_file_vortex_fixture(4, 2_000, 40).await;
        let url = ObjectStoreUrl::parse("memory://test").expect("url");

        let mut baseline_map: Option<BTreeMap<Option<String>, i64>> = None;

        for width in [1_usize, 2, 4] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let rt = RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build_arc()
                .expect("runtime");
            rt.register_object_store(url.as_ref(), Arc::clone(&store));
            let ctx = SessionContext::new_with_config_rt(
                SessionConfig::new().with_target_partitions(width),
                rt,
            );
            let hooks = DictExecTestHooks {
                worker_barrier: (width == 2).then(|| Arc::new(Barrier::new(2))),
                ..DictExecTestHooks::default()
            };
            let exec = Arc::new(
                make_exec(
                    &schema,
                    file_groups.clone(),
                    &session,
                    AggregateOutputMode::Single,
                    None,
                )
                .with_test_hooks(hooks.clone()),
            );
            let batches =
                tokio::time::timeout(Duration::from_secs(5), collect(exec, ctx.task_ctx()))
                    .await
                    .expect("workers must overlap concurrently without deadlock")
                    .expect("collect");
            assert_eq!(hooks.spawned_workers.load(Ordering::Relaxed), width);
            assert_eq!(
                pool.reserved(),
                0,
                "all governed memory must be released after completion"
            );

            let map = batches_to_map(&batches);
            assert_eq!(map.values().sum::<i64>(), 8_000);
            if let Some(ref expected) = baseline_map {
                assert_eq!(&map, expected, "output must be invariant across W={width}");
            } else {
                baseline_map = Some(map);
            }
        }

        // Single small file (1 morsel) with target_partitions = 4 MUST spawn
        // exactly W = 1 worker (zero idle workers).
        let (store1, fg1, schema1, session1) = build_multi_file_vortex_fixture(1, 200, 10).await;
        let rt1 = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024)))
            .build_arc()
            .expect("runtime");
        rt1.register_object_store(url.as_ref(), store1);
        let ctx1 =
            SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(4), rt1);
        let hooks1 = DictExecTestHooks::default();
        let exec1 = Arc::new(
            make_exec(&schema1, fg1, &session1, AggregateOutputMode::Single, None)
                .with_test_hooks(hooks1.clone()),
        );
        let _ = collect(exec1, ctx1.task_ctx())
            .await
            .expect("collect 1-morsel");
        assert_eq!(
            hooks1.spawned_workers.load(Ordering::Relaxed),
            1,
            "1-morsel scan must spawn exactly W = 1 worker, not target_partitions"
        );
    }

    /// Class A + C proof: typed `DictTopKSpec` emits and materializes ONLY
    /// `<= limit + offset` string rows in `Single` mode, and NEVER prunes
    /// groups in `Partial` mode.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn top_k_bound_limits_emitted_rows_in_single_and_preserves_all_in_partial() {
        let (store, file_groups, schema, session) =
            build_multi_file_vortex_fixture(4, 1_000, 40).await;
        let url = ObjectStoreUrl::parse("memory://test").expect("url");
        let rt = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024)))
            .build_arc()
            .expect("runtime");
        rt.register_object_store(url.as_ref(), Arc::clone(&store));
        let ctx =
            SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(4), rt);

        let full_exec = Arc::new(make_exec(
            &schema,
            file_groups.clone(),
            &session,
            AggregateOutputMode::Single,
            None,
        ));
        let full_map = batches_to_map(&collect(full_exec, ctx.task_ctx()).await.expect("full"));
        assert_eq!(full_map.len(), 41); // 40 URLs + NULL

        let top_k = DictTopKSpec {
            limit: 12,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        };
        let top_exec = Arc::new(make_exec(
            &schema,
            file_groups.clone(),
            &session,
            AggregateOutputMode::Single,
            Some(top_k),
        ));
        assert_eq!(top_exec.top_k(), Some(top_k));
        let top_batches = collect(top_exec, ctx.task_ctx()).await.expect("top-k");
        let emitted_rows: usize = top_batches.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(emitted_rows, 12);
        let key_col = top_batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("keys");
        let expected_bytes: usize = (0..key_col.len()).map(|i| key_col.value(i).len()).sum();
        assert_eq!(key_col.value_data().len(), expected_bytes);

        // Verify Partial mode preserves all groups across its partitions.
        let partial_exec = Arc::new(make_exec(
            &schema,
            file_groups,
            &session,
            AggregateOutputMode::Partial,
            Some(top_k),
        ));
        let partial_batches = collect(partial_exec, ctx.task_ctx())
            .await
            .expect("partial");
        let partial_map = batches_to_map(&partial_batches);
        assert_eq!(partial_map, full_map);
    }

    /// Class C + D proof: exercises the production `>= 16_384`-group parallel
    /// radix merge path end-to-end (full emission + Top-K pre-materialization),
    /// radix merge OOM pre-admission refusal, and in-flight worker cancellation
    /// settling all sibling reservations to `0`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn high_cardinality_radix_merge_success_oom_and_cancellation() {
        // 1. High-cardinality (>= 16_384 groups) parallel radix merge success + Top-K.
        let (store, file_groups, schema, session) =
            build_multi_file_vortex_fixture(2, 10_000, 20_000).await;
        let url = ObjectStoreUrl::parse("memory://test").expect("url");
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
        let rt = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("runtime");
        rt.register_object_store(url.as_ref(), Arc::clone(&store));
        let ctx =
            SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), rt);

        let full_exec = Arc::new(make_exec(
            &schema,
            file_groups.clone(),
            &session,
            AggregateOutputMode::Single,
            None,
        ));
        let full_batches = collect(full_exec, ctx.task_ctx())
            .await
            .expect("radix full");
        let full_map = batches_to_map(&full_batches);
        let mut expected_map: BTreeMap<Option<String>, i64> = BTreeMap::new();
        for file_idx in 0..2_usize {
            for r in 0..10_000_usize {
                let key_id = (file_idx * 10_000 + r) % 20_000;
                let key = Some(format!(
                    "https://example.com/vortex/dict/group/long-payload-segment/{key_id:06}"
                ));
                *expected_map.entry(key).or_insert(0) += 1;
            }
        }
        assert_eq!(
            full_map, expected_map,
            "high-cardinality radix merge must match independent oracle for all 20,000 groups"
        );
        assert_eq!(pool.reserved(), 0);

        let top_k = DictTopKSpec {
            limit: 15,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        };
        let top_exec = Arc::new(make_exec(
            &schema,
            file_groups.clone(),
            &session,
            AggregateOutputMode::Single,
            Some(top_k),
        ));
        let top_batches = collect(top_exec, ctx.task_ctx())
            .await
            .expect("radix top-k");
        let top_rows: usize = top_batches.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(top_rows, 15);
        let top_key_col = top_batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("keys");
        let top_cnt_col = top_batches[0]
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("counts");
        let actual_top: Vec<(Option<String>, i64)> = (0..top_key_col.len())
            .map(|i| {
                let k = (!top_key_col.is_null(i)).then(|| top_key_col.value(i).to_owned());
                (k, top_cnt_col.value(i))
            })
            .collect();
        let mut expected_top: Vec<(Option<String>, i64)> = expected_map.into_iter().collect();
        expected_top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        expected_top.truncate(15);
        assert_eq!(
            actual_top, expected_top,
            "radix Top-K winners must match independent oracle in exact (count DESC, key ASC) order"
        );
        let expected_bytes: usize = (0..top_key_col.len())
            .map(|i| top_key_col.value(i).len())
            .sum();
        assert_eq!(top_key_col.value_data().len(), expected_bytes);
        assert_eq!(pool.reserved(), 0);

        // 1b. Immediate per-partition Top-K pruning drops each completed radix
        //     partition's full destination memory before moving to the next
        //     partition, keeping peak reserved memory strictly below full-merge
        //     retention while producing exact oracle winners.
        let spec_topk = Arc::new(make_spec(
            &schema,
            file_groups.clone(),
            &session,
            AggregateOutputMode::Single,
        ));
        let source_field_topk = Arc::clone(&schema.fields()[0]);
        let build_skewed_partial = |worker_id: usize, mem_pool: &Arc<dyn MemoryPool>| {
            let mut vals: Vec<String> = Vec::with_capacity(20_500);
            // 10 hot keys with distinct cross-worker counts (worker 0 + worker 1).
            for hot in 0..10_usize {
                let repeats = 20 + hot + worker_id;
                for _ in 0..repeats {
                    vals.push(format!(
                        "https://example.com/radix/topk/hot-winner-payload/{hot:06}/{}",
                        "h".repeat(80)
                    ));
                }
            }
            // 20,000 disjoint cold long-URL keys per worker (40,000 cold total).
            let base = worker_id * 20_000;
            for cold in base..base + 20_000 {
                vals.push(format!(
                    "https://example.com/radix/topk/cold-loser-payload/{cold:06}/{}",
                    "c".repeat(80)
                ));
            }
            let arr: arrow::array::ArrayRef = Arc::new(StringArray::from(vals));
            let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
            acc.consume_fallback_arrow(&arr, None, &source_field_topk, None, None)
                .expect("consume skewed");
            let mut res = FusedReservation::new("test-radix-skewed-src", mem_pool);
            res.sync_exact(acc.allocated_bytes())
                .expect("admit skewed src");
            (acc, res)
        };

        let full_peak_pool = Arc::new(crate::oracle::fused::test_support::PeakTrackingPool::new(
            Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024)),
        ));
        let full_pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&full_peak_pool) as Arc<dyn MemoryPool>;
        let fp0 = build_skewed_partial(0, &full_pool_dyn);
        let fp1 = build_skewed_partial(1, &full_pool_dyn);
        let full_merged = merge_partials_parallel_radix(
            vec![fp0, fp1],
            RadixMergeCtx {
                spec: &spec_topk,
                target_partitions: 1,
                top_k: None,
                having_count_floor: None,
                work_diag: None,
                cancel: None,
                pool: &full_pool_dyn,
                merge_barrier: None,
                merge_stats: None,
            },
        )
        .await
        .expect("full skewed merge");
        assert!(
            full_pool_dyn.reserved() > 0,
            "full merge output batches must remain reserved until dropped or yielded"
        );
        drop(full_merged);
        let full_peak = full_peak_pool.peak_reserved();
        assert_eq!(full_pool_dyn.reserved(), 0);

        let topk_peak_pool = Arc::new(crate::oracle::fused::test_support::PeakTrackingPool::new(
            Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024)),
        ));
        let topk_pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&topk_peak_pool) as Arc<dyn MemoryPool>;
        let tp0 = build_skewed_partial(0, &topk_pool_dyn);
        let tp1 = build_skewed_partial(1, &topk_pool_dyn);
        let topk_merged = merge_partials_parallel_radix(
            vec![tp0, tp1],
            RadixMergeCtx {
                spec: &spec_topk,
                target_partitions: 1,
                top_k: Some(DictTopKSpec {
                    limit: 10,
                    count_agg_idx: 0,
                    key_tie_break: Some((false, false)),
                }),
                having_count_floor: None,
                work_diag: None,
                cancel: None,
                pool: &topk_pool_dyn,
                merge_barrier: None,
                merge_stats: None,
            },
        )
        .await
        .expect("top-k skewed merge")
        .into_batches();
        let topk_peak = topk_peak_pool.peak_reserved();
        assert_eq!(topk_pool_dyn.reserved(), 0);
        assert!(
            topk_peak < full_peak,
            "immediate per-partition Top-K drop must keep peak reservation ({topk_peak}) strictly below full merge peak ({full_peak})"
        );
        // Verify exact ordered winners against independent oracle.
        assert_eq!(topk_merged.len(), 1);
        assert_eq!(topk_merged[0].num_rows(), 10);
        let win_keys = topk_merged[0]
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("win keys");
        let win_cnts = topk_merged[0]
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("win cnts");
        for rank in 0..10_usize {
            let expected_hot = 9 - rank;
            let expected_key = format!(
                "https://example.com/radix/topk/hot-winner-payload/{expected_hot:06}/{}",
                "h".repeat(80)
            );
            let expected_cnt = i64::try_from((20 + expected_hot) + (20 + expected_hot + 1))
                .expect("count fits i64");
            assert_eq!(win_keys.value(rank), expected_key);
            assert_eq!(win_cnts.value(rank), expected_cnt);
        }

        // 2. Radix merge OOM pre-admission refusal settles all reservations to 0.
        let spec = Arc::new(make_spec(
            &schema,
            file_groups.clone(),
            &session,
            AggregateOutputMode::Single,
        ));
        let source_field = Arc::clone(&schema.fields()[0]);
        let build_partial = |offset: usize, mem_pool: &Arc<dyn MemoryPool>| {
            let vals: Vec<String> = (offset..offset + 10_000)
                .map(|i| format!("https://example.com/radix/oom/very-long-url-payload/{i:06}"))
                .collect();
            let arr: arrow::array::ArrayRef = Arc::new(StringArray::from(vals));
            let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
            acc.consume_fallback_arrow(&arr, None, &source_field, None, None)
                .expect("consume");
            let mut res = FusedReservation::new("test-radix-src", mem_pool);
            res.sync_exact(acc.allocated_bytes()).expect("admit src");
            (acc, res)
        };
        let tight_radix_pool: Arc<dyn MemoryPool> =
            Arc::new(GreedyMemoryPool::new(8 * 1024 * 1024));
        let p0 = build_partial(0, &tight_radix_pool);
        let p1 = build_partial(10_000, &tight_radix_pool);
        let src_bytes = tight_radix_pool.reserved();
        assert!(src_bytes > 0);
        // Size `oom_pool` so BOTH sources AND the ~160 KiB scatter buffer are
        // admitted, leaving only 2 KiB (< 1 subdivided leaf) so refusal fires
        // inside a destination merge worker's pre-admission check.
        let scatter_bytes = 20_000_usize
            .saturating_mul(size_of::<(u32, u32)>())
            .saturating_add(2_usize.saturating_mul(size_of::<Vec<(u32, u32)>>()));
        let oom_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(
            src_bytes
                .saturating_add(scatter_bytes)
                .saturating_add(2 * 1024),
        ));
        let oom_p0 = build_partial(0, &oom_pool);
        let oom_p1 = build_partial(10_000, &oom_pool);
        drop((p0, p1));
        assert_eq!(tight_radix_pool.reserved(), 0);

        let radix_err = merge_partials_parallel_radix(
            vec![oom_p0, oom_p1],
            RadixMergeCtx {
                spec: &spec,
                target_partitions: 2,
                top_k: None,
                having_count_floor: None,
                work_diag: None,
                cancel: None,
                pool: &oom_pool,
                merge_barrier: None,
                merge_stats: None,
            },
        )
        .await
        .expect_err("radix merge destination pre-admission must reject under tight memory pool");
        assert!(
            matches!(radix_err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted from radix merge worker, got {radix_err:?}"
        );
        assert_eq!(
            oom_pool.reserved(),
            0,
            "radix merge OOM must settle all reservations to 0"
        );

        // 2b. In-flight radix merge cancellation while merge workers hold
        // admitted destination reservations aborts and drains all merge workers
        // so `reserved() == 0` immediately upon return.
        let radix_cancel_pool: Arc<dyn MemoryPool> =
            Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
        let rc_p0 = build_partial(0, &radix_cancel_pool);
        let rc_p1 = build_partial(10_000, &radix_cancel_pool);
        let pre_merge_bytes = radix_cancel_pool.reserved().saturating_add(scatter_bytes);
        let radix_cancel_token = CancellationToken::new();
        let radix_merge_barrier = Arc::new(Barrier::new(3));
        let spec_rc = Arc::clone(&spec);
        let pool_rc = Arc::clone(&radix_cancel_pool);
        let token_rc = radix_cancel_token.clone();
        let barrier_rc = Arc::clone(&radix_merge_barrier);
        let radix_handle = tokio::spawn(async move {
            merge_partials_parallel_radix(
                vec![rc_p0, rc_p1],
                RadixMergeCtx {
                    spec: &spec_rc,
                    target_partitions: 2,
                    top_k: None,
                    having_count_floor: None,
                    work_diag: None,
                    cancel: Some(&token_rc),
                    pool: &pool_rc,
                    merge_barrier: Some(barrier_rc),
                    merge_stats: None,
                },
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while radix_cancel_pool.reserved() <= pre_merge_bytes {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("merge workers should admit destination reservations");
        radix_cancel_token.cancel();
        let rc_err = radix_handle
            .await
            .expect("join")
            .expect_err("cancelled radix merge must return error");
        assert!(
            matches!(rc_err, DataFusionError::Execution(ref msg) if msg.contains("cancelled")),
            "expected radix merge cancellation error, got {rc_err:?}"
        );
        assert_eq!(
            radix_cancel_pool.reserved(),
            0,
            "cancelled radix merge must drain all merge workers and settle to 0"
        );

        // 3. In-flight cancellation while sibling workers hold admitted memory
        // aborts and drains all siblings so reserved() == 0 on return.
        let cancel_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let cancel_rt = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&cancel_pool))
            .build_arc()
            .expect("runtime");
        cancel_rt.register_object_store(url.as_ref(), store);
        let cancel_ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            cancel_rt,
        );
        let cancel_token = CancellationToken::new();
        let cancel_barrier = Arc::new(Barrier::new(3));
        let hooks = DictExecTestHooks {
            worker_barrier: Some(Arc::clone(&cancel_barrier)),
            cancel_override: Some(cancel_token.clone()),
            ..DictExecTestHooks::default()
        };
        let cancel_exec = Arc::new(
            make_exec(
                &schema,
                file_groups,
                &session,
                AggregateOutputMode::Single,
                None,
            )
            .with_test_hooks(hooks),
        );
        let task_ctx = cancel_ctx.task_ctx();
        let handle = tokio::spawn(async move { collect(cancel_exec, task_ctx).await });

        tokio::time::timeout(Duration::from_secs(5), async {
            while cancel_pool.reserved() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("workers should admit memory");
        assert!(cancel_pool.reserved() > 0);

        cancel_token.cancel();
        let cancel_err = handle
            .await
            .expect("join")
            .expect_err("cancelled execution must return error");
        assert!(
            matches!(cancel_err, DataFusionError::Execution(ref msg) if msg.contains("cancelled")),
            "expected cancellation error, got {cancel_err:?}"
        );
        assert_eq!(
            cancel_pool.reserved(),
            0,
            "all sibling worker reservations must settle to 0 before cancellation returns"
        );
    }

    /// Class D proof: tight `MemoryPool` rejects execution with
    /// `ResourcesExhausted` BEFORE allocating scratch/accumulators and settles
    /// reserved bytes back to `0`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tight_memory_pool_rejects_before_allocation_and_releases_to_zero() {
        let (store, file_groups, schema, session) =
            build_multi_file_vortex_fixture(2, 500, 40).await;
        let url = ObjectStoreUrl::parse("memory://test").expect("url");
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256));
        let rt = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&tight_pool))
            .build_arc()
            .expect("runtime");
        rt.register_object_store(url.as_ref(), store);
        let ctx =
            SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), rt);
        let exec = Arc::new(make_exec(
            &schema,
            file_groups,
            &session,
            AggregateOutputMode::Single,
            None,
        ));

        let err = collect(exec, ctx.task_ctx())
            .await
            .expect_err("tight memory pool must reject before allocation");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
        assert_eq!(
            tight_pool.reserved(),
            0,
            "tight pool reservation must settle to 0 after failure"
        );
    }

    /// Non-cheatable proof (b): bounded merge workers reuse a single
    /// destination table across radix partitions and recursively subdivide
    /// in-place under a tight [`PeakTrackingPool`] budget while preserving
    /// exact SQL counts and zero `StringArena` bytes for dictionary-origin keys.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn bounded_merge_reuses_table_and_recursively_subdivides_under_tight_peak_pool() {
        use vortex::buffer::Buffer;
        use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

        use super::RadixMergeStats;
        use crate::oracle::fused::dictionary::countwalk::DictValuesSlice;
        use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
        use crate::oracle::fused::test_support::PeakTrackingPool;
        use crate::storage::file_cache::{FlatDict, RetainedFlatDict, UncachedFlatDictReservation};

        let (_, file_groups, schema, session) = build_multi_file_vortex_fixture(1, 10, 5).await;
        let spec = Arc::new(make_spec(
            &schema,
            file_groups,
            &session,
            AggregateOutputMode::Single,
        ));
        let source_field = Arc::clone(&schema.fields()[0]);
        let aggs = vec![DictGroupAggKind::CountStar];

        // Build two dictionary-origin worker partials backed by file-cache
        // style `RetainedFlatDict` (20,000 long URLs each, 10,000 overlapping
        // => 30,000 distinct groups, ZERO StringArena bytes).
        let build_dict_partial = |start_id: usize,
                                  pool: &Arc<dyn MemoryPool>|
         -> (DictGroupAccumulator, FusedReservation) {
            let n = 20_000_usize;
            let mut offsets: Vec<u32> = Vec::with_capacity(n + 1);
            let mut bytes: Vec<u8> = Vec::with_capacity(n * 64);
            offsets.push(0);
            for i in start_id..start_id + n {
                let s = format!("https://bounded-merge.example.com/radix/subdiv/path/{i:08}");
                bytes.extend_from_slice(s.as_bytes());
                offsets.push(u32::try_from(bytes.len()).expect("offset fits u32"));
            }
            let flat = FlatDict {
                offsets: Buffer::from(offsets),
                bytes,
                is_sorted: true,
                empty_code: None,
                is_binary: false,
            };
            let slice = DictValuesSlice::Flat(RetainedFlatDict::Uncached(Arc::new(
                UncachedFlatDictReservation {
                    flat,
                    reservation: None,
                },
            )));
            let mut counter = SliceCodeCounter::default();
            counter.prepare_for_dict(n);
            let codes: Vec<u32> = (0..n)
                .map(|i| u32::try_from(i).expect("code fits u32"))
                .collect();
            counter
                .consume_tile(PrimitiveTile {
                    values: &codes,
                    validity: TileValidity::AllValid,
                })
                .expect("consume tile");
            let mut acc = DictGroupAccumulator::new(&aggs);
            acc.consume_live_codes(slice, &counter, &source_field, None, None, None)
                .expect("consume live codes");
            assert_eq!(
                acc.keys().arena().allocated_bytes(),
                0,
                "dictionary-origin partial must allocate ZERO StringArena bytes"
            );
            let mut res = FusedReservation::new("partial", pool);
            res.sync_exact(acc.allocated_bytes())
                .expect("admit partial");
            (acc, res)
        };

        // Measure partial + scatter baseline to set a tight finite pool limit
        // that admits retained output batches (~2.2 MiB for 30,000 emitted
        // URLs) while forcing recursive subdivision and bounded table reuse.
        let probe_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let (p0_probe, r0_probe) = build_dict_partial(0, &probe_pool);
        let (p1_probe, r1_probe) = build_dict_partial(10_000, &probe_pool);
        let base_bytes = p0_probe
            .allocated_bytes()
            .saturating_add(p1_probe.allocated_bytes());
        drop((p0_probe, r0_probe, p1_probe, r1_probe));

        // 40,000 scatter entries × 8 bytes = ~320 KiB, plus ~2.5 MiB for the
        // 30,000 emitted output rows retained on `local_batches_res`, plus
        // 256 KiB working-set headroom forcing multi-level recursive
        // subdivision and bounded destination table reuse across leaves.
        let scatter_est = 40_000_usize * size_of::<(u32, u32)>() + 16 * 1024;
        let output_batches_est = 30_000_usize * 84;
        let tight_limit = base_bytes
            .saturating_add(scatter_est)
            .saturating_add(output_batches_est)
            .saturating_add(256 * 1024);

        let peak_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
            tight_limit,
        ))));
        let pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&peak_pool) as Arc<_>;
        let p0 = build_dict_partial(0, &pool_dyn);
        let p1 = build_dict_partial(10_000, &pool_dyn);
        let stats = Arc::new(RadixMergeStats::default());

        let batches = merge_partials_parallel_radix(
            vec![p0, p1],
            RadixMergeCtx {
                spec: &spec,
                target_partitions: 2,
                top_k: None,
                having_count_floor: None,
                work_diag: None,
                cancel: None,
                pool: &pool_dyn,
                merge_barrier: None,
                merge_stats: Some(Arc::clone(&stats)),
            },
        )
        .await
        .expect("bounded radix merge with recursive subdivision must succeed")
        .into_batches();

        assert_eq!(peak_pool.reserved(), 0, "pool must settle to 0");
        assert!(
            peak_pool.peak_reserved() <= tight_limit,
            "peak reserved {} exceeded tight limit {tight_limit}",
            peak_pool.peak_reserved()
        );
        let subdivisions = stats.subdivisions.load(Ordering::Relaxed);
        let max_depth = stats.max_depth.load(Ordering::Relaxed);
        let leaf_merges = stats.leaf_merges.load(Ordering::Relaxed);
        let dest_grows = stats.dest_table_grows.load(Ordering::Relaxed);
        assert!(
            subdivisions > 0 && max_depth >= 1,
            "expected recursive subdivision under tight pool, got subdivisions={subdivisions}, max_depth={max_depth}"
        );
        assert!(
            leaf_merges > dest_grows,
            "expected bounded destination table reuse across leaves (leaf_merges={leaf_merges} > dest_grows={dest_grows})"
        );

        let merged_map = batches_to_map(&batches);
        assert_eq!(merged_map.len(), 30_000);
        // 0..10_000 appear once, 10_000..20_000 appear twice, 20_000..30_000 appear once.
        let key_once = Some(format!(
            "https://bounded-merge.example.com/radix/subdiv/path/{:08}",
            42
        ));
        let key_twice = Some(format!(
            "https://bounded-merge.example.com/radix/subdiv/path/{:08}",
            15_000
        ));
        assert_eq!(merged_map.get(&key_once).copied(), Some(1));
        assert_eq!(merged_map.get(&key_twice).copied(), Some(2));
    }

    /// Non-cheatable proof (d): live multi-worker overlap proven through
    /// [`ControlledObjectStore::with_overlap_barrier`] and live in-flight
    /// cancellation while workers are parked inside object-store I/O settling
    /// both [`PeakTrackingPool::reserved`] and [`ControlledObjectStore::current_active`]
    /// to `0`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn live_multi_worker_overlap_and_in_flight_cancellation_via_controlled_object_store() {
        use tokio::sync::{Notify, watch};

        use crate::oracle::fused::test_support::{ControlledObjectStore, PeakTrackingPool};

        let (raw_store, file_groups, schema, session) =
            build_multi_file_vortex_fixture(4, 1_000, 32).await;
        let url = ObjectStoreUrl::parse("memory://test").expect("url");

        // 1. Live concurrent overlap proof via ControlledObjectStore barrier.
        let controlled_overlap = Arc::new(ControlledObjectStore::with_overlap_barrier(
            Arc::clone(&raw_store),
            2,
        ));
        let overlap_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
            64 * 1024 * 1024,
        ))));
        let overlap_rt = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&overlap_pool) as Arc<dyn MemoryPool>)
            .build_arc()
            .expect("runtime");
        overlap_rt.register_object_store(
            url.as_ref(),
            Arc::clone(&controlled_overlap) as Arc<dyn ObjectStore>,
        );
        let overlap_ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(4),
            overlap_rt,
        );
        let exec = Arc::new(make_exec(
            &schema,
            file_groups.clone(),
            &session,
            AggregateOutputMode::Single,
            None,
        ));
        let batches = collect(exec, overlap_ctx.task_ctx())
            .await
            .expect("overlapping multi-worker scan must succeed");
        let total_rows: i64 = batches_to_map(&batches).values().sum();
        assert_eq!(total_rows, 4_000);
        assert!(
            controlled_overlap.peak_active() >= 2,
            "expected >= 2 simultaneous live workers in object-store reads, got {}",
            controlled_overlap.peak_active()
        );
        assert_eq!(controlled_overlap.current_active(), 0);
        assert_eq!(overlap_pool.reserved(), 0);

        // 2. Live in-flight cancellation while 2 workers are parked inside I/O
        //    and holding admitted FusedReservations.
        let park_ready = Arc::new(Notify::new());
        let (_release_tx, release_rx) = watch::channel(false);
        let controlled_park = Arc::new(
            ControlledObjectStore::with_overlap_barrier(raw_store, 0).with_park_gate(
                2,
                Arc::clone(&park_ready),
                release_rx,
            ),
        );
        let cancel_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
            64 * 1024 * 1024,
        ))));
        let cancel_rt = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&cancel_pool) as Arc<dyn MemoryPool>)
            .build_arc()
            .expect("runtime");
        cancel_rt.register_object_store(
            url.as_ref(),
            Arc::clone(&controlled_park) as Arc<dyn ObjectStore>,
        );
        let cancel_ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(4),
            cancel_rt,
        );
        let cancel_token = CancellationToken::new();
        let cancel_exec = Arc::new(
            make_exec(
                &schema,
                file_groups,
                &session,
                AggregateOutputMode::Single,
                None,
            )
            .with_test_hooks(DictExecTestHooks {
                cancel_override: Some(cancel_token.clone()),
                ..DictExecTestHooks::default()
            }),
        );
        let task_ctx = cancel_ctx.task_ctx();
        let handle = tokio::spawn(async move { collect(cancel_exec, task_ctx).await });

        tokio::time::timeout(Duration::from_secs(5), park_ready.notified())
            .await
            .expect("2 workers should park concurrently inside ControlledObjectStore");
        assert!(
            cancel_pool.reserved() > 0,
            "parked workers must hold live admitted reservations before cancellation"
        );
        cancel_token.cancel();

        let err = handle
            .await
            .expect("join")
            .expect_err("cancelled execution must return error");
        assert!(
            matches!(err, DataFusionError::Execution(ref msg) if msg.contains("cancelled")),
            "expected cancellation error, got {err:?}"
        );
        assert_eq!(
            cancel_pool.reserved(),
            0,
            "cancelled execution must settle PeakTrackingPool reserved bytes to 0"
        );
        assert_eq!(
            controlled_park.current_active(),
            0,
            "cancelled execution must drain all parked object-store reads to 0"
        );
    }

    /// Verifies that radix partition bucket selection and recursive subdivision
    /// bits are strictly disjoint from `FlatTagTable`'s 7-bit H2 tag
    /// (`hash >> 57`), so every partition bucket preserves full 7-bit H2 SIMD
    /// entropy across `2..=4,096` partitions.
    #[test]
    fn radix_partition_and_subdivision_bits_are_disjoint_from_h2_tag() {
        use super::{
            RADIX_HASH_BIT_END, RADIX_HASH_BIT_OFFSET, RADIX_HASH_MAX_BITS, radix_partition_index,
            radix_subdiv_bit_pos,
        };

        // 1. Changing any bit in `hash >> 57` (all 128 H2 tags) must NEVER
        //    alter `radix_partition_index(hash, num_parts)`.
        for num_parts in [2_usize, 16, 64, 128, 4_096] {
            for target_part in [0_usize, 1, num_parts / 2, num_parts - 1] {
                let base_hash = (u64::try_from(target_part).expect("part fits u64")
                    << RADIX_HASH_BIT_OFFSET)
                    | 0x0000_0000_00AB_CDEF_u64;
                let mut seen_h2_tags = [false; 128];
                for h2 in 0_u64..128 {
                    let hash = (h2 << 57) | base_hash;
                    assert_eq!(
                        radix_partition_index(hash, num_parts),
                        target_part,
                        "H2 tag {h2} must not correlate with partition bucket for num_parts={num_parts}"
                    );
                    let extracted_h2 = usize::try_from(hash >> 57).expect("h2 fits usize");
                    seen_h2_tags[extracted_h2] = true;
                }
                assert!(
                    seen_h2_tags.iter().all(|&seen| seen),
                    "all 128 H2 tags must remain reachable within bucket {target_part} at num_parts={num_parts}"
                );
            }
        }

        // 2. Every recursive subdivision bit position must stay strictly inside
        //    `24..57`, never touching H2 tag bits `57..=63` or low table bits `0..24`.
        for step in 0..RADIX_HASH_MAX_BITS {
            let bit_pos = radix_subdiv_bit_pos(step);
            assert!(
                (RADIX_HASH_BIT_OFFSET..RADIX_HASH_BIT_END).contains(&bit_pos),
                "subdivision step {step} chose out-of-range bit {bit_pos}"
            );
            assert!(
                bit_pos < 57,
                "subdivision bit {bit_pos} must never overlap FlatTagTable H2 tag bits 57..=63"
            );
        }
    }

    /// Live concurrent radix merge overlap proof: spawns `>= 2` merge workers
    /// synchronized through `Barrier::new(2)` inside `merge_partials_parallel_radix`,
    /// proving real simultaneous merge execution (would deadlock if sequential
    /// or `< 2` workers) and exact output + memory settlement.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn live_concurrent_radix_merge_overlap_with_barrier() {
        use super::RadixMergeStats;

        let (_, file_groups, schema, session) = build_multi_file_vortex_fixture(1, 10, 5).await;
        let spec = Arc::new(make_spec(
            &schema,
            file_groups,
            &session,
            AggregateOutputMode::Single,
        ));
        let source_field = Arc::clone(&schema.fields()[0]);
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));

        let build_partial = |offset: usize| {
            let vals: Vec<String> = (offset..offset + 10_000)
                .map(|i| format!("https://overlap.example.com/radix/key/{i:06}"))
                .collect();
            let arr: arrow::array::ArrayRef = Arc::new(StringArray::from(vals));
            let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
            acc.consume_fallback_arrow(&arr, None, &source_field, None, None)
                .expect("consume");
            let mut res = FusedReservation::new("test-overlap-src", &pool);
            res.sync_exact(acc.allocated_bytes()).expect("admit src");
            (acc, res)
        };

        let p0 = build_partial(0);
        let p1 = build_partial(5_000);
        let stats = Arc::new(RadixMergeStats::default());
        let barrier = Arc::new(Barrier::new(2));

        let retained = tokio::time::timeout(
            Duration::from_secs(5),
            merge_partials_parallel_radix(
                vec![p0, p1],
                RadixMergeCtx {
                    spec: &spec,
                    target_partitions: 2,
                    top_k: None,
                    having_count_floor: None,
                    work_diag: None,
                    cancel: None,
                    pool: &pool,
                    merge_barrier: Some(barrier),
                    merge_stats: Some(Arc::clone(&stats)),
                },
            ),
        )
        .await
        .expect("2 merge workers must overlap concurrently at Barrier::new(2) without deadlock")
        .expect("concurrent radix merge must succeed");

        assert!(
            stats.merge_workers_spawned.load(Ordering::Relaxed) >= 2,
            "expected merge_workers_spawned >= 2, got {}",
            stats.merge_workers_spawned.load(Ordering::Relaxed)
        );
        assert!(
            pool.reserved() > 0,
            "output batches must retain memory reservation until yielded or dropped"
        );
        let batches = retained.into_batches();
        assert_eq!(
            pool.reserved(),
            0,
            "dropping RetainedBatches must settle pool to 0"
        );
        let merged = batches_to_map(&batches);
        assert_eq!(merged.len(), 15_000);
        assert_eq!(merged.values().sum::<i64>(), 20_000);
    }

    /// Live output-reservation retention proof: executes `FusedDictGroupExec`
    /// over a multi-batch radix merge, polls the first batch from the live
    /// stream while unemitted batches remain buffered inside the stream,
    /// verifies `pool.reserved() > 0` while unemitted batches sit in the
    /// stream, and verifies `pool.reserved() == 0` immediately on stream drop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn live_output_reservation_retained_while_unemitted_batch_sits_in_stream_and_settles_on_drop()
     {
        use datafusion::physical_plan::ExecutionPlan as _;
        use futures_util::StreamExt as _;

        let (store, file_groups, schema, session) =
            build_multi_file_vortex_fixture(2, 10_000, 20_000).await;
        let url = ObjectStoreUrl::parse("memory://test").expect("url");
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
        let rt = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("runtime");
        rt.register_object_store(url.as_ref(), store);
        let ctx =
            SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), rt);
        let exec = Arc::new(make_exec(
            &schema,
            file_groups,
            &session,
            AggregateOutputMode::Single,
            None,
        ));

        let mut stream = exec.execute(0, ctx.task_ctx()).expect("execute stream");
        let first_batch = stream
            .next()
            .await
            .expect("stream must yield at least one batch")
            .expect("first batch must succeed");
        assert!(first_batch.num_rows() > 0);
        assert!(
            pool.reserved() > 0,
            "unemitted batches sitting in stream must keep pool.reserved() > 0"
        );

        drop(stream);
        assert_eq!(
            pool.reserved(),
            0,
            "dropping stream with unemitted batches must immediately settle pool.reserved() to 0"
        );
    }

    /// Single-batch output-reservation retention proof: verifies that
    /// `RetainedBatches::pop_next()` retains the yielded batch's reservation
    /// across yielding the single/final batch (`pool.reserved() > 0`) and
    /// releases it only on the next poll (EOF -> `None`) or on `drop(stream)`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_output_reservation_retained_across_single_batch_yield_and_settles_on_eof_or_drop()
    {
        use datafusion::physical_plan::ExecutionPlan as _;
        use futures_util::StreamExt as _;

        let (store, file_groups, schema, session) =
            build_multi_file_vortex_fixture(1, 200, 32).await;
        let url = ObjectStoreUrl::parse("memory://test").expect("url");
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let rt = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("runtime");
        rt.register_object_store(url.as_ref(), store);
        let ctx =
            SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(1), rt);
        let exec = Arc::new(make_exec(
            &schema,
            file_groups,
            &session,
            AggregateOutputMode::Single,
            None,
        ));

        // 1. Poll single batch -> reservation stays held until EOF poll.
        let mut stream = exec.execute(0, ctx.task_ctx()).expect("execute stream");
        let batch = stream
            .next()
            .await
            .expect("single-batch stream must yield one batch")
            .expect("batch ok");
        assert!(batch.num_rows() > 0);
        assert!(
            pool.reserved() >= batch.get_array_memory_size() && pool.reserved() > 0,
            "single-batch stream must retain emitted batch reservation until EOF/drop (reserved={}, batch={})",
            pool.reserved(),
            batch.get_array_memory_size()
        );
        assert!(
            stream.next().await.is_none(),
            "single-batch stream must end on second poll"
        );
        assert_eq!(
            pool.reserved(),
            0,
            "single-batch stream must settle pool.reserved() to 0 on EOF"
        );
        drop(stream);

        // 2. Poll single batch -> drop stream directly without polling EOF.
        let mut stream2 = exec.execute(0, ctx.task_ctx()).expect("execute stream 2");
        let batch2 = stream2
            .next()
            .await
            .expect("second run yields one batch")
            .expect("batch 2 ok");
        assert!(
            pool.reserved() >= batch2.get_array_memory_size() && pool.reserved() > 0,
            "emitted final batch reservation must stay held before drop"
        );
        drop(stream2);
        assert_eq!(
            pool.reserved(),
            0,
            "dropping stream holding emitted final batch must settle pool.reserved() to 0"
        );
    }

    /// Multi-partition `AggregateOutputMode::Partial` isolation proof: binds a
    /// REAL warehouse [`VortexSource`] carrying [`VortexAttemptSession`] /
    /// [`VortexAttemptContext`] (so `bind_source_attempt_context` mutates the
    /// live attempt token checked by `TenantVortexReaderFactory`,
    /// `ImmutableSegmentUnwrapCache`, and `FrontCodedDictCache`), keeps
    /// partition 1 deterministically parked inside active scan/preparation via
    /// [`ControlledObjectStore`] while partition 0 completes and drops its
    /// `CancelOnDropGuard`, then releases partition 1 and proves partition 1
    /// finishes cleanly with exact row parity and `0` pool/store settlement.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn partial_mode_concurrent_partitions_do_not_poison_siblings_on_completion() {
        use datafusion::physical_plan::ExecutionPlan as _;
        use futures_util::StreamExt as _;
        use tokio::sync::{Notify, watch};

        use crate::catalog::iceberg_storage::BifrostIcebergStorage;
        use crate::oracle::exec::HotObjects;
        use crate::oracle::fused::test_support::ControlledObjectStore;
        use crate::storage::BifrostStorage;
        use crate::vortex::BifrostVortexWriter;

        let dir = tempfile::tempdir().expect("tempdir");
        let tenant = *crate::oracle::exec::tests::FIXTURE_TENANT;
        let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
        let rows_per_file = 500_usize;
        let distinct_urls = 32_usize;

        // Build 2 sealed warehouse Vortex files (part-0.vortex, part-1.vortex)
        // on disk so TenantVortexReaderFactory + ImmutableSegmentUnwrapCache +
        // FrontCodedDictCache execute the real production warehouse path.
        let mut expected_p0: BTreeMap<Option<String>, i64> = BTreeMap::new();
        let mut expected_p1: BTreeMap<Option<String>, i64> = BTreeMap::new();
        let mut file_sizes = Vec::with_capacity(2);
        for (file_idx, expected_map) in [(0_usize, &mut expected_p0), (1_usize, &mut expected_p1)] {
            let mut vals: Vec<Option<String>> = Vec::with_capacity(rows_per_file);
            for r in 0..rows_per_file {
                let val = if r % 50 == 0 {
                    None
                } else {
                    let key_id = (file_idx * 7 + r) % distinct_urls;
                    Some(format!(
                        "https://example.com/vortex/dict/group/long-payload-segment/{key_id:06}"
                    ))
                };
                *expected_map.entry(val.clone()).or_insert(0) += 1;
                vals.push(val);
            }
            let arr = Arc::new(StringArray::from(vals));
            let rb = RecordBatch::try_new(Arc::clone(&schema), vec![arr]).expect("record batch");
            let rel_path = format!("part-{file_idx}.vortex");
            let rel_path_clone = rel_path.clone();
            let bytes = tokio::task::spawn_blocking(move || {
                let mut writer =
                    BifrostVortexWriter::try_new(Vec::new(), rb.schema_ref(), &rel_path_clone, &[])
                        .expect("writer opens");
                writer.write(&rb).expect("batch writes");
                writer.finish(tenant, None).expect("writer seals").2
            })
            .await
            .expect("join blocking seal");
            let file_path = dir.path().join(&rel_path);
            std::fs::write(&file_path, &bytes).expect("write sealed file");
            file_sizes.push(u64::try_from(bytes.len()).expect("size fits u64"));
        }

        // Bypass part-0.vortex so partition 0 completes freely while partition 1
        // (part-1.vortex) parks deterministically inside ControlledObjectStore.
        let park_ready = Arc::new(Notify::new());
        let (release_tx, release_rx) = watch::channel(false);
        let controlled_holder: Arc<std::sync::OnceLock<Arc<ControlledObjectStore>>> =
            Arc::new(std::sync::OnceLock::new());
        let Ok(raw_storage) = Arc::try_unwrap(BifrostStorage::for_test(dir.path(), true)) else {
            panic!("fresh fixture storage must be unshared");
        };
        let storage = raw_storage.with_objects_for_test({
            let park_ready = Arc::clone(&park_ready);
            let controlled_holder = Arc::clone(&controlled_holder);
            move |inner| {
                let controlled = Arc::new(
                    ControlledObjectStore::with_overlap_barrier(inner, 0)
                        .with_bypass_path("part-0.vortex")
                        .with_park_gate(1, park_ready, release_rx),
                );
                let _ = controlled_holder.set(Arc::clone(&controlled));
                controlled as Arc<dyn ObjectStore>
            }
        });
        let controlled_store = Arc::clone(
            controlled_holder
                .get()
                .expect("ControlledObjectStore installed"),
        );
        let warehouse = Arc::new(BifrostIcebergStorage::new(
            Arc::new(storage),
            &format!("file://{}", dir.path().display()),
        ));

        // Construct a REAL warehouse VortexSource carrying VortexAttemptSession
        // / VortexAttemptContext (NOT a plain VortexSource where
        // bind_source_attempt_context is a no-op).
        let bound_file_source = crate::oracle::vortex_scan::vortex_source(
            &HotObjects::Warehouse(warehouse),
            tenant,
            &schema,
        );
        let bound_vortex_source = Arc::new(
            (bound_file_source.as_ref() as &dyn std::any::Any)
                .downcast_ref::<VortexSource>()
                .expect("warehouse source must be VortexSource")
                .clone(),
        );

        let partitioned_groups = vec![
            FileGroup::new(vec![PartitionedFile::new("part-0.vortex", file_sizes[0])]),
            FileGroup::new(vec![PartitionedFile::new("part-1.vortex", file_sizes[1])]),
        ];
        let url = ObjectStoreUrl::parse("memory://test").expect("url");
        let fsc =
            FileScanConfigBuilder::new(url.clone(), Arc::clone(&bound_vortex_source) as Arc<_>)
                .with_file_groups(partitioned_groups)
                .build();
        let out_schema = Arc::new(Schema::new(vec![
            Field::new("url", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let exec = Arc::new(FusedDictGroupExec::from_spec(FusedDictGroupSpec {
            file_scan_config: fsc,
            vortex_source: bound_vortex_source,
            source_scan_col: 0,
            source_field: Arc::clone(&schema.fields()[0]),
            key_expr: None,
            key_output_type: DataType::Utf8,
            aggs: vec![DictGroupAggKind::CountStar],
            output_mode: AggregateOutputMode::Partial,
            output_schema: out_schema,
            has_filter: false,
        }));

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let rt = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("runtime");
        rt.register_object_store(
            url.as_ref(),
            Arc::clone(&controlled_store) as Arc<dyn ObjectStore>,
        );
        let ctx =
            SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), rt);

        // 1. Start partition 1 FIRST and wait until it is deterministically
        //    parked inside ControlledObjectStore on part-1.vortex.
        let p1_exec = Arc::clone(&exec);
        let p1_ctx = ctx.task_ctx();
        let p1_task = tokio::spawn(async move {
            let mut p1_stream = p1_exec.execute(1, p1_ctx).expect("execute p1");
            let mut batches = Vec::new();
            while let Some(res) = p1_stream.next().await {
                batches.push(res?);
            }
            drop(p1_stream);
            Ok::<_, DataFusionError>(batches)
        });
        tokio::time::timeout(Duration::from_secs(5), park_ready.notified())
            .await
            .expect("partition 1 must park inside ControlledObjectStore");
        assert!(
            controlled_store.current_active() >= 1,
            "partition 1 must be actively parked in ControlledObjectStore"
        );

        // 2. While partition 1 is parked, start, drain, and drop partition 0
        //    so its per-partition CancelOnDropGuard fires. If partition 0 had
        //    bound its partition-local `exec_cancel` into the shared
        //    VortexAttemptSession, dropping p0_stream would cancel the shared
        //    attempt token and poison partition 1 upon release.
        let mut p0_stream = exec.execute(0, ctx.task_ctx()).expect("execute p0");
        let mut p0_batches = Vec::new();
        while let Some(res) = p0_stream.next().await {
            p0_batches.push(res.expect("partition 0 batch must succeed"));
        }
        drop(p0_stream);

        // 3. Release partition 1 and assert it finishes cleanly with exact
        //    per-key row parity (NOT cancelled by partition 0's drop guard).
        release_tx.send(true).expect("release partition 1");
        let p1_batches = tokio::time::timeout(Duration::from_secs(5), p1_task)
            .await
            .expect("partition 1 must finish within 5s")
            .expect("partition 1 task join")
            .expect("partition 1 must not be cancelled by sibling completion");

        assert_eq!(
            batches_to_map(&p0_batches),
            expected_p0,
            "partition 0 row parity mismatch"
        );
        assert_eq!(
            batches_to_map(&p1_batches),
            expected_p1,
            "partition 1 row parity mismatch"
        );
        assert_eq!(
            controlled_store.current_active(),
            0,
            "all object-store reads must settle to 0"
        );
        assert_eq!(
            pool.reserved(),
            0,
            "pool must settle to 0 after both partitions finish"
        );
    }

    /// Real in-flight active-stream-drop cancellation proof: runs
    /// `FusedDictGroupExec` with NO external parent cancellation token and with
    /// `ControlledObjectStore`'s park gate left permanently CLOSED, drops the
    /// live stream while workers are parked holding admitted reservations, and
    /// verifies that both `PeakTrackingPool::reserved()` and
    /// `ControlledObjectStore::current_active()` settle to `0`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn live_active_stream_drop_cancels_in_flight_workers_with_closed_gate_and_settles_to_zero()
     {
        use datafusion::physical_plan::ExecutionPlan as _;
        use futures_util::StreamExt as _;
        use tokio::sync::{Notify, watch};

        use crate::oracle::fused::test_support::{ControlledObjectStore, PeakTrackingPool};

        let (raw_store, file_groups, schema, session) =
            build_multi_file_vortex_fixture(4, 1_000, 32).await;
        let url = ObjectStoreUrl::parse("memory://test").expect("url");

        let park_ready = Arc::new(Notify::new());
        // Gate stays CLOSED for the entire test (never signaled).
        let (_release_tx, release_rx) = watch::channel(false);
        let controlled_park = Arc::new(
            ControlledObjectStore::with_overlap_barrier(raw_store, 0).with_park_gate(
                2,
                Arc::clone(&park_ready),
                release_rx,
            ),
        );
        let cancel_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
            64 * 1024 * 1024,
        ))));
        let cancel_rt = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&cancel_pool) as Arc<dyn MemoryPool>)
            .build_arc()
            .expect("runtime");
        cancel_rt.register_object_store(
            url.as_ref(),
            Arc::clone(&controlled_park) as Arc<dyn ObjectStore>,
        );
        let cancel_ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(4),
            cancel_rt,
        );
        // No `cancel_override` or external parent CancellationToken.
        let exec = Arc::new(make_exec(
            &schema,
            file_groups,
            &session,
            AggregateOutputMode::Single,
            None,
        ));
        let mut stream = exec
            .execute(0, cancel_ctx.task_ctx())
            .expect("execute stream");

        // Poll the live stream until 2 workers park inside ControlledObjectStore.
        tokio::select! {
            item = stream.next() => {
                panic!("stream unexpectedly finished while ControlledObjectStore gate was closed: {item:?}");
            }
            () = async {
                tokio::time::timeout(Duration::from_secs(5), park_ready.notified())
                    .await
                    .expect("2 workers should park concurrently inside ControlledObjectStore");
            } => {}
        }

        assert!(
            cancel_pool.reserved() > 0,
            "parked workers must hold live admitted reservations before stream drop"
        );
        assert!(
            controlled_park.current_active() >= 2,
            "expected >= 2 parked object-store reads before stream drop, got {}",
            controlled_park.current_active()
        );

        // Drop the active stream directly with the park gate still CLOSED.
        drop(stream);

        // Allow aborted worker tasks to unwind on the runtime and settle all
        // reservations and active object-store reads to 0.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while cancel_pool.reserved() != 0 || controlled_park.current_active() != 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "active stream drop did not settle within 5s (reserved={}, active={})",
                cancel_pool.reserved(),
                controlled_park.current_active()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            cancel_pool.reserved(),
            0,
            "active stream drop must settle PeakTrackingPool reserved bytes to 0"
        );
        assert_eq!(
            controlled_park.current_active(),
            0,
            "active stream drop must drain all parked object-store reads to 0"
        );
    }

    /// End-to-end verification of the compact fingerprint-count Top-K fast path
    /// on Q34 (`SELECT 1, url, COUNT(*) AS c ... GROUP BY 1, url ORDER BY c DESC LIMIT 5`)
    /// and Q13 (`SELECT url, COUNT(*) AS c ... WHERE url <> '' GROUP BY url ORDER BY c DESC LIMIT 5`)
    /// shapes across multiple Vortex files with duplicate dictionary strings,
    /// empty strings, and NULLs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn compact_fingerprint_top_k_q34_constant_projection_and_q13_not_empty_filter() {
        use arrow::array::Int32Array;
        use datafusion::logical_expr::Operator;
        use datafusion::physical_expr::PhysicalSortExpr;
        use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
        use datafusion::physical_plan::ExecutionPlan;
        use datafusion::physical_plan::projection::ProjectionExec;
        use datafusion::physical_plan::sorts::sort::SortExec;
        use datafusion::scalar::ScalarValue;

        let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());

        let mut expected_all: BTreeMap<Option<String>, i64> = BTreeMap::new();
        let mut expected_non_empty: BTreeMap<String, i64> = BTreeMap::new();
        let mut file_groups = Vec::new();

        for file_idx in 0..4_usize {
            let mut vals: Vec<Option<String>> = Vec::with_capacity(600);
            for r in 0..600_usize {
                let v = if r % 10 == 0 {
                    // Empty string is the single most frequent key overall (60/file = 240 total),
                    // so Q13 `WHERE url <> ''` must exclude it while Q34 keeps it at rank #1.
                    Some(String::new())
                } else if r % 25 == 0 {
                    None
                } else if r % 7 == 0 {
                    let hot = r % 3;
                    Some(format!("https://example.com/hot/{hot}"))
                } else {
                    let id = (file_idx * 17 + r) % 40;
                    Some(format!("https://example.com/page/{id:03}"))
                };
                *expected_all.entry(v.clone()).or_insert(0) += 1;
                if let Some(ref s) = v
                    && !s.is_empty()
                {
                    *expected_non_empty.entry(s.clone()).or_insert(0) += 1;
                }
                vals.push(v);
            }
            let arr = Arc::new(StringArray::from(vals));
            let rb = RecordBatch::try_new(Arc::clone(&schema), vec![arr]).expect("rb");
            let vx_arr = session
                .arrow()
                .from_arrow_record_batch(rb, &schema)
                .expect("from arrow");
            let mut buf = Vec::new();
            session
                .write_options()
                .write(&mut buf, vx_arr.to_array_stream())
                .await
                .expect("write vortex");
            let len = u64::try_from(buf.len()).expect("len");
            let path = ObjectPath::from(format!("compact_q34_q13_{file_idx}.vortex"));
            store.put(&path, buf.into()).await.expect("put");
            file_groups.push(FileGroup::new(vec![PartitionedFile::new(
                path.as_ref(),
                len,
            )]));
        }

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let runtime = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("runtime");
        runtime.register_object_store(
            ObjectStoreUrl::parse("memory://test/")
                .expect("url")
                .as_ref(),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(4),
            runtime,
        );

        // 1. Q34 shape: ProjectionExec(1, url, c) -> SortExec(c DESC, url ASC, fetch=5)
        //    over FusedDictGroupExec with DictTopKSpec(limit=5).
        let top_k = DictTopKSpec {
            limit: 5,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        };
        let q34_dict_exec: Arc<dyn ExecutionPlan> = Arc::new(make_exec(
            &schema,
            file_groups.clone(),
            &session,
            AggregateOutputMode::Single,
            Some(top_k),
        ));
        let q34_proj: Arc<dyn ExecutionPlan> = Arc::new(
            ProjectionExec::try_new(
                vec![
                    (
                        Arc::new(Literal::new(ScalarValue::Int32(Some(1))))
                            as Arc<dyn datafusion::physical_expr::PhysicalExpr>,
                        "const_one".to_owned(),
                    ),
                    (
                        Arc::new(Column::new("url", 0))
                            as Arc<dyn datafusion::physical_expr::PhysicalExpr>,
                        "url".to_owned(),
                    ),
                    (
                        Arc::new(Column::new("c", 1))
                            as Arc<dyn datafusion::physical_expr::PhysicalExpr>,
                        "c".to_owned(),
                    ),
                ],
                q34_dict_exec,
            )
            .expect("proj"),
        );
        let q34_sort: Arc<dyn ExecutionPlan> = Arc::new(
            SortExec::new(
                [
                    PhysicalSortExpr::new_default(Arc::new(Column::new("c", 2))).desc(),
                    PhysicalSortExpr::new_default(Arc::new(Column::new("url", 1))).asc(),
                ]
                .into(),
                q34_proj,
            )
            .with_fetch(Some(5)),
        );
        let q34_batches = collect(q34_sort, ctx.task_ctx())
            .await
            .expect("collect q34");
        let mut q34_actual: Vec<(i32, Option<String>, i64)> = Vec::new();
        for b in &q34_batches {
            let ones = b
                .column(0)
                .as_any()
                .downcast_ref::<Int32Array>()
                .expect("i32");
            let urls = b
                .column(1)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("utf8");
            let cnts = b
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64");
            for i in 0..b.num_rows() {
                q34_actual.push((
                    ones.value(i),
                    (!urls.is_null(i)).then(|| urls.value(i).to_owned()),
                    cnts.value(i),
                ));
            }
        }
        let mut q34_expected: Vec<(i32, Option<String>, i64)> = expected_all
            .into_iter()
            .map(|(k, c)| (1_i32, k, c))
            .collect();
        q34_expected.sort_by(|a, b| {
            b.2.cmp(&a.2).then_with(|| match (&a.1, &b.1) {
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some(_), None) => std::cmp::Ordering::Less,
                (Some(ka), Some(kb)) => ka.cmp(kb),
            })
        });
        q34_expected.truncate(5);
        assert_eq!(q34_actual, q34_expected);
        assert_eq!(q34_actual[0].1.as_deref(), Some(""));

        // 2. Q13 shape: `WHERE url <> ''` pushed into VortexSource + DictTopKSpec(limit=5).
        let not_empty_pred: Arc<dyn datafusion::physical_expr::PhysicalExpr> =
            Arc::new(BinaryExpr::new(
                Arc::new(Column::new("url", 0)),
                Operator::NotEq,
                Arc::new(Literal::new(ScalarValue::Utf8(Some(String::new())))),
            ));
        let base_source = VortexSource::new(Arc::clone(&schema).into(), session.clone());
        let pushed = datafusion::datasource::physical_plan::FileSource::try_pushdown_filters(
            &base_source,
            vec![not_empty_pred],
            &datafusion::config::ConfigOptions::default(),
        )
        .expect("pushdown url <> ''");
        let pushed_file_source = pushed
            .updated_node
            .expect("vortex accepts url <> '' pushdown");
        let vortex_source = pushed_file_source
            .downcast_ref::<VortexSource>()
            .expect("VortexSource")
            .clone();
        let vortex_source = Arc::new(vortex_source);
        let file_scan_config = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://test/").expect("url"),
            Arc::clone(&vortex_source)
                as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file_groups(file_groups)
        .build();
        let out_schema = Arc::new(Schema::new(vec![
            Field::new("url", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let q13_exec: Arc<dyn ExecutionPlan> = Arc::new(
            FusedDictGroupExec::from_spec(FusedDictGroupSpec {
                file_scan_config,
                vortex_source,
                source_scan_col: 0,
                source_field: Arc::new(schema.field(0).clone()),
                key_expr: None,
                key_output_type: DataType::Utf8,
                aggs: vec![DictGroupAggKind::CountStar],
                output_mode: AggregateOutputMode::Single,
                output_schema: out_schema,
                has_filter: true,
            })
            .with_top_k(Some(top_k)),
        );
        let q13_batches = collect(q13_exec, ctx.task_ctx())
            .await
            .expect("collect q13");
        let mut q13_actual: Vec<(String, i64)> = Vec::new();
        for b in &q13_batches {
            let urls = b
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("utf8");
            let cnts = b
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64");
            for i in 0..b.num_rows() {
                assert!(!urls.is_null(i), "url <> '' must filter out NULLs");
                assert!(!urls.value(i).is_empty(), "url <> '' must filter out ''");
                q13_actual.push((urls.value(i).to_owned(), cnts.value(i)));
            }
        }
        let mut q13_expected: Vec<(String, i64)> = expected_non_empty.into_iter().collect();
        q13_expected.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        q13_expected.truncate(5);
        assert_eq!(q13_actual, q13_expected);
        assert_eq!(pool.reserved(), 0);
    }

    /// End-to-end SQL parity test for the Q28 query shape
    /// (`REGEXP_REPLACE(referer, '^https?://(?:www\.)?([^/]+)/.*$', '\1')` +
    /// `AVG(LENGTH(referer))` + `COUNT(*)` + `MIN(referer)` with `WHERE referer <> ''`)
    /// over multi-file dictionary-encoded Vortex files, verifying exact parity
    /// against vanilla DataFusion SQL and `pool.reserved() == 0`.
    #[tokio::test]
    async fn q28_native_regexp_replace_host_and_avg_length_sql_parity() {
        use std::collections::HashMap;

        use arrow::array::{Array, Float64Array, Int64Array, StringArray, StringViewArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use arrow::record_batch::RecordBatch;
        use datafusion::datasource::listing::PartitionedFile;
        use datafusion::datasource::memory::MemTable;
        use datafusion::datasource::object_store::ObjectStoreUrl;
        use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::functions::regex::regexp_replace;
        use datafusion::logical_expr::Operator;
        use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
        use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
        use datafusion::physical_plan::{ExecutionPlan, collect};
        use datafusion::prelude::{SessionConfig, SessionContext};
        use datafusion::scalar::ScalarValue;
        use object_store::ObjectStoreExt as _;
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use vortex::VortexSessionDefault as _;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::session::VortexSession;

        use crate::oracle::fused::dictionary::countwalk::LengthMetric;

        let store = Arc::new(InMemory::new());
        let vx_session = VortexSession::default();
        let schema = Arc::new(Schema::new(vec![Field::new(
            "referer",
            DataType::Utf8View,
            true,
        )]));

        let referer_samples: &[Option<&str>] = &[
            Some(""),
            Some("http://www.alpha.example/p/1"),
            Some("https://alpha.example/p/22"),
            Some("https://www.beta.test/caf\u{00e9}/item"),
            Some("http://beta.test/x"),
            Some("http://www./edge"),
            Some("https://gamma.io/a/b/c"),
            Some("plain-non-url"),
            Some("http://newline.org/a\nb"),
            None,
        ];

        let mut all_batches: Vec<RecordBatch> = Vec::new();
        let mut file_groups: Vec<FileGroup> = Vec::new();
        for file_idx in 0..4_usize {
            let mut vals: Vec<Option<&str>> = Vec::with_capacity(2_000);
            for row in 0..2_000_usize {
                vals.push(referer_samples[(row * 7 + file_idx * 3) % referer_samples.len()]);
            }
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
            let path = ObjPath::from(format!("q28_part_{file_idx}.vortex"));
            let len = buf.len() as u64;
            store.put(&path, buf.into()).await.expect("put");
            file_groups.push(FileGroup::new(vec![PartitionedFile::new(
                path.to_string(),
                len,
            )]));
        }

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let runtime = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("runtime");
        runtime.register_object_store(
            ObjectStoreUrl::parse("memory://q28/")
                .expect("url")
                .as_ref(),
            Arc::clone(&store) as Arc<dyn ObjectStore>,
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(4),
            runtime,
        );

        // Baseline via vanilla DataFusion SQL.
        let mem_table = MemTable::try_new(Arc::clone(&schema), vec![all_batches]).expect("mem");
        ctx.register_table("hits", Arc::new(mem_table))
            .expect("register");
        let df_batches = ctx
            .sql(
                "SELECT REGEXP_REPLACE(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS k, \
                        AVG(LENGTH(referer)) AS l, \
                        COUNT(*) AS c, \
                        MIN(referer) AS mn \
                 FROM hits \
                 WHERE referer <> '' \
                 GROUP BY 1",
            )
            .await
            .expect("sql")
            .collect()
            .await
            .expect("collect sql");

        // FusedDictGroupExec with pushed `referer <> ''` + native `REGEXP_REPLACE` key_expr.
        let not_empty_pred: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
            Arc::new(Column::new("referer", 0)),
            Operator::NotEq,
            Arc::new(Literal::new(ScalarValue::Utf8(Some(String::new())))),
        ));
        let base_source = VortexSource::new(Arc::clone(&schema).into(), vx_session.clone());
        let pushed = datafusion::datasource::physical_plan::FileSource::try_pushdown_filters(
            &base_source,
            vec![not_empty_pred],
            &datafusion::config::ConfigOptions::default(),
        )
        .expect("pushdown");
        let vortex_source = Arc::new(
            pushed
                .updated_node
                .expect("pushed node")
                .downcast_ref::<VortexSource>()
                .expect("VortexSource")
                .clone(),
        );
        let file_scan_config = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://q28/").expect("url"),
            Arc::clone(&vortex_source)
                as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file_groups(file_groups)
        .build();

        let source_field = Arc::new(schema.field(0).clone());
        let regex_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
            "regexp_replace",
            regexp_replace(),
            vec![
                Arc::new(Column::new("referer", 0)),
                Arc::new(Literal::new(ScalarValue::Utf8(Some(
                    r"^https?://(?:www\.)?([^/]+)/.*$".to_owned(),
                )))),
                Arc::new(Literal::new(ScalarValue::Utf8(Some(r"\1".to_owned())))),
            ],
            Arc::new(Field::new("k", DataType::Utf8View, true)),
            Arc::new(datafusion::config::ConfigOptions::default()),
        ));
        let out_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Utf8, true),
            Field::new("l", DataType::Float64, true),
            Field::new("c", DataType::Int64, false),
            Field::new("mn", DataType::Utf8, true),
        ]));
        let exec: Arc<dyn ExecutionPlan> =
            Arc::new(FusedDictGroupExec::from_spec(FusedDictGroupSpec {
                file_scan_config,
                vortex_source,
                source_scan_col: 0,
                source_field,
                key_expr: Some(regex_expr),
                key_output_type: DataType::Utf8,
                aggs: vec![
                    DictGroupAggKind::AvgLengthSameCol {
                        metric: LengthMetric::CharLength,
                    },
                    DictGroupAggKind::CountStar,
                    DictGroupAggKind::MinSameCol {
                        data_type: DataType::Utf8,
                    },
                ],
                output_mode: AggregateOutputMode::Single,
                output_schema: out_schema,
                has_filter: true,
            }));
        let fused_batches = collect(exec, ctx.task_ctx()).await.expect("collect fused");

        let collect_map = |batches: &[RecordBatch]| {
            let mut out: HashMap<String, (f64, i64, String)> = HashMap::new();
            for b in batches {
                let k_col = b.column(0);
                let l_col = b
                    .column(1)
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .expect("f64");
                let c_col = b
                    .column(2)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("i64");
                let mn_col = b.column(3);
                for i in 0..b.num_rows() {
                    let k = if let Some(s) = k_col.as_any().downcast_ref::<StringArray>() {
                        s.value(i).to_owned()
                    } else {
                        k_col
                            .as_any()
                            .downcast_ref::<StringViewArray>()
                            .expect("str view")
                            .value(i)
                            .to_owned()
                    };
                    let mn = if let Some(s) = mn_col.as_any().downcast_ref::<StringArray>() {
                        s.value(i).to_owned()
                    } else {
                        mn_col
                            .as_any()
                            .downcast_ref::<StringViewArray>()
                            .expect("mn view")
                            .value(i)
                            .to_owned()
                    };
                    out.insert(k, (l_col.value(i), c_col.value(i), mn));
                }
            }
            out
        };

        let expected = collect_map(&df_batches);
        let actual = collect_map(&fused_batches);
        assert_eq!(actual.len(), expected.len());
        for (k, (exp_l, exp_c, exp_mn)) in &expected {
            let (act_l, act_c, act_mn) = actual
                .get(k)
                .unwrap_or_else(|| panic!("missing key {k:?} in fused output"));
            assert_eq!(act_c, exp_c, "count mismatch for key {k:?}");
            assert_eq!(act_mn, exp_mn, "min mismatch for key {k:?}");
            assert!(
                (act_l - exp_l).abs() < 1e-12,
                "avg length mismatch for key {k:?}: actual={act_l} expected={exp_l}"
            );
        }
        assert_eq!(pool.reserved(), 0);
    }

    /// Wave R1 realistic-scale acceptance test covering:
    /// 1. `D` immutable front-coded `VarBin` dictionary identities under a
    ///    fitting [`ImmutableFileCache`]: `cold_dictionary_builds == D`,
    ///    `warm_dictionary_builds == 0` (plus an eviction sub-check proving
    ///    `warm_dictionary_builds == 1` on rebuild), and zero `VarBinViewArray`
    ///    staging copies (`staged_varbinview_copies == 0`).
    /// 2. Direct single-pass front-coded decode writes exact expanded payload
    ///    bytes (`direct_decode_payload_bytes`) and `(entries + 1) * 4` offset
    ///    bytes (`direct_decode_offset_bytes`) with exact byte parity, while
    ///    the separated 16 B/code fingerprint-only route builds exact 128-bit
    ///    fingerprints with governed `MemoryReservation` retention, deferred
    ///    single-block byte resolution, and zero full string expansion.
    /// 3. Per-file per-pass scan reuse in [`FusedDictGroupExec`] with full
    ///    intra-file parallelism: `scans_built == F * P` across `W in [1..=4]`
    ///    on split byte-range files, plus 18-file/16-core (`spawned_workers ==
    ///    16`, `scans_built == 18`) and 4-file/16-core (`spawned_workers == 16`,
    ///    `scans_built == 4`) saturation proofs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_wave_r1_front_coded_direct_decode_and_scan_reuse_budget() {
        use std::collections::HashMap;
        use std::sync::RwLock;

        use datafusion::datasource::listing::FileRange;
        use datafusion::physical_plan::ExecutionPlan;
        use vortex::array::IntoArray as _;
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::arrays::{PrimitiveArray, VarBinArray};
        use vortex::array::dtype::{DType, Nullability};
        use vortex::array::validity::Validity;
        use vortex::buffer::ByteBuffer;
        use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, FrontCodedDictCache as _};

        use super::grouped_exec_scans_built_count;
        use crate::oracle::profile::SCANS_BUILT_METRIC;
        use crate::oracle::vortex_scan::{
            FrontCodedDictCache, VortexAttemptContext, fp128_bytes, oracle_vortex_session,
        };
        use crate::storage::file_cache::{
            DictFingerprintTable, ImmutableFileCache, ObjectIdentity,
            extract_retained_flat_dict_any,
        };
        use crate::storage::{SegmentExternalOwner, SegmentIdentity};
        use wyrd_spec::DataTenantId;

        // --- Part 1 & 2: Direct front-coded VarBin decode + 16 B/code Fp128 separation ---
        const NUM_DICTS: usize = 4;
        const ENTRIES_PER_DICT: usize = 2_048;

        let tenant_id = DataTenantId::new_v7();
        let session = oracle_vortex_session();
        let mut exec_ctx = session.create_execution_ctx();
        let file_cache = Arc::new(ImmutableFileCache::new(64 * 1024 * 1024, None));
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let attempt = VortexAttemptContext::new();
        attempt.bind(None, Some(Arc::clone(&pool)));
        let fc_cache = FrontCodedDictCache::new(
            Arc::clone(&file_cache),
            Arc::clone(&attempt),
            Arc::new(RwLock::new(HashMap::new())),
        );

        let build_tagged_front_coded_varbin =
            |dict_idx: usize,
             ctx: &mut vortex::array::ExecutionCtx|
             -> (vortex::array::ArrayRef, Vec<String>, usize) {
                let strings: Vec<String> = (0..ENTRIES_PER_DICT)
                .map(|i| {
                    format!(
                        "https://analytics.wyrd.internal/tenant-{dict_idx:02}/shard-{:02}/url-entry-{i:06}",
                        i / 64
                    )
                })
                .collect();
                let expected_payload_bytes: usize = strings.iter().map(String::len).sum();
                let mut offsets: Vec<u32> = Vec::with_capacity(ENTRIES_PER_DICT + 1);
                offsets.push(0);
                let mut raw_bytes: Vec<u8> = Vec::new();
                let mut prev: Option<&str> = None;
                for (idx, cur) in strings.iter().enumerate() {
                    if idx % FRONT_CODE_BLOCK_SIZE == 0 {
                        raw_bytes.extend_from_slice(cur.as_bytes());
                    } else if let Some(p) = prev {
                        let shared = p
                            .bytes()
                            .zip(cur.bytes())
                            .take_while(|(a, b)| a == b)
                            .count();
                        assert!(shared < 127, "fixture prefix fits single-byte header");
                        raw_bytes.push(u8::try_from(shared).expect("u8"));
                        raw_bytes.extend_from_slice(&cur.as_bytes()[shared..]);
                    }
                    offsets.push(u32::try_from(raw_bytes.len()).expect("u32 offset"));
                    prev = Some(cur.as_str());
                }
                let path = format!("tenant/wave_r1_dict_{dict_idx}.vortex");
                let tagged_bytes = SegmentExternalOwner::tag_buffer(
                    ByteBuffer::from(raw_bytes),
                    SegmentIdentity {
                        tenant_id,
                        object: ObjectIdentity::from_path(&path, None),
                        segment_id: u32::try_from(100 + dict_idx).expect("u32"),
                    },
                    *blake3::hash(path.as_bytes()).as_bytes(),
                );
                let offsets_arr = PrimitiveArray::from_iter(offsets).into_array();
                let varbin = VarBinArray::new(
                    offsets_arr,
                    tagged_bytes,
                    DType::Utf8(Nullability::NonNullable),
                    Validity::NonNullable,
                    ctx,
                )
                .into_array();
                (varbin, strings, expected_payload_bytes)
            };

        let mut fixtures = Vec::with_capacity(NUM_DICTS);
        let mut expected_total_payload_bytes = 0_u64;
        let expected_total_offset_bytes =
            (NUM_DICTS * (ENTRIES_PER_DICT + 1) * size_of::<u32>()) as u64;
        for d in 0..NUM_DICTS {
            let (arr, strs, payload_bytes) = build_tagged_front_coded_varbin(d, &mut exec_ctx);
            expected_total_payload_bytes += u64::try_from(payload_bytes).expect("u64");
            fixtures.push((arr, strs));
        }

        // Exercise 16 B/code fingerprint-only identity consumption BEFORE any full FlatDict
        // expansion: must retain governed MemoryReservation while live, match exact 128-bit
        // fingerprints, support deferred single-block byte resolution, and release pool on drop.
        let mut fp_entries = Vec::with_capacity(NUM_DICTS);
        for (dict_idx, (arr, expected_strs)) in fixtures.iter().enumerate() {
            let fp = fc_cache
                .decode_front_coded_fingerprints_sync(arr, &mut exec_ctx)
                .expect("direct fingerprint table build");
            assert_eq!(fp.table.len(), ENTRIES_PER_DICT);
            assert_eq!(
                fp.table.retained_bytes(),
                size_of::<DictFingerprintTable>() + ENTRIES_PER_DICT * 16,
                "DictFingerprintTable must store exactly 16 B/code"
            );
            for (code, expected) in expected_strs.iter().enumerate() {
                let code_u32 = u32::try_from(code).expect("u32");
                let expected_fp = fp128_bytes(expected.as_bytes());
                assert_eq!(
                    fp.table.fp128(code_u32),
                    Some(expected_fp),
                    "128-bit fingerprint mismatch at dict={dict_idx} code={code}"
                );
                assert_eq!(fp.table.hash64(code_u32), Some(expected_fp[0]));
            }
            // Verify deferred single-block exact-byte resolution without full expansion.
            for sample_code in [0_u32, 31, 32, 1_023, 2_047] {
                let resolved = fp
                    .resolve_entry_bytes(sample_code, &mut exec_ctx)
                    .expect("deferred resolve")
                    .expect("valid entry");
                assert_eq!(
                    resolved,
                    expected_strs[sample_code as usize].as_bytes(),
                    "deferred single-block decode mismatch at dict={dict_idx} code={sample_code}"
                );
            }
            fp_entries.push(fp);
        }
        assert!(
            pool.reserved() >= NUM_DICTS * ENTRIES_PER_DICT * 16,
            "retained DictFingerprintTable entries must hold governed execution pool charge"
        );
        // Warm repeat of fingerprint-only lookups must hit weak cache with zero rebuilds.
        for (idx, (arr, _)) in fixtures.iter().enumerate() {
            let fp_warm = fc_cache
                .decode_front_coded_fingerprints_sync(arr, &mut exec_ctx)
                .expect("warm fingerprint lookup");
            assert!(Arc::ptr_eq(&fp_entries[idx], &fp_warm));
        }
        let after_fp = file_cache.dict_hot_path_stats();
        assert_eq!(
            after_fp.fingerprint_only_builds, NUM_DICTS as u64,
            "fingerprint-only route must build exactly D tables across cold + warm lookups"
        );
        assert_eq!(
            after_fp.cold_dictionary_builds, 0,
            "fingerprint-only route must not trigger full FlatDict expansion"
        );
        assert_eq!(
            after_fp.direct_decode_payload_bytes, 0,
            "fingerprint-only route must write zero expanded string payload bytes"
        );
        assert_eq!(
            after_fp.staged_varbinview_copies, 0,
            "direct VarBin front-coded fingerprint decode must not stage a VarBinViewArray copy"
        );
        drop(fp_entries);
        assert_eq!(
            pool.reserved(),
            0,
            "dropping retained DictFingerprintTable entries must release all pool reservations"
        );

        // Cold full decode of all D immutable dictionary identities.
        for (idx, (arr, expected_strs)) in fixtures.iter().enumerate() {
            let decoded = fc_cache
                .decode_front_coded(arr.clone(), &mut exec_ctx)
                .expect("cold direct front-coded decode");
            let retained = extract_retained_flat_dict_any(&decoded)
                .expect("decoded front-coded dict must be backed by cached FlatDict");
            assert_eq!(retained.flat().len(), ENTRIES_PER_DICT);
            for (code, expected) in expected_strs.iter().enumerate() {
                assert_eq!(
                    retained.flat().get_bytes(u32::try_from(code).expect("u32")),
                    Some(expected.as_bytes()),
                    "direct single-pass decode mismatch at dict={idx} code={code}"
                );
            }
        }

        let after_cold = file_cache.dict_hot_path_stats();
        assert_eq!(
            after_cold.cold_dictionary_builds, NUM_DICTS as u64,
            "cold pass over D immutable dictionary identities must build exactly D times"
        );
        assert_eq!(
            after_cold.warm_dictionary_builds, 0,
            "cold pass must record 0 warm dictionary builds"
        );
        assert_eq!(
            after_cold.staged_varbinview_copies, 0,
            "direct VarBin front-coded decode must perform zero staged VarBinViewArray copies"
        );
        assert_eq!(
            after_cold.direct_decode_payload_bytes, expected_total_payload_bytes,
            "direct decode payload bytes must equal exact expanded payload bytes across D dicts"
        );
        assert_eq!(
            after_cold.direct_decode_offset_bytes, expected_total_offset_bytes,
            "direct decode offset bytes must equal sum((entries + 1) * 4)"
        );

        // Warm pass over all D dictionaries (2x each): zero additional builds.
        for _ in 0..2 {
            for (arr, _) in &fixtures {
                let decoded = fc_cache
                    .decode_front_coded(arr.clone(), &mut exec_ctx)
                    .expect("warm cached front-coded decode");
                assert_eq!(decoded.len(), ENTRIES_PER_DICT);
            }
        }
        let after_warm = file_cache.dict_hot_path_stats();
        assert_eq!(
            after_warm.cold_dictionary_builds, NUM_DICTS as u64,
            "warm pass must not trigger additional cold builds"
        );
        assert_eq!(
            after_warm.warm_dictionary_builds, 0,
            "warm pass under fitting cache must record 0 warm dictionary builds"
        );
        assert_eq!(
            after_warm.direct_decode_payload_bytes, expected_total_payload_bytes,
            "warm hits must write 0 additional payload bytes"
        );
        assert!(
            after_warm.flat_dict_hits >= (NUM_DICTS * 2) as u64,
            "warm passes must hit ImmutableFileCache"
        );

        // Non-vacuous check: trigger real CLOCK eviction (without calling `clear()`, which resets
        // test-only `seen_dict_keys`) by capping `flat_dicts` to ~2 dicts and decoding extra dicts
        // so `fixtures[0]` is evicted, then re-decoding `fixtures[0]` -> `warm_dictionary_builds == 1`.
        let one_dict_est = usize::try_from(expected_total_payload_bytes / NUM_DICTS as u64)
            .expect("usize")
            .saturating_add((ENTRIES_PER_DICT + 1) * size_of::<u32>())
            .saturating_add(4096);
        file_cache.set_flat_dicts_cap_for_test(Some(one_dict_est.saturating_mul(2)));
        for extra_d in NUM_DICTS..(NUM_DICTS + 4) {
            let (extra_arr, _, _) = build_tagged_front_coded_varbin(extra_d, &mut exec_ctx);
            let _ = fc_cache
                .decode_front_coded(extra_arr, &mut exec_ctx)
                .expect("decode extra dict to drive eviction");
        }
        file_cache.set_flat_dicts_cap_for_test(None);
        let _rebuilt = fc_cache
            .decode_front_coded(fixtures[0].0.clone(), &mut exec_ctx)
            .expect("rebuild after eviction");
        assert_eq!(
            file_cache.dict_hot_path_stats().warm_dictionary_builds,
            1,
            "rebuilding a previously built identity after eviction must increment warm_dictionary_builds"
        );

        // --- Part 3: Per-file per-pass scan reuse (`scans_built == F * P`) across varying W ---
        let num_files: usize = 4;
        let num_passes: usize = 2;

        let (store, base_file_groups, schema, scan_session) =
            build_multi_file_vortex_fixture(num_files, 2_000, 64).await;

        // Deliberately split each physical file into 3 contiguous byte-range
        // PartitionedFile slices (12 morsel slices for 4 files) to prove
        // FusedDictGroupExec coalesces per physical file and opens 1 scan per
        // file per pass (`scans_built == F * P`) across every worker count.
        let split_file_groups: Vec<FileGroup> = base_file_groups
            .iter()
            .map(|fg| {
                let mut split_files = Vec::new();
                for file in fg.files() {
                    let sz = i64::try_from(file.object_meta.size).expect("i64 size");
                    let cut1 = sz / 3;
                    let cut2 = (sz * 2) / 3;
                    for (start, end) in [(0, cut1), (cut1, cut2), (cut2, sz)] {
                        let mut slice = file.clone();
                        slice.range = Some(FileRange { start, end });
                        split_files.push(slice);
                    }
                }
                FileGroup::new(split_files)
            })
            .collect();

        let url = ObjectStoreUrl::parse("memory://test").expect("url");
        let mut baseline_map: Option<BTreeMap<Option<String>, i64>> = None;

        for width in [1_usize, 2, 3, 4] {
            let mut total_plan_scans_built = 0_usize;
            let atomic_before = grouped_exec_scans_built_count();

            for _pass in 0..num_passes {
                let run_pool: Arc<dyn MemoryPool> =
                    Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
                let rt = RuntimeEnvBuilder::new()
                    .with_memory_pool(Arc::clone(&run_pool))
                    .build_arc()
                    .expect("runtime");
                rt.register_object_store(url.as_ref(), Arc::clone(&store));
                let ctx = SessionContext::new_with_config_rt(
                    SessionConfig::new().with_target_partitions(width),
                    rt,
                );
                let exec = Arc::new(make_exec(
                    &schema,
                    split_file_groups.clone(),
                    &scan_session,
                    AggregateOutputMode::Single,
                    None,
                ));
                let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, ctx.task_ctx())
                    .await
                    .expect("collect split-range per-file scan");
                assert_eq!(run_pool.reserved(), 0, "pool must settle to 0");

                let metrics = exec.metrics().expect("metrics");
                let pass_scans = metrics
                    .sum_by_name(SCANS_BUILT_METRIC)
                    .map_or(0, |v| v.as_usize());
                assert_eq!(
                    pass_scans, num_files,
                    "each pass with W={width} must build exactly F={num_files} scans, got {pass_scans}"
                );
                total_plan_scans_built += pass_scans;

                let map = batches_to_map(&batches);
                assert_eq!(
                    map.values().sum::<i64>(),
                    i64::try_from(num_files * 2_000).expect("i64")
                );
                if let Some(ref expected) = baseline_map {
                    assert_eq!(&map, expected, "output parity across W={width}");
                } else {
                    baseline_map = Some(map);
                }
            }

            let atomic_delta = grouped_exec_scans_built_count() - atomic_before;
            assert_eq!(
                total_plan_scans_built,
                num_files * num_passes,
                "plan scans_built must equal F * P across W={width}"
            );
            assert!(
                atomic_delta >= (num_files * num_passes) as u64,
                "atomic grouped_exec_scans_built_count must track at least F * P scans"
            );
        }

        // --- Part 4: 18-file / 16-core and 4-file / 16-core intra-file parallelism saturation ---
        // Write one real >= 32 MiB Vortex file ONCE and share its Bytes zero-copy
        // across 18 paths (so tail splitting genuinely triggers for both 18/16 and 4/16
        // while `SharedFileScanPool` keeps `scans_built == F`).
        let sat_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Utf8, true),
            Field::new("pad", DataType::Binary, false),
        ]));
        let sat_rows = 4_096_usize;
        let sat_k: Vec<Option<String>> = (0..sat_rows)
            .map(|r| Some(format!("sat-key-{:03}", r % 32)))
            .collect();
        let mut rng_state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut pad_backing = vec![0_u8; sat_rows * 8_400];
        for chunk in pad_backing.as_chunks_mut::<8>().0 {
            rng_state ^= rng_state << 13;
            rng_state ^= rng_state >> 7;
            rng_state ^= rng_state << 17;
            *chunk = rng_state.to_le_bytes();
        }
        let sat_pad: Vec<&[u8]> = pad_backing
            .as_chunks::<8_400>()
            .0
            .iter()
            .map(<[u8; 8_400]>::as_slice)
            .collect();
        let sat_batch = RecordBatch::try_new(
            Arc::clone(&sat_schema),
            vec![
                Arc::new(StringArray::from(sat_k)) as arrow::array::ArrayRef,
                Arc::new(arrow::array::BinaryArray::from(sat_pad)) as arrow::array::ArrayRef,
            ],
        )
        .expect("sat batch");
        let sat_session = oracle_vortex_session();
        let sat_vx_arr = sat_session
            .arrow()
            .from_arrow_record_batch(sat_batch, &sat_schema)
            .expect("sat vortex array");
        let mut sat_buf = Vec::new();
        {
            use vortex::file::WriteOptionsSessionExt as _;
            sat_session
                .write_options()
                .write(&mut sat_buf, sat_vx_arr.to_array_stream())
                .await
                .expect("write >= 32 MiB saturation vortex file");
        }
        assert!(
            sat_buf.len() >= 32 * 1024 * 1024,
            "saturation fixture must be >= 32 MiB so tail splitting produces 8 slices per tail file (got {} B)",
            sat_buf.len()
        );
        let sat_bytes = bytes::Bytes::from(sat_buf);
        let sat_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        for f in 0..18_usize {
            let p = ObjectPath::from(format!("sat_part_{f:02}.vortex"));
            sat_store
                .put(&p, sat_bytes.clone().into())
                .await
                .expect("put sat file");
        }

        for (file_count, target_w) in [(18_usize, 16_usize), (4_usize, 16_usize)] {
            let fgs: Vec<FileGroup> = (0..file_count)
                .map(|f| {
                    FileGroup::new(vec![PartitionedFile::new(
                        format!("sat_part_{f:02}.vortex"),
                        sat_bytes.len() as u64,
                    )])
                })
                .collect();
            let sat_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
            let rt = RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&sat_pool))
                .build_arc()
                .expect("runtime");
            rt.register_object_store(url.as_ref(), Arc::clone(&sat_store));
            let ctx = SessionContext::new_with_config_rt(
                SessionConfig::new().with_target_partitions(target_w),
                rt,
            );
            let hooks = DictExecTestHooks::default();
            let exec = Arc::new(
                make_exec(
                    &sat_schema,
                    fgs,
                    &sat_session,
                    AggregateOutputMode::Single,
                    Some(DictTopKSpec {
                        limit: 10,
                        count_agg_idx: 0,
                        key_tie_break: Some((false, false)),
                    }),
                )
                .with_test_hooks(hooks.clone()),
            );
            let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, ctx.task_ctx())
                .await
                .expect("collect saturation run");
            assert_eq!(
                hooks.spawned_workers.load(Ordering::Relaxed),
                target_w,
                "{file_count} files / {target_w} cores must saturate all {target_w} workers"
            );
            assert!(
                hooks.active_workers.load(Ordering::Relaxed) >= file_count.min(target_w),
                "{file_count} files / {target_w} cores must have multiple workers actively processing batches (active={})",
                hooks.active_workers.load(Ordering::Relaxed)
            );
            let metrics = exec.metrics().expect("metrics");
            let scans = metrics
                .sum_by_name(SCANS_BUILT_METRIC)
                .map_or(0, |v| v.as_usize());
            assert_eq!(
                scans, file_count,
                "{file_count} files / {target_w} cores must build strictly F={file_count} scans, got {scans}"
            );
            let map = batches_to_map(&batches);
            assert_eq!(map.len(), 10, "Top-10 must return 10 groups");
            let expected_per_key = i64::try_from(file_count * (sat_rows / 32)).expect("i64");
            for count in map.values() {
                assert_eq!(
                    *count, expected_per_key,
                    "exact count parity for {file_count}/{target_w}"
                );
            }
            assert_eq!(sat_pool.reserved(), 0, "pool must settle to 0");
        }

        // --- Part 5: Cross-group coalescing, disconnected-range isolation, tight-pool refusal,
        //     deliberate fingerprint collision separation, and unified mixed-route Top-K ---
        {
            use super::super::dictionary::countwalk::{
                CompactCandidateExtractCtx, CompactEmitOpts, CompactFingerprintCollector,
                CompactHashBucketTable, CompactLateReduceCtx, DictGroupAggKind, DictValuesSlice,
                compact_candidates_allocated_bytes, reduce_and_emit_compact_top_k_candidates,
            };
            use super::super::dictionary::front_light::SliceCodeCounter;
            use super::SharedFileScanPool;
            use crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry;
            use crate::storage::file_cache::DictFingerprintTable;
            use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

            // (a) Cross-group contiguous slices coalesce to 1 slot; disconnected ranges stay 2 slots,
            //     and tight memory pool refuses BEFORE allocating entries/workspace.
            let mut f_cross_0 = PartitionedFile::new("cross_group.vortex", 4_000);
            f_cross_0.range = Some(FileRange {
                start: 0,
                end: 2_000,
            });
            let mut f_cross_1 = PartitionedFile::new("cross_group.vortex", 4_000);
            f_cross_1.range = Some(FileRange {
                start: 2_000,
                end: 4_000,
            });
            let mut f_disc_0 = PartitionedFile::new("disconnected.vortex", 4_000);
            f_disc_0.range = Some(FileRange {
                start: 0,
                end: 1_000,
            });
            let mut f_disc_1 = PartitionedFile::new("disconnected.vortex", 4_000);
            f_disc_1.range = Some(FileRange {
                start: 2_000,
                end: 4_000,
            });
            let range_cfg = FileScanConfigBuilder::new(
                url.clone(),
                Arc::new(VortexSource::new(
                    Arc::clone(&schema).into(),
                    scan_session.clone(),
                )) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
            )
            .with_file_groups(vec![
                FileGroup::new(vec![f_cross_0, f_disc_0]),
                FileGroup::new(vec![f_cross_1, f_disc_1]),
            ])
            .build();
            let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
            let mut tiny_res = FusedReservation::new("SharedFileScanPool[tiny]", &tiny_pool);
            assert!(
                matches!(
                    SharedFileScanPool::try_new_reserved(&range_cfg, &mut tiny_res),
                    Err(DataFusionError::ResourcesExhausted(_))
                ),
                "tight pool must refuse SharedFileScanPool pre-admission"
            );
            drop(tiny_res);
            assert_eq!(tiny_pool.reserved(), 0);

            let mut pool_res = FusedReservation::new("SharedFileScanPool[test]", &pool);
            let scan_pool = SharedFileScanPool::try_new_reserved(&range_cfg, &mut pool_res)
                .expect("reserve shared scan pool");
            assert_eq!(
                scan_pool.slot_count(),
                3,
                "1 cross-group coalesced slot + 2 disconnected slots must equal 3 total slots"
            );
            drop(scan_pool);
            drop(pool_res);

            // (b) Deliberate 64-bit partition-hash collision separated by 128-bit
            //     fingerprint identity + tight-pool refusal through the unified
            //     CompactFingerprintCollector + CompactHashBucketTable path.
            let coll_entry = fc_cache
                .decode_front_coded_fingerprints_sync(&fixtures[0].0, &mut exec_ctx)
                .expect("fp entry for mixed test");
            let forced_lo = 0xDEAD_BEEF_CAFE_BABE_u64;
            let mut colliding_fps: Vec<[u64; 2]> = (0..ENTRIES_PER_DICT)
                .map(|i| [forced_lo, 0x0123_4567_89AB_0000_u64 ^ (i as u64)])
                .collect();
            colliding_fps[0] = [forced_lo, 0x1111_2222_3333_4444_u64];
            colliding_fps[1] = [forced_lo, 0x5555_6666_7777_8888_u64];
            let colliding_table = DictFingerprintTable {
                fingerprints: colliding_fps.into_boxed_slice(),
                validity: None,
            };
            let colliding_entry = Arc::new(CachedFrontCodedFingerprintsEntry::new_for_test(
                colliding_table,
                fixtures[0].0.clone(),
            ));
            let aggs = vec![DictGroupAggKind::CountStar];
            let mut coll_counter = SliceCodeCounter::default();
            coll_counter.prepare_for_dict(ENTRIES_PER_DICT);
            coll_counter
                .consume_tile(PrimitiveTile {
                    values: &[0_u32, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1],
                    validity: TileValidity::AllValid,
                })
                .expect("count colliding codes");
            let mut tiny_collector = CompactFingerprintCollector::new(&aggs, 1);
            let mut tiny_col_res = FusedReservation::new("fp_tight", &tiny_pool);
            assert!(
                matches!(
                    tiny_collector.consume_live_codes_with_reservation(
                        DictValuesSlice::FrontCodedFingerprints(Arc::clone(&colliding_entry)),
                        &coll_counter,
                        None,
                        Some((&mut tiny_col_res, 0)),
                    ),
                    Err(DataFusionError::ResourcesExhausted(_))
                ),
                "tight pool must refuse CompactFingerprintCollector partition block allocation"
            );
            drop(tiny_col_res);
            drop(tiny_collector);
            assert_eq!(tiny_pool.reserved(), 0);

            let mut coll_collector = CompactFingerprintCollector::new(&aggs, 1);
            let mut coll_col_res = FusedReservation::new("fp_coll_test", &pool);
            coll_collector
                .consume_live_codes_with_reservation(
                    DictValuesSlice::FrontCodedFingerprints(Arc::clone(&colliding_entry)),
                    &coll_counter,
                    None,
                    Some((&mut coll_col_res, 0)),
                )
                .expect("consume colliding fingerprint codes");
            let (coll_reg, coll_parts, _, _) = coll_collector.into_parts();
            let coll_regs = vec![coll_reg];
            let coll_chunks = vec![(0_u32, coll_parts.into_iter().next().expect("part 0"))];
            let mut coll_tbl = CompactHashBucketTable::new();
            let mut coll_tbl_res = FusedReservation::new("fp_coll_tbl", &pool);
            coll_tbl
                .ingest_partition(&coll_chunks, &mut coll_tbl_res, 0, None)
                .expect("ingest colliding partition");
            let coll_spec = DictTopKSpec {
                limit: 10,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            };
            let (coll_cands, coll_cands_res) = coll_tbl
                .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                    part_chunks: &coll_chunks,
                    workers: &coll_regs,
                    spec: coll_spec,
                    global_floor: None,
                    cancel: None,
                    pool: &pool,
                    exec_ctx: Some(&mut exec_ctx),
                    render_metrics: None,
                })
                .expect("extract colliding fingerprints");
            let coll_schema = Arc::new(Schema::new(vec![
                Field::new("k", DataType::Utf8, true),
                Field::new("cnt", DataType::Int64, false),
            ]));
            let mut coll_out_res = FusedReservation::new("fp_coll_out", &pool);
            let coll_batch = reduce_and_emit_compact_top_k_candidates(
                coll_cands,
                coll_cands_res,
                CompactLateReduceCtx {
                    workers: &coll_regs,
                    opts: &CompactEmitOpts {
                        total_null_count: 0,
                        has_null_group: false,
                        aggs: &aggs,
                        top_k: coll_spec,
                        output_schema: &coll_schema,
                        key_output_type: &DataType::Utf8,
                    },
                    exec_ctx: Some(&mut exec_ctx),
                    cancel: None,
                    pool: &pool,
                    render_metrics: None,
                },
                &mut coll_out_res,
            )
            .expect("reduce colliding fingerprints");
            assert_eq!(
                coll_batch.num_rows(),
                2,
                "deliberate 128-bit fingerprint collision must keep distinct keys strictly separate"
            );
            let coll_k = coll_batch
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("utf8");
            let coll_c = coll_batch
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64");
            let coll_map: HashMap<Vec<u8>, u64> = (0..coll_batch.num_rows())
                .map(|i| {
                    (
                        coll_k.value(i).as_bytes().to_vec(),
                        u64::try_from(coll_c.value(i)).expect("non-negative count"),
                    )
                })
                .collect();
            assert_eq!(coll_map.get(fixtures[0].1[0].as_bytes()), Some(&7));
            assert_eq!(coll_map.get(fixtures[0].1[1].as_bytes()), Some(&5));
            drop(coll_batch);
            drop(coll_out_res);
            drop(coll_tbl);
            drop(coll_tbl_res);
            drop(coll_col_res);
            drop(coll_chunks);
            drop(coll_regs);

            // (c) Unified mixed-route Top-K: ingest Arrow fallback (k0:9, k1:8, k2:3) AND
            //     FrontCodedFingerprints (k2:10) into the SAME CompactFingerprintCollector +
            //     CompactHashBucketTable (4 radix partitions) so unified LocalByteHasher hashes
            //     land equal strings in the exact same partition and combine seamlessly.
            let mut gen_strs: Vec<&str> = Vec::with_capacity(20);
            gen_strs.extend(std::iter::repeat_n(fixtures[0].1[0].as_str(), 9));
            gen_strs.extend(std::iter::repeat_n(fixtures[0].1[1].as_str(), 8));
            gen_strs.extend(std::iter::repeat_n(fixtures[0].1[2].as_str(), 3));
            let gen_col: arrow::array::ArrayRef = Arc::new(StringArray::from(gen_strs));
            let mut mixed_collector = CompactFingerprintCollector::new(&aggs, 4);
            let mut mixed_res = FusedReservation::new("gen_mixed_test", &pool);
            let key_field = Arc::new(Field::new("k", DataType::Utf8, true));
            let flush_ctx = super::DictFlushCtx {
                source_field: &key_field,
                key_expr: None,
                work_diag: None,
                cancel: None,
            };
            mixed_collector
                .consume_fallback_arrow_with_reservation(
                    &gen_col,
                    None,
                    &flush_ctx,
                    Some((&mut mixed_res, 0)),
                )
                .expect("ingest generic arrow counts");
            let mut fp_counter = SliceCodeCounter::default();
            fp_counter.prepare_for_dict(ENTRIES_PER_DICT);
            fp_counter
                .consume_tile(PrimitiveTile {
                    values: &[2_u32; 10],
                    validity: TileValidity::AllValid,
                })
                .expect("count fp k2");
            mixed_collector
                .consume_live_codes_with_reservation(
                    DictValuesSlice::FrontCodedFingerprints(Arc::clone(&coll_entry)),
                    &fp_counter,
                    None,
                    Some((&mut mixed_res, 0)),
                )
                .expect("ingest fp k2 counts");
            mixed_collector
                .finalize_fallback_into_partitions(&mut mixed_res)
                .expect("finalize mixed partitions");
            let (mixed_reg, mixed_parts, _, _) = mixed_collector.into_parts();
            let mixed_regs = vec![mixed_reg];
            let mixed_top_k = DictTopKSpec {
                limit: 2,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            };
            let mut bucket_table = CompactHashBucketTable::new();
            let mut tbl_res = FusedReservation::new("tbl_mixed_test", &pool);
            let mut combined_cands = Vec::new();
            let mut combined_cands_res = FusedReservation::new("cands_mixed_test", &pool);
            for part_blocks in mixed_parts {
                if part_blocks.is_empty() {
                    continue;
                }
                let chunks = vec![(0_u32, part_blocks)];
                bucket_table
                    .ingest_partition(&chunks, &mut tbl_res, 0, None)
                    .expect("ingest mixed partition");
                let (mut c, c_res) = bucket_table
                    .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                        part_chunks: &chunks,
                        workers: &mixed_regs,
                        spec: mixed_top_k,
                        global_floor: None,
                        cancel: None,
                        pool: &pool,
                        exec_ctx: Some(&mut exec_ctx),
                        render_metrics: None,
                    })
                    .expect("extract mixed partition");
                combined_cands.append(&mut c);
                combined_cands_res
                    .sync_exact(compact_candidates_allocated_bytes(&combined_cands))
                    .expect("sync mixed cands");
                drop(c_res);
                drop(chunks);
            }
            let out_schema = Arc::new(Schema::new(vec![
                Field::new("k", DataType::Utf8, true),
                Field::new("cnt", DataType::Int64, false),
            ]));
            let mut emit_res = FusedReservation::new("emit_mixed_test", &pool);
            let mixed_batch = reduce_and_emit_compact_top_k_candidates(
                combined_cands,
                combined_cands_res,
                CompactLateReduceCtx {
                    workers: &mixed_regs,
                    opts: &CompactEmitOpts {
                        total_null_count: 0,
                        has_null_group: false,
                        aggs: &aggs,
                        top_k: mixed_top_k,
                        output_schema: &out_schema,
                        key_output_type: &DataType::Utf8,
                    },
                    exec_ctx: Some(&mut exec_ctx),
                    cancel: None,
                    pool: &pool,
                    render_metrics: None,
                },
                &mut emit_res,
            )
            .expect("emit mixed top-2 batch");
            let mixed_map = batches_to_map(&[mixed_batch]);
            assert_eq!(mixed_map.len(), 2, "Top-2 must emit exactly 2 winners");
            assert_eq!(
                mixed_map.get(&Some(fixtures[0].1[2].clone())),
                Some(&13),
                "k2 (3 arrow fallback + 10 fp-only = 13) must combine in the same partition and win #1"
            );
            assert_eq!(
                mixed_map.get(&Some(fixtures[0].1[0].clone())),
                Some(&9),
                "k0 (9 arrow fallback) must place #2"
            );

            drop(emit_res);
            drop(bucket_table);
            drop(tbl_res);
            drop(mixed_res);
            drop(mixed_regs);
            drop(coll_entry);
            drop(colliding_entry);
        }

        assert_eq!(pool.reserved(), 0);
    }

    /// Wave S3 contract test covering all 9 required deterministic cases for
    /// native fingerprint dictionaries inside [`CompactFingerprintCollector`] +
    /// predicate-pushdown safety:
    /// 1. Grouped key has `WHERE key <> ''` (real pushed predicate on
    ///    front-coded Vortex file -> exact non-empty counts, 0 empty/NULL
    ///    winners, fingerprint-only disabled for `key`).
    /// 2. Predicate reads another proven-independent column (`WHERE flag > 0`)
    ///    -> grouped key uses fingerprint-only with exact parity, 0 `FlatDict`
    ///    expansion, 0 staged `VarBinView` copies.
    /// 3. Reordered projection, missing/nullable column, and opaque custom
    ///    `PhysicalExpr` -> correct field-ID dependency handling and safe
    ///    fallback on unknown dependencies.
    /// 4. Mixed fingerprint / flat / nullable-VarBinView / Arrow-fallback
    ///    dictionaries -> unified `LocalByteHasher` partition-hash domain
    ///    combines equal strings across all representations.
    /// 5. Forced 64-bit partition-hash collisions and lexical ties ->
    ///    128-bit fingerprint separation + deferred `resolve_entry_bytes_into`
    ///    preserve exact counts and ASC/DESC ordering.
    /// 6. Warm repeated spans -> 0 counter-buffer growth (`counter_allocs == 1`)
    ///    and 0 per-row allocations.
    /// 7. Fingerprint-only counting phase -> 0 dummy views, 0 full dictionary
    ///    payload expansion, 0 staged `VarBinView` copies.
    /// 8. Lifetime / accounting -> exact `16 B/code` + validity + defined
    ///    overhead (`< 32 B/code`), `pool.reserved() == 0` after drop.
    /// 9. Admission refusal -> governed `ResourcesExhausted` failure or
    ///    fallback with `pool.reserved() == 0` (0 uncharged retained buffers).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_wave_s3_native_fingerprint_collector_and_predicate_pushdown_contract() {
        use std::collections::HashMap;
        use std::fmt;
        use std::hash::{Hash, Hasher};
        use std::sync::RwLock;

        use arrow::array::{Int32Array, Int64Array, StringArray};
        use datafusion::common::ScalarValue;
        use datafusion::datasource::physical_plan::FileSource as _;
        use datafusion::error::Result as DataFusionResult;
        use datafusion::execution::SessionStateBuilder;
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::logical_expr::{ColumnarValue, Operator};
        use datafusion::physical_expr::PhysicalExpr;
        use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
        use datafusion::physical_expr::projection::{ProjectionExpr, ProjectionExprs};
        use datafusion::physical_plan::{ExecutionPlan, collect};
        use vortex::array::IntoArray as _;
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::arrays::{DictArray, PrimitiveArray, VarBinArray, VarBinViewArray};
        use vortex::array::dtype::{DType, Nullability};
        use vortex::array::validity::Validity;
        use vortex::buffer::ByteBuffer;
        use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};
        use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;
        use vortex::mask::Mask;

        use super::super::dictionary::RetainedDictState;
        use super::super::dictionary::countwalk::{
            CompactCandidateExtractCtx, CompactEmitOpts, CompactFingerprintCollector,
            CompactHashBucketTable, CompactLateReduceCtx, DictGroupAggKind, DictTopKSpec,
            DictValuesSlice, compact_candidates_allocated_bytes,
            reduce_and_emit_compact_top_k_candidates,
        };
        use super::super::dictionary::front_light::{CodeTileScratch, SliceCodeCounter};
        use super::{
            AggregateOutputMode, DictFlushCtx, FusedDictGroupExec, FusedDictGroupSpec,
            prove_compact_hash_only_col_id,
        };
        use crate::catalog::iceberg_storage::BifrostIcebergStorage;
        use crate::oracle::exec::HotObjects;
        use crate::oracle::fused::memory::FusedReservation;
        use crate::oracle::vortex_scan::{
            CachedFrontCodedFingerprintsEntry, FrontCodedDictCache, VortexAttemptContext,
            fp128_bytes, oracle_vortex_session,
        };
        use crate::storage::BifrostStorage;
        use crate::storage::file_cache::{
            DictFingerprintTable, FlatDict, ImmutableFileCache, ObjectIdentity, RetainedFlatDict,
            UncachedFlatDictReservation,
        };
        use crate::storage::{SegmentExternalOwner, SegmentIdentity};
        use crate::vortex::BifrostVortexWriter;

        /// Opaque custom [`PhysicalExpr`] returning no children so dependency
        /// provers must treat it as unknown and disable fingerprint-only.
        #[derive(Debug, PartialEq, Eq)]
        struct OpaquePredicateExpr;

        impl fmt::Display for OpaquePredicateExpr {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("opaque_pred()")
            }
        }

        impl Hash for OpaquePredicateExpr {
            fn hash<H: Hasher>(&self, state: &mut H) {
                "opaque_pred".hash(state);
            }
        }

        impl PhysicalExpr for OpaquePredicateExpr {
            fn data_type(&self, _input_schema: &Schema) -> DataFusionResult<DataType> {
                Ok(DataType::Boolean)
            }

            fn nullable(&self, _input_schema: &Schema) -> DataFusionResult<bool> {
                Ok(false)
            }

            fn evaluate(&self, _batch: &RecordBatch) -> DataFusionResult<ColumnarValue> {
                Ok(ColumnarValue::Scalar(ScalarValue::Boolean(Some(true))))
            }

            fn children(&self) -> Vec<&Arc<dyn PhysicalExpr>> {
                Vec::new()
            }

            fn with_new_children(
                self: Arc<Self>,
                _children: Vec<Arc<dyn PhysicalExpr>>,
            ) -> DataFusionResult<Arc<dyn PhysicalExpr>> {
                Ok(self)
            }

            fn fmt_sql(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("opaque_pred()")
            }
        }

        // Build a realistic sealed front-coded Vortex warehouse file with
        // explicit PARQUET:field_id metadata: (flag: i32 [id=10], key: Utf8 [id=20], id: i64 [id=30]).
        let dir = tempfile::tempdir().expect("tempdir");
        let tenant = *crate::oracle::exec::tests::FIXTURE_TENANT;
        let field_flag =
            Field::new("flag", DataType::Int32, false).with_metadata(HashMap::from([(
                crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
                "10".to_owned(),
            )]));
        let field_key = Field::new("key", DataType::Utf8, true).with_metadata(HashMap::from([(
            crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
            "20".to_owned(),
        )]));
        let field_id = Field::new("id", DataType::Int64, false).with_metadata(HashMap::from([(
            crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
            "30".to_owned(),
        )]));
        let schema = Arc::new(Schema::new(vec![field_flag, field_key, field_id]));

        let distinct_keys = 128_usize; // > 4 front-coded restart blocks
        let total_rows = 8_192_usize;
        let mut flags = Vec::with_capacity(total_rows);
        let mut keys: Vec<Option<String>> = Vec::with_capacity(total_rows);
        let mut ids = Vec::with_capacity(total_rows);
        let mut expected_non_empty: BTreeMap<String, i64> = BTreeMap::new();
        let mut expected_flag_pos: BTreeMap<Option<String>, i64> = BTreeMap::new();

        for r in 0..total_rows {
            let flag = i32::from(r % 3 != 0);
            let key = if r % 19 == 0 {
                None
            } else if r % 7 == 0 {
                Some(String::new())
            } else {
                // Zipf-like skewed distribution over 128 long front-coded URLs.
                let k_idx = if r % 5 == 0 { r % 4 } else { r % distinct_keys };
                Some(format!(
                    "https://cdn.wyrd.internal/org-01/shard-{:02}/asset-path-entry-{k_idx:05}",
                    k_idx / 16
                ))
            };
            if let Some(ref k) = key
                && !k.is_empty()
            {
                *expected_non_empty.entry(k.clone()).or_insert(0) += 1;
            }
            if flag > 0 {
                *expected_flag_pos.entry(key.clone()).or_insert(0) += 1;
            }
            flags.push(flag);
            keys.push(key);
            ids.push(i64::try_from(r).expect("fits i64"));
        }

        let rb = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int32Array::from(flags)),
                Arc::new(StringArray::from(keys)),
                Arc::new(Int64Array::from(ids)),
            ],
        )
        .expect("record batch");

        let rel_path = "wave_s3_front_coded.vortex";
        let rel_path_owned = rel_path.to_owned();
        let file_bytes = tokio::task::spawn_blocking(move || {
            let mut writer = BifrostVortexWriter::try_new_with_options(
                Vec::new(),
                rb.schema_ref(),
                &rel_path_owned,
                crate::vortex::VortexWriterOptions {
                    two_layer_compact: true,
                    ..crate::vortex::VortexWriterOptions::default()
                },
            )
            .expect("writer opens");
            writer.write(&rb).expect("write batch");
            writer.finish(tenant, None).expect("seal").2
        })
        .await
        .expect("join seal");
        std::fs::write(dir.path().join(rel_path), &file_bytes).expect("write file");
        let file_size = u64::try_from(file_bytes.len()).expect("u64");
        let top_k = DictTopKSpec {
            limit: 8,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        };
        let out_schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let url = ObjectStoreUrl::parse("memory://wave_s3_test/").expect("url");

        // --- Case 1: Grouped key has `WHERE key <> ''` ---
        // Must disable fingerprint-only for `key`, run real pushed predicate,
        // emit exact non-empty counts with 0 empty/NULL winners, and 0 fp-only builds.
        {
            let storage = BifrostStorage::for_test(dir.path(), true);
            let file_cache = storage.immutable_file_cache();
            let warehouse = Arc::new(BifrostIcebergStorage::new(
                Arc::clone(&storage),
                &format!("file://{}", dir.path().display()),
            ));
            let base_file_src = crate::oracle::vortex_scan::vortex_source(
                &HotObjects::Warehouse(warehouse),
                tenant,
                &schema,
            );
            let pred_key_not_empty: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
                Arc::new(Column::new("key", 1)),
                Operator::NotEq,
                Arc::new(Literal::new(ScalarValue::Utf8(Some(String::new())))),
            ));
            let pushed = base_file_src
                .try_pushdown_filters(
                    vec![pred_key_not_empty],
                    &datafusion::config::ConfigOptions::default(),
                )
                .expect("pushdown key <> ''");
            let pushed_src = pushed
                .updated_node
                .expect("vortex accepts key <> ''")
                .downcast_ref::<VortexSource>()
                .expect("VortexSource")
                .clone();
            let pushed_src = Arc::new(pushed_src);
            let fsc = FileScanConfigBuilder::new(
                url.clone(),
                Arc::clone(&pushed_src)
                    as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
            )
            .with_file(PartitionedFile::new(rel_path, file_size))
            .build();
            let spec = FusedDictGroupSpec {
                file_scan_config: fsc,
                vortex_source: pushed_src,
                source_scan_col: 1,
                source_field: Arc::clone(&schema.fields()[1]),
                key_expr: None,
                key_output_type: DataType::Utf8,
                aggs: vec![DictGroupAggKind::CountStar],
                output_mode: AggregateOutputMode::Single,
                output_schema: Arc::clone(&out_schema),
                has_filter: true,
            };
            assert_eq!(
                prove_compact_hash_only_col_id(&spec),
                None,
                "Case 1: WHERE key <> '' MUST disable fingerprint-only for key"
            );
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let rt = RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build_arc()
                .expect("rt");
            rt.register_object_store(url.as_ref(), Arc::clone(storage.objects()));
            let df_ctx = SessionContext::new_with_state(
                SessionStateBuilder::new()
                    .with_default_features()
                    .with_runtime_env(rt)
                    .build(),
            );
            let exec: Arc<dyn ExecutionPlan> =
                Arc::new(FusedDictGroupExec::from_spec(spec).with_top_k(Some(top_k)));
            let batches = collect(exec, df_ctx.task_ctx())
                .await
                .expect("collect case 1");
            let actual_map = batches_to_map(&batches);
            assert!(
                !actual_map.contains_key(&None),
                "Case 1: WHERE key <> '' must produce 0 NULL winners"
            );
            assert!(
                !actual_map.contains_key(&Some(String::new())),
                "Case 1: WHERE key <> '' must produce 0 empty-string winners"
            );
            let mut expected_top: Vec<(String, i64)> = expected_non_empty.into_iter().collect();
            expected_top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            expected_top.truncate(top_k.limit);
            assert_eq!(actual_map.len(), expected_top.len());
            for (k, c) in expected_top {
                assert_eq!(
                    actual_map.get(&Some(k.clone())),
                    Some(&c),
                    "Case 1: exact non-empty count mismatch for {k}"
                );
            }
            let stats = file_cache.expect("file_cache").dict_hot_path_stats();
            assert_eq!(
                stats.fingerprint_only_builds, 0,
                "Case 1: WHERE key <> '' must not build fingerprint-only tables"
            );
            drop(batches);
            assert_eq!(pool.reserved(), 0, "Case 1: pool must settle to 0");
        }

        // --- Case 2 & Case 7: Predicate on another proven-independent column (`WHERE flag > 0`) ---
        // Must enable fingerprint-only for `key` (field_id=20), emit exact parity,
        // and execute with 0 FlatDict expansion, 0 expanded payload bytes, 0 staged VarBinView copies.
        {
            let storage = BifrostStorage::for_test(dir.path(), true);
            let file_cache = storage.immutable_file_cache();
            let warehouse = Arc::new(BifrostIcebergStorage::new(
                Arc::clone(&storage),
                &format!("file://{}", dir.path().display()),
            ));
            let base_file_src = crate::oracle::vortex_scan::vortex_source(
                &HotObjects::Warehouse(warehouse),
                tenant,
                &schema,
            );
            let pred_flag_pos: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
                Arc::new(Column::new("flag", 0)),
                Operator::Gt,
                Arc::new(Literal::new(ScalarValue::Int32(Some(0)))),
            ));
            let pushed = base_file_src
                .try_pushdown_filters(
                    vec![pred_flag_pos],
                    &datafusion::config::ConfigOptions::default(),
                )
                .expect("pushdown flag > 0");
            let pushed_src = pushed
                .updated_node
                .expect("vortex accepts flag > 0")
                .downcast_ref::<VortexSource>()
                .expect("VortexSource")
                .clone();
            let pushed_src = Arc::new(pushed_src);
            let fsc = FileScanConfigBuilder::new(
                url.clone(),
                Arc::clone(&pushed_src)
                    as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
            )
            .with_file(PartitionedFile::new(rel_path, file_size))
            .build();
            let spec = FusedDictGroupSpec {
                file_scan_config: fsc,
                vortex_source: pushed_src,
                source_scan_col: 1,
                source_field: Arc::clone(&schema.fields()[1]),
                key_expr: None,
                key_output_type: DataType::Utf8,
                aggs: vec![DictGroupAggKind::CountStar],
                output_mode: AggregateOutputMode::Single,
                output_schema: Arc::clone(&out_schema),
                has_filter: true,
            };
            assert_eq!(
                prove_compact_hash_only_col_id(&spec),
                Some(20),
                "Case 2: WHERE flag > 0 must prove key (field_id=20) eligible for fingerprint-only"
            );
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let rt = RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build_arc()
                .expect("rt");
            rt.register_object_store(url.as_ref(), Arc::clone(storage.objects()));
            let df_ctx = SessionContext::new_with_state(
                SessionStateBuilder::new()
                    .with_default_features()
                    .with_runtime_env(rt)
                    .build(),
            );
            let exec: Arc<dyn ExecutionPlan> =
                Arc::new(FusedDictGroupExec::from_spec(spec).with_top_k(Some(top_k)));
            let batches = collect(exec, df_ctx.task_ctx())
                .await
                .expect("collect case 2");
            let actual_map = batches_to_map(&batches);
            let mut expected_top: Vec<(Option<String>, i64)> =
                expected_flag_pos.into_iter().collect();
            expected_top.sort_by(|a, b| {
                b.1.cmp(&a.1).then_with(|| match (&a.0, &b.0) {
                    (None, None) => std::cmp::Ordering::Equal,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (Some(ka), Some(kb)) => ka.cmp(kb),
                })
            });
            expected_top.truncate(top_k.limit);
            assert_eq!(actual_map.len(), expected_top.len());
            for (k, c) in expected_top {
                assert_eq!(
                    actual_map.get(&k),
                    Some(&c),
                    "Case 2: exact count parity mismatch for {k:?}"
                );
            }
            let stats = file_cache.expect("file_cache").dict_hot_path_stats();
            assert!(
                stats.fingerprint_only_builds >= 1,
                "Case 2/7: proven-independent predicate must execute fingerprint-only path"
            );
            assert_eq!(
                stats.cold_dictionary_builds, 0,
                "Case 7: fingerprint-only counting must trigger 0 full FlatDict expansions"
            );
            assert_eq!(
                stats.direct_decode_payload_bytes, 0,
                "Case 7: fingerprint-only counting must write 0 expanded payload bytes"
            );
            drop(batches);
            assert_eq!(pool.reserved(), 0, "Case 2: pool must settle to 0");
        }

        // --- Case 3: Reordered projection, missing/unknown column, opaque expression ---
        {
            let base_src = Arc::new(VortexSource::new(
                Arc::clone(&schema).into(),
                oracle_vortex_session(),
            ));
            // Reordered projection: scan outputs `[id (col 2), key (col 1)]` so `source_scan_col = 1`
            // maps to file column 1 (`key`, field_id = 20).
            let reordered_proj = ProjectionExprs::new(vec![
                ProjectionExpr::new(Arc::new(Column::new("id", 2)), "id"),
                ProjectionExpr::new(Arc::new(Column::new("key", 1)), "key"),
            ]);
            let pred_flag: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
                Arc::new(Column::new("flag", 0)),
                Operator::Gt,
                Arc::new(Literal::new(ScalarValue::Int32(Some(0)))),
            ));
            let src_reordered = Arc::new(
                base_src
                    .try_pushdown_projection(&reordered_proj)
                    .expect("proj")
                    .expect("updated")
                    .try_pushdown_filters(
                        vec![pred_flag],
                        &datafusion::config::ConfigOptions::default(),
                    )
                    .expect("filter")
                    .updated_node
                    .expect("updated")
                    .downcast_ref::<VortexSource>()
                    .expect("VortexSource")
                    .clone(),
            );
            let fsc_reordered =
                FileScanConfigBuilder::new(url.clone(), Arc::clone(&src_reordered) as Arc<_>)
                    .build();
            let spec_reordered = FusedDictGroupSpec {
                file_scan_config: fsc_reordered,
                vortex_source: src_reordered,
                source_scan_col: 1,
                source_field: Arc::clone(&schema.fields()[1]),
                key_expr: None,
                key_output_type: DataType::Utf8,
                aggs: vec![DictGroupAggKind::CountStar],
                output_mode: AggregateOutputMode::Single,
                output_schema: Arc::clone(&out_schema),
                has_filter: true,
            };
            assert_eq!(
                prove_compact_hash_only_col_id(&spec_reordered),
                Some(20),
                "Case 3a: reordered projection must resolve key field_id=20"
            );

            // Missing / out-of-bounds column reference in predicate -> must return None.
            let missing_col_pred: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
                Arc::new(Column::new("missing_col", 99)),
                Operator::Gt,
                Arc::new(Literal::new(ScalarValue::Int32(Some(0)))),
            ));
            assert!(
                !super::expr_proven_independent_of_col(&missing_col_pred, 1, "key", &schema),
                "Case 3b: missing/out-of-bounds column in predicate must fail independence proof"
            );

            // Opaque custom PhysicalExpr -> must return None.
            let opaque_pred: Arc<dyn PhysicalExpr> = Arc::new(OpaquePredicateExpr);
            assert!(
                !super::expr_proven_independent_of_col(&opaque_pred, 1, "key", &schema),
                "Case 3c: opaque expression with no children must fail independence proof"
            );

            // Derived key_expr -> must return None.
            let mut spec_derived = spec_reordered.clone();
            spec_derived.key_expr = Some(Arc::new(Column::new("key", 0)));
            assert_eq!(
                prove_compact_hash_only_col_id(&spec_derived),
                None,
                "Case 3d: derived key_expr must disable fingerprint-only"
            );

            // Execution-level fallback: opaque predicate + missing-column file both execute
            // safely with exact parity and 0 pool leak.
            let storage_fb = BifrostStorage::for_test(dir.path(), true);
            let fc_fb = storage_fb.immutable_file_cache();
            let wh_fb = Arc::new(BifrostIcebergStorage::new(
                Arc::clone(&storage_fb),
                &format!("file://{}", dir.path().display()),
            ));
            let base_fb_src = crate::oracle::vortex_scan::vortex_source(
                &HotObjects::Warehouse(wh_fb),
                tenant,
                &schema,
            );
            let pushed_opaque = base_fb_src
                .try_pushdown_filters(
                    vec![Arc::new(OpaquePredicateExpr) as Arc<dyn PhysicalExpr>],
                    &datafusion::config::ConfigOptions::default(),
                )
                .expect("opaque pushdown");
            let opaque_src = Arc::new(
                pushed_opaque
                    .updated_node
                    .unwrap_or_else(|| Arc::clone(&base_fb_src))
                    .downcast_ref::<VortexSource>()
                    .expect("VortexSource")
                    .clone(),
            );
            let fsc_opaque = FileScanConfigBuilder::new(
                url.clone(),
                Arc::clone(&opaque_src)
                    as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
            )
            .with_file(PartitionedFile::new(rel_path, file_size))
            .build();
            let spec_opaque = FusedDictGroupSpec {
                file_scan_config: fsc_opaque,
                vortex_source: opaque_src,
                source_scan_col: 1,
                source_field: Arc::clone(&schema.fields()[1]),
                key_expr: None,
                key_output_type: DataType::Utf8,
                aggs: vec![DictGroupAggKind::CountStar],
                output_mode: AggregateOutputMode::Single,
                output_schema: Arc::clone(&out_schema),
                has_filter: true,
            };
            assert_eq!(
                prove_compact_hash_only_col_id(&spec_opaque),
                None,
                "Case 3e: opaque/unpushable predicate must disable fingerprint-only at exec level"
            );
            let pool_fb: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let rt_fb = RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool_fb))
                .build_arc()
                .expect("rt");
            rt_fb.register_object_store(url.as_ref(), Arc::clone(storage_fb.objects()));
            let df_fb = SessionContext::new_with_state(
                SessionStateBuilder::new()
                    .with_default_features()
                    .with_runtime_env(rt_fb)
                    .build(),
            );
            let exec_opaque: Arc<dyn ExecutionPlan> =
                Arc::new(FusedDictGroupExec::from_spec(spec_opaque).with_top_k(Some(top_k)));
            let opaque_batches = collect(exec_opaque, df_fb.task_ctx())
                .await
                .expect("collect opaque fallback");
            assert!(
                !opaque_batches.is_empty(),
                "Case 3e: opaque fallback execution must produce exact output batches"
            );
            assert_eq!(
                fc_fb
                    .expect("file_cache")
                    .dict_hot_path_stats()
                    .fingerprint_only_builds,
                0,
                "Case 3e: opaque fallback must not build fingerprint-only tables"
            );
            drop(opaque_batches);
            assert_eq!(pool_fb.reserved(), 0, "Case 3e: pool must settle to 0");

            // Missing-column schema-evolution file (file has only `flag` & `id`, missing `key`).
            let missing_schema = Arc::new(Schema::new(vec![
                schema.field(0).clone(),
                schema.field(2).clone(),
            ]));
            let missing_rb = RecordBatch::try_new(
                Arc::clone(&missing_schema),
                vec![
                    Arc::new(Int32Array::from(vec![1_i32; 64])),
                    Arc::new(Int64Array::from((0_i64..64).collect::<Vec<_>>())),
                ],
            )
            .expect("missing rb");
            let missing_rel = "wave_s3_missing_key.vortex";
            let missing_rel_owned = missing_rel.to_owned();
            let missing_bytes = tokio::task::spawn_blocking(move || {
                let mut w = BifrostVortexWriter::try_new(
                    Vec::new(),
                    missing_rb.schema_ref(),
                    &missing_rel_owned,
                    &[],
                )
                .expect("writer");
                w.write(&missing_rb).expect("write");
                w.finish(tenant, None).expect("seal").2
            })
            .await
            .expect("join");
            std::fs::write(dir.path().join(missing_rel), &missing_bytes).expect("write");
            let missing_size = u64::try_from(missing_bytes.len()).expect("u64");
            let fsc_missing = FileScanConfigBuilder::new(url.clone(), Arc::clone(&base_fb_src))
                .with_file(PartitionedFile::new(missing_rel, missing_size))
                .build();
            let missing_vsrc = Arc::new(
                base_fb_src
                    .as_ref()
                    .downcast_ref::<VortexSource>()
                    .expect("VortexSource")
                    .clone(),
            );
            let exec_missing: Arc<dyn ExecutionPlan> = Arc::new(
                FusedDictGroupExec::from_spec(FusedDictGroupSpec {
                    file_scan_config: fsc_missing,
                    vortex_source: missing_vsrc,
                    source_scan_col: 1,
                    source_field: Arc::clone(&schema.fields()[1]),
                    key_expr: None,
                    key_output_type: DataType::Utf8,
                    aggs: vec![DictGroupAggKind::CountStar],
                    output_mode: AggregateOutputMode::Single,
                    output_schema: Arc::clone(&out_schema),
                    has_filter: false,
                })
                .with_top_k(Some(top_k)),
            );
            let missing_batches = collect(exec_missing, df_fb.task_ctx())
                .await
                .expect("collect missing-key file");
            let missing_map = batches_to_map(&missing_batches);
            assert_eq!(
                missing_map.get(&None),
                Some(&64),
                "Case 3f: missing `key` column file must safely emit (NULL, 64)"
            );
            drop(missing_batches);
            assert_eq!(pool_fb.reserved(), 0, "Case 3f: pool must settle to 0");
        }

        // --- Cases 4, 5, 6, 8, 9: Unified collector, mixed dicts, forced collisions + lexical ties,
        //     warm repeated spans, exact 16 B/code lifetime/accounting, and admission refusal ---
        {
            const N_DICT: usize = 256;
            let session = oracle_vortex_session();
            let mut exec_ctx = session.create_execution_ctx();
            let file_cache = Arc::new(ImmutableFileCache::new(64 * 1024 * 1024, None));
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let attempt = VortexAttemptContext::new();
            attempt.bind(None, Some(Arc::clone(&pool)));
            let fc_cache = FrontCodedDictCache::new(
                Arc::clone(&file_cache),
                Arc::clone(&attempt),
                Arc::new(RwLock::new(HashMap::new())),
            );

            let strings: Vec<String> = (0..N_DICT)
                .map(|i| format!("https://wyrd.dev/wave-s3/group-key-{i:04}"))
                .collect();
            let mut offsets: Vec<u32> = Vec::with_capacity(N_DICT + 1);
            offsets.push(0);
            let mut raw_bytes = Vec::new();
            let mut prev: Option<&str> = None;
            for (idx, cur) in strings.iter().enumerate() {
                if idx % FRONT_CODE_BLOCK_SIZE == 0 {
                    raw_bytes.extend_from_slice(cur.as_bytes());
                } else if let Some(p) = prev {
                    let shared = p
                        .bytes()
                        .zip(cur.bytes())
                        .take_while(|(a, b)| a == b)
                        .count();
                    raw_bytes.push(u8::try_from(shared).expect("u8"));
                    raw_bytes.extend_from_slice(&cur.as_bytes()[shared..]);
                }
                offsets.push(u32::try_from(raw_bytes.len()).expect("u32"));
                prev = Some(cur.as_str());
            }
            let tagged_bytes = SegmentExternalOwner::tag_buffer(
                ByteBuffer::from(raw_bytes),
                SegmentIdentity {
                    tenant_id: tenant,
                    object: ObjectIdentity::from_path("wave_s3_fp_unit.vortex", None),
                    segment_id: 777,
                },
                *blake3::hash(b"wave_s3_fp_unit.vortex").as_bytes(),
            );
            let fc_arr = VarBinArray::new(
                PrimitiveArray::from_iter(offsets).into_array(),
                tagged_bytes,
                DType::Utf8(Nullability::NonNullable),
                Validity::NonNullable,
                &mut exec_ctx,
            )
            .into_array();

            // Case 8: Exact 16 B/code + defined overhead (NO 16 B/code dummy view charge) and
            //         full release on drop (`pool.reserved() == 0`).
            let fp_entry = fc_cache
                .decode_front_coded_fingerprints_sync(&fc_arr, &mut exec_ctx)
                .expect("build fp entry");
            let expected_exact_reserved = size_of::<CachedFrontCodedFingerprintsEntry>()
                + N_DICT * size_of::<[u64; 2]>()
                + size_of::<(
                    crate::storage::file_cache::FlatDictKey,
                    std::sync::Weak<CachedFrontCodedFingerprintsEntry>,
                )>();
            assert_eq!(
                pool.reserved(),
                expected_exact_reserved,
                "Case 8: reservation must be exact 16 B/code + defined overhead (0 dummy view bytes)"
            );
            assert!(
                pool.reserved() < N_DICT * 32,
                "Case 8: must NOT charge >= 32 B/code dummy views"
            );
            let fp_stats = file_cache.dict_hot_path_stats();
            assert_eq!(
                fp_stats.staged_varbinview_copies, 0,
                "Case 7: direct VarBin front-coded fingerprint build must perform 0 staged VarBinView copies"
            );
            assert_eq!(
                fp_stats.cold_dictionary_builds, 0,
                "Case 7: fingerprint-only build must trigger 0 full FlatDict expansions"
            );
            assert_eq!(
                fp_stats.direct_decode_payload_bytes, 0,
                "Case 7: fingerprint-only build must write 0 expanded payload bytes"
            );

            // Case 4: Mix FrontCodedFingerprints + FlatDict + nullable VarBinView + Arrow fallback
            //         in a single 4-partition CompactFingerprintCollector; equal strings must land
            //         in the exact same partition and combine.
            let aggs = vec![DictGroupAggKind::CountStar];
            let mut collector = CompactFingerprintCollector::new(&aggs, 4);
            let mut col_res = FusedReservation::new("wave_s3_mixed", &pool);

            // (a) FrontCodedFingerprints: key[0] x 5, key[1] x 2
            let mut c_fp = SliceCodeCounter::default();
            c_fp.prepare_for_dict(N_DICT);
            c_fp.consume_tile(PrimitiveTile {
                values: &[0_u32, 0, 0, 0, 0, 1, 1],
                validity: TileValidity::AllValid,
            })
            .expect("count fp");
            collector
                .consume_live_codes_with_reservation(
                    DictValuesSlice::FrontCodedFingerprints(Arc::clone(&fp_entry)),
                    &c_fp,
                    None,
                    Some((&mut col_res, 0)),
                )
                .expect("ingest fp");

            // (b) FlatDict: key[0] x 4, key[2] x 6
            let mut flat_offsets = vec![0_u32];
            let mut flat_bytes = Vec::new();
            for s in &strings[..4] {
                flat_bytes.extend_from_slice(s.as_bytes());
                flat_offsets.push(u32::try_from(flat_bytes.len()).expect("u32"));
            }
            let flat_dict = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
                flat: FlatDict {
                    offsets: vortex::buffer::Buffer::<u32>::from(flat_offsets),
                    bytes: flat_bytes,
                    is_sorted: true,
                    empty_code: None,
                    is_binary: false,
                },
                reservation: None,
            }));
            let mut c_flat = SliceCodeCounter::default();
            c_flat.prepare_for_dict(4);
            c_flat
                .consume_tile(PrimitiveTile {
                    values: &[0_u32, 0, 0, 0, 2, 2, 2, 2, 2, 2],
                    validity: TileValidity::AllValid,
                })
                .expect("count flat");
            collector
                .consume_live_codes_with_reservation(
                    DictValuesSlice::Flat(flat_dict),
                    &c_flat,
                    None,
                    Some((&mut col_res, 0)),
                )
                .expect("ingest flat");

            // (c) Nullable VarBinView dict: [Some(key[0]), None, Some(key[1])]
            let vbv = VarBinViewArray::from_iter_nullable_str([
                Some(strings[0].as_str()),
                None,
                Some(strings[1].as_str()),
            ]);
            let vbv_slice = DictValuesSlice::VarBinView {
                values: vbv,
                validity: Mask::from_iter([true, false, true]),
            };
            let mut c_vbv = SliceCodeCounter::default();
            c_vbv.prepare_for_dict(3);
            c_vbv
                .consume_tile(PrimitiveTile {
                    values: &[0_u32, 0, 1, 1, 2, 2, 2],
                    validity: TileValidity::AllValid,
                })
                .expect("count vbv");
            collector
                .consume_live_codes_with_reservation(
                    vbv_slice,
                    &c_vbv,
                    None,
                    Some((&mut col_res, 0)),
                )
                .expect("ingest vbv");

            // (d) Arrow fallback: key[0] x 3, key[3] x 4
            let arrow_col: arrow::array::ArrayRef = Arc::new(StringArray::from(vec![
                strings[0].as_str(),
                strings[0].as_str(),
                strings[0].as_str(),
                strings[3].as_str(),
                strings[3].as_str(),
                strings[3].as_str(),
                strings[3].as_str(),
            ]));
            let key_field = Arc::new(Field::new("key", DataType::Utf8, true));
            let flush_ctx = DictFlushCtx {
                source_field: &key_field,
                key_expr: None,
                work_diag: None,
                cancel: None,
            };
            collector
                .consume_fallback_arrow_with_reservation(
                    &arrow_col,
                    None,
                    &flush_ctx,
                    Some((&mut col_res, 0)),
                )
                .expect("ingest arrow fallback");
            collector
                .finalize_fallback_into_partitions(&mut col_res)
                .expect("finalize fallback");

            let (reg, parts, null_cnt, has_null) = collector.into_parts();
            assert!(
                has_null && null_cnt == 2,
                "Case 4: NULL dict entry must count 2"
            );
            let regs = vec![reg];
            let mut tbl = CompactHashBucketTable::new();
            let mut tbl_res = FusedReservation::new("wave_s3_mixed_tbl", &pool);
            let mixed_spec = DictTopKSpec {
                limit: 10,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            };
            let mut cands = Vec::new();
            let mut cands_res = FusedReservation::new("wave_s3_mixed_cands", &pool);
            for p in parts {
                if p.is_empty() {
                    continue;
                }
                let chunks = vec![(0_u32, p)];
                tbl.ingest_partition(&chunks, &mut tbl_res, 0, None)
                    .expect("ingest mixed");
                let (mut c, cr) = tbl
                    .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                        part_chunks: &chunks,
                        workers: &regs,
                        spec: mixed_spec,
                        global_floor: None,
                        cancel: None,
                        pool: &pool,
                        exec_ctx: Some(&mut exec_ctx),
                        render_metrics: None,
                    })
                    .expect("extract mixed");
                assert_eq!(
                    tbl.mid_merge_byte_eq_comparisons(),
                    0,
                    "Case 4: unified 128-bit Fp128 merge must perform 0 mid-merge byte-equality comparisons"
                );
                cands.append(&mut c);
                cands_res
                    .sync_exact(compact_candidates_allocated_bytes(&cands))
                    .expect("sync mixed cands");
                drop(cr);
                drop(chunks);
            }
            let mut mixed_out_res = FusedReservation::new("wave_s3_mixed_out", &pool);
            let mixed_batch = reduce_and_emit_compact_top_k_candidates(
                cands,
                cands_res,
                CompactLateReduceCtx {
                    workers: &regs,
                    opts: &CompactEmitOpts {
                        total_null_count: 0,
                        has_null_group: false,
                        aggs: &aggs,
                        top_k: mixed_spec,
                        output_schema: &out_schema,
                        key_output_type: &DataType::Utf8,
                    },
                    exec_ctx: Some(&mut exec_ctx),
                    cancel: None,
                    pool: &pool,
                    render_metrics: None,
                },
                &mut mixed_out_res,
            )
            .expect("reduce mixed");
            let mk = mixed_batch
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("utf8");
            let mc = mixed_batch
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64");
            let by_key: HashMap<Vec<u8>, u64> = (0..mixed_batch.num_rows())
                .map(|i| {
                    (
                        mk.value(i).as_bytes().to_vec(),
                        u64::try_from(mc.value(i)).expect("non-negative count"),
                    )
                })
                .collect();
            assert_eq!(
                by_key.get(strings[0].as_bytes()),
                Some(&14),
                "Case 4: key[0] (5 fp + 4 flat + 2 vbv + 3 arrow = 14) must combine across all 4 representations"
            );
            assert_eq!(by_key.get(strings[1].as_bytes()), Some(&5));
            assert_eq!(by_key.get(strings[2].as_bytes()), Some(&6));
            assert_eq!(by_key.get(strings[3].as_bytes()), Some(&4));
            drop(mixed_batch);
            drop(mixed_out_res);
            drop(tbl);
            drop(tbl_res);
            drop(col_res);
            drop(regs);

            // Case 4b: Verify deferred restart-block decodes match ONLY the winning Top-K rows
            //          (16 distinct keys in 1 partition, limit=2 -> exactly 2 block decodes, 0 mid-merge byte eq).
            {
                fp_entry.reset_resolve_block_calls();
                let mut topk_counter = SliceCodeCounter::default();
                topk_counter.prepare_for_dict(N_DICT);
                let mut codes_buf = Vec::new();
                for k in 0..16_u32 {
                    let reps = usize::try_from(16 - k).expect("usize");
                    codes_buf.extend(std::iter::repeat_n(k, reps));
                }
                topk_counter
                    .consume_tile(PrimitiveTile {
                        values: &codes_buf,
                        validity: TileValidity::AllValid,
                    })
                    .expect("count 16 keys");
                let mut c16 = CompactFingerprintCollector::new(&aggs, 1);
                let mut r16 = FusedReservation::new("wave_s3_deferred_only", &pool);
                c16.consume_live_codes_with_reservation(
                    DictValuesSlice::FrontCodedFingerprints(Arc::clone(&fp_entry)),
                    &topk_counter,
                    None,
                    Some((&mut r16, 0)),
                )
                .expect("ingest 16 keys");
                let (reg16, parts16, _, _) = c16.into_parts();
                let regs16 = vec![reg16];
                let chunks16 = vec![(0_u32, parts16.into_iter().next().expect("part 0"))];
                let mut tbl16 = CompactHashBucketTable::new();
                let mut tbl16_res = FusedReservation::new("wave_s3_deferred_tbl", &pool);
                tbl16
                    .ingest_partition(&chunks16, &mut tbl16_res, 0, None)
                    .expect("ingest 16");
                let spec16 = DictTopKSpec {
                    limit: 2,
                    count_agg_idx: 0,
                    key_tie_break: Some((false, false)),
                };
                let (c16, c16_res) = tbl16
                    .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                        part_chunks: &chunks16,
                        workers: &regs16,
                        spec: spec16,
                        global_floor: None,
                        cancel: None,
                        pool: &pool,
                        exec_ctx: Some(&mut exec_ctx),
                        render_metrics: None,
                    })
                    .expect("extract top-2");
                assert_eq!(tbl16.mid_merge_byte_eq_comparisons(), 0);
                assert_eq!(
                    fp_entry.resolve_block_calls(),
                    0,
                    "Case 4b: candidate extraction must perform 0 restart-block decodes"
                );
                let mut out16_res = FusedReservation::new("wave_s3_deferred_out", &pool);
                let batch16 = reduce_and_emit_compact_top_k_candidates(
                    c16,
                    c16_res,
                    CompactLateReduceCtx {
                        workers: &regs16,
                        opts: &CompactEmitOpts {
                            total_null_count: 0,
                            has_null_group: false,
                            aggs: &aggs,
                            top_k: spec16,
                            output_schema: &out_schema,
                            key_output_type: &DataType::Utf8,
                        },
                        exec_ctx: Some(&mut exec_ctx),
                        cancel: None,
                        pool: &pool,
                        render_metrics: None,
                    },
                    &mut out16_res,
                )
                .expect("reduce top-2");
                assert_eq!(batch16.num_rows(), 2);
                assert_eq!(
                    fp_entry.resolve_block_calls(),
                    2,
                    "Case 4b: deferred restart-block decodes must match ONLY the 2 Top-K winners (not the 14 losers)"
                );
                drop(batch16);
                drop(out16_res);
                drop(tbl16);
                drop(tbl16_res);
                drop(r16);
                drop(chunks16);
                drop(regs16);
            }

            // Case 5: Forced 64-bit partition-hash collision + exact lexical ties (ASC and DESC).
            let forced_lo = 0xCAFE_BABE_1234_5678_u64;
            let mut coll_fps: Vec<[u64; 2]> = (0..N_DICT)
                .map(|i| [forced_lo, fp128_bytes(strings[i].as_bytes())[1]])
                .collect();
            // Ensure distinct hi words for codes 0, 1, 2 (all colliding on lo).
            coll_fps[0] = [forced_lo, 100];
            coll_fps[1] = [forced_lo, 200];
            coll_fps[2] = [forced_lo, 300];
            let coll_entry = Arc::new(CachedFrontCodedFingerprintsEntry::new_for_test(
                DictFingerprintTable {
                    fingerprints: coll_fps.into_boxed_slice(),
                    validity: None,
                },
                fc_arr.clone(),
            ));
            let mut tie_counter = SliceCodeCounter::default();
            tie_counter.prepare_for_dict(N_DICT);
            // code 0, 1, 2 all tied at count = 4!
            tie_counter
                .consume_tile(PrimitiveTile {
                    values: &[0_u32, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2],
                    validity: TileValidity::AllValid,
                })
                .expect("count ties");
            for (desc, expected_keys) in [
                (false, vec![strings[0].clone(), strings[1].clone()]),
                (true, vec![strings[2].clone(), strings[1].clone()]),
            ] {
                let mut tc = CompactFingerprintCollector::new(&aggs, 1);
                let mut tr = FusedReservation::new("wave_s3_tie", &pool);
                tc.consume_live_codes_with_reservation(
                    DictValuesSlice::FrontCodedFingerprints(Arc::clone(&coll_entry)),
                    &tie_counter,
                    None,
                    Some((&mut tr, 0)),
                )
                .expect("ingest ties");
                let (treg, tparts, _, _) = tc.into_parts();
                let tregs = vec![treg];
                let tchunks = vec![(0_u32, tparts.into_iter().next().expect("part 0"))];
                let mut ttbl = CompactHashBucketTable::new();
                let mut ttbl_res = FusedReservation::new("wave_s3_tie_tbl", &pool);
                ttbl.ingest_partition(&tchunks, &mut ttbl_res, 0, None)
                    .expect("ingest tie tbl");
                let tie_spec = DictTopKSpec {
                    limit: 2,
                    count_agg_idx: 0,
                    key_tie_break: Some((desc, false)),
                };
                let (tc_cands, tc_cands_res) = ttbl
                    .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                        part_chunks: &tchunks,
                        workers: &tregs,
                        spec: tie_spec,
                        global_floor: None,
                        cancel: None,
                        pool: &pool,
                        exec_ctx: Some(&mut exec_ctx),
                        render_metrics: None,
                    })
                    .expect("extract ties");
                let mut emit_res = FusedReservation::new("wave_s3_tie_emit", &pool);
                let batch = reduce_and_emit_compact_top_k_candidates(
                    tc_cands,
                    tc_cands_res,
                    CompactLateReduceCtx {
                        workers: &tregs,
                        opts: &CompactEmitOpts {
                            total_null_count: 0,
                            has_null_group: false,
                            aggs: &aggs,
                            top_k: tie_spec,
                            output_schema: &out_schema,
                            key_output_type: &DataType::Utf8,
                        },
                        exec_ctx: Some(&mut exec_ctx),
                        cancel: None,
                        pool: &pool,
                        render_metrics: None,
                    },
                    &mut emit_res,
                )
                .expect("emit ties");
                let col_k = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .expect("utf8");
                let got: Vec<String> = (0..batch.num_rows())
                    .map(|i| col_k.value(i).to_owned())
                    .collect();
                assert_eq!(
                    got, expected_keys,
                    "Case 5: lexical tie-break (desc={desc}) must preserve exact ordering under forced hash collision"
                );
                drop(emit_res);
                drop(ttbl);
                drop(ttbl_res);
                drop(tr);
                drop(tchunks);
                drop(tregs);
            }
            drop(coll_entry);

            // Case 6: Warm repeated spans sharing the same FrontCodedFingerprints dictionary ->
            //         0 counter-buffer growth after first span (`counter_allocs == 1`).
            {
                let mut dict_state = RetainedDictState::new();
                let mut scratch = CodeTileScratch::new_u32();
                let mut warm_collector = CompactFingerprintCollector::new(&aggs, 4);
                let mut warm_res = FusedReservation::new("wave_s3_warm", &pool);
                // Bind once via direct counter preparation + repeated spans.
                let codes_u32: Vec<u32> = (0..1_024_u32).map(|i| i % 64).collect();
                let dict_arr = DictArray::try_new(
                    PrimitiveArray::from_iter(codes_u32).into_array(),
                    fc_arr.clone(),
                )
                .expect("dict array")
                .into_array();
                let struct_arr = vortex::array::arrays::StructArray::try_new(
                    vortex::dtype::FieldNames::from(["key"]),
                    vec![dict_arr],
                    1_024,
                    Validity::NonNullable,
                )
                .expect("struct")
                .into_array();
                // Attach FrontCodedDictCache + hash_only_cols to a forked session so
                // consume_dict_scan_batch_compact resolves FrontCodedFingerprints natively.
                let warm_attempt = VortexAttemptContext::new();
                warm_attempt.bind(None, Some(Arc::clone(&pool)));
                warm_attempt.bind_hash_only_cols([20]);
                let mut map = HashMap::new();
                map.insert(
                    (
                        ObjectIdentity::from_path("wave_s3_fp_unit.vortex", None),
                        777_u32,
                    ),
                    (20_u32, 0_u32),
                );
                let warm_fc = Arc::new(FrontCodedDictCache::new(
                    Arc::clone(&file_cache),
                    warm_attempt,
                    Arc::new(RwLock::new(map)),
                ));
                let warm_session =
                    crate::oracle::vortex_scan::with_session_front_coded_cache_for_test(
                        oracle_vortex_session().fork(),
                        Arc::clone(&warm_fc),
                    );
                let mut warm_ctx = warm_session.create_execution_ctx();
                // Simulate Vortex DictLayout confirming this segment is front-coded.
                let _ = vortex::layout::layouts::dict::FrontCodedDictCache::decode_front_coded(
                    warm_fc.as_ref(),
                    fc_arr.clone(),
                    &mut warm_ctx,
                )
                .expect("front-coded hook records hash-only key");
                let key_field = Arc::new(Field::new("key", DataType::Utf8, false));

                for pass in 0..8_usize {
                    let alloc_scope = if pass >= 1 {
                        Some(super::super::test_support::WorkerAllocScope::enter().await)
                    } else {
                        None
                    };
                    let mut scan_ctx = super::super::dictionary::CompactDictScanBatchCtx {
                        source_scan_col: 0,
                        source_field: &key_field,
                        collector: &mut warm_collector,
                        scratch: &mut scratch,
                        dict_state: &mut dict_state,
                        ctx: &mut warm_ctx,
                        cancel: None,
                        work_diag: None,
                        reservation: &mut warm_res,
                    };
                    super::super::dictionary::consume_dict_scan_batch_compact(
                        vortex_datafusion::VortexScanBatch::Vortex(struct_arr.clone()),
                        &mut scan_ctx,
                    )
                    .expect("consume warm span");
                    if let Some(scope) = alloc_scope {
                        assert_eq!(
                            scope.observed_allocs(),
                            0,
                            "Case 6: warm repeated span pass={pass} must perform 0 hot-loop heap allocations"
                        );
                    }
                    if pass == 0 {
                        assert_eq!(dict_state.counter_allocs(), 1);
                    } else {
                        assert_eq!(
                            dict_state.counter_allocs(),
                            1,
                            "Case 6: warm repeated spans must have 0 counter-buffer growth"
                        );
                    }
                }
                let cap_before_flush = dict_state.cnt_capacity();
                dict_state
                    .flush_compact(&mut warm_collector, &scratch, None, &mut warm_res)
                    .expect("flush warm");
                assert_eq!(dict_state.cnt_capacity(), cap_before_flush);
                dict_state.unbind();
                drop(dict_state);
                drop(scratch);
                drop(warm_res);
                drop(warm_collector);
                warm_fc.clear_hash_only_front_coded_keys();
            }

            // Case 9: Admission refusal on tight memory pool -> governed ResourcesExhausted
            //         for BOTH fingerprint table build AND deferred `block_buf` growth, with
            //         0 uncharged retained buffers (`tight_pool.reserved() == 0`).
            {
                let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128));
                let tight_attempt = VortexAttemptContext::new();
                tight_attempt.bind(None, Some(Arc::clone(&tight_pool)));
                let tight_fc = FrontCodedDictCache::new(
                    Arc::clone(&file_cache),
                    tight_attempt,
                    Arc::new(RwLock::new(HashMap::new())),
                );
                let err = tight_fc
                    .decode_front_coded_fingerprints_sync(&fc_arr, &mut exec_ctx)
                    .expect_err("Case 9a: tight pool must refuse fingerprint table build");
                assert!(
                    err.to_string().contains("ResourcesExhausted")
                        || err.to_string().contains("Failed to allocate")
                        || err.to_string().contains("memory pool"),
                    "Case 9a: unexpected refusal error: {err}"
                );
                assert_eq!(
                    tight_pool.reserved(),
                    0,
                    "Case 9a: admission refusal must leave 0 uncharged retained bytes"
                );

                // Case 9b: Tight-pool refusal specifically on deferred `block_buf` growth during
                //          live late-survivor rendering in `reduce_and_emit_compact_top_k_candidates`.
                let long_str = "x".repeat(4_096);
                let long_varbin = VarBinArray::new(
                    PrimitiveArray::from_iter([0_u32, 4_096_u32]).into_array(),
                    ByteBuffer::from(long_str.as_bytes().to_vec()),
                    DType::Utf8(Nullability::NonNullable),
                    Validity::NonNullable,
                    &mut exec_ctx,
                )
                .into_array();
                let long_entry = Arc::new(CachedFrontCodedFingerprintsEntry::new_for_test(
                    DictFingerprintTable {
                        fingerprints: vec![fp128_bytes(long_str.as_bytes())].into_boxed_slice(),
                        validity: None,
                    },
                    long_varbin,
                ));
                let mut long_counter = SliceCodeCounter::default();
                long_counter.prepare_for_dict(1);
                long_counter
                    .consume_tile(PrimitiveTile {
                        values: &[0_u32, 0, 0],
                        validity: TileValidity::AllValid,
                    })
                    .expect("count long");
                let mut lc = CompactFingerprintCollector::new(&aggs, 1);
                let mut lr = FusedReservation::new("wave_s3_long_col", &pool);
                lc.consume_live_codes_with_reservation(
                    DictValuesSlice::FrontCodedFingerprints(long_entry),
                    &long_counter,
                    None,
                    Some((&mut lr, 0)),
                )
                .expect("ingest long");
                let (lreg, lparts, _, _) = lc.into_parts();
                let lregs = vec![lreg];
                let lchunks = vec![(0_u32, lparts.into_iter().next().expect("part 0"))];
                let mut ltbl = CompactHashBucketTable::new();
                let mut ltbl_res = FusedReservation::new("wave_s3_long_tbl", &pool);
                ltbl.ingest_partition(&lchunks, &mut ltbl_res, 0, None)
                    .expect("ingest long tbl");
                // Pool admits the tiny candidate extraction (< 1 KiB)
                // but refuses the 4 KiB deferred `block_buf` growth during rendering.
                let tight_block_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2_048));
                let long_spec = DictTopKSpec {
                    limit: 1,
                    count_agg_idx: 0,
                    key_tie_break: Some((false, false)),
                };
                let (l_cands, l_cands_res) = ltbl
                    .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                        part_chunks: &lchunks,
                        workers: &lregs,
                        spec: long_spec,
                        global_floor: None,
                        cancel: None,
                        pool: &tight_block_pool,
                        exec_ctx: Some(&mut exec_ctx),
                        render_metrics: None,
                    })
                    .expect("Case 9b: tiny candidate extraction must fit in 2 KiB pool");
                let mut l_out_res = FusedReservation::new("wave_s3_long_out", &tight_block_pool);
                let Err(block_err) = reduce_and_emit_compact_top_k_candidates(
                    l_cands,
                    l_cands_res,
                    CompactLateReduceCtx {
                        workers: &lregs,
                        opts: &CompactEmitOpts {
                            total_null_count: 0,
                            has_null_group: false,
                            aggs: &aggs,
                            top_k: long_spec,
                            output_schema: &out_schema,
                            key_output_type: &DataType::Utf8,
                        },
                        exec_ctx: Some(&mut exec_ctx),
                        cancel: None,
                        pool: &tight_block_pool,
                        render_metrics: None,
                    },
                    &mut l_out_res,
                ) else {
                    panic!("Case 9b: tight pool must refuse deferred block_buf growth");
                };
                drop(l_out_res);
                drop(ltbl);
                assert!(
                    matches!(block_err, DataFusionError::ResourcesExhausted(_)),
                    "Case 9b: expected ResourcesExhausted on block_buf refusal, got {block_err:?}"
                );
                assert_eq!(
                    tight_block_pool.reserved(),
                    0,
                    "Case 9b: deferred block_buf refusal must release all scratch reservations"
                );
                drop(ltbl_res);
                drop(lr);
                drop(lchunks);
                drop(lregs);
            }

            drop(fp_entry);
            assert_eq!(
                pool.reserved(),
                0,
                "Case 8: dropping all fingerprint borrowers must settle pool.reserved() == 0"
            );
        }
    }

    /// Verifies late global survivor rendering for compact count-descending
    /// Top-K over persisted compressed front-coded dictionaries across at
    /// least 64 owner radix partitions with a large tied low-count tail:
    /// - Exact parity for explicit `key ASC`/`DESC`, `NULLS FIRST`/`LAST`, and
    ///   `LIMIT 10 OFFSET 1000` (`K = 1010`)
    /// - Zero output-payload string rendering for candidates eliminated by
    ///   global count reduction
    /// - Output rendering `<= K` before `OFFSET` (and 10 final rows after
    ///   `OFFSET 1000`)
    /// - Tie-comparison decoding tracked separately on boundary ties only with
    ///   `<= 32` entries decoded per touched compressed restart block
    /// - Clean `pool.reserved() == 0` settlement on success, cancellation, and
    ///   tight-pool refusal
    #[tokio::test]
    async fn count_topk_renders_only_global_survivors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tenant = *crate::oracle::exec::tests::FIXTURE_TENANT;
        let field_key = Field::new("url", DataType::Utf8, true).with_metadata(HashMap::from([(
            crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
            "20".to_owned(),
        )]));
        let schema = Arc::new(Schema::new(vec![field_key]));

        // Construct deterministic key distribution:
        // - 8 strict top keys: counts 120, 118, ..., 106
        // - 12 K=10 boundary-tied keys: count 90 each
        // - 90 NULL rows (ties K=10 boundary; strict survivor for K=1010)
        // - 984 mid-tier keys: count 20 each (total >=20 groups = 8+12+1+984 = 1005)
        // - 20 K=1010 boundary-tied keys: count 15 each (need 5 of 20 at K=1010)
        // - 3_000 tied low-count tail keys: count 1 each (globally eliminated!)
        let mut all_rows: Vec<Option<String>> = Vec::with_capacity(28_000);
        let mut expected_counts: BTreeMap<Option<String>, i64> = BTreeMap::new();
        let mut push_key = |k: Option<String>, cnt: usize| {
            *expected_counts.entry(k.clone()).or_insert(0) +=
                i64::try_from(cnt).expect("cnt fits i64");
            for _ in 0..cnt {
                all_rows.push(k.clone());
            }
        };

        for i in 0..8_usize {
            let cnt = 120 - i * 2;
            push_key(
                Some(format!("https://cdn.wyrd.internal/org-01/top/entry-{i:03}")),
                cnt,
            );
        }
        for i in 0..12_usize {
            push_key(
                Some(format!(
                    "https://cdn.wyrd.internal/org-01/tie10/entry-{i:02}"
                )),
                90,
            );
        }
        push_key(None, 90);
        for i in 0..984_usize {
            push_key(
                Some(format!(
                    "https://cdn.wyrd.internal/org-01/mid/shard-{:02}/entry-{i:04}",
                    i / 32
                )),
                20,
            );
        }
        for i in 0..20_usize {
            push_key(
                Some(format!(
                    "https://cdn.wyrd.internal/org-01/tie1010/entry-{i:02}"
                )),
                15,
            );
        }
        for i in 0..3_000_usize {
            push_key(
                Some(format!(
                    "https://cdn.wyrd.internal/org-01/tail/shard-{:02}/entry-{i:04}",
                    i / 64
                )),
                1,
            );
        }

        // Split across 4 persisted compressed front-coded Vortex files so
        // parallel scan workers merge cross-file dictionaries into 64 radix
        // partitions.
        let num_files = 4_usize;
        let mut file_buckets: Vec<Vec<Option<String>>> =
            (0..num_files).map(|_| Vec::new()).collect();
        for (idx, row) in all_rows.into_iter().enumerate() {
            file_buckets[idx % num_files].push(row);
        }
        let mut file_groups: Vec<FileGroup> = Vec::with_capacity(num_files);
        for (f_idx, rows) in file_buckets.into_iter().enumerate() {
            let rb =
                RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(StringArray::from(rows))])
                    .expect("record batch");
            let rel_path = format!("late_topk_part_{f_idx}.vortex");
            let rel_owned = rel_path.clone();
            let file_bytes = tokio::task::spawn_blocking(move || {
                let mut writer = BifrostVortexWriter::try_new_with_options(
                    Vec::new(),
                    rb.schema_ref(),
                    &rel_owned,
                    crate::vortex::VortexWriterOptions {
                        two_layer_compact: true,
                        ..crate::vortex::VortexWriterOptions::default()
                    },
                )
                .expect("writer opens");
                writer.write(&rb).expect("write batch");
                writer.finish(tenant, None).expect("seal").2
            })
            .await
            .expect("join seal");
            std::fs::write(dir.path().join(&rel_path), &file_bytes).expect("write file");
            let file_size = u64::try_from(file_bytes.len()).expect("u64");
            file_groups.push(FileGroup::new(vec![PartitionedFile::new(
                rel_path, file_size,
            )]));
        }

        let expected_sorted = |key_desc: bool, nulls_first: bool| -> Vec<(Option<String>, i64)> {
            let mut rows: Vec<(Option<String>, i64)> = expected_counts
                .iter()
                .map(|(k, &c)| (k.clone(), c))
                .collect();
            rows.sort_by(|a, b| {
                b.1.cmp(&a.1).then_with(|| match (&a.0, &b.0) {
                    (None, None) => std::cmp::Ordering::Equal,
                    (None, Some(_)) => {
                        if nulls_first {
                            std::cmp::Ordering::Less
                        } else {
                            std::cmp::Ordering::Greater
                        }
                    }
                    (Some(_), None) => {
                        if nulls_first {
                            std::cmp::Ordering::Greater
                        } else {
                            std::cmp::Ordering::Less
                        }
                    }
                    (Some(ka), Some(kb)) => {
                        if key_desc {
                            kb.cmp(ka)
                        } else {
                            ka.cmp(kb)
                        }
                    }
                })
            });
            rows
        };

        let out_schema = Arc::new(Schema::new(vec![
            Field::new("url", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let url = ObjectStoreUrl::parse("memory://late_topk_test/").expect("url");
        let storage = BifrostStorage::for_test(dir.path(), true);
        let warehouse = Arc::new(BifrostIcebergStorage::new(
            Arc::clone(&storage),
            &format!("file://{}", dir.path().display()),
        ));

        let make_exec = |top_k: DictTopKSpec, hooks: DictExecTestHooks| -> Arc<dyn ExecutionPlan> {
            let file_src = crate::oracle::vortex_scan::vortex_source(
                &HotObjects::Warehouse(Arc::clone(&warehouse)),
                tenant,
                &schema,
            );
            let vortex_src = Arc::new(
                file_src
                    .downcast_ref::<VortexSource>()
                    .expect("VortexSource")
                    .clone(),
            );
            let fsc = FileScanConfigBuilder::new(url.clone(), file_src)
                .with_file_groups(file_groups.clone())
                .build();
            let spec = FusedDictGroupSpec {
                file_scan_config: fsc,
                vortex_source: vortex_src,
                source_scan_col: 0,
                source_field: Arc::clone(&schema.fields()[0]),
                key_expr: None,
                key_output_type: DataType::Utf8,
                aggs: vec![DictGroupAggKind::CountStar],
                output_mode: AggregateOutputMode::Single,
                output_schema: Arc::clone(&out_schema),
                has_filter: false,
            };
            Arc::new(
                FusedDictGroupExec::from_spec(spec)
                    .with_top_k(Some(top_k))
                    .with_test_hooks(hooks),
            )
        };

        let make_task_ctx = |pool: Arc<dyn MemoryPool>| -> Arc<TaskContext> {
            let local_store: Arc<dyn object_store::ObjectStore> =
                Arc::new(LocalFileSystem::new_with_prefix(dir.path()).expect("local fs"));
            let runtime = Arc::new(
                RuntimeEnvBuilder::new()
                    .with_memory_pool(pool)
                    .build()
                    .expect("runtime"),
            );
            runtime.register_object_store(url.as_ref(), local_store);
            let cfg = SessionConfig::new().with_target_partitions(16);
            Arc::new(
                TaskContext::default()
                    .with_session_config(cfg)
                    .with_runtime(runtime),
            )
        };

        let extract_rows = |batches: &[RecordBatch]| -> Vec<(Option<String>, i64)> {
            let mut out = Vec::new();
            for b in batches {
                let k_col = b
                    .column(0)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .expect("utf8 key col");
                let c_col = b
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("i64 count col");
                for row in 0..b.num_rows() {
                    let key = if k_col.is_null(row) {
                        None
                    } else {
                        Some(k_col.value(row).to_owned())
                    };
                    out.push((key, c_col.value(row)));
                }
            }
            out
        };

        // --- Case 1: K = 10, ORDER BY count DESC, key ASC NULLS LAST ---
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
            let hooks = DictExecTestHooks::default();
            let metrics = Arc::clone(&hooks.compact_render_metrics);
            let exec = make_exec(
                DictTopKSpec {
                    limit: 10,
                    count_agg_idx: 0,
                    key_tie_break: Some((false, false)),
                },
                hooks,
            );
            let batches = collect(exec, make_task_ctx(Arc::clone(&pool)))
                .await
                .expect("K=10 ASC NULLS LAST");
            let actual = extract_rows(&batches);
            let expected: Vec<_> = expected_sorted(false, false).into_iter().take(10).collect();
            assert_eq!(actual, expected, "K=10 ASC NULLS LAST exact parity");
            assert!(
                metrics.radix_partitions.load(Ordering::Relaxed) >= 64,
                "must run across >= 64 radix partitions"
            );
            assert!(
                metrics
                    .globally_eliminated_candidates
                    .load(Ordering::Relaxed)
                    > 0,
                "must globally eliminate lower-count candidates before rendering"
            );
            assert_eq!(
                metrics.eliminated_output_renderings.load(Ordering::Relaxed),
                0,
                "zero output-payload renderings for globally eliminated candidates"
            );
            assert!(
                metrics.output_payload_renderings.load(Ordering::Relaxed) <= 10,
                "output renderings must be <= K (10), got {}",
                metrics.output_payload_renderings.load(Ordering::Relaxed)
            );
            assert_eq!(
                metrics.tie_comparison_decodes.load(Ordering::Relaxed),
                12,
                "only the 12 K=10 boundary-tied keys may decode for tie comparison"
            );
            assert!(
                metrics
                    .max_compressed_restart_entries
                    .load(Ordering::Relaxed)
                    <= FRONT_CODE_BLOCK_SIZE,
                "each touched compressed restart block must decode <= 32 entries"
            );
            drop(batches);
            assert_eq!(pool.reserved(), 0, "K=10 ASC pool must settle to 0");
        }

        // --- Case 2: K = 10, ORDER BY count DESC, key DESC NULLS FIRST ---
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
            let hooks = DictExecTestHooks::default();
            let metrics = Arc::clone(&hooks.compact_render_metrics);
            let exec = make_exec(
                DictTopKSpec {
                    limit: 10,
                    count_agg_idx: 0,
                    key_tie_break: Some((true, true)),
                },
                hooks,
            );
            let batches = collect(exec, make_task_ctx(Arc::clone(&pool)))
                .await
                .expect("K=10 DESC NULLS FIRST");
            let actual = extract_rows(&batches);
            let expected: Vec<_> = expected_sorted(true, true).into_iter().take(10).collect();
            assert_eq!(actual, expected, "K=10 DESC NULLS FIRST exact parity");
            assert_eq!(
                metrics.eliminated_output_renderings.load(Ordering::Relaxed),
                0
            );
            assert_eq!(
                metrics.output_payload_renderings.load(Ordering::Relaxed),
                9,
                "9 non-null survivors + 1 NULL row = 10 rows"
            );
            assert_eq!(metrics.tie_comparison_decodes.load(Ordering::Relaxed), 12);
            assert!(
                metrics
                    .max_compressed_restart_entries
                    .load(Ordering::Relaxed)
                    <= FRONT_CODE_BLOCK_SIZE
            );
            drop(batches);
            assert_eq!(pool.reserved(), 0, "K=10 DESC NULLS FIRST pool must settle");
        }

        // --- Case 3: K = 1010 (LIMIT 10 OFFSET 1000), ORDER BY count DESC, key ASC NULLS LAST ---
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
            let hooks = DictExecTestHooks::default();
            let metrics = Arc::clone(&hooks.compact_render_metrics);
            let inner = make_exec(
                DictTopKSpec {
                    limit: 1010,
                    count_agg_idx: 0,
                    key_tie_break: Some((false, false)),
                },
                hooks,
            );
            let limited: Arc<dyn ExecutionPlan> =
                Arc::new(GlobalLimitExec::new(inner, 1000, Some(10)));
            let batches = collect(limited, make_task_ctx(Arc::clone(&pool)))
                .await
                .expect("K=1010 LIMIT 10 OFFSET 1000");
            let actual = extract_rows(&batches);
            let expected: Vec<_> = expected_sorted(false, false)
                .into_iter()
                .skip(1000)
                .take(10)
                .collect();
            assert_eq!(actual.len(), 10, "OFFSET 1000 LIMIT 10 must emit 10 rows");
            assert_eq!(actual, expected, "K=1010 OFFSET 1000 exact parity");
            assert!(metrics.radix_partitions.load(Ordering::Relaxed) >= 64);
            assert!(
                metrics
                    .globally_eliminated_candidates
                    .load(Ordering::Relaxed)
                    >= 3_000,
                "all 3_000 low-count tail keys must be eliminated by global count reduction"
            );
            assert_eq!(
                metrics.eliminated_output_renderings.load(Ordering::Relaxed),
                0
            );
            assert!(
                metrics.output_payload_renderings.load(Ordering::Relaxed) <= 1010,
                "output renderings before OFFSET must be <= K (1010), got {}",
                metrics.output_payload_renderings.load(Ordering::Relaxed)
            );
            assert_eq!(
                metrics.tie_comparison_decodes.load(Ordering::Relaxed),
                20,
                "only the 20 K=1010 boundary-tied keys may decode for tie comparison"
            );
            assert!(
                metrics
                    .max_compressed_restart_entries
                    .load(Ordering::Relaxed)
                    <= FRONT_CODE_BLOCK_SIZE
            );
            drop(batches);
            assert_eq!(pool.reserved(), 0, "K=1010 pool must settle to 0");
        }

        // --- Case 3b: K = 1010 (LIMIT 10 OFFSET 1000), ORDER BY count DESC, key DESC NULLS FIRST ---
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
            let hooks = DictExecTestHooks::default();
            let metrics = Arc::clone(&hooks.compact_render_metrics);
            let inner = make_exec(
                DictTopKSpec {
                    limit: 1010,
                    count_agg_idx: 0,
                    key_tie_break: Some((true, true)),
                },
                hooks,
            );
            let limited: Arc<dyn ExecutionPlan> =
                Arc::new(GlobalLimitExec::new(inner, 1000, Some(10)));
            let batches = collect(limited, make_task_ctx(Arc::clone(&pool)))
                .await
                .expect("K=1010 DESC NULLS FIRST LIMIT 10 OFFSET 1000");
            let actual = extract_rows(&batches);
            let expected: Vec<_> = expected_sorted(true, true)
                .into_iter()
                .skip(1000)
                .take(10)
                .collect();
            assert_eq!(actual.len(), 10, "OFFSET 1000 LIMIT 10 must emit 10 rows");
            assert_eq!(
                actual, expected,
                "K=1010 DESC NULLS FIRST OFFSET 1000 exact parity"
            );
            assert!(metrics.radix_partitions.load(Ordering::Relaxed) >= 64);
            assert!(
                metrics
                    .globally_eliminated_candidates
                    .load(Ordering::Relaxed)
                    >= 3_000
            );
            assert_eq!(
                metrics.eliminated_output_renderings.load(Ordering::Relaxed),
                0
            );
            assert!(
                metrics.output_payload_renderings.load(Ordering::Relaxed) <= 1010,
                "output renderings before OFFSET must be <= K (1010)"
            );
            assert_eq!(metrics.tie_comparison_decodes.load(Ordering::Relaxed), 20);
            assert!(
                metrics
                    .max_compressed_restart_entries
                    .load(Ordering::Relaxed)
                    <= FRONT_CODE_BLOCK_SIZE
            );
            drop(batches);
            assert_eq!(
                pool.reserved(),
                0,
                "K=1010 DESC NULLS FIRST pool must settle to 0"
            );
        }

        // --- Case 4: K = 8 (clean cut, zero boundary ties) ---
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
            let hooks = DictExecTestHooks::default();
            let metrics = Arc::clone(&hooks.compact_render_metrics);
            let exec = make_exec(
                DictTopKSpec {
                    limit: 8,
                    count_agg_idx: 0,
                    key_tie_break: Some((false, false)),
                },
                hooks,
            );
            let batches = collect(exec, make_task_ctx(Arc::clone(&pool)))
                .await
                .expect("K=8 no ties");
            let actual = extract_rows(&batches);
            let expected: Vec<_> = expected_sorted(false, false).into_iter().take(8).collect();
            assert_eq!(actual, expected, "K=8 exact parity");
            assert_eq!(metrics.tie_comparison_decodes.load(Ordering::Relaxed), 0);
            assert_eq!(metrics.output_payload_renderings.load(Ordering::Relaxed), 8);
            assert_eq!(
                metrics.eliminated_output_renderings.load(Ordering::Relaxed),
                0
            );
            drop(batches);
            assert_eq!(pool.reserved(), 0, "K=8 pool must settle to 0");
        }

        // --- Case 5: Mid-flight execution cancellation settles all reservations to 0 ---
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
            let cancel = CancellationToken::new();
            // 4 files => 4 scan workers + 1 test driver = 5 barrier participants.
            // Cancelling right after workers reach the barrier exercises real
            // in-flight cancellation while sibling workers hold admitted memory.
            let barrier = Arc::new(Barrier::new(5));
            let hooks = DictExecTestHooks {
                worker_barrier: Some(Arc::clone(&barrier)),
                cancel_override: Some(cancel.clone()),
                ..DictExecTestHooks::default()
            };
            let exec = make_exec(
                DictTopKSpec {
                    limit: 10,
                    count_agg_idx: 0,
                    key_tie_break: Some((false, false)),
                },
                hooks,
            );
            let cancel_driver = cancel.clone();
            let driver = tokio::spawn(async move {
                barrier.wait().await;
                cancel_driver.cancel();
            });
            let err = collect(exec, make_task_ctx(Arc::clone(&pool)))
                .await
                .expect_err("mid-flight cancelled query must fail");
            driver.await.expect("cancel driver");
            assert!(
                err.to_string().contains("cancelled"),
                "expected cancellation error, got {err}"
            );
            assert_eq!(
                pool.reserved(),
                0,
                "mid-flight cancellation must settle pool to 0"
            );
        }

        // --- Case 6: Stage-specific refusal inside `reduce_and_emit_compact_top_k_candidates`
        //             and end-to-end tight-pool refusal both settle `pool.reserved() == 0` ---
        {
            // 6a: Direct stage-specific refusal inside `reduce_and_emit_compact_top_k_candidates`
            // (admits `all_candidates` and tie-heap header, refuses 2 KiB key payload allocation).
            let mut raw_bytes = Vec::new();
            let mut offsets = vec![0_u32];
            for i in 0..64_usize {
                let s = format!(
                    "https://cdn.wyrd.internal/long-key-{i:04}-{}",
                    "x".repeat(2_048)
                );
                raw_bytes.extend_from_slice(s.as_bytes());
                offsets.push(u32::try_from(raw_bytes.len()).expect("u32 offset"));
            }
            let flat = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
                flat: FlatDict {
                    offsets: vortex::buffer::Buffer::<u32>::from(offsets),
                    bytes: raw_bytes,
                    is_sorted: true,
                    empty_code: None,
                    is_binary: false,
                },
                reservation: None,
            }));
            let mut dict_reg = DictRegistry::default();
            let slot = dict_reg.register(DictValuesSlice::Flat(flat));
            let workers = vec![CompactWorkerRegistry::from_registry_for_test(dict_reg)];

            let mut cands: Vec<CompactTopKCandidate> = (0..64_u32)
                .map(|code| CompactTopKCandidate {
                    count: 50,
                    worker_idx: 0,
                    dict_slot: slot,
                    code,
                })
                .collect();
            let cand_bytes = compact_candidates_allocated_bytes(&cands);
            // Budget admits `cands` + small heap header (~2.5 KiB) but refuses
            // 16 x 2 KiB = 32 KiB of rendered survivor payloads.
            let stage_pool: Arc<dyn MemoryPool> =
                Arc::new(GreedyMemoryPool::new(cand_bytes.saturating_add(4_096)));
            let mut cands_res = FusedReservation::new("stage_refusal_cands", &stage_pool);
            cands_res
                .sync_exact(cand_bytes)
                .expect("stage pool admits candidate vec");
            let mut output_res = FusedReservation::new("stage_refusal_out", &stage_pool);
            let emit_opts = CompactEmitOpts {
                total_null_count: 0,
                has_null_group: false,
                aggs: &[DictGroupAggKind::CountStar],
                top_k: DictTopKSpec {
                    limit: 16,
                    count_agg_idx: 0,
                    key_tie_break: Some((false, false)),
                },
                output_schema: &out_schema,
                key_output_type: &DataType::Utf8,
            };
            let stage_err = reduce_and_emit_compact_top_k_candidates(
                std::mem::take(&mut cands),
                cands_res,
                CompactLateReduceCtx {
                    workers: &workers,
                    opts: &emit_opts,
                    exec_ctx: None,
                    cancel: None,
                    pool: &stage_pool,
                    render_metrics: None,
                },
                &mut output_res,
            )
            .expect_err("stage-specific tight pool must refuse survivor payload rendering");
            assert!(
                matches!(stage_err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted inside reduce_and_emit_compact_top_k_candidates, got {stage_err:?}"
            );
            drop(output_res);
            assert_eq!(
                stage_pool.reserved(),
                0,
                "stage-specific refusal must settle pool to 0"
            );

            // 6b: End-to-end tight-pool refusal.
            let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4_096));
            let hooks = DictExecTestHooks::default();
            let exec = make_exec(
                DictTopKSpec {
                    limit: 1010,
                    count_agg_idx: 0,
                    key_tie_break: Some((false, false)),
                },
                hooks,
            );
            let err = collect(exec, make_task_ctx(Arc::clone(&tight_pool)))
                .await
                .expect_err("tight pool must refuse allocation");
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted, got {err:?}"
            );
            assert_eq!(
                tight_pool.reserved(),
                0,
                "memory refusal must settle pool to 0"
            );
        }
    }
}
