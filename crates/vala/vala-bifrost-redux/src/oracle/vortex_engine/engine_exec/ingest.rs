//! Phase-1 ingest workers driving `MorselScheduler` and `vortex_scan`
//! prepared lanes into bounded `T1` -> `BlockStore` partitions for
//! [`super::EngineAggPlan`].

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

use arrow::array::ArrayRef;
use arrow::datatypes::DataType;
use datafusion::common::DataFusionError;
use datafusion::error::Result as DataFusionResult;
use datafusion::execution::TaskContext;
use datafusion::execution::memory_pool::{MemoryLimit, MemoryPool, MemoryReservation};
use datafusion::physical_plan::metrics::{Count, ExecutionPlanMetricsSet, MetricBuilder};
use futures_util::StreamExt;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::runend::RunEndArraySlotsExt as _;
use vortex::array::arrays::slice::SliceArraySlotsExt as _;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::{Constant, PrimitiveArray, RunEnd, Slice};
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx, IntoArray as _};
use vortex::arrow::ExecuteArrowExt as _;
use vortex::dtype::{DType, Nullability, PType};
use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};
use vortex::mask::Mask;
use vortex::scalar::Scalar;
use vortex::session::VortexSession;
use vortex_datafusion::{VortexAccessPlan, VortexScanBatch};

use crate::oracle::engine::front_light::detect_host_machine_facts;
use crate::oracle::engine::t1::{PARTITION_MIN_BITS, T1, T1PhasePlan, T1Plan, T1State};
use crate::oracle::fused::distinct_exec::ingest::peel_single_field_span;
use crate::oracle::fused::distinct_exec::plan::{TextPart, WorkerTextRegistry};
use crate::oracle::fused::memory::{FusedReservation, abort_and_drain_join_set};
use crate::oracle::memory::{TrackedReservation, oracle_region_depot};
use crate::oracle::profile::work_diagnostics_enabled;
use crate::oracle::vortex_engine::agg_state::AggKind;
use crate::oracle::vortex_engine::dict_eval::{
    DictEvalCache, DictEvalCtx, SharedDictEvalRegistry, materialize_computed_cols,
};
use crate::oracle::vortex_engine::ingest::create_worker_execution_session;
use crate::oracle::vortex_engine::key_layout::{KeyLayout, vortex_col_to_arrow_slice};
use crate::oracle::vortex_engine::morsel::{
    Morsel, MorselScheduler, RunningClaim, file_scanned_bytes,
};
use crate::oracle::vortex_engine::vector::{
    DecodedSegment, DictValuesCache, VortexColumn, peel_chunked_and_slice, unwrap_prim_extension,
    unwrap_shared,
};
use crate::oracle::vortex_engine::{
    BYTES_READ_METRIC, DICT_SLICES_MATERIALIZED_METRIC, FILES_OPENED_METRIC,
    FULL_STRING_FALLBACK_ROWS_METRIC, GENERIC_DECODE_SPANS_METRIC, HASHES_COMPUTED_METRIC,
    INGEST_NS_METRIC, SCANS_BUILT_METRIC, SEGMENTS_SCANNED_METRIC, VortexAggregateSpec,
    peel_scan_batch_with_prepared_lanes,
};
use crate::oracle::vortex_scan::prepared_lanes::dict::{
    PreparedDictLane, open_prepared_dict_lane_and_part,
};
use crate::oracle::vortex_scan::prepared_lanes::{
    PreparedLaneStorage, PreparedPrimitiveAny, PreparedPrimitiveTile, TILE_ROWS,
};
use crate::oracle::vortex_scan::{LiveScanRangeOpener, PreparedDecodeLane};

use super::EngineAggPlan;
use super::tile_ingest::{
    CarryKey, DenseTileBuf, TileCol, TileIngestBuffers, TileSink, decode_run_end_tile,
    push_decoded_tile_fast,
};
#[cfg(test)]
use super::tile_ingest::{extract_f64_value, extract_numeric_slot_bits};

/// Minimum `T1` allocation accepted during OOM backoff (`32 KiB`).
const MIN_T1_STORAGE_BYTES: usize = 32 * 1024;

/// Maximum rows coalesced into one contiguous scan claim for eligible
/// aggregate work (matching `VORTEX_EXECUTION_BATCH_ROWS`).
const MAX_COALESCED_AGG_ROWS: u64 = 65_536;

/// Maximum number of decoded `RunEnd` parent arrays retained per worker.
const MAX_WORKER_RUN_END_CACHE_ENTRIES: usize = 16;

/// Maximum retained bytes for per-worker decoded `RunEnd` cache entries (`4 MiB`).
const MAX_WORKER_RUN_END_CACHE_BYTES: usize = 4 << 20;

/// Completed Phase-1 ingest output retained by `VortexAggregateExec` until
/// all output partitions finish merging.
pub(crate) struct EngineIngestOutput {
    /// Compiled engine record and sort descriptors.
    pub(crate) plan: Arc<EngineAggPlan>,
    /// Per-worker bounded `BlockStore` partition buffers.
    pub(crate) stores: Vec<crate::oracle::engine::block_store::BlockStore>,
    /// Per-worker deferred text dictionaries indexed by `(worker_idx, local_part_id)`.
    pub(crate) worker_parts: Vec<Vec<TextPart>>,
    /// Total partition count (`1 << pbits`).
    pub(crate) num_parts: usize,
    /// Retained `BlockStore` and text arena reservations released on drop.
    pub(crate) _reservations: Vec<FusedReservation>,
}

/// Metrics updated by Phase-1 ingest workers matching legacy `IngestMetrics`.
#[derive(Clone)]
struct EngineIngestMetrics {
    files_opened: Count,
    scans_built: Count,
    segments_scanned: Count,
    bytes_read: Count,
    hashes_computed: Count,
    dict_slices: Count,
    full_string_fallback_rows: Count,
    generic_decode_spans: Count,
    run_end_cache_hits: Option<Count>,
    run_end_decodes: Option<Count>,
    ingest_ns: Option<Count>,
}

impl EngineIngestMetrics {
    fn new(metrics: &ExecutionPlanMetricsSet, diag_timings: bool) -> Self {
        Self {
            files_opened: MetricBuilder::new(metrics).counter(FILES_OPENED_METRIC, 0),
            scans_built: MetricBuilder::new(metrics).counter(SCANS_BUILT_METRIC, 0),
            segments_scanned: MetricBuilder::new(metrics).counter(SEGMENTS_SCANNED_METRIC, 0),
            bytes_read: MetricBuilder::new(metrics).counter(BYTES_READ_METRIC, 0),
            hashes_computed: MetricBuilder::new(metrics).counter(HASHES_COMPUTED_METRIC, 0),
            dict_slices: MetricBuilder::new(metrics).counter(DICT_SLICES_MATERIALIZED_METRIC, 0),
            full_string_fallback_rows: MetricBuilder::new(metrics)
                .counter(FULL_STRING_FALLBACK_ROWS_METRIC, 0),
            generic_decode_spans: MetricBuilder::new(metrics)
                .counter(GENERIC_DECODE_SPANS_METRIC, 0),
            run_end_cache_hits: diag_timings.then(|| {
                MetricBuilder::new(metrics).counter("vortex_engine_run_end_cache_hits", 0)
            }),
            run_end_decodes: diag_timings
                .then(|| MetricBuilder::new(metrics).counter("vortex_engine_run_end_decodes", 0)),
            ingest_ns: diag_timings
                .then(|| MetricBuilder::new(metrics).counter(INGEST_NS_METRIC, 0)),
        }
    }
}

/// Per-worker result returned to the Phase-1 coordinator.
struct WorkerOutput {
    worker_idx: usize,
    store: Option<crate::oracle::engine::block_store::BlockStore>,
    parts: Vec<TextPart>,
    text_res: FusedReservation,
    segments: usize,
    hashes: usize,
    dict_slices: usize,
    fallback_rows: usize,
    arrow_fallback_spans: usize,
    run_end_cache_hits: usize,
    run_end_decodes: usize,
    files_opened: usize,
    scans_built: usize,
    bytes_read: usize,
}

/// Cached decoded `RunEnd` ends and values reused across spans/morsels.
struct CachedRunEndEntry {
    ends_src: VortexArrayRef,
    values_src: VortexArrayRef,
    ends: PrimitiveArray,
    values: PrimitiveArray,
    values_validity: Mask,
    bytes: usize,
}

/// Bounded worker-local cache of decoded `RunEnd` parent arrays governed by
/// [`FusedReservation`] so repeated spans never invoke `RunEndSliceKernel`.
struct WorkerRunEndCache {
    entries: VecDeque<CachedRunEndEntry>,
    total_bytes: usize,
    reservation: FusedReservation,
}

impl WorkerRunEndCache {
    /// Creates an empty worker-local `RunEnd` cache governed by `pool`.
    fn new(pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            entries: VecDeque::new(),
            total_bytes: 0,
            reservation: FusedReservation::new("VortexAggregateExec[run_end_cache]", pool),
        }
    }

    /// Returns decoded `(ends, values, values_validity)` for `ree`, reusing an
    /// existing entry when `ends` and `values` match by `VortexArrayRef::ptr_eq`.
    fn get_or_decode(
        &mut self,
        ree: &vortex::array::ArrayView<'_, RunEnd>,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<(PrimitiveArray, PrimitiveArray, Mask, bool)> {
        let ends_src = ree.ends();
        let values_src = ree.values();
        if let Some(hit) = self.entries.iter().find(|entry| {
            VortexArrayRef::ptr_eq(&entry.ends_src, ends_src)
                && VortexArrayRef::ptr_eq(&entry.values_src, values_src)
        }) {
            return Ok((
                hit.ends.clone(),
                hit.values.clone(),
                hit.values_validity.clone(),
                true,
            ));
        }
        let ends = ends_src
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let values = unwrap_prim_extension(values_src.clone())
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let values_validity = values
            .as_ref()
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?
            .execute_mask(values.len(), ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let entry_bytes = usize::try_from(ends.nbytes())
            .unwrap_or(0)
            .saturating_add(usize::try_from(values.nbytes()).unwrap_or(0));
        if entry_bytes <= MAX_WORKER_RUN_END_CACHE_BYTES {
            while self.entries.len() >= MAX_WORKER_RUN_END_CACHE_ENTRIES
                || self.total_bytes.saturating_add(entry_bytes) > MAX_WORKER_RUN_END_CACHE_BYTES
            {
                let Some(evicted) = self.entries.pop_front() else {
                    break;
                };
                self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes);
            }
            let target = self.total_bytes.saturating_add(entry_bytes);
            if self.reservation.sync_exact(target).is_ok() {
                self.total_bytes = target;
                self.entries.push_back(CachedRunEndEntry {
                    ends_src: ends_src.clone(),
                    values_src: values_src.clone(),
                    ends: ends.clone(),
                    values: values.clone(),
                    values_validity: values_validity.clone(),
                    bytes: entry_bytes,
                });
            }
        }
        Ok((ends, values, values_validity, false))
    }
}

/// Prepared column source for one Vortex leaf span (`<= leaf_len` rows).
enum SpanCol {
    Primitive(PreparedPrimitiveAny),
    RunEnd {
        ends: PrimitiveArray,
        values: PrimitiveArray,
        values_validity: Mask,
        offset: usize,
    },
    Constant {
        scalar: Scalar,
    },
    DictCodes {
        lane: PreparedDictLane,
        part_id: u32,
    },
    Arrow(ArrayRef),
}

