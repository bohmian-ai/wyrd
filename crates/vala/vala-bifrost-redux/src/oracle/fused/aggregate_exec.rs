//! [`FusedScalarAggregateExec`]: zero-group-key scalar aggregate operator over
//! prepared Vortex tiles.
//!
//! Each execution owns fresh accumulator state, reusable `<=1,024`-value tile
//! scratch, and a query-owned [`super::memory::FusedReservation`]. When
//! [`super::work_diagnostics_enabled`] is `false`, zero work-diagnostic counter
//! state is allocated or registered on the operator's `MetricsSet`.

use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

use datafusion::common::tree_node::TreeNodeRecursion;

use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::TaskContext;
use datafusion::physical_expr::EquivalenceProperties;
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
use vortex_datafusion::VortexSource;

use super::aggregate::ScalarAggAccumulator;
use super::aggregate::output::emit_scalar_batch;
use super::memory::FusedReservation;
use super::scan::{ScalarScanBatchCtx, TypedTileScratch, WorkDiagnosticCounts, consume_scan_batch};
use super::spec::{AggregateOutputMode, FusedScalarSpec};
use super::{
    GENERIC_DECODE_SPANS_METRIC, PREPARED_TILES_CONSUMED_METRIC, work_diagnostics_enabled,
};

/// Fused scalar (zero-group-key) physical aggregate operator over
/// [`VortexSource`] using [`vortex::encodings::fastlanes::PreparedPrimitive`]
/// tiles.
///
/// Supports `Single`, `Partial` (distributed follower / remote Oracle worker),
/// and `Final` output modes with fresh per-execution state, cancellation checks
/// across async reads and granules, and governed memory settlement on drop.
pub(crate) struct FusedScalarAggregateExec {
    /// Immutable physical specification for this scalar aggregate.
    spec: Arc<FusedScalarSpec>,
    /// DataFusion physical plan properties (single output partition, final emission).
    properties: Arc<PlanProperties>,
    /// Per-execution metrics registry.
    metrics: ExecutionPlanMetricsSet,
    /// Optional unexecuted original child subtree retained ONLY when fused on a
    /// distributed Oracle worker so `datafusion-distributed`'s pre-order
    /// `MetricsCollector` and leader `rewrite_distributed_plan_with_metrics`
    /// observe the exact node count of the serialized stage plan.
    metric_topology_child: Option<Arc<dyn ExecutionPlan>>,
}

impl FusedScalarAggregateExec {
    /// Constructs a new [`FusedScalarAggregateExec`] from `spec`.
    #[must_use]
    pub(crate) fn from_spec(spec: FusedScalarSpec) -> Self {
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

impl Debug for FusedScalarAggregateExec {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("FusedScalarAggregateExec")
            .field("mode", &self.spec.output_mode)
            .field("aggs", &self.spec.aggs.len())
            .field("needed_cols", &self.spec.needed_scan_cols.len())
            .field("has_filter", &self.spec.has_filter)
            .finish_non_exhaustive()
    }
}

impl DisplayAs for FusedScalarAggregateExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "FusedScalarAggregateExec: mode={:?}, aggs={}, cols={}, filter={}",
            self.spec.output_mode,
            self.spec.aggs.len(),
            self.spec.needed_scan_cols.len(),
            self.spec.has_filter,
        )
    }
}

