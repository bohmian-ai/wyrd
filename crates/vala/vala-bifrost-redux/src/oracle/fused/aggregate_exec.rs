//! [`FusedScalarAggregateExec`]: zero-group-key scalar aggregate operator over
//! prepared Vortex tiles.
//!
//! Each execution owns fresh accumulator state, reusable `<=1,024`-value tile
//! scratch, and a query-owned [`super::memory::FusedReservation`]. When
//! [`super::work_diagnostics_enabled`] is `false`, zero work-diagnostic counter
//! state is allocated or registered on the operator's `MetricsSet`.

use std::borrow::Cow;
use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

use datafusion::common::tree_node::TreeNodeRecursion;

use datafusion::datasource::physical_plan::{FileGroup, FileScanConfig};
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

use crate::oracle::vortex_engine::morsel::{Morsel, MorselScheduler};

use super::aggregate::output::emit_scalar_batch;
use super::aggregate::{ScalarAggAccumulator, ScalarAggState};
use super::memory::FusedReservation;
use super::scan::{
    ScalarScanBatchCtx, TypedTileScratch, WorkDiagnosticCounts, consume_scan_batch,
    reserve_high_water,
};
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

/// Builds a [`FileScanConfig`] restricted to `partition_filter` when in
/// `Partial` mode while preserving original `file_groups` indices for
/// [`VortexSource::open_scan_batches`] metrics and partition accounting.
fn scoped_file_scan_config(
    config: &FileScanConfig,
    partition_filter: Option<usize>,
) -> Cow<'_, FileScanConfig> {
    let Some(target_group) = partition_filter else {
        return Cow::Borrowed(config);
    };
    let mut scoped = config.clone();
    for (idx, fg) in scoped.file_groups.iter_mut().enumerate() {
        if idx != target_group {
            *fg = FileGroup::new(Vec::new());
        }
    }
    Cow::Owned(scoped)
}

/// Shared immutable state handed to every spawned scalar aggregate worker.
struct ScalarWorkerShared {
    /// Immutable scalar aggregate specification.
    spec: Arc<FusedScalarSpec>,
    /// Object store backing the scanned Vortex files.
    object_store: Arc<dyn ObjectStore>,
    /// Work-stealing morsel scheduler shared across all workers.
    scheduler: Arc<MorselScheduler>,
    /// Optional attempt cancellation token.
    cancel: Option<CancellationToken>,
    /// Optional work-diagnostic counters.
    work_diag: Option<WorkDiagnosticCounts>,
    /// Query-owned DataFusion memory pool.
    pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
}

/// Scans one [`Morsel`] into the caller's worker-local accumulator and scratch,
/// checking cancellation across open and batch-stream polls while retaining
/// worker high-water memory headroom across batches.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when cancellation fires, or
/// propagates scan, decode, or [`DataFusionError::ResourcesExhausted`] errors.
async fn scan_morsel(
    morsel: Morsel,
    spec: &FusedScalarSpec,
    object_store: &Arc<dyn ObjectStore>,
    scan_ctx: &mut ScalarScanBatchCtx<'_>,
) -> DataFusionResult<()> {
    if scan_ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let open_fut = spec.vortex_source.open_scan_batches(
        Arc::clone(object_store),
        &spec.file_scan_config,
        morsel.group_idx,
        morsel.file,
    )?;

    let mut batch_stream = match scan_ctx.cancel {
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
        let next_item = match scan_ctx.cancel {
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
        consume_scan_batch(batch, spec, scan_ctx)?;
        let live_bytes = scan_ctx
            .scratch
            .reserved_bytes()
            .saturating_add(scan_ctx.acc.allocated_bytes());
        reserve_high_water(scan_ctx.reservation, live_bytes)?;
    }

    Ok(())
}

/// Runs one independently spawned work-stealing scalar aggregate worker.
///
/// Pre-admits worker-local scratch and accumulator bytes against a query-owned
/// [`FusedReservation`] before allocating, drains `first_morsel` followed by
/// stealable morsels from `shared.scheduler`, retains high-water headroom
/// across all morsels, and releases scratch headroom once on teardown before
/// handing the local accumulator and its retained reservation back to the
/// coordinator.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when cancellation fires,
/// [`DataFusionError::ResourcesExhausted`] if memory admission fails, or any
/// underlying object-store / Vortex decoding error.
async fn run_scalar_worker(
    worker_idx: usize,
    first_morsel: Morsel,
    shared: Arc<ScalarWorkerShared>,
) -> DataFusionResult<(ScalarAggAccumulator, FusedReservation)> {
    if shared
        .cancel
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let mut reservation = FusedReservation::new(
        format!("FusedScalarAggregateExec[worker:{worker_idx}]"),
        &shared.pool,
    );
    let required_scratch = TypedTileScratch::required_bytes_for_aggs(&shared.spec.aggs);
    let initial_acc_bytes = shared
        .spec
        .aggs
        .len()
        .saturating_mul(size_of::<ScalarAggState>());
    reservation.sync_exact(required_scratch.saturating_add(initial_acc_bytes))?;

    let mut acc = ScalarAggAccumulator::new(&shared.spec.aggs);
    let mut scratch = TypedTileScratch::for_aggs(&shared.spec.aggs);
    reserve_high_water(
        &mut reservation,
        scratch
            .reserved_bytes()
            .saturating_add(acc.allocated_bytes()),
    )?;

    let vx_session = shared.spec.vortex_source.vortex_session().clone();
    let mut ctx = vx_session.create_execution_ctx();
    let mut scan_ctx = ScalarScanBatchCtx {
        acc: &mut acc,
        scratch: &mut scratch,
        reservation: &mut reservation,
        ctx: &mut ctx,
        cancel: shared.cancel.as_ref(),
        work_diag: shared.work_diag.as_ref(),
    };

    scan_morsel(
        first_morsel,
        &shared.spec,
        &shared.object_store,
        &mut scan_ctx,
    )
    .await?;

    while let Some(morsel) = shared.scheduler.next_for_worker(worker_idx) {
        scan_morsel(morsel, &shared.spec, &shared.object_store, &mut scan_ctx).await?;
    }

    drop(scratch);
    reservation.sync_exact(acc.allocated_bytes())?;
    Ok((acc, reservation))
}

/// Aborts all remaining tasks in `join_set` and awaits their exit so every
/// worker-owned [`FusedReservation`] settles to zero before the coordinator
/// returns an error or cancellation.
async fn abort_and_drain<T: 'static>(join_set: &mut tokio::task::JoinSet<T>) {
    join_set.abort_all();
    while join_set.join_next().await.is_some() {}
}

