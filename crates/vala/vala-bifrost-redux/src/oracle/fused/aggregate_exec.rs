//! [`FusedScalarAggregateExec`]: zero-group-key scalar aggregate operator over
//! prepared Vortex tiles.
//!
//! Each execution owns fresh accumulator state, reusable `<=1,024`-value tile
//! scratch, and a query-owned [`super::memory::FusedReservation`]. When
//! [`super::work_diagnostics_enabled`] is `false`, zero work-diagnostic counter
//! state is allocated or registered on the operator's `MetricsSet`.

use std::borrow::Cow;
use std::fmt::{self, Debug, Formatter};
use std::sync::{Arc, OnceLock};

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
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use vortex::array::VortexSessionExecute as _;
use vortex_datafusion::VortexSource;

use crate::oracle::vortex_engine::morsel::{Morsel, MorselScheduler, RunningClaim};

use super::aggregate::output::emit_scalar_batch;
use super::aggregate::{ScalarAggAccumulator, ScalarAggState};
use super::memory::{CancelOnDropGuard, FusedReservation, abort_and_drain_join_set};
use super::scan::{
    MIN_SCRATCH_RESERVATION_BYTES, ScalarScanBatchCtx, TypedTileScratch, WorkDiagnosticCounts,
    consume_scan_batch, reserve_high_water,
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
    /// Execution-wide worker-concurrency gate shared across `Partial`
    /// partitions when `active_partitions > target_partitions`, preventing
    /// `P x W` nested worker multiplication.
    partial_worker_sem: Arc<OnceLock<Arc<Semaphore>>>,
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
            partial_worker_sem: Arc::new(OnceLock::new()),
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
            partial_worker_sem: Arc::new(OnceLock::new()),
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
            partial_worker_sem: Arc::new(OnceLock::new()),
        }))
    }

    fn reset_state(self: Arc<Self>) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self {
            spec: Arc::clone(&self.spec),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: self.metric_topology_child.clone(),
            partial_worker_sem: Arc::new(OnceLock::new()),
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
        let partial_worker_sem = Arc::clone(&self.partial_worker_sem);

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
            let (batch, output_reservation) = execute_scalar_scan(
                spec,
                context,
                partition_filter,
                partial_worker_sem,
                work_diag,
            )
            .await?;
            baseline.record_output(batch.num_rows());
            Ok((batch, output_reservation))
        };

        let out_stream = stream::unfold(ScalarStreamState::Pending(Box::pin(fut)), |state| async {
            match state {
                ScalarStreamState::Pending(fut) => match fut.await {
                    Ok((batch, output_reservation)) => Some((
                        Ok(batch),
                        ScalarStreamState::Emitted(Some(output_reservation)),
                    )),
                    Err(err) => Some((Err(err), ScalarStreamState::Done)),
                },
                ScalarStreamState::Emitted(output_reservation) => {
                    drop(output_reservation);
                    None
                }
                ScalarStreamState::Done => None,
            }
        });

        Ok(Box::pin(RecordBatchStreamAdapter::new(schema, out_stream)))
    }
}

/// Stream state machine for [`FusedScalarAggregateExec::execute`] that retains
/// the emitted single-row [`arrow::record_batch::RecordBatch`] reservation
/// across yielding the batch until stream completion (`None`) or early drop.
enum ScalarStreamState<F> {
    /// Scan future has not yet produced the single-row aggregate batch.
    Pending(F),
    /// Single-row batch has been yielded; retains its output
    /// [`FusedReservation`] until the stream completes or is dropped.
    Emitted(Option<FusedReservation>),
    /// Terminal state after error emission.
    Done,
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
    /// Execution-local child cancellation token (cancelled on outer attempt
    /// cancellation, sibling worker failure, or coordinator stream drop).
    cancel: CancellationToken,
    /// Optional work-diagnostic counters.
    work_diag: Option<WorkDiagnosticCounts>,
    /// Query-owned DataFusion memory pool.
    pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
}

/// Computes `(worker_budget, needs_cross_partition_gate)` for one execution of
/// [`FusedScalarAggregateExec`] so `Partial` partitions share one
/// execution-wide worker budget `target_partitions` instead of multiplying
/// `P x W` nested workers.
///
/// When `active_partitions <= target_partitions`, distributes `target_partitions`
/// evenly across the non-empty file groups (their budgets sum to
/// `target_partitions`). When `active_partitions > target_partitions`, assigns
/// `1` worker per partition and enables the shared execution-wide semaphore so
/// at most `target_partitions` workers run concurrently.
fn resolve_worker_budget(
    spec: &FusedScalarSpec,
    partition_filter: Option<usize>,
    target_partitions: usize,
) -> (usize, bool) {
    let Some(target_group) = partition_filter else {
        return (target_partitions, false);
    };
    let mut active_partitions = 0_usize;
    let mut active_ordinal = 0_usize;
    for (idx, fg) in spec.file_scan_config.file_groups.iter().enumerate() {
        if !fg.files().is_empty() {
            if idx == target_group {
                active_ordinal = active_partitions;
            }
            active_partitions += 1;
        }
    }
    let active = active_partitions.max(1);
    if active > target_partitions {
        return (1, true);
    }
    let base = target_partitions / active;
    let extra = usize::from(active_ordinal < target_partitions % active);
    (base + extra, false)
}

