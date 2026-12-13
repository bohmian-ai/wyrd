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
//!   (sized by [`crate::oracle::hash_partition::PartitionPlan`]) with
//!   stream-freeing and end-to-end `MemoryPool` accounting across both stages.

#[cfg(feature = "test-support")]
pub mod agg_state;
#[cfg(not(feature = "test-support"))]
pub(crate) mod agg_state;
pub mod dict_eval;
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
use self::german_str::{
    BYTE_HASHER_SEED, SharedBorrowedDictRegistry, StrArena, StrOutputDecoder, StrStore,
};
use self::having::HavingPredicate;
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
use super::fused::memory::FusedReservation;
use crate::oracle::hash_partition::{PartitionPlan, T1_DEFAULT_BYTES};
use crate::oracle::profile::{
    BYTES_READ_METRIC, DICT_SLICES_MATERIALIZED_METRIC, FILES_OPENED_METRIC,
    FULL_STRING_FALLBACK_ROWS_METRIC, GENERIC_DECODE_SPANS_METRIC, HASHES_COMPUTED_METRIC,
    INGEST_NS_METRIC, MERGE_NS_METRIC, SCANS_BUILT_METRIC, SEGMENTS_SCANNED_METRIC,
    work_diagnostics_enabled,
};

#[cfg(test)]
pub(crate) use super::fused::fuse_vortex_plans;

