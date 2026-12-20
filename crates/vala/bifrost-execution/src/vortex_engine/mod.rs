//! Clean orthogonal OLAP aggregation engine over raw Vortex scans.
//!
//! [`VortexAggregateExec`] replaces combinatorial key/aggregate specialization
//! with orthogonal composition across:
//! - [`morsel::MorselScheduler`]: work-stealing contiguous-morsel scheduling
//!   across `W = target_partitions` pinned workers (zero cross-thread batch
//!   bouncing).
//! - [`vector::peel_scan_batch`]: single-boundary common-refinement peeling of
//!   `vortex.chunked` and `vortex.slice` via `(offset, len)` windows, unwrapping
//!   `vortex.shared` and `vortex.ext` on dictionary and primitive arrays.
//! - [`key_layout::KeyLayout`]: 7 width-driven physical key layouts (`Empty`,
//!   `FixedU32`, `FixedU64`, `FixedU128`, `GermanStr`, `FixedPlusStr`,
//!   `RowBytes`).
//! - [`agg_state::AggKind`]: composable accumulators supporting both
//!   [`AggregateOutputMode::Final`] (local coordinator) and
//!   [`AggregateOutputMode::Partial`] (distributed follower pods), plus SoA
//!   native-width [`agg_state::TypedScatterCol`].
//! - [`ingest`] & [`merge`]: runtime-partitioned cache-aware radix aggregation
//!   (sized by [`crate::hash_partition::PartitionPlan`]) with
//!   stream-freeing and end-to-end `MemoryPool` accounting across both stages.

#[cfg(feature = "test-support")]
pub mod agg_state;
#[cfg(not(feature = "test-support"))]
pub(crate) mod agg_state;
pub mod dict_eval;
pub(crate) mod engine_exec;
pub mod german_str;
pub(crate) mod having;
#[cfg(feature = "test-support")]
pub mod ingest;
#[cfg(not(feature = "test-support"))]
pub(crate) mod ingest;
#[cfg(feature = "test-support")]
pub mod key_layout;
#[cfg(not(feature = "test-support"))]
pub(crate) mod key_layout;
pub(crate) mod memory;
#[cfg(test)]
mod memory_contract_tests;
pub(crate) mod merge;
pub mod morsel;
pub(crate) mod output;
#[cfg(feature = "test-support")]
pub mod partitions;
#[cfg(not(feature = "test-support"))]
pub(crate) mod partitions;
pub(crate) mod planner;
#[cfg(test)]
mod tests;
pub(crate) mod top_k;
pub(crate) mod unordered_limit;
pub(crate) mod vector;

use std::fmt::{self, Debug, Formatter};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use arrow::datatypes::SchemaRef;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::common::runtime::SpawnedTask;
use datafusion::common::tree_node::TreeNodeRecursion;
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
use tokio::sync::OnceCell;
use vortex::array::VortexSessionExecute as _;
use vortex_datafusion::VortexSource;

use self::agg_state::{AccSlot, AggKind, AggregateOutputMode, ScatterSpec};
use self::dict_eval::{
    ComputedColSpec, DictEvalCache, DictEvalCtx, SharedDictEvalRegistry, materialize_computed_cols,
};
use self::german_str::{SharedBorrowedDictRegistry, StrArena, StrOutputDecoder, StrStore};
use self::having::HavingPredicate;
pub(crate) use self::ingest::create_worker_execution_session;
use self::ingest::{FixedPlusStrLane, SegmentScratchBufs, WorkerKeyState, WorkerState};
use self::key_layout::{CompactFixed64StrKey, GroupKey, KeyLayout};
use self::memory::{IngestReservationPool, TrackedReservation};
use self::merge::{MergeRunRequest, aggregate_output_partition_with_cancel};
use self::morsel::{MorselScheduler, file_scanned_bytes};
use self::partitions::{
    FixedPlusStrPartitions, IngestOutput, IngestPartitions, PartitionInput, PartitionSlot,
};
use self::top_k::TopKSpec;
use self::unordered_limit::{PilotContext, run_unordered_limit_pilot};
use self::vector::{DictValuesCache, WorkerScratch, peel_scan_batch};
use crate::diagnostics::{
    BYTES_READ_METRIC, DICT_SLICES_MATERIALIZED_METRIC, FILES_OPENED_METRIC,
    FULL_STRING_FALLBACK_ROWS_METRIC, GENERIC_DECODE_SPANS_METRIC, HASHES_COMPUTED_METRIC,
    INGEST_NS_METRIC, MERGE_NS_METRIC, SCANS_BUILT_METRIC, SEGMENTS_SCANNED_METRIC,
    work_diagnostics_enabled,
};
use crate::fused::memory::FusedReservation;
use crate::hash_partition::{PartitionPlan, T1_DEFAULT_BYTES};
use crate::storage::dictionary::hash::BYTE_HASHER_SEED;
use crate::vortex_scan::prepared_lanes::df_vortex_err;

#[cfg(test)]
pub(crate) use crate::fused::fuse_vortex_plans;

/// Cloneable error wrapper for sharing ingest failures across output partitions
/// through [`tokio::sync::OnceCell`].
#[derive(Clone, Debug)]
pub(super) enum IngestError {
    /// Memory pool reservation limit exceeded during ingest.
    ResourcesExhausted(String),
    /// Internal execution failure during ingest.
    Execution(String),
    /// Shared original [`DataFusionError`] preserving error chain.
    Shared(Arc<DataFusionError>),
}

impl IngestError {
    /// Converts a [`DataFusionError`] into a cloneable [`IngestError`],
    /// preserving the originating error variant and chain (such as
    /// [`DataFusionError::ResourcesExhausted`] or
    /// [`DataFusionError::External`] tenant-invariant failures).
    fn from_df(err: DataFusionError) -> Self {
        match err {
            DataFusionError::ResourcesExhausted(msg) => Self::ResourcesExhausted(msg),
            DataFusionError::Execution(msg) => Self::Execution(msg),
            DataFusionError::Shared(err) => Self::Shared(err),
            other => Self::Shared(Arc::new(other)),
        }
    }

    /// Converts this [`IngestError`] back into a [`DataFusionError`].
    fn into_df(self) -> DataFusionError {
        match self {
            Self::ResourcesExhausted(msg) => DataFusionError::ResourcesExhausted(msg),
            Self::Execution(msg) => DataFusionError::Execution(msg),
            Self::Shared(err) => DataFusionError::Shared(err),
        }
    }
}

/// Immutable physical specification of one [`VortexAggregateExec`] node.
#[derive(Clone)]
pub(crate) struct VortexAggregateSpec {
    /// Underlying file scan configuration.
    pub(crate) file_scan_config: FileScanConfig,
    /// Underlying Vortex file source.
    pub(crate) vortex_source: Arc<VortexSource>,
    /// Scan column indices projected for keys and aggregate inputs.
    pub(crate) needed_scan_cols: Vec<usize>,
    /// Computed columns materialized onto `DecodedSegment::columns[needed_scan_cols.len()..]`.
    pub(crate) computed_cols: Vec<ComputedColSpec>,
    /// Orthogonal physical key layout.
    pub(crate) layout: KeyLayout,
    /// Composable aggregate operations.
    pub(crate) aggs: Vec<AggKind>,
    /// Deduplicated SoA scatter specification.
    pub(crate) scatter_spec: ScatterSpec,
    /// `Final` (local coordinator) or `Partial` (distributed follower) output schema mode.
    pub(crate) output_mode: AggregateOutputMode,
    /// Pushed-down `HAVING` predicates evaluated before Top-K and key decoding.
    pub(crate) having: Vec<HavingPredicate>,
    /// Optional local Top-K specification pushed from `SortExec(fetch=K)`.
    pub(crate) top_k: Option<TopKSpec>,
    /// Optional unordered `LIMIT K` semi-join target.
    pub(crate) unordered_limit: Option<usize>,
    /// Number of output partitions.
    pub(crate) output_partitions: usize,
    /// Output `RecordBatch` schema.
    pub(crate) output_schema: SchemaRef,
}

/// Marks every [`ComputedColSpec`] referenced as a GROUP BY key column in
/// `spec.layout` so dictionary-lifted key evaluation enables automatic
/// low-cardinality compaction.
fn mark_group_key_computed_cols(spec: &mut VortexAggregateSpec) {
    let base = spec.needed_scan_cols.len();
    let mut mark = |proj_col: usize| {
        if let Some(comp_idx) = proj_col.checked_sub(base)
            && let Some(cc) = spec.computed_cols.get_mut(comp_idx)
        {
            cc.is_group_key = true;
        }
    };
    match &spec.layout {
        KeyLayout::Empty => {}
        KeyLayout::FixedU32(s) | KeyLayout::FixedU64(s) | KeyLayout::FixedU128(s) => {
            for col in &s.cols {
                mark(col.proj_col);
            }
        }
        KeyLayout::GermanStr(s) => {
            mark(s.proj_col);
        }
        KeyLayout::FixedPlusStr(s) => {
            for col in &s.fixed_schema.cols {
                mark(col.proj_col);
            }
            mark(s.str_col.proj_col);
        }
        KeyLayout::RowBytes(s) => {
            for &proj_col in &s.proj_cols {
                mark(proj_col);
            }
        }
    }
}

/// Fused orthogonal physical aggregation operator over [`VortexSource`].
///
/// Supports both [`AggregateOutputMode::Final`] (local coordinator) and
/// [`AggregateOutputMode::Partial`] (distributed follower pods).
pub struct VortexAggregateExec {
    /// Immutable physical aggregation specification.
    spec: Arc<VortexAggregateSpec>,
    /// DataFusion physical plan properties (output schema, partitioning, emission).
    properties: Arc<PlanProperties>,
    /// Per-partition execution metrics set.
    metrics: ExecutionPlanMetricsSet,
    /// Records cancellation even when ingest has yet to publish its grant.
    aborted: Arc<AtomicBool>,
    /// Originating execution error recorded on abort, preserved for unstarted siblings.
    abort_error: Arc<OnceLock<IngestError>>,
    /// Output partitions yet to retire in this execution.
    remaining: Arc<AtomicUsize>,
    /// Shared once-cell executing the ingest stage once across all output partitions.
    ingest: SharedIngest,
    /// Shared Phase-1 engine ingest state for eligible Wave 2 execution paths.
    engine_ingest: engine_exec::SharedEngineIngest,
}

/// A cancelled execution relinquishes the plan's reference while active folds
/// retain their own input until they unwind.
type SharedIngest = Arc<OnceCell<Mutex<Result<Arc<IngestOutput>, IngestError>>>>;

/// Releases unstarted owners even when a stream is never polled.
struct MergeStreamDropGuard {
    /// Published ingest, shared with every sibling.
    ingest: SharedIngest,
    /// Cancellation visible to the ingest initializer.
    aborted: Arc<AtomicBool>,
    /// Originating execution error recorded on abort, preserved for unstarted siblings.
    abort_error: Arc<OnceLock<IngestError>>,
    /// Output partitions yet to retire in this execution.
    remaining: Arc<AtomicUsize>,
}

