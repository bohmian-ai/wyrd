//! [`FusedDistinctRidersExec`]: fused physical aggregate operator for exact
//! `COUNT(DISTINCT)` combined with ordinary aggregate riders (`SUM`,
//! `COUNT(*)`, `COUNT(col)`, `AVG`, `MIN`, `MAX`) over [`VortexSource`].
//!
//! Each execution owns fresh [`FusedDistinctAggregator`] state governed by the
//! query's [`datafusion::execution::memory_pool::MemoryPool`]. When
//! [`super::work_diagnostics_enabled`] is `false`, zero work-diagnostic counter
//! state is allocated or registered on the operator's `MetricsSet`.

use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

use arrow::array::{Array as _, ArrayRef, RecordBatch, StructArray, new_null_array};
use arrow::datatypes::{DataType, SchemaRef};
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
use tokio_util::sync::CancellationToken;
use vortex::array::VortexSessionExecute as _;
use vortex::arrow::ExecuteArrowExt as _;
use vortex_datafusion::{VortexScanBatch, VortexSource};

use super::distinct::{
    FUSED_DISTINCT_RIDER_ROWS_METRIC, FusedDistinctAggregator, FusedDistinctSpec,
};
use super::spec::AggregateOutputMode;
use super::work_diagnostics_enabled;

/// Immutable physical specification of one [`FusedDistinctRidersExec`].
#[derive(Clone)]
pub(crate) struct FusedDistinctRidersSpec {
    /// Underlying DataFusion file scan configuration.
    pub(crate) file_scan_config: FileScanConfig,
    /// Underlying Vortex file source carrying session, caches, and predicate.
    pub(crate) vortex_source: Arc<VortexSource>,
    /// Raw Arrow schema emitted by [`Self::vortex_source`].
    pub(crate) raw_schema: SchemaRef,
    /// Fused distinct + ordinary rider column specification indexed into [`Self::raw_schema`].
    pub(crate) distinct_spec: FusedDistinctSpec,
    /// Maps each column position in [`Self::output_schema`] to the column index
    /// in the batch emitted by [`FusedDistinctAggregator`].
    pub(crate) output_col_remap: Vec<usize>,
    /// Exact Arrow output schema emitted by this operator.
    pub(crate) output_schema: SchemaRef,
    /// Whether [`Self::vortex_source`] carries a pushed-down filter predicate.
    pub(crate) has_filter: bool,
}

/// Fused exact `COUNT(DISTINCT)` + ordinary aggregate rider physical operator
/// over [`VortexSource`].
///
/// Supports `Single`, `Partial` (distributed follower / remote Oracle worker),
/// and `Final` output modes with fresh per-execution state, cancellation checks
/// across async reads and batches, and governed memory settlement on drop.
pub(crate) struct FusedDistinctRidersExec {
    /// Immutable physical specification for this distinct+rider aggregate.
    spec: Arc<FusedDistinctRidersSpec>,
    /// DataFusion physical plan properties.
    properties: Arc<PlanProperties>,
    /// Per-execution metrics registry.
    metrics: ExecutionPlanMetricsSet,
    /// Optional unexecuted original child subtree retained ONLY when fused on a
    /// distributed Oracle worker so `datafusion-distributed` pre-order stage
    /// metric folding matches the serialized stage plan node count.
    metric_topology_child: Option<Arc<dyn ExecutionPlan>>,
}

impl FusedDistinctRidersExec {
    /// Constructs a new [`FusedDistinctRidersExec`] from `spec`.
    #[must_use]
    pub(crate) fn from_spec(spec: FusedDistinctRidersSpec) -> Self {
        let partition_count = match spec.distinct_spec.output_mode {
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

    /// Returns `true` when this operator computes a global zero-group-key
    /// aggregate (emitting at most one single-row batch).
    #[inline]
    #[must_use]
    pub(crate) fn is_scalar_aggregate(&self) -> bool {
        self.spec.distinct_spec.group_col.is_none()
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

impl Debug for FusedDistinctRidersExec {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("FusedDistinctRidersExec")
            .field("mode", &self.spec.distinct_spec.output_mode)
            .field("grouped", &self.spec.distinct_spec.group_col.is_some())
            .field("distincts", &self.spec.distinct_spec.distincts.len())
            .field("riders", &self.spec.distinct_spec.riders.len())
            .field("has_filter", &self.spec.has_filter)
            .finish_non_exhaustive()
    }
}

impl DisplayAs for FusedDistinctRidersExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "FusedDistinctRidersExec: mode={:?}, grouped={}, distincts={}, riders={}, filter={}",
            self.spec.distinct_spec.output_mode,
            self.spec.distinct_spec.group_col.is_some(),
            self.spec.distinct_spec.distincts.len(),
            self.spec.distinct_spec.riders.len(),
            self.spec.has_filter,
        )
    }
}

impl ExecutionPlan for FusedDistinctRidersExec {
    fn name(&self) -> &'static str {
        "FusedDistinctRidersExec"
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
                    "FusedDistinctRidersExec expected {expected} children, got {actual}"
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
                "FusedDistinctRidersExec partition {partition} out of bounds for {partition_count} partitions"
            )));
        }

        let spec = Arc::clone(&self.spec);
        let schema = Arc::clone(&spec.output_schema);
        let baseline = BaselineMetrics::new(&self.metrics, partition);
        let partition_filter =
            (spec.distinct_spec.output_mode == AggregateOutputMode::Partial).then_some(partition);

        // Allocate REQ-011 work-diagnostic counter ONLY when explicitly opted
        // in via `WYRD_ORACLE_WORK_DIAGNOSTICS=1`.
        let diag_rider_rows = work_diagnostics_enabled().then(|| {
            MetricBuilder::new(&self.metrics).counter(FUSED_DISTINCT_RIDER_ROWS_METRIC, partition)
        });

        let fut = async move {
            let _timer = baseline.elapsed_compute().timer();
            let batch =
                execute_distinct_riders_scan(spec, context, partition_filter, diag_rider_rows)
                    .await?;
            baseline.record_output(batch.num_rows());
            Ok(batch)
        };

        Ok(Box::pin(RecordBatchStreamAdapter::new(
            schema,
            stream::once(fut),
        )))
    }
}