/// Cloneable error wrapper for sharing ingest failures across output partitions
/// through [`tokio::sync::OnceCell`].
#[derive(Clone, Debug)]
enum IngestError {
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
pub(crate) struct VortexAggregateExec {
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
        }
    }

    /// Returns the underlying [`FileScanConfig`] for [`super::exec::OracleQueryScanStats`].
    #[inline]
    pub(crate) fn file_scan_config(&self) -> &FileScanConfig {
        &self.spec.file_scan_config
    }

    /// Returns the underlying [`VortexSource`] for physical-plan cache
    /// inspection and in-memory rebinding.
    #[inline]
    pub(crate) fn vortex_source(&self) -> &VortexSource {
        self.spec.vortex_source.as_ref()
    }

    /// Returns the operator's physical key layout is empty (single-batch scalar aggregate).
    #[inline]
    pub(crate) fn is_scalar_aggregate(&self) -> bool {
        matches!(self.spec.layout, KeyLayout::Empty)
    }

    /// Rebinds this fused operator for a fresh query execution with a newly
    /// bound tenant [`VortexSource`], fresh metrics, and an empty ingest cell.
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
            aborted: Arc::new(AtomicBool::new(false)),
            abort_error: Arc::new(OnceLock::new()),
            remaining: Arc::new(AtomicUsize::new(self.spec.output_partitions)),
            ingest: Arc::new(OnceCell::new()),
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
        let files_opened_metric = MetricBuilder::new(&metrics).counter(FILES_OPENED_METRIC, 0);
        let scans_built_metric = MetricBuilder::new(&metrics).counter(SCANS_BUILT_METRIC, 0);
        let segments_scanned_metric =
            MetricBuilder::new(&metrics).counter(SEGMENTS_SCANNED_METRIC, 0);
        let bytes_read_metric = MetricBuilder::new(&metrics).counter(BYTES_READ_METRIC, 0);
        let hashes_computed_metric =
            MetricBuilder::new(&metrics).counter(HASHES_COMPUTED_METRIC, 0);
        let dict_slices_metric =
            MetricBuilder::new(&metrics).counter(DICT_SLICES_MATERIALIZED_METRIC, 0);
        let full_string_fallback_rows_metric =
            MetricBuilder::new(&metrics).counter(FULL_STRING_FALLBACK_ROWS_METRIC, 0);
        let ingest_ns_metric =
            diag_timings.then(|| MetricBuilder::new(&metrics).counter(INGEST_NS_METRIC, 0));
        if diag_timings {
            let _ = MetricBuilder::new(&metrics).counter(GENERIC_DECODE_SPANS_METRIC, 0);
        }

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
                let share = crate::oracle::memory::OwnerRegionShare::from_pool_headroom(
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
        let attempt_cancel = super::bindings::bindings_for_task(&context)
            .ok()
            .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()));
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
        super::vortex_scan::bind_source_attempt_context(
            &spec.vortex_source,
            attempt_cancel.clone(),
            Some(Arc::clone(pool)),
        );
        let disk_manager = Arc::clone(&context.runtime_env().disk_manager);
        let worker_est_groups = estimated_records / (worker_count.max(1) as u64);
        let vx_session = spec.vortex_source.vortex_session().clone();

        // Optional adaptive semi-join pilot for unordered LIMIT K.
        let (locked_keys, replay, mut remainder) = if let Some(limit) = spec.unordered_limit {
            let pilot = run_unordered_limit_pilot(PilotContext {
                limit,
                layout: &spec.layout,
                needed_cols: &spec.needed_scan_cols,
                computed_cols: &spec.computed_cols,
                scheduler: &scheduler,
                vortex_source: &spec.vortex_source,
                file_scan_config: &spec.file_scan_config,
                object_store: &object_store,
                shared_dicts: &shared_dicts,
                shared_eval: &shared_eval,
                session: &vx_session,
                memory_pool: pool,
            })
            .await
            .map_err(IngestError::from_df)?;
            files_opened_metric.add(pilot.files_opened);
            scans_built_metric.add(pilot.scans_built);
            bytes_read_metric.add(pilot.bytes_read);
            dict_slices_metric.add(pilot.dict_slices_materialized);
            (
                pilot.locked,
                Some(Arc::new((
                    Mutex::new(pilot.replayed_batches.into_iter()),
                    pilot.replayed_reservation,
                ))),
                pilot.remainder,
            )
        } else {
            (None, None, None)
        };

        // Short-circuit `LIMIT 0` without spawning any scan workers.
        if let Some(locked) = &locked_keys
            && matches!(locked.as_ref(), unordered_limit::LockedKeys::Empty)
        {
            drop(scheduler);
            drop(scheduler_res);
            drop(replay);
            let registry = Arc::try_unwrap(shared_dicts).map_err(|_| {
                IngestError::Execution(
                    "SharedBorrowedDictRegistry still has active references".into(),
                )
            })?;
            let frozen_dicts = registry.freeze().map_err(IngestError::from_df)?;
            let mut data = IngestPartitions::Locked {
                locked: Arc::clone(locked),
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
            return Ok(Arc::new(IngestOutput {
                borrowed_dicts: frozen_dicts,
                worker_arenas: Vec::new(),
                partition_plan,
                data,
                total_rows: 0,
                ingest_reservations: IngestReservationPool::default(),
                merge_grant,
            }));
        }

        let (query_depot, query_pool) =
            crate::oracle::memory::RegionDepot::for_pool(Arc::clone(pool));
        let mut worker_reservations =
            IngestReservationPool::with_capacity(&query_pool, worker_count)
                .map_err(IngestError::from_df)?;
        // Spawn exactly `W` work-stealing workers (NO 32-task MPMC channel!).
        let mut handles = Vec::with_capacity(worker_count);
        for worker_idx in 0..worker_count {
            let replay = replay.clone();
            let tail = remainder.take();
            let sched = Arc::clone(&scheduler);
            let spec_w = Arc::clone(&spec);
            let store = Arc::clone(&object_store);
            let sdicts = Arc::clone(&shared_dicts);
            let seval = Arc::clone(&shared_eval);
            let locked_c = locked_keys.clone();
            let pool_c = Arc::clone(&query_pool);
            let depot_c = Arc::clone(&query_depot);
            let dm_c = Arc::clone(&disk_manager);
            let cancel_c = attempt_cancel.clone();
            let sess = vx_session.clone();
            let files_opened_w = files_opened_metric.clone();
            let scans_built_w = scans_built_metric.clone();
            let segments_scanned_w = segments_scanned_metric.clone();
            let bytes_read_w = bytes_read_metric.clone();
            let hashes_computed_w = hashes_computed_metric.clone();
            let dict_slices_w = dict_slices_metric.clone();

            handles.push(SpawnedTask::spawn(async move {
                let mut tracked = TrackedReservation::new(
                    format!("VortexAggregateExec[p1:{worker_idx}]"),
                    &pool_c,
                );
                let mut state = WorkerState::new_with_plan_and_depot(
                    &spec_w.layout,
                    &spec_w.aggs,
                    &spec_w.scatter_spec,
                    locked_c.map(|locked| (locked, &mut tracked)),
                    Some(&pool_c),
                    Some(depot_c),
                    partition_plan,
                )
                .map_err(IngestError::from_df)?
                .with_spill_context(dm_c, cancel_c, worker_est_groups);
                let mut dict_cache = DictValuesCache::new(&pool_c);
                let mut eval_cache = DictEvalCache::default();
                let mut local_dicts = sdicts.snapshot();
                let mut arena = StrArena::new();
                let mut bufs = SegmentScratchBufs::default();
                let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                let mut ctx = sess.create_execution_ctx();
                let mut worker_rows = 0u64;
                let mut w_files_opened = 0usize;
                let mut w_scans_built = 0usize;
                let mut w_segments_scanned = 0usize;
                let mut w_bytes_read = 0usize;

                // Workers share the charged prefix. Only the first worker inherits
                // the open stream, which starts immediately after the last replay batch.
                let mut pending = replay.map(|prefix| {
                    let batches = std::iter::from_fn(move || {
                        prefix
                            .0
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .next()
                            .map(Ok)
                    });
                    futures_util::stream::iter(batches)
                        .chain(futures_util::stream::iter(tail).flatten())
                        .boxed()
                });
                loop {
                    let (mut stream, morsel_units) = if let Some(stream) = pending.take() {
                        (stream, 0)
                    } else {
                        let Some(morsel) = sched.next_for_worker(worker_idx) else {
                            break;
                        };
                        let units = morsel.units;
                        w_files_opened = w_files_opened.saturating_add(1);
                        w_scans_built = w_scans_built.saturating_add(1);
                        w_bytes_read =
                            w_bytes_read.saturating_add(file_scanned_bytes(&morsel.file));
                        let open_fut = spec_w
                            .vortex_source
                            .open_scan_batches(
                                Arc::clone(&store),
                                &spec_w.file_scan_config,
                                morsel.group_idx,
                                morsel.file,
                            )
                            .map_err(IngestError::from_df)?;
                        (open_fut.await.map_err(IngestError::from_df)?, units)
                    };
                    let mut morsel_batches = 0usize;
                    while let Some(item) = stream.next().await {
                        morsel_batches = morsel_batches.saturating_add(1);
                        let batch = item.map_err(IngestError::from_df)?;
                        let segs = peel_scan_batch(batch, &spec_w.needed_scan_cols, &mut ctx)
                            .map_err(IngestError::from_df)?;
                        for mut seg in segs {
                            w_segments_scanned = w_segments_scanned.saturating_add(1);
                            let mut eval_ctx = DictEvalCtx {
                                cache: &mut eval_cache,
                                shared_eval: &seval,
                                shared_dicts: Some(&sdicts),
                                session: &sess,
                                ctx: &mut ctx,
                            };
                            materialize_computed_cols(
                                &mut seg,
                                &spec_w.computed_cols,
                                &mut eval_ctx,
                            )
                            .map_err(IngestError::from_df)?;
                            let mut scratch = WorkerScratch {
                                dict_cache: &mut dict_cache,
                                shared_dicts: &sdicts,
                                shared_eval: Some(&seval),
                                local_dicts: &mut local_dicts,
                                arena: &mut arena,
                                hasher: &hasher,
                                ctx: &mut ctx,
                            };
                            worker_rows = worker_rows.saturating_add(seg.len as u64);
                            state
                                .ingest_segment(
                                    &seg,
                                    &spec_w.aggs,
                                    &spec_w.scatter_spec,
                                    &mut scratch,
                                    &mut bufs,
                                )
                                .map_err(IngestError::from_df)?;
                            drop(seg);
                            eval_cache.release_segment_reservations();
                        }
                        let bytes = state
                            .allocated_bytes()
                            .saturating_add(arena.unreserved_bytes())
                            .saturating_add(bufs.unreserved_bytes());
                        state
                            .reconcile_scatter_preadmit(&mut tracked, bytes, false)
                            .map_err(IngestError::from_df)?;
                    }
                    if morsel_batches == 0 && morsel_units > 0 {
                        sched.record_skipped_for_worker(worker_idx, morsel_units);
                    }
                }

                {
                    let mut scratch = WorkerScratch {
                        dict_cache: &mut dict_cache,
                        shared_dicts: &sdicts,
                        shared_eval: Some(&seval),
                        local_dicts: &mut local_dicts,
                        arena: &mut arena,
                        hasher: &hasher,
                        ctx: &mut ctx,
                    };
                    state
                        .flush_pending_dict_pre_agg(&spec_w.aggs, &mut scratch)
                        .map_err(IngestError::from_df)?;
                }
                let saw_compressed = dict_cache.saw_compressed();
                let w_dict_slices = dict_cache.slices_materialized();
                dict_cache.clear();
                eval_cache.clear();
                state.flush_l2();
                state.take_oom_err().map_err(IngestError::from_df)?;
                files_opened_w.add(w_files_opened);
                scans_built_w.add(w_scans_built);
                segments_scanned_w.add(w_segments_scanned);
                bytes_read_w.add(w_bytes_read);
                hashes_computed_w.add(bufs.hashes_computed);
                drop(bufs);
                dict_slices_w.add(w_dict_slices);
                let final_bytes = state
                    .allocated_bytes()
                    .saturating_add(arena.unreserved_bytes());
                state
                    .reconcile_scatter_preadmit(&mut tracked, final_bytes, true)
                    .map_err(IngestError::from_df)?;
                Ok::<(WorkerState, StrArena, u64, TrackedReservation, bool), IngestError>((
                    state,
                    arena,
                    worker_rows,
                    tracked,
                    saw_compressed,
                ))
            }));
        }

        drop(replay);
        // Collect all workers' states, arenas, row counts, reservations, and
        // whether each worker observed any compressed OnPair dictionary.
        let mut worker_states = Vec::with_capacity(worker_count);
        let mut worker_arenas = Vec::with_capacity(worker_count);
        let mut worker_saw_compressed = Vec::with_capacity(worker_count);
        let mut total_rows = 0u64;
        for handle in handles {
            let (st, arena, wrows, res, saw_comp) = handle
                .await
                .map_err(|e| IngestError::Execution(format!("worker task join error: {e}")))??;
            worker_states.push(st);
            worker_arenas.push(arena);
            worker_reservations.push_worker(res);
            worker_saw_compressed.push(saw_comp);
            total_rows = total_rows.saturating_add(wrows);
        }
        // All replayed pilot batches, scheduler state, and shared dict-eval
        // caches are no longer needed after Phase 1 ingest completes; drop them
        // before Phase 2 merge so their memory reservations are returned to the
        // pool immediately.
        drop(scheduler);
        drop(scheduler_res);
        drop(shared_eval);

        // Freeze shared borrowed dictionaries (single MemoryReservation for Phase 2).
        let registry = Arc::try_unwrap(shared_dicts).map_err(|_| {
            IngestError::Execution("SharedBorrowedDictRegistry still has active references".into())
        })?;
        let frozen_dicts = registry.freeze().map_err(IngestError::from_df)?;

        // When Phase 1 observed mixed compressed OnPair dictionaries, re-decode
        // ONLY the workers that actually saw a compressed dict (typically 1 worker
        // on v2 files instead of scanning all 16 workers / 100M rows serially),
        // offloaded to `spawn_blocking` so Tokio async worker threads never block.
        let (worker_states, worker_arenas, mut ingest_res, frozen_dicts) =
            if frozen_dicts.has_mixed_compressed() {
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
                .map_err(IngestError::from_df)?
            } else {
                (
                    worker_states,
                    worker_arenas,
                    worker_reservations,
                    frozen_dicts,
                )
            };

        let arenas = worker_arenas
            .into_iter()
            .map(|arena| arena.into_ingest_vec(&ingest_res))
            .collect::<DataFusionResult<Vec<_>>>()
            .map_err(IngestError::from_df)?;
        let mut worker_states = worker_states;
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
        KeyLayout::Empty => {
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
        KeyLayout::FixedU32(schema) => IngestPartitions::FixedU32 {
            schema: schema.clone(),
            parts: assemble_parts(
                worker_states,
                aggs,
                store,
                num_partitions,
                &mut charge,
                ingest,
                |st| match st {
                    WorkerState::FixedU32 {
                        mut state, dense, ..
                    } => {
                        if let ingest::DenseU32Mode::Active(tbl) = dense {
                            tbl.flush_into_parts(&mut state);
                        }
                        Some(state)
                    }
                    _ => None,
                },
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
                |st| match st {
                    WorkerState::FixedU64 { state, .. } => Some(state),
                    _ => None,
                },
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
                |st| match st {
                    WorkerState::FixedU128 { state, .. } => Some(state),
                    _ => None,
                },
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
                |st| match st {
                    WorkerState::GermanStr { state, .. } => Some(state),
                    _ => None,
                },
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
                |st| match st {
                    WorkerState::RowBytes { state, .. } => Some(state),
                    _ => None,
                },
            )?,
        },
        KeyLayout::FixedPlusStr(schema) => {
            if schema.is_narrow_fixed() {
                let mut main_parts = partition_slots(num_partitions, &mut charge)?;
                let mut empty_parts = partition_slots(num_partitions, &mut charge)?;
                for (w_idx, st) in worker_states.into_iter().enumerate() {
                    if let WorkerState::FixedPlusStr(fps) = st {
                        let w16 = u16::try_from(w_idx).expect("worker_idx fits in u16");
                        match fps.lane {
                            FixedPlusStrLane::U64 { main, empty_str } => {
                                finish_into_parts(
                                    main,
                                    w16,
                                    aggs,
                                    store,
                                    &mut main_parts,
                                    &mut charge,
                                    ingest,
                                )?;
                                if let Some(s) = empty_str {
                                    finish_into_parts(
                                        *s,
                                        w16,
                                        aggs,
                                        store,
                                        &mut empty_parts,
                                        &mut charge,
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
                IngestPartitions::FixedPlusStr {
                    schema: schema.clone(),
                    lanes: FixedPlusStrPartitions::U64 {
                        main: main_parts,
                        empty_str: empty_parts,
                    },
                }
            } else {
                let mut main_parts = partition_slots(num_partitions, &mut charge)?;
                let mut empty_parts = partition_slots(num_partitions, &mut charge)?;
                for (w_idx, st) in worker_states.into_iter().enumerate() {
                    if let WorkerState::FixedPlusStr(fps) = st {
                        let w16 = u16::try_from(w_idx).expect("worker_idx fits in u16");
                        match fps.lane {
                            FixedPlusStrLane::U128 { main, empty_str } => {
                                finish_into_parts(
                                    main,
                                    w16,
                                    aggs,
                                    store,
                                    &mut main_parts,
                                    &mut charge,
                                    ingest,
                                )?;
                                if let Some(s) = empty_str {
                                    finish_into_parts(
                                        *s,
                                        w16,
                                        aggs,
                                        store,
                                        &mut empty_parts,
                                        &mut charge,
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
                IngestPartitions::FixedPlusStr {
                    schema: schema.clone(),
                    lanes: FixedPlusStrPartitions::U128 {
                        main: main_parts,
                        empty_str: empty_parts,
                    },
                }
            }
        }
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
            let merge_cancel = super::bindings::bindings_for_task(&context)
                .ok()
                .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()));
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