impl MergeStreamDropGuard {
    /// Records the first execution failure and releases cached ingest state
    /// so unstarted siblings observe the originating error while reservations
    /// settle to zero.
    fn abort(&self, err: IngestError) {
        let _ = self.abort_error.set(err);
        self.aborted.store(true, Ordering::Release);
        fence(Ordering::SeqCst);
        let preserved = self
            .abort_error
            .get()
            .cloned()
            .unwrap_or_else(|| IngestError::Execution("query cancelled".to_owned()));
        self.release(preserved);
    }

    /// Records the first [`DataFusionError`] failure, aborts sibling streams
    /// with the preserved error, and returns the originating error.
    fn abort_df(&self, err: DataFusionError) -> DataFusionError {
        let abort_err = IngestError::from_df(err);
        self.abort(abort_err.clone());
        abort_err.into_df()
    }

    /// Returns the recorded abort error when this execution has been aborted.
    fn abort_error(&self) -> Option<DataFusionError> {
        self.abort_error.get().cloned().map(IngestError::into_df)
    }

    /// Release the plan's grant while active folds retain their own references.
    fn release(&self, err: IngestError) {
        if let Some(cell) = self.ingest.get() {
            *cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Err(err);
        }
    }
}

impl Drop for MergeStreamDropGuard {
    /// EOF and early consumer drop both retire just this output.
    fn drop(&mut self) {
        if self.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            let err =
                self.abort_error.get().cloned().unwrap_or_else(|| {
                    IngestError::Execution("output already consumed".to_owned())
                });
            self.release(err);
        }
    }
}

impl VortexAggregateExec {
    /// Constructs a new [`VortexAggregateExec`] from `spec`.
    #[must_use]
    pub(crate) fn from_spec(mut spec: VortexAggregateSpec) -> Self {
        mark_group_key_computed_cols(&mut spec);
        let output_partitions = spec.output_partitions.max(1);
        let properties = Arc::new(PlanProperties::new(
            EquivalenceProperties::new(Arc::clone(&spec.output_schema)),
            Partitioning::UnknownPartitioning(output_partitions),
            EmissionType::Final,
            Boundedness::Bounded,
        ));
        Self {
            spec: Arc::new(VortexAggregateSpec {
                output_partitions,
                ..spec
            }),
            properties,
            metrics: ExecutionPlanMetricsSet::new(),
            aborted: Arc::new(AtomicBool::new(false)),
            abort_error: Arc::new(OnceLock::new()),
            remaining: Arc::new(AtomicUsize::new(output_partitions)),
            ingest: Arc::new(OnceCell::new()),
            engine_ingest: Arc::new(OnceCell::new()),
        }
    }

    /// Returns the underlying [`FileScanConfig`] for Oracle's `OracleQueryScanStats`.
    #[inline]
    pub fn file_scan_config(&self) -> &FileScanConfig {
        &self.spec.file_scan_config
    }

    /// Returns the underlying [`VortexSource`] for physical-plan cache
    /// inspection and in-memory rebinding.
    #[inline]
    pub fn vortex_source(&self) -> &VortexSource {
        self.spec.vortex_source.as_ref()
    }

    /// Returns the operator's physical key layout is empty (single-batch scalar aggregate).
    #[inline]
    pub fn is_scalar_aggregate(&self) -> bool {
        matches!(self.spec.layout, KeyLayout::Empty)
    }

    /// Rebinds this fused operator for a fresh query execution with a newly
    /// bound tenant [`VortexSource`], fresh metrics, and an empty ingest cell.
    #[must_use]
    pub fn rebind_vortex_source(&self, bound: Arc<VortexSource>) -> Arc<Self> {
        let mut spec = (*self.spec).clone();
        spec.file_scan_config.file_source =
            Arc::clone(&bound) as Arc<dyn datafusion::datasource::physical_plan::FileSource>;
        spec.vortex_source = bound;
        Arc::new(Self {
            spec: Arc::new(spec),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            aborted: Arc::new(AtomicBool::new(false)),
            abort_error: Arc::new(OnceLock::new()),
            remaining: Arc::new(AtomicUsize::new(self.spec.output_partitions)),
            ingest: Arc::new(OnceCell::new()),
            engine_ingest: Arc::new(OnceCell::new()),
        })
    }

    /// Executes the ingest stage once across `W = target_partitions` work-stealing workers.
    /// Admits one shared merge grant after the physical runs are known and
    /// releases pending owners if a sibling already abandoned the execution.
    ///
    /// # Errors
    ///
    /// Reports scan, worker, dictionary finalization or memory admission failures.
    ///
    /// # Panics
    ///
    /// Panics if worker identifiers exceed the ingest layout's representable range.
    async fn run_ingest(
        spec: Arc<VortexAggregateSpec>,
        context: Arc<TaskContext>,
        metrics: ExecutionPlanMetricsSet,
        aborted: &AtomicBool,
    ) -> Result<Arc<IngestOutput>, IngestError> {
        let diag_timings = work_diagnostics_enabled();
        let ingest_start = diag_timings.then(Instant::now);
        let ingest_metrics = IngestMetrics::new(&metrics, diag_timings);

        let setup = IngestSetup::prepare(
            Arc::clone(&spec),
            &context,
            ingest_metrics.full_string_fallback_rows.clone(),
        )?;

        // Optional adaptive semi-join pilot for unordered LIMIT K.
        let (locked_keys, replay, mut remainder) =
            setup.run_optional_pilot(&context, &ingest_metrics).await?;

        // Short-circuit `LIMIT 0` without spawning any scan workers.
        if let Some(locked) = &locked_keys
            && matches!(locked.as_ref(), unordered_limit::LockedKeys::Empty)
        {
            return finish_empty_locked_ingest(
                setup,
                replay,
                Arc::clone(locked),
                &context,
                aborted,
            );
        }

        let (query_depot, query_pool) =
            crate::resources::memory::RegionDepot::for_pool(Arc::clone(context.memory_pool()));
        let worker_reservations =
            IngestReservationPool::with_capacity(&query_pool, setup.worker_count)
                .map_err(IngestError::from_df)?;
        let shared_worker = Arc::new(IngestWorkerShared {
            spec: Arc::clone(&setup.spec),
            scheduler: Arc::clone(&setup.scheduler),
            object_store: Arc::clone(&setup.object_store),
            shared_dicts: Arc::clone(&setup.shared_dicts),
            shared_eval: Arc::clone(&setup.shared_eval),
            locked_keys: locked_keys.clone(),
            query_pool,
            query_depot,
            disk_manager: Arc::clone(&setup.disk_manager),
            attempt_cancel: setup.attempt_cancel.clone(),
            vx_session: setup.vx_session.clone(),
            partition_plan: setup.partition_plan,
            worker_est_groups: setup.worker_est_groups,
            metrics: ingest_metrics.clone(),
        });

        let mut handles = Vec::with_capacity(setup.worker_count);
        for worker_idx in 0..setup.worker_count {
            let shared = Arc::clone(&shared_worker);
            let replay_w = replay.clone();
            let tail = remainder.take();
            handles.push(SpawnedTask::spawn(async move {
                run_ingest_worker(worker_idx, shared, replay_w, tail).await
            }));
        }

        drop(replay);
        let collected = collect_worker_outputs(
            handles,
            worker_reservations,
            ingest_start,
            ingest_metrics.ingest_ns,
        )
        .await?;
        // All replayed pilot batches, scheduler state, and shared dict-eval
        // caches are no longer needed after Phase 1 ingest completes; drop them
        // before Phase 2 merge so their memory reservations are returned to the
        // pool immediately.
        drop(shared_worker);
        let IngestSetup {
            spec,
            partition_plan,
            scheduler,
            scheduler_res,
            shared_dicts,
            shared_eval,
            ..
        } = setup;
        drop(scheduler);
        drop(scheduler_res);
        drop(shared_eval);

        finalize_ingest_output(
            spec,
            &context,
            aborted,
            partition_plan,
            shared_dicts,
            locked_keys,
            collected,
        )
        .await
    }
}

/// Shared replay prefix buffered by the unordered `LIMIT K` pilot.
type PilotReplayPrefix = Arc<(
    Mutex<std::vec::IntoIter<vortex_datafusion::VortexScanBatch>>,
    TrackedReservation,
)>;

/// Optional unread stream remainder handed from the pilot to worker 0.
type PilotRemainder = Option<
    futures_util::stream::BoxStream<'static, DataFusionResult<vortex_datafusion::VortexScanBatch>>,
>;

/// Awaits all spawned Phase-1 workers and gathers their states, arenas, and
/// reservations into [`CollectedWorkers`].
///
/// # Errors
///
/// Propagates task join or worker execution errors.
async fn collect_worker_outputs(
    handles: Vec<SpawnedTask<Result<IngestWorkerOutput, IngestError>>>,
    mut worker_reservations: IngestReservationPool,
    ingest_start: Option<Instant>,
    ingest_ns_metric: Option<datafusion::physical_plan::metrics::Count>,
) -> Result<CollectedWorkers, IngestError> {
    let worker_count = handles.len();
    let mut worker_states = Vec::with_capacity(worker_count);
    let mut worker_arenas = Vec::with_capacity(worker_count);
    let mut worker_saw_compressed = Vec::with_capacity(worker_count);
    let mut total_rows = 0u64;
    for handle in handles {
        let output = handle
            .await
            .map_err(|e| IngestError::Execution(format!("worker task join error: {e}")))??;
        worker_states.push(output.state);
        worker_arenas.push(output.arena);
        worker_reservations.push_worker(output.tracked);
        worker_saw_compressed.push(output.saw_compressed);
        total_rows = total_rows.saturating_add(output.worker_rows);
    }
    Ok(CollectedWorkers {
        worker_states,
        worker_arenas,
        worker_reservations,
        worker_saw_compressed,
        total_rows,
        ingest_start,
        ingest_ns_metric,
    })
}

/// Phase-1 ingest counters shared across workers and the pilot.
#[derive(Clone)]
struct IngestMetrics {
    /// Physical Vortex files opened across pilot and workers.
    files_opened: datafusion::physical_plan::metrics::Count,
    /// Per-range Vortex scan streams constructed.
    scans_built: datafusion::physical_plan::metrics::Count,
    /// Peeled segments scanned across workers.
    segments_scanned: datafusion::physical_plan::metrics::Count,
    /// File bytes read across pilot and workers.
    bytes_read: datafusion::physical_plan::metrics::Count,
    /// Group key hashes computed during ingest.
    hashes_computed: datafusion::physical_plan::metrics::Count,
    /// Dictionary slices materialized across pilot and workers.
    dict_slices: datafusion::physical_plan::metrics::Count,
    /// Rows that fell back to full string materialization during dict eval.
    full_string_fallback_rows: datafusion::physical_plan::metrics::Count,
    /// Optional wall-clock ingest nanoseconds when diagnostics are enabled.
    ingest_ns: Option<datafusion::physical_plan::metrics::Count>,
}