/// Executes Phase-1 parallel scan ingest once for `spec` onto `T1` + `BlockStore`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on scan, decoding, cancellation, or memory
/// admission failure.
pub(crate) async fn run_engine_ingest(
    spec: &Arc<VortexAggregateSpec>,
    plan: &Arc<EngineAggPlan>,
    context: &Arc<TaskContext>,
    metrics: &ExecutionPlanMetricsSet,
    aborted: &AtomicBool,
    cancel: &CancellationToken,
) -> DataFusionResult<Arc<EngineIngestOutput>> {
    let diag_timings = work_diagnostics_enabled();
    let ingest_metrics = EngineIngestMetrics::new(metrics, diag_timings);
    let start = diag_timings.then(std::time::Instant::now);

    let total_files: usize = spec
        .file_scan_config
        .file_groups
        .iter()
        .map(|g| g.files().len())
        .sum();
    let est_rows = estimate_rows(spec);

    if total_files == 0 {
        return Ok(Arc::new(EngineIngestOutput {
            plan: Arc::clone(plan),
            stores: Vec::new(),
            worker_parts: Vec::new(),
            num_parts: 1_usize << PARTITION_MIN_BITS,
            _reservations: Vec::new(),
        }));
    }

    let target_parts = context.session_config().target_partitions().max(1);
    let worker_count = if est_rows > 0 && est_rows <= 16_384 {
        target_parts.min(total_files.max(1))
    } else {
        target_parts
    };
    let pool = Arc::clone(context.memory_pool());
    let mut scheduler_res = FusedReservation::new("VortexAggregateExec[scheduler]", &pool);
    let scheduler = Arc::new(MorselScheduler::try_new_reserved(
        &spec.file_scan_config,
        worker_count,
        0,
        &mut scheduler_res,
    )?);
    let per_worker_grant = match pool.memory_limit() {
        MemoryLimit::Finite(limit) => limit.saturating_sub(pool.reserved()) / worker_count,
        MemoryLimit::Infinite | MemoryLimit::Unknown => usize::MAX,
    };
    let est_groups = if matches!(spec.layout, KeyLayout::Empty) {
        1
    } else if est_rows == 0 {
        0
    } else {
        (est_rows / 4).max(16)
    };
    let phase_plan = T1Plan::plan_phase(
        &plan.record,
        est_rows,
        est_groups,
        u16::try_from(worker_count).unwrap_or(u16::MAX),
        per_worker_grant,
        detect_host_machine_facts(),
    )?;
    let num_parts = 1_usize << phase_plan.common_pbits;
    let shared_eval = Arc::new(SharedDictEvalRegistry::new(&pool));
    let object_store = context
        .runtime_env()
        .object_store(&spec.file_scan_config.object_store_url)?;
    let vx_session = spec.vortex_source.vortex_session().clone();
    let _hash_only_guard =
        crate::oracle::vortex_scan::scoped_hash_only_guard_from_session(&vx_session);

    let mut join_set: JoinSet<DataFusionResult<WorkerOutput>> = JoinSet::new();
    for worker_idx in 0..worker_count {
        let mut ctx = WorkerLaunchCtx {
            worker_idx,
            phase_plan,
            spec: Arc::clone(spec),
            plan: Arc::clone(plan),
            scheduler: Arc::clone(&scheduler),
            object_store: Arc::clone(&object_store),
            vx_session: vx_session.clone(),
            pool: Arc::clone(&pool),
            cancel: cancel.clone(),
            shared_eval: Arc::clone(&shared_eval),
        };
        join_set.spawn(async move { ctx.run().await });
    }

    let outputs = collect_workers(&mut join_set, cancel).await?;
    drop(scheduler_res);
    drop(shared_eval);
    if aborted.load(AtomicOrdering::Acquire) {
        return Err(DataFusionError::Execution(
            "VortexAggregateExec aborted".to_owned(),
        ));
    }

    Ok(finalize_ingest_outputs(
        plan,
        outputs,
        num_parts,
        &ingest_metrics,
        start,
    ))
}

/// Estimates row count from attached [`VortexAccessPlan`] bounds or file
/// statistics (`0` if unavailable).
fn estimate_rows(spec: &VortexAggregateSpec) -> u64 {
    spec.file_scan_config
        .file_groups
        .iter()
        .flat_map(datafusion::datasource::physical_plan::FileGroup::files)
        .filter_map(|f| {
            if let Some(plan) = f.extensions.get::<VortexAccessPlan>() {
                if let Some(r) = plan.row_range() {
                    return Some(r.end.saturating_sub(r.start));
                }
                if let Some(ranges) = plan.row_ranges() {
                    return Some(ranges.iter().fold(0_u64, |acc, r| {
                        acc.saturating_add(r.end.saturating_sub(r.start))
                    }));
                }
            }
            f.statistics
                .as_ref()?
                .num_rows
                .get_value()
                .copied()
                .map(|r| u64::try_from(r).unwrap_or(u64::MAX))
        })
        .fold(0_u64, u64::saturating_add)
}

/// Collects all worker results, aborting siblings on first failure.
async fn collect_workers(
    join_set: &mut JoinSet<DataFusionResult<WorkerOutput>>,
    cancel: &CancellationToken,
) -> DataFusionResult<Vec<WorkerOutput>> {
    let mut workers = Vec::new();
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(Ok(w)) => workers.push(w),
            Ok(Err(e)) => {
                cancel.cancel();
                abort_and_drain_join_set(join_set).await;
                return Err(e);
            }
            Err(e) => {
                cancel.cancel();
                abort_and_drain_join_set(join_set).await;
                return Err(DataFusionError::Execution(format!(
                    "VortexAggregateExec worker join error: {e}"
                )));
            }
        }
    }
    workers.sort_by_key(|w| w.worker_idx);
    Ok(workers)
}

/// Assembles sorted worker stores, deferred text parts, and metrics.
fn finalize_ingest_outputs(
    plan: &Arc<EngineAggPlan>,
    workers: Vec<WorkerOutput>,
    num_parts: usize,
    metrics: &EngineIngestMetrics,
    start: Option<std::time::Instant>,
) -> Arc<EngineIngestOutput> {
    let mut stores = Vec::with_capacity(workers.len());
    let mut worker_parts = Vec::with_capacity(workers.len());
    let mut reservations = Vec::with_capacity(workers.len());
    for w in workers {
        metrics.files_opened.add(w.files_opened);
        metrics.scans_built.add(w.scans_built);
        metrics.segments_scanned.add(w.segments);
        metrics.bytes_read.add(w.bytes_read);
        metrics.hashes_computed.add(w.hashes);
        metrics.dict_slices.add(w.dict_slices);
        metrics.full_string_fallback_rows.add(w.fallback_rows);
        metrics.generic_decode_spans.add(w.arrow_fallback_spans);
        if let Some(counter) = &metrics.run_end_cache_hits {
            counter.add(w.run_end_cache_hits);
        }
        if let Some(counter) = &metrics.run_end_decodes {
            counter.add(w.run_end_decodes);
        }
        if let Some(store) = w.store {
            stores.push(store);
        }
        worker_parts.push(w.parts);
        reservations.push(w.text_res);
    }
    if let (Some(t0), Some(counter)) = (start, &metrics.ingest_ns) {
        counter.add(usize::try_from(t0.elapsed().as_nanos()).unwrap_or(usize::MAX));
    }
    Arc::new(EngineIngestOutput {
        plan: Arc::clone(plan),
        stores,
        worker_parts,
        num_parts,
        _reservations: reservations,
    })
}

/// Context passed into each Phase-1 worker task.
struct WorkerLaunchCtx {
    worker_idx: usize,
    phase_plan: T1PhasePlan,
    spec: Arc<VortexAggregateSpec>,
    plan: Arc<EngineAggPlan>,
    scheduler: Arc<MorselScheduler>,
    object_store: Arc<dyn object_store::ObjectStore>,
    vx_session: VortexSession,
    pool: Arc<dyn MemoryPool>,
    cancel: CancellationToken,
    shared_eval: Arc<SharedDictEvalRegistry>,
}

/// Guarded `T1` backing storage that returns its buffer to
/// [`oracle_region_depot`] after releasing its reservation on drop.
struct T1StorageGuard {
    res: TrackedReservation,
    buf: Vec<u64>,
}

impl Drop for T1StorageGuard {
    fn drop(&mut self) {
        if !self.buf.is_empty() {
            let buf = std::mem::take(&mut self.buf);
            let _ = self.res.sync_exact(0);
            oracle_region_depot().put_initialized_u64_vec(buf);
        }
    }
}

/// Lazily initialized worker `T1` allocation and backing `BlockStore`.
struct LazyT1Runtime {
    t1_buf: T1StorageGuard,
    t1_state: Option<T1State>,
    store: crate::oracle::engine::block_store::BlockStore,
}

/// Mutable `T1` + `BlockStore` sink passed into per-batch ingest.
struct WorkerT1Sink<'a> {
    t1_state: &'a mut Option<T1State>,
    t1_storage: &'a mut [u64],
    store: &'a mut crate::oracle::engine::block_store::BlockStore,
}

/// Extends `first` up to `MAX_COALESCED_AGG_ROWS` using adjacent units from
/// `claim` when eligible (`RowRange` or `ByteRange`, no `selection`), returning
/// `coalesce_units_hint` (`0` disables coalescing for subsequent morsels).
fn coalesce_first_claim_morsel(claim: &RunningClaim, first: &mut Morsel) -> u32 {
    if let Some(plan) = first.file.extensions.get::<VortexAccessPlan>() {
        if plan.selection().is_some() {
            return 0;
        }
        if let Some(r) = plan.row_range() {
            let first_rows = r.end.saturating_sub(r.start);
            if first_rows == 0 {
                return 0;
            }
            let rows_per_unit = (first_rows / u64::from(first.units).max(1)).max(1);
            let target_units =
                u32::try_from((MAX_COALESCED_AGG_ROWS / rows_per_unit).max(u64::from(first.units)))
                    .unwrap_or(u32::MAX);
            if first_rows < MAX_COALESCED_AGG_ROWS {
                let extra_units =
                    u32::try_from((MAX_COALESCED_AGG_ROWS - first_rows) / rows_per_unit)
                        .unwrap_or(u32::MAX);
                if extra_units > 0
                    && let Some(next_m) = claim.next_coalesced_morsel_bounded(extra_units)
                    && let Some(next_r) = next_m
                        .file
                        .extensions
                        .get::<VortexAccessPlan>()
                        .and_then(VortexAccessPlan::row_range)
                {
                    first
                        .file
                        .extensions
                        .insert(VortexAccessPlan::default().with_row_range(r.start..next_r.end));
                    first.units = first.units.saturating_add(next_m.units);
                }
            }
            return target_units;
        }
        return 0;
    }
    if let Some(fr) = first.file.range.clone()
        && first.units >= 1
    {
        let target_units = first.units.saturating_mul(8);
        let extra_units = target_units.saturating_sub(first.units);
        if extra_units > 0
            && let Some(next_m) = claim.next_coalesced_morsel_bounded(extra_units)
            && let Some(next_fr) = next_m.file.range.as_ref()
            && next_fr.start == fr.end
        {
            first.file.range = Some(datafusion::datasource::listing::FileRange {
                start: fr.start,
                end: next_fr.end,
            });
            first.units = first.units.saturating_add(next_m.units);
        }
        return target_units;
    }
    0
}

/// Fetches the next contiguous morsel from `claim`, coalescing non-selective
/// aggregate work up to ~65,536 rows while retaining smaller claim/granule
/// steal and cancellation boundaries.
fn next_coalesced_claim_morsel(
    claim: &RunningClaim,
    allow_coalesce: bool,
    coalesce_units_hint: &mut Option<u32>,
) -> Option<Morsel> {
    if !allow_coalesce {
        return claim.next_morsel();
    }
    match *coalesce_units_hint {
        Some(0) => claim.next_morsel(),
        Some(target_units) => claim.next_coalesced_morsel_bounded(target_units),
        None => {
            let mut first = claim.next_morsel()?;
            let hint = coalesce_first_claim_morsel(claim, &mut first);
            *coalesce_units_hint = Some(hint);
            Some(first)
        }
    }
}

impl WorkerLaunchCtx {
    /// Creates lightweight worker state with zero eager `T1`, `BlockStore`,
    /// or per-column prepared tile storage allocations until the first
    /// non-empty batch arrives.
    fn open_light_state(&self) -> (Option<MemoryReservation>, ExecutionCtx, EngineWorkerState) {
        let (pco_scratch_res, worker_session) = create_worker_execution_session(
            &self.vx_session,
            &self.pool,
            &format!("VortexAggregateExec[pco:{}]", self.worker_idx),
        );
        let worker_ctx = ExecutionCtx::new(worker_session.clone());
        let col_count = self.spec.needed_scan_cols.len() + self.spec.computed_cols.len();
        let worker = EngineWorkerState {
            spec: Arc::clone(&self.spec),
            plan: Arc::clone(&self.plan),
            pool: Arc::clone(&self.pool),
            cancel: self.cancel.clone(),
            vx_session: worker_session,
            shared_eval: Arc::clone(&self.shared_eval),
            eval_cache: DictEvalCache::default(),
            run_end_cache: WorkerRunEndCache::new(&self.pool),
            dense_bufs: (0..col_count).map(|_| None).collect(),
            prepared_lanes: (0..self.spec.needed_scan_cols.len())
                .map(|_| PreparedDecodeLane::new())
                .collect(),
            text_res: FusedReservation::new("VortexAggregateExec[text]", &self.pool),
            col_storages: (0..col_count).map(|_| None).collect(),
            bufs: TileIngestBuffers {
                dict_cache: DictValuesCache::new(&self.pool),
                text_reg: WorkerTextRegistry::new(u32::try_from(self.worker_idx).unwrap_or(0)),
                carry_rec: Vec::new(),
                carry_key: CarryKey::default(),
                carry_open: false,
                scratch_fixed: Vec::new(),
                scratch_valid: Vec::new(),
                hashes: 0,
                fallback_rows: 0,
                short_runs: false,
            },
            rows: 0,
            segments: 0,
            dict_slices: 0,
            arrow_fallback_spans: 0,
            run_end_cache_hits: 0,
            run_end_decodes: 0,
        };
        (pco_scratch_res, worker_ctx, worker)
    }