impl ExecutionPlan for FusedScalarAggregateExec {
    fn name(&self) -> &'static str {
        "FusedScalarAggregateExec"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn apply_expressions(
        &self,
        _f: &mut dyn FnMut(
            &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
        ) -> DataFusionResult<TreeNodeRecursion>,
    ) -> DataFusionResult<TreeNodeRecursion> {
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
                    "FusedScalarAggregateExec expected {expected} children, got {actual}"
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
                "FusedScalarAggregateExec partition {partition} out of bounds for {partition_count} partitions"
            )));
        }

        let spec = Arc::clone(&self.spec);
        let schema = Arc::clone(&spec.output_schema);
        let baseline = BaselineMetrics::new(&self.metrics, partition);
        let partition_filter =
            (spec.output_mode == AggregateOutputMode::Partial).then_some(partition);

        // Allocate work-diagnostic counters ONLY when explicitly opted in via
        // `WYRD_ORACLE_WORK_DIAGNOSTICS=1` (or scoped test capture).
        let work_diag = work_diagnostics_enabled().then(|| WorkDiagnosticCounts {
            prepared_tiles_consumed: MetricBuilder::new(&self.metrics)
                .counter(PREPARED_TILES_CONSUMED_METRIC, partition),
            generic_decode_spans: MetricBuilder::new(&self.metrics)
                .counter(GENERIC_DECODE_SPANS_METRIC, partition),
        });

        let fut = async move {
            let _timer = baseline.elapsed_compute().timer();
            let batch = execute_scalar_scan(spec, context, partition_filter, work_diag).await?;
            baseline.record_output(batch.num_rows());
            Ok(batch)
        };

        Ok(Box::pin(RecordBatchStreamAdapter::new(
            schema,
            stream::once(fut),
        )))
    }
}

/// Scans one `(group_idx, file)` pair into a fresh [`ScalarAggAccumulator`],
/// holding a query-owned [`FusedReservation`] across the entire async read,
/// decode, and accumulator handoff lifecycle.
async fn scan_one_file(
    spec: Arc<FusedScalarSpec>,
    object_store: Arc<dyn ObjectStore>,
    group_idx: usize,
    file: PartitionedFile,
    cancel: Option<CancellationToken>,
    work_diag: Option<WorkDiagnosticCounts>,
    pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<(ScalarAggAccumulator, FusedReservation)> {
    let mut acc = ScalarAggAccumulator::new(&spec.aggs);
    let mut reservation =
        FusedReservation::new(format!("FusedScalarAggregateExec[file:{group_idx}]"), &pool);
    let required_scratch = TypedTileScratch::required_bytes_for_aggs(&spec.aggs);
    reservation.sync_exact(required_scratch.saturating_add(acc.allocated_bytes()))?;
    let mut scratch = TypedTileScratch::for_aggs(&spec.aggs);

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
        let mut scan_ctx = ScalarScanBatchCtx {
            acc: &mut acc,
            scratch: &mut scratch,
            reservation: &mut reservation,
            ctx: &mut ctx,
            cancel: cancel.as_ref(),
            work_diag: work_diag.as_ref(),
        };
        consume_scan_batch(batch, &spec, &mut scan_ctx)?;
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

/// Runs the scalar scan across all files (or only `partition_filter`'s file group
/// in `Partial` mode) and emits the single-row result [`arrow::record_batch::RecordBatch`].
async fn execute_scalar_scan(
    spec: Arc<FusedScalarSpec>,
    context: Arc<TaskContext>,
    partition_filter: Option<usize>,
    work_diag: Option<WorkDiagnosticCounts>,
) -> DataFusionResult<arrow::record_batch::RecordBatch> {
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
        let empty_acc = ScalarAggAccumulator::new(&spec.aggs);
        let mut empty_reservation = FusedReservation::new("FusedScalarAggregateExec[empty]", &pool);
        empty_reservation.sync_exact(empty_acc.allocated_bytes())?;
        return emit_scalar_batch(
            &spec.output_schema,
            &spec.aggs,
            spec.output_mode,
            empty_acc.states(),
        );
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
            work_diag,
            pool,
        )
        .await?;
        return emit_scalar_batch(
            &spec.output_schema,
            &spec.aggs,
            spec.output_mode,
            acc.states(),
        );
    }

    let concurrency = context
        .session_config()
        .target_partitions()
        .max(1)
        .min(files.len());
    let mut final_acc = ScalarAggAccumulator::new(&spec.aggs);
    let mut final_reservation = FusedReservation::new("FusedScalarAggregateExec[final]", &pool);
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
        final_acc.merge_from(&partial);
        drop(partial);
        drop(partial_reservation);
        final_reservation.sync_exact(final_acc.allocated_bytes())?;
    }

    emit_scalar_batch(
        &spec.output_schema,
        &spec.aggs,
        spec.output_mode,
        final_acc.states(),
    )
}