impl IngestMetrics {
    /// Registers all Phase-1 ingest counters on `metrics` as global metrics:
    /// one ingest serves every output partition, so a partition-scoped
    /// counter would leave the profile reading the others as missing work.
    fn new(metrics: &ExecutionPlanMetricsSet, diag_timings: bool) -> Self {
        let global = |name| MetricBuilder::new(metrics).global_counter(name);
        let ingest_ns = diag_timings.then(|| global(INGEST_NS_METRIC));
        if diag_timings {
            let _ = global(GENERIC_DECODE_SPANS_METRIC);
        }
        Self {
            files_opened: global(FILES_OPENED_METRIC),
            scans_built: global(SCANS_BUILT_METRIC),
            segments_scanned: global(SEGMENTS_SCANNED_METRIC),
            bytes_read: global(BYTES_READ_METRIC),
            hashes_computed: global(HASHES_COMPUTED_METRIC),
            dict_slices: global(DICT_SLICES_MATERIALIZED_METRIC),
            full_string_fallback_rows: global(FULL_STRING_FALLBACK_ROWS_METRIC),
            ingest_ns,
        }
    }
}

/// Prepared Phase-1 ingest runtime resources owned by `run_ingest`.
struct IngestSetup {
    /// Immutable execution plan specification.
    spec: Arc<VortexAggregateSpec>,
    /// Number of parallel work-stealing ingest workers.
    worker_count: usize,
    /// Partition plan sized from scan row estimate and pool headroom.
    partition_plan: PartitionPlan,
    /// Object store backing the Vortex file scan.
    object_store: Arc<dyn object_store::ObjectStore>,
    /// Shared disk manager for optional ingest spilling.
    disk_manager: Arc<datafusion::execution::disk_manager::DiskManager>,
    /// Work-stealing morsel scheduler.
    scheduler: Arc<MorselScheduler>,
    /// Pool reservation backing `scheduler`.
    scheduler_res: FusedReservation,
    /// Shared query-scoped borrowed dictionary registry.
    shared_dicts: Arc<SharedBorrowedDictRegistry>,
    /// Shared query-scoped dictionary expression evaluation registry.
    shared_eval: Arc<SharedDictEvalRegistry>,
    /// Optional attempt-scoped cancellation token.
    attempt_cancel: Option<tokio_util::sync::CancellationToken>,
    /// Vortex session cloned for worker execution contexts.
    vx_session: vortex::session::VortexSession,
    /// Estimated groups per worker for spill sizing.
    worker_est_groups: u64,
}

impl IngestSetup {
    /// Initializes object store, partition plan, scheduler, and shared
    /// dictionary/eval registries for Phase-1 ingest.
    ///
    /// # Errors
    ///
    /// Returns [`IngestError`] if resolving the object store or reserving
    /// scheduler memory fails.
    fn prepare(
        spec: Arc<VortexAggregateSpec>,
        context: &Arc<TaskContext>,
        full_string_fallback_rows_metric: datafusion::physical_plan::metrics::Count,
    ) -> Result<Self, IngestError> {
        let pool = context.memory_pool();
        let object_store = context
            .runtime_env()
            .object_store(&spec.file_scan_config.object_store_url)
            .map_err(IngestError::from_df)?;
        let worker_count = context.session_config().target_partitions().max(1);
        let estimated_records = estimate_scan_rows(&spec.file_scan_config);
        let record_width = estimate_record_width_bytes(&spec.layout, &spec.aggs);
        let share_bytes = match pool.memory_limit() {
            datafusion::execution::memory_pool::MemoryLimit::Finite(_) => {
                let share = crate::resources::memory::OwnerRegionShare::from_pool_headroom(
                    pool,
                    worker_count,
                    0,
                );
                u64::try_from(share.bytes()).unwrap_or(u64::MAX)
            }
            datafusion::execution::memory_pool::MemoryLimit::Infinite
            | datafusion::execution::memory_pool::MemoryLimit::Unknown => 0,
        };
        let partition_plan = PartitionPlan::for_estimate(
            estimated_records,
            record_width,
            worker_count.max(spec.output_partitions),
            share_bytes,
            T1_DEFAULT_BYTES,
        );
        let mut scheduler_res = FusedReservation::new("VortexAggregateExec[scheduler]", pool);
        let scheduler = Arc::new(
            MorselScheduler::try_new_reserved(
                &spec.file_scan_config,
                worker_count,
                0,
                &mut scheduler_res,
            )
            .map_err(IngestError::from_df)?,
        );
        let allow_compressed_onpair = spec.unordered_limit.is_none()
            && !matches!(spec.layout, KeyLayout::RowBytes(_))
            && !spec
                .aggs
                .iter()
                .any(|a| matches!(a, AggKind::MinBytes { .. } | AggKind::MaxBytes { .. }))
            && !spec
                .top_k
                .as_ref()
                .is_some_and(|tk| tk.sorts_on_str_key(&spec.layout));
        let decoded_onpair_cache = context
            .session_config()
            .get_extension::<crate::storage::DecodedOnPairCache>();
        let attempt_cancel = crate::attempt::ExecutionAttempt::cancellation_for_task(context);
        let mut shared_dicts_reg = SharedBorrowedDictRegistry::with_onpair_cache(
            pool,
            allow_compressed_onpair,
            decoded_onpair_cache.clone(),
        );
        if let Some(cancel) = attempt_cancel.clone() {
            shared_dicts_reg = shared_dicts_reg.with_cancellation(cancel);
        }
        let shared_dicts = Arc::new(shared_dicts_reg);
        let mut shared_eval_reg =
            SharedDictEvalRegistry::with_onpair_cache(pool, decoded_onpair_cache)
                .with_full_string_fallback_rows(full_string_fallback_rows_metric);
        if let Some(cancel) = attempt_cancel.clone() {
            shared_eval_reg = shared_eval_reg.with_cancellation(cancel);
        }
        let shared_eval = Arc::new(shared_eval_reg);
        crate::vortex_scan::bind_source_attempt_context(
            &spec.vortex_source,
            attempt_cancel.clone(),
            Some(Arc::clone(pool)),
        );
        let disk_manager = Arc::clone(&context.runtime_env().disk_manager);
        let worker_est_groups = estimated_records / (worker_count.max(1) as u64);
        let vx_session = spec.vortex_source.vortex_session().clone();
        Ok(Self {
            spec,
            worker_count,
            partition_plan,
            object_store,
            disk_manager,
            scheduler,
            scheduler_res,
            shared_dicts,
            shared_eval,
            attempt_cancel,
            vx_session,
            worker_est_groups,
        })
    }

    /// Runs the adaptive semi-join pilot when `unordered_limit` is configured.
    ///
    /// # Errors
    ///
    /// Propagates scan, cancellation, and memory-pool failures from the pilot.
    async fn run_optional_pilot(
        &self,
        context: &Arc<TaskContext>,
        metrics: &IngestMetrics,
    ) -> Result<
        (
            Option<Arc<unordered_limit::LockedKeys>>,
            Option<PilotReplayPrefix>,
            PilotRemainder,
        ),
        IngestError,
    > {
        let Some(limit) = self.spec.unordered_limit else {
            return Ok((None, None, None));
        };
        let pilot = run_unordered_limit_pilot(PilotContext {
            limit,
            layout: &self.spec.layout,
            needed_cols: &self.spec.needed_scan_cols,
            computed_cols: &self.spec.computed_cols,
            scheduler: &self.scheduler,
            vortex_source: &self.spec.vortex_source,
            file_scan_config: &self.spec.file_scan_config,
            object_store: &self.object_store,
            shared_dicts: &self.shared_dicts,
            shared_eval: &self.shared_eval,
            session: &self.vx_session,
            memory_pool: context.memory_pool(),
        })
        .await
        .map_err(IngestError::from_df)?;
        metrics.files_opened.add(pilot.files_opened);
        metrics.scans_built.add(pilot.scans_built);
        metrics.bytes_read.add(pilot.bytes_read);
        metrics.dict_slices.add(pilot.dict_slices_materialized);
        Ok((
            pilot.locked,
            Some(Arc::new((
                Mutex::new(pilot.replayed_batches.into_iter()),
                pilot.replayed_reservation,
            ))),
            pilot.remainder,
        ))
    }
}

/// Short-circuits `LIMIT 0` without spawning any scan workers.
///
/// # Errors
///
/// Reports dictionary finalization or merge-admission errors.
fn finish_empty_locked_ingest(
    setup: IngestSetup,
    replay: Option<PilotReplayPrefix>,
    locked: Arc<unordered_limit::LockedKeys>,
    context: &Arc<TaskContext>,
    aborted: &AtomicBool,
) -> Result<Arc<IngestOutput>, IngestError> {
    let IngestSetup {
        spec,
        partition_plan,
        scheduler,
        scheduler_res,
        shared_dicts,
        shared_eval,
        ..
    } = setup;
    drop(scheduler);
    drop(scheduler_res);
    drop(shared_eval);
    drop(replay);
    let registry = Arc::try_unwrap(shared_dicts).map_err(|_| {
        IngestError::Execution("SharedBorrowedDictRegistry still has active references".into())
    })?;
    let frozen_dicts = registry.freeze().map_err(IngestError::from_df)?;
    let mut data = IngestPartitions::Locked {
        locked,
        layout: spec.layout.clone(),
        accs: Vec::new(),
        seen: Vec::new(),
    };
    let merge_grant = merge::MergeAdmission::acquire(
        &mut data,
        &spec.aggs,
        spec.top_k.as_ref(),
        context.memory_pool(),
        spec.output_partitions.min(partition_plan.num_partitions()),
    )
    .map_err(IngestError::from_df)?;
    if aborted.load(Ordering::Acquire) {
        merge_grant.release_pending();
    }
    Ok(Arc::new(IngestOutput {
        borrowed_dicts: frozen_dicts,
        worker_arenas: Vec::new(),
        partition_plan,
        data,
        total_rows: 0,
        ingest_reservations: IngestReservationPool::default(),
        merge_grant,
    }))
}

/// Shared read-only handles cloned into every spawned Phase-1 ingest worker.
struct IngestWorkerShared {
    /// Execution plan specification.
    spec: Arc<VortexAggregateSpec>,
    /// Work-stealing morsel scheduler.
    scheduler: Arc<MorselScheduler>,
    /// Object store backing file reads.
    object_store: Arc<dyn object_store::ObjectStore>,
    /// Shared query-scoped borrowed dictionary registry.
    shared_dicts: Arc<SharedBorrowedDictRegistry>,
    /// Shared dictionary evaluation registry.
    shared_eval: Arc<SharedDictEvalRegistry>,
    /// Optional locked keys for unordered `LIMIT K`.
    locked_keys: Option<Arc<unordered_limit::LockedKeys>>,
    /// Query-scoped depot-backed memory pool.
    query_pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    /// Shared region depot for worker reservations.
    query_depot: Arc<crate::resources::memory::RegionDepot>,
    /// Disk manager for optional ingest spilling.
    disk_manager: Arc<datafusion::execution::disk_manager::DiskManager>,
    /// Optional attempt cancellation token.
    attempt_cancel: Option<tokio_util::sync::CancellationToken>,
    /// Vortex session for execution contexts.
    vx_session: vortex::session::VortexSession,
    /// Runtime partition plan.
    partition_plan: PartitionPlan,
    /// Estimated groups per worker.
    worker_est_groups: u64,
    /// Shared metric counters.
    metrics: IngestMetrics,
}

/// Output produced by one completed Phase-1 ingest worker.
struct IngestWorkerOutput {
    /// Final worker aggregation state.
    state: WorkerState,
    /// Worker-local string bump arena.
    arena: StrArena,
    /// Total rows ingested by this worker.
    worker_rows: u64,
    /// Tracked memory reservation for this worker's state and arena.
    tracked: TrackedReservation,
    /// Whether this worker observed any compressed `OnPair` dictionary.
    saw_compressed: bool,
}