    /// Lazily allocates `T1`, `BlockStore`, and `carry_rec` upon first non-empty batch,
    /// sizing initial `T1` storage to first-batch demand instead of eagerly zero-filling
    /// the full `worker_storage_bytes` ceiling while preserving `t1_plan` partition bits.
    fn open_t1_runtime(
        &self,
        first_batch_rows: usize,
        worker: &mut EngineWorkerState,
    ) -> DataFusionResult<LazyT1Runtime> {
        let rec_bytes = self.plan.record.bytes().max(8);
        let est_first_batch = first_batch_rows.saturating_mul(rec_bytes).saturating_mul(2);
        let target = if matches!(self.spec.layout, KeyLayout::Empty) {
            MIN_T1_STORAGE_BYTES
        } else if self.spec.vortex_source.predicate().is_some() && first_batch_rows <= 4_096 {
            est_first_batch.clamp(128 << 10, 1 << 20)
        } else {
            let initial_cap = if rec_bytes > 48 { 1536 << 10 } else { 1 << 20 };
            est_first_batch.clamp(512 << 10, initial_cap)
        };
        let mut t1_bytes = self
            .phase_plan
            .worker_storage_bytes
            .min(target)
            .max(MIN_T1_STORAGE_BYTES);
        t1_bytes = (t1_bytes / 8 * 8).max(MIN_T1_STORAGE_BYTES);
        let mut t1_res = TrackedReservation::new("VortexAggregateExec[T1]", &self.pool);
        let (words, mut t1_storage) = loop {
            let words = t1_bytes / 8;
            let max_bytes = crate::oracle::memory::RegionDepot::region_bytes(t1_bytes);
            match t1_res.sync_exact(max_bytes) {
                Ok(()) => {
                    let v =
                        oracle_region_depot().try_take_initialized_u64_bounded(words, max_bytes)?;
                    break (words, v);
                }
                Err(DataFusionError::ResourcesExhausted(_)) if t1_bytes > MIN_T1_STORAGE_BYTES => {
                    let next = (t1_bytes / 2).max(MIN_T1_STORAGE_BYTES);
                    t1_bytes = (next.div_ceil(8) * 8).max(MIN_T1_STORAGE_BYTES);
                }
                Err(err) => return Err(err),
            }
        };
        t1_storage.truncate(words);
        let t1 = T1::try_open(&mut t1_storage, &self.plan.record, self.phase_plan.t1_plan)?;
        let t1_state = t1.suspend();
        let store = crate::oracle::engine::block_store::BlockStore::with_region_depot(
            1_usize << self.phase_plan.common_pbits,
            self.plan.record.words(),
            TrackedReservation::new("VortexAggregateExec[store]", &self.pool),
        )?;
        worker.bufs.carry_rec = vec![0_u64; self.plan.record.words()];
        Ok(LazyT1Runtime {
            t1_buf: T1StorageGuard {
                res: t1_res,
                buf: t1_storage,
            },
            t1_state: Some(t1_state),
            store,
        })
    }

    async fn run(&mut self) -> DataFusionResult<WorkerOutput> {
        let (pco_scratch_res, mut worker_ctx, mut worker) = self.open_light_state();
        let mut t1_runtime: Option<LazyT1Runtime> = None;

        let mut range_opener = LiveScanRangeOpener::new();
        let mut files_opened = 0_usize;
        let mut scans_built = 0_usize;
        let mut bytes_read = 0_usize;
        let allow_coalesce = self.spec.file_scan_config.limit.is_none();

        while let Some(claim) = MorselScheduler::claim_for_worker(&self.scheduler, self.worker_idx)
        {
            let mut coalesce_units_hint = None;
            while let Some(morsel) =
                next_coalesced_claim_morsel(&claim, allow_coalesce, &mut coalesce_units_hint)
            {
                if self.cancel.is_cancelled() {
                    range_opener.release();
                    return Err(DataFusionError::Execution(
                        "VortexAggregateExec cancelled".to_owned(),
                    ));
                }
                let units = morsel.units;
                scans_built = scans_built.saturating_add(1);
                bytes_read = bytes_read.saturating_add(file_scanned_bytes(&morsel.file));
                let (mut stream, rebound) = range_opener
                    .open_range(
                        &self.spec.vortex_source,
                        &self.object_store,
                        &self.spec.file_scan_config,
                        morsel.group_idx,
                        morsel.file,
                    )
                    .await?;
                if !rebound {
                    files_opened = files_opened.saturating_add(1);
                }
                let mut morsel_batches = 0_usize;
                while let Some(item) = stream.next().await {
                    if self.cancel.is_cancelled() {
                        range_opener.release();
                        return Err(DataFusionError::Execution(
                            "VortexAggregateExec cancelled".to_owned(),
                        ));
                    }
                    morsel_batches = morsel_batches.saturating_add(1);
                    let batch = item?;
                    let batch_rows = batch_row_count(&batch);
                    if batch_rows == 0 {
                        continue;
                    }
                    if t1_runtime.is_none() {
                        t1_runtime = Some(self.open_t1_runtime(batch_rows, &mut worker)?);
                    }
                    let Some(rt) = t1_runtime.as_mut() else {
                        return Err(DataFusionError::Internal(
                            "missing lazy T1 runtime".to_owned(),
                        ));
                    };
                    let mut sink = WorkerT1Sink {
                        t1_state: &mut rt.t1_state,
                        t1_storage: &mut rt.t1_buf.buf,
                        store: &mut rt.store,
                    };
                    self.ingest_one_batch(batch, &mut worker, &mut worker_ctx, &mut sink)?;
                }
                if morsel_batches == 0 && units > 0 {
                    claim.record_skipped(units);
                }
            }
        }
        range_opener.release();

        let store = if let Some(mut rt) = t1_runtime {
            let state = rt
                .t1_state
                .take()
                .ok_or_else(|| DataFusionError::Internal("missing T1 state".to_owned()))?;
            let mut t1 = T1::resume(&mut rt.t1_buf.buf, &self.plan.record, state)?;
            if worker.bufs.carry_open {
                t1.push(&worker.bufs.carry_rec, &mut rt.store)?;
                worker.bufs.hashes += 1;
                worker.bufs.carry_open = false;
            }
            t1.flush_and_drain_with_cancel(&mut rt.store, &self.cancel)?;
            drop(rt.t1_buf);
            Some(rt.store)
        } else {
            None
        };

        worker.finish_output(
            self.worker_idx,
            store,
            (files_opened, scans_built, bytes_read),
            worker_ctx,
            pco_scratch_res,
        )
    }

    fn ingest_one_batch(
        &self,
        batch: VortexScanBatch,
        worker: &mut EngineWorkerState,
        ctx: &mut ExecutionCtx,
        sink: &mut WorkerT1Sink<'_>,
    ) -> DataFusionResult<()> {
        let state = sink
            .t1_state
            .take()
            .ok_or_else(|| DataFusionError::Internal("missing T1 state".to_owned()))?;
        let mut t1 = T1::resume(sink.t1_storage, &self.plan.record, state)?;
        let res = worker.ingest_scan_batch(batch, ctx, &mut t1, sink.store);
        *sink.t1_state = Some(t1.suspend());
        res
    }
}

/// Returns row count in one [`VortexScanBatch`].
fn batch_row_count(batch: &VortexScanBatch) -> usize {
    match batch {
        VortexScanBatch::Arrow(rb) => rb.num_rows(),
        VortexScanBatch::Vortex(arr) => arr.len(),
    }
}

/// Mutable per-worker ingest scratch and prepared storage.
struct EngineWorkerState {
    spec: Arc<VortexAggregateSpec>,
    plan: Arc<EngineAggPlan>,
    pool: Arc<dyn MemoryPool>,
    cancel: CancellationToken,
    vx_session: VortexSession,
    shared_eval: Arc<SharedDictEvalRegistry>,
    eval_cache: DictEvalCache,
    run_end_cache: WorkerRunEndCache,
    dense_bufs: Vec<Option<DenseTileBuf>>,
    prepared_lanes: Vec<PreparedDecodeLane>,
    text_res: FusedReservation,
    col_storages: Vec<Option<PreparedLaneStorage>>,
    bufs: TileIngestBuffers,
    rows: u64,
    segments: usize,
    dict_slices: usize,
    arrow_fallback_spans: usize,
    run_end_cache_hits: usize,
    run_end_decodes: usize,
}

impl EngineWorkerState {
    fn finish_output(
        mut self,
        worker_idx: usize,
        store: Option<crate::oracle::engine::block_store::BlockStore>,
        scan_stats: (usize, usize, usize),
        worker_ctx: ExecutionCtx,
        pco_scratch_res: Option<MemoryReservation>,
    ) -> DataFusionResult<WorkerOutput> {
        let (files_opened, scans_built, bytes_read) = scan_stats;
        let heap_bytes = self.bufs.text_reg.heap_bytes();
        if heap_bytes > 0 {
            self.text_res.sync_exact(heap_bytes)?;
        }
        let text_res = self.text_res;
        let parts = self.bufs.text_reg.into_parts();
        let segments = self.segments;
        let hashes = self.bufs.hashes;
        let dict_slices = self.dict_slices;
        let fallback_rows = self.bufs.fallback_rows;
        let arrow_fallback_spans = self.arrow_fallback_spans;
        let run_end_cache_hits = self.run_end_cache_hits;
        let run_end_decodes = self.run_end_decodes;
        drop(self.run_end_cache);
        drop(worker_ctx);
        drop(self.vx_session);
        drop(pco_scratch_res);
        Ok(WorkerOutput {
            worker_idx,
            store,
            parts,
            text_res,
            segments,
            hashes,
            dict_slices,
            fallback_rows,
            arrow_fallback_spans,
            run_end_cache_hits,
            run_end_decodes,
            files_opened,
            scans_built,
            bytes_read,
        })
    }

    fn ingest_scan_batch(
        &mut self,
        batch: VortexScanBatch,
        ctx: &mut ExecutionCtx,
        t1: &mut T1<'_>,
        store: &mut crate::oracle::engine::block_store::BlockStore,
    ) -> DataFusionResult<()> {
        if !self.spec.computed_cols.is_empty() {
            return self.ingest_with_computed_cols(batch, ctx, t1, store);
        }
        match batch {
            VortexScanBatch::Arrow(rb) => self.ingest_arrow_batch(&rb, ctx, t1, store),
            VortexScanBatch::Vortex(arr) => self.ingest_vortex_array(arr, ctx, t1, store),
        }
    }

    fn ingest_with_computed_cols(
        &mut self,
        batch: VortexScanBatch,
        ctx: &mut ExecutionCtx,
        t1: &mut T1<'_>,
        store: &mut crate::oracle::engine::block_store::BlockStore,
    ) -> DataFusionResult<()> {
        let segs = peel_scan_batch_with_prepared_lanes(
            batch,
            &self.spec.needed_scan_cols,
            None,
            &mut self.prepared_lanes,
            ctx,
        )?;
        for mut seg in segs {
            self.segments += 1;
            self.rows = self.rows.saturating_add(seg.len as u64);
            let mut eval_ctx = DictEvalCtx {
                cache: &mut self.eval_cache,
                shared_eval: &self.shared_eval,
                shared_dicts: None,
                session: &self.vx_session,
                ctx,
            };
            materialize_computed_cols(&mut seg, &self.spec.computed_cols, &mut eval_ctx)?;
            self.ingest_decoded_segment(&seg, ctx, t1, store)?;
            self.eval_cache.release_segment_reservations();
        }
        Ok(())
    }

