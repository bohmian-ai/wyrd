//! [`FusedDictGroupExec`]: single-column string / dictionary-derived grouped
//! aggregate operator over prepared Vortex code tiles.
//!
//! Each execution owns fresh [`DictGroupAccumulator`] state, reusable
//! `<= 1,024`-code [`CodeTileScratch`], and a query-owned [`FusedReservation`].
//! When [`super::work_diagnostics_enabled`] is `false`, zero work-diagnostic
//! counter state is allocated or registered on the operator's `MetricsSet`.

use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

use arrow::datatypes::{DataType, FieldRef, SchemaRef};
use arrow::record_batch::RecordBatch;
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::TaskContext;
use datafusion::physical_expr::{EquivalenceProperties, PhysicalExpr};
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::metrics::{
    BaselineMetrics, ExecutionPlanMetricsSet, MetricBuilder, MetricsSet,
};
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
    SendableRecordBatchStream,
};
use futures_util::StreamExt as _;
use futures_util::stream;
use object_store::ObjectStore;
use tokio_util::sync::CancellationToken;
use vortex::array::VortexSessionExecute as _;
use vortex::encodings::fastlanes::PrimitiveTileScratch;
use vortex_datafusion::VortexSource;

use super::dictionary::countwalk::{DictGroupAccumulator, DictGroupAggKind};
use super::dictionary::front_light::CodeTileScratch;
use super::dictionary::{DictScanBatchCtx, DictWorkDiagnosticCounts, consume_dict_scan_batch};
use super::memory::FusedReservation;
use super::scan::MIN_SCRATCH_RESERVATION_BYTES;
use super::spec::AggregateOutputMode;
use super::{
    CODE_DOMAIN_ROWS_METRIC, DEFERRED_MATERIALIZATIONS_METRIC, FULL_STRING_FALLBACK_ROWS_METRIC,
    work_diagnostics_enabled,
};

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
/// Drives Pass-1 prepared `<= 1,024`-code front-light counting, Pass-2
/// live-code countwalk transforms (`LOWER`, `UPPER`, `CAST`, etc.), deferred
/// `MIN`/`MAX` over sorted [`crate::storage::file_cache::FlatDict`]s, and
/// cross-file value-identity merging (`64-bit hash + exact byte equality`).
pub(crate) struct FusedDictGroupExec {
    /// Immutable physical specification for this grouped aggregate.
    spec: Arc<FusedDictGroupSpec>,
    /// DataFusion physical plan properties.
    properties: Arc<PlanProperties>,
    /// Per-execution metrics registry.
    metrics: ExecutionPlanMetricsSet,
    /// Optional unexecuted original child subtree retained ONLY when fused on a
    /// distributed Oracle worker so `datafusion-distributed` pre-order stage
    /// metric folding matches the serialized stage plan node count.
    metric_topology_child: Option<Arc<dyn ExecutionPlan>>,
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
            properties,
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: None,
        }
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
        Arc::new(Self {
            spec: Arc::new(spec),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: self.metric_topology_child.clone(),
        })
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
        )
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
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child,
        }))
    }

    fn reset_state(self: Arc<Self>) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self {
            spec: Arc::clone(&self.spec),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: self.metric_topology_child.clone(),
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
        let schema = Arc::clone(&spec.output_schema);
        let baseline = BaselineMetrics::new(&self.metrics, partition);
        let partition_filter =
            (spec.output_mode == AggregateOutputMode::Partial).then_some(partition);

        // Allocate REQ-011 work-diagnostic counters ONLY when explicitly opted
        // in via `WYRD_ORACLE_WORK_DIAGNOSTICS=1` (or scoped test capture).
        let work_diag = work_diagnostics_enabled().then(|| DictWorkDiagnosticCounts {
            code_domain_rows: MetricBuilder::new(&self.metrics)
                .counter(CODE_DOMAIN_ROWS_METRIC, partition),
            deferred_materializations: MetricBuilder::new(&self.metrics)
                .counter(DEFERRED_MATERIALIZATIONS_METRIC, partition),
            full_string_fallback_rows: MetricBuilder::new(&self.metrics)
                .counter(FULL_STRING_FALLBACK_ROWS_METRIC, partition),
        });

        let fut = async move {
            let _timer = baseline.elapsed_compute().timer();
            let batch = execute_dict_group_scan(spec, context, partition_filter, work_diag).await?;
            baseline.record_output(batch.num_rows());
            Ok(batch)
        };

        Ok(Box::pin(RecordBatchStreamAdapter::new(
            schema,
            stream::once(fut),
        )))
    }
}