/// Acquires one permit from the execution-wide `Partial` worker semaphore while
/// honoring `cancel`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` fires before a permit is
/// granted or if the semaphore is closed.
async fn acquire_partial_worker_permit(
    sem_slot: &OnceLock<Arc<Semaphore>>,
    target_partitions: usize,
    cancel: &CancellationToken,
) -> DataFusionResult<OwnedSemaphorePermit> {
    let sem = Arc::clone(sem_slot.get_or_init(|| Arc::new(Semaphore::new(target_partitions))));
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(DataFusionError::Execution("query cancelled".to_owned())),
        res = sem.acquire_owned() => res.map_err(|_| {
            DataFusionError::Execution("FusedScalarAggregateExec worker gate closed".to_owned())
        }),
    }
}

/// Estimates the byte footprint of the single-row Arrow
/// [`arrow::record_batch::RecordBatch`] emitted for `spec` and `states` before
/// Arrow builders allocate buffers.
fn estimate_output_batch_bytes(spec: &FusedScalarSpec, states: &[ScalarAggState]) -> usize {
    let fixed_cols = spec.output_schema.fields().len().saturating_mul(64);
    let byte_payloads: usize = states
        .iter()
        .map(|s| match s {
            ScalarAggState::MinBytes(Some(b)) | ScalarAggState::MaxBytes(Some(b)) => b.len(),
            _ => 0,
        })
        .sum();
    fixed_cols.saturating_add(byte_payloads)
}