/// Per-column binding context passed to [`decode_column_with_prepared_lane`].
struct PreparedLaneColumnCtx<'a> {
    /// Immutable file identity for the currently active morsel, if known.
    file_identity: Option<crate::storage::file_cache::ObjectIdentity>,
    /// Projected column index within `needed_scan_cols`.
    col_idx: usize,
    /// Optional parent `StructArray` validity mask and starting row offset
    /// within that mask when the parent struct carries nulls.
    parent_validity: Option<(&'a vortex::mask::Mask, usize)>,
}

/// Returns `true` when `arr` (after peeling outer `Slice` wrappers) is a
/// FastLanes `BitPacked` or `FoR` integer array eligible for streaming chunk
/// unpack without prepared-lane materialization.
fn is_streamable_packed_int_col(arr: &vortex::array::ArrayRef) -> bool {
    use vortex::array::arrays::Slice;
    use vortex::array::arrays::slice::SliceArraySlotsExt as _;
    use vortex::dtype::{DType, PType};
    use vortex::encodings::fastlanes::{BitPacked, FoR};

    let DType::Primitive(ptype, _) = arr.dtype() else {
        return false;
    };
    if !matches!(
        ptype,
        PType::I8
            | PType::I16
            | PType::I32
            | PType::I64
            | PType::U8
            | PType::U16
            | PType::U32
            | PType::U64
    ) {
        return false;
    }
    let mut cur = arr;
    while let Some(sliced) = cur.as_opt::<Slice>() {
        cur = sliced.child();
    }
    cur.as_opt::<BitPacked>().is_some() || cur.as_opt::<FoR>().is_some()
}