    fn ingest_arrow_batch(
        &mut self,
        rb: &arrow::record_batch::RecordBatch,
        ctx: &mut ExecutionCtx,
        t1: &mut T1<'_>,
        store: &mut crate::oracle::engine::block_store::BlockStore,
    ) -> DataFusionResult<()> {
        if rb.num_rows() == 0 {
            return Ok(());
        }
        self.segments += 1;
        self.rows = self.rows.saturating_add(rb.num_rows() as u64);
        let cols: Vec<SpanCol> = self
            .spec
            .needed_scan_cols
            .iter()
            .map(|&idx| SpanCol::Arrow(Arc::clone(rb.column(idx))))
            .collect();
        self.ingest_span_cols(&cols, rb.num_rows(), None, ctx, t1, store)
    }

    fn ingest_vortex_array(
        &mut self,
        arr: vortex::array::ArrayRef,
        ctx: &mut ExecutionCtx,
        t1: &mut T1<'_>,
        store: &mut crate::oracle::engine::block_store::BlockStore,
    ) -> DataFusionResult<()> {
        if arr.is_empty() {
            return Ok(());
        }
        let mut leaves = Vec::new();
        let mut field_spans = Vec::new();
        peel_chunked_and_slice(&arr, 0, arr.len(), 0, &mut leaves);
        for (leaf, leaf_off, leaf_len, _) in leaves {
            if leaf_len == 0 {
                continue;
            }
            if self.cancel.is_cancelled() {
                return Err(DataFusionError::Execution(
                    "VortexAggregateExec cancelled".to_owned(),
                ));
            }
            self.segments += 1;
            let struct_arr = leaf
                .as_opt::<vortex::array::arrays::Struct>()
                .ok_or_else(|| {
                    DataFusionError::Execution("expected Struct leaf in VortexScanBatch".to_owned())
                })?;
            let struct_valid = struct_arr
                .validity()
                .map_err(|e| DataFusionError::External(Box::new(e)))?
                .slice(leaf_off..(leaf_off + leaf_len))
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let leaf_valid = [struct_valid];
            self.rows = self.rows.saturating_add(leaf_len as u64);

            let num_cols = self.spec.needed_scan_cols.len();
            let mut span_cols = Vec::with_capacity(num_cols);
            for proj_col in 0..num_cols {
                let scan_idx = self.spec.needed_scan_cols[proj_col];
                let raw_field = struct_arr.unmasked_field(scan_idx);
                field_spans.clear();
                peel_chunked_and_slice(raw_field, leaf_off, leaf_len, 0, &mut field_spans);
                let col = if field_spans.len() == 1 {
                    let (field_leaf, off, len, _) = &field_spans[0];
                    self.prepare_span_col_window(
                        proj_col,
                        field_leaf,
                        (*off, *len),
                        &leaf_valid,
                        ctx,
                    )?
                } else {
                    let peeled_field = peel_single_field_span(raw_field, leaf_off, leaf_len)?;
                    self.prepare_span_col_window(
                        proj_col,
                        &peeled_field,
                        (0, leaf_len),
                        &leaf_valid,
                        ctx,
                    )?
                };
                span_cols.push(col);
            }
            self.ingest_span_cols(&span_cols, leaf_len, Some(&leaf_valid), ctx, t1, store)?;
        }
        Ok(())
    }

    fn prepare_span_col_window(
        &mut self,
        proj_col: usize,
        field_arr: &vortex::array::ArrayRef,
        span: (usize, usize),
        ancestors: &[Validity],
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<SpanCol> {
        let (mut cur_off, len) = span;
        let mut cur = unwrap_shared(field_arr.clone());
        while let Some(sliced) = cur.as_opt::<Slice>() {
            cur_off += sliced.slice_range().start;
            cur = unwrap_shared(sliced.child().clone());
        }
        let slice_if_needed = |base: VortexArrayRef| -> DataFusionResult<VortexArrayRef> {
            if cur_off == 0 && len == base.len() {
                Ok(base)
            } else {
                base.slice(cur_off..(cur_off + len))
                    .map_err(|e| DataFusionError::External(Box::new(e)))
            }
        };
        let is_str_key = self.plan.str_proj_col == Some(proj_col);
        if is_str_key {
            let narrowed = slice_if_needed(cur.clone())?;
            if let Some((lane, text_part, _)) = open_prepared_dict_lane_and_part(
                &narrowed,
                ancestors,
                self.plan.fp_keys,
                &self.pool,
                &self.cancel,
                &self.vx_session,
                ctx,
            )? {
                self.dict_slices += 1;
                let part_id = self.bufs.text_reg.push_part(text_part)?;
                return Ok(SpanCol::DictCodes { lane, part_id });
            }
        }
        if !is_str_key
            && let Some(c) = cur.as_opt::<Constant>()
            && (c.scalar().is_null()
                || c.scalar()
                    .as_primitive_opt()
                    .is_some_and(|p| p.ptype() != PType::F16))
        {
            return Ok(SpanCol::Constant {
                scalar: c.scalar().clone(),
            });
        }
        let unwrapped = unwrap_prim_extension(cur.clone());
        if !is_str_key
            && let Some(ree) = unwrapped.as_opt::<RunEnd>()
            && matches!(
                unwrap_prim_extension(ree.values().clone()).dtype(),
                DType::Primitive(p, _) if !matches!(p, PType::F16)
            )
        {
            let (ends, values, values_validity, hit) =
                self.run_end_cache.get_or_decode(&ree, ctx)?;
            if hit {
                self.run_end_cache_hits += 1;
            } else {
                self.run_end_decodes += 1;
            }
            return Ok(SpanCol::RunEnd {
                ends,
                values,
                values_validity,
                offset: cur_off,
            });
        }
        if !is_str_key
            && matches!(unwrapped.dtype(), DType::Primitive(_, _))
            && let Some(prim) =
                PreparedPrimitiveAny::try_open(slice_if_needed(unwrapped)?, ancestors, ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
        {
            return Ok(SpanCol::Primitive(prim));
        }
        self.arrow_fallback_spans += 1;
        let arr = slice_if_needed(cur)?
            .execute_arrow(None, ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        Ok(SpanCol::Arrow(arr))
    }

    fn ingest_decoded_segment(
        &mut self,
        seg: &DecodedSegment,
        ctx: &mut ExecutionCtx,
        t1: &mut T1<'_>,
        store: &mut crate::oracle::engine::block_store::BlockStore,
    ) -> DataFusionResult<()> {
        if seg.len == 0 {
            return Ok(());
        }
        let mut span_cols = Vec::with_capacity(seg.columns.len());
        for (col_idx, col) in seg.columns.iter().enumerate() {
            let is_str_key = self.plan.str_proj_col == Some(col_idx);
            span_cols.push(self.vortex_col_to_span_col(col, col_idx, is_str_key, ctx)?);
        }
        self.ingest_span_cols(&span_cols, seg.len, None, ctx, t1, store)
    }

    fn vortex_col_to_span_col(
        &mut self,
        col: &VortexColumn,
        proj_col: usize,
        is_str_key: bool,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<SpanCol> {
        if is_str_key
            && let VortexColumn::Dict {
                codes,
                values,
                compacted: None,
                offset,
                len: d_len,
                ..
            } = col
        {
            let raw_codes = codes.to_array_ref();
            let sliced_codes = if *offset == 0 && *d_len == raw_codes.len() {
                raw_codes
            } else {
                raw_codes
                    .slice(*offset..(*offset + *d_len))
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            if let Ok(dict_arr) =
                vortex::array::arrays::DictArray::try_new(sliced_codes, values.clone())
                && let Some((lane, text_part, _)) = open_prepared_dict_lane_and_part(
                    &dict_arr.into_array(),
                    &[],
                    self.plan.fp_keys,
                    &self.pool,
                    &self.cancel,
                    &self.vx_session,
                    ctx,
                )?
            {
                self.dict_slices += 1;
                let part_id = self.bufs.text_reg.push_part(text_part)?;
                return Ok(SpanCol::DictCodes { lane, part_id });
            }
        }
        if !is_str_key && let Some(span_col) = try_vortex_non_str_col_to_span(col, ctx)? {
            return Ok(span_col);
        }
        self.arrow_fallback_spans += 1;
        let target_dt = arrow_type_for_proj_col(&self.spec, proj_col);
        let arr = vortex_col_to_arrow_slice(col, &target_dt, ctx)?;
        Ok(SpanCol::Arrow(arr))
    }

    fn ingest_span_cols(
        &mut self,
        cols: &[SpanCol],
        len: usize,
        ancestors: Option<&[Validity]>,
        ctx: &mut ExecutionCtx,
        t1: &mut T1<'_>,
        store: &mut crate::oracle::engine::block_store::BlockStore,
    ) -> DataFusionResult<()> {
        let mut ancestor_valid = [true; TILE_ROWS];
        let has_nullable_ancestors = ancestors.is_some_and(|ancs| {
            ancs.iter()
                .any(|v| !matches!(v, Validity::NonNullable | Validity::AllValid))
        });
        let mut tile_off = 0_usize;
        while tile_off < len {
            if tile_off > 0 && tile_off.is_multiple_of(8 * TILE_ROWS) && self.cancel.is_cancelled()
            {
                return Err(DataFusionError::Execution(
                    "VortexAggregateExec cancelled".to_owned(),
                ));
            }
            let tile_end = (tile_off + TILE_ROWS).min(len);
            let tile_len = tile_end - tile_off;
            if has_nullable_ancestors && let Some(ancs) = ancestors {
                compute_ancestor_valid_slice(
                    ancs,
                    tile_off..tile_end,
                    &mut ancestor_valid[..tile_len],
                    ctx,
                )?;
            }
            self.ingest_tile(
                cols,
                tile_off..tile_end,
                &ancestor_valid[..tile_len],
                ctx,
                t1,
                store,
            )?;
            tile_off = tile_end;
        }
        let heap_bytes = self.bufs.text_reg.heap_bytes();
        if heap_bytes > 0 {
            self.text_res.sync_exact(heap_bytes)?;
        }
        Ok(())
    }

    fn ingest_tile(
        &mut self,
        cols: &[SpanCol],
        rows: std::ops::Range<usize>,
        ancestor_valid: &[bool],
        ctx: &mut ExecutionCtx,
        t1: &mut T1<'_>,
        store: &mut crate::oracle::engine::block_store::BlockStore,
    ) -> DataFusionResult<()> {
        const DUMMY_TILE_COL: TileCol<'static> = TileCol::RunEnd {
            bits: &[],
            valid: &[],
            ptype: PType::U64,
        };
        let tile_len = rows.len();
        let mut storages_vec = std::mem::take(&mut self.col_storages);
        let mut dense_bufs_vec = std::mem::take(&mut self.dense_bufs);
        let mut stack_cols = [DUMMY_TILE_COL; 16];
        let mut heap_cols = if cols.len() > stack_cols.len() {
            vec![DUMMY_TILE_COL; cols.len()]
        } else {
            Vec::new()
        };
        let tile_cols_buf = if cols.len() <= stack_cols.len() {
            &mut stack_cols[..cols.len()]
        } else {
            &mut heap_cols[..cols.len()]
        };
        let mut open_res = Ok(());
        for (idx, (col, (storage_opt, re_buf_opt))) in cols
            .iter()
            .zip(storages_vec.iter_mut().zip(dense_bufs_vec.iter_mut()))
            .enumerate()
        {
            match open_tile_col(
                col,
                rows.clone(),
                ancestor_valid,
                storage_opt,
                re_buf_opt,
                Some(&self.pool),
            ) {
                Ok(tc) => tile_cols_buf[idx] = tc,
                Err(e) => {
                    open_res = Err(e);
                    break;
                }
            }
        }
        let res = match open_res {
            Ok(()) => push_decoded_tile_fast(
                &self.plan,
                &self.spec.aggs,
                tile_cols_buf,
                tile_len,
                &mut self.bufs,
                ctx,
                TileSink { t1, store },
            ),
            Err(e) => Err(e),
        };
        self.col_storages = storages_vec;
        self.dense_bufs = dense_bufs_vec;
        res
    }
}

/// Decodes one [`SpanCol`] range into a borrowed [`TileCol`], lazily admitting
/// and allocating `storage_opt` or `re_buf_opt` on demand against `pool`.
fn open_tile_col<'a>(
    col: &'a SpanCol,
    rows: std::ops::Range<usize>,
    ancestor_valid: &'a [bool],
    storage_opt: &'a mut Option<PreparedLaneStorage>,
    re_buf_opt: &'a mut Option<DenseTileBuf>,
    pool: Option<&Arc<dyn MemoryPool>>,
) -> DataFusionResult<TileCol<'a>> {
    let tile_len = rows.len();
    match col {
        SpanCol::Primitive(prim) => {
            let storage = match storage_opt {
                Some(s) => s,
                None => storage_opt.insert(PreparedLaneStorage::try_new(None)?),
            };
            prim.decode_tile(rows, storage)
                .map(TileCol::Primitive)
                .map_err(|e| DataFusionError::External(Box::new(e)))
        }
        SpanCol::RunEnd {
            ends,
            values,
            values_validity,
            offset,
        } => {
            let re_buf = match re_buf_opt {
                Some(b) => b,
                None => re_buf_opt.insert(DenseTileBuf::try_new_valid(pool)?),
            };
            decode_run_end_tile(
                (ends, values, values_validity, *offset),
                rows,
                ancestor_valid,
                re_buf,
            )?;
            let bits = re_buf.bits.as_deref().expect("RunEnd bits initialized");
            Ok(TileCol::RunEnd {
                bits: &bits[..tile_len],
                valid: &re_buf.valid[..tile_len],
                ptype: values.ptype(),
            })
        }
        SpanCol::Constant { scalar } => Ok(TileCol::Constant {
            scalar,
            ancestor_valid,
        }),
        SpanCol::DictCodes { lane, part_id } => {
            let storage = match storage_opt {
                Some(s) => s,
                None => storage_opt.insert(PreparedLaneStorage::try_new(None)?),
            };
            lane.decode_codes_tile(rows, storage)
                .map(|tile| TileCol::Dict {
                    tile,
                    lane,
                    part_id: *part_id,
                })
                .map_err(|e| DataFusionError::External(Box::new(e)))
        }
        SpanCol::Arrow(arr) => {
            let arr = arr.as_ref();
            Ok(
                bind_arrow_int_tile_in(arr, rows.clone(), ancestor_valid, re_buf_opt, pool)?
                    .map_or(
                        TileCol::Arrow {
                            arr,
                            offset: rows.start,
                            ancestor_valid,
                        },
                        TileCol::Primitive,
                    ),
            )
        }
    }
}

/// Borrowed inputs for [`bind_arrow_tile`].
struct ArrowTileBindCtx<'a, 'b> {
    arr: &'a dyn arrow::array::Array,
    rows: std::ops::Range<usize>,
    ancestor_valid: &'b [bool],
    re_buf_opt: &'a mut Option<DenseTileBuf>,
    pool: Option<&'b Arc<dyn MemoryPool>>,
}

/// Binds one tile of a plain Arrow integer array as a typed prepared tile that
/// borrows the Arrow values zero-copy, admitting any 1 KiB validity mask against
/// `pool` without allocating the 8 KiB `RunEnd` value buffer.
fn bind_arrow_int_tile_in<'a>(
    arr: &'a dyn arrow::array::Array,
    rows: std::ops::Range<usize>,
    ancestor_valid: &[bool],
    re_buf_opt: &'a mut Option<DenseTileBuf>,
    pool: Option<&Arc<dyn MemoryPool>>,
) -> DataFusionResult<Option<PreparedPrimitiveTile<'a>>> {
    use arrow::datatypes::{
        Int8Type, Int16Type, Int32Type, Int64Type, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
    };
    let cx = ArrowTileBindCtx {
        arr,
        rows,
        ancestor_valid,
        re_buf_opt,
        pool,
    };
    Ok(match arr.data_type() {
        DataType::Int8 => bind_arrow_tile::<Int8Type>(cx)?.map(PreparedPrimitiveTile::I8),
        DataType::Int16 => bind_arrow_tile::<Int16Type>(cx)?.map(PreparedPrimitiveTile::I16),
        DataType::Int32 => bind_arrow_tile::<Int32Type>(cx)?.map(PreparedPrimitiveTile::I32),
        DataType::Int64 => bind_arrow_tile::<Int64Type>(cx)?.map(PreparedPrimitiveTile::I64),
        DataType::UInt8 => bind_arrow_tile::<UInt8Type>(cx)?.map(PreparedPrimitiveTile::U8),
        DataType::UInt16 => bind_arrow_tile::<UInt16Type>(cx)?.map(PreparedPrimitiveTile::U16),
        DataType::UInt32 => bind_arrow_tile::<UInt32Type>(cx)?.map(PreparedPrimitiveTile::U32),
        DataType::UInt64 => bind_arrow_tile::<UInt64Type>(cx)?.map(PreparedPrimitiveTile::U64),
        _ => None,
    })
}