/// Pre-admits the output [`arrow::record_batch::RecordBatch`] estimate on a
/// dedicated [`FusedReservation`], emits the single-row scalar batch, and
/// refines the reservation to the exact `batch.get_array_memory_size()` so the
/// caller can retain it through stream completion or drop.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `pool` cannot admit the
/// output batch, or any Arrow emission error.
fn emit_reserved_scalar_batch(
    spec: &FusedScalarSpec,
    states: &[ScalarAggState],
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<(arrow::record_batch::RecordBatch, FusedReservation)> {
    let mut output_reservation = FusedReservation::new("FusedScalarAggregateExec[output]", pool);
    output_reservation.sync_exact(estimate_output_batch_bytes(spec, states))?;
    let batch = emit_scalar_batch(&spec.output_schema, &spec.aggs, spec.output_mode, states)?;
    output_reservation.sync_exact(batch.get_array_memory_size())?;
    Ok((batch, output_reservation))
}

/// Pre-admits the exact initial accumulator reservation against `pool` BEFORE
/// constructing an empty [`ScalarAggAccumulator`], emits the empty-input
/// single-row scalar result batch, and returns the emitted batch paired with
/// its retained output [`FusedReservation`].
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `pool` cannot admit the
/// initial accumulator state vector or emitted output batch, or any Arrow
/// emission error.
fn emit_empty_scalar_batch(
    spec: &FusedScalarSpec,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<(arrow::record_batch::RecordBatch, FusedReservation)> {
    let initial_acc_bytes = spec.aggs.len().saturating_mul(size_of::<ScalarAggState>());
    let mut empty_reservation = FusedReservation::new("FusedScalarAggregateExec[empty]", pool);
    empty_reservation.sync_exact(initial_acc_bytes)?;
    let empty_acc = ScalarAggAccumulator::new(&spec.aggs);
    empty_reservation.sync_exact(empty_acc.allocated_bytes())?;
    let (batch, output_reservation) = emit_reserved_scalar_batch(spec, empty_acc.states(), pool)?;
    drop(empty_acc);
    drop(empty_reservation);
    Ok((batch, output_reservation))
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

/// Runs one independently spawned adaptive-claim scalar aggregate worker.
///
/// Pre-admits worker-local scratch and accumulator bytes against a query-owned
/// [`FusedReservation`] before allocating, drains `first_claim` followed by
/// atomic-CAS claims (or split tails of busy peer claims) from
/// `shared.scheduler`, retains high-water headroom across all morsels, and
/// releases scratch headroom once on teardown before handing the local
/// accumulator and its retained reservation back to the coordinator.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when cancellation fires,
/// [`DataFusionError::ResourcesExhausted`] if memory admission fails, or any
/// underlying object-store / Vortex decoding error.
async fn run_scalar_worker(
    worker_idx: usize,
    first_claim: RunningClaim,
    shared: Arc<ScalarWorkerShared>,
) -> DataFusionResult<(ScalarAggAccumulator, FusedReservation)> {
    if shared.cancel.is_cancelled() {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let mut reservation = FusedReservation::new(
        format!("FusedScalarAggregateExec[worker:{worker_idx}]"),
        &shared.pool,
    );
    let initial_acc_bytes = shared
        .spec
        .aggs
        .len()
        .saturating_mul(size_of::<ScalarAggState>());
    reservation.sync_exact(MIN_SCRATCH_RESERVATION_BYTES.saturating_add(initial_acc_bytes))?;

    let mut acc = ScalarAggAccumulator::new(&shared.spec.aggs);
    // Keep tile scratch lazy so uncompressed host-resident Primitive spans take
    // the zero-copy borrowed-slice path without ever allocating or reserving
    // `PrimitiveTileScratch<T>`; compressed spans pre-admit and allocate their
    // scratch slot on demand in `scan.rs`.
    let mut scratch = TypedTileScratch::default();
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
        cancel: Some(&shared.cancel),
        work_diag: shared.work_diag.as_ref(),
    };

    let mut current_claim = Some(first_claim);
    while let Some(claim) = current_claim {
        while let Some(morsel) = claim.next_morsel() {
            scan_morsel(morsel, &shared.spec, &shared.object_store, &mut scan_ctx).await?;
        }
        drop(claim);
        current_claim = MorselScheduler::claim_for_worker(&shared.scheduler, worker_idx);
    }

    drop(scratch);
    reservation.sync_exact(acc.allocated_bytes())?;
    Ok((acc, reservation))
}

/// Signals `exec_cancel` immediately so sibling workers exit synchronous CPU
/// loops promptly, then aborts all remaining tasks in `join_set` and awaits
/// their exit so every worker-owned [`FusedReservation`] settles to zero
/// before the coordinator returns an error or cancellation.
async fn abort_and_drain<T: 'static>(
    exec_cancel: &CancellationToken,
    join_set: &mut tokio::task::JoinSet<T>,
) {
    exec_cancel.cancel();
    abort_and_drain_join_set(join_set).await;
}

/// Runs the scalar scan across bounded parallel [`MorselScheduler`] +
/// [`tokio::task::JoinSet`] workers (restricted to `partition_filter`'s file
/// group in `Partial` mode, sharing one execution-wide `target_partitions`
/// worker budget across all `Partial` partitions) and emits the single-row
/// result [`arrow::record_batch::RecordBatch`].
///
/// Collects all bounded seed morsels (`W = worker_budget.min(morsels.len())`)
/// before spawning any worker so early workers cannot steal sibling seeds and
/// shrink effective parallelism. Signals an execution-local child
/// [`CancellationToken`] before aborting and draining all sibling workers on
/// any error, cancellation, or drop so CPU loops exit promptly and all governed
/// memory reservations settle deterministically to zero.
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
    partial_worker_sem: Arc<OnceLock<Arc<Semaphore>>>,
    work_diag: Option<WorkDiagnosticCounts>,
) -> DataFusionResult<(arrow::record_batch::RecordBatch, FusedReservation)> {
    let pool = Arc::clone(context.memory_pool());
    let attempt_cancel = crate::oracle::bindings::bindings_for_task(&context)
        .ok()
        .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()));

    crate::oracle::vortex_scan::bind_source_attempt_context(
        &spec.vortex_source,
        attempt_cancel.clone(),
        Some(Arc::clone(&pool)),
    );

    let exec_cancel = attempt_cancel
        .as_ref()
        .map_or_else(CancellationToken::new, CancellationToken::child_token);
    let _cancel_guard = CancelOnDropGuard(exec_cancel.clone());

    if exec_cancel.is_cancelled() {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let scoped_config = scoped_file_scan_config(&spec.file_scan_config, partition_filter);
    let has_files = scoped_config
        .file_groups
        .iter()
        .any(|fg| !fg.files().is_empty());

    if !has_files {
        return emit_empty_scalar_batch(&spec, &pool);
    }

    let object_store = context
        .runtime_env()
        .object_store(&spec.file_scan_config.object_store_url)?;

    let target_partitions = context.session_config().target_partitions().max(1);
    let (worker_budget, needs_partial_gate) =
        resolve_worker_budget(&spec, partition_filter, target_partitions);
    let _partial_permit = if needs_partial_gate {
        Some(
            acquire_partial_worker_permit(&partial_worker_sem, target_partitions, &exec_cancel)
                .await?,
        )
    } else {
        None
    };

    let mut scheduler_reservation =
        FusedReservation::new("FusedScalarAggregateExec[scheduler]", &pool);
    let seed_bytes = worker_budget.saturating_mul(size_of::<(usize, RunningClaim)>());
    let scheduler = Arc::new(MorselScheduler::try_new_reserved(
        scoped_config.as_ref(),
        worker_budget,
        seed_bytes,
        &mut scheduler_reservation,
    )?);

    // Collect all bounded seed claims (`W = worker_budget.min(claims)`) BEFORE
    // spawning any worker so fast workers cannot drain seeds and reduce
    // effective parallelism below `W`.
    let mut seed_claims = Vec::with_capacity(worker_budget);
    for worker_idx in 0..worker_budget {
        let Some(first_claim) = MorselScheduler::claim_for_worker(&scheduler, worker_idx) else {
            break;
        };
        seed_claims.push((worker_idx, first_claim));
    }

    let shared = Arc::new(ScalarWorkerShared {
        spec: Arc::clone(&spec),
        object_store,
        scheduler,
        cancel: exec_cancel.clone(),
        work_diag,
        pool: Arc::clone(&pool),
    });

    let mut join_set = tokio::task::JoinSet::new();
    for (worker_idx, first_claim) in seed_claims {
        join_set.spawn(run_scalar_worker(
            worker_idx,
            first_claim,
            Arc::clone(&shared),
        ));
    }

    let mut final_acc: Option<ScalarAggAccumulator> = None;
    let mut final_reservation: Option<FusedReservation> = None;

    loop {
        let next_joined = tokio::select! {
            biased;
            () = exec_cancel.cancelled() => {
                abort_and_drain(&exec_cancel, &mut join_set).await;
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            joined = join_set.join_next() => joined,
        };
        let Some(joined) = next_joined else {
            break;
        };
        let (partial, partial_reservation) = match joined {
            Ok(Ok(res)) => res,
            Ok(Err(err)) => {
                abort_and_drain(&exec_cancel, &mut join_set).await;
                return Err(err);
            }
            Err(join_err) => {
                abort_and_drain(&exec_cancel, &mut join_set).await;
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
                abort_and_drain(&exec_cancel, &mut join_set).await;
                return Err(err);
            }
            dst.merge_from(&partial);
            drop(partial);
            drop(partial_reservation);
            if let Err(err) = dst_res.sync_exact(dst.allocated_bytes()) {
                abort_and_drain(&exec_cancel, &mut join_set).await;
                return Err(err);
            }
        } else {
            final_acc = Some(partial);
            final_reservation = Some(partial_reservation);
        }
    }

    drop(shared);
    drop(scheduler_reservation);

    if let Some(acc) = final_acc {
        let (batch, output_reservation) = emit_reserved_scalar_batch(&spec, acc.states(), &pool)?;
        drop(acc);
        drop(final_reservation);
        Ok((batch, output_reservation))
    } else {
        emit_empty_scalar_batch(&spec, &pool)
    }
}

#[cfg(test)]
mod tests {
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
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjectPath;
    use object_store::{ObjectStore, ObjectStoreExt as _};
    use tokio::sync::Notify;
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

    use crate::oracle::fused::test_support::ControlledObjectStore;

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
            let store = Arc::new(ControlledObjectStore::with_overlap_barrier(
                Arc::clone(&backing) as Arc<dyn ObjectStore>,
                width,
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
                    store.peak_active() >= 2,
                    "width={width}: expected >= 2 overlapping active worker reads, got {}",
                    store.peak_active()
                );
            }
            assert_eq!(pool.reserved(), 0, "width={width}: pool must settle to 0");
        }

        // Partial mode restricted to partition 1 (2 files) with 2-worker overlap barrier
        // and full verification of all 6 Partial intermediate state columns.
        let partial_store = Arc::new(ControlledObjectStore::with_overlap_barrier(
            Arc::clone(&backing) as Arc<dyn ObjectStore>,
            2,
        ));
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
            partial_store.peak_active() >= 2,
            "Partial mode with 2 files must overlap >= 2 workers, got {}",
            partial_store.peak_active()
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
            p1_batch.get_array_memory_size(),
            "output batch reservation must remain retained while partial stream is live"
        );
        assert!(
            p1_stream.next().await.is_none(),
            "partial scalar stream must complete after single row"
        );
        assert_eq!(
            partial_pool.reserved(),
            0,
            "pool must settle to 0 after partial stream completion"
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
        let (_release_tx, release_rx) = tokio::sync::watch::channel(false);
        let hold_store = Arc::new(
            ControlledObjectStore::with_overlap_barrier(
                Arc::clone(&backing) as Arc<dyn ObjectStore>,
                1,
            )
            .with_park_gate(2, Arc::clone(&two_active), release_rx),
        );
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
        let (_fail_release_tx, fail_release_rx) = tokio::sync::watch::channel(false);
        let fail_store = Arc::new(
            ControlledObjectStore::with_overlap_barrier(backing as Arc<dyn ObjectStore>, 2)
                .with_fail_on_path(p0.to_owned())
                .with_park_gate(2, Arc::new(Notify::new()), fail_release_rx),
        );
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
            fail_store.peak_active() >= 2,
            "sibling worker must have been live concurrently"
        );
        assert_eq!(
            err_pool.reserved(),
            0,
            "abort-and-drain must settle live sibling reservation to 0"
        );
    }

    /// Verifies that `Partial` mode shares one execution-wide worker budget
    /// (`target_partitions`) across partitions rather than multiplying `P x W`,
    /// and that empty-input execution pre-admits accumulator bytes before
    /// constructing `ScalarAggAccumulator`.
    ///
    /// # Panics
    ///
    /// Panics if concurrent active reads exceed `target_partitions` or if
    /// empty-input pre-admission fails to refuse under a 1-byte pool.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn partial_mode_shares_worker_budget_and_empty_input_pre_admits() {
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

        // 4 file groups (4 Partial partitions), 2 files per group, target_partitions = 2.
        // Without a shared budget, 4 partitions x 2 workers = 8 concurrent workers.
        // With the shared execution-wide semaphore, peak active must stay <= 2.
        let mut groups = Vec::new();
        for g in 0..4_usize {
            let mut g_files = Vec::new();
            for f in 0..2_usize {
                let (raw, _, _, _) = make_test_vortex_bytes(tenant, &schema, 1, 512);
                let path = format!("tenant/budget_g{g}_f{f}.vortex");
                backing
                    .put(&ObjectPath::from(path.as_str()), raw.clone().into())
                    .await
                    .expect("put file");
                g_files.push(PartitionedFile::new(path, raw.len() as u64));
            }
            groups.push(FileGroup::new(g_files));
        }

        let store = Arc::new(ControlledObjectStore::with_overlap_barrier(
            Arc::clone(&backing) as Arc<dyn ObjectStore>,
            1,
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
                .with_session_config(SessionConfig::new().with_target_partitions(2))
                .with_runtime(runtime_env),
        );
        let exec = build_scalar_exec(Arc::clone(&schema), groups, AggregateOutputMode::Partial);
        let batches = collect(exec as Arc<dyn ExecutionPlan>, task_ctx)
            .await
            .expect("partial collect");
        assert_eq!(batches.len(), 4);
        assert!(
            store.peak_active() <= 2,
            "Partial mode must not exceed target_partitions=2 concurrent workers, observed peak_active={}",
            store.peak_active()
        );
        assert_eq!(pool.reserved(), 0);

        // Empty-input pre-admission must refuse before constructing ScalarAggAccumulator
        // under a 1-byte pool and settle to 0.
        let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1));
        let tiny_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&tiny_pool))
                .build()
                .expect("tiny runtime env"),
        );
        let tiny_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(1))
                .with_runtime(tiny_env),
        );
        let empty_exec = build_scalar_exec(schema, vec![], AggregateOutputMode::Single);
        let err = collect(empty_exec as Arc<dyn ExecutionPlan>, tiny_ctx)
            .await
            .expect_err("1-byte pool must refuse empty-input accumulator pre-admission");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
        assert_eq!(tiny_pool.reserved(), 0);
    }

    /// Proves through the real [`FusedScalarAggregateExec`] production path
    /// that uncompressed host-resident nullable `Primitive` `Int64` Vortex
    /// files never allocate `PrimitiveTileScratch<i64>` (`19,456` B): worker
    /// peak memory on [`crate::oracle::fused::test_support::PeakTrackingPool`]
    /// stays strictly below `size_of::<PrimitiveTileScratch<i64>>()`, settles
    /// to `0`, reports `prepared_tiles_consumed >= 2` with
    /// `generic_decode_spans == 0`, and produces exact `COUNT`/`SUM`/`MIN`/
    /// `MAX` plus bit-exact `AVG` (`to_bits()`) on a rounding- and
    /// cancellation-sensitive (`+/-2^54`) mixed-validity fixture.
    ///
    /// # Panics
    ///
    /// Panics if tile scratch is eagerly allocated, metrics deviate, or any
    /// aggregate disagrees with expected values.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn production_scalar_exec_uncompressed_primitive_avoids_tile_scratch_allocation() {
        use arrow::array::Float64Array as ArrowFloat64Array;
        use vortex::array::IntoArray as _;
        use vortex::encodings::fastlanes::{FL_CHUNK_SIZE, PrimitiveTileScratch};
        use vortex::file::{WriteOptionsSessionExt as _, WriteStrategyBuilder};

        use crate::oracle::fused::test_support::PeakTrackingPool;

        let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let schema = Arc::new(Schema::new(vec![Field::new("val", DataType::Int64, true)]));

        // Build a 1,500-row uncompressed Vortex file containing a nullable
        // host-resident `Primitive` Int64 column (crossing 2 1,024-row tiles)
        // with alternating +/-2^54 cancellation pairs and mixed nulls so both
        // the zero-copy borrowed-slice path and 64-bit word popcount/CTZ
        // kernels are exercised end-to-end with bit-exact AVG parity.
        let big = 1_i64 << 54;
        let opts: Vec<Option<i64>> = (0..1_500_usize)
            .map(|i| {
                let valid = !(i / 4).is_multiple_of(5);
                valid.then(|| {
                    let sign = if (i / 4).is_multiple_of(2) { 1 } else { -1 };
                    match i % 4 {
                        0 => sign * big,
                        1 => i64::try_from(i * 3 + 1).expect("fits"),
                        2 => -sign * big,
                        _ => -i64::try_from(i % 7).expect("fits") + 2,
                    }
                })
            })
            .collect();
        let expected_cnt = i64::try_from(opts.iter().flatten().count()).expect("fits");
        let expected_sum: i64 = opts
            .iter()
            .flatten()
            .copied()
            .fold(0_i64, i64::wrapping_add);
        let expected_min = opts.iter().flatten().copied().min().expect("non-empty");
        let expected_max = opts.iter().flatten().copied().max().expect("non-empty");
        let expected_fp_sum: f64 = opts
            .chunks(FL_CHUNK_SIZE)
            .map(|chunk| {
                arrow::compute::sum(&ArrowFloat64Array::from(
                    chunk
                        .iter()
                        .map(|opt| opt.map(|v| v as f64))
                        .collect::<Vec<_>>(),
                ))
                .unwrap_or(0.0)
            })
            .sum();
        let expected_avg = expected_fp_sum / (expected_cnt as f64);

        let prim = vortex::array::arrays::PrimitiveArray::from_option_iter(opts.iter().copied());
        let struct_arr = vortex::array::arrays::StructArray::try_new(
            vortex::dtype::FieldNames::from(["val"]),
            vec![prim.into_array()],
            opts.len(),
            vortex::array::validity::Validity::NonNullable,
        )
        .expect("struct array");
        let vx_session = oracle_vortex_session();
        let strategy = WriteStrategyBuilder::from_session(&vx_session)
            .with_btrblocks_builder(vortex::compressor::BtrBlocksCompressorBuilder::empty())
            .build();
        let mut raw = Vec::new();
        vx_session
            .write_options()
            .with_strategy(strategy)
            .write(&mut raw, struct_arr.into_array().to_array_stream())
            .await
            .expect("write uncompressed primitive vortex file");

        let backing = Arc::new(InMemory::new());
        let path = "tenant/uncompressed_i64.vortex";
        backing
            .put(&ObjectPath::from(path), raw.clone().into())
            .await
            .expect("put file");

        let inner_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let pool = Arc::new(PeakTrackingPool::new(inner_pool));
        let pool_dyn: Arc<dyn MemoryPool> = pool.clone();
        let runtime_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool_dyn))
                .build()
                .expect("runtime env"),
        );
        runtime_env.register_object_store(
            ObjectStoreUrl::parse("memory://scalar-test")
                .expect("url")
                .as_ref(),
            backing as Arc<dyn ObjectStore>,
        );
        let task_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(1))
                .with_runtime(runtime_env),
        );

        let aggs = vec![
            ScalarAggKind::Count {
                col_idx: 0,
                input_type: DataType::Int64,
            },
            ScalarAggKind::Sum {
                col_idx: 0,
                input_type: DataType::Int64,
                output_type: DataType::Int64,
                input_nullable: true,
            },
            ScalarAggKind::Avg {
                col_idx: 0,
                input_type: DataType::Int64,
                input_nullable: true,
            },
            ScalarAggKind::Min {
                col_idx: 0,
                data_type: DataType::Int64,
                input_nullable: true,
            },
            ScalarAggKind::Max {
                col_idx: 0,
                data_type: DataType::Int64,
                input_nullable: true,
            },
        ];
        let output_schema = Arc::new(Schema::new(vec![
            Field::new("cnt", DataType::Int64, false),
            Field::new("sum_v", DataType::Int64, true),
            Field::new("avg_v", DataType::Float64, true),
            Field::new("min_v", DataType::Int64, true),
            Field::new("max_v", DataType::Int64, true),
        ]));
        let vortex_source = Arc::new(
            VortexSource::new(Arc::clone(&schema).into(), oracle_vortex_session())
                .with_options(VortexTableOptions::default()),
        );
        let file_scan_config = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://scalar-test").expect("url"),
            Arc::clone(&vortex_source)
                as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file_groups(vec![FileGroup::new(vec![PartitionedFile::new(
            path,
            raw.len() as u64,
        )])])
        .build();
        let exec = Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
            file_scan_config,
            vortex_source,
            aggs,
            needed_scan_cols: vec![0],
            col_to_aggs: vec![vec![0, 1, 2, 3, 4]],
            output_schema,
            output_mode: AggregateOutputMode::Single,
            has_filter: false,
        }));

        let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, task_ctx)
            .await
            .expect("collect uncompressed primitive scalar exec");
        assert_eq!(batches.len(), 1);
        let rb = &batches[0];
        assert_eq!(
            rb.column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("cnt")
                .value(0),
            expected_cnt
        );
        assert_eq!(
            rb.column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("sum")
                .value(0),
            expected_sum
        );
        let got_avg = rb
            .column(2)
            .as_any()
            .downcast_ref::<ArrowFloat64Array>()
            .expect("avg")
            .value(0);
        assert_eq!(
            got_avg.to_bits(),
            expected_avg.to_bits(),
            "production AVG must match bit-exact 4-lane reference: got={got_avg} expected={expected_avg}"
        );
        assert_eq!(
            rb.column(3)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("min")
                .value(0),
            expected_min
        );
        assert_eq!(
            rb.column(4)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("max")
                .value(0),
            expected_max
        );

        let metrics = exec.metrics().expect("metrics");
        assert!(
            metrics
                .sum_by_name(PREPARED_TILES_CONSUMED_METRIC)
                .map_or(0, |v| v.as_usize())
                >= 2,
            "expected >= 2 borrowed primitive tiles consumed"
        );
        assert_eq!(
            metrics
                .sum_by_name(GENERIC_DECODE_SPANS_METRIC)
                .map_or(0, |v| v.as_usize()),
            0,
            "uncompressed primitive must not fall back to generic Arrow decode"
        );
        assert!(
            pool.peak_reserved() < size_of::<PrimitiveTileScratch<i64>>(),
            "production FusedScalarAggregateExec must NOT allocate PrimitiveTileScratch<i64> ({} B) for uncompressed primitive input; observed peak_reserved={} B",
            size_of::<PrimitiveTileScratch<i64>>(),
            pool.peak_reserved()
        );
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies both G1/G2 closeout memory invariants on
    /// [`FusedScalarAggregateExec`]:
    ///
    /// 1. Scheduling vectors (`MorselScheduler` `segments`, `slots`, and
    ///    `seed_claims`) are pre-admitted against [`FusedReservation`] BEFORE
    ///    allocation so a tight pool rejects large file-group scheduling
    ///    cleanly with [`DataFusionError::ResourcesExhausted`] and settles to
    ///    zero.
    /// 2. The emitted single-row output [`RecordBatch`] reservation stays
    ///    retained across yielding the batch until stream completion (`None`)
    ///    or early stream drop (for both non-empty and empty-input scans).
    ///
    /// # Panics
    ///
    /// Panics if tight scheduling OOM fails to reject, if output reservation
    /// drops before stream completion/drop, or if pool does not settle to zero.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scalar_exec_pre_admits_scheduler_and_retains_emitted_output_reservation() {
        let tenant = DataTenantId::new_v7();
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "wyrd_ingested_at",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("val", DataType::Int8, false),
        ]));

        // 1. Scheduling pre-admission OOM: size the tight pool strictly above
        //    the worker's 4 KiB scratch floor (`MIN_SCRATCH_RESERVATION_BYTES`)
        //    and 1 byte below `MorselScheduler` + seed admission so scheduling
        //    pre-admission itself fails before any worker starts.
        let many_files: Vec<PartitionedFile> = (0..128_usize)
            .map(|i| PartitionedFile::new(format!("tenant/oom_sched_{i:03}.vortex"), 16 * 1024))
            .collect();
        let sched_exec = build_scalar_exec(
            Arc::clone(&schema),
            vec![FileGroup::new(many_files)],
            AggregateOutputMode::Single,
        );
        let sched_needed = MorselScheduler::estimated_bytes(&sched_exec.spec.file_scan_config, 8)
            .saturating_add(8_usize.saturating_mul(size_of::<(usize, RunningClaim)>()));
        assert!(
            sched_needed > MIN_SCRATCH_RESERVATION_BYTES,
            "scheduler footprint ({sched_needed} B) must exceed worker scratch floor ({MIN_SCRATCH_RESERVATION_BYTES} B)"
        );
        let store = Arc::new(InMemory::new());
        let tight_sched_pool: Arc<dyn MemoryPool> =
            Arc::new(GreedyMemoryPool::new(sched_needed.saturating_sub(1)));
        let tight_sched_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&tight_sched_pool))
                .build()
                .expect("tight sched runtime env"),
        );
        tight_sched_env.register_object_store(
            ObjectStoreUrl::parse("memory://scalar-test")
                .expect("url")
                .as_ref(),
            Arc::clone(&store) as Arc<dyn ObjectStore>,
        );
        let tight_sched_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(8))
                .with_runtime(tight_sched_env),
        );
        let err = collect(sched_exec as Arc<dyn ExecutionPlan>, tight_sched_ctx)
            .await
            .expect_err("tight pool must reject MorselScheduler scheduling allocation");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted from scheduler pre-admission, got {err:?}"
        );
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("FusedScalarAggregateExec[scheduler]"),
            "expected ResourcesExhausted from FusedScalarAggregateExec[scheduler], got: {err_msg}"
        );
        assert!(
            !err_msg.contains("FusedScalarAggregateExec[worker:"),
            "scheduler pre-admission must fail before worker startup, got: {err_msg}"
        );
        assert_eq!(tight_sched_pool.reserved(), 0);

        // 2. Non-empty output reservation retained until early stream drop.
        let (raw, _, _, _) = make_test_vortex_bytes(tenant, &schema, 5, 512);
        let path = "tenant/output_retain.vortex";
        store
            .put(&ObjectPath::from(path), raw.clone().into())
            .await
            .expect("put file");
        let retain_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let retain_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&retain_pool))
                .build()
                .expect("retain runtime env"),
        );
        retain_env.register_object_store(
            ObjectStoreUrl::parse("memory://scalar-test")
                .expect("url")
                .as_ref(),
            Arc::clone(&store) as Arc<dyn ObjectStore>,
        );
        let retain_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(1))
                .with_runtime(Arc::clone(&retain_env)),
        );
        let retain_exec = build_scalar_exec(
            Arc::clone(&schema),
            vec![FileGroup::new(vec![PartitionedFile::new(
                path,
                raw.len() as u64,
            )])],
            AggregateOutputMode::Single,
        );
        let mut stream = retain_exec
            .execute(0, Arc::clone(&retain_ctx))
            .expect("execute");
        let batch = stream
            .next()
            .await
            .expect("yields single row")
            .expect("batch ok");
        let expected_out_bytes = batch.get_array_memory_size();
        assert!(expected_out_bytes > 0);
        assert_eq!(
            retain_pool.reserved(),
            expected_out_bytes,
            "emitted batch reservation must stay held while stream is alive"
        );
        drop(stream);
        assert_eq!(
            retain_pool.reserved(),
            0,
            "dropping stream after yielding batch must settle output reservation to 0"
        );

        // 3. Empty-input output reservation retained until stream completion.
        let empty_exec = build_scalar_exec(schema, vec![], AggregateOutputMode::Single);
        let mut empty_stream = empty_exec.execute(0, retain_ctx).expect("execute empty");
        let empty_batch = empty_stream
            .next()
            .await
            .expect("yields empty-input row")
            .expect("empty batch ok");
        let expected_empty_bytes = empty_batch.get_array_memory_size();
        assert!(expected_empty_bytes > 0);
        assert_eq!(
            retain_pool.reserved(),
            expected_empty_bytes,
            "empty-input output batch reservation must stay held until stream completion"
        );
        assert!(empty_stream.next().await.is_none());
        assert_eq!(
            retain_pool.reserved(),
            0,
            "completing empty-input stream must settle output reservation to 0"
        );
    }

    /// Proves that dropping an active [`FusedScalarAggregateExec`] stream
    /// directly — WITHOUT cancelling an external parent [`CancellationToken`]
    /// and with [`ControlledObjectStore`]'s park gate left CLOSED — aborts all
    /// parked in-flight workers and settles all governed memory reservations to
    /// `0`.
    ///
    /// # Panics
    ///
    /// Panics if workers fail to overlap at the barrier/gate with live memory
    /// charges, if dropping the stream fails to abort workers while the gate
    /// remains closed, or if memory does not settle to zero.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn active_stream_drop_aborts_parked_workers_and_settles_memory_to_zero() {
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
        let p0 = "tenant/drop_live_0.vortex";
        let p1 = "tenant/drop_live_1.vortex";
        backing
            .put(&ObjectPath::from(p0), raw0.clone().into())
            .await
            .expect("put p0");
        backing
            .put(&ObjectPath::from(p1), raw1.clone().into())
            .await
            .expect("put p1");

        let two_parked = Arc::new(Notify::new());
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        let hold_store = Arc::new(
            ControlledObjectStore::with_overlap_barrier(
                Arc::clone(&backing) as Arc<dyn ObjectStore>,
                2,
            )
            .with_park_gate(2, Arc::clone(&two_parked), release_rx),
        );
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
            Arc::clone(&hold_store) as Arc<dyn ObjectStore>,
        );
        // Plain TaskContext with NO external parent CancellationToken bound.
        let ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(2))
                .with_runtime(runtime_env),
        );
        let exec = build_scalar_exec(
            schema,
            vec![FileGroup::new(vec![
                PartitionedFile::new(p0, raw0.len() as u64),
                PartitionedFile::new(p1, raw1.len() as u64),
            ])],
            AggregateOutputMode::Single,
        );

        let mut stream = exec.execute(0, ctx).expect("execute");
        {
            let notified = two_parked.notified();
            tokio::pin!(notified);
            let next_fut = stream.next();
            tokio::pin!(next_fut);
            tokio::select! {
                biased;
                res = tokio::time::timeout(Duration::from_secs(5), &mut notified) => {
                    res.expect("two workers must pass barrier and park at closed gate");
                }
                item = &mut next_fut => {
                    panic!("stream resolved unexpectedly while park gate remained closed: {item:?}");
                }
            }
        }

        assert!(
            hold_store.peak_active() >= 2,
            "two workers must have overlapped at the barrier, got peak_active={}",
            hold_store.peak_active()
        );
        assert_eq!(
            hold_store.current_active(),
            2,
            "both workers must still be parked inside ControlledObjectStore before drop(stream)"
        );
        assert!(
            pool.reserved() >= 2 * MIN_SCRATCH_RESERVATION_BYTES,
            "both parked workers must hold live memory reservations before drop(stream), got {} B",
            pool.reserved()
        );

        // Drop the active stream directly with the park gate still CLOSED and
        // no external parent token cancellation.
        drop(stream);

        let settled = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if hold_store.current_active() == 0 && pool.reserved() == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(
            settled.is_ok(),
            "active stream drop must abort parked workers and settle memory to 0 without opening gate (active={}, reserved={})",
            hold_store.current_active(),
            pool.reserved()
        );
        assert_eq!(hold_store.current_active(), 0);
        assert_eq!(pool.reserved(), 0);

        // Keep `release_tx` alive past teardown assertions so the park gate
        // remained closed the entire time.
        drop(release_tx);
    }
}