/// Runs the scalar scan across bounded parallel [`MorselScheduler`] +
/// [`tokio::task::JoinSet`] workers (restricted to `partition_filter`'s file
/// group in `Partial` mode) and emits the single-row result
/// [`arrow::record_batch::RecordBatch`].
///
/// Collects all bounded seed morsels (`W = target_partitions.max(1).min(morsels.len())`)
/// before spawning any worker so early workers cannot steal sibling seeds and
/// shrink effective parallelism. Aborts and drains all sibling workers on any
/// error or cancellation before returning so all governed memory reservations
/// settle deterministically to zero.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or worker join/scan
/// failure, [`DataFusionError::ResourcesExhausted`] if memory admission fails,
/// or any object-store / Arrow emission error.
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

    if attempt_cancel
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let scoped_config = scoped_file_scan_config(&spec.file_scan_config, partition_filter);
    let has_files = scoped_config
        .file_groups
        .iter()
        .any(|fg| !fg.files().is_empty());

    if !has_files {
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

    let target_partitions = context.session_config().target_partitions().max(1);
    let scheduler = Arc::new(MorselScheduler::new(
        scoped_config.as_ref(),
        target_partitions,
    ));

    // Collect all bounded seed morsels (`W = target_partitions.max(1).min(morsels.len())`)
    // BEFORE spawning any worker so fast workers cannot steal seeds and reduce
    // effective parallelism below `W`.
    let mut seed_morsels = Vec::with_capacity(target_partitions);
    for worker_idx in 0..target_partitions {
        let Some(first_morsel) = scheduler.next_for_worker(worker_idx) else {
            break;
        };
        seed_morsels.push((worker_idx, first_morsel));
    }

    let shared = Arc::new(ScalarWorkerShared {
        spec: Arc::clone(&spec),
        object_store,
        scheduler,
        cancel: attempt_cancel.clone(),
        work_diag,
        pool: Arc::clone(&pool),
    });

    let mut join_set = tokio::task::JoinSet::new();
    for (worker_idx, first_morsel) in seed_morsels {
        join_set.spawn(run_scalar_worker(
            worker_idx,
            first_morsel,
            Arc::clone(&shared),
        ));
    }

    let mut final_acc: Option<ScalarAggAccumulator> = None;
    let mut final_reservation: Option<FusedReservation> = None;

    loop {
        let next_joined = match &attempt_cancel {
            Some(token) => tokio::select! {
                biased;
                () = token.cancelled() => {
                    abort_and_drain(&mut join_set).await;
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                joined = join_set.join_next() => joined,
            },
            None => join_set.join_next().await,
        };
        let Some(joined) = next_joined else {
            break;
        };
        let (partial, partial_reservation) = match joined {
            Ok(Ok(res)) => res,
            Ok(Err(err)) => {
                abort_and_drain(&mut join_set).await;
                return Err(err);
            }
            Err(join_err) => {
                abort_and_drain(&mut join_set).await;
                return Err(DataFusionError::Execution(format!(
                    "FusedScalarAggregateExec worker join error: {join_err}"
                )));
            }
        };

        if let (Some(dst), Some(dst_res)) = (final_acc.as_mut(), final_reservation.as_mut()) {
            let merge_budget = dst
                .allocated_bytes()
                .saturating_add(partial.allocated_bytes());
            if let Err(err) = dst_res.sync_exact(merge_budget) {
                drop(partial);
                drop(partial_reservation);
                abort_and_drain(&mut join_set).await;
                return Err(err);
            }
            dst.merge_from(&partial);
            drop(partial);
            drop(partial_reservation);
            if let Err(err) = dst_res.sync_exact(dst.allocated_bytes()) {
                abort_and_drain(&mut join_set).await;
                return Err(err);
            }
        } else {
            final_acc = Some(partial);
            final_reservation = Some(partial_reservation);
        }
    }

    if let Some(acc) = final_acc {
        emit_scalar_batch(
            &spec.output_schema,
            &spec.aggs,
            spec.output_mode,
            acc.states(),
        )
    } else {
        let empty_acc = ScalarAggAccumulator::new(&spec.aggs);
        let mut empty_reservation = FusedReservation::new("FusedScalarAggregateExec[empty]", &pool);
        empty_reservation.sync_exact(empty_acc.allocated_bytes())?;
        emit_scalar_batch(
            &spec.output_schema,
            &spec.aggs,
            spec.output_mode,
            empty_acc.states(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Range;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use arrow::array::{Float64Array, Int8Array, Int64Array, StringArray, UInt64Array};
    use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
    use arrow::record_batch::RecordBatch;
    use bytes::Bytes;
    use datafusion::datasource::listing::PartitionedFile;
    use datafusion::datasource::object_store::ObjectStoreUrl;
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use datafusion::execution::TaskContext;
    use datafusion::execution::memory_pool::{
        GreedyMemoryPool, MemoryConsumer, MemoryLimit, MemoryPool, MemoryReservation,
    };
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::{ExecutionPlan, collect};
    use datafusion::prelude::SessionConfig;
    use futures_util::stream::BoxStream;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjectPath;
    use object_store::{
        CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
        ObjectStoreExt as _, PutMultipartOptions, PutOptions, PutPayload, PutResult,
    };
    use tokio::sync::{Barrier, Notify};
    use vortex_datafusion::{VortexSource, VortexTableOptions};
    use wyrd_spec::DataTenantId;
    use wyrd_spec::vala::api::QueryClass;

    use super::*;
    use crate::oracle::bindings::{OracleExecutionGrant, bind_test_session};
    use crate::oracle::fused::spec::ScalarAggKind;
    use crate::oracle::vortex_scan::oracle_vortex_session;
    use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

    /// Test [`MemoryPool`] wrapper that records worker shrink events and any
    /// post-shrink regrow events to verify high-water headroom retention (zero
    /// intermediate shrink/reacquire across repeated `> 1 MiB` spans).
    #[derive(Debug)]
    struct ShrinkTrackingPool {
        inner: GreedyMemoryPool,
        peak_reserved: AtomicUsize,
        worker_shrinks: AtomicUsize,
        worker_grows_after_shrink: AtomicUsize,
    }

    impl ShrinkTrackingPool {
        /// Creates a new tracking pool capped at `limit` bytes.
        fn new(limit: usize) -> Self {
            Self {
                inner: GreedyMemoryPool::new(limit),
                peak_reserved: AtomicUsize::new(0),
                worker_shrinks: AtomicUsize::new(0),
                worker_grows_after_shrink: AtomicUsize::new(0),
            }
        }

        /// Returns the peak reserved bytes observed across this pool's lifetime.
        fn peak_reserved(&self) -> usize {
            self.peak_reserved.load(Ordering::SeqCst)
        }

        /// Returns the number of nonzero shrink calls issued by scalar workers.
        fn worker_shrinks(&self) -> usize {
            self.worker_shrinks.load(Ordering::SeqCst)
        }

        /// Returns the number of worker growth calls that occurred after any
        /// worker shrink (must be `0` when high-water headroom is retained
        /// until teardown).
        fn worker_grows_after_shrink(&self) -> usize {
            self.worker_grows_after_shrink.load(Ordering::SeqCst)
        }
    }

    impl fmt::Display for ShrinkTrackingPool {
        fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
            write!(f, "ShrinkTrackingPool({})", self.inner)
        }
    }

    impl MemoryPool for ShrinkTrackingPool {
        fn name(&self) -> &str {
            self.inner.name()
        }

        fn register(&self, consumer: &MemoryConsumer) {
            self.inner.register(consumer);
        }

        fn unregister(&self, consumer: &MemoryConsumer) {
            self.inner.unregister(consumer);
        }

        fn grow(&self, reservation: &MemoryReservation, additional: usize) {
            self.inner.grow(reservation, additional);
            self.peak_reserved
                .fetch_max(self.inner.reserved(), Ordering::SeqCst);
        }

        fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
            if shrink > 0
                && reservation
                    .consumer()
                    .name()
                    .starts_with("FusedScalarAggregateExec[worker:")
            {
                self.worker_shrinks.fetch_add(1, Ordering::SeqCst);
            }
            self.inner.shrink(reservation, shrink);
        }

        fn try_grow(
            &self,
            reservation: &MemoryReservation,
            additional: usize,
        ) -> DataFusionResult<()> {
            if additional > 0
                && reservation
                    .consumer()
                    .name()
                    .starts_with("FusedScalarAggregateExec[worker:")
                && self.worker_shrinks.load(Ordering::SeqCst) > 0
            {
                self.worker_grows_after_shrink
                    .fetch_add(1, Ordering::SeqCst);
            }
            self.inner.try_grow(reservation, additional)?;
            self.peak_reserved
                .fetch_max(self.inner.reserved(), Ordering::SeqCst);
            Ok(())
        }

        fn reserved(&self) -> usize {
            self.inner.reserved()
        }

        fn memory_limit(&self) -> MemoryLimit {
            self.inner.memory_limit()
        }
    }

    /// RAII guard tracking live concurrent object-store reads strictly inside
    /// active worker execution (dropped before returning from the read and well
    /// before coordinator handoff).
    struct ActiveReadGuard<'a> {
        active: &'a AtomicUsize,
    }

    impl Drop for ActiveReadGuard<'_> {
        fn drop(&mut self) {
            self.active.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Test [`ObjectStore`] wrapper over [`InMemory`] that deterministically
    /// synchronizes concurrent worker reads via a one-shot barrier, optionally
    /// holds reads open until cancelled, or injects a read failure while a
    /// sibling worker is live.
    #[derive(Debug)]
    struct ControlledObjectStore {
        inner: Arc<InMemory>,
        active_reads: AtomicUsize,
        peak_active_reads: AtomicUsize,
        barrier: Option<Arc<Barrier>>,
        barrier_participants: usize,
        barrier_arrivals: AtomicUsize,
        hold_reads: bool,
        two_active_notify: Option<Arc<Notify>>,
        fail_path: Option<String>,
    }

    impl ControlledObjectStore {
        /// Wraps `inner` with an optional 2-worker one-shot synchronization
        /// barrier to deterministically prove concurrent worker overlap.
        fn with_barrier(inner: Arc<InMemory>, participants: usize) -> Self {
            Self {
                inner,
                active_reads: AtomicUsize::new(0),
                peak_active_reads: AtomicUsize::new(0),
                barrier: (participants >= 2).then(|| Arc::new(Barrier::new(participants))),
                barrier_participants: participants,
                barrier_arrivals: AtomicUsize::new(0),
                hold_reads: false,
                two_active_notify: None,
                fail_path: None,
            }
        }

        /// Wraps `inner` so worker reads park after notifying `two_active_notify`
        /// once `>= 2` workers are concurrently inside active reads.
        fn holding_until_cancelled(inner: Arc<InMemory>, two_active_notify: Arc<Notify>) -> Self {
            Self {
                inner,
                active_reads: AtomicUsize::new(0),
                peak_active_reads: AtomicUsize::new(0),
                barrier: None,
                barrier_participants: 0,
                barrier_arrivals: AtomicUsize::new(0),
                hold_reads: true,
                two_active_notify: Some(two_active_notify),
                fail_path: None,
            }
        }

        /// Wraps `inner` so 2 workers meet at a barrier, then `fail_path` fails
        /// immediately while the sibling worker stays parked until aborted.
        fn failing_one_while_sibling_live(inner: Arc<InMemory>, fail_path: String) -> Self {
            Self {
                inner,
                active_reads: AtomicUsize::new(0),
                peak_active_reads: AtomicUsize::new(0),
                barrier: Some(Arc::new(Barrier::new(2))),
                barrier_participants: 2,
                barrier_arrivals: AtomicUsize::new(0),
                hold_reads: true,
                two_active_notify: None,
                fail_path: Some(fail_path),
            }
        }

        /// Returns the peak number of concurrently active worker reads observed.
        fn peak_active_reads(&self) -> usize {
            self.peak_active_reads.load(Ordering::SeqCst)
        }

        /// Enters an active worker read, updating overlap counters and running
        /// any configured barrier, hold, or fault injection.
        ///
        /// # Errors
        ///
        /// Returns [`object_store::Error::Generic`] if the overlap barrier
        /// times out or if `location` matches the configured fault-injection
        /// path.
        async fn enter_read(
            &self,
            location: &ObjectPath,
        ) -> object_store::Result<ActiveReadGuard<'_>> {
            let active = self.active_reads.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_active_reads.fetch_max(active, Ordering::SeqCst);
            let guard = ActiveReadGuard {
                active: &self.active_reads,
            };

            if let Some(notify) = &self.two_active_notify
                && active >= 2
            {
                notify.notify_waiters();
            }

            if let Some(barrier) = &self.barrier
                && self.barrier_arrivals.fetch_add(1, Ordering::SeqCst) < self.barrier_participants
            {
                let res = tokio::time::timeout(Duration::from_secs(5), barrier.wait()).await;
                if res.is_err() {
                    return Err(object_store::Error::Generic {
                        store: "ControlledObjectStore",
                        source: "timed out waiting for concurrent worker overlap".into(),
                    });
                }
            }

            if let Some(fail_path) = &self.fail_path
                && location.as_ref() == fail_path
            {
                return Err(object_store::Error::Generic {
                    store: "ControlledObjectStore",
                    source: "injected worker read failure".into(),
                });
            }

            if self.hold_reads {
                std::future::pending::<()>().await;
            }

            Ok(guard)
        }
    }

    impl fmt::Display for ControlledObjectStore {
        fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
            write!(f, "ControlledObjectStore")
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for ControlledObjectStore {
        async fn put_opts(
            &self,
            location: &ObjectPath,
            payload: PutPayload,
            opts: PutOptions,
        ) -> object_store::Result<PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &ObjectPath,
            opts: PutMultipartOptions,
        ) -> object_store::Result<Box<dyn MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(
            &self,
            location: &ObjectPath,
            options: GetOptions,
        ) -> object_store::Result<GetResult> {
            let _guard = self.enter_read(location).await?;
            self.inner.get_opts(location, options).await
        }

        async fn get_ranges(
            &self,
            location: &ObjectPath,
            ranges: &[Range<u64>],
        ) -> object_store::Result<Vec<Bytes>> {
            let _guard = self.enter_read(location).await?;
            self.inner.get_ranges(location, ranges).await
        }

        fn delete_stream(
            &self,
            locations: BoxStream<'static, object_store::Result<ObjectPath>>,
        ) -> BoxStream<'static, object_store::Result<ObjectPath>> {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&ObjectPath>,
        ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
            self.inner.list(prefix)
        }

        fn list_with_offset(
            &self,
            prefix: Option<&ObjectPath>,
            offset: &ObjectPath,
        ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
            self.inner.list_with_offset(prefix, offset)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&ObjectPath>,
        ) -> object_store::Result<ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &ObjectPath,
            to: &ObjectPath,
            options: CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    /// Writes a compact Vortex file containing `count` rows of `(wyrd_ingested_at, val: Int8)`
    /// encoded via FastLanes (eligible for [`vortex::encodings::fastlanes::PreparedPrimitive`])
    /// and returns `(raw_bytes, sum, min, max)`.
    ///
    /// # Panics
    ///
    /// Panics if the test fixture batch or Vortex writer fails.
    fn make_test_vortex_bytes(
        tenant: DataTenantId,
        schema: &Arc<Schema>,
        base_val: i8,
        count: usize,
    ) -> (Bytes, i64, i8, i8) {
        let ts: Vec<i64> = (0..count)
            .map(|i| 1_700_000_000_000_000 + i64::try_from(i).expect("index fits i64"))
            .collect();
        let vals: Vec<i8> = (0..count)
            .map(|i| base_val + i8::try_from(i % 24).expect("fits i8"))
            .collect();
        let sum: i64 = vals.iter().map(|&v| i64::from(v)).sum();
        let min_v = vals.iter().copied().min().unwrap_or(i8::MAX);
        let max_v = vals.iter().copied().max().unwrap_or(i8::MIN);
        let batch = RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(arrow::array::TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
                Arc::new(Int8Array::from(vals)),
            ],
        )
        .expect("build batch");
        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            schema,
            "scalar-exec-unit",
            VortexWriterOptions {
                time_column: Some("wyrd_ingested_at"),
                two_layer_compact: true,
                ..VortexWriterOptions::default()
            },
        )
        .expect("open writer");
        writer.write(&batch).expect("write batch");
        let (_, _, raw) = writer.finish(tenant, None).expect("finish writer");
        (Bytes::from(raw), sum, min_v, max_v)
    }

    /// Constructs a [`FusedScalarAggregateExec`] computing `COUNT(*)`, `SUM(val)`,
    /// `AVG(val)`, `MIN(val)`, and `MAX(val)` over `file_groups` in `output_mode`.
    ///
    /// # Panics
    ///
    /// Panics if the static test object-store URL fails to parse.
    fn build_scalar_exec(
        table_schema: Arc<Schema>,
        file_groups: Vec<FileGroup>,
        output_mode: AggregateOutputMode,
    ) -> Arc<FusedScalarAggregateExec> {
        let mut options = VortexTableOptions::default();
        options.scan_v2 = true;
        let vortex_source = Arc::new(
            VortexSource::new(Arc::clone(&table_schema).into(), oracle_vortex_session())
                .with_options(options)
                .with_projection_pushdown(true),
        );
        let file_scan_config = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://scalar-test").expect("parse url"),
            Arc::clone(&vortex_source)
                as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file_groups(file_groups)
        .build();

        let aggs = vec![
            ScalarAggKind::CountStar,
            ScalarAggKind::Sum {
                col_idx: 0,
                input_type: DataType::Int8,
                output_type: DataType::Int64,
                input_nullable: false,
            },
            ScalarAggKind::Avg {
                col_idx: 0,
                input_type: DataType::Int8,
                input_nullable: false,
            },
            ScalarAggKind::Min {
                col_idx: 0,
                data_type: DataType::Int8,
                input_nullable: false,
            },
            ScalarAggKind::Max {
                col_idx: 0,
                data_type: DataType::Int8,
                input_nullable: false,
            },
        ];
        let output_schema = match output_mode {
            AggregateOutputMode::Partial => Arc::new(Schema::new(vec![
                Field::new("count_star", DataType::Int64, false),
                Field::new("sum", DataType::Int64, true),
                Field::new("avg_count", DataType::UInt64, true),
                Field::new("avg_sum", DataType::Float64, true),
                Field::new("min", DataType::Int8, true),
                Field::new("max", DataType::Int8, true),
            ])),
            AggregateOutputMode::Single | AggregateOutputMode::Final => {
                Arc::new(Schema::new(vec![
                    Field::new("count_star", DataType::Int64, false),
                    Field::new("sum", DataType::Int64, true),
                    Field::new("avg", DataType::Float64, true),
                    Field::new("min", DataType::Int8, true),
                    Field::new("max", DataType::Int8, true),
                ]))
            }
        };
        Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
            vortex_source,
            file_scan_config,
            needed_scan_cols: vec![1],
            col_to_aggs: vec![vec![1, 2, 3, 4]],
            aggs,
            output_schema,
            output_mode,
            has_filter: false,
        }))
    }

    /// Verifies that `scoped_file_scan_config` restricts `Partial` mode to the
    /// requested file group while preserving original `group_idx` values for
    /// [`MorselScheduler`].
    ///
    /// # Panics
    ///
    /// Panics if morsel counts or `group_idx` assignments deviate from expected.
    #[test]
    fn scoped_file_scan_config_restricts_morsels_to_partial_partition_and_preserves_group_idx() {
        let schema = Arc::new(Schema::new(vec![Field::new("val", DataType::Int64, false)]));
        let source = Arc::new(VortexSource::new(
            Arc::clone(&schema).into(),
            oracle_vortex_session(),
        ));
        let cfg = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://morsel-scope").expect("parse url"),
            source as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file_groups(vec![
            FileGroup::new(vec![PartitionedFile::new("g0_small.vortex", 16 * 1024)]),
            FileGroup::new(vec![PartitionedFile::new(
                "g1_large.vortex",
                32 * 1024 * 1024,
            )]),
        ])
        .build();

        // Partition 0 has 1 small file -> MorselScheduler produces 1 morsel with group_idx=0.
        let p0 = scoped_file_scan_config(&cfg, Some(0));
        let sched0 = MorselScheduler::new(p0.as_ref(), 8);
        let m0 = sched0.next_for_worker(0).expect("one morsel in p0");
        assert_eq!(m0.group_idx, 0);
        assert!(sched0.next_for_worker(1).is_none());

        // Partition 1 has a 32 MiB file -> MorselScheduler splits into 8 morsels, all group_idx=1.
        let p1 = scoped_file_scan_config(&cfg, Some(1));
        let sched1 = MorselScheduler::new(p1.as_ref(), 8);
        let mut p1_morsels = 0_usize;
        for w in 0..8 {
            while let Some(m) = sched1.next_for_worker(w) {
                assert_eq!(m.group_idx, 1);
                p1_morsels += 1;
            }
        }
        assert_eq!(p1_morsels, 8);
    }

    /// Proves Class B (width invariance across `W = 1, 2, 4` and deterministic
    /// live worker overlap via a 2-worker barrier in both `Single` and `Partial`
    /// modes, checking all `Partial` state columns), Class C
    /// (`prepared_tiles_consumed > 0 && generic_decode_spans == 0`), and Class D
    /// (tight `MemoryPool` pre-admission refusal and zero settlement).
    ///
    /// # Panics
    ///
    /// Panics if any aggregate column, concurrency barrier, work counter, or
    /// memory-pool invariant fails.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_multi_morsel_single_and_partial_modes_preserve_exact_parity() {
        let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let tenant = DataTenantId::new_v7();
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "wyrd_ingested_at",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("val", DataType::Int8, false),
        ]));
        let backing = Arc::new(InMemory::new());

        // 4 files across 2 file groups (2 files per group), 2,500 rows each = 10,000 rows total.
        let mut group0_files = Vec::new();
        let mut group1_files = Vec::new();
        let mut expected_total_sum = 0_i64;
        let mut expected_g1_sum = 0_i64;
        let mut expected_min = i8::MAX;
        let mut expected_max = i8::MIN;
        let mut expected_g1_min = i8::MAX;
        let mut expected_g1_max = i8::MIN;
        for idx in 0..4_usize {
            let base = i8::try_from(idx * 25 + 1).expect("fits i8");
            let (raw, file_sum, file_min, file_max) =
                make_test_vortex_bytes(tenant, &schema, base, 2_500);
            let path = format!("tenant/f{idx}.vortex");
            backing
                .put(&ObjectPath::from(path.as_str()), raw.clone().into())
                .await
                .expect("put file");
            let pf = PartitionedFile::new(path, raw.len() as u64);
            expected_total_sum += file_sum;
            expected_min = expected_min.min(file_min);
            expected_max = expected_max.max(file_max);
            if idx < 2 {
                group0_files.push(pf);
            } else {
                expected_g1_sum += file_sum;
                expected_g1_min = expected_g1_min.min(file_min);
                expected_g1_max = expected_g1_max.max(file_max);
                group1_files.push(pf);
            }
        }

        for width in [1_usize, 2, 4] {
            let store = Arc::new(ControlledObjectStore::with_barrier(
                Arc::clone(&backing),
                if width >= 2 { 2 } else { 1 },
            ));
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let runtime_env = Arc::new(
                RuntimeEnvBuilder::new()
                    .with_memory_pool(Arc::clone(&pool))
                    .build()
                    .expect("runtime env"),
            );
            runtime_env.register_object_store(
                ObjectStoreUrl::parse("memory://scalar-test")
                    .expect("url")
                    .as_ref(),
                Arc::clone(&store) as Arc<dyn ObjectStore>,
            );
            let task_ctx = Arc::new(
                TaskContext::default()
                    .with_session_config(SessionConfig::new().with_target_partitions(width))
                    .with_runtime(Arc::clone(&runtime_env)),
            );

            let exec_single = build_scalar_exec(
                Arc::clone(&schema),
                vec![
                    FileGroup::new(group0_files.clone()),
                    FileGroup::new(group1_files.clone()),
                ],
                AggregateOutputMode::Single,
            );
            let batches = collect(
                Arc::clone(&exec_single) as Arc<dyn ExecutionPlan>,
                Arc::clone(&task_ctx),
            )
            .await
            .expect("single mode collect");
            assert_eq!(batches.len(), 1);
            let b = &batches[0];
            assert_eq!(
                b.column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("count")
                    .value(0),
                10_000
            );
            assert_eq!(
                b.column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("sum")
                    .value(0),
                expected_total_sum
            );
            let avg = b
                .column(2)
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("avg")
                .value(0);
            assert!((avg - (expected_total_sum as f64 / 10_000.0)).abs() < 1e-9);
            assert_eq!(
                b.column(3)
                    .as_any()
                    .downcast_ref::<Int8Array>()
                    .expect("min")
                    .value(0),
                expected_min
            );
            assert_eq!(
                b.column(4)
                    .as_any()
                    .downcast_ref::<Int8Array>()
                    .expect("max")
                    .value(0),
                expected_max
            );

            let metrics = exec_single.metrics().expect("metrics");
            let prepared_tiles = metrics
                .sum_by_name(PREPARED_TILES_CONSUMED_METRIC)
                .map_or(0, |v| v.as_usize());
            let generic_spans = metrics
                .sum_by_name(GENERIC_DECODE_SPANS_METRIC)
                .map_or(0, |v| v.as_usize());
            assert!(
                prepared_tiles > 0,
                "width={width}: expected prepared_tiles_consumed > 0, got {prepared_tiles}"
            );
            assert_eq!(
                generic_spans, 0,
                "width={width}: expected generic_decode_spans == 0, got {generic_spans}"
            );
            if width >= 2 {
                assert!(
                    store.peak_active_reads() >= 2,
                    "width={width}: expected >= 2 overlapping active worker reads, got {}",
                    store.peak_active_reads()
                );
            }
            assert_eq!(pool.reserved(), 0, "width={width}: pool must settle to 0");
        }

        // Partial mode restricted to partition 1 (2 files) with 2-worker overlap barrier
        // and full verification of all 6 Partial intermediate state columns.
        let partial_store = Arc::new(ControlledObjectStore::with_barrier(Arc::clone(&backing), 2));
        let partial_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let partial_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&partial_pool))
                .build()
                .expect("runtime env"),
        );
        partial_env.register_object_store(
            ObjectStoreUrl::parse("memory://scalar-test")
                .expect("url")
                .as_ref(),
            Arc::clone(&partial_store) as Arc<dyn ObjectStore>,
        );
        let partial_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(4))
                .with_runtime(partial_env),
        );
        let exec_partial = build_scalar_exec(
            Arc::clone(&schema),
            vec![
                FileGroup::new(group0_files.clone()),
                FileGroup::new(group1_files.clone()),
            ],
            AggregateOutputMode::Partial,
        );
        let mut p1_stream = exec_partial
            .execute(1, partial_ctx)
            .expect("execute partition 1");
        let p1_batch = p1_stream
            .next()
            .await
            .expect("partition 1 batch")
            .expect("partition 1 ok");
        assert!(
            partial_store.peak_active_reads() >= 2,
            "Partial mode with 2 files must overlap >= 2 workers, got {}",
            partial_store.peak_active_reads()
        );
        assert_eq!(
            p1_batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("partial count")
                .value(0),
            5_000
        );
        assert_eq!(
            p1_batch
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("partial sum")
                .value(0),
            expected_g1_sum
        );
        assert_eq!(
            p1_batch
                .column(2)
                .as_any()
                .downcast_ref::<UInt64Array>()
                .expect("partial avg_count")
                .value(0),
            5_000
        );
        let p1_avg_sum = p1_batch
            .column(3)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("partial avg_sum")
            .value(0);
        assert!((p1_avg_sum - expected_g1_sum as f64).abs() < 1e-9);
        assert_eq!(
            p1_batch
                .column(4)
                .as_any()
                .downcast_ref::<Int8Array>()
                .expect("partial min")
                .value(0),
            expected_g1_min
        );
        assert_eq!(
            p1_batch
                .column(5)
                .as_any()
                .downcast_ref::<Int8Array>()
                .expect("partial max")
                .value(0),
            expected_g1_max
        );
        assert_eq!(
            partial_pool.reserved(),
            0,
            "pool must settle to 0 after partial"
        );

        // Class D: tight MemoryPool refuses before scratch allocation and settles to 0.
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024));
        let tight_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&tight_pool))
                .build()
                .expect("tight runtime env"),
        );
        tight_env.register_object_store(
            ObjectStoreUrl::parse("memory://scalar-test")
                .expect("url")
                .as_ref(),
            backing as Arc<dyn ObjectStore>,
        );
        let tight_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(4))
                .with_runtime(tight_env),
        );
        let exec_tight = build_scalar_exec(
            schema,
            vec![FileGroup::new(group0_files), FileGroup::new(group1_files)],
            AggregateOutputMode::Single,
        );
        let err = collect(exec_tight as Arc<dyn ExecutionPlan>, tight_ctx)
            .await
            .expect_err("tight pool must refuse before allocation");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
        assert_eq!(tight_pool.reserved(), 0, "tight pool must settle to 0");
    }

    /// Proves Class D high-water headroom retention across repeated `> 1 MiB`
    /// fallback spans on a single worker: zero intermediate shrink/reacquire
    /// occurs between spans, leaving only the single teardown shrink when the
    /// worker drops scratch.
    ///
    /// # Panics
    ///
    /// Panics if more than one worker shrink occurs or if the pool does not
    /// settle to zero.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn large_spans_retain_high_water_headroom_without_intermediate_shrinks() {
        let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let tenant = DataTenantId::new_v7();
        let str_schema = Arc::new(Schema::new(vec![
            Field::new(
                "wyrd_ingested_at",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("s", DataType::Utf8, false),
        ]));
        let store = Arc::new(InMemory::new());
        let mut files = Vec::new();
        // Four files each decoding a > 1.5 MiB Arrow string span (above 1 MiB MEMORY_SYNC_GRANULARITY).
        let payload = "x".repeat(4 * 1024);
        for idx in 0..4_usize {
            let n = 400_usize;
            let ts: Vec<i64> = (0..n)
                .map(|i| {
                    1_700_000_000_000_000 + i64::try_from(idx * n + i).expect("index fits i64")
                })
                .collect();
            let strings: Vec<String> = (0..n).map(|i| format!("{idx}_{i:04}_{payload}")).collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&str_schema),
                vec![
                    Arc::new(
                        arrow::array::TimestampMicrosecondArray::from(ts).with_timezone("UTC"),
                    ),
                    Arc::new(StringArray::from(strings)),
                ],
            )
            .expect("build string batch");
            let mut writer = BifrostVortexWriter::try_new_with_options(
                Vec::new(),
                &str_schema,
                "scalar-headroom-test",
                VortexWriterOptions {
                    time_column: Some("wyrd_ingested_at"),
                    two_layer_compact: false,
                    ..VortexWriterOptions::default()
                },
            )
            .expect("open writer");
            writer.write(&batch).expect("write batch");
            let (_, _, raw) = writer.finish(tenant, None).expect("finish writer");
            let path = format!("tenant/large_{idx}.vortex");
            store
                .put(
                    &ObjectPath::from(path.as_str()),
                    Bytes::from(raw.clone()).into(),
                )
                .await
                .expect("put file");
            files.push(PartitionedFile::new(path, raw.len() as u64));
        }

        let mut options = VortexTableOptions::default();
        options.scan_v2 = true;
        let vortex_source = Arc::new(
            VortexSource::new(Arc::clone(&str_schema).into(), oracle_vortex_session())
                .with_options(options)
                .with_projection_pushdown(true),
        );
        let file_scan_config = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://scalar-test").expect("parse url"),
            Arc::clone(&vortex_source)
                as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file_groups(vec![FileGroup::new(files)])
        .build();
        let exec = Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
            vortex_source,
            file_scan_config,
            needed_scan_cols: vec![1],
            col_to_aggs: vec![vec![0, 1]],
            aggs: vec![
                ScalarAggKind::MinBytes {
                    col_idx: 0,
                    data_type: DataType::Utf8,
                },
                ScalarAggKind::MaxBytes {
                    col_idx: 0,
                    data_type: DataType::Utf8,
                },
            ],
            output_schema: Arc::new(Schema::new(vec![
                Field::new("min_s", DataType::Utf8, true),
                Field::new("max_s", DataType::Utf8, true),
            ])),
            output_mode: AggregateOutputMode::Single,
            has_filter: false,
        }));

        let tracking_pool = Arc::new(ShrinkTrackingPool::new(64 * 1024 * 1024));
        let pool: Arc<dyn MemoryPool> = Arc::clone(&tracking_pool) as Arc<dyn MemoryPool>;
        let runtime_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build()
                .expect("runtime env"),
        );
        runtime_env.register_object_store(
            ObjectStoreUrl::parse("memory://scalar-test")
                .expect("url")
                .as_ref(),
            store,
        );
        let task_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(1))
                .with_runtime(runtime_env),
        );

        let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, task_ctx)
            .await
            .expect("collect large spans");
        assert_eq!(batches.len(), 1);
        let metrics = exec.metrics().expect("metrics");
        let generic_spans = metrics
            .sum_by_name(GENERIC_DECODE_SPANS_METRIC)
            .map_or(0, |v| v.as_usize());
        assert_eq!(
            generic_spans, 4,
            "expected all 4 >1.5 MiB fallback spans to be consumed, got {generic_spans}"
        );
        assert!(
            tracking_pool.peak_reserved() > 1_500_000,
            "expected actual consumed fallback spans to exceed 1.5 MiB, got peak={} B",
            tracking_pool.peak_reserved()
        );
        assert_eq!(
            tracking_pool.worker_grows_after_shrink(),
            0,
            "worker must never shrink and reacquire headroom across repeated >1 MiB spans"
        );
        // Exactly 2 shrinks total on teardown: `sync_exact(acc.allocated_bytes())`
        // at worker exit + `MemoryReservation::drop` after emission (zero during scan).
        assert_eq!(
            tracking_pool.worker_shrinks(),
            2,
            "expected only teardown + drop shrinks across 4 repeated >1 MiB spans, got {}",
            tracking_pool.worker_shrinks()
        );
        assert_eq!(pool.reserved(), 0, "pool must settle to 0");
    }

    /// Proves in-flight coordinator cancellation and sibling-error abort-and-drain:
    ///
    /// 1. Holds two live workers with charged `FusedReservation`s inside active
    ///    reads, cancels through `FusedScalarAggregateExec::execute`'s bound
    ///    `CancellationToken`, and asserts terminal cancellation + immediate
    ///    `0`-byte settlement.
    /// 2. Injects a failure in one worker while a sibling worker is live with
    ///    charged memory, and asserts the coordinator aborts and drains the
    ///    sibling so memory settles to `0` before returning the error.
    ///
    /// # Panics
    ///
    /// Panics if workers fail to overlap with live charges, if cancellation or
    /// error propagation does not fire, or if memory does not settle to zero.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn coordinator_cancels_and_aborts_live_workers_with_zero_settlement() {
        let tenant = DataTenantId::new_v7();
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "wyrd_ingested_at",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("val", DataType::Int8, false),
        ]));
        let backing = Arc::new(InMemory::new());
        let (raw0, _, _, _) = make_test_vortex_bytes(tenant, &schema, 1, 1_024);
        let (raw1, _, _, _) = make_test_vortex_bytes(tenant, &schema, 30, 1_024);
        let p0 = "tenant/live_0.vortex";
        let p1 = "tenant/live_1.vortex";
        backing
            .put(&ObjectPath::from(p0), raw0.clone().into())
            .await
            .expect("put p0");
        backing
            .put(&ObjectPath::from(p1), raw1.clone().into())
            .await
            .expect("put p1");
        let files = vec![FileGroup::new(vec![
            PartitionedFile::new(p0, raw0.len() as u64),
            PartitionedFile::new(p1, raw1.len() as u64),
        ])];

        // 1. In-flight coordinator cancellation with >= 2 live workers holding charged memory.
        let two_active = Arc::new(Notify::new());
        let hold_store = Arc::new(ControlledObjectStore::holding_until_cancelled(
            Arc::clone(&backing),
            Arc::clone(&two_active),
        ));
        let cancel_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
        let cancel_token = grant.cancellation.clone();
        let cancel_ctx = bind_test_session(
            SessionConfig::new().with_target_partitions(2),
            Arc::clone(&cancel_pool),
            grant,
        );
        cancel_ctx.runtime_env().register_object_store(
            ObjectStoreUrl::parse("memory://scalar-test")
                .expect("url")
                .as_ref(),
            Arc::clone(&hold_store) as Arc<dyn ObjectStore>,
        );
        let exec_cancel = build_scalar_exec(
            Arc::clone(&schema),
            files.clone(),
            AggregateOutputMode::Single,
        );

        let notified = two_active.notified();
        let handle = tokio::spawn(collect(exec_cancel as Arc<dyn ExecutionPlan>, cancel_ctx));
        tokio::time::timeout(Duration::from_secs(5), notified)
            .await
            .expect("two workers must become live");
        assert!(
            cancel_pool.reserved() > 0,
            "live workers must hold nonzero governed memory before cancel"
        );
        cancel_token.cancel();

        let err = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("cancelled query must terminate promptly")
            .expect("join handle ok")
            .expect_err("cancelled query must return error");
        assert!(
            err.to_string().contains("query cancelled"),
            "unexpected cancellation error: {err}"
        );
        assert_eq!(
            cancel_pool.reserved(),
            0,
            "coordinator cancel must settle all worker reservations to 0"
        );

        // 2. Sibling-error abort-and-drain: p0 fails while p1 is live with charged memory.
        let fail_store = Arc::new(ControlledObjectStore::failing_one_while_sibling_live(
            backing,
            p0.to_owned(),
        ));
        let err_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let err_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&err_pool))
                .build()
                .expect("err runtime env"),
        );
        err_env.register_object_store(
            ObjectStoreUrl::parse("memory://scalar-test")
                .expect("url")
                .as_ref(),
            Arc::clone(&fail_store) as Arc<dyn ObjectStore>,
        );
        let err_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(2))
                .with_runtime(err_env),
        );
        let exec_err = build_scalar_exec(schema, files, AggregateOutputMode::Single);
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            collect(exec_err as Arc<dyn ExecutionPlan>, err_ctx),
        )
        .await
        .expect("sibling-error query must terminate promptly")
        .expect_err("injected worker failure must fail query");
        assert!(
            err.to_string().contains("injected worker read failure"),
            "unexpected error: {err}"
        );
        assert!(
            fail_store.peak_active_reads() >= 2,
            "sibling worker must have been live concurrently"
        );
        assert_eq!(
            err_pool.reserved(),
            0,
            "abort-and-drain must settle live sibling reservation to 0"
        );
    }
}