/// Test-only unbounded wrapper for [`bind_arrow_int_tile_in`].
///
/// # Panics
///
/// Panics if the unbounded bind returns an error.
#[cfg(test)]
pub(super) fn bind_arrow_int_tile<'a>(
    arr: &'a dyn arrow::array::Array,
    rows: std::ops::Range<usize>,
    ancestor_valid: &[bool],
    re_buf_opt: &'a mut Option<DenseTileBuf>,
) -> Option<PreparedPrimitiveTile<'a>> {
    bind_arrow_int_tile_in(arr, rows, ancestor_valid, re_buf_opt, None)
        .expect("unbounded test arrow tile bind")
}

/// Borrows `rows` of an Arrow primitive array as a [`PrimitiveTile`] whose
/// validity is the conjunction of the Arrow null buffer and `ancestor_valid`.
/// Returns `Ok(None)` when `arr` is not a `PrimitiveArray<T>`.
fn bind_arrow_tile<'a, T: arrow::datatypes::ArrowPrimitiveType>(
    cx: ArrowTileBindCtx<'a, '_>,
) -> DataFusionResult<Option<PrimitiveTile<'a, T::Native>>> {
    use arrow::array::{Array as _, AsArray as _};
    let ArrowTileBindCtx {
        arr,
        rows,
        ancestor_valid,
        re_buf_opt,
        pool,
    } = cx;
    let Some(prim) = arr.as_primitive_opt::<T>() else {
        return Ok(None);
    };
    let values = &prim.values()[rows.clone()];
    let nulls = prim
        .nulls()
        .filter(|n| n.slice(rows.start, rows.len()).null_count() > 0);
    if nulls.is_none() && ancestor_valid.iter().all(|v| *v) {
        return Ok(Some(PrimitiveTile {
            values,
            validity: TileValidity::AllValid,
        }));
    }
    let buf = match re_buf_opt {
        Some(b) => b,
        None => re_buf_opt.insert(DenseTileBuf::try_new_valid(pool)?),
    };
    for (i, (dst, anc)) in buf.valid.iter_mut().zip(ancestor_valid).enumerate() {
        *dst = *anc && nulls.is_none_or(|n| n.is_valid(rows.start + i));
    }
    Ok(Some(PrimitiveTile {
        values,
        validity: TileValidity::Mask(&buf.valid[..rows.len()]),
    }))
}

/// Tries to adapt a non-string [`VortexColumn`] directly to [`SpanCol`]
/// without Arrow materialization.
fn try_vortex_non_str_col_to_span(
    col: &VortexColumn,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<SpanCol>> {
    match col {
        VortexColumn::Constant { scalar, .. }
            if scalar.is_null()
                || scalar
                    .as_primitive_opt()
                    .is_some_and(|p| p.ptype() != PType::F16) =>
        {
            Ok(Some(SpanCol::Constant {
                scalar: scalar.clone(),
            }))
        }
        VortexColumn::RunEnd {
            ends,
            values,
            values_validity,
            offset,
            ..
        } if !matches!(values.ptype(), PType::F16) => Ok(Some(SpanCol::RunEnd {
            ends: ends.clone(),
            values: values.clone(),
            values_validity: values_validity.clone(),
            offset: *offset,
        })),
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            len,
        } => open_prepared_primitive_window(
            array.clone().into_array(),
            validity,
            (*offset, *len),
            ctx,
        ),
        VortexColumn::PackedPrimitive {
            array,
            validity,
            offset,
            len,
        } if matches!(array.dtype(), DType::Primitive(_, _)) => {
            open_prepared_primitive_window(array.clone(), validity, (*offset, *len), ctx)
        }
        _ => Ok(None),
    }
}