/// Converts a native Vortex `Dict` leaf into [`vector::VortexColumn::Dict`]
/// when its values are primitive or utf8/binary.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if code or validity execution fails.
fn try_build_dict_column_native(
    arr: &vortex::array::ArrayRef,
    offset: usize,
    len: usize,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<Option<vector::VortexColumn>> {
    use vortex::array::arrays::dict::DictArraySlotsExt as _;
    use vortex::array::arrays::runend::{RunEndArrayExt as _, RunEndArraySlotsExt as _};
    use vortex::array::arrays::{Dict, PrimitiveArray, RunEnd};
    use vortex::dtype::DType;

    let Some(dict) = arr.as_opt::<Dict>() else {
        return Ok(None);
    };
    let vals = vector::unwrap_prim_extension(vector::unwrap_shared(dict.values().clone()));
    if !(vals.dtype().is_primitive() || matches!(vals.dtype(), DType::Utf8(_) | DType::Binary(_))) {
        return Ok(None);
    }
    let raw_codes = dict.codes();
    let codes_validity = raw_codes
        .validity()
        .map_err(df_vortex_err)?
        .execute_mask(raw_codes.len(), ctx)
        .map_err(df_vortex_err)?;
    let codes = if is_streamable_packed_int_col(raw_codes) {
        vector::DictCodes::Packed(raw_codes.clone())
    } else if let Some(ree) = raw_codes.as_opt::<RunEnd>()
        && ree.values().dtype().is_primitive()
    {
        vector::DictCodes::RunEnd {
            ends: ree
                .ends()
                .clone()
                .execute::<PrimitiveArray>(ctx)
                .map_err(df_vortex_err)?,
            values: ree
                .values()
                .clone()
                .execute::<PrimitiveArray>(ctx)
                .map_err(df_vortex_err)?,
            ree_offset: ree.offset(),
            source: raw_codes.clone(),
        }
    } else {
        vector::DictCodes::Primitive(
            raw_codes
                .clone()
                .execute::<PrimitiveArray>(ctx)
                .map_err(df_vortex_err)?,
        )
    };
    Ok(Some(vector::VortexColumn::Dict {
        codes,
        codes_validity,
        values: vals,
        compacted: None,
        offset,
        len,
    }))
}

/// Attempts to build a native non-lane [`vector::VortexColumn`] (`Constant`,
/// `Dict`, `OnPair`, `RunEnd`, or FastLanes `PackedPrimitive`) when no parent
/// validity mask must be intersected.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if Vortex code or validity execution fails.
fn try_build_native_column_without_lane(
    arr: &vortex::array::ArrayRef,
    offset: usize,
    len: usize,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<Option<vector::VortexColumn>> {
    use vortex::array::arrays::runend::{RunEndArrayExt as _, RunEndArraySlotsExt as _};
    use vortex::array::arrays::slice::SliceArraySlotsExt as _;
    use vortex::array::arrays::{Constant, PrimitiveArray, RunEnd, Slice};

    if let Some(constant) = arr.as_opt::<Constant>() {
        let mut scalar = constant.scalar().clone();
        while let Some(ext) = scalar.as_extension_opt() {
            scalar = ext.to_storage_scalar();
        }
        return Ok(Some(vector::VortexColumn::Constant { scalar, len }));
    }
    if let Some(dict_col) = try_build_dict_column_native(arr, offset, len, ctx)? {
        return Ok(Some(dict_col));
    }
    let mut unwrapped_arr = vector::unwrap_shared(arr.clone());
    let mut unwrapped_off = offset;
    while let Some(sliced) = unwrapped_arr.as_opt::<Slice>() {
        unwrapped_off += sliced.slice_range().start;
        unwrapped_arr = vector::unwrap_shared(sliced.child().clone());
    }
    if unwrapped_arr.as_opt::<vortex_onpair::OnPair>().is_some() {
        return Ok(Some(vector::VortexColumn::OnPair {
            array: unwrapped_arr,
            offset: unwrapped_off,
            len,
        }));
    }
    let storage = vector::unwrap_prim_extension(unwrapped_arr);
    if let Some(ree) = storage.as_opt::<RunEnd>()
        && ree.values().dtype().is_primitive()
    {
        let ends = ree
            .ends()
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(df_vortex_err)?;
        let values = ree
            .values()
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(df_vortex_err)?;
        let values_validity = values
            .as_ref()
            .validity()
            .map_err(df_vortex_err)?
            .execute_mask(values.len(), ctx)
            .map_err(df_vortex_err)?;
        return Ok(Some(vector::VortexColumn::RunEnd {
            ends,
            values,
            values_validity,
            offset: ree.offset() + unwrapped_off,
            len,
            source: storage,
            source_offset: unwrapped_off,
        }));
    }
    if is_streamable_packed_int_col(&storage) {
        let validity = storage
            .validity()
            .map_err(df_vortex_err)?
            .execute_mask(storage.len(), ctx)
            .map_err(df_vortex_err)?;
        return Ok(Some(vector::VortexColumn::PackedPrimitive {
            array: storage,
            validity,
            offset: unwrapped_off,
            len,
        }));
    }
    Ok(None)
}

/// Decodes one peeled column window through `lane`, preserving compatible
/// preparation across windows while enforcing file, child, dictionary-slice,
/// physical-type, and parent/child validity rebind boundaries.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if lane binding, window decoding,
/// validity execution, or Arrow conversion fails.
fn decode_column_with_prepared_lane(
    arr: &vortex::array::ArrayRef,
    offset: usize,
    len: usize,
    lane_ctx: PreparedLaneColumnCtx<'_>,
    lane: &mut crate::vortex_scan::PreparedDecodeLane,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<vector::VortexColumn> {
    use vortex::array::arrays::slice::SliceArraySlotsExt as _;
    use vortex::array::arrays::{PrimitiveArray, Slice};
    use vortex::arrow::ExecuteArrowExt as _;

    if lane_ctx.parent_validity.is_none()
        && let Some(native) = try_build_native_column_without_lane(arr, offset, len, ctx)?
    {
        return Ok(native);
    }

    let mut unwrapped_arr = vector::unwrap_shared(arr.clone());
    let mut unwrapped_off = offset;
    while let Some(sliced) = unwrapped_arr.as_opt::<Slice>() {
        unwrapped_off += sliced.slice_range().start;
        unwrapped_arr = vector::unwrap_shared(sliced.child().clone());
    }
    let storage = vector::unwrap_prim_extension(unwrapped_arr);
    let dict_slice = crate::vortex_scan::extract_segment_identity_from_array(&storage).map(|id| {
        (
            u32::try_from(lane_ctx.col_idx).unwrap_or(u32::MAX),
            id.segment_id,
        )
    });

    let (bind_arr, win_range, owned_parent) =
        if let Some((parent_mask, struct_win_start)) = lane_ctx.parent_validity {
            if parent_mask.len() == storage.len() && struct_win_start == unwrapped_off {
                (
                    storage,
                    unwrapped_off..(unwrapped_off + len),
                    Some(parent_mask.clone()),
                )
            } else if parent_mask.len() == arr.len() && struct_win_start == offset {
                (
                    vector::unwrap_prim_extension(arr.clone()),
                    offset..(offset + len),
                    Some(parent_mask.clone()),
                )
            } else {
                let sliced_storage = storage
                    .slice(unwrapped_off..(unwrapped_off + len))
                    .map_err(df_vortex_err)?;
                let sliced_parent = parent_mask.slice(struct_win_start..(struct_win_start + len));
                (sliced_storage, 0..len, Some(sliced_parent))
            }
        } else {
            (storage, unwrapped_off..(unwrapped_off + len), None)
        };
    lane.bind(
        &bind_arr,
        lane_ctx.file_identity,
        dict_slice,
        owned_parent.as_ref(),
        ctx,
    )
    .map_err(df_vortex_err)?;
    let decoded = lane.decode_window(win_range, ctx).map_err(df_vortex_err)?;

    if decoded.dtype().is_primitive() {
        let prim = decoded
            .execute::<PrimitiveArray>(ctx)
            .map_err(df_vortex_err)?;
        let validity = prim
            .as_ref()
            .validity()
            .map_err(df_vortex_err)?
            .execute_mask(prim.len(), ctx)
            .map_err(df_vortex_err)?;
        return Ok(vector::VortexColumn::Primitive {
            array: prim,
            validity,
            offset: 0,
            len,
        });
    }
    Ok(vector::VortexColumn::ArrowFallback {
        array: decoded.execute_arrow(None, ctx).map_err(df_vortex_err)?,
        offset: 0,
        len,
    })
}

/// Peels one struct leaf window `(leaf, base_off, base_len)` into
/// common-refinement [`vector::DecodedSegment`]s using `lanes`.
///
/// # Errors
///
/// Returns [`DataFusionError`] if struct execution or column decoding fails.
fn peel_struct_leaf_with_prepared_lanes(
    leaf: vortex::array::ArrayRef,
    base_range: std::ops::Range<usize>,
    needed_cols: &[usize],
    file_identity: Option<crate::storage::file_cache::ObjectIdentity>,
    lanes: &mut [crate::vortex_scan::PreparedDecodeLane],
    ctx: &mut vortex::array::ExecutionCtx,
    segments: &mut Vec<vector::DecodedSegment>,
) -> DataFusionResult<()> {
    use vortex::array::arrays::StructArray;
    use vortex::array::arrays::struct_::StructArrayExt as _;

    let (base_off, base_len) = (base_range.start, base_range.len());
    let struct_arr = leaf.execute::<StructArray>(ctx).map_err(df_vortex_err)?;
    if needed_cols.is_empty() {
        segments.push(vector::DecodedSegment {
            len: base_len,
            columns: Vec::new(),
        });
        return Ok(());
    }
    let struct_mask = struct_arr
        .as_ref()
        .validity()
        .map_err(df_vortex_err)?
        .execute_mask(struct_arr.len(), ctx)
        .map_err(df_vortex_err)?;
    let parent_mask = (!struct_mask.all_true()).then_some(struct_mask);

    let mut col_runs: Vec<Vec<(vortex::array::ArrayRef, usize, usize, usize)>> =
        Vec::with_capacity(needed_cols.len());
    let mut boundaries = Vec::with_capacity(8);
    boundaries.push(0_usize);
    boundaries.push(base_len);
    for &col_idx in needed_cols {
        let mut runs = Vec::new();
        let field = struct_arr.unmasked_field(col_idx);
        let unwrapped_field = vector::unwrap_shared(field.clone());
        if parent_mask.is_some()
            && unwrapped_field.len() == struct_arr.len()
            && unwrapped_field
                .as_opt::<vortex::array::arrays::Chunked>()
                .is_none()
        {
            runs.push((unwrapped_field, base_off, base_len, 0));
        } else {
            vector::peel_chunked_and_slice(field, base_off, base_len, 0, &mut runs);
        }
        let mut pos = 0_usize;
        for &(_, _, rlen, _) in &runs {
            pos += rlen;
            boundaries.push(pos);
        }
        col_runs.push(runs);
    }
    boundaries.sort_unstable();
    boundaries.dedup();

    let mut cursors: Vec<(usize, usize)> = vec![(0, 0); needed_cols.len()];
    for win in boundaries.windows(2) {
        let seg_len = win[1] - win[0];
        if seg_len == 0 {
            continue;
        }
        let struct_win_start = base_off + win[0];
        let mut seg_cols = Vec::with_capacity(needed_cols.len());
        for (ci, runs) in col_runs.iter().enumerate() {
            let (run_idx, run_consumed) = &mut cursors[ci];
            let (arr_ref, run_off, run_len, _) = &runs[*run_idx];
            let col = decode_column_with_prepared_lane(
                arr_ref,
                *run_off + *run_consumed,
                seg_len,
                PreparedLaneColumnCtx {
                    file_identity,
                    col_idx: ci,
                    parent_validity: parent_mask.as_ref().map(|m| (m, struct_win_start)),
                },
                &mut lanes[ci],
                ctx,
            )?;
            seg_cols.push(col);
            *run_consumed += seg_len;
            if *run_consumed == *run_len {
                *run_idx += 1;
                *run_consumed = 0;
            }
        }
        segments.push(vector::DecodedSegment {
            len: seg_len,
            columns: seg_cols,
        });
    }
    Ok(())
}

/// Peels a [`vortex_datafusion::VortexScanBatch`] into common-refinement
/// [`vector::DecodedSegment`]s while retaining per-column
/// [`crate::vortex_scan::PreparedDecodeLane`]s across compatible
/// windows using `ctx`'s allocator-equipped execution session.
///
/// # Errors
///
/// Returns [`DataFusionError`] if Vortex struct execution, prepared-lane
/// decoding, or Arrow conversion fails.
pub(crate) fn peel_scan_batch_with_prepared_lanes(
    batch: vortex_datafusion::VortexScanBatch,
    needed_cols: &[usize],
    file_identity: Option<crate::storage::file_cache::ObjectIdentity>,
    lanes: &mut Vec<crate::vortex_scan::PreparedDecodeLane>,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<Vec<vector::DecodedSegment>> {
    use vortex_datafusion::VortexScanBatch;

    let chunk = match batch {
        VortexScanBatch::Arrow(rb) => {
            return peel_scan_batch(VortexScanBatch::Arrow(rb), needed_cols, ctx);
        }
        VortexScanBatch::Vortex(chunk) => chunk,
    };
    if chunk.is_empty() {
        return Ok(Vec::new());
    }
    if lanes.len() < needed_cols.len() {
        lanes.resize_with(
            needed_cols.len(),
            crate::vortex_scan::PreparedDecodeLane::new,
        );
    }

    let mut outer_slices = Vec::new();
    vector::peel_chunked_and_slice(&chunk, 0, chunk.len(), 0, &mut outer_slices);
    let mut segments = Vec::with_capacity(outer_slices.len());
    for (leaf, base_off, base_len, _) in outer_slices {
        if base_len == 0 {
            continue;
        }
        peel_struct_leaf_with_prepared_lanes(
            leaf,
            base_off..(base_off + base_len),
            needed_cols,
            file_identity,
            lanes,
            ctx,
            &mut segments,
        )?;
    }
    Ok(segments)
}

/// Mutable per-worker Phase-1 ingest state and scratch buffers.
struct IngestWorkerRunner {
    /// Worker aggregation state (hash tables, scatter buffers, or locked arrays).
    state: WorkerState,
    /// Tracked memory reservation covering `state`, `arena`, and `bufs`.
    tracked: TrackedReservation,
    /// Worker-local decoded dictionary cache.
    dict_cache: DictValuesCache,
    /// Worker-local dictionary expression evaluation cache.
    eval_cache: DictEvalCache,
    /// Worker-local snapshot of shared borrowed dictionaries.
    local_dicts: Vec<german_str::BorrowedDict>,
    /// Worker-local bump arena for non-dict strings.
    arena: StrArena,
    /// Reusable per-segment scratch buffers.
    bufs: SegmentScratchBufs,
    /// Fixed-seed byte hasher.
    hasher: LocalByteHasher,
    /// Vortex execution context (declared before `_pco_scratch_res` so pooled
    /// workspaces drop before releasing the optional pool reservation).
    ctx: vortex::array::ExecutionCtx,
    /// Optional reservation covering the worker-local `PcoScratchPool`.
    pco_scratch_res: Option<datafusion::execution::memory_pool::MemoryReservation>,
    /// Persistent per-column prepared decode lanes retained across compatible
    /// windows within this worker's execution.
    prepared_lanes: Vec<crate::vortex_scan::PreparedDecodeLane>,
    /// Immutable file identity for the currently active morsel, if known.
    current_file_identity: Option<crate::storage::file_cache::ObjectIdentity>,
    /// Total rows ingested by this worker.
    worker_rows: u64,
    /// Total segments scanned by this worker.
    segments_scanned: usize,
}

impl IngestWorkerRunner {
    /// Initializes a worker runner for `worker_idx`.
    ///
    /// # Errors
    ///
    /// Returns [`IngestError`] if reserving initial worker state fails.
    fn new(worker_idx: usize, shared: &IngestWorkerShared) -> Result<Self, IngestError> {
        let mut tracked = TrackedReservation::new(
            format!("VortexAggregateExec[p1:{worker_idx}]"),
            &shared.query_pool,
        );
        let state = WorkerState::new_with_plan_and_depot(
            &shared.spec.layout,
            &shared.spec.aggs,
            &shared.spec.scatter_spec,
            shared
                .locked_keys
                .clone()
                .map(|locked| (locked, &mut tracked)),
            Some(&shared.query_pool),
            Some(Arc::clone(&shared.query_depot)),
            shared.partition_plan,
        )
        .map_err(IngestError::from_df)?
        .with_spill_context(
            Arc::clone(&shared.disk_manager),
            shared.attempt_cancel.clone(),
            shared.worker_est_groups,
        );
        let prepared_lanes = (0..shared.spec.needed_scan_cols.len())
            .map(|_| crate::vortex_scan::PreparedDecodeLane::new())
            .collect();
        let (pco_scratch_res, worker_session) = create_worker_execution_session(
            &shared.vx_session,
            &shared.query_pool,
            &format!("VortexAggregateExec[pco:{worker_idx}]"),
        );
        let ctx = worker_session.create_execution_ctx();
        Ok(Self {
            state,
            tracked,
            dict_cache: DictValuesCache::new(&shared.query_pool),
            eval_cache: DictEvalCache::default(),
            local_dicts: shared.shared_dicts.snapshot(),
            arena: StrArena::new(),
            bufs: SegmentScratchBufs::default(),
            hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            ctx,
            pco_scratch_res,
            prepared_lanes,
            current_file_identity: None,
            worker_rows: 0,
            segments_scanned: 0,
        })
    }

    /// Peels `batch` into segments through this worker's retained prepared
    /// decode lanes, materializes computed columns, ingests each segment, and
    /// reconciles the worker's memory reservation.
    ///
    /// # Errors
    ///
    /// Propagates decoding, computed-column evaluation, ingest, or OOM errors.
    fn ingest_batch(
        &mut self,
        batch: vortex_datafusion::VortexScanBatch,
        shared: &IngestWorkerShared,
    ) -> Result<(), IngestError> {
        let segs = peel_scan_batch_with_prepared_lanes(
            batch,
            &shared.spec.needed_scan_cols,
            self.current_file_identity,
            &mut self.prepared_lanes,
            &mut self.ctx,
        )
        .map_err(IngestError::from_df)?;
        for mut seg in segs {
            self.segments_scanned = self.segments_scanned.saturating_add(1);
            let mut eval_ctx = DictEvalCtx {
                cache: &mut self.eval_cache,
                shared_eval: &shared.shared_eval,
                shared_dicts: Some(&shared.shared_dicts),
                session: &shared.vx_session,
                ctx: &mut self.ctx,
            };
            materialize_computed_cols(&mut seg, &shared.spec.computed_cols, &mut eval_ctx)
                .map_err(IngestError::from_df)?;
            let mut scratch = WorkerScratch {
                dict_cache: &mut self.dict_cache,
                shared_dicts: &shared.shared_dicts,
                shared_eval: Some(&shared.shared_eval),
                local_dicts: &mut self.local_dicts,
                arena: &mut self.arena,
                hasher: &self.hasher,
                ctx: &mut self.ctx,
            };
            self.worker_rows = self.worker_rows.saturating_add(seg.len as u64);
            self.state
                .ingest_segment(
                    &seg,
                    &shared.spec.aggs,
                    &shared.spec.scatter_spec,
                    &mut scratch,
                    &mut self.bufs,
                )
                .map_err(IngestError::from_df)?;
            drop(seg);
            self.eval_cache.release_segment_reservations();
        }
        let bytes = self
            .state
            .allocated_bytes()
            .saturating_add(self.arena.unreserved_bytes())
            .saturating_add(self.bufs.unreserved_bytes());
        self.state
            .reconcile_scatter_preadmit(&mut self.tracked, bytes, false)
            .map_err(IngestError::from_df)
    }

    /// Flushes deferred dictionary pre-aggregation and L2 buffers, records
    /// worker counters, and returns the finalized [`IngestWorkerOutput`].
    ///
    /// # Errors
    ///
    /// Reports deferred pre-aggregation flush, OOM, or final reconciliation errors.
    fn finish(
        mut self,
        shared: &IngestWorkerShared,
        files_opened: usize,
        scans_built: usize,
        bytes_read: usize,
    ) -> Result<IngestWorkerOutput, IngestError> {
        {
            let mut scratch = WorkerScratch {
                dict_cache: &mut self.dict_cache,
                shared_dicts: &shared.shared_dicts,
                shared_eval: Some(&shared.shared_eval),
                local_dicts: &mut self.local_dicts,
                arena: &mut self.arena,
                hasher: &self.hasher,
                ctx: &mut self.ctx,
            };
            self.state
                .flush_pending_dict_pre_agg(&shared.spec.aggs, &mut scratch)
                .map_err(IngestError::from_df)?;
        }
        let saw_compressed = self.dict_cache.saw_compressed();
        let w_dict_slices = self.dict_cache.slices_materialized();
        for lane in &mut self.prepared_lanes {
            lane.clear();
        }
        self.dict_cache.clear();
        self.eval_cache.clear();
        self.state.flush_l2();
        self.state.take_oom_err().map_err(IngestError::from_df)?;
        shared.metrics.files_opened.add(files_opened);
        shared.metrics.scans_built.add(scans_built);
        shared.metrics.segments_scanned.add(self.segments_scanned);
        shared.metrics.bytes_read.add(bytes_read);
        shared
            .metrics
            .hashes_computed
            .add(self.bufs.hashes_computed);
        drop(self.bufs);
        drop(self.ctx);
        drop(self.pco_scratch_res);
        shared.metrics.dict_slices.add(w_dict_slices);
        let final_bytes = self
            .state
            .allocated_bytes()
            .saturating_add(self.arena.unreserved_bytes());
        self.state
            .reconcile_scatter_preadmit(&mut self.tracked, final_bytes, true)
            .map_err(IngestError::from_df)?;
        Ok(IngestWorkerOutput {
            state: self.state,
            arena: self.arena,
            worker_rows: self.worker_rows,
            tracked: self.tracked,
            saw_compressed,
        })
    }
}

/// Runs one work-stealing Phase-1 ingest worker to completion through one
/// retained [`crate::vortex_scan::WorkerScanCursor`].
///
/// Drains any pilot replay prefix and inherited remainder stream before
/// claiming scheduled work via [`MorselScheduler::claim_for_worker`]. For
/// each claimed morsel, captures object identity and scanned bytes before
/// transferring ownership to [`crate::vortex_scan::WorkerScanCursor::advance`],
/// drains batches into [`IngestWorkerRunner::ingest_batch`], and records
/// skipped units only when a window yields zero batches.
///
/// # Errors
///
/// Propagates cancellation, scan, decoding, aggregation, and memory-pool
/// errors; every error path releases the cursor.
async fn run_ingest_worker(
    worker_idx: usize,
    shared: Arc<IngestWorkerShared>,
    replay: Option<PilotReplayPrefix>,
    tail: PilotRemainder,
) -> Result<IngestWorkerOutput, IngestError> {
    let mut runner = IngestWorkerRunner::new(worker_idx, &shared)?;
    let cancel = shared.attempt_cancel.clone().unwrap_or_default();
    let mut cursor = crate::vortex_scan::WorkerScanCursor::new(
        &shared.spec.vortex_source,
        Arc::clone(&shared.object_store),
        &shared.spec.file_scan_config,
    );
    let mut w_bytes_read = 0usize;

    // Workers share the charged prefix. Only the first worker inherits
    // the open stream, which starts immediately after the last replay batch.
    if let Some(prefix) = replay {
        runner.current_file_identity = None;
        let batches = std::iter::from_fn(move || {
            prefix
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .next()
                .map(Ok)
        });
        let mut pending = futures_util::stream::iter(batches)
            .chain(futures_util::stream::iter(tail).flatten())
            .boxed();
        while let Some(item) = pending.next().await {
            cursor.check_cancel(&cancel).map_err(IngestError::from_df)?;
            let batch = item.map_err(IngestError::from_df)?;
            runner.ingest_batch(batch, &shared)?;
        }
    }

    let allow_coalesce = shared.spec.file_scan_config.limit.is_none();
    while let Some(mut claim) = {
        cursor.check_cancel(&cancel).map_err(IngestError::from_df)?;
        MorselScheduler::claim_for_worker(&shared.scheduler, worker_idx)
    } {
        while let Some(morsel) = {
            cursor.check_cancel(&cancel).map_err(IngestError::from_df)?;
            claim.next_scan_morsel(allow_coalesce)
        } {
            let units = morsel.units;
            runner.current_file_identity =
                Some(crate::storage::file_cache::ObjectIdentity::from_path(
                    morsel.file.object_meta.location.as_ref(),
                    morsel.file.object_meta.e_tag.as_deref(),
                ));
            w_bytes_read = w_bytes_read.saturating_add(file_scanned_bytes(&morsel.file));
            cursor
                .advance(morsel, &cancel)
                .await
                .map_err(IngestError::from_df)?;
            let mut morsel_batches = 0usize;
            while let Some(batch) = cursor
                .next_batch(&cancel)
                .await
                .map_err(IngestError::from_df)?
            {
                morsel_batches = morsel_batches.saturating_add(1);
                runner.ingest_batch(batch, &shared)?;
            }
            if morsel_batches == 0 && units > 0 {
                claim.record_skipped(units);
            }
        }
    }
    cursor.release();
    let (w_files_opened, w_scans_built) = cursor.stats().plan_metrics();
    runner.finish(&shared, w_files_opened, w_scans_built, w_bytes_read)
}

/// Collected Phase-1 worker states awaiting dictionary freeze and partitioning.
struct CollectedWorkers {
    /// Per-worker aggregation states.
    worker_states: Vec<WorkerState>,
    /// Per-worker string arenas.
    worker_arenas: Vec<StrArena>,
    /// Reservation pool holding per-worker tracked reservations.
    worker_reservations: IngestReservationPool,
    /// Whether each worker observed a compressed `OnPair` dictionary.
    worker_saw_compressed: Vec<bool>,
    /// Total ingested rows across all workers.
    total_rows: u64,
    /// Optional ingest start instant for timing diagnostics.
    ingest_start: Option<Instant>,
    /// Optional ingest nanoseconds metric counter.
    ingest_ns_metric: Option<datafusion::physical_plan::metrics::Count>,
}

/// Offloads `redecode_dirty_workers` onto a blocking thread when Phase 1
/// observed mixed compressed `OnPair` dictionaries.
///
/// # Errors
///
/// Reports task join or re-decoding errors.
async fn redecode_mixed_compressed_if_needed(
    mut worker_states: Vec<WorkerState>,
    mut worker_arenas: Vec<StrArena>,
    mut worker_reservations: IngestReservationPool,
    worker_saw_compressed: Vec<bool>,
    frozen_dicts: Arc<german_str::SharedBorrowedDicts>,
) -> Result<
    (
        Vec<WorkerState>,
        Vec<StrArena>,
        IngestReservationPool,
        Arc<german_str::SharedBorrowedDicts>,
    ),
    IngestError,
> {
    if !frozen_dicts.has_mixed_compressed() {
        return Ok((
            worker_states,
            worker_arenas,
            worker_reservations,
            frozen_dicts,
        ));
    }
    tokio::task::spawn_blocking(move || {
        redecode_dirty_workers(
            &mut worker_states,
            &mut worker_arenas,
            worker_reservations.workers_mut(),
            &worker_saw_compressed,
            &frozen_dicts,
        )?;
        Ok::<_, DataFusionError>((
            worker_states,
            worker_arenas,
            worker_reservations,
            frozen_dicts,
        ))
    })
    .await
    .map_err(|e| IngestError::Execution(format!("redecode task join error: {e}")))?
    .map_err(IngestError::from_df)
}

/// Freezes shared dictionaries, re-decodes mixed compressed workers when needed,
/// assembles partitioned ingest data, and acquires the Phase-2 merge grant.
///
/// # Errors
///
/// Reports dictionary freeze, re-decoding, partition assembly, or merge
/// admission errors.
async fn finalize_ingest_output(
    spec: Arc<VortexAggregateSpec>,
    context: &Arc<TaskContext>,
    aborted: &AtomicBool,
    partition_plan: PartitionPlan,
    shared_dicts: Arc<SharedBorrowedDictRegistry>,
    locked_keys: Option<Arc<unordered_limit::LockedKeys>>,
    collected: CollectedWorkers,
) -> Result<Arc<IngestOutput>, IngestError> {
    let CollectedWorkers {
        worker_states,
        worker_arenas,
        worker_reservations,
        worker_saw_compressed,
        total_rows,
        ingest_start,
        ingest_ns_metric,
    } = collected;
    let registry = Arc::try_unwrap(shared_dicts).map_err(|_| {
        IngestError::Execution("SharedBorrowedDictRegistry still has active references".into())
    })?;
    let frozen_dicts = registry.freeze().map_err(IngestError::from_df)?;

    let (mut worker_states, worker_arenas, mut ingest_res, frozen_dicts) =
        redecode_mixed_compressed_if_needed(
            worker_states,
            worker_arenas,
            worker_reservations,
            worker_saw_compressed,
            frozen_dicts,
        )
        .await?;

    let arenas = worker_arenas
        .into_iter()
        .map(|arena| arena.into_ingest_vec(&ingest_res))
        .collect::<DataFusionResult<Vec<_>>>()
        .map_err(IngestError::from_df)?;
    for st in &mut worker_states {
        st.take_scatter_reservations(&ingest_res)
            .map_err(IngestError::from_df)?;
    }
    let store = StrStore::new(frozen_dicts.as_slice(), &arenas);
    let mut data = if let Some(locked) = locked_keys {
        assemble_locked_data(
            locked,
            &spec.layout,
            worker_states,
            ingest_res.workers_mut(),
            &spec.aggs,
            &store,
        )
    } else {
        assemble_ingest_partitions(
            worker_states,
            &spec.layout,
            &spec.aggs,
            &store,
            partition_plan.num_partitions(),
            context.memory_pool(),
            &ingest_res,
        )
        .map_err(IngestError::from_df)?
    };

    if let (Some(start), Some(counter)) = (ingest_start, ingest_ns_metric) {
        counter.add(usize::try_from(start.elapsed().as_nanos()).unwrap_or(usize::MAX));
    }

    let active_owners = spec
        .output_partitions
        .min(partition_plan.num_partitions())
        .max(1);
    let merge_grant = merge::MergeAdmission::acquire(
        &mut data,
        &spec.aggs,
        spec.top_k.as_ref(),
        context.memory_pool(),
        active_owners,
    )
    .map_err(IngestError::from_df)?;
    if aborted.load(Ordering::Acquire) {
        merge_grant.release_pending();
    }
    Ok(Arc::new(IngestOutput {
        borrowed_dicts: frozen_dicts,
        worker_arenas: arenas,
        partition_plan,
        data,
        total_rows,
        ingest_reservations: ingest_res,
        merge_grant,
    }))
}

/// Folds later workers into worker zero's already admitted buffers. Its
/// strings already carry arena id zero. Other workers retain their arena
/// credits after the fold because merged slots can still point into them.
///
/// # Panics
/// Panics if worker states and reservations do not match the locked plan,
/// or an arena id cannot represent the worker index.
fn assemble_locked_data(
    locked: Arc<unordered_limit::LockedKeys>,
    layout: &KeyLayout,
    worker_states: Vec<WorkerState>,
    reservations: &mut [TrackedReservation],
    aggs: &[AggKind],
    store: &StrStore<'_>,
) -> IngestPartitions {
    let mut workers = worker_states.into_iter().enumerate();
    let Some((_, WorkerState::Locked(first))) = workers.next() else {
        unreachable!("a locked plan starts at least one locked worker");
    };
    let (mut merged_accs, mut merged_seen) = first.into_parts();
    for (w_idx, st) in workers {
        let WorkerState::Locked(worker) = st else {
            unreachable!("all workers share the locked plan");
        };
        let bytes = worker.allocated_bytes();
        let (mut accs, seen) = worker.into_parts();
        let w16 = u16::try_from(w_idx).expect("worker_idx fits in u16");
        for (slot_idx, &present) in seen.iter().enumerate() {
            if present {
                merged_seen[slot_idx] = true;
                let base = slot_idx * aggs.len();
                for (ai, kind) in aggs.iter().enumerate() {
                    accs[base + ai].tag_arena_id(kind, w16);
                    merged_accs[base + ai].merge(kind, accs[base + ai], store);
                }
            }
        }
        drop((accs, seen));
        reservations[w_idx].shrink_up_to(bytes);
    }
    IngestPartitions::Locked {
        locked,
        layout: layout.clone(),
        accs: merged_accs,
        seen: merged_seen,
    }
}

/// Estimates total scan rows from `file_scan_config` file statistics, returning
/// `0` when no row-count estimate is available.
fn estimate_scan_rows(file_scan_config: &FileScanConfig) -> u64 {
    let mut total = 0u64;
    for group in &file_scan_config.file_groups {
        for file in group.files() {
            if let Some(stats) = &file.statistics
                && let Some(&rows) = stats.num_rows.get_value()
            {
                total = total.saturating_add(u64::try_from(rows).unwrap_or(u64::MAX));
            }
        }
    }
    total
}

/// Estimates logical per-group record byte width from `layout` and `aggs` for
/// runtime [`PartitionPlan`] sizing.
fn estimate_record_width_bytes(layout: &KeyLayout, aggs: &[AggKind]) -> u64 {
    let key_bytes = match layout {
        KeyLayout::Empty => 0usize,
        KeyLayout::FixedU32(_) => size_of::<u32>(),
        KeyLayout::FixedU64(_) => size_of::<u64>(),
        KeyLayout::FixedU128(_) => size_of::<u128>(),
        KeyLayout::GermanStr(_) | KeyLayout::RowBytes(_) => {
            size_of::<german_str::HashedGermanStr>()
        }
        KeyLayout::FixedPlusStr(s) => {
            if s.is_narrow_fixed() {
                size_of::<CompactFixed64StrKey>()
            } else {
                size_of::<(u128, german_str::HashedGermanStr)>()
            }
        }
    };
    let acc_bytes = aggs.len().saturating_mul(size_of::<AccSlot>());
    u64::try_from(key_bytes.saturating_add(acc_bytes).max(8)).unwrap_or(u64::MAX)
}

/// Build directly in final slots so assembly never needs a second directory.
///
/// # Errors
/// Returns a pool refusal before allocating the lane.
fn partition_slots<K: GroupKey>(
    n: usize,
    charge: &mut TrackedReservation,
) -> DataFusionResult<Box<[PartitionSlot<K>]>> {
    charge.try_grow_to(charge.reserved() + n * size_of::<PartitionSlot<K>>())?;
    Ok((0..n)
        .map(|_| Mutex::new(Some(PartitionInput::default())))
        .collect())
}

/// Finishes one worker's [`WorkerKeyState`] into the runtime-sized partition
/// accumulator slice.
///
/// # Errors
/// Propagates block list admission failures.
///
/// # Panics
/// Newly constructed slots are exclusively owned and populated.
fn finish_into_parts<K: GroupKey>(
    mut state: WorkerKeyState<K>,
    worker_idx: u16,
    aggs: &[AggKind],
    store: &StrStore<'_>,
    parts: &mut [PartitionSlot<K>],
    charge: &mut TrackedReservation,
    ingest: &IngestReservationPool,
) -> DataFusionResult<()> {
    state.flush_l2_to_parts(false);
    state.take_oom_err()?;
    let _directories = state.take_directory_reservation();
    let finished = state.finish(worker_idx, aggs)?;
    let spill = finished.spill;
    for (p, (slot, (flushed, scattered))) in parts
        .iter_mut()
        .zip(finished.flushed.into_iter().zip(finished.scattered))
        .enumerate()
    {
        let has_spill = spill.as_ref().is_some_and(|s| s.has_partition(p));
        let backing = flushed.capacity() * size_of::<partitions::FlushedPart<K>>()
            + scattered.capacity() * size_of::<partitions::PartitionScatter<K>>();
        if backing == 0 && !has_spill {
            continue;
        }
        let dst = slot
            .get_mut()
            .expect("exclusive slot")
            .as_mut()
            .expect("assembled input");
        if backing > 0 {
            charge.reserve_list(&mut dst.flushed, flushed.len())?;
            charge.reserve_list(&mut dst.scattered, scattered.len())?;
            dst.flushed.extend(flushed);
            dst.scattered.extend(scattered);
            // Replay and scatter can fund the same list. Both credits now live in ingest.
            ingest.release(backing);
        }
        if has_spill && let Some(run) = spill.as_ref() {
            charge.reserve_list(&mut dst.spills, 1)?;
            dst.spills.push(Arc::clone(run));
        }
    }
    if let Some(w_null_accs) = finished.null_acc {
        let part = parts[0]
            .get_mut()
            .expect("exclusive slot")
            .as_mut()
            .expect("assembled input");
        if let Some(merged) = part.null_acc.as_mut() {
            for (ai, kind) in aggs.iter().enumerate() {
                merged[ai].merge(kind, w_null_accs[ai], store);
            }
        } else {
            part.null_acc = Some(w_null_accs);
        }
    }
    Ok(())
}

/// Generic ingest partition assembly helper deduplicating all fixed/string layouts.
///
/// # Errors
/// Propagates lane and block list admission failures.
///
/// # Panics
/// Worker indices fit the arena identifier.
fn assemble_parts<K: GroupKey>(
    worker_states: Vec<WorkerState>,
    aggs: &[AggKind],
    store: &StrStore<'_>,
    num_partitions: usize,
    charge: &mut TrackedReservation,
    ingest: &IngestReservationPool,
    extract: impl Fn(WorkerState) -> Option<WorkerKeyState<K>>,
) -> DataFusionResult<Box<[PartitionSlot<K>]>> {
    let mut parts = partition_slots(num_partitions, charge)?;
    for (w_idx, st) in worker_states.into_iter().enumerate() {
        if let Some(ks) = extract(st) {
            let w16 = u16::try_from(w_idx).expect("worker_idx fits in u16");
            finish_into_parts(ks, w16, aggs, store, &mut parts, charge, ingest)?;
        }
    }
    Ok(parts)
}

/// Collates `FixedPlusStr` worker states into narrow (`U64`) or wide (`U128`)
/// main and empty-string partition slots.
///
/// # Errors
///
/// Refuses before constructing any directory that exceeds the query pool.
fn assemble_fixed_plus_str_lanes(
    narrow: bool,
    worker_states: Vec<WorkerState>,
    aggs: &[AggKind],
    store: &StrStore<'_>,
    num_partitions: usize,
    charge: &mut TrackedReservation,
    ingest: &IngestReservationPool,
) -> DataFusionResult<FixedPlusStrPartitions> {
    if narrow {
        let mut main_parts = partition_slots(num_partitions, charge)?;
        let mut empty_parts = partition_slots(num_partitions, charge)?;
        for (w_idx, st) in worker_states.into_iter().enumerate() {
            if let WorkerState::FixedPlusStr(fps) = st {
                let w16 = u16::try_from(w_idx).expect("worker_idx fits in u16");
                match fps.lane {
                    FixedPlusStrLane::U64 { main, empty_str } => {
                        finish_into_parts(main, w16, aggs, store, &mut main_parts, charge, ingest)?;
                        if let Some(s) = empty_str {
                            finish_into_parts(
                                *s,
                                w16,
                                aggs,
                                store,
                                &mut empty_parts,
                                charge,
                                ingest,
                            )?;
                        }
                    }
                    FixedPlusStrLane::U128 { .. } => {
                        unreachable!("narrow FixedPlusStr always uses U64 lane")
                    }
                }
            }
        }
        Ok(FixedPlusStrPartitions::U64 {
            main: main_parts,
            empty_str: empty_parts,
        })
    } else {
        let mut main_parts = partition_slots(num_partitions, charge)?;
        let mut empty_parts = partition_slots(num_partitions, charge)?;
        for (w_idx, st) in worker_states.into_iter().enumerate() {
            if let WorkerState::FixedPlusStr(fps) = st {
                let w16 = u16::try_from(w_idx).expect("worker_idx fits in u16");
                match fps.lane {
                    FixedPlusStrLane::U128 { main, empty_str } => {
                        finish_into_parts(main, w16, aggs, store, &mut main_parts, charge, ingest)?;
                        if let Some(s) = empty_str {
                            finish_into_parts(
                                *s,
                                w16,
                                aggs,
                                store,
                                &mut empty_parts,
                                charge,
                                ingest,
                            )?;
                        }
                    }
                    FixedPlusStrLane::U64 { .. } => {
                        unreachable!("wide FixedPlusStr always uses U128 lane")
                    }
                }
            }
        }
        Ok(FixedPlusStrPartitions::U128 {
            main: main_parts,
            empty_str: empty_parts,
        })
    }
}

/// Merges zero-key global accumulator states across all workers.
fn assemble_empty_partitions(
    worker_states: Vec<WorkerState>,
    aggs: &[AggKind],
    store: &StrStore<'_>,
) -> IngestPartitions {
    let mut merged_accs: Vec<AccSlot> = aggs.iter().map(AccSlot::init).collect();
    for (w_idx, st) in worker_states.into_iter().enumerate() {
        if let WorkerState::Empty { mut accs } = st {
            let w16 = u16::try_from(w_idx).expect("worker_idx fits in u16");
            for (ai, kind) in aggs.iter().enumerate() {
                accs[ai].tag_arena_id(kind, w16);
                merged_accs[ai].merge(kind, accs[ai], store);
            }
        }
    }
    IngestPartitions::Empty { accs: merged_accs }
}

/// Extracts the `FixedU32` worker key state after flushing any active dense table.
fn extract_fixed_u32_state(st: WorkerState) -> Option<WorkerKeyState<u32>> {
    match st {
        WorkerState::FixedU32 {
            mut state, dense, ..
        } => {
            if let ingest::DenseU32Mode::Active(tbl) = dense {
                tbl.flush_into_parts(&mut state);
            }
            Some(state)
        }
        _ => None,
    }
}

/// Extracts the `FixedU64` worker key state.
fn extract_fixed_u64_state(st: WorkerState) -> Option<WorkerKeyState<u64>> {
    match st {
        WorkerState::FixedU64 { state, .. } => Some(state),
        _ => None,
    }
}

/// Extracts the `FixedU128` worker key state.
fn extract_fixed_u128_state(st: WorkerState) -> Option<WorkerKeyState<u128>> {
    match st {
        WorkerState::FixedU128 { state, .. } => Some(state),
        _ => None,
    }
}

/// Extracts the `GermanStr` worker key state.
fn extract_german_str_state(
    st: WorkerState,
) -> Option<WorkerKeyState<german_str::HashedGermanStr>> {
    match st {
        WorkerState::GermanStr { state, .. } => Some(state),
        _ => None,
    }
}

/// Extracts the `RowBytes` worker key state.
fn extract_row_bytes_state(st: WorkerState) -> Option<WorkerKeyState<german_str::HashedGermanStr>> {
    match st {
        WorkerState::RowBytes { state, .. } => Some(state),
        _ => None,
    }
}

/// Collates all workers' ingest states into the runtime-partitioned [`IngestPartitions`].
///
/// # Errors
/// Refuses before constructing any directory that exceeds the query pool.
///
/// # Panics
/// Worker layouts and arena identifiers must match the physical plan.
fn assemble_ingest_partitions(
    worker_states: Vec<WorkerState>,
    layout: &KeyLayout,
    aggs: &[AggKind],
    store: &StrStore<'_>,
    num_partitions: usize,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ingest: &IngestReservationPool,
) -> DataFusionResult<IngestPartitions> {
    let mut charge = TrackedReservation::new("VortexAggregateExec[partition slots]", pool);
    let data = match layout {
        KeyLayout::Empty => assemble_empty_partitions(worker_states, aggs, store),
        KeyLayout::FixedU32(schema) => IngestPartitions::FixedU32 {
            schema: schema.clone(),
            parts: assemble_parts(
                worker_states,
                aggs,
                store,
                num_partitions,
                &mut charge,
                ingest,
                extract_fixed_u32_state,
            )?,
        },
        KeyLayout::FixedU64(schema) => IngestPartitions::FixedU64 {
            schema: schema.clone(),
            parts: assemble_parts(
                worker_states,
                aggs,
                store,
                num_partitions,
                &mut charge,
                ingest,
                extract_fixed_u64_state,
            )?,
        },
        KeyLayout::FixedU128(schema) => IngestPartitions::FixedU128 {
            schema: schema.clone(),
            parts: assemble_parts(
                worker_states,
                aggs,
                store,
                num_partitions,
                &mut charge,
                ingest,
                extract_fixed_u128_state,
            )?,
        },
        KeyLayout::GermanStr(schema) => IngestPartitions::GermanStr {
            schema: schema.clone(),
            parts: assemble_parts(
                worker_states,
                aggs,
                store,
                num_partitions,
                &mut charge,
                ingest,
                extract_german_str_state,
            )?,
        },
        KeyLayout::RowBytes(schema) => IngestPartitions::RowBytes {
            schema: schema.clone(),
            parts: assemble_parts(
                worker_states,
                aggs,
                store,
                num_partitions,
                &mut charge,
                ingest,
                extract_row_bytes_state,
            )?,
        },
        KeyLayout::FixedPlusStr(schema) => IngestPartitions::FixedPlusStr {
            schema: schema.clone(),
            lanes: assemble_fixed_plus_str_lanes(
                schema.is_narrow_fixed(),
                worker_states,
                aggs,
                store,
                num_partitions,
                &mut charge,
                ingest,
            )?,
        },
    };
    ingest.push_reservation(charge)?;
    Ok(data)
}

/// Re-decodes compressed `OnPair` [`GermanStr`] keys and distinct values ONLY
/// for workers that observed a compressed dictionary (`worker_saw_compressed[w]`),
/// running in parallel across dirty workers when more than one worker saw
/// compressed dictionaries.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if `OnPair` decompression or memory reservation fails.
fn redecode_dirty_workers(
    worker_states: &mut [WorkerState],
    worker_arenas: &mut [StrArena],
    worker_reservations: &mut [TrackedReservation],
    worker_saw_compressed: &[bool],
    frozen_dicts: &german_str::SharedBorrowedDicts,
) -> DataFusionResult<()> {
    let dirty_count = worker_saw_compressed.iter().filter(|&&b| b).count();
    if dirty_count == 0 {
        return Ok(());
    }
    let dict_only_store = StrStore::new(frozen_dicts.as_slice(), &[]);
    if dirty_count == 1 {
        let mut decoder = StrOutputDecoder::new();
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        for (w_idx, (((st, arena), res), &dirty)) in worker_states
            .iter_mut()
            .zip(worker_arenas.iter_mut())
            .zip(worker_reservations.iter_mut())
            .zip(worker_saw_compressed.iter())
            .enumerate()
        {
            if dirty {
                let w16 = u16::try_from(w_idx).expect("worker_idx fits in u16");
                st.redecode_compressed(&dict_only_store, &mut decoder, arena, w16, &hasher, res)?;
            }
        }
        return Ok(());
    }

    let results: Vec<DataFusionResult<()>> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(dirty_count);
        for (w_idx, (((st, arena), res), &dirty)) in worker_states
            .iter_mut()
            .zip(worker_arenas.iter_mut())
            .zip(worker_reservations.iter_mut())
            .zip(worker_saw_compressed.iter())
            .enumerate()
        {
            if !dirty {
                continue;
            }
            let store_ref = &dict_only_store;
            handles.push(s.spawn(move || -> DataFusionResult<()> {
                let mut decoder = StrOutputDecoder::new();
                let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                let w16 = u16::try_from(w_idx).expect("worker_idx fits in u16");
                st.redecode_compressed(store_ref, &mut decoder, arena, w16, &hasher, res)
            }));
        }
        handles
            .into_iter()
            .map(|h| {
                h.join().map_err(|_| {
                    DataFusionError::Execution("redecode worker thread panicked".to_owned())
                })?
            })
            .collect()
    });
    for res in results {
        res?;
    }
    Ok(())
}

impl Debug for VortexAggregateExec {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("VortexAggregateExec")
            .field("layout", &self.spec.layout.display_name())
            .field("mode", &self.spec.output_mode)
            .field("num_aggs", &self.spec.aggs.len())
            .field("top_k", &self.spec.top_k.as_ref().map(|t| t.limit))
            .field("unordered_limit", &self.spec.unordered_limit)
            .field("output_partitions", &self.spec.output_partitions)
            .finish_non_exhaustive()
    }
}

impl DisplayAs for VortexAggregateExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "VortexAggregateExec: mode={:?}, layout={}, aggs={}",
            self.spec.output_mode,
            self.spec.layout.display_name(),
            self.spec.aggs.len(),
        )?;
        if !self.spec.having.is_empty() {
            write!(f, ", having={}", self.spec.having.len())?;
        }
        if let Some(tk) = &self.spec.top_k {
            write!(f, ", top_k={}", tk.limit)?;
        }
        if let Some(lim) = self.spec.unordered_limit {
            write!(f, ", unordered_limit={lim}")?;
        }
        Ok(())
    }
}