/// Converts one [`VortexScanBatch`] into an Arrow [`RecordBatch`] matching
/// `raw_schema`, returning `Ok(None)` for empty batches.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if Vortex Arrow execution or batch
/// construction fails.
pub(super) fn scan_batch_to_record_batch(
    batch: VortexScanBatch,
    raw_schema: &SchemaRef,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<Option<RecordBatch>> {
    match batch {
        VortexScanBatch::Arrow(rb) => Ok((rb.num_rows() > 0).then_some(rb)),
        VortexScanBatch::Vortex(arr) => {
            if arr.is_empty() {
                return Ok(None);
            }
            let target_field = arrow::datatypes::Field::new(
                "root",
                DataType::Struct(raw_schema.fields().clone()),
                false,
            );
            let arrow_arr = arr
                .execute_arrow(Some(&target_field), ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let struct_arr = arrow_arr
                .as_any()
                .downcast_ref::<StructArray>()
                .ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "expected StructArray from Vortex scan batch, got {:?}",
                        arrow_arr.data_type()
                    ))
                })?;
            let rb = RecordBatch::try_new(Arc::clone(raw_schema), struct_arr.columns().to_vec())
                .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
            Ok((rb.num_rows() > 0).then_some(rb))
        }
    }
}

/// Executes the fused distinct+rider scan across all files (or only
/// `partition_filter`'s file group in `Partial` mode) and emits a single
/// [`RecordBatch`] matching `spec.output_schema`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, object-store/Vortex scan
/// error, memory pool exhaustion, or Arrow batch construction error.
async fn execute_distinct_riders_scan(
    spec: Arc<FusedDistinctRidersSpec>,
    context: Arc<TaskContext>,
    partition_filter: Option<usize>,
    diag_rider_rows: Option<datafusion::physical_plan::metrics::Count>,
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

    let mut aggregator = FusedDistinctAggregator::new(
        spec.distinct_spec.clone(),
        Arc::clone(&pool),
        diag_rider_rows,
    );

    if !files.is_empty() {
        let object_store = context
            .runtime_env()
            .object_store(&spec.file_scan_config.object_store_url)?;
        let vx_session = spec.vortex_source.vortex_session().clone();
        let mut ctx = vx_session.create_execution_ctx();

        for (group_idx, file) in files {
            if attempt_cancel
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let open_fut = spec.vortex_source.open_scan_batches(
                Arc::clone(&object_store),
                &spec.file_scan_config,
                group_idx,
                file,
            )?;
            let mut batch_stream = match &attempt_cancel {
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
                let next_item = match &attempt_cancel {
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
                let scan_batch = item?;
                if let Some(rb) =
                    scan_batch_to_record_batch(scan_batch, &spec.raw_schema, &mut ctx)?
                {
                    aggregator.ingest_batch(&rb)?;
                }
            }
        }
    }

    let raw_batch = if spec.distinct_spec.output_mode.is_partial() {
        aggregator.finish_partial_batch()?
    } else {
        aggregator.finish_final()?
    };

    if raw_batch.num_rows() == 0
        && spec.distinct_spec.group_col.is_none()
        && !spec.distinct_spec.output_mode.is_partial()
    {
        return emit_empty_global_distinct_batch(&spec);
    }

    let mut ordered_cols: Vec<ArrayRef> = Vec::with_capacity(spec.output_col_remap.len());
    for &src_idx in &spec.output_col_remap {
        let col = raw_batch.columns().get(src_idx).ok_or_else(|| {
            DataFusionError::Internal(format!(
                "FusedDistinctRidersExec remap index {src_idx} out of bounds for {} columns",
                raw_batch.num_columns()
            ))
        })?;
        ordered_cols.push(Arc::clone(col));
    }

    RecordBatch::try_new(Arc::clone(&spec.output_schema), ordered_cols)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
}

/// Emits the SQL-standard single-row result for a global (zero-group-key)
/// `COUNT(DISTINCT)` + rider aggregate over zero input rows: `0` for every
/// `COUNT` / `COUNT(DISTINCT)` column and `NULL` for `SUM`/`AVG`/`MIN`/`MAX`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if Arrow batch construction fails.
fn emit_empty_global_distinct_batch(
    spec: &FusedDistinctRidersSpec,
) -> DataFusionResult<RecordBatch> {
    let num_distincts = spec.distinct_spec.distincts.len();
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(spec.output_schema.fields().len());
    for (out_idx, &src_idx) in spec.output_col_remap.iter().enumerate() {
        let field = spec.output_schema.field(out_idx);
        let is_count = if src_idx < num_distincts {
            true
        } else {
            let rider_idx = src_idx - num_distincts;
            spec.distinct_spec.riders.get(rider_idx).is_some_and(|r| {
                matches!(
                    r.kind,
                    super::merge::RiderKind::CountStar | super::merge::RiderKind::Count { .. }
                )
            })
        };
        if is_count {
            columns.push(Arc::new(arrow::array::Int64Array::from(vec![0_i64])));
        } else {
            columns.push(new_null_array(field.data_type(), 1));
        }
    }
    RecordBatch::try_new(Arc::clone(&spec.output_schema), columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
}