/// Opens a [`PreparedPrimitiveAny`] window from an already-peeled primitive
/// or FastLanes-packed source array and aligned validity mask.
fn open_prepared_primitive_window(
    array: VortexArrayRef,
    validity: &Mask,
    span: (usize, usize),
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<SpanCol>> {
    let (offset, len) = span;
    let narrowed = if offset == 0 && len == array.len() {
        array
    } else {
        array
            .slice(offset..(offset + len))
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };
    let anc = (!validity.all_true()).then(|| {
        [Validity::from_mask(
            validity.slice(offset..(offset + len)),
            Nullability::Nullable,
        )]
    });
    let anc_slice = anc.as_ref().map_or(&[][..], |a| &a[..]);
    Ok(PreparedPrimitiveAny::try_open(narrowed, anc_slice, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .map(SpanCol::Primitive))
}

fn arrow_type_for_proj_col(spec: &VortexAggregateSpec, proj_col: usize) -> DataType {
    for agg in &spec.aggs {
        if agg.proj_col() == Some(proj_col) {
            match agg {
                AggKind::Sum { input_type, .. } | AggKind::Avg { input_type, .. } => {
                    return input_type.clone();
                }
                AggKind::Min { data_type, .. }
                | AggKind::Max { data_type, .. }
                | AggKind::Count {
                    input_type: data_type,
                    ..
                } => return data_type.clone(),
                _ => {}
            }
        }
    }
    if let Some(cols) = match &spec.layout {
        KeyLayout::FixedU32(s) | KeyLayout::FixedU64(s) | KeyLayout::FixedU128(s) => Some(&s.cols),
        KeyLayout::FixedPlusStr(s) => Some(&s.fixed_schema.cols),
        _ => None,
    } && let Some(c) = cols.iter().find(|c| c.proj_col == proj_col)
    {
        return c.data_type.clone();
    }
    if let KeyLayout::GermanStr(s) = &spec.layout
        && s.proj_col == proj_col
    {
        return s.data_type.clone();
    }
    if let KeyLayout::FixedPlusStr(s) = &spec.layout
        && s.str_col.proj_col == proj_col
    {
        return s.str_col.data_type.clone();
    }
    DataType::Utf8
}

/// Evaluates combined validity across ancestor Vortex masks for `range`.
fn compute_ancestor_valid_slice(
    ancestors: &[Validity],
    range: std::ops::Range<usize>,
    out: &mut [bool],
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<()> {
    out.fill(true);
    for v in ancestors {
        if matches!(v, Validity::NonNullable | Validity::AllValid) {
            continue;
        }
        if matches!(v, Validity::AllInvalid) {
            out.fill(false);
            return Ok(());
        }
        let sliced = v
            .slice(range.clone())
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let mask = sliced
            .execute_mask(range.len(), ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        for (i, dst) in out.iter_mut().enumerate() {
            *dst &= mask.value(i);
        }
    }
    Ok(())
}

/// `T1` phase planning and decoded-tile ingest tests, plus plan and ingest
/// helpers shared with sibling tile-ingest tests.
#[cfg(test)]
pub(super) mod t1_phase_tests {
    use super::*;
    use crate::oracle::engine::t1::{MachineFacts, PARTITION_WIDE_MIN_BITS};
    use crate::oracle::engine::{RecordDesc, SlotKind};

    #[test]
    fn plan_phase_exercises_32_48_64_byte_records_and_reduces_flushes() {
        for rec_words in [4_usize, 6, 8] {
            let slots = vec![SlotKind::Count; rec_words - 1];
            let desc = RecordDesc::try_new(1, 1, &slots, Some(0), false).expect("desc");
            assert_eq!(desc.bytes(), rec_words * 8);
            for width in [2_u16, 8, 16] {
                let p = T1Plan::plan_phase(
                    &desc,
                    5_000_000,
                    1_250_000,
                    width,
                    1 << 30,
                    MachineFacts::reference(),
                )
                .expect("plan_phase");
                assert!(p.worker_storage_bytes >= (2 << 20));
                assert_eq!(p.t1_plan.width, width);
                assert_eq!(p.t1_plan.pinned_partition_bits, Some(p.common_pbits));
                let mut buf = vec![0_u64; p.worker_storage_bytes / 8];
                let t1 = T1::try_open(&mut buf, &desc, p.t1_plan).expect("open");
                assert!(t1.geometry().block_recs >= 100);
                assert!(t1.geometry().cap >= 1024);
            }
        }
    }

    #[test]
    fn plan_phase_handles_missing_stats_and_tight_grants_safely() {
        let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
        let missing = T1Plan::plan_phase(&desc, 0, 0, 16, 1 << 30, MachineFacts::reference())
            .expect("missing stats");
        assert!(missing.common_pbits >= PARTITION_WIDE_MIN_BITS);
        let mut buf = vec![0_u64; missing.worker_storage_bytes / 8];
        let mut t1_a = T1::try_open(&mut buf, &desc, missing.t1_plan).expect("open a");
        let mut buf_b = vec![0_u64; missing.worker_storage_bytes / 8];
        let t1_b = T1::try_open(&mut buf_b, &desc, missing.t1_plan).expect("open b");
        assert_eq!(t1_a.geometry().parts, t1_b.geometry().parts);

        let mut sink = crate::oracle::engine::block_store::BlockStore::new(
            t1_a.geometry().parts,
            desc.words(),
            TrackedReservation::new(
                "test_sink",
                &(Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(
                    16 << 20,
                )) as Arc<dyn MemoryPool>),
            ),
        )
        .expect("sink");
        for i in 0..5_000_u64 {
            t1_a.push(&[i, 1], &mut sink).expect("push");
        }
        assert!(t1_a.flushes() <= 1);
        assert!(
            T1Plan::plan_phase(&desc, 1_000, 100, 4, 8 << 10, MachineFacts::reference()).is_err()
        );
    }

    /// Verifies run-end decodes are cached per worker and run-end and constant
    /// tiles extract the same slot bits and `f64` values as Arrow.
    #[test]
    fn run_end_and_constant_span_cols_cache_and_match_arrow_extraction() {
        use datafusion::execution::memory_pool::GreedyMemoryPool;
        use vortex::array::VortexSessionExecute as _;
        let mut ctx = crate::oracle::vortex_scan::oracle_vortex_session().create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
        let mut cache = WorkerRunEndCache::new(&pool);
        let ends = PrimitiveArray::from_iter([3_u64, 6, 10]).into_array();
        let vals = PrimitiveArray::from_iter([100_i32, -50, 200]).into_array();
        let ree = RunEnd::try_new(ends, vals, &mut ctx)
            .expect("r")
            .into_array();
        let view = ree.as_opt::<RunEnd>().expect("view");
        let (e1, v1, m1, h1) = cache.get_or_decode(&view, &mut ctx).expect("d1");
        assert!(!h1 && cache.get_or_decode(&view, &mut ctx).expect("d2").3);
        let (mut buf, anc) = (DenseTileBuf::default(), [true; 4]);
        decode_run_end_tile((&e1, &v1, &m1, 2), 0..4, &anc, &mut buf).expect("tile");
        let tile = TileCol::RunEnd {
            bits: &buf.bits.as_deref().expect("RunEnd bits")[..4],
            valid: &buf.valid[..4],
            ptype: PType::I32,
        };
        assert_eq!(
            extract_numeric_slot_bits(&tile, 0, &DataType::Int32, &DataType::Int64).expect("0"),
            Some(100)
        );
        assert_eq!(
            extract_numeric_slot_bits(&tile, 2, &DataType::Int32, &DataType::Int64).expect("2"),
            Some((-50_i64).cast_unsigned())
        );
        assert_eq!(
            extract_f64_value(&tile, 1, &DataType::Int32).expect("f"),
            Some(-50.0)
        );
        let c_scalar = Scalar::from(42_i64);
        let c_tile = TileCol::Constant {
            scalar: &c_scalar,
            ancestor_valid: &anc,
        };
        assert_eq!(
            extract_numeric_slot_bits(&c_tile, 2, &DataType::Int64, &DataType::Int64).expect("c"),
            Some(42)
        );
    }

    /// Verifies coalesced claims cap a morsel at [`MAX_COALESCED_AGG_ROWS`]
    /// and uncoalesced claims keep one 8,192-unit morsel.
    #[test]
    fn coalesced_claim_morsels_cap_rows_and_uncoalesced_claims_do_not_merge() {
        let mut file = datafusion::datasource::listing::PartitionedFile::new("a4.vortex", 4 << 20);
        file.extensions
            .insert(VortexAccessPlan::default().with_row_range(0..600_000));
        let spec = test_agg_spec(
            &[("v", DataType::Int64, false)],
            vec![file],
            KeyLayout::Empty,
            (vec![], 1),
        );
        let sched = Arc::new(MorselScheduler::new(&spec.file_scan_config, 2));
        let c0 = MorselScheduler::claim_for_worker(&sched, 0).expect("c0");
        let mut hint = None;
        let m1 = next_coalesced_claim_morsel(&c0, true, &mut hint).expect("m1");
        let r1 = m1
            .file
            .extensions
            .get::<VortexAccessPlan>()
            .and_then(VortexAccessPlan::row_range)
            .expect("r");
        assert_eq!(r1.end - r1.start, MAX_COALESCED_AGG_ROWS);
        assert_eq!(m1.units, 65_536);
        let c1 = MorselScheduler::claim_for_worker(&sched, 1).expect("c1");
        let m2 = next_coalesced_claim_morsel(&c1, false, &mut None).expect("m2");
        assert_eq!(m2.units, 8_192);
    }

    /// Row estimates use the access plan's row range, not the file's exact row statistics.
    #[test]
    fn estimate_rows_respects_vortex_access_plan_bounds() {
        let mut f = datafusion::datasource::listing::PartitionedFile::new("bounded.vortex", 1024);
        f.statistics = Some(Arc::new(datafusion::common::Statistics {
            num_rows: datafusion::common::stats::Precision::Exact(1_000_000),
            ..Default::default()
        }));
        f.extensions
            .insert(VortexAccessPlan::default().with_row_range(25..125));
        let fields = [("v", DataType::Int64, false)];
        let spec = test_agg_spec(&fields, vec![f], KeyLayout::Empty, (vec![], 1));
        assert_eq!(estimate_rows(&spec), 100);
    }

    /// Final spec over in-memory `files` of `(name, type, nullable)` `fields`, keyed by `layout`,
    /// that averages every field after the first as nullable `Int64`, then counts rows.
    ///
    /// # Panics
    /// Panics if the in-memory store URL fails to parse.
    fn test_agg_spec(
        fields: &[(&str, DataType, bool)],
        files: Vec<datafusion::datasource::listing::PartitionedFile>,
        layout: KeyLayout,
        (needed_scan_cols, output_partitions): (Vec<usize>, usize),
    ) -> VortexAggregateSpec {
        use arrow::datatypes::{Field, Schema};
        use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
        use vortex_datafusion::VortexSource;
        let field = |(n, dt, null): &(&str, DataType, bool)| Field::new(*n, dt.clone(), *null);
        let schema = Arc::new(Schema::new(fields.iter().map(field).collect::<Vec<_>>()));
        let session = crate::oracle::vortex_scan::oracle_vortex_session();
        let source = Arc::new(VortexSource::new(Arc::clone(&schema).into(), session));
        let url = datafusion::datasource::object_store::ObjectStoreUrl::parse("memory://t");
        let cfg = FileScanConfigBuilder::new(url.expect("url"), Arc::clone(&source) as _)
            .with_file_groups(vec![FileGroup::new(files)])
            .build();
        let aggs = (1..schema.fields().len()).map(|proj_col| AggKind::Avg {
            proj_col,
            input_type: DataType::Int64,
            input_nullable: true,
        });
        let aggs: Vec<_> = aggs.chain([AggKind::CountStar]).collect();
        VortexAggregateSpec {
            file_scan_config: cfg,
            vortex_source: source,
            needed_scan_cols,
            computed_cols: vec![],
            layout,
            scatter_spec: crate::oracle::vortex_engine::agg_state::ScatterSpec::build(&aggs),
            aggs,
            output_mode: crate::oracle::vortex_engine::agg_state::AggregateOutputMode::Final,
            having: vec![],
            top_k: None,
            unordered_limit: None,
            output_partitions,
            output_schema: schema,
        }
    }

    /// Fixed-plus-string plan over a nullable `Int64` key and a Utf8 key with `COUNT(*)`, then
    /// `SUM`, `AVG`, `MIN`, and `MAX` riders over an `Int64` value (proj col 2).
    ///
    /// # Panics
    /// Panics if the six-slot record layout is invalid.
    fn build_register_tile_test_plan() -> (EngineAggPlan, Vec<AggKind>) {
        let slots = [
            SlotKind::Count,
            SlotKind::SumI64,
            SlotKind::AvgF64,
            SlotKind::MinI64,
            SlotKind::MaxI64,
            SlotKind::MinCode,
        ];
        let plan = EngineAggPlan {
            str_rep_slot_idx: Some(5),
            agg_slot_indices: vec![0, 1, 2, 3, 4],
            record: RecordDesc::try_new(5, 5, &slots, Some(0), true).expect("desc"),
            ..dict_count_plan(&[(0, DataType::Int64, true)])
        };
        let aggs = vec![
            AggKind::CountStar,
            AggKind::Sum {
                proj_col: 2,
                input_type: DataType::Int64,
                output_type: DataType::Int64,
                input_nullable: true,
            },
            AggKind::Avg {
                proj_col: 2,
                input_type: DataType::Int64,
                input_nullable: true,
            },
            AggKind::Min {
                proj_col: 2,
                data_type: DataType::Int64,
                input_nullable: true,
            },
            AggKind::Max {
                proj_col: 2,
                data_type: DataType::Int64,
                input_nullable: true,
            },
        ];
        (plan, aggs)
    }

    /// `[COUNT(*)]` plan keyed by `fixed` plus a Utf8 key projected after them,
    /// laid out as `EngineAggPlan::try_compile` lays out that shape.
    ///
    /// # Panics
    ///
    /// Panics if `fixed` is not a valid fixed-key schema within 128 bits.
    pub(in super::super) fn dict_count_plan(fixed: &[(usize, DataType, bool)]) -> EngineAggPlan {
        use crate::oracle::vortex_engine::engine_exec::FingerprintKeys;
        use crate::oracle::vortex_engine::key_layout::FixedPlusStrOutputSlot as Slot;
        use crate::oracle::vortex_engine::key_layout::{
            FixedKeySchema, FixedPlusStrSchema, StrKeySchema,
        };
        let fixed_schema = FixedKeySchema::try_new(fixed, 128, false).expect("fixed");
        let fixed_words = if fixed_schema.total_bits <= 64 { 1 } else { 2 };
        let kw = fixed_words + 3;
        let str_col = StrKeySchema {
            proj_col: fixed.len(),
            data_type: DataType::Utf8,
            nullable: true,
        };
        let output_order = (0..fixed.len()).map(Slot::Fixed).chain([Slot::Str]);
        let layout = KeyLayout::FixedPlusStr(FixedPlusStrSchema {
            fixed_schema,
            str_col,
            output_order: output_order.collect(),
        });
        let slots = [SlotKind::Count, SlotKind::MinCode];
        EngineAggPlan {
            layout,
            fp_keys: FingerprintKeys::process(),
            fixed_words,
            str_proj_col: Some(fixed.len()),
            str_rep_slot_idx: Some(1),
            agg_slot_indices: vec![0],
            record: RecordDesc::try_new(kw, kw, &slots, Some(0), true).expect("desc"),
        }
    }

    /// Opens the five-row nullable id, dictionary (`""`, `"a"`, NULL), and value lanes of the
    /// register tile test.
    ///
    /// # Panics
    /// Panics if any lane fails to open.
    fn open_register_tile_sources(
        plan: &EngineAggPlan,
        pool: &Arc<dyn MemoryPool>,
        cancel: &CancellationToken,
        vx_session: &VortexSession,
        ctx: &mut ExecutionCtx,
    ) -> (
        crate::oracle::vortex_scan::prepared_lanes::PreparedPrimitiveAny,
        crate::oracle::vortex_scan::prepared_lanes::PreparedPrimitiveAny,
        PreparedDictLane,
        TextPart,
    ) {
        use crate::oracle::vortex_scan::prepared_lanes::PreparedPrimitiveAny;
        use vortex::array::arrays::{DictArray, VarBinViewArray};
        let ids = PrimitiveArray::from_option_iter([Some(7_i64), Some(7), None, None, Some(9)])
            .into_array();
        let dict_vals = VarBinViewArray::from_iter_nullable_str([Some(""), Some("a")]).into_array();
        let dict_codes =
            PrimitiveArray::from_option_iter([Some(0_u32), Some(0), Some(1), Some(1), None])
                .into_array();
        let dict = DictArray::try_new(dict_codes, dict_vals)
            .expect("dict")
            .into_array();
        let vals =
            PrimitiveArray::from_option_iter([Some(10_i64), Some(20), Some(5), None, Some(-3)])
                .into_array();
        let p_id = PreparedPrimitiveAny::try_open(ids, &[], ctx)
            .expect("i")
            .expect("p");
        let p_val = PreparedPrimitiveAny::try_open(vals, &[], ctx)
            .expect("v")
            .expect("p");
        let (dict_lane, text_part, _) = open_prepared_dict_lane_and_part(
            &dict,
            &[],
            plan.fp_keys,
            pool,
            cancel,
            vx_session,
            ctx,
        )
        .expect("d")
        .expect("lane");
        (p_id, p_val, dict_lane, text_part)
    }

    /// Pushes `tiles` (`(columns, rows)`) through one dirty-started carry and `T1`, forcing
    /// `short_runs` before each tile when `force_rows` is set, and returns the drained records
    /// (sorted, or with `bypass` every unmerged pushed record in push order per partition),
    /// closed-run `T1` pushes, and the open carry record after each tile.
    ///
    /// # Panics
    /// Panics if phase planning, `T1` or store setup, any tile push, the
    /// carry flush, or the drain fails.
    pub(in super::super) fn ingest_tiles_sorted(
        (plan, aggs): (&EngineAggPlan, &[AggKind]),
        tiles: &[(Vec<TileCol<'_>>, usize)],
        (force_rows, bypass): (Option<bool>, bool),
        pool: &Arc<dyn MemoryPool>,
    ) -> (Vec<Vec<u64>>, usize, Vec<Vec<u64>>) {
        use crate::oracle::engine::owner::PartitionInput as _;
        use vortex::array::VortexSessionExecute as _;
        let mut ctx = crate::oracle::vortex_scan::oracle_vortex_session().create_execution_ctx();
        let rows = tiles.iter().map(|t| t.1 as u64).sum::<u64>().max(1);
        let facts = MachineFacts::reference();
        let mut phase =
            T1Plan::plan_phase(&plan.record, rows, rows, 1, 1 << 26, facts).expect("phase");
        phase.t1_plan.policy.declared_bypass = bypass;
        let mut t1_storage = vec![0_u64; phase.worker_storage_bytes / 8];
        let mut t1 = T1::try_open(&mut t1_storage, &plan.record, phase.t1_plan).expect("t1");
        assert_eq!(t1.is_bypass(), bypass, "declared bypass opens T1 in bypass");
        let mut store = crate::oracle::engine::block_store::BlockStore::new(
            1_usize << phase.common_pbits,
            plan.record.words(),
            TrackedReservation::new("test_store", pool),
        )
        .expect("store");
        let mut bufs = TileIngestBuffers {
            dict_cache: DictValuesCache::new(pool),
            text_reg: WorkerTextRegistry::new(0),
            carry_rec: vec![u64::MAX; plan.record.words()],
            carry_key: CarryKey::default(),
            carry_open: false,
            scratch_fixed: Vec::new(),
            scratch_valid: Vec::new(),
            hashes: 0,
            fallback_rows: 0,
            short_runs: false,
        };
        let mut carries = Vec::new();
        for (cols, len) in tiles {
            bufs.short_runs = force_rows.unwrap_or(bufs.short_runs);
            let sink = TileSink {
                t1: &mut t1,
                store: &mut store,
            };
            push_decoded_tile_fast(plan, aggs, cols, *len, &mut bufs, &mut ctx, sink)
                .expect("push");
            carries.extend(bufs.carry_open.then(|| bufs.carry_rec.clone()));
        }
        let hashes = bufs.hashes;
        if bufs.carry_open {
            t1.push(&bufs.carry_rec, &mut store).expect("flush carry");
        }
        t1.flush_and_drain_with_cancel(&mut store, &CancellationToken::new())
            .expect("drain");
        let mut recs = Vec::new();
        for part in 0..u32::try_from(1_usize << phase.common_pbits).expect("p") {
            store
                .visit_partition(part, &mut |span| {
                    recs.extend(span.chunks_exact(plan.record.words()).map(<[u64]>::to_vec));
                    Ok(std::ops::ControlFlow::Continue(()))
                })
                .expect("visit");
        }
        let flushed = hashes + usize::from(bufs.carry_open);
        assert!(
            !bypass || recs.len() == flushed,
            "bypass keeps every pushed record"
        );
        if !bypass {
            recs.sort_unstable();
        }
        (recs, hashes, carries)
    }

    /// One dictionary count tile of the kernel parity tests.
    #[derive(Clone)]
    pub(in super::super) struct DictTile {
        /// Fixed-key column arrays.
        pub(in super::super) fixed: Vec<ArrayRef>,
        /// Dictionary values the codes index.
        pub(in super::super) dict: Vec<&'static str>,
        /// Per-row dictionary codes; `None` is a NULL string.
        pub(in super::super) codes: Vec<Option<u32>>,
    }

    /// Runs `tiles` (tile `i` is part `i % 2`; an empty tile follows the first) through the
    /// `[COUNT(*)]` kernel with `short_runs` off, on, and adaptive, and through the general row
    /// path folding `COUNT` of an all-valid constant into the same layout, all through bypass
    /// `T1`. Asserts each kernel run emits the general path's closed records word for word in
    /// push order, the same `T1` push count, and the same carry record after every tile, and
    /// returns their per-key `(count, minimum representative)` fold and closed-run `T1` pushes.
    ///
    /// # Panics
    /// Panics if lane setup or ingest fails, or any kernel run diverges from the general path.
    pub(in super::super) fn dict_count_differential(
        plan: &EngineAggPlan,
        tiles: &[DictTile],
    ) -> (std::collections::BTreeMap<Vec<u64>, (u64, u64)>, usize) {
        use crate::oracle::engine::MINCODE_NONE;
        use datafusion::execution::memory_pool::GreedyMemoryPool;
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::arrays::{DictArray, VarBinViewArray};
        let session = crate::oracle::vortex_scan::oracle_vortex_session();
        let mut ctx = session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let cancel = CancellationToken::new();
        let mut lane = |t: &DictTile| {
            let codes = PrimitiveArray::from_option_iter(t.codes.iter().copied()).into_array();
            let values = VarBinViewArray::from_iter_str(t.dict.iter().copied()).into_array();
            let dict = DictArray::try_new(codes, values).expect("dict");
            let (fp, dict) = (plan.fp_keys, dict.into_array());
            open_prepared_dict_lane_and_part(&dict, &[], fp, &pool, &cancel, &session, &mut ctx)
                .expect("open")
                .expect("lane")
                .0
        };
        let lanes: Vec<_> = tiles.iter().map(&mut lane).collect();
        let (one, ancestor_valid) = (Scalar::from(1_i64), [true; TILE_ROWS]);
        let mut storages = Vec::new();
        storages.resize_with(tiles.len(), PreparedLaneStorage::new_unpooled);
        let mut int_bufs: Vec<Vec<_>> = (tiles.iter())
            .map(|t| t.fixed.iter().map(|_| None).collect())
            .collect();
        let (mut cols, slots) = (Vec::new(), storages.iter_mut().zip(&mut int_bufs));
        for (i, (t, (s, fb))) in tiles.iter().zip(slots).enumerate() {
            let n = t.codes.len();
            let mut tile: Vec<_> = (t.fixed.iter().zip(fb.iter_mut()))
                .map(|(a, b)| bind_arrow_int_tile(a.as_ref(), 0..n, &ancestor_valid[..n], b))
                .map(|bound| TileCol::Primitive(bound.expect("int")))
                .collect();
            let (lane, part_id) = (&lanes[i], u32::try_from(i % 2).expect("part"));
            let codes = lane.decode_codes_tile(0..n, s).expect("codes");
            tile.push(TileCol::Dict {
                tile: codes,
                lane,
                part_id,
            });
            tile.push(TileCol::Constant {
                scalar: &one,
                ancestor_valid: &ancestor_valid,
            });
            cols.push((tile, n));
        }
        cols.insert(1, (cols[0].0.clone(), 0));
        let proj_col = plan.str_proj_col.expect("str") + 1;
        let general = [AggKind::Count {
            proj_col,
            input_type: DataType::Int64,
        }];
        let general_run = ingest_tiles_sorted((plan, &general), &cols, (None, true), &pool);
        // The kernel always collapses runs, whatever the string-free `short_runs` flag says.
        for f in [Some(false), Some(true), None] {
            let kernel =
                ingest_tiles_sorted((plan, &[AggKind::CountStar]), &cols, (f, true), &pool);
            assert_eq!(kernel, general_run, "force_rows = {f:?}");
        }
        let (d, mut groups) = (&plan.record, std::collections::BTreeMap::new());
        let (count, rep) = (d.slots[0].offset, d.slots[1].offset);
        for rec in general_run.0 {
            let key = rec[..d.key_words].to_vec();
            let e = groups.entry(key).or_insert((0, MINCODE_NONE));
            *e = (e.0 + rec[count], e.1.min(rec[rep]));
        }
        (groups, general_run.1)
    }

    /// Register tile ingest must collapse equal dictionary codes, NULL and empty
    /// strings into distinct valid groups and release all reserved memory.
    #[test]
    fn register_ingest_tile_collapses_dict_nulls_empty_and_riders() {
        use crate::oracle::engine::record_valid;
        use crate::oracle::vortex_scan::prepared_lanes::PreparedLaneStorage;
        use datafusion::execution::memory_pool::GreedyMemoryPool;
        use vortex::array::VortexSessionExecute as _;
        let vx_session = crate::oracle::vortex_scan::oracle_vortex_session();
        let mut ctx = vx_session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
        let (plan, aggs) = build_register_tile_test_plan();
        let cancel = CancellationToken::new();
        let (p_id, p_val, dict_lane, _text_part) =
            open_register_tile_sources(&plan, &pool, &cancel, &vx_session, &mut ctx);
        let mut st = [(); 3].map(|()| PreparedLaneStorage::new_unpooled());
        let [s0, s1, s2] = &mut st;
        let tile_cols = vec![
            TileCol::Primitive(p_id.decode_tile(0..5, s0).expect("t0")),
            TileCol::Dict {
                tile: dict_lane.decode_codes_tile(0..5, s1).expect("t1"),
                lane: &dict_lane,
                part_id: 0,
            },
            TileCol::Primitive(p_val.decode_tile(0..5, s2).expect("t2")),
        ];
        let (recs, ..) =
            ingest_tiles_sorted((&plan, &aggs), &[(tile_cols, 5)], (None, false), &pool);
        assert_eq!(recs.len(), 3);
        assert!(recs.iter().all(|rec| record_valid(&plan.record, rec, 0)));
        drop((st, dict_lane));
        assert_eq!(pool.reserved(), 0);
    }

    /// Builds a `FixedU64` plan over an `Int64` key (proj col 0) with
    /// `COUNT(*)`, `COUNT`, `SUM` and `AVG` over an `Int64` value (proj col 1)
    /// and a `Float64` `SUM` (proj col 2) that takes the generic prepared op.
    fn build_numeric_tile_test_plan() -> (EngineAggPlan, Vec<AggKind>) {
        use crate::oracle::vortex_engine::engine_exec::FingerprintKeys;
        use crate::oracle::vortex_engine::key_layout::FixedKeySchema;
        let schema =
            FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false).expect("fixed");
        let slots = [
            SlotKind::Count,
            SlotKind::Count,
            SlotKind::SumI64,
            SlotKind::AvgF64,
            SlotKind::SumF64,
        ];
        let plan = EngineAggPlan {
            layout: KeyLayout::FixedU64(schema),
            fp_keys: FingerprintKeys::process(),
            fixed_words: 1,
            str_proj_col: None,
            str_rep_slot_idx: None,
            agg_slot_indices: vec![0, 1, 2, 3, 4],
            record: RecordDesc::try_new(1, 1, &slots, Some(0), true).expect("desc"),
        };
        let sum = |proj_col, dt: DataType| AggKind::Sum {
            proj_col,
            input_type: dt.clone(),
            output_type: dt,
            input_nullable: true,
        };
        let aggs = vec![
            AggKind::CountStar,
            AggKind::Count {
                proj_col: 1,
                input_type: DataType::Int64,
            },
            sum(1, DataType::Int64),
            AggKind::Avg {
                proj_col: 1,
                input_type: DataType::Int64,
                input_nullable: true,
            },
            sum(2, DataType::Float64),
        ];
        (plan, aggs)
    }

    /// Typed Arrow tile folds must match the generic path across key shapes, tile
    /// boundaries, ingest modes, NULLs, and wrapping `SUM` overflow.
    #[test]
    fn typed_tile_folds_match_generic_across_key_shapes_tiles_and_overflow() {
        use arrow::array::{Float64Array, Int64Array};
        use datafusion::execution::memory_pool::GreedyMemoryPool;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let (plan, aggs) = build_numeric_tile_test_plan();
        let n = 2500_i64;
        let vals: Vec<Option<i64>> = (0..n)
            .map(|r| (r % 7 != 0).then_some(if r % 11 == 0 { i64::MAX - r } else { r - 1000 }))
            .collect();
        let v_arrow = Int64Array::from(vals.clone());
        let f_arrow = Float64Array::from_iter((0..n).map(|r| (r % 5 != 0).then_some(r as f64)));
        let all_valid = vec![true; 1024];
        let ranges = [0..1024_usize, 1024..1500, 1500..2500];
        let key_fns: [fn(i64) -> i64; 4] = [|_| 3, |r| r / 300, |r| (r * 7919) % 1009, |r| r % 2];
        for key_of in key_fns {
            let k_arrow = Int64Array::from_iter_values((0..n).map(key_of));
            let run = |typed: bool, force: Option<bool>| {
                let mut bufs: Vec<Option<DenseTileBuf>> = (0..6).map(|_| None).collect();
                let mut tiles: Vec<_> = ranges
                    .iter()
                    .zip(bufs.as_chunks_mut::<2>().0)
                    .map(|(rows, [kb, vb])| {
                        let anc = &all_valid[..rows.len()];
                        let bind = |arr, buf| {
                            TileCol::Primitive(
                                bind_arrow_int_tile(arr, rows.clone(), anc, buf).expect("int"),
                            )
                        };
                        let generic = |arr| TileCol::Arrow {
                            arr,
                            offset: rows.start,
                            ancestor_valid: anc,
                        };
                        let v = if typed {
                            bind(&v_arrow, vb)
                        } else {
                            generic(&v_arrow)
                        };
                        (vec![bind(&k_arrow, kb), v, generic(&f_arrow)], rows.len())
                    })
                    .collect();
                tiles.push((Vec::new(), 0));
                ingest_tiles_sorted((&plan, &aggs), &tiles, (force, false), &pool).0
            };
            // Adaptive, forced per-row, and forced run-collapse modes.
            for force in [None, Some(true), Some(false)] {
                assert_eq!(run(true, force), run(false, force));
            }
            let typed = run(true, None);
            let total = |slot: usize| {
                let off = plan.record.slots[slot].offset;
                typed
                    .iter()
                    .fold(0_u64, |acc, rec| acc.wrapping_add(rec[off]))
            };
            assert_eq!(total(0), 2500);
            assert_eq!(total(1), vals.iter().flatten().count() as u64);
            let sum = vals
                .iter()
                .flatten()
                .fold(0_i64, |acc, v| acc.wrapping_add(*v));
            assert_eq!(total(2), sum.cast_unsigned());
        }
    }

    /// Arrow `Int32` byte-length tiles must bind zero-copy with combined Arrow and
    /// ancestor validity, reject non-integer arrays, and fold `AVG` exactly.
    #[test]
    fn arrow_byte_length_tile_binds_typed_and_folds_avg() {
        use crate::oracle::engine::record_valid;
        use arrow::array::{Float64Array, Int32Array, Int64Array};
        use datafusion::execution::memory_pool::GreedyMemoryPool;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
        // Byte lengths of "", "ascii", a 3-char CJK string, one emoji, a NULL
        // URL, and a row whose ancestor struct is NULL.
        let lens = Int32Array::from(vec![Some(0), Some(5), Some(9), Some(4), None, Some(7)]);
        let anc = [true, true, true, true, true, false];
        let (mut buf, mut all_buf) = (None, None);
        let bound = bind_arrow_int_tile(&lens, 0..6, &anc, &mut buf).expect("typed");
        let PreparedPrimitiveTile::I32(t) = bound else {
            panic!("i32 tile")
        };
        assert!(std::ptr::eq(t.values.as_ptr(), lens.values().as_ptr()));
        let mask = [true, true, true, true, false, false];
        assert_eq!(t.validity, TileValidity::Mask(&mask));
        let all = bind_arrow_int_tile(&lens, 0..4, &anc[..4], &mut all_buf).expect("typed");
        assert!(
            matches!(all, PreparedPrimitiveTile::I32(t) if t.validity == TileValidity::AllValid)
        );
        assert!(all_buf.is_none());
        let floats = Float64Array::from(vec![1.0; 6]);
        assert!(bind_arrow_int_tile(&floats, 0..6, &anc, &mut None).is_none());
        let (plan, aggs) = build_numeric_tile_test_plan();
        let keys = Int64Array::from(vec![1_i64; 6]);
        let (mut kb, mut vb) = (None, None);
        let k = bind_arrow_int_tile(&keys, 0..6, &[true; 6], &mut kb).expect("k");
        let v = bind_arrow_int_tile(&lens, 0..6, &anc, &mut vb).expect("v");
        let f = TileCol::Arrow {
            arr: &floats,
            offset: 0,
            ancestor_valid: &anc,
        };
        let cols = vec![TileCol::Primitive(k), TileCol::Primitive(v), f];
        let (recs, ..) = ingest_tiles_sorted((&plan, &aggs), &[(cols, 6)], (None, false), &pool);
        let [rec] = recs.as_slice() else {
            panic!("one group")
        };
        let slot = |i: usize| plan.record.slots[i].offset;
        assert_eq!((rec[slot(0)], rec[slot(1)], rec[slot(2)]), (6, 4, 18));
        assert_eq!((f64::from_bits(rec[slot(3)]), rec[slot(3) + 1]), (18.0, 4));
        assert!(record_valid(&plan.record, rec, 3));
    }

    /// Equal dictionary codes from different parts must group by their string
    /// value, not their code, across a carry spanning both parts.
    #[test]
    fn equal_dict_codes_in_different_parts_resolve_by_string() {
        use crate::oracle::engine::record_valid;
        use arrow::array::Int64Array;
        use datafusion::execution::memory_pool::GreedyMemoryPool;
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::arrays::{DictArray, VarBinViewArray};
        let vx_session = crate::oracle::vortex_scan::oracle_vortex_session();
        let mut ctx = vx_session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
        let (plan, aggs) = build_register_tile_test_plan();
        let cancel = CancellationToken::new();
        let mut lane = |strs: [&str; 2], codes: [u32; 3]| {
            let vals = VarBinViewArray::from_iter_str(strs).into_array();
            let codes = PrimitiveArray::from_iter(codes).into_array();
            let dict = DictArray::try_new(codes, vals).expect("dict").into_array();
            open_prepared_dict_lane_and_part(
                &dict,
                &[],
                plan.fp_keys,
                &pool,
                &cancel,
                &vx_session,
                &mut ctx,
            )
            .expect("d")
            .expect("lane")
            .0
        };
        // Part 0 ends on code 0 = "x"; part 1 starts on code 0 = "y".
        let lane_a = lane(["x", "y"], [1, 1, 0]);
        let lane_b = lane(["y", "x"], [0, 0, 1]);
        let (ids, vals) = (
            Int64Array::from(vec![7_i64; 3]),
            Int64Array::from(vec![1_i64, 2, 3]),
        );
        let mut st: Vec<_> = (0..2)
            .map(|_| PreparedLaneStorage::new_unpooled())
            .collect();
        let mut bufs: Vec<Option<DenseTileBuf>> = (0..4).map(|_| None).collect();
        let tiles: Vec<_> = [(&lane_a, 0_u32), (&lane_b, 1)]
            .into_iter()
            .zip(st.iter_mut().zip(bufs.as_chunks_mut::<2>().0))
            .map(|((lane, part_id), (s, [ib, vb]))| {
                let bind = |arr, buf| {
                    TileCol::Primitive(bind_arrow_int_tile(arr, 0..3, &[true; 3], buf).expect("i"))
                };
                let tile = lane.decode_codes_tile(0..3, s).expect("codes");
                let dict = TileCol::Dict {
                    tile,
                    lane,
                    part_id,
                };
                (vec![bind(&ids, ib), dict, bind(&vals, vb)], 3)
            })
            .collect();
        let (recs, ..) = ingest_tiles_sorted((&plan, &aggs), &tiles, (None, false), &pool);
        let slot = |i: usize| plan.record.slots[i].offset;
        let mut groups: Vec<_> = recs
            .iter()
            .map(|rec| (rec[slot(0)], rec[slot(1)]))
            .collect();
        groups.sort_unstable();
        // "x": row 2 of each part (3 + 3); "y": rows 0 and 1 of each part.
        assert_eq!(groups, [(2, 6), (4, 6)]);
        assert!(recs.iter().all(|rec| record_valid(&plan.record, rec, 5)));
    }

    /// A worker over zero files opens no stores and leaves no memory reserved.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lazy_worker_zero_files_reserves_zero_bytes() {
        use datafusion::execution::memory_pool::GreedyMemoryPool;
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
        let runtime = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build()
                .expect("rt"),
        );
        let task_ctx = TaskContext::default().with_runtime(runtime);
        let fields = [("v", DataType::Int64, false)];
        let layout = KeyLayout::Empty;
        let spec = Arc::new(test_agg_spec(&fields, vec![], layout, (vec![], 1)));
        let plan = Arc::new(EngineAggPlan::try_compile(&spec).expect("compile"));
        let metrics = ExecutionPlanMetricsSet::new();
        let aborted = AtomicBool::new(false);
        let out = run_engine_ingest(
            &spec,
            &plan,
            &Arc::new(task_ctx),
            &metrics,
            &aborted,
            &CancellationToken::new(),
        )
        .await
        .expect("ingest");
        assert!(out.stores.is_empty());
        drop(out);
        assert_eq!(pool.reserved(), 0);
    }

    /// `T1` opens with at most 1 MiB of its 32 MiB phase storage, on the phase's partition bits,
    /// and releases every reservation on drop.
    #[test]
    fn open_t1_runtime_right_sizes_initial_storage_within_phase_plan() {
        use crate::oracle::vortex_engine::key_layout::{FixedKeySchema, KeyLayout};
        use datafusion::execution::memory_pool::GreedyMemoryPool;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let fixed = FixedKeySchema::try_new(&[(0, DataType::Int32, false)], 64, false).expect("f");
        let fields = [("k", DataType::Int32, false), ("v", DataType::Int64, true)];
        let layout = KeyLayout::FixedU32(fixed);
        let spec = Arc::new(test_agg_spec(&fields, vec![], layout, (vec![0, 1], 16)));
        let plan = Arc::new(EngineAggPlan::try_compile(&spec).expect("compile"));
        let (rows, groups, facts) = (100_000_000, 25_000_000, MachineFacts::reference());
        let phase_plan = T1Plan::plan_phase(&plan.record, rows, groups, 16, 1 << 30, facts);
        let phase_plan = phase_plan.expect("phase");
        assert_eq!(phase_plan.worker_storage_bytes, 32 << 20);
        let ctx = WorkerLaunchCtx {
            worker_idx: 0,
            phase_plan,
            spec: Arc::clone(&spec),
            plan: Arc::clone(&plan),
            scheduler: Arc::new(MorselScheduler::new(&spec.file_scan_config, 16)),
            object_store: Arc::new(object_store::memory::InMemory::new()),
            vx_session: crate::oracle::vortex_scan::oracle_vortex_session(),
            pool: Arc::clone(&pool),
            cancel: CancellationToken::new(),
            shared_eval: Arc::new(SharedDictEvalRegistry::new(&pool)),
        };
        let (pco_res, wctx, mut worker) = ctx.open_light_state();
        let rt = ctx.open_t1_runtime(8_192, &mut worker).expect("open_t1");
        assert!(rt.t1_buf.buf.len() * 8 <= (1 << 20));
        let state = rt.t1_state.expect("state");
        assert_eq!(state.geo.pbits, phase_plan.common_pbits);
        drop((rt, worker, wctx, pco_res));
        assert_eq!(pool.reserved(), 0);
    }
}