impl ExecutionPlan for VortexAggregateExec {
    fn name(&self) -> &'static str {
        "VortexAggregateExec"
    }

    fn apply_expressions(
        &self,
        _f: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> DataFusionResult<TreeNodeRecursion>,
    ) -> DataFusionResult<TreeNodeRecursion> {
        Ok(TreeNodeRecursion::Continue)
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        Vec::new()
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        if children.is_empty() {
            Ok(self)
        } else {
            Err(DataFusionError::Plan(
                "VortexAggregateExec is a fused leaf and takes no children".to_owned(),
            ))
        }
    }

    fn reset_state(self: Arc<Self>) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self {
            spec: Arc::clone(&self.spec),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            aborted: Arc::new(AtomicBool::new(false)),
            abort_error: Arc::new(OnceLock::new()),
            remaining: Arc::new(AtomicUsize::new(self.spec.output_partitions)),
            ingest: Arc::new(OnceCell::new()),
            engine_ingest: Arc::new(OnceCell::new()),
        }))
    }

    fn metrics(&self) -> Option<MetricsSet> {
        Some(self.metrics.clone_inner())
    }

    /// Streams one output partition, retaining each batch charge through its next poll.
    ///
    /// # Errors
    ///
    /// Rejects invalid partition indices. Ingest and merge failures surface on the stream.
    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> DataFusionResult<SendableRecordBatchStream> {
        if partition >= self.spec.output_partitions {
            return Err(DataFusionError::Execution(format!(
                "VortexAggregateExec partition {partition} out of range ({})",
                self.spec.output_partitions
            )));
        }
        if self.ingest.get().is_none() && engine_exec::is_eligible(&self.spec) {
            return Ok(engine_exec::execute_plan(
                engine_exec::EngineExecState {
                    spec: Arc::clone(&self.spec),
                    ingest_cell: Arc::clone(&self.engine_ingest),
                    metrics: self.metrics.clone(),
                    aborted: Arc::clone(&self.aborted),
                    abort_error: Arc::clone(&self.abort_error),
                    remaining: Arc::clone(&self.remaining),
                },
                partition,
                context,
            ));
        }

        let spec = Arc::clone(&self.spec);
        let metrics = self.metrics.clone();
        let baseline = BaselineMetrics::new(&self.metrics, partition);
        let merge_ns_metric = work_diagnostics_enabled()
            .then(|| MetricBuilder::new(&self.metrics).counter(MERGE_NS_METRIC, partition));

        let drop_guard = MergeStreamDropGuard {
            ingest: Arc::clone(&self.ingest),
            aborted: Arc::clone(&self.aborted),
            abort_error: Arc::clone(&self.abort_error),
            remaining: Arc::clone(&self.remaining),
        };
        let stream = async_stream::try_stream! {
            let guard = drop_guard;
            let ingest = guard
                .ingest
                .get_or_init(|| async {
                    let result = Self::run_ingest(
                        Arc::clone(&spec),
                        Arc::clone(&context),
                        metrics,
                        &guard.aborted,
                    ).await;
                    Mutex::new(result)
                })
                .await
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let ingest = ingest
                .inspect_err(|err| guard.abort(err.clone()))
                .map_err(IngestError::into_df)?;
            // Close the gap between grant acquisition and OnceCell publication.
            fence(Ordering::SeqCst);
            if guard.aborted.load(Ordering::Acquire) {
                let err = guard
                    .abort_error()
                    .unwrap_or_else(|| DataFusionError::Execution("query cancelled".to_owned()));
                Err(err)?;
            }

            let timer = baseline.elapsed_compute().timer();
            let merge_start = merge_ns_metric.as_ref().map(|_| Instant::now());
            let merge_cancel = crate::attempt::ExecutionAttempt::cancellation_for_task(&context);
            let mut batches = aggregate_output_partition_with_cancel(
                MergeRunRequest {
                    out_part: partition,
                    num_out_parts: spec.output_partitions,
                    ingest: &ingest,
                    aggs: &spec.aggs,
                    scatter_spec: &spec.scatter_spec,
                    mode: spec.output_mode,
                    having: &spec.having,
                    top_k: spec.top_k.as_ref(),
                    output_schema: &spec.output_schema,
                    memory_pool: context.memory_pool(),
                },
                merge_cancel.as_ref(),
            )
            .map_err(|err| guard.abort_df(err))?;
            if let (Some(start), Some(counter)) = (merge_start, merge_ns_metric) {
                counter.add(usize::try_from(start.elapsed().as_nanos()).unwrap_or(usize::MAX));
            }
            baseline.output_rows().add(batches.total_rows());
            timer.done();
            drop(ingest);
            while let Some(batch) = batches.pop_next() {
                yield batch;
            }
            drop(guard);
        };
        Ok(Box::pin(RecordBatchStreamAdapter::new(
            Arc::clone(&self.spec.output_schema),
            stream,
        )))
    }
}