/// Scans one `(group_idx, file)` pair into a fresh [`DictGroupAccumulator`],
/// holding a query-owned [`FusedReservation`] across the entire async read,
/// decode, and accumulator handoff lifecycle.
async fn scan_one_file(
    spec: Arc<FusedDictGroupSpec>,
    object_store: Arc<dyn ObjectStore>,
    group_idx: usize,
    file: PartitionedFile,
    cancel: Option<CancellationToken>,
    work_diag: Option<DictWorkDiagnosticCounts>,
    pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<(DictGroupAccumulator, FusedReservation)> {
    let mut acc = DictGroupAccumulator::new(&spec.aggs);
    let mut reservation =
        FusedReservation::new(format!("FusedDictGroupExec[file:{group_idx}]"), &pool);
    let required_scratch =
        size_of::<PrimitiveTileScratch<u32>>().max(MIN_SCRATCH_RESERVATION_BYTES);
    reservation.sync_exact(required_scratch.saturating_add(acc.allocated_bytes()))?;
    let mut scratch = CodeTileScratch::new_u32();

    if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let open_fut = spec.vortex_source.open_scan_batches(
        object_store,
        &spec.file_scan_config,
        group_idx,
        file,
    )?;

    let mut batch_stream = match &cancel {
        Some(token) => tokio::select! {
            biased;
            () = token.cancelled() => {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            res = open_fut => res?,
        },
        None => open_fut.await?,
    };

    let vx_session = spec.vortex_source.vortex_session().clone();
    let mut ctx = vx_session.create_execution_ctx();

    loop {
        let next_item = match &cancel {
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
        let mut scan_ctx = DictScanBatchCtx {
            source_scan_col: spec.source_scan_col,
            source_field: &spec.source_field,
            key_expr: spec.key_expr.as_ref(),
            acc: &mut acc,
            scratch: &mut scratch,
            ctx: &mut ctx,
            cancel: cancel.as_ref(),
            work_diag: work_diag.as_ref(),
            reservation: &mut reservation,
        };
        consume_dict_scan_batch(batch, &mut scan_ctx)?;
        reservation.sync_exact(
            scratch
                .reserved_bytes()
                .saturating_add(acc.allocated_bytes()),
        )?;
    }

    drop(scratch);
    reservation.sync_exact(acc.allocated_bytes())?;
    Ok((acc, reservation))
}

/// Runs the dictionary-domain grouped scan across all files (or only
/// `partition_filter`'s file group in `Partial` mode) and emits the result
/// [`RecordBatch`].
async fn execute_dict_group_scan(
    spec: Arc<FusedDictGroupSpec>,
    context: Arc<TaskContext>,
    partition_filter: Option<usize>,
    work_diag: Option<DictWorkDiagnosticCounts>,
) -> DataFusionResult<RecordBatch> {
    let pool = Arc::clone(context.memory_pool());
    let attempt_cancel = crate::oracle::bindings::bindings_for_task(&context)
        .ok()
        .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()));

    crate::oracle::vortex_scan::bind_source_attempt_context(
        &spec.vortex_source,
        attempt_cancel.clone(),
        Some(Arc::clone(&pool)),
    );

    let files: Vec<(usize, PartitionedFile)> = spec
        .file_scan_config
        .file_groups
        .iter()
        .enumerate()
        .filter(|(group_idx, _)| partition_filter.is_none_or(|p| p == *group_idx))
        .flat_map(|(group_idx, group)| {
            group
                .files()
                .iter()
                .cloned()
                .map(move |file| (group_idx, file))
        })
        .collect();

    if files.is_empty() {
        return Ok(RecordBatch::new_empty(Arc::clone(&spec.output_schema)));
    }

    let object_store = context
        .runtime_env()
        .object_store(&spec.file_scan_config.object_store_url)?;

    if files.len() == 1 {
        let (group_idx, file) = files
            .into_iter()
            .next()
            .expect("single-file branch has one element");
        let (acc, _acc_reservation) = scan_one_file(
            Arc::clone(&spec),
            object_store,
            group_idx,
            file,
            attempt_cancel,
            work_diag.clone(),
            pool,
        )
        .await?;
        return acc.emit_batch(
            &spec.output_schema,
            &spec.key_output_type,
            spec.output_mode,
            work_diag.as_ref(),
        );
    }

    let concurrency = context
        .session_config()
        .target_partitions()
        .max(1)
        .min(files.len());
    let mut final_acc = DictGroupAccumulator::new(&spec.aggs);
    let mut final_reservation = FusedReservation::new("FusedDictGroupExec[final]", &pool);
    final_reservation.sync_exact(final_acc.allocated_bytes())?;

    let mut tasks = stream::iter(files.into_iter().map(|(group_idx, file)| {
        scan_one_file(
            Arc::clone(&spec),
            Arc::clone(&object_store),
            group_idx,
            file,
            attempt_cancel.clone(),
            work_diag.clone(),
            Arc::clone(&pool),
        )
    }))
    .buffer_unordered(concurrency);

    while let Some(res) = tasks.next().await {
        let (partial, partial_reservation) = res?;
        let merge_budget = final_acc
            .allocated_bytes()
            .saturating_add(partial.allocated_bytes());
        final_reservation.sync_exact(merge_budget)?;
        final_acc.merge_from(partial)?;
        drop(partial_reservation);
        final_reservation.sync_exact(final_acc.allocated_bytes())?;
    }

    final_acc.emit_batch(
        &spec.output_schema,
        &spec.key_output_type,
        spec.output_mode,
        work_diag.as_ref(),
    )
}
